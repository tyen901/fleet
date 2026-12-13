use crate::operations::{progress, LocalInspection, OperationPublisher};
use crate::ApiError;
use fleet_domain::health::{LocalFileReport, VerificationKind};
use fleet_domain::{validated_repo_url, LocalFileHealth, Profile, RepoServer};
use fleet_flux::InspectionError;
use std::path::{Path, PathBuf};
use swifty_repo::RepoCacheBlob;
use tokio_util::sync::CancellationToken;

pub(crate) enum Inspection<'a> {
    Check,
    Verify(&'a OperationPublisher),
}

pub(crate) struct LocalInput {
    pub assessment: LocalInspection,
    pub target: Option<PathBuf>,
    cache: Option<RepoCacheBlob>,
}

pub(crate) async fn load(
    profile: &Profile,
    state_root: &Path,
    verification: VerificationKind,
) -> Result<LocalInput, ApiError> {
    let (Ok(target), Ok(url)) = (profile.dest_path(), validated_repo_url(&profile.source)) else {
        return Ok(LocalInput {
            assessment: LocalInspection::new(report(
                profile,
                verification,
                LocalFileHealth::InvalidProfile,
            )),
            target: None,
            cache: None,
        });
    };
    let cache_root = fleet_domain::repo_cache_dir(state_root, &profile.id);
    let url = url.to_owned();
    let cache = tokio::task::spawn_blocking(move || {
        swifty_repo::load_cached_repo_blocking(&cache_root, &url)
    })
    .await
    .map_err(cache_error)?;
    let cache = match cache {
        Ok(cache) => cache,
        Err(error) if error.downcast_ref::<serde_json::Error>().is_some() => {
            tracing::debug!(%error, "invalid installed repository metadata");
            None
        }
        Err(error) => return Err(cache_error(error)),
    };
    let assessment = assessment(
        profile,
        verification,
        LocalFileHealth::Unknown,
        cache.as_ref(),
    );
    Ok(LocalInput {
        assessment,
        target: Some(target),
        cache,
    })
}

fn cache_error(error: impl std::fmt::Debug) -> ApiError {
    ApiError::reported(
        "repo_cache",
        "Could not read repository data. Run Sync to download it again.",
        error,
    )
}

pub(crate) fn assessment(
    profile: &Profile,
    verification: VerificationKind,
    health: LocalFileHealth,
    cache: Option<&RepoCacheBlob>,
) -> LocalInspection {
    let mut assessment = LocalInspection::new(report(profile, verification, health));
    if let Some(cache) = cache {
        assessment.applied_revision = swifty_repo::repo_blob_revision(cache);
        assessment.http_hints.clone_from(&cache.repo_http);
        assessment.servers = cache
            .repo
            .servers
            .iter()
            .map(|server| RepoServer {
                address: server.address.clone(),
                port: server.port,
                password: server.password.clone(),
            })
            .collect();
        assessment.mod_names = swifty_repo::collect_enabled_mod_names(&cache.repo);
    }
    assessment
}

pub(crate) async fn inspect(
    input: LocalInput,
    cancel: CancellationToken,
    mode: Inspection<'_>,
) -> Result<LocalInspection, ApiError> {
    let LocalInput {
        mut assessment,
        target,
        cache,
    } = input;
    let Some(target) = target else {
        return Ok(assessment);
    };
    if !tokio::fs::metadata(&target)
        .await
        .is_ok_and(|meta| meta.is_dir())
    {
        assessment.report.health = LocalFileHealth::MissingDestination;
        return Ok(assessment);
    }
    let Some(cache) = cache else {
        assessment.report.health = LocalFileHealth::ExpectedStateUnavailable;
        return Ok(assessment);
    };
    let request = tokio::task::spawn_blocking(move || fleet_flux::cached_request(&target, &cache))
        .await
        .map_err(cache_error)?;
    let request = match request {
        Ok(request) => request,
        Err(error) => {
            tracing::debug!(%error, "invalid installed repository manifest");
            assessment.report.health = LocalFileHealth::ExpectedStateUnavailable;
            return Ok(assessment);
        }
    };
    let result = match mode {
        Inspection::Verify(publisher) => {
            progress::scanning(publisher, |bytes| {
                fleet_flux::verify(request, cancel, bytes)
            })
            .await
        }
        Inspection::Check => fleet_flux::check(request, cancel).await,
    };
    assessment.report.health = match result {
        Ok(true) => LocalFileHealth::Clean,
        Ok(false) => LocalFileHealth::Dirty,
        Err(InspectionError::Operation(flux::Error::Cancelled)) => {
            return Err(ApiError::new("canceled", "Canceled"));
        }
        Err(InspectionError::InventoryMissing) => LocalFileHealth::InventoryUnavailable,
        Err(InspectionError::InventoryCorrupt(_)) if matches!(mode, Inspection::Check) => {
            LocalFileHealth::InventoryCorrupt
        }
        Err(error @ InspectionError::InventoryCorrupt(_)) => return Err(corrupt_inventory(error)),
        Err(error @ InspectionError::Inventory(_)) => {
            return Err(ApiError::reported(
                "local_check",
                "Could not open the local inventory. Check whether another operation is using it.",
                error,
            ));
        }
        Err(error) => {
            return Err(ApiError::reported(
                "local_check",
                "Could not check local files. Check folder permissions and try again.",
                error,
            ));
        }
    };
    assessment.report.checked_at_unix_ms = fleet_domain::time::now_unix_ms();
    Ok(assessment)
}

pub(crate) fn corrupt_inventory(error: InspectionError) -> ApiError {
    ApiError::reported(
        super::INVENTORY_CORRUPT,
        "The local inventory is damaged. Run Repair or the sync command to rebuild it from local files.",
        error,
    )
}

fn report(
    profile: &Profile,
    verification: VerificationKind,
    health: LocalFileHealth,
) -> LocalFileReport {
    LocalFileReport {
        profile_id: profile.id.clone(),
        verification,
        health,
        checked_at_unix_ms: fleet_domain::time::now_unix_ms(),
    }
}

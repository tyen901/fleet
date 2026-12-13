use crate::operations::{progress, LocalInspection, OperationPublisher};
use fleet_domain::health::{LocalFileReport, VerificationKind};
use fleet_domain::{validated_repo_url, LocalFileHealth, Profile};
use fleet_flux::InspectionError;
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub(crate) enum Inspection<'a> {
    Check,
    Verify(&'a OperationPublisher),
}

pub(crate) async fn inspect(
    profile: &Profile,
    state_root: &Path,
    cancel: CancellationToken,
    mode: Inspection<'_>,
) -> Result<LocalInspection, crate::ApiError> {
    let verification_kind = match mode {
        Inspection::Check => VerificationKind::Fast,
        Inspection::Verify(_) => VerificationKind::ByteExact,
    };
    let unready = |health| LocalInspection {
        report: report(profile, verification_kind, health),
        servers: Vec::new(),
        mod_names: Vec::new(),
    };
    let dest = match profile.dest_path() {
        Ok(path) => path,
        Err(_) => return Ok(unready(LocalFileHealth::InvalidProfile)),
    };
    if !tokio::fs::metadata(&dest)
        .await
        .is_ok_and(|meta| meta.is_dir())
    {
        return Ok(unready(LocalFileHealth::MissingDestination));
    }
    let repo_url = validated_repo_url(&profile.source).map_err(|_| {
        crate::ApiError::new(
            "invalid_profile",
            "Enter a valid repository URL in profile settings.",
        )
    })?;
    let repo_cache = fleet_domain::repo_cache_dir(state_root, &profile.id);
    let request = fleet_flux::cached_request(&dest, repo_url, &repo_cache)
        .await
        .map_err(|error| {
            crate::ApiError::reported(
                "repo_cache",
                "Could not read repository data. Run Sync to download it again.",
                error,
            )
        })?;
    let Some((request, mut repo)) = request else {
        return Ok(unready(LocalFileHealth::ExpectedStateUnavailable));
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
    let health = match result {
        Ok(true) => LocalFileHealth::Clean,
        Ok(false) => LocalFileHealth::Dirty,
        Err(InspectionError::Operation(flux::Error::Cancelled)) => {
            return Err(crate::ApiError::new("canceled", "Canceled"))
        }
        Err(InspectionError::InventoryMissing) => LocalFileHealth::InventoryUnavailable,
        Err(InspectionError::InventoryCorrupt(_)) if matches!(mode, Inspection::Check) => {
            LocalFileHealth::InventoryCorrupt
        }
        Err(error @ InspectionError::InventoryCorrupt(_)) => return Err(corrupt_inventory(error)),
        Err(error @ InspectionError::Inventory(_)) => {
            return Err(crate::ApiError::reported(
                "local_check",
                "Could not open the local inventory. Check whether another operation is using it.",
                error,
            ))
        }
        Err(error) => {
            return Err(crate::ApiError::reported(
                "local_check",
                "Could not check local files. Check folder permissions and try again.",
                error,
            ))
        }
    };
    let servers = std::mem::take(&mut repo.servers)
        .into_iter()
        .map(|server| fleet_domain::RepoServer {
            address: server.address,
            port: server.port,
            password: server.password,
        })
        .collect();
    Ok(LocalInspection {
        report: report(profile, verification_kind, health),
        servers,
        mod_names: swifty_repo::collect_enabled_mod_names(&repo),
    })
}

pub(crate) fn corrupt_inventory(error: InspectionError) -> crate::ApiError {
    crate::ApiError::reported(
        super::INVENTORY_CORRUPT,
        "The local inventory is damaged. Run Repair or the sync command to rebuild it from local files.",
        error,
    )
}

pub(crate) fn report(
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

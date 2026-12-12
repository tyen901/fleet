//! Desktop checks have independent local and remote lifetimes. Only the
//! local worker needs access to the inventory and the profile reservation.
use crate::operations::LocalInspection;
use crate::{ApiError, Core, Profile};
#[cfg(feature = "flux")]
use std::path::Path;

#[cfg(feature = "flux")]
use crate::{
    operations::{check_repo, local_files},
    state::{OperationOutcomeState, OperationTerminalStatus, PendingProbe},
    OperationKind, RepoCheckFreshness, RepoCheckReport,
};

#[cfg(feature = "flux")]
fn appears_installed(profile: &Profile, root: &Path) -> bool {
    let (Ok(url), Ok(dest)) = (
        fleet_domain::validated_repo_url(&profile.source),
        profile.dest_path(),
    ) else {
        return false;
    };
    let cache = fleet_domain::repo_cache_dir(root, &profile.id);
    swifty_repo::repo_cache_blob_path(&cache, url).is_file() && fleet_flux::has_inventory(&dest)
}

impl Core {
    /// Start or join a manual check. Results arrive via the profile snapshot.
    pub fn check_profile_updates(&self, profile_id: &str) -> Result<(), ApiError> {
        self.begin_profile_checks(profile_id, true, true)
    }

    pub(crate) fn start_profile_checks(&self, id: &str, remote: bool) {
        if let Err(error) = self.begin_profile_checks(id, remote, false) {
            tracing::debug!(
                profile_id = id,
                code = error.code,
                "skipped automatic profile check"
            );
        }
    }

    #[cfg(feature = "flux")]
    fn begin_profile_checks(&self, id: &str, remote: bool, manual: bool) -> Result<(), ApiError> {
        let reservation = self.operation_runtime().begin_inspection(id)?;
        let profile = self
            .read_state(|state| state.profiles.get(id).cloned())
            .ok_or_else(|| ApiError::new("not_found", "Could not load the profile."))?;
        if remote {
            self.probe_updates(&profile, manual);
        }
        if let Some(reservation) = reservation {
            let core = self.clone();
            tokio::spawn(async move {
                if !manual {
                    core.publish_install_hint(&profile).await;
                }
                let result = core.inspect_for_play(&profile).await;
                reservation.finish_inspection(result);
            });
        }
        Ok(())
    }

    #[cfg(not(feature = "flux"))]
    fn begin_profile_checks(&self, _: &str, _: bool, _: bool) -> Result<(), ApiError> {
        Err(crate::operations::backend_unavailable())
    }

    // A disconnected target drive must not delay other rows or the first snapshot.
    #[cfg(feature = "flux")]
    async fn publish_install_hint(&self, profile: &Profile) {
        let config = self.config_repo();
        let target = profile.clone();
        let installed = tokio::task::spawn_blocking(move || {
            config
                .profile_state_root_dir()
                .is_ok_and(|root| appears_installed(&target, &root))
        })
        .await
        .unwrap_or(false);
        if installed {
            self.update_state(|state| {
                if let Some(runtime) = state.profile_runtime_by_id.get_mut(&profile.id) {
                    runtime.background.installed_hint = true;
                    runtime.recompute_status();
                }
            });
        }
    }

    #[cfg(feature = "flux")]
    fn probe_updates(&self, profile: &Profile, manual: bool) {
        // Promote an outstanding automatic request atomically with respect
        // to its completion. Only manual failures are visible on the row.
        let request = self.update_state(|state| {
            let runtime = state.profile_runtime_by_id.get_mut(&profile.id)?;
            if state.profiles.get(&profile.id) != Some(profile) || runtime.active.is_some() {
                return None;
            }
            if manual {
                runtime.background.manual_error = false;
                runtime.recompute_status();
            }
            if let Some(probe) = &mut runtime.background.probe {
                probe.manual |= manual;
                return None;
            }
            let probe = PendingProbe {
                id: self.allocate_session_id(),
                manual,
                cancel: Default::default(),
            };
            runtime.background.probe = Some(probe.clone());
            Some(probe)
        });
        let Some(request) = request else { return };
        let core = self.clone();
        let profile = profile.clone();
        tokio::spawn(async move {
            let root = core.profile_state_root_dir();
            let report = match root {
                Ok(root) => tokio::select! {
                    _ = request.cancel.cancelled() => return,
                    report = check_repo::check_repo(&profile, &root) => Some(report),
                },
                Err(_) => None,
            };
            core.finish_probe(&profile, request.id, report);
        });
    }

    #[cfg(feature = "flux")]
    fn finish_probe(&self, profile: &Profile, id: u64, report: Option<RepoCheckReport>) {
        self.update_state(|state| {
            if crate::features::profiles::profile_path_context_changed(
                state.profiles.get(&profile.id),
                profile,
            ) {
                return;
            }
            let Some(runtime) = state.profile_runtime_by_id.get_mut(&profile.id) else {
                return;
            };
            let Some(probe) = runtime
                .background
                .probe
                .as_ref()
                .filter(|probe| probe.id == id)
            else {
                return;
            };
            let manual = probe.manual;
            runtime.background.probe = None;
            if let Some(report) = report.filter(|r| r.freshness != RepoCheckFreshness::Error) {
                runtime.repo_check = Some(report);
                runtime.background.manual_error = false;
            } else if manual {
                runtime.background.manual_error = true;
            }
            runtime.recompute_status();
        });
    }

    #[cfg(feature = "flux")]
    pub(crate) async fn inspect_for_play(
        &self,
        profile: &Profile,
    ) -> Result<LocalInspection, ApiError> {
        let result = match self.profile_state_root_dir() {
            Ok(root) => {
                local_files::inspect(
                    profile,
                    &root,
                    Default::default(),
                    local_files::Inspection::Check,
                )
                .await
            }
            Err(error) => Err(ApiError::reported(
                "state_root",
                "Could not access Fleet data. Check folder permissions.",
                error,
            )),
        };
        self.update_state(|state| {
            if crate::features::profiles::profile_path_context_changed(
                state.profiles.get(&profile.id),
                profile,
            ) {
                return;
            }
            let Some(runtime) = state.profile_runtime_by_id.get_mut(&profile.id) else {
                return;
            };
            runtime.background.installed_hint = false;
            match &result {
                Ok(local) => {
                    runtime.repo_servers.clone_from(&local.servers);
                    runtime.apply_local_check(&local.report);
                    runtime.last_operation = None;
                }
                Err(error) => {
                    runtime.last_operation = Some(OperationOutcomeState {
                        session_id: self.allocate_session_id(),
                        operation: OperationKind::Check,
                        status: OperationTerminalStatus::Failed,
                        updated_at_unix_ms: fleet_domain::time::now_unix_ms(),
                        error: Some(error.clone()),
                    });
                }
            }
            runtime.recompute_status();
        });
        result
    }

    #[cfg(not(feature = "flux"))]
    pub(crate) async fn inspect_for_play(&self, _: &Profile) -> Result<LocalInspection, ApiError> {
        Err(crate::operations::backend_unavailable())
    }
}

#[cfg(all(test, feature = "flux"))]
mod tests;

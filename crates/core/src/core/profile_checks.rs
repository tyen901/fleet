//! Local inspection owns the profile reservation. Remote checks share its
//! metadata snapshot and can finish independently of the file scan.
use crate::operations::LocalInspection;
use crate::{ApiError, Core, Profile};

#[cfg(feature = "flux")]
use crate::{
    features::profiles::profile_path_context_changed,
    operations::{check_repo, local_files},
    state::{OperationOutcomeState, OperationTerminalStatus, PendingProbe},
    LocalFileHealth, OperationKind, RepoCheckFreshness, RepoCheckReport, VerificationKind,
};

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
            self.update_state(|state| {
                let Some(runtime) = state.profile_runtime_by_id.get_mut(id) else {
                    return;
                };
                if manual {
                    runtime.background.manual_error = false;
                }
                if let Some(probe) = &mut runtime.background.probe {
                    probe.manual |= manual;
                } else {
                    runtime.background.probe = Some(PendingProbe {
                        id: self.allocate_session_id(),
                        manual,
                        started: false,
                        cancel: Default::default(),
                    });
                }
                runtime.recompute_status();
            });
            self.launch_queued_probe(&profile);
        }
        if let Some(reservation) = reservation {
            let core = self.clone();
            tokio::spawn(async move {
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

    #[cfg(feature = "flux")]
    fn launch_queued_probe(&self, profile: &Profile) {
        let request = self.update_state(|state| {
            if profile_path_context_changed(state.profiles.get(&profile.id), profile) {
                return None;
            }
            let runtime = state.profile_runtime_by_id.get_mut(&profile.id)?;
            let local = runtime.local.as_ref()?;
            let probe = runtime
                .background
                .probe
                .as_mut()
                .filter(|probe| !probe.started)?;
            probe.started = true;
            Some((
                probe.clone(),
                local.applied_revision.clone(),
                local.http_hints.clone(),
            ))
        });
        let Some((request, revision, hints)) = request else {
            return;
        };
        let core = self.clone();
        let profile = profile.clone();
        tokio::spawn(async move {
            let report = tokio::select! {
                _ = request.cancel.cancelled() => return,
                report = check_repo::check_repo(&profile, revision, hints.as_ref()) => report,
            };
            core.finish_probe(&profile, request.id, Some(report));
        });
    }

    #[cfg(feature = "flux")]
    fn finish_probe(&self, profile: &Profile, id: u64, report: Option<RepoCheckReport>) {
        self.update_state(|state| {
            if profile_path_context_changed(state.profiles.get(&profile.id), profile) {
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
            if let Some(report) = report {
                if report.local_revision.as_deref() != runtime.applied_revision() {
                    return;
                }
                if report.freshness != RepoCheckFreshness::Error {
                    runtime.remote_check = Some(report);
                    runtime.background.manual_error = false;
                } else if manual {
                    runtime.background.manual_error = true;
                }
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
        let result = self.inspect_locally(profile).await;
        self.update_state(|state| {
            if profile_path_context_changed(state.profiles.get(&profile.id), profile) {
                return;
            }
            let Some(runtime) = state.profile_runtime_by_id.get_mut(&profile.id) else {
                return;
            };
            runtime.background.installed_hint = false;
            match &result {
                Ok(local) => {
                    runtime.apply_local(local.clone());
                    if runtime
                        .last_operation
                        .as_ref()
                        .is_some_and(|last| last.operation == OperationKind::Check)
                    {
                        runtime.last_operation = None;
                    }
                }
                Err(error) => {
                    if runtime
                        .background
                        .probe
                        .as_ref()
                        .is_some_and(|probe| !probe.started)
                    {
                        let probe = runtime.background.probe.take().unwrap();
                        runtime.background.manual_error |= probe.manual;
                    }
                    if let Some(local) = &mut runtime.local {
                        std::sync::Arc::make_mut(local).report.health = LocalFileHealth::Unknown;
                    }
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

    #[cfg(feature = "flux")]
    async fn inspect_locally(&self, profile: &Profile) -> Result<LocalInspection, ApiError> {
        let root = self.profile_state_root_dir().map_err(|error| {
            ApiError::reported(
                "state_root",
                "Could not access Fleet data. Check folder permissions.",
                error,
            )
        })?;
        let input = local_files::load(profile, &root, VerificationKind::Fast).await?;
        self.update_state(|state| {
            if profile_path_context_changed(state.profiles.get(&profile.id), profile) {
                return;
            }
            if let Some(runtime) = state.profile_runtime_by_id.get_mut(&profile.id) {
                let mut assessment = input.assessment.clone();
                if assessment.report.health == LocalFileHealth::Unknown
                    && runtime.applied_revision() == assessment.applied_revision.as_deref()
                {
                    if let Some(previous) = &runtime.local {
                        assessment.report = previous.report.clone();
                    }
                }
                runtime.apply_local(assessment);
                runtime.recompute_status();
            }
        });
        self.launch_queued_probe(profile);
        if let Some(target) = input
            .target
            .clone()
            .filter(|_| input.assessment.applied_revision.is_some())
        {
            // Check the target off the runtime thread. A disconnected drive
            // cannot delay metadata or the remote probe.
            let has_inventory =
                tokio::task::spawn_blocking(move || fleet_flux::has_inventory(&target))
                    .await
                    .unwrap_or(false);
            if has_inventory {
                self.update_state(|state| {
                    if profile_path_context_changed(state.profiles.get(&profile.id), profile) {
                        return;
                    }
                    if let Some(runtime) = state.profile_runtime_by_id.get_mut(&profile.id) {
                        runtime.background.installed_hint = true;
                        runtime.recompute_status();
                    }
                });
            }
        }
        local_files::inspect(input, Default::default(), local_files::Inspection::Check).await
    }

    #[cfg(not(feature = "flux"))]
    pub(crate) async fn inspect_for_play(&self, _: &Profile) -> Result<LocalInspection, ApiError> {
        Err(crate::operations::backend_unavailable())
    }
}

#[cfg(all(test, feature = "flux"))]
mod tests;

use super::reservation::{ProfileMutationGuard, Reservations};
#[cfg(any(feature = "flux", test))]
use crate::operations::events::OperationProgressEvent;
use crate::operations::events::{OperationSessionEvent, OperationSessionEventKind, OperationStage};
use crate::operations::OperationOutput;
#[cfg(feature = "flux")]
use crate::operations::{check, sync, validate};
use crate::operations::{CompletedOperation, LocalInspection};
#[cfg(any(feature = "flux", test))]
use crate::state::{apply_operation_progress, apply_operation_stage};
use crate::state::{
    ensure_profile_runtime_mut, recompute_profile_status, ActiveOperationState,
    OperationOutcomeState, OperationTerminalStatus,
};
use crate::Core;
use fleet_domain::health::{CancelResult, OperationKind};
use fleet_domain::{ApiError, Profile, ProfileId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct OperationRuntime {
    events_tx: broadcast::Sender<OperationSessionEvent>,
    sessions: Arc<Mutex<HashMap<u64, SessionRecord>>>,
    pub(super) profiles: Reservations,
}

#[derive(Clone)]
struct SessionRecord {
    profile_id: ProfileId,
    operation: OperationKind,
    cancel: CancellationToken,
    terminal_tx: watch::Sender<Option<OperationTerminal>>,
    terminal_rx: watch::Receiver<Option<OperationTerminal>>,
    seq: Arc<AtomicU64>,
}

#[derive(Clone)]
struct OperationTerminal {
    output: Option<OperationOutput>,
    error: Option<ApiError>,
    canceled: bool,
}

#[derive(Clone)]
pub(crate) struct OperationPublisher {
    #[cfg(any(feature = "flux", test))]
    core: Core,
    events_tx: broadcast::Sender<OperationSessionEvent>,
    session_id: u64,
    profile_id: ProfileId,
    operation: OperationKind,
    seq: Arc<AtomicU64>,
}

impl OperationRuntime {
    pub(crate) fn new() -> Self {
        let (events_tx, _) = broadcast::channel(1024);
        Self {
            events_tx,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            profiles: Reservations::default(),
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<OperationSessionEvent> {
        self.events_tx.subscribe()
    }

    pub(crate) async fn start(
        &self,
        core: Core,
        profile_id: ProfileId,
        operation: OperationKind,
    ) -> Result<u64, ApiError> {
        #[cfg(feature = "flux")]
        let state_root = core.profile_state_root_dir().map_err(|err| {
            ApiError::reported(
                "state_root",
                "Could not access Fleet data. Check folder permissions.",
                err,
            )
        })?;
        let (reservation, _) = self.reserve_for_action(profile_id.clone()).await?;
        let profile = self.load_profile(&core, &profile_id)?;
        let session_id = core.allocate_session_id();
        let cancel = CancellationToken::new();
        let (terminal_tx, terminal_rx) = watch::channel(None);
        let seq = Arc::new(AtomicU64::new(0));
        let record = SessionRecord {
            profile_id: profile_id.clone(),
            operation,
            cancel: cancel.clone(),
            terminal_tx: terminal_tx.clone(),
            terminal_rx,
            seq: Arc::clone(&seq),
        };
        self.sessions
            .lock()
            .unwrap()
            .insert(session_id, record.clone());

        let now = fleet_domain::time::now_unix_ms();
        core.update_state(|state| {
            let runtime = ensure_profile_runtime_mut(state, &profile_id, now);
            runtime.background.invalidate();
            runtime.background.installed_hint = false;
            runtime.active = Some(ActiveOperationState::new(session_id, operation, now));
            recompute_profile_status(state, &profile_id);
        });

        let publisher = OperationPublisher {
            #[cfg(any(feature = "flux", test))]
            core: core.clone(),
            events_tx: self.events_tx.clone(),
            session_id,
            profile_id: profile_id.clone(),
            operation,
            seq,
        };
        publisher.emit_raw(OperationSessionEventKind::Started);

        let rt = self.clone();
        tokio::spawn(async move {
            let mut out: Result<CompletedOperation, ApiError> = match operation {
                #[cfg(feature = "flux")]
                OperationKind::Check => {
                    check::check(&profile, &state_root, publisher.clone(), cancel.clone()).await
                }
                #[cfg(feature = "flux")]
                OperationKind::Validate => {
                    validate::validate(&profile, &state_root, publisher.clone(), cancel.clone())
                        .await
                }
                #[cfg(feature = "flux")]
                OperationKind::Sync => {
                    sync::sync(
                        &profile,
                        &state_root,
                        publisher.clone(),
                        cancel.clone(),
                        fleet_flux::InventoryPolicy::RebuildCorrupt,
                    )
                    .await
                }
                #[cfg(not(feature = "flux"))]
                _ => Err(crate::operations::backend_unavailable()),
            };
            // Validation installs missing content and repairs mismatches in the same session and reservation.
            // Cancellation and backend errors remain terminal, never trigger a repair.
            let validation_needs_sync = operation == OperationKind::Validate
                && matches!(&out, Ok(completed) if matches!(
                    completed.local.report.health,
                    fleet_domain::LocalFileHealth::Dirty
                        | fleet_domain::LocalFileHealth::Missing
                        | fleet_domain::LocalFileHealth::MissingDestination
                        | fleet_domain::LocalFileHealth::ExpectedStateUnavailable
                ));
            if validation_needs_sync && !cancel.is_cancelled() {
                let mut transitioned = false;
                core.update_state(|state| {
                    if cancel.is_cancelled() {
                        return;
                    }
                    transitioned = true;
                    let runtime = ensure_profile_runtime_mut(
                        state,
                        &profile.id,
                        fleet_domain::time::now_unix_ms(),
                    );
                    runtime.active = Some(ActiveOperationState::new(
                        session_id,
                        OperationKind::Sync,
                        fleet_domain::time::now_unix_ms(),
                    ));
                    recompute_profile_status(state, &profile.id);
                });
                if !transitioned {
                    rt.finish(
                        &core,
                        session_id,
                        Err(ApiError::new("canceled", "Canceled")),
                        reservation,
                    );
                    return;
                }
                if let Some(record) = rt.sessions.lock().unwrap().get_mut(&session_id) {
                    record.operation = OperationKind::Sync;
                }
                let publisher = OperationPublisher {
                    operation: OperationKind::Sync,
                    ..publisher
                };
                #[cfg(feature = "flux")]
                {
                    out = sync::sync(
                        &profile,
                        &state_root,
                        publisher,
                        cancel.clone(),
                        fleet_flux::InventoryPolicy::Preserve,
                    )
                    .await;
                }
                #[cfg(not(feature = "flux"))]
                {
                    let _ = publisher;
                    out = Err(crate::operations::backend_unavailable());
                }
            }
            rt.finish(&core, session_id, out, reservation);
        });
        Ok(session_id)
    }

    fn load_profile(&self, core: &Core, profile_id: &ProfileId) -> Result<Profile, ApiError> {
        if let Some(profile) = core.read_state(|state| state.profiles.get(profile_id).cloned()) {
            return Ok(profile);
        }
        let profiles = core
            .config_repo()
            .load_profiles()
            .map_err(|err| ApiError::reported("config", "Could not load profiles.", err))?;
        let Some(profile) = profiles
            .profiles
            .into_iter()
            .find(|profile| &profile.id == profile_id)
        else {
            return Err(ApiError::new(
                "not_found",
                "This profile is no longer available.",
            ));
        };
        core.update_state(|state| {
            state.profiles.insert(profile.id.clone(), profile.clone());
        });
        Ok(profile)
    }

    fn finish(
        &self,
        core: &Core,
        session_id: u64,
        out: Result<CompletedOperation, ApiError>,
        reservation: ProfileMutationGuard,
    ) {
        let mut reservation = Some(reservation);
        let Some(record) = self.sessions.lock().unwrap().get(&session_id).cloned() else {
            return;
        };
        let now = fleet_domain::time::now_unix_ms();
        let mut out = out;
        core.update_state(|state| {
            // Serialize the terminal decision with cancellation, including the
            // validation-to-repair boundary. The reservation outlives all workers.
            if record.cancel.is_cancelled() {
                out = Err(ApiError::new("canceled", "Canceled"));
            }
            if let Some(runtime) = state
                .profile_runtime_by_id
                .get_mut(&record.profile_id)
                .filter(|runtime| {
                    runtime
                        .active
                        .as_ref()
                        .is_some_and(|active| active.session_id == session_id)
                })
            {
                let (status, error) = match &out {
                    Ok(output) => {
                        apply_successful_output(runtime, output);
                        (OperationTerminalStatus::Succeeded, None)
                    }
                    Err(error) => {
                        invalidate_local_state_after_incomplete_operation(runtime, error);
                        if error.code == "canceled" {
                            (OperationTerminalStatus::Canceled, None)
                        } else {
                            (OperationTerminalStatus::Failed, Some(error.clone()))
                        }
                    }
                };
                runtime.active = None;
                runtime.last_operation = Some(OperationOutcomeState {
                    session_id,
                    operation: record.operation,
                    status,
                    updated_at_unix_ms: now,
                    error,
                });
            }
            recompute_profile_status(state, &record.profile_id);
            drop(reservation.take());
        });
        let (terminal, event) =
            match out.map(|completed| completed_output(record.operation, completed)) {
                Ok(output) => (
                    OperationTerminal {
                        output: Some(output.clone()),
                        error: None,
                        canceled: false,
                    },
                    OperationSessionEventKind::Finished { output },
                ),
                Err(error) if error.code == "canceled" => (
                    OperationTerminal {
                        output: None,
                        error: None,
                        canceled: true,
                    },
                    OperationSessionEventKind::Canceled,
                ),
                Err(error) => (
                    OperationTerminal {
                        output: None,
                        error: Some(error.clone()),
                        canceled: false,
                    },
                    OperationSessionEventKind::Failed { error },
                ),
            };
        let _ = record.terminal_tx.send(Some(terminal));
        self.emit_terminal_event(&record, session_id, event);
    }

    fn emit_terminal_event(
        &self,
        record: &SessionRecord,
        session_id: u64,
        kind: OperationSessionEventKind,
    ) {
        let _ = self.events_tx.send(OperationSessionEvent {
            session_id,
            profile_id: record.profile_id.clone(),
            operation: record.operation,
            timestamp_ms: fleet_domain::time::now_unix_ms(),
            seq: record.seq.fetch_add(1, Ordering::Relaxed),
            kind,
        });
    }

    pub(crate) fn cancel(&self, core: &Core, session_id: u64) -> CancelResult {
        let Some(record) = self.sessions.lock().unwrap().get(&session_id).cloned() else {
            return CancelResult::NotFound;
        };
        if record.terminal_rx.borrow().is_some() || record.cancel.is_cancelled() {
            return CancelResult::AlreadyTerminal;
        }
        let now = fleet_domain::time::now_unix_ms();
        let mut result = CancelResult::NotFound;
        core.update_state(|state| {
            if let Some(active) = state
                .profile_runtime_by_id
                .get_mut(&record.profile_id)
                .and_then(|runtime| runtime.active.as_mut())
                .filter(|active| active.session_id == session_id)
            {
                if active.progress.active_stage == OperationStage::Finalizing {
                    result = CancelResult::Finalizing;
                    return;
                }
                active.cancel_requested = true;
                active.updated_at_unix_ms = now;
                record.cancel.cancel();
                result = CancelResult::Requested;
            }
            recompute_profile_status(state, &record.profile_id);
        });
        result
    }

    pub(crate) async fn await_finished(
        &self,
        session_id: u64,
    ) -> Result<OperationOutput, ApiError> {
        let mut terminal_rx = {
            let sessions = self.sessions.lock().unwrap();
            let Some(record) = sessions.get(&session_id) else {
                return Err(ApiError::new(
                    "not_found",
                    "This operation is no longer available.",
                ));
            };
            record.terminal_rx.clone()
        };

        loop {
            if let Some(done) = terminal_rx.borrow().clone() {
                self.sessions.lock().unwrap().remove(&session_id);
                if done.canceled {
                    return Err(ApiError::new("canceled", "Canceled"));
                }
                if let Some(err) = done.error {
                    return Err(err);
                }
                if let Some(output) = done.output {
                    return Ok(output);
                }
            }
            if let Err(error) = terminal_rx.changed().await {
                self.sessions.lock().unwrap().remove(&session_id);
                return Err(ApiError::reported(
                    "internal",
                    "Could not finish the operation. Try again.",
                    error,
                ));
            }
        }
    }
}

fn apply_successful_output(
    runtime: &mut crate::state::ProfileRuntimeState,
    completed: &CompletedOperation,
) {
    runtime.apply_local(completed.local.clone());
    if let Some(report) = &completed.repo {
        runtime.background.manual_error =
            report.freshness == fleet_domain::health::RepoCheckFreshness::Error;
        if !runtime.background.manual_error {
            runtime.remote_check = Some(report.clone());
        }
    }
}

fn completed_output(operation: OperationKind, done: CompletedOperation) -> OperationOutput {
    let local = done.local.report;
    match operation {
        OperationKind::Check => OperationOutput::Check(fleet_domain::health::CheckReport {
            profile_id: local.profile_id.clone(),
            repo: done.repo.expect("Check returns repository freshness"),
            local,
        }),
        OperationKind::Validate => OperationOutput::Validate(local),
        OperationKind::Sync => OperationOutput::Sync(fleet_domain::health::SyncReport {
            profile_id: local.profile_id.clone(),
            repo: done.repo.expect("Sync records installed revision"),
            local,
        }),
    }
}

fn invalidate_local_state_after_incomplete_operation(
    runtime: &mut crate::state::ProfileRuntimeState,
    error: &ApiError,
) {
    use fleet_domain::LocalFileHealth;
    let health = match error.code.as_str() {
        super::INVENTORY_CORRUPT => LocalFileHealth::InventoryCorrupt,
        "invalid_profile" => LocalFileHealth::InvalidProfile,
        _ => LocalFileHealth::Unknown,
    };
    let local = runtime.local.get_or_insert_with(|| {
        Arc::new(LocalInspection::new(fleet_domain::LocalFileReport {
            profile_id: runtime.profile_id.clone(),
            verification: fleet_domain::VerificationKind::Fast,
            health: LocalFileHealth::Unknown,
            checked_at_unix_ms: 0,
        }))
    });
    Arc::make_mut(local).report.health = health;
}

impl OperationPublisher {
    #[cfg(any(feature = "flux", test))]
    pub(crate) fn stage(&self, stage: OperationStage) {
        self.emit_raw(OperationSessionEventKind::Stage { stage });
        let profile_id = self.profile_id.clone();
        self.core.update_state(|state| {
            let now = fleet_domain::time::now_unix_ms();
            let runtime = ensure_profile_runtime_mut(state, &profile_id, now);
            if let Some(active) = runtime
                .active
                .as_mut()
                .filter(|active| active.session_id == self.session_id && !active.cancel_requested)
            {
                apply_operation_stage(&mut active.progress, stage);
                active.updated_at_unix_ms = now;
                active.progress.last_updated_at_unix_ms = now;
            }
            recompute_profile_status(state, &profile_id);
        });
    }

    #[cfg(any(feature = "flux", test))]
    pub(crate) fn progress(&self, progress: OperationProgressEvent) {
        self.emit_raw(OperationSessionEventKind::Progress {
            progress: progress.clone(),
        });
        let profile_id = self.profile_id.clone();
        self.core.update_state(|state| {
            let now = fleet_domain::time::now_unix_ms();
            let runtime = ensure_profile_runtime_mut(state, &profile_id, now);
            if let Some(active) = runtime
                .active
                .as_mut()
                .filter(|active| active.session_id == self.session_id && !active.cancel_requested)
            {
                apply_operation_progress(&mut active.progress, &progress, now);
                active.updated_at_unix_ms = now;
            }
            recompute_profile_status(state, &profile_id);
        });
    }

    fn emit_raw(&self, kind: OperationSessionEventKind) {
        let _ = self.events_tx.send(OperationSessionEvent {
            session_id: self.session_id,
            profile_id: self.profile_id.clone(),
            operation: self.operation,
            timestamp_ms: fleet_domain::time::now_unix_ms(),
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            kind,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_successful_output, invalidate_local_state_after_incomplete_operation};
    use crate::operations::{CompletedOperation, LocalInspection};
    use crate::state::ProfileRuntimeState;
    use fleet_domain::health::{LocalFileReport, VerificationKind};
    use fleet_domain::LocalFileHealth;

    #[cfg(feature = "flux")]
    #[test]
    fn finalizing_rejects_cancel_after_a_late_progress_refresh() {
        let temp = tempfile::tempdir().unwrap();

        let core = crate::Core::new_for_test(temp.path()).unwrap();
        let runtime = core.operation_runtime();
        let cancel = tokio_util::sync::CancellationToken::new();
        let (terminal_tx, terminal_rx) = tokio::sync::watch::channel(None);
        let seq = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        runtime.sessions.lock().unwrap().insert(
            9,
            super::SessionRecord {
                profile_id: "p1".to_string(),
                operation: fleet_domain::OperationKind::Sync,
                cancel: cancel.clone(),
                terminal_tx,
                terminal_rx,
                seq: seq.clone(),
            },
        );
        core.update_state(|state| {
            crate::state::ensure_profile_runtime_mut(state, "p1", 0).active = Some(
                crate::ActiveOperationState::new(9, fleet_domain::OperationKind::Sync, 0),
            );
        });
        let publisher = super::OperationPublisher {
            core: core.clone(),
            events_tx: runtime.events_tx.clone(),
            session_id: 9,
            profile_id: "p1".to_string(),
            operation: fleet_domain::OperationKind::Sync,
            seq,
        };
        publisher.stage(crate::OperationStage::Finalizing);
        // A snapshot already captured by the refresh timer must not undo finalization.
        publisher.progress(crate::OperationProgressEvent {
            stage: crate::OperationStage::Sync,
            tracks: vec![],
            usage: Default::default(),
        });
        assert_eq!(
            runtime.cancel(&core, 9),
            fleet_domain::health::CancelResult::Finalizing
        );
        assert!(!cancel.is_cancelled());
        assert!(!core.read_state(|state| state.profile_runtime_by_id["p1"]
            .active
            .as_ref()
            .unwrap()
            .cancel_requested));
    }

    #[tokio::test]
    async fn cancellation_wins_over_a_completed_validation_before_terminal_publish() {
        let temp = tempfile::tempdir().unwrap();

        let core = crate::Core::new_for_test(temp.path()).unwrap();
        let runtime = core.operation_runtime();
        let reservation = runtime
            .reserve_for_action("p1".to_string())
            .await
            .unwrap()
            .0;
        let cancel = tokio_util::sync::CancellationToken::new();
        let (terminal_tx, terminal_rx) = tokio::sync::watch::channel(None);
        runtime.sessions.lock().unwrap().insert(
            9,
            super::SessionRecord {
                profile_id: "p1".to_string(),
                operation: fleet_domain::OperationKind::Validate,
                cancel,
                terminal_tx,
                terminal_rx: terminal_rx.clone(),
                seq: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            },
        );
        core.update_state(|state| {
            crate::state::ensure_profile_runtime_mut(state, "p1", 0).active = Some(
                crate::ActiveOperationState::new(9, fleet_domain::OperationKind::Validate, 0),
            );
        });
        assert_eq!(
            runtime.cancel(&core, 9),
            fleet_domain::health::CancelResult::Requested
        );
        assert!(runtime.reserve_for_action("p1".to_string()).await.is_err());
        let report = LocalFileReport {
            profile_id: "p1".to_string(),
            verification: VerificationKind::ByteExact,
            health: LocalFileHealth::Dirty,
            checked_at_unix_ms: 1,
        };
        runtime.finish(
            &core,
            9,
            Ok(CompletedOperation {
                local: LocalInspection::new(report),
                repo: None,
            }),
            reservation,
        );
        assert!(terminal_rx.borrow().as_ref().unwrap().canceled);
        core.read_state(|state| {
            let runtime = &state.profile_runtime_by_id["p1"];
            assert!(runtime.active.is_none());
            assert_eq!(
                runtime.local.as_ref().unwrap().report.health,
                LocalFileHealth::Unknown
            );
            assert_eq!(
                runtime.last_operation.as_ref().unwrap().status,
                crate::OperationTerminalStatus::Canceled
            );
        });
        assert!(runtime.reserve_for_action("p1".to_string()).await.is_ok());
    }

    #[test]
    fn stopping_and_obsolete_sessions_cannot_change_progress() {
        let temp = tempfile::tempdir().unwrap();

        let core = crate::Core::new_for_test(temp.path()).unwrap();
        core.update_state(|state| {
            let runtime = crate::state::ensure_profile_runtime_mut(state, "p1", 0);
            runtime.active = Some(crate::ActiveOperationState::new(
                9,
                fleet_domain::OperationKind::Sync,
                0,
            ));
        });
        let publisher = super::OperationPublisher {
            core: core.clone(),
            events_tx: core.operation_runtime().events_tx,
            session_id: 9,
            profile_id: "p1".to_string(),
            operation: fleet_domain::OperationKind::Sync,
            seq: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let progress = crate::OperationProgressEvent {
            stage: crate::OperationStage::Sync,
            tracks: vec![crate::ProgressTrack {
                kind: crate::ProgressTrackKind::LocalCheck,
                done: 50,
                total: Some(100),
                total_is_estimate: false,
            }],
            usage: Default::default(),
        };
        publisher.progress(progress.clone());
        core.update_state(|state| {
            state
                .profile_runtime_by_id
                .get_mut("p1")
                .unwrap()
                .active
                .as_mut()
                .unwrap()
                .cancel_requested = true
        });
        let late = progress;
        publisher.progress(late.clone());
        publisher.stage(crate::OperationStage::Finalizing);
        core.read_state(|state| {
            let runtime = &state.profile_runtime_by_id["p1"];
            assert_eq!(
                runtime.active.as_ref().unwrap().progress.active_stage,
                crate::OperationStage::Sync
            );
        });
        core.update_state(|state| {
            state.profile_runtime_by_id.get_mut("p1").unwrap().active = Some(
                crate::ActiveOperationState::new(10, fleet_domain::OperationKind::Sync, 0),
            )
        });
        publisher.progress(late);
        core.read_state(|state| {
            let runtime = &state.profile_runtime_by_id["p1"];
            assert_eq!(runtime.active.as_ref().unwrap().session_id, 10);
            assert_eq!(
                runtime.active.as_ref().unwrap().progress.active_stage,
                crate::OperationStage::Validating
            );
        });
    }

    fn local_report(verification: VerificationKind, health: LocalFileHealth) -> LocalFileReport {
        LocalFileReport {
            profile_id: "profile".to_string(),
            verification,
            health,
            checked_at_unix_ms: 1,
        }
    }

    #[test]
    fn failed_sync_invalidates_local_health_and_keeps_the_applied_revision() {
        let mut runtime = ProfileRuntimeState::new("profile".into(), 0);
        let mut installed = LocalInspection::new(local_report(
            VerificationKind::Materialized,
            LocalFileHealth::Clean,
        ));
        installed.applied_revision = Some("installed".into());
        runtime.apply_local(installed);
        invalidate_local_state_after_incomplete_operation(
            &mut runtime,
            &fleet_domain::ApiError::new("sync_failed", "Interrupted patch"),
        );
        assert_eq!(runtime.applied_revision(), Some("installed"));
        assert_eq!(
            runtime.local.unwrap().report.health,
            LocalFileHealth::Unknown
        );
    }

    #[test]
    fn current_result_replaces_previous_assessment_even_with_an_earlier_timestamp() {
        let mut runtime = ProfileRuntimeState::new("profile".into(), 0);
        let mut prior = local_report(VerificationKind::ByteExact, LocalFileHealth::Clean);
        prior.checked_at_unix_ms = 9000;
        runtime.apply_local(LocalInspection::new(prior));
        apply_successful_output(
            &mut runtime,
            &CompletedOperation {
                local: LocalInspection::new(local_report(
                    VerificationKind::Fast,
                    LocalFileHealth::Dirty,
                )),
                repo: None,
            },
        );
        let local = runtime.local.unwrap();
        assert_eq!(local.report.health, LocalFileHealth::Dirty);
        assert_eq!(local.report.verification, VerificationKind::Fast);
    }
}

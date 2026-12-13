use crate::operations::{OperationProgressEvent, OperationStage};
use fleet_domain::health::{
    LocalFileHealth, LocalFileReport, OperationKind, RepoCheckFreshness, RepoCheckReport,
};
use fleet_domain::OperationSessionId;
use fleet_domain::{ApiError, AppSettings, Profile, ProfileId, RepoServer};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct AppState {
    pub version: u64,
    pub settings: AppSettings,
    pub profiles: BTreeMap<ProfileId, Profile>,
    pub profile_runtime_by_id: BTreeMap<ProfileId, ProfileRuntimeState>,
}

#[derive(Clone, Debug)]
pub struct ProfileRuntimeState {
    pub profile_id: ProfileId,
    pub local: Option<Arc<LocalAssessment>>,
    pub remote_check: Option<RepoCheckReport>,
    pub active: Option<ActiveOperationState>,
    pub last_operation: Option<OperationOutcomeState>,
    pub(crate) background: BackgroundCheck,
    pub status: ProfileStatusState,
}

#[derive(Clone, Debug)]
pub struct LocalAssessment {
    pub report: LocalFileReport,
    pub applied_revision: Option<String>,
    pub servers: Vec<RepoServer>,
    pub mod_names: Vec<String>,
    #[cfg(feature = "flux")]
    pub(crate) http_hints: Option<swifty_repo::HttpCacheHints>,
}

impl LocalAssessment {
    pub(crate) fn new(report: LocalFileReport) -> Self {
        Self {
            report,
            applied_revision: None,
            servers: Vec::new(),
            mod_names: Vec::new(),
            #[cfg(feature = "flux")]
            http_hints: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct BackgroundCheck {
    /// Existing files are a reason to accept a click, never permission to launch.
    pub installed_hint: bool,
    #[cfg(feature = "flux")]
    pub probe: Option<PendingProbe>,
    pub manual_error: bool,
}

#[cfg(feature = "flux")]
#[derive(Clone, Debug)]
pub(crate) struct PendingProbe {
    pub id: u64,
    pub manual: bool,
    pub started: bool,
    pub cancel: tokio_util::sync::CancellationToken,
}

impl BackgroundCheck {
    pub(crate) fn invalidate(&mut self) {
        #[cfg(feature = "flux")]
        if let Some(probe) = self.probe.take() {
            probe.cancel.cancel();
        }
        self.manual_error = false;
    }
}

impl ProfileRuntimeState {
    pub fn new(profile_id: ProfileId, now_ms: u64) -> Self {
        let mut state = Self {
            profile_id,
            local: None,
            remote_check: None,
            active: None,
            last_operation: None,
            background: BackgroundCheck::default(),
            status: ProfileStatusState::unknown(now_ms),
        };
        state.recompute_status();
        state
    }

    pub(crate) fn apply_local(&mut self, assessment: LocalAssessment) {
        if self.applied_revision() != assessment.applied_revision.as_deref() {
            self.remote_check = None;
            self.background.manual_error = false;
            #[cfg(feature = "flux")]
            if self
                .background
                .probe
                .as_ref()
                .is_some_and(|probe| probe.started)
            {
                self.background.invalidate();
            }
        }
        self.local = Some(Arc::new(assessment));
    }

    pub(crate) fn applied_revision(&self) -> Option<&str> {
        self.local
            .as_ref()
            .and_then(|local| local.applied_revision.as_deref())
    }

    pub fn recompute_status(&mut self) {
        self.status = derive_profile_status(self);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveOperationState {
    pub session_id: OperationSessionId,
    pub operation: OperationKind,
    pub progress: ProfileOperationProgressState,
    pub cancel_requested: bool,
    pub started_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl ActiveOperationState {
    pub fn new(session_id: OperationSessionId, operation: OperationKind, now_ms: u64) -> Self {
        Self {
            session_id,
            operation,
            progress: ProfileOperationProgressState::new(operation, now_ms),
            cancel_requested: false,
            started_at_unix_ms: now_ms,
            updated_at_unix_ms: now_ms,
        }
    }

    pub fn can_cancel(&self) -> bool {
        !self.cancel_requested && self.progress.active_stage != OperationStage::Finalizing
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperationTerminalStatus {
    Succeeded,
    Failed,
    Canceled,
}

#[derive(Clone, Debug)]
pub struct OperationOutcomeState {
    pub session_id: OperationSessionId,
    pub operation: OperationKind,
    pub status: OperationTerminalStatus,
    pub updated_at_unix_ms: u64,

    pub error: Option<ApiError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ProfileStatusHeadline {
    Syncing,
    Checking,
    Validating,
    Stopping,
    UpdateAvailable,
    ReadyToPlay,
    NeedsSync,
    MissingDestination,
    ActionRequired,
    UpdateCheckFailed,
    CheckFailed,
    ValidationFailed,
    SyncFailed,
    CheckCanceled,
    ValidationCanceled,
    SyncCanceled,
    #[default]
    StatusUnknown,
}

#[derive(Clone, Debug, Default)]
pub struct ProfileActionAvailability {
    pub sync_enabled: bool,
    pub check_enabled: bool,
    pub validate_enabled: bool,
    pub reveal_enabled: bool,

    pub sync_running: bool,
    pub check_running: bool,
    pub validate_running: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileOperationProgressState {
    pub operation: OperationKind,
    pub last_updated_at_unix_ms: u64,
    pub active_stage: OperationStage,
    pub tracks: Vec<crate::operations::ProgressTrack>,
    pub usage: crate::TaskUsage,
}

impl ProfileOperationProgressState {
    pub fn new(operation: OperationKind, now_ms: u64) -> Self {
        let active_stage = OperationStage::Validating;
        Self {
            operation,
            last_updated_at_unix_ms: now_ms,
            active_stage,
            tracks: Vec::new(),
            usage: Default::default(),
        }
    }
}

/// Recovery intent derived by core; Launch/Join use `can_launch` independently.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProfilePrimaryAction {
    #[default]
    None,
    CheckForUpdates,
    Sync,
    Repair,
    Update,
    FixProfile,
}

#[derive(Clone, Debug)]
pub struct ProfileStatusState {
    pub headline: ProfileStatusHeadline,
    pub primary_action: ProfilePrimaryAction,
    pub actions: ProfileActionAvailability,
    pub local_health: LocalFileHealth,
    pub repo_freshness: Option<RepoCheckFreshness>,
    pub has_error: bool,
    pub last_check_ms: u64,
    pub can_launch: bool,
    pub can_join: bool,
    pub manual_check_failed: bool,
}

impl ProfileStatusState {
    pub fn unknown(now_ms: u64) -> Self {
        Self {
            headline: ProfileStatusHeadline::StatusUnknown,
            primary_action: ProfilePrimaryAction::CheckForUpdates,
            actions: ProfileActionAvailability {
                check_enabled: true,
                validate_enabled: true,
                sync_enabled: true,
                ..ProfileActionAvailability::default()
            },
            local_health: LocalFileHealth::Unknown,
            repo_freshness: None,
            has_error: false,
            last_check_ms: now_ms,
            can_launch: false,
            can_join: false,
            manual_check_failed: false,
        }
    }
}

pub fn ensure_profile_runtime_mut<'a>(
    state: &'a mut AppState,
    profile_id: &str,
    now_ms: u64,
) -> &'a mut ProfileRuntimeState {
    state
        .profile_runtime_by_id
        .entry(profile_id.to_string())
        .or_insert_with(|| ProfileRuntimeState::new(profile_id.to_string(), now_ms))
}

pub fn recompute_profile_status(state: &mut AppState, profile_id: &str) {
    if let Some(runtime) = state.profile_runtime_by_id.get_mut(profile_id) {
        runtime.recompute_status();
    }
}

fn derive_profile_status(runtime: &ProfileRuntimeState) -> ProfileStatusState {
    let local_health = runtime
        .local
        .as_ref()
        .map_or(LocalFileHealth::Unknown, |local| {
            local.report.health.clone()
        });
    let remote = runtime
        .remote_check
        .as_ref()
        .filter(|report| report.local_revision.as_deref() == runtime.applied_revision());
    let repo_freshness = remote.map(|report| report.freshness.clone());
    let last_check_ms = runtime
        .local
        .as_ref()
        .map(|local| local.report.checked_at_unix_ms)
        .into_iter()
        .chain(remote.map(|report| report.checked_at_unix_ms))
        .max()
        .unwrap_or(0);

    let active_operation = runtime.active.as_ref().map(|operation| operation.operation);
    let operation_active = active_operation.is_some();
    let exclusive_operation_active = matches!(
        active_operation,
        Some(OperationKind::Validate | OperationKind::Sync)
    );

    let sync_running = matches!(active_operation, Some(OperationKind::Sync));
    let check_running = matches!(active_operation, Some(OperationKind::Check));
    let validate_running = matches!(active_operation, Some(OperationKind::Validate));
    let cancel_requested = runtime
        .active
        .as_ref()
        .is_some_and(|active| active.cancel_requested);
    let can_run_actions = !operation_active;
    let invalid_profile = local_health == LocalFileHealth::InvalidProfile;
    let repo_check_failed = runtime.background.manual_error;
    let failed_operation = runtime.last_operation.as_ref().and_then(|outcome| {
        (outcome.status == OperationTerminalStatus::Failed).then_some(outcome.operation)
    });
    let check_failed = failed_operation == Some(OperationKind::Check);
    let validation_failed = failed_operation == Some(OperationKind::Validate);
    let sync_failed = failed_operation == Some(OperationKind::Sync);
    let canceled_operation = runtime.last_operation.as_ref().and_then(|outcome| {
        (outcome.status == OperationTerminalStatus::Canceled).then_some(outcome.operation)
    });

    let headline = if cancel_requested {
        ProfileStatusHeadline::Stopping
    } else if sync_running {
        ProfileStatusHeadline::Syncing
    } else if validate_running {
        ProfileStatusHeadline::Validating
    } else if check_running {
        ProfileStatusHeadline::Checking
    } else if invalid_profile {
        ProfileStatusHeadline::ActionRequired
    } else if check_failed {
        ProfileStatusHeadline::CheckFailed
    } else if validation_failed {
        ProfileStatusHeadline::ValidationFailed
    } else if sync_failed {
        ProfileStatusHeadline::SyncFailed
    } else if canceled_operation == Some(OperationKind::Check) {
        ProfileStatusHeadline::CheckCanceled
    } else if canceled_operation == Some(OperationKind::Validate) {
        ProfileStatusHeadline::ValidationCanceled
    } else if canceled_operation == Some(OperationKind::Sync) {
        ProfileStatusHeadline::SyncCanceled
    } else if repo_check_failed {
        ProfileStatusHeadline::UpdateCheckFailed
    } else if local_health == LocalFileHealth::Clean
        && matches!(repo_freshness, Some(RepoCheckFreshness::UpdateAvailable))
    {
        ProfileStatusHeadline::UpdateAvailable
    } else {
        match local_health {
            LocalFileHealth::Clean => ProfileStatusHeadline::ReadyToPlay,
            LocalFileHealth::MissingDestination => ProfileStatusHeadline::MissingDestination,
            LocalFileHealth::Missing
            | LocalFileHealth::Dirty
            | LocalFileHealth::ExpectedStateUnavailable
            | LocalFileHealth::InventoryUnavailable
            | LocalFileHealth::InventoryCorrupt => ProfileStatusHeadline::NeedsSync,
            LocalFileHealth::InvalidProfile => ProfileStatusHeadline::ActionRequired,
            LocalFileHealth::Unknown => ProfileStatusHeadline::StatusUnknown,
        }
    };

    let primary_action = if operation_active {
        ProfilePrimaryAction::None
    } else if invalid_profile {
        ProfilePrimaryAction::FixProfile
    } else if matches!(
        local_health,
        LocalFileHealth::Dirty | LocalFileHealth::Missing | LocalFileHealth::InventoryCorrupt
    ) {
        ProfilePrimaryAction::Repair
    } else if matches!(
        local_health,
        LocalFileHealth::MissingDestination
            | LocalFileHealth::ExpectedStateUnavailable
            | LocalFileHealth::InventoryUnavailable
    ) {
        ProfilePrimaryAction::Sync
    } else if local_health == LocalFileHealth::Clean
        && repo_freshness == Some(RepoCheckFreshness::UpdateAvailable)
    {
        ProfilePrimaryAction::Update
    } else if sync_failed || canceled_operation == Some(OperationKind::Sync) {
        ProfilePrimaryAction::Sync
    } else {
        ProfilePrimaryAction::CheckForUpdates
    };

    let provisional = local_health == LocalFileHealth::Unknown && runtime.background.installed_hint;
    let can_launch = !exclusive_operation_active
        && !invalid_profile
        && (local_health == LocalFileHealth::Clean || provisional);
    let can_join = can_launch
        && runtime
            .local
            .as_ref()
            .is_some_and(|local| crate::features::arma3::has_join_server(&local.servers));
    let actions = ProfileActionAvailability {
        sync_enabled: can_run_actions && !invalid_profile,
        check_enabled: can_run_actions && !invalid_profile,
        validate_enabled: can_run_actions && !invalid_profile,
        reveal_enabled: can_launch
            || !matches!(
                local_health,
                LocalFileHealth::Unknown
                    | LocalFileHealth::InvalidProfile
                    | LocalFileHealth::MissingDestination
            ),
        sync_running,
        check_running,
        validate_running,
    };

    ProfileStatusState {
        headline,
        primary_action,
        actions,
        local_health,
        repo_freshness,
        has_error: invalid_profile
            || runtime.background.manual_error
            || repo_check_failed
            || check_failed
            || validation_failed
            || sync_failed,
        last_check_ms,
        can_launch,
        can_join,
        manual_check_failed: runtime.background.manual_error,
    }
}

pub fn apply_operation_progress(
    progress_state: &mut ProfileOperationProgressState,
    progress: &OperationProgressEvent,
    now_ms: u64,
) {
    progress_state.last_updated_at_unix_ms = now_ms;
    if progress_state.active_stage != OperationStage::Finalizing {
        progress_state.active_stage = progress.stage;
    }
    progress_state.tracks = progress.tracks.clone();
    progress_state.usage = progress.usage.clone();
}

#[cfg(any(feature = "flux", test))]
pub(crate) fn apply_operation_stage(
    progress_state: &mut ProfileOperationProgressState,
    stage: OperationStage,
) {
    if progress_state.active_stage != OperationStage::Finalizing {
        progress_state.active_stage = stage;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_operation_progress, apply_operation_stage, derive_profile_status,
        ensure_profile_runtime_mut, AppState, OperationOutcomeState, OperationTerminalStatus,
        ProfileOperationProgressState, ProfilePrimaryAction, ProfileStatusHeadline,
    };
    use crate::operations::{OperationProgressEvent, OperationStage};
    use fleet_domain::health::{
        LocalFileHealth, LocalFileReport, OperationKind, RepoCheckFreshness, RepoCheckReport,
    };
    use fleet_domain::Profile;

    #[test]
    fn finalization_keeps_patch_progress_visible() {
        let mut progress = ProfileOperationProgressState::new(OperationKind::Sync, 0);
        apply_operation_progress(
            &mut progress,
            &OperationProgressEvent {
                stage: OperationStage::Sync,
                tracks: vec![crate::ProgressTrack {
                    kind: crate::ProgressTrackKind::LocalCheck,
                    done: 100,
                    total: Some(100),
                    total_is_estimate: false,
                }],
                usage: Default::default(),
            },
            1,
        );
        apply_operation_stage(&mut progress, OperationStage::Finalizing);
        assert_eq!(progress.active_stage, OperationStage::Finalizing);
        assert_eq!(progress.tracks[0].done, 100);
    }

    #[test]
    fn missing_destination_recommends_sync_and_keeps_launch_blocked() {
        let mut state = AppState::default();
        state.profiles.insert(
            "p1".to_string(),
            Profile {
                id: "p1".to_string(),
                name: "Profile".to_string(),
                source: "https://example.com/repo.json".to_string(),
                destination: "/tmp/profile".to_string(),
                ..Default::default()
            },
        );

        let runtime = ensure_profile_runtime_mut(&mut state, "p1", 1);
        runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
            profile_id: "p1".to_string(),
            verification: fleet_domain::VerificationKind::Fast,
            health: LocalFileHealth::MissingDestination,
            checked_at_unix_ms: 1,
        }));

        let status = derive_profile_status(state.profile_runtime_by_id.get("p1").expect("runtime"));
        assert_eq!(status.headline, ProfileStatusHeadline::MissingDestination);
        assert!(status.actions.sync_enabled);
        assert_eq!(status.primary_action, ProfilePrimaryAction::Sync);
        assert!(!status.can_launch);
        assert!(!status.has_error);

        let runtime = ensure_profile_runtime_mut(&mut state, "p1", 2);
        runtime.remote_check = Some(RepoCheckReport {
            profile_id: "p1".to_string(),
            local_revision: Some("installed".to_string()),
            remote_revision: Some("installed".to_string()),
            freshness: RepoCheckFreshness::UpToDate,
            checked_at_unix_ms: 2,
        });
        assert_eq!(
            derive_profile_status(runtime).primary_action,
            ProfilePrimaryAction::Sync
        );
    }

    #[test]
    fn damaged_inventory_after_validate_offers_explicit_repair() {
        let mut runtime = super::ProfileRuntimeState::new("profile".to_owned(), 0);
        runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
            profile_id: "profile".into(),
            verification: fleet_domain::VerificationKind::ByteExact,
            health: LocalFileHealth::InventoryCorrupt,
            checked_at_unix_ms: 1,
        }));
        runtime.last_operation = Some(OperationOutcomeState {
            session_id: 1,
            operation: OperationKind::Validate,
            status: OperationTerminalStatus::Failed,
            updated_at_unix_ms: 1,
            error: Some(crate::ApiError::new(
                crate::operations::INVENTORY_CORRUPT,
                "damaged inventory",
            )),
        });
        let status = derive_profile_status(&runtime);
        assert_eq!(status.headline, ProfileStatusHeadline::ValidationFailed);
        assert_eq!(status.local_health, LocalFileHealth::InventoryCorrupt);
        assert_eq!(status.primary_action, ProfilePrimaryAction::Repair);
        assert!(!status.can_launch);
    }

    #[test]
    fn installed_profile_distinguishes_absent_inventory_from_damage() {
        let mut runtime = super::ProfileRuntimeState::new("profile".to_owned(), 0);
        runtime.remote_check = Some(RepoCheckReport {
            profile_id: "profile".to_owned(),
            local_revision: Some("installed".to_owned()),
            remote_revision: Some("installed".to_owned()),
            freshness: RepoCheckFreshness::UpToDate,
            checked_at_unix_ms: 1,
        });
        for (health, expected) in [
            (
                LocalFileHealth::InventoryUnavailable,
                ProfilePrimaryAction::Sync,
            ),
            (
                LocalFileHealth::InventoryCorrupt,
                ProfilePrimaryAction::Repair,
            ),
        ] {
            runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
                profile_id: "profile".to_owned(),
                verification: fleet_domain::VerificationKind::Fast,
                health,
                checked_at_unix_ms: 1,
            }));
            let status = derive_profile_status(&runtime);
            assert_eq!(status.primary_action, expected);
            assert!(status.actions.sync_enabled);
            assert!(!status.can_launch);
        }
    }

    #[test]
    fn missing_files_take_priority_over_a_remote_update() {
        let mut state = AppState::default();
        state.profiles.insert(
            "p1".to_string(),
            Profile {
                id: "p1".to_string(),
                name: "Profile".to_string(),
                source: "https://example.com/repo.json".to_string(),
                destination: "/tmp/profile".to_string(),
                ..Default::default()
            },
        );

        let runtime = ensure_profile_runtime_mut(&mut state, "p1", 1);
        runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
            profile_id: "p1".to_string(),
            verification: fleet_domain::VerificationKind::Fast,
            health: LocalFileHealth::Dirty,
            checked_at_unix_ms: 1,
        }));
        runtime.remote_check = Some(RepoCheckReport {
            profile_id: "p1".to_string(),
            local_revision: Some("old".to_string()),
            remote_revision: Some("new".to_string()),
            freshness: RepoCheckFreshness::UpdateAvailable,
            checked_at_unix_ms: 1,
        });

        let status = derive_profile_status(state.profile_runtime_by_id.get("p1").expect("runtime"));
        assert_eq!(status.headline, ProfileStatusHeadline::NeedsSync);
        assert_eq!(status.primary_action, ProfilePrimaryAction::Repair);
        assert!(!status.can_launch);
    }

    #[test]
    fn clean_profiles_offer_check_and_new_versions_offer_update() {
        let mut runtime = super::ProfileRuntimeState::new("p1".to_string(), 0);
        runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
            profile_id: "p1".to_string(),
            verification: fleet_domain::VerificationKind::Fast,
            health: LocalFileHealth::Clean,
            checked_at_unix_ms: 1,
        }));
        assert_eq!(
            derive_profile_status(&runtime).primary_action,
            ProfilePrimaryAction::CheckForUpdates
        );
        std::sync::Arc::make_mut(runtime.local.as_mut().unwrap()).applied_revision =
            Some("old".into());
        runtime.remote_check = Some(RepoCheckReport {
            profile_id: "p1".to_string(),
            local_revision: Some("old".to_string()),
            remote_revision: Some("new".to_string()),
            freshness: RepoCheckFreshness::UpdateAvailable,
            checked_at_unix_ms: 1,
        });
        assert_eq!(
            derive_profile_status(&runtime).primary_action,
            ProfilePrimaryAction::Update
        );
    }

    #[test]
    fn failed_remote_probe_does_not_hide_a_detected_local_repair() {
        let mut runtime = super::ProfileRuntimeState::new("p1".to_string(), 0);
        runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
            profile_id: "p1".to_string(),
            verification: fleet_domain::VerificationKind::Fast,
            health: LocalFileHealth::Dirty,
            checked_at_unix_ms: 1,
        }));
        runtime.remote_check = Some(RepoCheckReport {
            profile_id: "p1".to_string(),
            local_revision: Some("installed".to_string()),
            remote_revision: None,
            freshness: RepoCheckFreshness::Error,
            checked_at_unix_ms: 1,
        });
        assert_eq!(
            derive_profile_status(&runtime).primary_action,
            ProfilePrimaryAction::Repair
        );
    }

    #[test]
    fn sync_running_uses_syncing_headline() {
        let mut state = AppState::default();
        state.profiles.insert(
            "p1".to_string(),
            Profile {
                id: "p1".to_string(),
                name: "Profile".to_string(),
                source: "https://example.com/repo.json".to_string(),
                destination: "/tmp/profile".to_string(),
                ..Default::default()
            },
        );

        let runtime = ensure_profile_runtime_mut(&mut state, "p1", 1);
        runtime.active = Some(super::ActiveOperationState::new(
            1,
            fleet_domain::health::OperationKind::Sync,
            1,
        ));

        let status = derive_profile_status(state.profile_runtime_by_id.get("p1").expect("runtime"));
        assert_eq!(status.headline, ProfileStatusHeadline::Syncing);
    }

    #[test]
    fn cancellation_request_immediately_exposes_stopping_state() {
        let mut runtime = super::ProfileRuntimeState::new("p1".to_string(), 1);
        let mut active = super::ActiveOperationState::new(1, OperationKind::Sync, 1);
        active.cancel_requested = true;
        runtime.active = Some(active);

        let status = derive_profile_status(&runtime);

        assert_eq!(status.headline, ProfileStatusHeadline::Stopping);

        assert!(!status.can_launch);
    }

    #[test]
    fn user_story_validation_running_is_visible_and_blocks_launch() {
        let mut state = AppState::default();
        state.profiles.insert(
            "p1".to_string(),
            Profile {
                id: "p1".to_string(),
                name: "Profile".to_string(),
                source: "https://example.com/repo.json".to_string(),
                destination: "/tmp/profile".to_string(),
                ..Default::default()
            },
        );
        let runtime = ensure_profile_runtime_mut(&mut state, "p1", 1);
        runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
            profile_id: "p1".to_string(),
            verification: fleet_domain::VerificationKind::Fast,
            health: LocalFileHealth::Clean,
            checked_at_unix_ms: 1,
        }));
        runtime.active = Some(super::ActiveOperationState::new(
            1,
            OperationKind::Validate,
            1,
        ));

        let status = derive_profile_status(state.profile_runtime_by_id.get("p1").expect("runtime"));

        assert_eq!(status.headline, ProfileStatusHeadline::Validating);
        assert!(status.actions.validate_running);
        assert!(!status.can_launch);
    }

    #[test]
    fn user_story_byte_corruption_is_represented_as_repairable_local_state() {
        let mut state = AppState::default();
        state.profiles.insert(
            "p1".to_string(),
            Profile {
                id: "p1".to_string(),
                name: "Profile".to_string(),
                source: "https://example.com/repo.json".to_string(),
                destination: "/tmp/profile".to_string(),
                ..Default::default()
            },
        );
        let runtime = ensure_profile_runtime_mut(&mut state, "p1", 1);
        runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
            profile_id: "p1".to_string(),
            verification: fleet_domain::VerificationKind::ByteExact,
            health: LocalFileHealth::Dirty,
            checked_at_unix_ms: 1,
        }));

        let status = derive_profile_status(state.profile_runtime_by_id.get("p1").expect("runtime"));

        assert_eq!(status.headline, ProfileStatusHeadline::NeedsSync);
        assert!(status.actions.sync_enabled);
        assert_eq!(status.primary_action, ProfilePrimaryAction::Repair);
        assert!(!status.can_launch);
    }

    #[test]
    fn passive_checks_do_not_block_launch_when_inventory_is_launchable() {
        let mut state = AppState::default();
        state.profiles.insert(
            "p1".to_string(),
            Profile {
                id: "p1".to_string(),
                name: "Profile".to_string(),
                source: "https://example.com/repo.json".to_string(),
                destination: "/tmp/profile".to_string(),
                ..Default::default()
            },
        );

        let runtime = ensure_profile_runtime_mut(&mut state, "p1", 1);
        runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
            profile_id: "p1".to_string(),
            verification: fleet_domain::VerificationKind::Fast,
            health: LocalFileHealth::Clean,
            checked_at_unix_ms: 1,
        }));
        runtime.active = Some(super::ActiveOperationState::new(1, OperationKind::Check, 1));

        let status = derive_profile_status(state.profile_runtime_by_id.get("p1").expect("runtime"));
        assert!(status.can_launch);
    }

    #[test]
    fn user_story_background_check_does_not_block_launch_before_it_finishes() {
        let mut state = AppState::default();
        state.profiles.insert(
            "p1".to_string(),
            Profile {
                id: "p1".to_string(),
                name: "Profile".to_string(),
                source: "https://example.invalid/repo.json".to_string(),
                destination: "target".to_string(),
                ..Profile::default()
            },
        );
        let runtime = ensure_profile_runtime_mut(&mut state, "p1", 1);
        assert!(!derive_profile_status(runtime).can_launch);
        runtime.background.installed_hint = true;
        let status = derive_profile_status(runtime);
        assert!(status.can_launch && !status.can_join);
        assert!(runtime.active.is_none());
        assert_eq!(status.local_health, LocalFileHealth::Unknown);
        let mut installed = super::LocalAssessment::new(LocalFileReport {
            profile_id: "p1".into(),
            verification: fleet_domain::VerificationKind::Fast,
            health: LocalFileHealth::Unknown,
            checked_at_unix_ms: 2,
        });
        installed.servers.push(fleet_domain::RepoServer {
            address: "127.0.0.1".into(),
            port: 2302,
            password: String::new(),
        });
        runtime.apply_local(installed);
        assert!(derive_profile_status(runtime).can_join);
    }

    #[test]
    fn user_story_failed_operations_replace_stale_ready_and_block_launch() {
        let mut state = AppState::default();
        state.profiles.insert(
            "p1".to_string(),
            Profile {
                id: "p1".to_string(),
                name: "Profile".to_string(),
                source: "https://example.com/repo.json".to_string(),
                destination: "/tmp/profile".to_string(),
                ..Default::default()
            },
        );
        let runtime = ensure_profile_runtime_mut(&mut state, "p1", 1);
        runtime.apply_local(super::LocalAssessment::new(LocalFileReport {
            profile_id: "p1".to_string(),
            verification: fleet_domain::VerificationKind::Fast,
            health: LocalFileHealth::Unknown,
            checked_at_unix_ms: 1,
        }));

        for (operation, expected) in [
            (OperationKind::Check, ProfileStatusHeadline::CheckFailed),
            (
                OperationKind::Validate,
                ProfileStatusHeadline::ValidationFailed,
            ),
            (OperationKind::Sync, ProfileStatusHeadline::SyncFailed),
        ] {
            runtime.last_operation = Some(OperationOutcomeState {
                session_id: 1,
                operation,
                status: OperationTerminalStatus::Failed,
                updated_at_unix_ms: 2,

                error: Some(crate::ApiError::new("read_failed", "read failed")),
            });

            let status = derive_profile_status(runtime);
            assert_eq!(status.headline, expected);
            assert_eq!(
                status.primary_action,
                if operation == OperationKind::Sync {
                    ProfilePrimaryAction::Sync
                } else {
                    ProfilePrimaryAction::CheckForUpdates
                }
            );
            assert!(status.has_error);
            assert!(!status.can_launch);
        }
    }
}

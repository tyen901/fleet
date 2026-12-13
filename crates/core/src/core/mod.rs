mod await_session;
mod profile_checks;
mod runtime;

use crate::operations::{OperationRuntime, OperationSessionEvent};
use crate::state::{ensure_profile_runtime_mut, AppState};
use crate::storage::ConfigRepo;
use fleet_domain::health::{CancelResult, OperationKind};
use fleet_domain::{ApiError, ProfileId};
use runtime::StartupPolicy;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex};

#[derive(Clone)]
pub struct Core {
    policy: StartupPolicy,
    pub(crate) inner: Arc<CoreInner>,
}

pub(crate) struct CoreInner {
    operations: OperationRuntime,
    next_session_id: AtomicU64,
    config: Arc<ConfigRepo>,
    pub(crate) settings_save_lock: AsyncMutex<()>,
    state: Mutex<AppState>,
    state_tx: watch::Sender<AppState>,
}

impl Core {
    pub fn spawn_threaded(config_root: Option<std::path::PathBuf>) -> anyhow::Result<Self> {
        let core = Self::new(config_root, StartupPolicy::Desktop)?;
        runtime::spawn_threaded(core.clone());
        Ok(core)
    }

    pub async fn new_in_current_runtime_for_command(
        config_root: Option<std::path::PathBuf>,
    ) -> anyhow::Result<Self> {
        let core = Self::new(config_root, StartupPolicy::ExplicitCommand)?;
        core.replace_state(runtime::initial_state(&core).await);
        Ok(core)
    }

    pub(crate) fn is_desktop(&self) -> bool {
        matches!(self.policy, StartupPolicy::Desktop)
    }

    pub fn profile_state_root_dir(&self) -> anyhow::Result<std::path::PathBuf> {
        self.inner.config.profile_state_root_dir()
    }

    pub fn subscribe_state(&self) -> watch::Receiver<AppState> {
        self.inner.state_tx.subscribe()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<OperationSessionEvent> {
        self.inner.operations.subscribe()
    }

    pub(crate) fn operation_runtime(&self) -> OperationRuntime {
        self.inner.operations.clone()
    }

    pub(crate) fn config_repo(&self) -> Arc<ConfigRepo> {
        self.inner.config.clone()
    }

    pub(crate) fn update_state<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut AppState) -> R,
    {
        let mut guard = self.inner.state.lock().unwrap();
        let result = f(&mut guard);
        publish_state(&mut guard, &self.inner.state_tx);
        result
    }

    pub(crate) fn read_state<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&AppState) -> R,
    {
        let guard = self.inner.state.lock().unwrap();
        f(&guard)
    }

    pub(crate) fn replace_state(&self, state: AppState) {
        let mut guard = self.inner.state.lock().unwrap();
        *guard = state;
        publish_state(&mut guard, &self.inner.state_tx);
    }

    fn new(config_root: Option<std::path::PathBuf>, policy: StartupPolicy) -> anyhow::Result<Self> {
        let config = Arc::new(ConfigRepo::new(config_root)?);
        let operations = OperationRuntime::new();
        let (state_tx, _state_rx) = watch::channel(AppState::default());
        let state = Mutex::new(AppState::default());

        Ok(Self {
            policy,
            inner: Arc::new(CoreInner {
                operations,
                next_session_id: AtomicU64::new(1),
                config,
                settings_save_lock: AsyncMutex::new(()),
                state,
                state_tx,
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(root: &std::path::Path) -> anyhow::Result<Self> {
        Self::new(Some(root.to_path_buf()), StartupPolicy::Desktop)
    }

    pub(crate) fn allocate_session_id(&self) -> u64 {
        self.inner.next_session_id.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn start_operation(
        &self,
        profile_id: ProfileId,
        operation: OperationKind,
    ) -> Result<u64, ApiError> {
        self.ensure_profile_loaded_for_start(&profile_id).await?;
        self.operation_runtime()
            .start(self.clone(), profile_id, operation)
            .await
    }

    pub fn cancel_session(&self, session_id: u64) -> Result<CancelResult, ApiError> {
        Ok(self.operation_runtime().cancel(self, session_id))
    }

    async fn ensure_profile_loaded_for_start(&self, profile_id: &str) -> Result<(), ApiError> {
        if self.read_state(|state| state.profiles.contains_key(profile_id)) {
            return Ok(());
        }

        let profile_id_owned = profile_id.to_string();
        let profile = self
            .load_profile(&profile_id_owned)
            .await
            .map_err(|e| ApiError::reported("not_found", "Could not load the profile.", e))?;

        let profile_id_owned = profile.id.clone();
        let profile_for_state = profile.clone();
        self.update_state(|state| {
            state
                .profiles
                .insert(profile_id_owned.clone(), profile_for_state);
            let now = fleet_domain::time::now_unix_ms();
            let _ = ensure_profile_runtime_mut(state, &profile_id_owned, now);
            if let Some(runtime) = state.profile_runtime_by_id.get_mut(&profile_id_owned) {
                runtime.recompute_status();
            }
        });
        Ok(())
    }
}

pub(crate) fn publish_state(state: &mut AppState, state_tx: &watch::Sender<AppState>) {
    state.version = state.version.wrapping_add(1);
    state_tx.send_replace(state.clone());
}

pub(crate) async fn run_config_blocking<T>(
    repo: Arc<ConfigRepo>,
    f: impl FnOnce(&ConfigRepo) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || f(&repo)).await?
}

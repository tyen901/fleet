use super::Core;
use crate::state::AppState;
use std::collections::BTreeMap;
use tracing::warn;

#[derive(Clone, Copy)]
pub(crate) enum StartupPolicy {
    Desktop,
    ExplicitCommand,
}

pub(crate) fn spawn_threaded(core: Core) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async move { run_core_loop(core).await });
    });
}

pub(crate) fn spawn_in_current(core: Core) {
    tokio::spawn(async move { run_core_loop(core).await });
}

async fn run_core_loop(core: Core) {
    let initial = match load_initial_state(&core).await {
        Ok(state) => state,
        Err(err) => {
            warn!(error = %err, "failed to load initial state; using defaults");
            AppState::default()
        }
    };
    let profile_ids: Vec<_> = initial.profiles.keys().cloned().collect();
    let auto_check_on_startup = initial.settings.startup.auto_check_profiles_on_startup;
    core.replace_state(initial);

    if core.is_desktop() {
        for profile_id in profile_ids {
            core.start_profile_checks(&profile_id, auto_check_on_startup);
        }
    }

    // Keep the core Tokio runtime alive for background work spawned above.
    std::future::pending::<()>().await;
}

pub(super) async fn load_initial_state(core: &Core) -> anyhow::Result<AppState> {
    let profiles_cfg =
        super::run_config_blocking(core.config_repo(), |c| c.load_profiles()).await?;
    let settings = core.load_settings().await?;
    let mut profiles = BTreeMap::new();
    for p in profiles_cfg.profiles {
        profiles.insert(p.id.clone(), p);
    }

    let now = fleet_domain::time::now_unix_ms();
    let mut profile_runtime_by_id = BTreeMap::new();
    for profile_id in profiles.keys() {
        let runtime = crate::state::ProfileRuntimeState::new(profile_id.clone(), now);
        profile_runtime_by_id.insert(profile_id.clone(), runtime);
    }

    Ok(AppState {
        version: 0,
        settings,
        profiles,
        profile_runtime_by_id,
    })
}

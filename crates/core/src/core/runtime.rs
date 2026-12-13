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

async fn run_core_loop(core: Core) {
    let initial = initial_state(&core).await;
    let profile_ids: Vec<_> = initial.profiles.keys().cloned().collect();
    let auto_check_on_startup = initial.settings.startup.auto_check_profiles_on_startup;
    core.replace_state(initial);

    for profile_id in profile_ids {
        core.start_profile_checks(&profile_id, auto_check_on_startup);
    }

    // Keep the core Tokio runtime alive for background work spawned above.
    std::future::pending::<()>().await;
}

pub(super) async fn initial_state(core: &Core) -> AppState {
    match load_initial_state(core).await {
        Ok(state) => state,
        Err(err) => {
            warn!(error = %err, "failed to load initial state; using defaults");
            AppState::default()
        }
    }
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
    for (profile_id, profile) in &profiles {
        let mut runtime = crate::state::ProfileRuntimeState::new(profile_id.clone(), now);
        if fleet_domain::validated_repo_url(&profile.source).is_err()
            || profile.dest_path().is_err()
        {
            runtime.apply_local(crate::LocalAssessment::new(crate::LocalFileReport {
                profile_id: profile_id.clone(),
                verification: crate::VerificationKind::Fast,
                health: crate::LocalFileHealth::InvalidProfile,
                checked_at_unix_ms: now,
            }));
            runtime.recompute_status();
        }
        profile_runtime_by_id.insert(profile_id.clone(), runtime);
    }

    Ok(AppState {
        version: 0,
        settings,
        profiles,
        profile_runtime_by_id,
    })
}

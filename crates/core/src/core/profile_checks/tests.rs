use super::*;
use crate::{AppState, ProfileRuntimeState, ProfilesConfig};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, Duration};

const ID: &str = "pack";
const WAIT: Duration = Duration::from_secs(10);

async fn request(listener: &TcpListener) -> TcpStream {
    let (mut socket, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let mut request = Vec::new();
    timeout(WAIT, async {
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
    })
    .await
    .unwrap();
    assert!(request.starts_with(b"GET /repo.json "));
    socket
}

async fn respond(mut socket: TcpStream, body: &str) {
    let reply = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    socket.write_all(reply.as_bytes()).await.unwrap();
}

fn manifest(version: &str) -> String {
    serde_json::json!({
        "repoName": "Test", "checksum": version.repeat(40), "requiredMods": [],
        "servers": [{"name": "Local","address": "127.0.0.1", "port": 2302, "password": "", "battleEye": false}]
    }).to_string()
}

fn profile_core(root: &Path, server: &TcpListener) -> (Core, Profile) {
    let core = Core::new_for_test(root).unwrap();
    let profile = Profile {
        id: ID.into(),
        name: "Test".into(),
        source: format!("http://{}/repo.json", server.local_addr().unwrap()),
        destination: root.join("pack").display().to_string(),
        ..Default::default()
    };
    core.config_repo()
        .save_profiles(&ProfilesConfig {
            profiles: vec![profile.clone()],
        })
        .unwrap();
    let mut state = AppState::default();
    state.profiles.insert(ID.into(), profile.clone());
    state
        .profile_runtime_by_id
        .insert(ID.into(), ProfileRuntimeState::new(ID.into(), 0));
    core.replace_state(state);
    (core, profile)
}

async fn wait_for(core: &Core, ready: impl Fn(&ProfileRuntimeState) -> bool) {
    let mut state = core.subscribe_state();
    timeout(
        WAIT,
        state.wait_for(|snapshot| ready(&snapshot.profile_runtime_by_id[ID])),
    )
    .await
    .expect("profile state did not settle")
    .unwrap();
}

#[tokio::test]
async fn manual_check_shares_probe_and_keeps_the_last_confirmation_on_failure() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (core, profile) = profile_core(root.path(), &listener);
    let sync = core
        .start_operation(ID.into(), OperationKind::Sync)
        .await
        .unwrap();
    respond(request(&listener).await, &manifest("0")).await;
    timeout(WAIT, core.await_finished(sync))
        .await
        .unwrap()
        .unwrap();
    core.replace_state(
        crate::core::runtime::load_initial_state(&core)
            .await
            .unwrap(),
    );
    core.start_profile_checks(ID, true);
    let pending = request(&listener).await;
    let probe_id = || {
        core.read_state(|s| {
            s.profile_runtime_by_id[ID]
                .background
                .probe
                .as_ref()
                .unwrap()
                .id
        })
    };
    let first = probe_id();
    respond(pending, "invalid").await;
    wait_for(&core, |r| {
        r.background.probe.is_none() && r.status.can_launch
    })
    .await;
    core.update_state(|s| {
        let runtime = s.profile_runtime_by_id.get_mut(ID).unwrap();
        assert!(!runtime.status.manual_check_failed);
        assert!(runtime.remote_check.is_none());
        runtime.remote_check = Some(RepoCheckReport {
            profile_id: ID.into(),
            local_revision: runtime.applied_revision().map(str::to_owned),
            remote_revision: Some("new".into()),
            freshness: RepoCheckFreshness::UpdateAvailable,
            checked_at_unix_ms: 1,
        });
    });
    core.start_profile_checks(ID, true);
    let pending = request(&listener).await;
    let second = probe_id();
    assert_ne!(first, second);
    core.check_profile_updates(ID).unwrap();
    assert_eq!(second, probe_id());
    core.finish_probe(&profile, first, None);
    assert_eq!(second, probe_id());
    respond(pending, "invalid").await;
    wait_for(&core, |r| r.status.manual_check_failed).await;
    core.read_state(|s| {
        let runtime = &s.profile_runtime_by_id[ID];
        assert_eq!(
            runtime.status.repo_freshness,
            Some(RepoCheckFreshness::UpdateAvailable)
        );
        assert!(runtime.active.is_none());
    });
    core.check_profile_updates(ID).unwrap();
    let retry = request(&listener).await;
    respond(retry, &manifest("1")).await;
    wait_for(&core, |r| {
        r.background.probe.is_none() && !r.status.manual_check_failed
    })
    .await;
}

#[tokio::test]
async fn deleted_profile_cannot_be_recreated_by_late_results() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (core, profile) = profile_core(root.path(), &listener);
    core.start_profile_checks(ID, true);
    let _held = request(&listener).await;
    let probe = core.read_state(|s| {
        s.profile_runtime_by_id[ID]
            .background
            .probe
            .clone()
            .unwrap()
    });
    core.profile_delete(ID.into()).await.unwrap();
    assert!(probe.cancel.is_cancelled());
    core.finish_probe(&profile, probe.id, None);
    assert!(core.read_state(|s| !s.profile_runtime_by_id.contains_key(ID)));
}

#[tokio::test]
async fn abandoned_click_can_be_replaced_without_releasing_the_inspection() {
    let ops = crate::operations::OperationRuntime::new();
    let inspection = ops.begin_inspection(ID).unwrap().unwrap();
    {
        let first = ops.reserve_for_action(ID.into());
        tokio::select! {
            biased;
            _ = first => panic!("inspection still running"),
            _ = std::future::ready(()) => {}
        }
    }
    let replacement = ops.reserve_for_action(ID.into());
    let finish = async {
        inspection.finish_inspection(Err(ApiError::new("local_check", "Cannot read inventory.")));
    };
    let (claimed, _) = tokio::join!(biased; replacement, finish);
    let (guard, result) = claimed.unwrap();
    assert!(matches!(result, Some(Err(err)) if err.code == "local_check"));
    assert!(ops.reserve_for_action(ID.into()).await.is_err());
    drop(guard);
    assert!(ops.reserve_for_action(ID.into()).await.is_ok());
}

#[tokio::test]
async fn changing_the_folder_or_syncing_invalidates_outstanding_results() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (core, profile) = profile_core(root.path(), &listener);
    core.start_profile_checks(ID, true);
    let _held = request(&listener).await;
    let previous = core.read_state(|s| {
        s.profile_runtime_by_id[ID]
            .background
            .probe
            .clone()
            .unwrap()
    });
    let mut edited = profile.clone();
    edited.destination = root.path().join("different").display().to_string();
    let edited = core.profile_save(edited).await.unwrap();
    let _replacement = request(&listener).await;
    let current = core.read_state(|s| {
        s.profile_runtime_by_id[ID]
            .background
            .probe
            .clone()
            .unwrap()
    });
    assert_ne!(previous.id, current.id);
    assert!(previous.cancel.is_cancelled());
    core.finish_probe(&profile, previous.id, None);
    let sync = core
        .start_operation(ID.into(), OperationKind::Sync)
        .await
        .unwrap();
    assert!(current.cancel.is_cancelled());
    respond(request(&listener).await, &manifest("1")).await;
    timeout(WAIT, core.await_finished(sync))
        .await
        .unwrap()
        .unwrap();
    core.finish_probe(
        &edited,
        current.id,
        Some(RepoCheckReport {
            profile_id: ID.into(),
            local_revision: Some("old".into()),
            remote_revision: Some("late".into()),
            freshness: RepoCheckFreshness::UpdateAvailable,
            checked_at_unix_ms: 1,
        }),
    );
    core.read_state(|s| {
        let runtime = &s.profile_runtime_by_id[ID];
        assert_eq!(
            runtime.status.repo_freshness,
            Some(RepoCheckFreshness::UpToDate)
        );
        assert!(runtime.status.can_launch);
    });
}

#[cfg(windows)]
#[tokio::test]
async fn launch_and_join_finish_while_the_update_server_is_still_waiting() {
    use crate::core::runtime::load_initial_state;
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (core, _) = profile_core(root.path(), &listener);
    let mut settings = crate::AppSettings::default();
    let game = root.path().join("arma3_x64.exe");
    std::fs::write(&game, []).unwrap();
    settings.arma3.arma3_game_dir = game.display().to_string();
    core.save_settings(settings).await.unwrap();

    // Install from the real metadata and inventory paths, then cold start.
    let sync = core
        .start_operation(ID.into(), OperationKind::Sync)
        .await
        .unwrap();
    respond(request(&listener).await, &manifest("0")).await;
    timeout(WAIT, core.await_finished(sync))
        .await
        .unwrap()
        .unwrap();
    core.replace_state(load_initial_state(&core).await.unwrap());
    // Automatic network checks disabled: local readiness alone allows play.
    core.start_profile_checks(ID, false);
    wait_for(&core, |r| {
        r.status.local_health == LocalFileHealth::Clean && r.status.can_join
    })
    .await;
    assert!(core.read_state(|s| s.profile_runtime_by_id[ID].background.probe.is_none()));
    let launch = core
        .arma3_launch_by_profile_id(ID.into(), None, true)
        .await
        .unwrap();
    assert!(launch.pid.is_none());
    core.start_profile_checks(ID, true);
    let held = request(&listener).await;
    wait_for(&core, |r| !r.background.installed_hint).await;

    for join in [true, false] {
        core.start_profile_checks(ID, false);
        let mut click = std::pin::pin!(async {
            if join {
                core.arma3_join_by_profile_id(ID.into(), None, true).await
            } else {
                core.arma3_launch_by_profile_id(ID.into(), None, true).await
            }
        });
        // The first poll claims the existing inspection before the worker runs.
        tokio::select! {
            biased;
            _ = &mut click => panic!("did not wait for local inspection"),
            _ = std::future::ready(()) => {}
        }
        let duplicate = core
            .arma3_launch_by_profile_id(ID.into(), None, true)
            .await
            .unwrap_err();
        assert_eq!(duplicate.code, "profile_busy");
        let command = timeout(WAIT, &mut click)
            .await
            .expect("waited for network")
            .unwrap();
        assert!(command.pid.is_none());
        assert_eq!(command.args.iter().any(|a| a == "-connect=127.0.0.1"), join);
        core.read_state(|s| {
            let row = &s.profile_runtime_by_id[ID];
            assert!(row.status.can_launch && row.status.can_join);
            assert!(row.active.is_none() && row.background.probe.is_some());
        });
    }
    respond(held, &manifest("1")).await;
    wait_for(&core, |r| {
        r.status.primary_action == crate::ProfilePrimaryAction::Update
            && r.status.can_launch
            && r.status.can_join
    })
    .await;
}

#[tokio::test]
async fn clean_validation_of_a_restored_destination_refreshes_join() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (core, profile) = profile_core(root.path(), &listener);
    let sync = core
        .start_operation(ID.into(), OperationKind::Sync)
        .await
        .unwrap();
    respond(request(&listener).await, &manifest("0")).await;
    timeout(WAIT, core.await_finished(sync))
        .await
        .unwrap()
        .unwrap();
    let target = profile.dest_path().unwrap();
    let parked = root.path().join("parked-pack");
    std::fs::rename(&target, &parked).unwrap();
    core.start_profile_checks(ID, false);
    wait_for(&core, |r| {
        r.status.local_health == LocalFileHealth::MissingDestination
    })
    .await;
    core.update_state(|state| {
        let row = state.profile_runtime_by_id.get_mut(ID).unwrap();
        assert!(!row.status.can_join);
        std::sync::Arc::make_mut(row.local.as_mut().unwrap())
            .servers
            .clear();
    });
    std::fs::rename(parked, target).unwrap();
    let validate = core
        .start_operation(ID.into(), OperationKind::Validate)
        .await
        .unwrap();
    timeout(WAIT, core.await_finished(validate))
        .await
        .unwrap()
        .unwrap();
    core.read_state(|s| {
        let row = &s.profile_runtime_by_id[ID];
        assert!(row.status.can_launch && row.status.can_join);
        let local = row.local.as_ref().unwrap();
        assert_eq!(local.report.verification, VerificationKind::ByteExact);
        assert_eq!(local.servers[0].address, "127.0.0.1");
        assert!(local.applied_revision.is_some());
    });
}

use crate::ui::progress::spawn_flow_printer;
use fleet_core::{CheckReport, Core, LocalFileReport, OperationOutput, SyncReport};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlowOutput {
    Progress { no_progress: bool },
    Quiet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FlowRunOptions {
    pub(crate) output: FlowOutput,
}

pub(crate) async fn run_flow_session(
    core: &Core,
    session_id: u64,
    options: FlowRunOptions,
) -> anyhow::Result<OperationOutput> {
    let progress_handle = match options.output {
        FlowOutput::Progress { no_progress } => Some(spawn_flow_printer(
            session_id,
            core.subscribe_events(),
            no_progress,
        )),
        FlowOutput::Quiet => None,
    };

    let cancel_task = {
        let core = core.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = core.cancel_session(session_id);
        })
    };

    let result = core
        .await_finished(session_id)
        .await
        .map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message));

    cancel_task.abort();
    if let Some(handle) = progress_handle {
        handle.abort();
        let _ = handle.await;
    }

    result
}

pub(crate) async fn run_sync_session(
    core: &Core,
    session_id: u64,
    options: FlowRunOptions,
) -> anyhow::Result<SyncReport> {
    match run_flow_session(core, session_id, options).await? {
        OperationOutput::Sync(report) => Ok(report),
        _ => Err(anyhow::anyhow!("internal: expected sync result")),
    }
}

pub(crate) async fn run_check_session(
    core: &Core,
    session_id: u64,
    options: FlowRunOptions,
) -> anyhow::Result<CheckReport> {
    match run_flow_session(core, session_id, options).await? {
        OperationOutput::Check(report) => Ok(report),
        _ => Err(anyhow::anyhow!("internal: expected check result")),
    }
}

pub(crate) async fn run_validation_session(
    core: &Core,
    session_id: u64,
    options: FlowRunOptions,
) -> anyhow::Result<LocalFileReport> {
    match run_flow_session(core, session_id, options).await? {
        OperationOutput::Validate(report) => Ok(report),
        OperationOutput::Sync(report) => Ok(report.local),
        _ => Err(anyhow::anyhow!("internal: expected validation result")),
    }
}

#[cfg(test)]
mod tests {
    use super::{run_sync_session, FlowOutput, FlowRunOptions};
    use fleet_core::{CancelResult, Core, OperationKind, OperationSessionEventKind, Profile};
    use fleet_domain::AppSettings;
    use std::time::Duration;

    #[tokio::test]
    async fn startup_state_does_not_replace_a_cancelable_explicit_command() {
        let temp_dir = tempfile::tempdir().expect("test config directory");
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut settings = AppSettings::default();
        settings.startup.auto_check_profiles_on_startup = true;
        let profile = Profile {
            id: "p1".to_string(),
            name: "Profile".to_string(),
            source: format!("http://{}/repo.json", server.local_addr().unwrap()),
            destination: temp_dir.path().join("profile").display().to_string(),
            ..Default::default()
        };
        std::fs::write(
            temp_dir.path().join("settings.json"),
            serde_json::to_vec(&settings).expect("serialize settings"),
        )
        .expect("write settings");
        std::fs::write(
            temp_dir.path().join("profiles.json"),
            serde_json::to_vec(&serde_json::json!({ "profiles": [profile] }))
                .expect("serialize profiles"),
        )
        .expect("write profiles");
        let core = Core::new_in_current_runtime_for_command(Some(temp_dir.path().to_path_buf()))
            .await
            .expect("core");
        assert!(core.subscribe_state().borrow().profiles.contains_key("p1"));

        let mut events = core.subscribe_events();
        let session_id = core
            .start_operation("p1".to_string(), OperationKind::Sync)
            .await
            .expect("start sync");
        let (_held, _) = tokio::time::timeout(Duration::from_secs(5), server.accept())
            .await
            .expect("sync must reach the metadata server")
            .unwrap();
        assert_eq!(
            core.cancel_session(session_id).unwrap(),
            CancelResult::Requested
        );
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .expect("sync must finish")
                .expect("event channel must stay open");
            if event.session_id != session_id {
                continue;
            }
            if matches!(event.kind, OperationSessionEventKind::Canceled) {
                break;
            }
            assert!(!matches!(
                event.kind,
                OperationSessionEventKind::Finished { .. }
                    | OperationSessionEventKind::Failed { .. }
            ));
        }

        let report = tokio::time::timeout(
            Duration::from_secs(1),
            run_sync_session(
                &core,
                session_id,
                FlowRunOptions {
                    output: FlowOutput::Progress { no_progress: true },
                },
            ),
        )
        .await
        .expect("completed session must not wait for the printer");
        assert!(report.is_err());
    }
}

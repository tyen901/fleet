use fleet_core::{
    OperationSessionEvent, OperationSessionEventKind, OperationStage, ProgressTrackKind,
};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use std::collections::BTreeMap;

fn counts_files(kind: ProgressTrackKind) -> bool {
    matches!(
        kind,
        ProgressTrackKind::DiscoveredFiles | ProgressTrackKind::PublishedFiles
    )
}

fn print_plain_event(ev: &OperationSessionEvent, previous: &mut Option<OperationStage>) {
    let stage = match &ev.kind {
        OperationSessionEventKind::Stage { stage } => Some(*stage),
        OperationSessionEventKind::Progress { progress } => Some(progress.stage),
        _ => None,
    };
    if let Some(stage) = stage.filter(|s| Some(*s) != *previous) {
        println!("Stage: {}", stage.label());
        *previous = Some(stage);
    }
    let line = match &ev.kind {
        OperationSessionEventKind::Stage { .. } => return,
        OperationSessionEventKind::Progress { progress } => progress
            .tracks
            .iter()
            .map(|track| {
                let unit = if counts_files(track.kind) {
                    "files"
                } else {
                    "bytes"
                };
                match track.total {
                    Some(total) => format!("{}: {}/{total} {unit}", track.kind.label(), track.done),
                    None => format!("{}: {} {unit}", track.kind.label(), track.done),
                }
            })
            .collect::<Vec<_>>()
            .join(" | "),
        OperationSessionEventKind::Finished { .. } => "finished".to_string(),
        OperationSessionEventKind::Failed { error } => {
            format!("failed: {}: {}", error.code, error.message)
        }
        OperationSessionEventKind::Canceled => "canceled".to_string(),
        OperationSessionEventKind::Started => format!("started: {:?}", ev.operation),
    };
    if !line.is_empty() {
        println!("{line}");
    }
}

pub fn spawn_flow_printer(
    session_id: u64,
    mut rx: tokio::sync::broadcast::Receiver<OperationSessionEvent>,
    no_progress: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let plain = no_progress;
        let mp = MultiProgress::new();
        let spinner =
            ProgressStyle::with_template("{spinner:.cyan} {msg}").expect("valid spinner template");
        let bar = ProgressStyle::with_template("{msg} {bar:40.cyan/blue} {bytes}/{total_bytes}")
            .expect("valid byte template");
        let files = ProgressStyle::with_template("{msg} {bar:40.cyan/blue} {pos}/{len} files")
            .expect("valid file template");
        let planning =
            ProgressStyle::with_template("{msg} {bytes}").expect("valid planning template");
        let found_files =
            ProgressStyle::with_template("{msg}: {pos}").expect("valid file count template");
        let phase = mp.add(ProgressBar::new_spinner());
        if !plain {
            phase.set_style(spinner);
            phase.enable_steady_tick(std::time::Duration::from_millis(150));
        }
        let mut bars = BTreeMap::new();
        let mut previous = None;
        loop {
            let ev = match rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            if ev.session_id != session_id {
                continue;
            }
            if plain {
                print_plain_event(&ev, &mut previous);
            } else {
                match &ev.kind {
                    OperationSessionEventKind::Stage { stage } => phase.set_message(stage.label()),
                    OperationSessionEventKind::Progress { progress } => {
                        phase.set_message(progress.stage.label());
                        bars.retain(|kind, bar: &mut ProgressBar| {
                            let present = progress.tracks.iter().any(|track| track.kind == *kind);
                            if !present {
                                bar.finish_and_clear();
                            }
                            present
                        });
                        for track in &progress.tracks {
                            let pb = bars
                                .entry(track.kind)
                                .or_insert_with(|| mp.add(ProgressBar::new(0)));
                            pb.set_message(track.kind.label());
                            let file_count = counts_files(track.kind);
                            let style = match (track.total, file_count) {
                                (Some(_), true) => &files,
                                (Some(_), false) => &bar,
                                (None, true) => &found_files,
                                (None, false) => &planning,
                            };
                            pb.set_style(style.clone());
                            if let Some(total) = track.total {
                                pb.set_length(total);
                            }
                            pb.set_position(track.done);
                        }
                    }
                    OperationSessionEventKind::Failed { error } => {
                        let _ = mp.println(format!("failed: {}: {}", error.code, error.message));
                    }
                    _ => {}
                }
            }
            if matches!(
                ev.kind,
                OperationSessionEventKind::Finished { .. }
                    | OperationSessionEventKind::Failed { .. }
                    | OperationSessionEventKind::Canceled
            ) {
                break;
            }
        }
        phase.finish_and_clear();
        for pb in bars.values() {
            pb.finish_and_clear();
        }
    })
}

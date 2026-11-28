mod rates;

use super::{
    OperationProgressEvent, OperationPublisher, OperationStage, ProgressTrack, ProgressTrackKind,
    TaskUsage,
};
use flux::{Phase, Progress, ProgressMonitor};
use rates::{RateWindow, TransferRates};
use std::{future::Future, time::Duration};
use tokio::time::{interval, Instant, MissedTickBehavior};

const REFRESH: Duration = Duration::from_millis(100);

pub(super) async fn observe<T, E>(
    publisher: &OperationPublisher,
    (run, mut monitor): (impl Future<Output = Result<T, E>>, ProgressMonitor),
) -> Result<T, E> {
    let mut refresh = interval(REFRESH);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut rates = RateWindow::default();
    let mut publish = |sample| {
        let rates = rates.sample(Instant::now(), sample);
        if let Some(event) = materialization_progress(sample, rates) {
            publisher.progress(event);
        }
    };
    publish(monitor.sample());
    tokio::pin!(run);
    loop {
        tokio::select! {
            result = &mut run => {
                if result.is_ok() { publish(monitor.sample()); }
                return result;
            }
            _ = refresh.tick() => publish(monitor.sample()),
        }
    }
}

fn materialization_progress(
    sample: Progress,
    rates: TransferRates,
) -> Option<OperationProgressEvent> {
    let bytes_staged = sample.space.is_some_and(|space| {
        space.changed_files > 0 && sample.assembled_bytes == space.output_bytes
    });
    let stage = match sample.phase {
        Phase::Assembling if bytes_staged => OperationStage::Publishing,
        Phase::Assembling => OperationStage::Sync,
        Phase::Reconciling | Phase::Complete => OperationStage::Finalizing,
        Phase::Inspecting | Phase::Planning => OperationStage::Planning,
        Phase::Cancelled | Phase::Failed => return None,
    };
    let tracks = if let Some(space) = sample.space {
        vec![
            ProgressTrack {
                kind: ProgressTrackKind::Download,
                done: sample.downloaded_bytes,
                total: Some(space.download_bytes),
                total_is_estimate: false,
            },
            ProgressTrack {
                kind: ProgressTrackKind::Patch,
                done: sample.assembled_bytes,
                total: Some(space.output_bytes),
                total_is_estimate: false,
            },
            ProgressTrack {
                kind: ProgressTrackKind::PublishedFiles,
                done: sample.published_files as u64,
                total: Some(space.changed_files as u64),
                total_is_estimate: false,
            },
        ]
    } else {
        Vec::new()
    };
    let usage = TaskUsage {
        network_bytes_per_sec: rates.network,
        disk_bytes_per_sec: rates.disk,
        eta_seconds: sample.space.and_then(|space| {
            let remaining = space.output_bytes.saturating_sub(sample.assembled_bytes);
            (sample.phase == Phase::Assembling && remaining > 0 && rates.assembly > 0.0)
                .then(|| (remaining as f64 / rates.assembly).ceil() as u64)
        }),
    };
    Some(OperationProgressEvent {
        stage,
        tracks,
        usage,
    })
}

pub(super) async fn scanning<T>(
    publisher: &OperationPublisher,
    scan: impl FnOnce(std::sync::Arc<std::sync::atomic::AtomicU64>) -> T,
) -> T::Output
where
    T: Future,
{
    use std::{
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        },
        time::Instant,
    };
    let bytes = Arc::new(AtomicU64::new(0));
    let run = scan(bytes.clone());
    tokio::pin!(run);
    let mut refresh = interval(REFRESH);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut previous = (Instant::now(), 0);
    let mut publish = || {
        let now = Instant::now();
        let done = bytes.load(Ordering::Relaxed);
        let elapsed = now.duration_since(previous.0).as_secs_f64();
        let rate = if elapsed > 0.0 {
            ((done - previous.1) as f64 / elapsed).round() as u64
        } else {
            0
        };
        publisher.progress(OperationProgressEvent {
            stage: OperationStage::VerifyingInventory,
            tracks: vec![ProgressTrack {
                kind: ProgressTrackKind::LocalCheck,
                done,
                total: None,
                total_is_estimate: false,
            }],
            usage: TaskUsage {
                disk_bytes_per_sec: rate,
                ..Default::default()
            },
        });
        previous = (now, done);
    };
    loop {
        tokio::select! {
            result = &mut run => {
                publish();
                return result;
            }
            _ = refresh.tick() => publish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Progress {
        Progress {
            phase: Phase::Planning,
            space: None,
            downloaded_bytes: 0,
            read_bytes: 0,
            written_bytes: 0,
            assembled_bytes: 0,
            published_files: 0,
            deleted_entries: 0,
            rates: Default::default(),
        }
    }

    #[test]
    fn scan_handoff_and_pending_publication_have_distinct_progress() {
        let event = |sample| materialization_progress(sample, TransferRates::default()).unwrap();
        let mut sample = sample();
        let planning = event(sample);
        assert_eq!(planning.stage, OperationStage::Planning);
        assert!(planning.tracks.is_empty());

        sample.space = Some(flux::SpaceEstimate {
            changed_files: 2,
            output_bytes: 20,
            ..Default::default()
        });
        sample.phase = Phase::Assembling;
        sample.assembled_bytes = 10;
        assert_eq!(event(sample).stage, OperationStage::Sync);
        sample.assembled_bytes = 20;
        sample.published_files = 1;
        let publishing = event(sample);
        assert_eq!(publishing.stage, OperationStage::Publishing);
        let files = publishing
            .tracks
            .iter()
            .find(|t| t.kind == ProgressTrackKind::PublishedFiles)
            .unwrap();
        assert_eq!((files.done, files.total), (1, Some(2)));
        sample.published_files = 2;
        assert_eq!(event(sample).stage, OperationStage::Publishing);
        sample.phase = Phase::Reconciling;
        assert_eq!(event(sample).stage, OperationStage::Finalizing);
    }

    #[test]
    fn transfer_rates_smooth_bursts_and_eta_uses_assembled_output() {
        let start = Instant::now();
        let mut window = RateWindow::default();
        let mut sample = sample();
        let mut record = |millis, progress| {
            let rates = window.sample(start + Duration::from_millis(millis), progress);
            materialization_progress(progress, rates).unwrap().usage
        };
        record(0, sample);
        sample.phase = Phase::Assembling;
        sample.space = Some(flux::SpaceEstimate {
            output_bytes: 9_000,
            ..Default::default()
        });
        record(100, sample);
        sample.downloaded_bytes = 600;
        sample.read_bytes = 150;
        sample.written_bytes = 450;
        sample.assembled_bytes = 900;
        assert_eq!(record(200, sample), TaskUsage::default());

        let first = record(1_100, sample);
        assert_eq!(first.network_bytes_per_sec, 545);
        assert_eq!(first.disk_bytes_per_sec, 545);
        assert_eq!(first.eta_seconds, Some(10));
        assert_eq!(record(1_200, sample), first);
        assert_eq!(record(6_100, sample).network_bytes_per_sec, 100);
        assert_eq!(record(7_100, sample), TaskUsage::default());
    }
}

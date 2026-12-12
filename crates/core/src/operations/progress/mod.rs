mod rates;

use super::{
    OperationProgressEvent, OperationPublisher, OperationStage, ProgressTrack, ProgressTrackKind,
    TaskUsage,
};
use fleet_flux::{ScanProgress, ScanSample};
use flux::{Phase, Progress, ProgressMonitor};
use rates::{RateWindow, TransferRates};
use std::{future::Future, sync::Arc, time::Duration};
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
    scan: impl FnOnce(Arc<ScanProgress>) -> T,
) -> T::Output
where
    T: Future,
{
    let progress = Arc::new(ScanProgress::default());
    let run = scan(progress.clone());
    tokio::pin!(run);
    let mut refresh = interval(REFRESH);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut rates = RateWindow::default();
    let mut publish = || {
        let sample = progress.sample();
        let rate = rates.scan(Instant::now(), sample).disk;
        publisher.progress(scan_progress(sample, rate));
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

fn scan_progress(sample: ScanSample, bytes_per_second: u64) -> OperationProgressEvent {
    if sample.total_bytes.unwrap_or_default() == 0 {
        let tracks = if sample.files_found == 0 {
            Vec::new()
        } else {
            vec![
                ProgressTrack {
                    kind: ProgressTrackKind::DiscoveredFiles,
                    done: sample.files_found,
                    total: None,
                    total_is_estimate: false,
                },
                ProgressTrack {
                    kind: ProgressTrackKind::DiscoveredBytes,
                    done: sample.bytes_found,
                    total: None,
                    total_is_estimate: false,
                },
            ]
        };
        return OperationProgressEvent {
            stage: OperationStage::VerifyingInventory,
            tracks,
            usage: TaskUsage::default(),
        };
    }

    OperationProgressEvent {
        stage: OperationStage::VerifyingInventory,
        tracks: vec![ProgressTrack {
            kind: ProgressTrackKind::LocalCheck,
            done: sample.bytes_read,
            total: sample.total_bytes,
            total_is_estimate: sample.total_is_estimate,
        }],
        usage: TaskUsage {
            disk_bytes_per_sec: bytes_per_second,
            eta_seconds: sample.total_bytes.and_then(|total| {
                let remaining = total.saturating_sub(sample.bytes_read);
                (remaining > 0 && bytes_per_second > 0)
                    .then(|| remaining.div_ceil(bytes_per_second))
            }),
            ..Default::default()
        },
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

    #[test]
    fn scan_counts_read_bytes_and_estimates_the_remaining_work() {
        let start = Instant::now();
        let mut rates = RateWindow::default();
        let mut sample = ScanSample {
            files_found: 0,
            bytes_found: 0,
            bytes_read: 0,
            total_bytes: None,
            total_is_estimate: false,
        };
        let mut event = |millis, sample| {
            let now = start + Duration::from_millis(millis);
            scan_progress(sample, rates.scan(now, sample).disk)
        };
        assert!(event(0, sample).tracks.is_empty());
        sample.files_found = 3;
        sample.bytes_found = 1_250;
        let discovery = event(100, sample);
        assert_eq!(discovery.tracks[0].kind, ProgressTrackKind::DiscoveredFiles);
        assert_eq!(discovery.tracks[0].done, 3);
        assert_eq!(discovery.tracks[0].percent(), None);
        assert_eq!(discovery.tracks[1].kind, ProgressTrackKind::DiscoveredBytes);
        assert_eq!(discovery.tracks[1].done, 1_250);
        assert_eq!(discovery.usage, TaskUsage::default());

        sample.total_bytes = Some(1_000);
        event(100, sample);
        sample.bytes_read = 250;
        let scanning = event(1_100, sample);
        assert_eq!(scanning.tracks.len(), 1);
        assert_eq!(scanning.tracks[0].kind, ProgressTrackKind::LocalCheck);
        assert_eq!(scanning.tracks[0].percent(), Some(25));
        assert_eq!(scanning.usage.disk_bytes_per_sec, 250);
        assert_eq!(scanning.usage.eta_seconds, Some(3));

        sample.bytes_read = 1_000;
        let finished = event(2_000, sample);
        assert_eq!(finished.tracks[0].percent(), Some(100));
        assert_eq!(finished.usage.eta_seconds, None);

        sample.total_bytes = Some(0);
        sample.bytes_read = 0;
        let cached = scan_progress(sample, 0);
        assert_eq!(cached.tracks, discovery.tracks);
        assert_eq!(cached.usage, TaskUsage::default());
    }
}

use fleet_flux::ScanSample;
use flux::{Phase, Progress};
use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;

const WINDOW: Duration = Duration::from_secs(6);
const DISPLAY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Default)]
pub(super) struct TransferRates {
    pub network: u64,
    pub disk: u64,
    pub assembly: f64,
}

#[derive(Default)]
pub(super) struct RateWindow {
    samples: VecDeque<(Instant, ByteCounts)>,
    last_update: Option<Instant>,
    displayed: TransferRates,
}

#[derive(Clone, Copy, Default)]
struct ByteCounts {
    network: u64,
    disk: u64,
    output: u64,
}

impl RateWindow {
    pub fn sample(&mut self, now: Instant, progress: Progress) -> TransferRates {
        let bytes = ByteCounts {
            network: progress.downloaded_bytes,
            disk: progress.read_bytes.saturating_add(progress.written_bytes),
            output: progress.assembled_bytes,
        };
        if progress.phase != Phase::Assembling {
            if matches!(progress.phase, Phase::Inspecting | Phase::Planning) {
                self.baseline(now, bytes);
            }
            return TransferRates::default();
        }
        self.record(now, bytes)
    }

    pub fn scan(&mut self, now: Instant, sample: ScanSample) -> TransferRates {
        if sample.total_bytes.is_none() {
            self.baseline(now, ByteCounts::default());
            return TransferRates::default();
        }
        self.record(
            now,
            ByteCounts {
                disk: sample.bytes_read,
                ..Default::default()
            },
        )
    }

    fn baseline(&mut self, now: Instant, bytes: ByteCounts) {
        self.samples.clear();
        self.samples.push_back((now, bytes));
    }

    fn record(&mut self, now: Instant, bytes: ByteCounts) -> TransferRates {
        self.samples.push_back((now, bytes));
        while self
            .samples
            .get(1)
            .is_some_and(|(time, _)| now.duration_since(*time) >= WINDOW)
        {
            self.samples.pop_front();
        }

        let last_update = self.last_update.get_or_insert(now);
        if now.duration_since(*last_update) >= DISPLAY_INTERVAL {
            let (start, previous) = self.samples[0];
            let elapsed = now.duration_since(start).as_secs_f64();
            let rate = |current: u64, before: u64| current.saturating_sub(before) as f64 / elapsed;
            self.displayed = TransferRates {
                network: rate(bytes.network, previous.network).round() as u64,
                disk: rate(bytes.disk, previous.disk).round() as u64,
                assembly: rate(bytes.output, previous.output),
            };
            *last_update = now;
        }
        self.displayed
    }
}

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
    samples: VecDeque<(Instant, Progress)>,
    last_update: Option<Instant>,
    displayed: TransferRates,
}

impl RateWindow {
    pub fn sample(&mut self, now: Instant, progress: Progress) -> TransferRates {
        if progress.phase != Phase::Assembling {
            if matches!(progress.phase, Phase::Inspecting | Phase::Planning) {
                self.samples.clear();
                self.samples.push_back((now, progress));
            }
            return TransferRates::default();
        }

        self.samples.push_back((now, progress));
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
                network: rate(progress.downloaded_bytes, previous.downloaded_bytes).round() as u64,
                disk: (rate(progress.read_bytes, previous.read_bytes)
                    + rate(progress.written_bytes, previous.written_bytes))
                .round() as u64,
                assembly: rate(progress.assembled_bytes, previous.assembled_bytes),
            };
            *last_update = now;
        }
        self.displayed
    }
}

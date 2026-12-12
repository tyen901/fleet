use std::sync::{
    atomic::{AtomicU64, Ordering::Relaxed},
    Mutex,
};

/// Tracks local files discovered and payload read by the inventory scanner.
#[derive(Default)]
pub struct ScanProgress {
    bytes_read: AtomicU64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    files_found: u64,
    bytes_found: u64,
    plan: Option<(u64, bool)>,
}

#[derive(Clone, Copy)]
pub struct ScanSample {
    pub files_found: u64,
    pub bytes_found: u64,
    pub bytes_read: u64,
    pub total_bytes: Option<u64>,
    pub total_is_estimate: bool,
}

impl ScanProgress {
    pub fn sample(&self) -> ScanSample {
        let state = self.state.lock().unwrap();
        let bytes_read = self.bytes_read.load(Relaxed);
        ScanSample {
            files_found: state.files_found,
            bytes_found: state.bytes_found,
            bytes_read,
            total_bytes: state.plan.map(|(total, _)| total.max(bytes_read)),
            total_is_estimate: state.plan.is_some_and(|(_, estimate)| estimate),
        }
    }

    pub(super) fn found(&self, bytes: u64) {
        let mut state = self.state.lock().unwrap();
        state.files_found += 1;
        state.bytes_found = state.bytes_found.saturating_add(bytes);
    }

    pub(super) fn read(&self, bytes: usize) {
        self.bytes_read.fetch_add(bytes as u64, Relaxed);
    }

    pub(super) fn plan(&self, total: u64, estimated: bool) {
        self.state.lock().unwrap().plan = Some((total, estimated));
    }
}

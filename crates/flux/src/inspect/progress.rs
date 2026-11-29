use std::sync::{
    atomic::{AtomicU64, Ordering::Relaxed},
    Mutex,
};

/// Counts payload read by the inventory scanner. Directory discovery is indeterminate.
#[derive(Default)]
pub struct ScanProgress {
    bytes_read: AtomicU64,
    plan: Mutex<Option<(u64, bool)>>,
}

#[derive(Clone, Copy)]
pub struct ScanSample {
    pub bytes_read: u64,
    pub total_bytes: Option<u64>,
    pub total_is_estimate: bool,
}

impl ScanProgress {
    pub fn sample(&self) -> ScanSample {
        let bytes_read = self.bytes_read.load(Relaxed);
        let plan = *self.plan.lock().unwrap();
        ScanSample {
            bytes_read,
            total_bytes: plan.map(|(total, _)| total.max(bytes_read)),
            total_is_estimate: plan.is_some_and(|(_, estimate)| estimate),
        }
    }

    pub(super) fn read(&self, bytes: usize) {
        self.bytes_read.fetch_add(bytes as u64, Relaxed);
    }

    pub(super) fn plan(&self, total: u64, estimated: bool) {
        *self.plan.lock().unwrap() = Some((total, estimated));
    }
}

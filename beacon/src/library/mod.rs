pub mod backend;
pub mod enricher;
pub mod indexer;
pub mod watcher;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct Root {
    pub name: String,
    pub path: String,
}

/// Returns true if a file modified at `mtime_secs` is still within `settle_delay` of `now`
/// (i.e. likely still being copied/written).
pub fn is_settling(mtime_secs: i64, settle_delay: Duration) -> bool {
    if settle_delay.is_zero() || mtime_secs <= 0 {
        return false;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64;
    let delay = settle_delay.as_secs().max(1) as i64;
    now.saturating_sub(mtime_secs) < delay
}

pub fn mtime_unix_secs(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64
}

pub fn now_unix_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_nanos() as i64
}

//! Lightweight in-memory runtime metrics used by `/health` and `/ping`.
//!
//! Counters are plain atomics with relaxed ordering: they are diagnostics, not
//! synchronization primitives, so a slightly stale read is fine.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

#[derive(Default)]
pub struct Metrics {
    commands: AtomicU64,
    command_failures: AtomicU64,
    tts_requests: AtomicU64,
    tts_cache_hits: AtomicU64,
    tts_failures: AtomicU64,
    llm_requests: AtomicU64,
    llm_failures: AtomicU64,
    last_llm_at: AtomicU64,
    last_tts_at: AtomicU64,
}

static GLOBAL: LazyLock<Metrics> = LazyLock::new(Metrics::default);

pub fn global() -> &'static Metrics {
    &GLOBAL
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Metrics {
    pub fn record_command(&self) {
        self.commands.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_command_failure(&self) {
        self.command_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_tts_request(&self) {
        self.tts_requests.fetch_add(1, Ordering::Relaxed);
        self.last_tts_at.store(unix_now(), Ordering::Relaxed);
    }

    pub fn record_tts_cache_hit(&self) {
        self.tts_cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_tts_failure(&self) {
        self.tts_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_llm_request(&self) {
        self.llm_requests.fetch_add(1, Ordering::Relaxed);
        self.last_llm_at.store(unix_now(), Ordering::Relaxed);
    }

    pub fn record_llm_failure(&self) {
        self.llm_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn commands(&self) -> u64 {
        self.commands.load(Ordering::Relaxed)
    }

    pub fn command_failures(&self) -> u64 {
        self.command_failures.load(Ordering::Relaxed)
    }

    pub fn tts_requests(&self) -> u64 {
        self.tts_requests.load(Ordering::Relaxed)
    }

    pub fn tts_cache_hits(&self) -> u64 {
        self.tts_cache_hits.load(Ordering::Relaxed)
    }

    pub fn tts_failures(&self) -> u64 {
        self.tts_failures.load(Ordering::Relaxed)
    }

    pub fn llm_requests(&self) -> u64 {
        self.llm_requests.load(Ordering::Relaxed)
    }

    pub fn llm_failures(&self) -> u64 {
        self.llm_failures.load(Ordering::Relaxed)
    }

    pub fn last_llm_at(&self) -> u64 {
        self.last_llm_at.load(Ordering::Relaxed)
    }

    pub fn last_tts_at(&self) -> u64 {
        self.last_tts_at.load(Ordering::Relaxed)
    }
}

/// Human-readable age of a unix timestamp, or `None` when never recorded.
pub fn age_seconds(timestamp: u64) -> Option<u64> {
    if timestamp == 0 {
        None
    } else {
        Some(unix_now().saturating_sub(timestamp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_increment_and_age_is_none_for_never() {
        let metrics = Metrics::default();
        assert_eq!(age_seconds(metrics.last_llm_at()), None);
        metrics.record_command();
        metrics.record_command_failure();
        metrics.record_tts_request();
        metrics.record_tts_cache_hit();
        metrics.record_tts_failure();
        metrics.record_llm_request();
        metrics.record_llm_failure();
        assert_eq!(metrics.commands(), 1);
        assert_eq!(metrics.command_failures(), 1);
        assert_eq!(metrics.tts_requests(), 1);
        assert_eq!(metrics.tts_cache_hits(), 1);
        assert_eq!(metrics.tts_failures(), 1);
        assert_eq!(metrics.llm_requests(), 1);
        assert_eq!(metrics.llm_failures(), 1);
        assert!(age_seconds(metrics.last_llm_at()).is_some());
        assert!(age_seconds(metrics.last_tts_at()).is_some());
        assert_eq!(age_seconds(0), None);
    }
}

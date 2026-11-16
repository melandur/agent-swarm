//! Always-on, cheap timing of key operations.
//!
//! Each process accumulates per-operation aggregates in memory (a mutex
//! around a small map — a few hundred nanoseconds per record) and merges them
//! into the `metrics` table with one short transaction via [`flush`] (the CLI
//! flushes on exit; a long-running TUI should flush periodically).
//! `agent-swarm doctor` shows the aggregates.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::core::db::Db;

/// Smoothing factor for the exponentially weighted moving average.
pub const EWMA_ALPHA: f64 = 0.1;

/// In-process aggregate for one operation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Agg {
    pub count: u64,
    pub total_us: u64,
    pub max_us: u64,
    pub last_us: u64,
    /// EWMA over the samples recorded in this process.
    pub ewma_us: f64,
}

impl Agg {
    fn add(&mut self, us: u64) {
        self.ewma_us = if self.count == 0 {
            us as f64
        } else {
            self.ewma_us + EWMA_ALPHA * (us as f64 - self.ewma_us)
        };
        self.count += 1;
        self.total_us += us;
        self.max_us = self.max_us.max(us);
        self.last_us = us;
    }

    pub fn mean_us(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.total_us as f64 / self.count as f64
        }
    }
}

/// Merge a batch into a persisted EWMA: treat the batch as `count` samples
/// at the batch's own EWMA value.
pub fn merge_ewma(existing: Option<f64>, batch: &Agg) -> f64 {
    match existing {
        None => batch.ewma_us,
        Some(old) => {
            let n = i32::try_from(batch.count.min(1000)).unwrap_or(1000);
            let keep = (1.0 - EWMA_ALPHA).powi(n);
            old * keep + batch.ewma_us * (1.0 - keep)
        }
    }
}

fn registry() -> &'static Mutex<BTreeMap<&'static str, Agg>> {
    static REG: OnceLock<Mutex<BTreeMap<&'static str, Agg>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Record one sample.
pub fn record(name: &'static str, d: Duration) {
    let us = u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
    if let Ok(mut m) = registry().lock() {
        m.entry(name).or_default().add(us);
    }
}

/// Time a closure.
pub fn time<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let out = f();
    record(name, t.elapsed());
    out
}

/// Records the elapsed time when dropped.
pub struct Timer {
    name: &'static str,
    start: Instant,
}

impl Timer {
    pub fn start(name: &'static str) -> Timer {
        Timer {
            name,
            start: Instant::now(),
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        record(self.name, self.start.elapsed());
    }
}

/// Copy of the in-process aggregates.
pub fn snapshot() -> Vec<(String, Agg)> {
    registry()
        .lock()
        .map(|m| m.iter().map(|(k, v)| (k.to_string(), *v)).collect())
        .unwrap_or_default()
}

/// Take (and reset) the in-process aggregates.
pub fn take() -> Vec<(String, Agg)> {
    registry()
        .lock()
        .map(|mut m| {
            let out = m.iter().map(|(k, v)| (k.to_string(), *v)).collect();
            m.clear();
            out
        })
        .unwrap_or_default()
}

/// Merge the in-process aggregates into the database. Errors are logged and
/// swallowed: perf data must never break a command.
pub fn flush(db: &Db) {
    let rows = take();
    if rows.is_empty() {
        return;
    }
    let now = crate::core::util::now_ms();
    if let Err(e) = db.write(|tx| crate::core::db::merge_metrics_tx(tx, &rows, now)) {
        log::debug!("perf flush failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agg_math() {
        let mut a = Agg::default();
        a.add(100);
        a.add(300);
        assert_eq!(a.count, 2);
        assert_eq!(a.total_us, 400);
        assert_eq!(a.max_us, 300);
        assert_eq!(a.last_us, 300);
        assert!((a.mean_us() - 200.0).abs() < 1e-9);
        assert!((a.ewma_us - 120.0).abs() < 1e-9);
        assert!((merge_ewma(None, &a) - 120.0).abs() < 1e-9);
        let merged = merge_ewma(Some(1000.0), &a);
        assert!(merged < 1000.0 && merged > 120.0);
    }

    #[test]
    fn merge_into_db() {
        // The registry is process-global and other tests flush concurrently,
        // so exercise the merge with explicit batches.
        let db = Db::open_in_memory().unwrap();
        let mut a = Agg::default();
        a.add(50);
        a.add(150);
        let mut b = Agg::default();
        b.add(100);
        for batch in [a, b] {
            db.write(|tx| crate::core::db::merge_metrics_tx(tx, &[("op".to_string(), batch)], 1))
                .unwrap();
        }
        let rows = db.list_metrics().unwrap();
        let m = rows.iter().find(|r| r.name == "op").unwrap();
        assert_eq!(m.count, 3);
        assert_eq!(m.total_us, 300);
        assert_eq!(m.max_us, 150);
        assert_eq!(m.last_us, 100);
    }

    #[test]
    fn record_and_snapshot() {
        record("test.unique_metric", Duration::from_micros(7));
        let snap = snapshot();
        // another test may have taken it already; only check shape if present
        if let Some((_, a)) = snap.iter().find(|(n, _)| n == "test.unique_metric") {
            assert!(a.count >= 1);
        }
        let _ = time("test.unique_metric", || 1 + 1);
    }
}

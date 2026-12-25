//! Start-up timing (`ATLAS_TIMING=1`): prints how long each loading step
//! took to stderr, to find what makes the fresh load slow.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Instant;

/// Whether `ATLAS_TIMING` is set to something other than empty or `0`.
pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("ATLAS_TIMING").is_ok_and(|v| !v.is_empty() && v != "0"))
}

/// Awaits `future`, printing `label` and the time it took when enabled.
pub async fn timed<T>(label: impl AsRef<str>, future: impl Future<Output = T>) -> T {
    if !enabled() {
        return future.await;
    }
    let start = Instant::now();
    let output = future.await;
    report(label.as_ref(), start);
    output
}

/// Runs `f`, printing `label` and the time it took when enabled.
pub fn timed_sync<T>(label: &str, f: impl FnOnce() -> T) -> T {
    if !enabled() {
        return f();
    }
    let start = Instant::now();
    let output = f();
    report(label, start);
    output
}

fn report(label: &str, start: Instant) {
    eprintln!(
        "atlas: timing {label}: {:.0} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );
}

//! Phase timings on stderr when `LANTERN_TRACE` is set.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The first span's start, or `None` when tracing is off.
fn origin() -> Option<Instant> {
    static ORIGIN: OnceLock<Option<Instant>> = OnceLock::new();
    *ORIGIN.get_or_init(|| std::env::var_os("LANTERN_TRACE").map(|_| Instant::now()))
}

/// Prints its name, the time since the first span, and its own duration when dropped.
pub(crate) struct Span {
    name: &'static str,
    started: Option<Instant>,
}

pub(crate) fn span(name: &'static str) -> Span {
    Span {
        name,
        started: origin().map(|_| Instant::now()),
    }
}

pub(crate) fn time<T>(name: &'static str, run: impl FnOnce() -> T) -> T {
    let _span = span(name);
    run()
}

impl Drop for Span {
    fn drop(&mut self) {
        let (Some(origin), Some(started)) = (origin(), self.started) else {
            return;
        };
        let now = Instant::now();
        eprintln!(
            "lantern trace: at {:8.1} ms  {:<16} {:8.1} ms",
            ms(now - origin),
            self.name,
            ms(now - started)
        );
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

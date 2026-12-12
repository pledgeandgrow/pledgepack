//! `--profile` (ROADMAP-2 goal 147): build phases recorded as Chrome trace
//! events (`chrome://tracing`, Perfetto). Off unless [`enable`] was called;
//! a disabled [`phase`] costs one atomic load.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

static ON: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<(Instant, Vec<Event>)>> = Mutex::new(None);

#[derive(Debug, Clone)]
struct Event {
    name: &'static str,
    start_us: u64,
    dur_us: u64,
    tid: u64,
}

/// Start recording.
pub fn enable() {
    if let Ok(mut s) = STATE.lock()
        && s.is_none()
    {
        *s = Some((Instant::now(), Vec::new()));
    }
    ON.store(true, Ordering::SeqCst);
}

/// Is recording on?
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Records the phase `name` from now until the guard drops.
pub struct Phase {
    name: &'static str,
    start: Option<Instant>,
}

/// Time a build phase (`let _p = profile::phase("transform");`).
pub fn phase(name: &'static str) -> Phase {
    Phase {
        name,
        start: enabled().then(Instant::now),
    }
}

fn thread_id() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().id().hash(&mut h);
    h.finish() % 100_000
}

impl Drop for Phase {
    fn drop(&mut self) {
        let Some(start) = self.start else { return };
        let end = Instant::now();
        if let Ok(mut s) = STATE.lock()
            && let Some((t0, events)) = s.as_mut()
        {
            events.push(Event {
                name: self.name,
                start_us: start.saturating_duration_since(*t0).as_micros() as u64,
                dur_us: end.saturating_duration_since(start).as_micros() as u64,
                tid: thread_id(),
            });
        }
    }
}

/// The recorded phases as a Chrome trace document
/// (`{"traceEvents":[{"name","cat":"build","ph":"X","ts","dur","pid","tid"}…]}`).
pub fn trace_json() -> serde_json::Value {
    let events = STATE
        .lock()
        .ok()
        .and_then(|s| s.as_ref().map(|(_, e)| e.clone()))
        .unwrap_or_default();
    let mut events = events;
    events.sort_by_key(|e| (e.start_us, std::cmp::Reverse(e.dur_us)));
    serde_json::json!({
        "traceEvents": events.iter().map(|e| serde_json::json!({
            "name": e.name,
            "cat": "build",
            "ph": "X",
            "ts": e.start_us,
            "dur": e.dur_us,
            "pid": 1,
            "tid": e.tid,
        })).collect::<Vec<_>>(),
        "displayTimeUnit": "ms",
    })
}

/// Write [`trace_json`] to `path`, with a `total` event from [`enable`]
/// until now.
pub fn write(path: &std::path::Path) -> std::io::Result<()> {
    if let Ok(mut s) = STATE.lock()
        && let Some((t0, events)) = s.as_mut()
        && !events.iter().any(|e| e.name == "total")
    {
        events.push(Event {
            name: "total",
            start_us: 0,
            dur_us: t0.elapsed().as_micros() as u64,
            tid: thread_id(),
        });
    }
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        path,
        serde_json::to_vec_pretty(&trace_json()).unwrap_or_default(),
    )
}

//! `--json` for every command (ROADMAP-2 goal 193).
//!
//! With the global `--json` flag, stdout carries exactly one JSON document
//! (the envelope below) and nothing else: everything the command prints for
//! people goes to stderr instead. The envelope and each command's `data`
//! are described by the JSON Schemas in `docs/cli-json/`
//! (`cli_json_output_validates_against_the_documented_schemas`).
//!
//! ```json
//! { "schema_version": 1, "command": "build", "ok": true, "exit_code": 0,
//!   "data": { ... }, "error": null }
//! ```

use std::sync::Mutex;

/// Version of the envelope. Raise it when a field changes meaning or is
/// removed; adding a field to a command's `data` is not a change.
pub const SCHEMA_VERSION: u32 = 1;

static DATA: Mutex<Option<serde_json::Value>> = Mutex::new(None);
static ACTIVE: std::sync::OnceLock<Saved> = std::sync::OnceLock::new();

/// The original stdout, kept while the process' stdout points at stderr.
struct Saved {
    #[cfg(windows)]
    handle: usize,
    #[cfg(unix)]
    fd: i32,
}

/// Whether `--json` is on for this run.
pub fn active() -> bool {
    ACTIVE.get().is_some()
}

/// Start JSON mode: from now on `println!` (and child processes that
/// inherit stdout) write to stderr; [`finish`] writes the envelope to the
/// original stdout.
pub fn enable() {
    if ACTIVE.get().is_some() {
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        // SAFETY: plain handle queries/updates on this process' standard
        // handles; Rust's stdout looks the handle up on every write.
        let saved = unsafe {
            let out = GetStdHandle(STD_OUTPUT_HANDLE);
            let err = GetStdHandle(STD_ERROR_HANDLE);
            SetStdHandle(STD_OUTPUT_HANDLE, err);
            out as usize
        };
        let _ = ACTIVE.set(Saved { handle: saved });
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        // SAFETY: dup/dup2 on the process' own standard descriptors.
        let fd = unsafe {
            let fd = libc::dup(1);
            libc::dup2(2, 1);
            fd
        };
        let _ = ACTIVE.set(Saved { fd });
    }
}

/// Record the command's result data (the envelope's `data`).
pub fn set_data(v: serde_json::Value) {
    if let Ok(mut d) = DATA.lock() {
        *d = Some(v);
    }
}

/// Build the envelope for a finished command.
pub fn envelope(
    command: &str,
    exit_code: i32,
    data: Option<serde_json::Value>,
    error: Option<serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "command": command,
        "ok": exit_code == 0,
        "exit_code": exit_code,
        "data": if exit_code == 0 { data.unwrap_or_else(|| serde_json::json!({})) } else { data.unwrap_or(serde_json::Value::Null) },
        "error": error,
    })
}

/// Write the envelope to the original stdout. No-op without `--json`.
pub fn finish(command: &str, exit_code: i32, error: Option<serde_json::Value>) {
    let Some(saved) = ACTIVE.get() else {
        return;
    };
    let data = DATA.lock().ok().and_then(|mut d| d.take());
    let doc = envelope(command, exit_code, data, error);
    let mut text = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    {
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
    write_saved(saved, text.as_bytes());
}

#[cfg(windows)]
fn write_saved(saved: &Saved, bytes: &[u8]) {
    use std::io::Write;
    use std::os::windows::io::FromRawHandle;
    // SAFETY: the handle is this process' original stdout, still open; the
    // `File` is never dropped (ManuallyDrop) so it is not closed here.
    let mut f = std::mem::ManuallyDrop::new(unsafe {
        std::fs::File::from_raw_handle(saved.handle as *mut std::ffi::c_void)
    });
    let _ = f.write_all(bytes);
    let _ = f.flush();
}

#[cfg(unix)]
fn write_saved(saved: &Saved, bytes: &[u8]) {
    use std::io::Write;
    use std::os::unix::io::FromRawFd;
    // SAFETY: `fd` is a dup of the original stdout owned by this module.
    let mut f = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(saved.fd) });
    let _ = f.write_all(bytes);
    let _ = f.flush();
}

#[cfg(not(any(unix, windows)))]
fn write_saved(_saved: &Saved, bytes: &[u8]) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_has_every_field_and_ok_follows_the_exit_code() {
        let ok = envelope("doctor", 0, None, None);
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["data"], serde_json::json!({}));
        assert_eq!(ok["schema_version"], SCHEMA_VERSION);
        let failed = envelope("build", 3, None, Some(serde_json::json!({"message": "x"})));
        assert_eq!(failed["ok"], false);
        assert!(failed["data"].is_null());
        assert_eq!(failed["error"]["message"], "x");
    }
}

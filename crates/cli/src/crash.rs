//! Crash reports (ROADMAP-2 goal 195). A panic writes a local report a user
//! can attach to a bug without leaking anything: no absolute paths, no
//! environment values, no source text. Only the version, platform,
//! subcommand name, panic location and a redacted, shortened message.
//!
//! Reports go to `$PLEDGE_CRASH_DIR`, or `<temp>/pledge-crash/`. Nothing is
//! sent anywhere.

use std::path::PathBuf;

/// Env var naming the report directory.
pub const CRASH_DIR_ENV: &str = "PLEDGE_CRASH_DIR";
/// Test hook: when set to `1`, `pledge` panics right after startup with a
/// message that carries a path, an env value and source text.
pub const FORCE_PANIC_ENV: &str = "PLEDGE_DEBUG_FORCE_PANIC";

const MAX_MESSAGE_CHARS: usize = 300;
const MAX_MESSAGE_LINES: usize = 3;
/// Env values shorter than this are left alone (`1`, `true`, `en`).
const MIN_ENV_VALUE_LEN: usize = 6;

/// Redact `text` for a crash report: absolute paths become `<path>`, any
/// env value in `env_values` becomes `<env>`, quoted or backticked spans
/// (where source snippets and user values live) become `<text>`, and the
/// result is cut to a few short lines of printable characters.
pub fn redact(text: &str, env_values: &[String]) -> String {
    // Paths first (a temp-dir path is also an env value, and redacting it
    // as one would leave the rest of the path behind), then env values,
    // then quoted spans.
    let mut s = text
        .lines()
        .take(MAX_MESSAGE_LINES)
        .map(scrub_paths)
        .collect::<Vec<_>>()
        .join("\n");
    let mut values: Vec<&String> = env_values
        .iter()
        .filter(|v| v.len() >= MIN_ENV_VALUE_LEN)
        .collect();
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    for v in values {
        s = s.replace(v.as_str(), "<env>");
    }
    let s = strip_quoted(&s);
    let s: String = s
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect();
    if s.chars().count() > MAX_MESSAGE_CHARS {
        let cut: String = s.chars().take(MAX_MESSAGE_CHARS).collect();
        format!("{cut}…")
    } else {
        s
    }
}

/// Replace the contents of `"…"`, `'…'` and `` `…` `` spans with `<text>`.
/// An unclosed quote redacts to the end of the line.
fn strip_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if matches!(c, '"' | '`') || (c == '\'' && !out.ends_with(|p: char| p.is_alphanumeric())) {
            out.push(c);
            out.push_str("<text>");
            for d in chars.by_ref() {
                if d == c {
                    out.push(c);
                    break;
                }
                if d == '\n' {
                    out.push('\n');
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Replace absolute-path-looking tokens (`/x`, `C:\x`, `\\host`, `~/x`)
/// with `<path>`.
fn scrub_paths(line: &str) -> String {
    line.split(' ')
        .map(|tok| {
            let t =
                tok.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ':' | ';' | '[' | ']'));
            let b = t.as_bytes();
            let absolute = t.starts_with('/')
                || t.starts_with("\\\\")
                || t.starts_with("~/")
                || (b.len() > 2
                    && b[0].is_ascii_alphabetic()
                    && b[1] == b':'
                    && (b[2] == b'\\' || b[2] == b'/'));
            if absolute && t.len() > 1 {
                tok.replace(t, "<path>")
            } else {
                tok.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A panic location as a crate-relative path: `crates/core/src/x.rs:1:2`
/// stays; a dependency in the cargo registry keeps only `<dep>/src/…`.
fn location(file: &str, line: u32, col: u32) -> String {
    let f = file.replace('\\', "/");
    let rel = match f.rfind("/src/") {
        Some(i) if f.starts_with('/') || f.as_bytes().get(1) == Some(&b':') => {
            let crate_dir = f[..i].rsplit('/').next().unwrap_or("dep");
            format!("{crate_dir}{}", &f[i..])
        }
        _ => f,
    };
    format!("{rel}:{line}:{col}")
}

/// The report text for a panic.
pub fn report(
    message: &str,
    loc: Option<(&str, u32, u32)>,
    command: &str,
    env_values: &[String],
) -> String {
    format!(
        "pledgepack crash report\n\
         version: {}\n\
         platform: {}-{}\n\
         command: {}\n\
         location: {}\n\
         message: {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        command,
        loc.map(|(f, l, c)| location(f, l, c))
            .unwrap_or_else(|| "unknown".into()),
        redact(message, env_values).replace('\n', "\n  "),
    )
}

fn crash_dir() -> PathBuf {
    std::env::var_os(CRASH_DIR_ENV)
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("pledge-crash"))
}

/// The subcommand name only (first argument that is not a flag): flags and
/// values can carry paths and secrets.
fn command_name() -> String {
    std::env::args()
        .skip(1)
        .find(|a| !a.starts_with('-'))
        .filter(|a| a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or_else(|| "none".into())
}

/// Install the panic hook. Keeps the default hook's output only when
/// `RUST_BACKTRACE` is set (a developer debugging locally).
pub fn install() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".into());
        // Not `std::env::vars()`: it panics on a non-UTF-8 value, and a
        // panic inside the panic hook aborts instead of exiting 101.
        let env_values: Vec<String> = crate::redact::env_pairs_lossy()
            .into_iter()
            .map(|(_, v)| v)
            .collect();
        let loc = info.location().map(|l| (l.file(), l.line(), l.column()));
        let text = report(&message, loc, &command_name(), &env_values);
        let dir = crash_dir();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let path = dir.join(format!("pledge-crash-{stamp}-{}.txt", std::process::id()));
        let written = std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(&path, &text))
            .is_ok();
        if std::env::var_os("RUST_BACKTRACE").is_some() {
            previous(info);
        }
        eprintln!("error: pledge crashed. This is a bug in pledgepack.");
        if written {
            eprintln!(
                "A redacted crash report (no paths, env values or source) was written to:\n  {}\n\
                 Please attach it to an issue.",
                path.display()
            );
        } else {
            eprintln!("{text}");
        }
    }));
}

/// Panic on purpose when [`FORCE_PANIC_ENV`] is `1` (tests only).
pub fn maybe_force_panic() {
    if std::env::var(FORCE_PANIC_ENV).as_deref() == Ok("1") {
        let cwd = std::env::current_dir().unwrap_or_default();
        let secret = std::env::var("PLEDGE_DEBUG_FORCE_PANIC_VALUE").unwrap_or_default();
        panic!(
            "forced panic while reading {}/src/app.tsx at `const apiKey = \"{secret}\";` (value {secret})",
            cwd.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_report_redacts_paths_env_values_and_source() {
        let env = vec!["s3cr3t-token-value".to_string(), "1".to_string()];
        let msg = "failed at C:\\Users\\me\\app\\src\\a.ts and /home/me/app/b.ts: \
                   `let password = 'hunter2';` token s3cr3t-token-value, \"quoted\" 1 ok";
        let r = report(
            msg,
            Some(("crates/core/src/engine.rs", 10, 5)),
            "build",
            &env,
        );
        for leak in [
            "Users",
            "/home/me",
            "hunter2",
            "s3cr3t",
            "let password",
            "quoted",
        ] {
            assert!(!r.contains(leak), "{leak} leaked: {r}");
        }
        assert!(r.contains("<path>"), "{r}");
        assert!(r.contains("<env>"), "{r}");
        assert!(
            r.contains("location: crates/core/src/engine.rs:10:5"),
            "{r}"
        );
        assert!(r.contains("command: build"), "{r}");
        assert!(r.contains("1 ok"), "short env values are kept: {r}");
    }

    #[test]
    fn registry_locations_keep_only_the_crate_and_file() {
        assert_eq!(
            location(
                "C:\\Users\\me\\.cargo\\registry\\src\\idx\\oxc-1.0\\src\\lib.rs",
                3,
                4
            ),
            "oxc-1.0/src/lib.rs:3:4"
        );
        assert_eq!(
            location("/home/me/.cargo/registry/src/idx/foo-2/src/a.rs", 1, 1),
            "foo-2/src/a.rs:1:1"
        );
        assert_eq!(
            location("crates/cli/src/main.rs", 7, 1),
            "crates/cli/src/main.rs:7:1"
        );
    }

    #[test]
    fn long_and_multiline_messages_are_cut() {
        let msg = format!("{}\nline2\nline3\nline4 secret", "x".repeat(1000));
        let r = redact(&msg, &[]);
        assert!(r.chars().count() <= MAX_MESSAGE_CHARS + 1);
        assert!(!r.contains("line4"));
    }
}

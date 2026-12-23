//! What the program prints for people: colours only where they are seen, and
//! no panic when the reader of a pipe has gone (`pledge build | head`).

use std::borrow::Cow;
use std::io::{IsTerminal, Write};
use std::sync::OnceLock;

/// Whether to colour a stream: `NO_COLOR` (no-color.org) turns colours off,
/// `FORCE_COLOR`/`CLICOLOR_FORCE` on; otherwise only a terminal gets them.
fn wants_color(is_terminal: bool, env: impl Fn(&str) -> Option<String>) -> bool {
    let set = |name: &str| env(name).filter(|v| !v.is_empty());
    if set("NO_COLOR").is_some() {
        return false;
    }
    if let Some(force) = set("FORCE_COLOR").or_else(|| set("CLICOLOR_FORCE")) {
        return force != "0" && force != "false";
    }
    is_terminal && env("TERM").as_deref() != Some("dumb")
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

pub fn stdout_color() -> bool {
    static COLOR: OnceLock<bool> = OnceLock::new();
    *COLOR.get_or_init(|| wants_color(std::io::stdout().is_terminal(), env))
}

pub fn stderr_color() -> bool {
    static COLOR: OnceLock<bool> = OnceLock::new();
    *COLOR.get_or_init(|| wants_color(std::io::stderr().is_terminal(), env))
}

/// `text` without its colour codes (`ESC [ … m`).
fn plain(text: &str) -> Cow<'_, str> {
    if !text.contains("\x1b[") {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\x1b[") {
        let code = &rest[at + 2..];
        let end = code
            .find(|c: char| !c.is_ascii_digit() && c != ';')
            .unwrap_or(code.len());
        if code[end..].starts_with('m') {
            out.push_str(&rest[..at]);
            rest = &code[end + 1..];
        } else {
            out.push_str(&rest[..at + 2]);
            rest = code;
        }
    }
    out.push_str(rest);
    out.into()
}

/// Print to stdout. A closed pipe is not an error: whoever read it is done.
pub fn out(text: &str) {
    let text = if stdout_color() {
        text.into()
    } else {
        plain(text)
    };
    let _ = std::io::stdout().write_all(text.as_bytes());
}

/// Print to stderr.
pub fn err(text: &str) {
    let text = if stderr_color() {
        text.into()
    } else {
        plain(text)
    };
    let _ = std::io::stderr().write_all(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_follows_the_reader_and_the_user() {
        let ask = |terminal, vars: &[(&str, &str)]| {
            wants_color(terminal, |name| {
                vars.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            })
        };
        assert!(ask(true, &[]));
        assert!(!ask(false, &[]));
        assert!(!ask(true, &[("NO_COLOR", "1"), ("FORCE_COLOR", "1")]));
        assert!(ask(true, &[("NO_COLOR", "")]));
        assert!(ask(false, &[("FORCE_COLOR", "1")]));
        assert!(!ask(true, &[("FORCE_COLOR", "0")]));
        assert!(!ask(true, &[("TERM", "dumb")]));
    }

    #[test]
    fn plain_text_keeps_everything_but_the_colours() {
        assert_eq!(plain("  \x1b[32m✓\x1b[0m a\x1b[1;31mb\x1b[0m"), "  ✓ ab");
        assert_eq!(plain("no codes"), "no codes");
        assert_eq!(plain("\x1b[2K x \x1b["), "\x1b[2K x \x1b[");
    }
}

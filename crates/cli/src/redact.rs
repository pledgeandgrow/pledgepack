//! Log/telemetry redaction (SECURITY-100 goal 15): secret env values must
//! never reach `warn!`/`error!` output — logs end up in CI artifacts and
//! terminals where a leaked credential survives forever.
//!
//! The writer redacts values whose *names* look like credentials
//! (SECRET/TOKEN/KEY/PASSWORD/etc.) — name-matched, not entropy-matched,
//! so an 8-char string like a project path can't be nuked by accident.

use std::io::Write;
use std::sync::{Arc, LazyLock};

const REDACTED: &str = "***redacted***";
const MIN_SECRET_LEN: usize = 8;

/// Env-name fragments treated as credential-bearing.
const SECRET_NAME_PARTS: &[&str] = &[
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PRIVATE",
    "CREDENTIAL",
    "AUTH",
    "SIGN",
    "SEED",
    "CERT",
    "API_KEY",
    "ACCESS_KEY",
];

/// Values of credential-named env vars, ≥ MIN_SECRET_LEN, collected once.
static SECRET_VALUES: LazyLock<Arc<Vec<String>>> = LazyLock::new(|| {
    let mut v: Vec<String> = std::env::vars()
        .filter(|(name, value)| {
            value.len() >= MIN_SECRET_LEN
                && SECRET_NAME_PARTS
                    .iter()
                    .any(|p| name.to_uppercase().contains(p))
        })
        .map(|(_, value)| value)
        .collect();
    // Longest first so a secret that is a prefix of another still matches.
    v.sort_by_key(|s| std::cmp::Reverse(s.len()));
    Arc::new(v)
});

/// A `MakeWriter` for `tracing_subscriber::fmt` that redacts collected
/// secret values on every emitted line.
#[derive(Clone)]
pub struct RedactingMakeWriter;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for RedactingMakeWriter {
    type Writer = RedactingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            inner: std::io::stderr(),
            secrets: SECRET_VALUES.clone(),
            pending: Vec::new(),
        }
    }
}

pub struct RedactingWriter {
    inner: std::io::Stderr,
    secrets: Arc<Vec<String>>,
    /// Partial line held between write() calls so a secret split across
    /// writes is still caught once its line completes.
    pending: Vec<u8>,
}

/// Replace every occurrence of `secrets` in `text` (the pure core shared
/// by the tracing writer and [`redact_known_secrets`]).
fn redact_using(text: &str, secrets: &[String]) -> String {
    let mut s = text.to_string();
    for secret in secrets {
        if s.contains(secret.as_str()) {
            s = s.replace(secret.as_str(), REDACTED);
        }
    }
    s
}

impl RedactingWriter {
    fn redact(&self, bytes: &[u8]) -> Vec<u8> {
        if self.secrets.is_empty() {
            return bytes.to_vec();
        }
        redact_using(&String::from_utf8_lossy(bytes), &self.secrets).into_bytes()
    }
}

impl Write for RedactingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.pending.extend_from_slice(buf);
        // Emit complete lines only; keep the tail buffered.
        while let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=nl).collect();
            self.inner.write_all(&self.redact(&line))?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.pending.is_empty() {
            let tail = std::mem::take(&mut self.pending);
            self.inner.write_all(&self.redact(&tail))?;
        }
        self.inner.flush()
    }
}

/// Standalone helper for non-tracing output (`println!`/`eprintln!` paths
/// that might carry a secret — e.g. error messages embedding env values).
pub fn redact_known_secrets(text: &str) -> String {
    redact_using(text, &SECRET_VALUES)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 15: a credential value embedded in log output is masked —
    /// every occurrence, on the same line — while unrelated text passes
    /// through untouched.
    #[test]
    fn redact_using_masks_all_secret_occurrences() {
        let secrets = vec!["s3cr3t-v4lue".to_string()];
        let out = redact_using("token=s3cr3t-v4lue; retry s3cr3t-v4lue done", &secrets);
        assert!(!out.contains("s3cr3t-v4lue"));
        assert_eq!(out.matches(REDACTED).count(), 2);
        assert!(out.contains("token=") && out.contains("done"));
        // Empty secret set is a no-op passthrough.
        assert_eq!(redact_using("plain", &[]), "plain");
    }
}

// Security & Integrity features: #81 SRI hashes, #82 CSP generation,
// #83 dependency vulnerability scanning, #84 license compliance checking.

use base64::{Engine, engine::general_purpose};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// Validates that a resolved path is within the given base directory.
/// Returns the canonicalized path if safe, or None if path traversal is detected.
fn safe_path_within(base: &Path, input: &str) -> Option<PathBuf> {
    // Skip external URLs
    if input.starts_with("http://") || input.starts_with("https://") || input.starts_with("//") {
        return None;
    }
    let joined = base.join(input.trim_start_matches('/'));
    // Lexically normalize to detect traversal
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    let mut base_normalized = PathBuf::new();
    for component in base.components() {
        match component {
            std::path::Component::ParentDir => {
                base_normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => base_normalized.push(other.as_os_str()),
        }
    }
    if normalized.starts_with(&base_normalized) {
        Some(normalized)
    } else {
        None
    }
}

/// Generate a cryptographically random hex token — e.g. for the dev
/// server's access token (PR-100 goal 18). `byte_len`
/// is the number of random bytes before hex-encoding, so the returned
/// string is `byte_len * 2` hex characters.
pub fn generate_random_token(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    hex::encode(bytes)
}

// ── Feature 81: Subresource Integrity (SRI) hashes ────────────────────

/// Generate SRI hash for a file's content (SHA-384 — the hash function
/// recommended by the SRI spec and documented for this feature).
pub fn generate_sri_hash(content: &[u8]) -> String {
    generate_sri_hash_with(content, "sha384")
}

/// SRI / CSP hash with an explicit algorithm (`sha256`, `sha384`, `sha512`;
/// anything else falls back to `sha384`). CONTRACT §5: `integrity` uses the
/// build policy's `sri` algorithm.
pub fn generate_sri_hash_with(content: &[u8], algorithm: &str) -> String {
    match algorithm {
        "sha256" => format!("sha256-{}", base64_encode(&sha2::Sha256::digest(content))),
        "sha512" => format!("sha512-{}", base64_encode(&sha2::Sha512::digest(content))),
        _ => format!("sha384-{}", base64_encode(&sha2::Sha384::digest(content))),
    }
}

/// Raw text of every inline `<script>` (no `src`) and `<style>` element in
/// `html`, exactly as the browser hashes it for CSP (never trimmed).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InlineBlocks {
    pub scripts: Vec<String>,
    pub styles: Vec<String>,
}

/// Collect inline script/style bodies (CONTRACT §6, ROADMAP goals 34–35).
/// JSON data blocks (`type="application/json"` / `importmap`) count as
/// scripts too: CSP governs them like any other inline script.
pub fn inline_blocks(html: &str) -> InlineBlocks {
    let document = Html::parse_document(html);
    let mut out = InlineBlocks::default();
    if let Ok(sel) = Selector::parse("script") {
        for el in document.select(&sel) {
            if el.value().attr("src").is_none() {
                out.scripts.push(el.text().collect());
            }
        }
    }
    if let Ok(sel) = Selector::parse("style") {
        for el in document.select(&sel) {
            out.styles.push(el.text().collect());
        }
    }
    out
}

/// Byte offset spans of every HTML tag matching `wanted_names`
/// (case-insensitive) in `html`, returned as `(tag_start, tag_end_exclusive)`
/// where `tag_end` is just past the closing `>`. Attribute values may contain
/// `>` inside quotes, so the scan is quote-aware rather than a naive find.
///
/// Like the HTML tokenizer, it never looks inside `<!-- comments -->` or the
/// raw text of `<script>`/`<style>` elements: a commented-out `<script>`, or
/// `"<script src=x>"` in a JS string, is not a tag (BUGS-2026-12-17 #5).
fn tag_spans(html: &str, wanted_names: &[&str]) -> Vec<(usize, usize)> {
    let bytes = html.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            i = comment_end(bytes, i);
            continue;
        }
        let name_start = i + 1;
        if name_start >= bytes.len() || bytes[name_start] == b'/' || bytes[name_start] == b'!' {
            i += 1;
            continue;
        }
        let mut j = name_start;
        while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
            j += 1;
        }
        let name = &html[name_start..j];
        let raw_text = name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style");
        // An empty wanted list scans every tag (used by inline-handler
        // detection, which cares about attributes, not element names).
        let wanted =
            wanted_names.is_empty() || wanted_names.iter().any(|w| name.eq_ignore_ascii_case(w));
        if !wanted && !raw_text {
            i = j;
            continue;
        }
        // Scan to the closing '>' honoring quoted attribute values.
        let mut quote = 0u8;
        let mut k = j;
        while k < bytes.len() {
            match bytes[k] {
                b'"' | b'\'' => {
                    if quote == 0 {
                        quote = bytes[k];
                    } else if quote == bytes[k] {
                        quote = 0;
                    }
                }
                b'>' if quote == 0 => break,
                _ => {}
            }
            k += 1;
        }
        if k >= bytes.len() {
            break;
        }
        if wanted {
            spans.push((i, k + 1));
        }
        i = k + 1;
        if raw_text {
            // Skip the element's raw text up to its end tag.
            let close = format!("</{}", name.to_ascii_lowercase());
            i = find_ascii_ci(bytes, i, close.as_bytes()).unwrap_or(bytes.len());
        }
    }
    spans
}

/// Offset just past the comment that starts at `start` (`<!--`), using the
/// HTML tokenizer's rules: `<!-->` and `<!--->` close at once, otherwise the
/// first `-->` or `--!>` ends it. An unterminated comment runs to the end.
fn comment_end(bytes: &[u8], start: usize) -> usize {
    let body = start + 4;
    if bytes[body..].starts_with(b">") {
        return body + 1;
    }
    if bytes[body..].starts_with(b"->") {
        return body + 2;
    }
    let mut p = body;
    while p < bytes.len() {
        if bytes[p..].starts_with(b"-->") {
            return p + 3;
        }
        if bytes[p..].starts_with(b"--!>") {
            return p + 4;
        }
        p += 1;
    }
    bytes.len()
}

/// First index `>= from` where `needle` (lowercase ASCII) occurs in `hay`,
/// ignoring ASCII case.
fn find_ascii_ci(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > hay.len() || needle.is_empty() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
        .map(|p| from + p)
}

/// Extract an attribute value from a tag's text (handles `'`/`"` quoted and
/// unquoted forms). Case-insensitive on the attribute name.
fn tag_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_'))
        {
            i += 1;
        }
        let name = &tag[start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let vstart = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let value = &tag[vstart..i.min(bytes.len())];
                i += 1;
                if name.eq_ignore_ascii_case(attr) {
                    return Some(value);
                }
            } else {
                let vstart = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                if name.eq_ignore_ascii_case(attr) {
                    return Some(&tag[vstart..i]);
                }
            }
        } else if name.eq_ignore_ascii_case(attr) {
            return Some("");
        }
        // Only force progress when no name was consumed — after a parsed
        // name `i` already sits at the following attribute, and +1 would
        // eat its first character (`<script src=` → attr `rc` missed).
        if i == start {
            // Skip one character, not one byte: a non-ASCII character here
            // (`<script 𐭀 src=…>`) would leave `i` inside it.
            i += 1;
            while i < bytes.len() && !tag.is_char_boundary(i) {
                i += 1;
            }
        }
    }
    None
}

/// Generate SRI integrity attributes for all script and link tags in HTML.
///
/// Rewrites tags in place by scanning for real `<script>`/`<link>` elements
/// (any attribute order — `<script type="module" src=…>` is covered, which a
/// literal `<script src="…"` substring search silently missed) and inserting
/// `integrity`/`crossorigin` before the tag's closing `>`. External URLs,
/// tags that already carry `integrity`, and paths that escape `out_dir` are
/// left alone.
pub fn inject_sri_into_html(html: &str, out_dir: &Path) -> String {
    inject_sri_into_html_with(html, out_dir, "sha384")
}

/// [`inject_sri_into_html`] with an explicit hash algorithm.
pub fn inject_sri_into_html_with(html: &str, out_dir: &Path, algorithm: &str) -> String {
    inject_sri_into_html_based(html, out_dir, algorithm, "/")
}

/// The output-relative path of an asset URL emitted with `base`, or `None`
/// for a URL that is not one of this build's files. `base` may be a path
/// (`/app/`) or an absolute CDN URL (`https://cdn.example.com/app/`), and the
/// query and fragment are dropped (`app.js?v=1` is `app.js`).
fn local_asset_path<'u>(url: &'u str, base: &str) -> Option<&'u str> {
    let url = &url[..url.find(['?', '#']).unwrap_or(url.len())];
    let base = base.trim_end_matches('/');
    let external =
        |u: &str| u.starts_with("http://") || u.starts_with("https://") || u.starts_with("//");
    if !base.is_empty()
        && let Some(rest) = url.strip_prefix(base)
        && (rest.is_empty() || rest.starts_with('/'))
    {
        return Some(rest);
    }
    if external(url) || url.starts_with("data:") {
        return None;
    }
    Some(url)
}

/// [`inject_sri_into_html_with`] for a build whose asset URLs carry the
/// configured `base`: those are hashed too, including CDN URLs (where SRI
/// matters most). A local-looking asset that cannot be read is reported.
pub fn inject_sri_into_html_based(
    html: &str,
    out_dir: &Path,
    algorithm: &str,
    base: &str,
) -> String {
    let spans = tag_spans(html, &["script", "link"]);
    if spans.is_empty() {
        return html.to_string();
    }

    let mut result = String::with_capacity(html.len() + 4096);
    let mut cursor = 0;
    for (start, end) in spans {
        let tag = &html[start..end];
        // Bytes, not `str` slicing: byte 7 can fall inside a multi-byte
        // character (`<link é ...>`), which panicked.
        let is_script = tag.len() >= 7 && tag.as_bytes()[1..7].eq_ignore_ascii_case(b"script");

        let url = if is_script {
            tag_attr(tag, "src")
        } else {
            // Browsers enforce SRI on <link rel="stylesheet"> and honor
            // integrity on preload/modulepreload hints — a tampered
            // preloaded chunk is the same attack surface as a script tag.
            match tag_attr(tag, "rel") {
                Some(rel)
                    if rel.eq_ignore_ascii_case("stylesheet")
                        || rel.eq_ignore_ascii_case("modulepreload")
                        || rel.eq_ignore_ascii_case("preload") =>
                {
                    tag_attr(tag, "href")
                }
                _ => None,
            }
        };

        let local = url.and_then(|u| local_asset_path(u, base).map(|p| (u, p)));
        let rewritten = match local {
            Some((u, path)) if tag_attr(tag, "integrity").is_none() => {
                match safe_path_within(out_dir, path) {
                    Some(file_path) => match std::fs::read(&file_path) {
                        Ok(content) => {
                            let integrity = generate_sri_hash_with(&content, algorithm);
                            // Insert before the closing '>' (or '/>').
                            let insert_at = if tag.ends_with("/>") {
                                tag.len() - 2
                            } else {
                                tag.len() - 1
                            };
                            format!(
                                "{} integrity=\"{}\" crossorigin=\"anonymous\"{}",
                                &tag[..insert_at],
                                integrity,
                                &tag[insert_at..]
                            )
                        }
                        Err(e) => {
                            warn!("No SRI for '{}': cannot read {}: {}", u, path, e);
                            tag.to_string()
                        }
                    },
                    None => {
                        warn!("Skipping SRI for '{}': path traversal detected", u);
                        tag.to_string()
                    }
                }
            }
            _ => tag.to_string(),
        };
        result.push_str(&html[cursor..start]);
        result.push_str(&rewritten);
        cursor = end;
    }
    result.push_str(&html[cursor..]);
    result
}

// ── Feature 82: Content Security Policy generation ────────────────────

pub struct CspGenerator {
    script_src: Vec<String>,
    style_src: Vec<String>,
    img_src: Vec<String>,
    font_src: Vec<String>,
    connect_src: Vec<String>,
    inline_script_hashes: Vec<String>,
    inline_style_hashes: Vec<String>,
    /// Build emitted `.wasm` — emit `wasm-src` and allow `'wasm-unsafe-eval'`
    /// in script-src (browsers gate WebAssembly compilation there).
    wasm: bool,
    /// Cross-origin isolation (COEP require-corp + COOP same-origin) —
    /// opt-in, needed for SharedArrayBuffer.
    coep: bool,
    /// Require Trusted Types for script sinks.
    trusted_types: bool,
    /// `report-uri` endpoint for violation reports (e.g.
    /// `/__pledge_csp_report` on the dev server, or an external collector).
    report_uri: Option<String>,
    /// `'strict-dynamic'` (goal 177): trust flows from the hashed bootstrap.
    strict_dynamic: bool,
}

impl CspGenerator {
    pub fn new() -> Self {
        Self {
            script_src: vec!["'self'".to_string()],
            style_src: vec!["'self'".to_string()],
            img_src: vec!["'self'".to_string(), "data:".to_string()],
            font_src: vec!["'self'".to_string()],
            connect_src: vec!["'self'".to_string()],
            inline_script_hashes: Vec::new(),
            inline_style_hashes: Vec::new(),
            wasm: false,
            coep: false,
            trusted_types: false,
            report_uri: None,
            strict_dynamic: false,
        }
    }

    /// Emit `'strict-dynamic'` (goal 177). Pair it with
    /// [`strict_dynamic_bootstrap`]: browsers then ignore `'self'` and run
    /// only hashed inline scripts and what they load.
    pub fn set_strict_dynamic(&mut self, on: bool) {
        self.strict_dynamic = on;
    }

    pub fn set_wasm(&mut self, wasm: bool) {
        self.wasm = wasm;
    }

    pub fn set_coep(&mut self, coep: bool) {
        self.coep = coep;
    }

    pub fn set_trusted_types(&mut self, enabled: bool) {
        self.trusted_types = enabled;
    }

    /// `;` or whitespace in a URI would break out of the directive — reject
    /// rather than emit a parseable-injection.
    pub fn set_report_uri(&mut self, uri: Option<&str>) {
        if let Some(u) = uri {
            if u.contains(';') || u.chars().any(char::is_whitespace) {
                warn!("CSP: report URI '{u}' contains illegal characters — skipped");
                return;
            }
            self.report_uri = Some(u.to_string());
        }
    }

    pub fn analyze_html(&mut self, html: &str) {
        let document = Html::parse_fragment(html);

        // Inline scripts: <script> tags without a src attribute. See the
        // comment on the selectors in `inject_sri_into_html` above — these
        // are static literals, so a parse failure means the selector itself
        // is broken; skip that pass rather than panic (goal 20).
        match Selector::parse("script") {
            Ok(script_sel) => {
                for element in document.select(&script_sel) {
                    // Skip scripts with src= attribute (external scripts)
                    if element.value().attr("src").is_some() {
                        continue;
                    }
                    // CSP hashing is over the element's EXACT text content —
                    // never trimmed or entity-processed. <script> is a raw-text
                    // element so html5ever yields the literal source bytes; a
                    // trimmed hash would not match what the browser computes
                    // and the policy would block the app's own inline script.
                    let inline_code: String = element.text().collect::<String>();
                    if !inline_code.is_empty() {
                        let hash = generate_sri_hash(inline_code.as_bytes());
                        self.inline_script_hashes.push(format!("'{}'", hash));
                    }
                }
            }
            Err(_) => warn!(
                "CSP: failed to parse internal selector 'script', skipping inline-script hashing"
            ),
        }

        // Inline styles: <style> tags
        let Ok(style_sel) = Selector::parse("style") else {
            warn!("CSP: failed to parse internal selector 'style', skipping inline-style hashing");
            return;
        };
        for element in document.select(&style_sel) {
            // Same raw-byte rule as scripts — no trimming.
            let inline_css: String = element.text().collect::<String>();
            if !inline_css.is_empty() {
                let hash = generate_sri_hash(inline_css.as_bytes());
                self.inline_style_hashes.push(format!("'{}'", hash));
            }
        }
    }

    /// Allow the origin of an absolute (CDN) `base`, from which every script,
    /// stylesheet, font and image of the build is loaded. A path base, or
    /// anything that is not an http(s) URL, adds nothing.
    pub fn allow_base_origin(&mut self, base: &str) {
        let Some(rest) = base
            .strip_prefix("https://")
            .map(|r| ("https", r))
            .or_else(|| base.strip_prefix("http://").map(|r| ("http", r)))
        else {
            return;
        };
        let host = rest.1.split('/').next().unwrap_or("");
        let valid = !host.is_empty()
            && host.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')
            });
        if !valid {
            return;
        }
        let origin = format!("{}://{}", rest.0, host);
        self.add_script_src(&origin);
        self.add_style_src(&origin);
        for list in [&mut self.img_src, &mut self.font_src, &mut self.connect_src] {
            if !list.contains(&origin) {
                list.push(origin.clone());
            }
        }
    }

    pub fn add_script_src(&mut self, src: &str) {
        self.script_src.push(src.to_string());
    }

    pub fn add_style_src(&mut self, src: &str) {
        self.style_src.push(src.to_string());
    }

    pub fn generate(&self) -> String {
        let mut directives = Vec::new();
        directives.push("default-src 'self'".to_string());

        let mut scripts = self.script_src.clone();
        if self.strict_dynamic {
            // `'self'` stays for CSP2 browsers, which ignore 'strict-dynamic'.
            scripts.insert(0, "'strict-dynamic'".to_string());
        }
        scripts.extend(self.inline_script_hashes.clone());
        if self.wasm {
            // WebAssembly compilation is gated by script-src — without
            // 'wasm-unsafe-eval' a self-hosted .wasm build breaks.
            scripts.push("'wasm-unsafe-eval'".to_string());
        }
        directives.push(format!("script-src {}", scripts.join(" ")));

        let mut styles = self.style_src.clone();
        styles.extend(self.inline_style_hashes.clone());
        directives.push(format!("style-src {}", styles.join(" ")));

        directives.push(format!("img-src {}", self.img_src.join(" ")));
        directives.push(format!("font-src {}", self.font_src.join(" ")));
        directives.push(format!("connect-src {}", self.connect_src.join(" ")));
        directives.push("object-src 'none'".to_string());
        directives.push("base-uri 'self'".to_string());
        directives.push("frame-ancestors 'none'".to_string());
        directives.push("form-action 'self'".to_string());
        directives.push("worker-src 'self'".to_string());
        directives.push("manifest-src 'self'".to_string());
        if self.wasm {
            directives.push("wasm-src 'self'".to_string());
        }
        if self.trusted_types {
            directives.push("require-trusted-types-for 'script'".to_string());
        }
        if let Some(uri) = &self.report_uri {
            directives.push(format!("report-uri {}", uri));
        }

        directives.join("; ")
    }

    /// CSP usable inside a `<meta http-equiv>` tag: see [`meta_csp`] —
    /// the rest is identical to the header policy.
    pub fn generate_meta(&self) -> String {
        meta_csp(&self.generate())
    }

    pub fn generate_headers_file(&self, _out_dir: &Path) -> String {
        let csp = self.generate();
        let coop = if self.coep {
            "same-origin"
        } else {
            "same-origin-allow-popups"
        };
        let mut headers = format!(
            "/*\n  Content-Security-Policy: {csp}\n  X-Content-Type-Options: nosniff\n  X-Frame-Options: DENY\n  Referrer-Policy: strict-origin-when-cross-origin\n  Permissions-Policy: camera=(), microphone=(), geolocation=(), payment=(), usb=()\n  Cross-Origin-Opener-Policy: {coop}\n  Cross-Origin-Resource-Policy: same-origin\n  X-Permitted-Cross-Domain-Policies: none\n  X-DNS-Prefetch-Control: off\n"
        );
        if self.coep {
            headers.push_str("  Cross-Origin-Embedder-Policy: require-corp\n");
        }
        headers
    }
}

impl Default for CspGenerator {
    fn default() -> Self {
        Self::new()
    }
}

/// ROADMAP-2 goal 177: rewrite a built page for a `'strict-dynamic'` CSP.
///
/// Under `'strict-dynamic'` browsers ignore `'self'` and host allowlists:
/// only scripts with a matching nonce or hash run, plus whatever those
/// scripts load. Every parser-inserted `<script src>` is replaced by one
/// inline bootstrap (hashed into the CSP by [`CspGenerator::analyze_html`])
/// that inserts the same scripts, in the same order (`async = false`), with
/// their `integrity` and `crossorigin` intact, so SRI still applies and the
/// app's own `import()` of lazy chunks is trusted transitively. With
/// Trusted Types on, the URLs pass through a `pledge#boot` policy that only
/// returns this fixed list. `<link rel=modulepreload>` hints are dropped:
/// they are not scripts and would be blocked. Pages without external
/// scripts are returned unchanged.
/// Decode the HTML character references an attribute value can carry
/// (`&amp;` in a `?a=1&amp;b=2` URL, numeric references): the bootstrap
/// sets the URL from script, where no HTML decoding happens.
fn decode_attr_entities(v: &str) -> String {
    if !v.contains('&') {
        return v.to_string();
    }
    let mut out = String::with_capacity(v.len());
    let mut rest = v;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[1..].find(';').map(|j| j + 1).filter(|j| *j <= 10);
        let decoded = end.and_then(|j| {
            let name = &rest[1..j];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            c.map(|c| (c, j))
        });
        match decoded {
            Some((c, j)) => {
                out.push(c);
                rest = &rest[j + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn strict_dynamic_bootstrap(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    let mut scripts: Vec<serde_json::Value> = Vec::new();
    let mut first_script: Option<usize> = None;
    for (s, e) in tag_spans(html, &["script", "link"]) {
        let tag = &html[s..e];
        if lower[s..].starts_with("<link") {
            if tag_attr(tag, "rel").is_some_and(|r| r.eq_ignore_ascii_case("modulepreload")) {
                cuts.push((s, e));
            }
            continue;
        }
        let Some(src) = tag_attr(tag, "src") else {
            continue;
        };
        let close = lower[e..]
            .find("</script>")
            .map(|i| e + i + "</script>".len())
            .unwrap_or(e);
        cuts.push((s, close));
        first_script.get_or_insert(s);
        // `crossorigin` keeps its value (`use-credentials` must not become
        // `anonymous`); a bare attribute or a hashed script means anonymous.
        let crossorigin = match tag_attr(tag, "crossorigin") {
            Some(v) if v.eq_ignore_ascii_case("use-credentials") => "use-credentials",
            Some(_) => "anonymous",
            None if tag_attr(tag, "integrity").is_some() => "anonymous",
            None => "",
        };
        let nomodule = tag_attr(tag, "nomodule").is_some();
        scripts.push(serde_json::json!([
            decode_attr_entities(src),
            decode_attr_entities(tag_attr(tag, "integrity").unwrap_or("")),
            tag_attr(tag, "type").unwrap_or(""),
            crossorigin,
            if nomodule { 1 } else { 0 },
        ]));
    }
    let Some(at) = first_script else {
        return html.to_string();
    };
    let list = serde_json::to_string(&scripts)
        .unwrap_or_else(|_| "[]".into())
        .replace("</", "<\\/");
    let boot = format!(
        "<script>(function(){{var d=document,L={list},m=\"noModule\"in HTMLScriptElement.prototype,t=window.trustedTypes&&trustedTypes.createPolicy(\"pledge#boot\",{{createScriptURL:function(u){{for(var i=0;i<L.length;i++)if(L[i][0]===u)return u;throw new TypeError(\"pledge#boot: \"+u)}}}});L.forEach(function(s){{if(s[4]&&m)return;var e=d.createElement(\"script\");if(s[2])e.type=s[2];e.async=false;if(s[1])e.integrity=s[1];if(s[3])e.crossOrigin=s[3];e.src=t?t.createScriptURL(s[0]):s[0];d.head.appendChild(e)}})}})()</script>"
    );
    cuts.sort();
    let mut out = String::with_capacity(html.len() + boot.len());
    let mut pos = 0;
    for (s, e) in cuts {
        if s < pos {
            continue;
        }
        out.push_str(&html[pos..s]);
        if s == at {
            out.push_str(&boot);
        }
        pos = e;
    }
    out.push_str(&html[pos..]);
    out
}

/// A policy reduced to what a `<meta http-equiv>` CSP may carry: browsers
/// ignore `frame-ancestors`, `report-uri`, `report-to` and `sandbox` there
/// (with a console warning each), so they only belong in the header.
pub fn meta_csp(csp: &str) -> String {
    csp.split(';')
        .map(str::trim)
        .filter(|d| {
            let name = d
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            !d.is_empty()
                && !matches!(
                    name.as_str(),
                    "frame-ancestors" | "report-uri" | "report-to" | "sandbox"
                )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Insert `<meta http-equiv="Content-Security-Policy" content="csp">` right
/// after `<head ...>` — the `_headers` file only works on Netlify-style
/// static hosts; the meta tag carries the same policy everywhere else,
/// minus the header-only directives (see [`meta_csp`]).
/// If the HTML already has a CSP meta tag it is left untouched.
pub fn inject_csp_meta(html: &str, csp: &str) -> String {
    if html.contains("http-equiv=\"Content-Security-Policy\"")
        || html.contains("http-equiv='Content-Security-Policy'")
    {
        return html.to_string();
    }
    let csp = meta_csp(csp);
    let escaped = csp
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    // ROADMAP goal 1: `<header>` is not `<head>`, and a document without
    // `<head>` gets one instead of losing the policy.
    crate::html_doc::inject_head_start(
        html,
        &format!("<meta http-equiv=\"Content-Security-Policy\" content=\"{escaped}\">"),
    )
}

/// Scan emitted HTML for inline event handlers (`onclick=`, `onload=` …).
///
/// Returns the offending attribute names found. Inline handlers require
/// `'unsafe-inline'` to run under CSP — emitted markup carrying them either
/// breaks the policy or silently fails. Under `security.preset = "strict"`
/// the build refuses to ship them; otherwise they are a loud warning.
pub fn detect_inline_handlers(html: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (start, end) in tag_spans(html, &[]) {
        let tag = &html[start..end];
        let bytes = tag.as_bytes();
        let mut i = 1;
        // Skip the tag name.
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
            i += 1;
        }
        // Walk attributes; collect names beginning with "on".
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] == b'>' || bytes[i] == b'/' {
                break;
            }
            let nstart = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'>'
            {
                i += 1;
            }
            let name = &tag[nstart..i];
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'=' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let q = bytes[i];
                    i += 1;
                    while i < bytes.len() && bytes[i] != q {
                        i += 1;
                    }
                    i += 1;
                } else {
                    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                        i += 1;
                    }
                }
            }
            if name.len() > 2 && name.as_bytes()[..2].eq_ignore_ascii_case(b"on") {
                found.push(name.to_ascii_lowercase());
            }
        }
    }
    found
}

pub fn generate_csp_from_build(
    html: &str,
    out_dir: &Path,
    sec: &crate::config::SecurityConfig,
) -> String {
    generate_csp_from_build_based(html, out_dir, sec, "/")
}

/// [`generate_csp_from_build`] for a build served from `base`: with an
/// absolute CDN base, its origin is allowed, or every asset is blocked.
pub fn generate_csp_from_build_based(
    html: &str,
    out_dir: &Path,
    sec: &crate::config::SecurityConfig,
    base: &str,
) -> String {
    let mut csp_gen = CspGenerator::new();
    csp_gen.analyze_html(html);
    csp_gen.allow_base_origin(base);
    csp_gen.set_coep(sec.coep);
    csp_gen.set_trusted_types(sec.trusted_types);
    csp_gen.set_report_uri(sec.report_uri.as_deref());
    csp_gen.set_strict_dynamic(sec.csp == "strict-dynamic");
    // Emit wasm-src + 'wasm-unsafe-eval' only when the build actually
    // produced WebAssembly — no point widening the policy otherwise.
    let mut emitted = Vec::new();
    collect_files(out_dir, &mut std::collections::HashSet::new(), &mut emitted);
    let has_wasm = emitted.iter().any(|p| {
        p.extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("wasm"))
    });
    csp_gen.set_wasm(has_wasm);
    let headers = csp_gen.generate_headers_file(out_dir);

    let headers_path = out_dir.join("_headers");
    if let Err(e) = std::fs::write(&headers_path, &headers) {
        warn!("Failed to write _headers file: {}", e);
    } else {
        info!(
            "Generated CSP _headers file at {}",
            crate::display_path(&headers_path)
        );
    }

    csp_gen.generate()
}

// ── Feature 83: Dependency vulnerability scanning ─────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vulnerability {
    pub package: String,
    pub version: String,
    pub severity: VulnerabilitySeverity,
    pub title: String,
    pub cve: Option<String>,
    pub url: Option<String>,
    pub patch_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VulnerabilitySeverity {
    Critical,
    High,
    Medium,
    Low,
    Info,
}

impl VulnerabilitySeverity {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Critical => "CRITICAL",
            Self::High => "HIGH",
            Self::Medium => "MEDIUM",
            Self::Low => "LOW",
            Self::Info => "INFO",
        }
    }
    pub fn color(&self) -> &'static str {
        match self {
            Self::Critical | Self::High => "\x1b[31m",
            Self::Medium => "\x1b[33m",
            Self::Low => "\x1b[36m",
            Self::Info => "\x1b[90m",
        }
    }
}

/// Where vulnerability results came from — honest labelling matters: a
/// "no vulnerabilities found" line means very different things depending on
/// whether OSV.dev actually answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VulnScanSource {
    /// Live response from OSV.dev.
    Osv,
    /// Cached response from a previous successful query (offline run).
    Cached,
    /// OSV.dev unreachable and no cache — the scan did NOT happen.
    Unavailable,
    /// No installed dependencies found to check.
    NoDeps,
}

/// Result of a dependency vulnerability scan.
#[derive(Debug, Clone)]
pub struct VulnScan {
    pub vulnerabilities: Vec<Vulnerability>,
    pub source: VulnScanSource,
}

const OSV_ENDPOINT: &str = "https://api.osv.dev/v1/querybatch";
const OSV_CACHE_FILE: &str = "node_modules/.pledge-cache/osv-cache.json";
/// Cached OSV results are reused for this long between live refreshes.
const OSV_CACHE_TTL_SECS: u64 = 24 * 3600;

/// Collect `name -> version` for *installed* packages (concrete versions —
/// OSV needs an exact version, a `^x.y.z` range cannot be queried).
fn installed_packages(root: &Path) -> Vec<(String, String)> {
    let mut deps = Vec::new();
    let nm = root.join("node_modules");
    let Ok(entries) = std::fs::read_dir(&nm) else {
        return deps;
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('@') {
            if let Ok(scoped) = std::fs::read_dir(&p) {
                for se in scoped.flatten() {
                    let sp = se.path();
                    if sp.is_dir() {
                        dirs.push(sp);
                    }
                }
            }
        } else {
            dirs.push(p);
        }
    }
    for dir in dirs {
        let pj = dir.join("package.json");
        let Ok(content) = std::fs::read_to_string(&pj) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let (Some(name), Some(version)) = (
            json.get("name").and_then(|v| v.as_str()),
            json.get("version").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        deps.push((name.to_string(), version.to_string()));
    }
    deps
}

#[derive(Serialize, Deserialize)]
struct OsvCache {
    fetched_at: u64,
    /// `name@version` -> vulns
    results: HashMap<String, Vec<Vulnerability>>,
}

fn osv_cache_path(root: &Path) -> PathBuf {
    root.join(OSV_CACHE_FILE)
}

/// The cached OSV results, only when their MAC verifies under the local
/// cache key (SECURITY-100 #58): `osv-cache.json` sits under `node_modules`,
/// where any package's install script can write, and a forged "clean" file
/// would silence real advisories. An unsigned or tampered file is a miss.
fn read_osv_cache(root: &Path) -> Option<OsvCache> {
    let path = osv_cache_path(root);
    let raw = std::fs::read(&path).ok()?;
    let key = pledgepack_cache::local_integrity_key(path.parent()?);
    let Some(payload) = pledgepack_cache::verify_blob(&key, &raw) else {
        warn!(
            "OSV result cache {} failed integrity verification — ignoring it",
            crate::display_path(&path)
        );
        return None;
    };
    serde_json::from_slice(payload).ok()
}

fn write_osv_cache(root: &Path, results: &HashMap<String, Vec<Vulnerability>>) {
    let cache = OsvCache {
        fetched_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        results: results.clone(),
    };
    if let Ok(json) = serde_json::to_vec(&cache) {
        let path = osv_cache_path(root);
        let Some(parent) = path.parent() else { return };
        let _ = std::fs::create_dir_all(parent);
        let key = pledgepack_cache::local_integrity_key(parent);
        // Atomic: a concurrent reader never sees a half-written file.
        let _ = pledgepack_cache::atomic_write(&path, &pledgepack_cache::protect_blob(&key, &json));
    }
}

fn severity_from_osv(v: &serde_json::Value) -> VulnerabilitySeverity {
    // GHSA entries carry database_specific.severity: CRITICAL/HIGH/MODERATE/LOW
    if let Some(s) = v
        .get("database_specific")
        .and_then(|d| d.get("severity"))
        .and_then(|s| s.as_str())
    {
        return match s.to_ascii_uppercase().as_str() {
            "CRITICAL" => VulnerabilitySeverity::Critical,
            "HIGH" => VulnerabilitySeverity::High,
            "MODERATE" | "MEDIUM" => VulnerabilitySeverity::Medium,
            "LOW" => VulnerabilitySeverity::Low,
            _ => VulnerabilitySeverity::Info,
        };
    }
    // Unknown severity: report as Medium rather than risk silently
    // under-labelling a real advisory.
    VulnerabilitySeverity::Medium
}

fn osv_vuln_to_finding(pkg: &str, ver: &str, v: &serde_json::Value) -> Vulnerability {
    let id = v
        .get("id")
        .and_then(|i| i.as_str())
        .unwrap_or("")
        .to_string();
    let cve = v
        .get("aliases")
        .and_then(|a| a.as_array())
        .and_then(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .find(|x| x.starts_with("CVE-"))
        })
        .map(|s| s.to_string());
    let patch_version = v.get("affected").and_then(|a| a.as_array()).and_then(|a| {
        a.iter().find_map(|aff| {
            aff.get("ranges")?.as_array()?.iter().find_map(|r| {
                r.get("events")?.as_array()?.iter().find_map(|e| {
                    e.get("fixed")
                        .and_then(|f| f.as_str())
                        .map(|s| s.to_string())
                })
            })
        })
    });
    Vulnerability {
        package: pkg.to_string(),
        version: ver.to_string(),
        severity: severity_from_osv(v),
        title: v
            .get("summary")
            .and_then(|s| s.as_str())
            .unwrap_or("Vulnerability reported by OSV")
            .to_string(),
        cve,
        url: Some(format!("https://osv.dev/vulnerability/{}", id)),
        patch_version,
    }
}

/// Query OSV.dev for the given `(name, version)` pairs. Returns a map of
/// `name@version` -> findings (only entries WITH vulns are present).
fn query_osv(deps: &[(String, String)]) -> anyhow::Result<HashMap<String, Vec<Vulnerability>>> {
    let endpoint = std::env::var("PLEDGE_OSV_ENDPOINT")
        .ok()
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| OSV_ENDPOINT.to_string());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .build()
        .into();

    let mut out: HashMap<String, Vec<Vulnerability>> = HashMap::new();
    for chunk in deps.chunks(1000) {
        let queries: Vec<serde_json::Value> = chunk
            .iter()
            .map(|(name, version)| {
                serde_json::json!({
                    "package": {"name": name, "ecosystem": "npm"},
                    "version": version,
                })
            })
            .collect();
        let body = serde_json::json!({ "queries": queries });
        let mut resp = agent.post(&endpoint).send_json(&body)?;
        let text = resp.body_mut().read_to_string()?;
        let parsed: serde_json::Value = serde_json::from_str(&text)?;
        let Some(results) = parsed.get("results").and_then(|r| r.as_array()) else {
            continue;
        };
        for ((name, version), res) in chunk.iter().zip(results.iter()) {
            let Some(vulns) = res.get("vulns").and_then(|v| v.as_array()) else {
                continue;
            };
            let findings: Vec<Vulnerability> = vulns
                .iter()
                .map(|v| osv_vuln_to_finding(name, version, v))
                .collect();
            if !findings.is_empty() {
                out.insert(format!("{}@{}", name, version), findings);
            }
        }
    }
    Ok(out)
}

/// Scan installed dependencies against the OSV.dev advisory database.
/// Results are cached under `node_modules/.pledge-cache/osv-cache.json`
/// (24h TTL) so offline/CI runs still report findings; when the network is
/// unavailable the cache is used regardless of age and the result is
/// honestly labelled `Cached`/`Unavailable`.
pub fn scan_vulnerabilities(root: &Path) -> VulnScan {
    let deps = installed_packages(root);
    if deps.is_empty() {
        // No node_modules — fall back to declared deps whose spec is an
        // exact version (ranges are not OSV-queryable).
        let pkg_json = root.join("package.json");
        if let Ok(content) = std::fs::read_to_string(&pkg_json)
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&content)
        {
            let mut declared = Vec::new();
            for key in &["dependencies", "devDependencies", "peerDependencies"] {
                if let Some(obj) = json.get(key).and_then(|v| v.as_object()) {
                    for (name, version) in obj {
                        let v = version.as_str().unwrap_or("");
                        if v.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                            declared.push((name.clone(), v.to_string()));
                        }
                    }
                }
            }
            if declared.is_empty() {
                return VulnScan {
                    vulnerabilities: Vec::new(),
                    source: VulnScanSource::NoDeps,
                };
            }
            return scan_with_cache(root, &declared);
        }
        return VulnScan {
            vulnerabilities: Vec::new(),
            source: VulnScanSource::NoDeps,
        };
    }
    scan_with_cache(root, &deps)
}

fn scan_with_cache(root: &Path, deps: &[(String, String)]) -> VulnScan {
    let offline = std::env::var("PLEDGE_OSV_OFFLINE")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let cache = read_osv_cache(root);
    let cache_fresh = cache.as_ref().is_some_and(|c| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        now.saturating_sub(c.fetched_at) < OSV_CACHE_TTL_SECS
    });

    // Fresh cache (or explicit offline mode) serves without a round-trip.
    if let Some(c) = &cache
        && (cache_fresh || offline)
    {
        return VulnScan {
            vulnerabilities: collect_cached(deps, c),
            source: VulnScanSource::Cached,
        };
    }

    match query_osv(deps) {
        Ok(results) => {
            write_osv_cache(root, &results);
            let mut vulns: Vec<Vulnerability> = results.into_values().flatten().collect();
            vulns.sort_by(|a, b| a.package.cmp(&b.package));
            info!(
                "OSV scan: {} vulnerabilities across {} packages",
                vulns.len(),
                deps.len()
            );
            VulnScan {
                vulnerabilities: vulns,
                source: VulnScanSource::Osv,
            }
        }
        Err(e) => {
            if let Some(c) = &cache {
                warn!("OSV.dev unreachable ({}); using stale cached results", e);
                return VulnScan {
                    vulnerabilities: collect_cached(deps, c),
                    source: VulnScanSource::Cached,
                };
            }
            warn!("OSV.dev unreachable and no cached results: {}", e);
            VulnScan {
                vulnerabilities: Vec::new(),
                source: VulnScanSource::Unavailable,
            }
        }
    }
}

fn collect_cached(deps: &[(String, String)], cache: &OsvCache) -> Vec<Vulnerability> {
    let mut vulns: Vec<Vulnerability> = deps
        .iter()
        .filter_map(|(n, v)| cache.results.get(&format!("{}@{}", n, v)))
        .flatten()
        .cloned()
        .collect();
    vulns.sort_by(|a, b| a.package.cmp(&b.package));
    vulns
}

pub fn format_vulnerability_report(scan: &VulnScan) -> String {
    let source_line = match scan.source {
        VulnScanSource::Osv => "  \x1b[90mSource: OSV.dev (live)\x1b[0m\n".to_string(),
        VulnScanSource::Cached => {
            "  \x1b[90mSource: OSV.dev (cached — run online to refresh)\x1b[0m\n".to_string()
        }
        VulnScanSource::Unavailable => {
            return "  \x1b[33m⚠\x1b[0m Vulnerability scan unavailable — OSV.dev unreachable and no cached results.\n  \x1b[90mThis is NOT a clean bill of health; no dependencies were checked.\x1b[0m".to_string();
        }
        VulnScanSource::NoDeps => {
            return "  \x1b[90m— no installed dependencies found to check\x1b[0m".to_string();
        }
    };
    let vulns = &scan.vulnerabilities;
    if vulns.is_empty() {
        return format!(
            "{}  \x1b[32m✓\x1b[0m No known vulnerabilities found",
            source_line
        );
    }
    let mut out = format!(
        "{}  \x1b[33m⚠\x1b[0m Found {} vulnerabilities\n\n",
        source_line,
        vulns.len()
    );
    for v in vulns {
        out.push_str(&format!(
            "  {}{}  {} {}\x1b[0m\n",
            v.severity.color(),
            v.severity.label(),
            v.package,
            v.version
        ));
        out.push_str(&format!("    {}\n", v.title));
        if let Some(ref cve) = v.cve {
            out.push_str(&format!("    CVE: {}\n", cve));
        }
        if let Some(ref url) = v.url {
            out.push_str(&format!("    URL: {}\n", url));
        }
        out.push('\n');
    }
    out
}

// ── Feature 84: License compliance checking ───────────────────────────

#[derive(Debug, Clone)]
pub struct LicenseInfo {
    pub package: String,
    pub version: String,
    pub license: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct LicenseCheckResult {
    pub compliant: bool,
    pub licenses: Vec<LicenseInfo>,
    pub violations: Vec<LicenseViolation>,
}

#[derive(Debug, Clone)]
pub struct LicenseViolation {
    pub package: String,
    pub license: String,
    pub reason: String,
}

pub fn scan_licenses(root: &Path) -> Vec<LicenseInfo> {
    let mut licenses = Vec::new();
    let nm = root.join("node_modules");
    if !nm.is_dir() {
        return licenses;
    }
    scan_node_modules(&nm, &mut licenses);
    licenses
}

fn scan_node_modules(dir: &Path, licenses: &mut Vec<LicenseInfo>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('@') {
                if let Ok(sub_entries) = std::fs::read_dir(&path) {
                    for sub in sub_entries.flatten() {
                        let sub_path = sub.path();
                        if sub_path.is_dir()
                            && let Some(info) = read_package_license(&sub_path)
                        {
                            licenses.push(info);
                        }
                    }
                }
                continue;
            }
            if let Some(info) = read_package_license(&path) {
                licenses.push(info);
            }
        }
    }
}

fn read_package_license(pkg_dir: &Path) -> Option<LicenseInfo> {
    let pkg_json = pkg_dir.join("package.json");
    if !pkg_json.is_file() {
        return None;
    }
    let content = std::fs::read_to_string(&pkg_json).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;
    Some(LicenseInfo {
        package: json
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        version: json
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("0.0.0")
            .to_string(),
        license: json
            .get("license")
            .and_then(|v| {
                v.as_str().map(|s| s.to_string()).or_else(|| {
                    v.as_object()
                        .and_then(|o| o.get("type"))
                        .and_then(|t| t.as_str())
                        .map(|s| s.to_string())
                })
            })
            .unwrap_or_else(|| "UNKNOWN".to_string()),
        path: pkg_dir.to_path_buf(),
    })
}

pub fn check_license_compliance(
    licenses: &[LicenseInfo],
    whitelist: &[&str],
    blacklist: &[&str],
) -> LicenseCheckResult {
    let mut violations = Vec::new();
    for info in licenses {
        let license_upper = info.license.to_uppercase();
        for bl in blacklist {
            if license_upper.contains(&bl.to_uppercase()) {
                violations.push(LicenseViolation {
                    package: info.package.clone(),
                    license: info.license.clone(),
                    reason: format!("License '{}' is blacklisted", info.license),
                });
                break;
            }
        }
        if !whitelist.is_empty() {
            if info.license == "UNKNOWN" {
                violations.push(LicenseViolation {
                    package: info.package.clone(),
                    license: info.license.clone(),
                    reason: "License is UNKNOWN — not in whitelist".to_string(),
                });
            } else if !whitelist
                .iter()
                .any(|w| license_upper.contains(&w.to_uppercase()))
            {
                violations.push(LicenseViolation {
                    package: info.package.clone(),
                    license: info.license.clone(),
                    reason: format!("License '{}' is not in whitelist", info.license),
                });
            }
        }
    }
    let compliant = violations.is_empty();
    if compliant {
        info!("License check: all {} packages compliant", licenses.len());
    } else {
        warn!(
            "License check: {} violations out of {} packages",
            violations.len(),
            licenses.len()
        );
    }
    LicenseCheckResult {
        compliant,
        licenses: licenses.to_vec(),
        violations,
    }
}

pub fn format_license_report(result: &LicenseCheckResult) -> String {
    let mut out = String::new();
    if result.compliant {
        out.push_str(&format!(
            "  \x1b[32m✓\x1b[0m All {} packages have compliant licenses\n",
            result.licenses.len()
        ));
    } else {
        out.push_str(&format!(
            "  \x1b[33m⚠\x1b[0m {} license violations found\n\n",
            result.violations.len()
        ));
        for v in &result.violations {
            out.push_str(&format!(
                "  \x1b[31m✗\x1b[0m {} — {}\n",
                v.package, v.reason
            ));
        }
    }
    let mut by_type: HashMap<String, usize> = HashMap::new();
    for info in &result.licenses {
        *by_type.entry(info.license.clone()).or_default() += 1;
    }
    out.push_str("\n  License summary:\n");
    let mut sorted: Vec<_> = by_type.into_iter().collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.1));
    for (license, count) in sorted {
        out.push_str(&format!(
            "    {} ({}): {} packages\n",
            license,
            if license == "UNKNOWN" {
                "\x1b[33m"
            } else {
                "\x1b[32m"
            },
            count
        ));
    }
    out
}

// ── Post-build secret scan ────────────────────────────────────────────
//
// The bundler is the last choke point before code reaches a browser. By the
// time a `ghp_…` token or a `.env` value is sitting inside an emitted chunk,
// every earlier safeguard has already been bypassed — so the emitted output
// itself gets scanned. Two confidence tiers:
//
//   * `Error` — recognized credential shapes (PEM blocks, AWS/GitHub/GCP/
//     Slack/Stripe tokens) and literal `.env` values that were not covered by
//     `env_prefix`. Effectively zero false positives; fails the build.
//   * `Warn` — high-entropy string literals that match no known shape.
//     Minified code and inline base64 can trip this, so it reports without
//     failing.

/// What was found in emitted output, with the secret itself redacted — a
/// scan report that echoes the credential would re-leak it into CI logs.
#[derive(Debug, Clone)]
pub struct SecretFinding {
    /// File path relative to the output directory.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column (in characters) on that line.
    pub column: usize,
    /// Credential shape, e.g. "GitHub token" or "env value `DB_PASSWORD`".
    pub kind: String,
    /// Where the secret appeared, with the middle elided (first 4 + last 2
    /// chars only — enough to identify which key leaked, never enough to
    /// use it).
    pub redacted: String,
    /// `true` = recognized credential / leaked env value → fail the build.
    /// `false` = entropy-only heuristic → warn.
    pub hard: bool,
}

/// 1-based character column of byte offset `pos` in `code`.
fn column_at(code: &str, pos: usize) -> usize {
    let start = code[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    code[start..pos].chars().count() + 1
}

fn redact(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 2..].iter().collect();
    format!("{head}…{tail}")
}

/// Credential shapes matched verbatim in emitted code. All are documented,
/// publicly-known token formats — a match is essentially never a false
/// positive.
const SECRET_PATTERNS: &[(&str, &str)] = &[
    (
        "private key block",
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY( BLOCK)?-----",
    ),
    ("AWS access key", r"\b(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}\b"),
    (
        "GitHub token",
        r"\b(?:ghp|gho|ghu|ghs|ghr|ghv)_[A-Za-z0-9]{36,}\b",
    ),
    (
        "GitHub fine-grained PAT",
        r"\bgithub_pat_[A-Za-z0-9_]{22,}\b",
    ),
    ("GCP API key", r"\bAIza[0-9A-Za-z_\-]{35}\b"),
    ("Slack token", r"\bxox[baprs]-[0-9A-Za-z\-]{10,}\b"),
    ("Stripe live key", r"\b[sr]k_live_[0-9A-Za-z]{16,}\b"),
    ("npm token", r"\bnpm_[A-Za-z0-9]{36}\b"),
    (
        "SendGrid key",
        r"\bSG\.[A-Za-z0-9_\-]{22}\.[A-Za-z0-9_\-]{43}\b",
    ),
    (
        "generic bearer assignment",
        r#"(?i)(?:api[_-]?key|api[_-]?secret|access[_-]?token|auth[_-]?token|client[_-]?secret)["']?\s*[:=]\s*["'][A-Za-z0-9_\-/.+=]{24,}["']"#,
    ),
];

/// Minimum length for a `.env` value to be worth leak-checking — shorter
/// values ("true", "8080", "dev") would flag every chunk. 8 chars still
/// excludes all the common config literals while catching `hunter2`-class
/// passwords the old threshold (12) let through.
const MIN_ENV_VALUE_LEN: usize = 8;

/// Shannon entropy of a byte string in bits/char.
fn shannon_entropy(s: &str) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let mut counts = [0usize; 256];
    for b in s.bytes() {
        counts[b as usize] += 1;
    }
    let n = s.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// Text that must be there for the pattern of the same number in
/// [`SECRET_PATTERNS`] to match. A pattern that ignores case has none.
const SECRET_NEEDLES: &[&[&str]] = &[
    &["PRIVATE KEY"],
    &["AKIA", "ASIA", "ABIA", "ACCA"],
    &["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "ghv_"],
    &["github_pat_"],
    &["AIza"],
    &["xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-"],
    &["k_live_"],
    &["npm_"],
    &["SG."],
    &[],
];

/// `"` or `'`, and in [`quoted_runs`] also a backtick.
fn is_quote(b: u8) -> bool {
    matches!(b, b'"' | b'\'' | b'`')
}

/// The matches of `["'`]([A-Za-z0-9+/=_\-]{24,})["'`]`, as the regex finds
/// them, and whether a value stands where an assignment has one:
/// `[:=]\s*["'][A-Za-z0-9_\-/.+=]{24,}["']`. One pass, without a regex: this
/// looks at every byte of the output.
fn quoted_runs(code: &str) -> (Vec<std::ops::Range<usize>>, bool) {
    let bytes = code.as_bytes();
    let mut runs = Vec::new();
    let mut assigned = false;
    // A quote that closed a match opens no other.
    let mut free = 0;
    let mut at = 0;
    while let Some(quote) = bytes[at..].iter().position(|b| is_quote(*b)) {
        let quote = at + quote;
        let start = quote + 1;
        let mut dots = false;
        let mut end = start;
        while let Some(b) = bytes.get(end) {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'=' | b'_' | b'-' => {}
                b'.' => dots = true,
                _ => break,
            }
            end += 1;
        }
        if end - start >= 24 && bytes.get(end).is_some_and(|b| is_quote(*b)) {
            if !dots && quote >= free {
                runs.push(start..end);
                free = end + 1;
            }
            assigned |= bytes[quote] != b'`'
                && bytes[end] != b'`'
                && code[..quote].trim_end().ends_with([':', '=']);
        }
        at = end;
    }
    (runs, assigned)
}

/// Scan one emitted file's contents for embedded secrets.
///
/// `leaked_env` is `(var_name, value)` pairs for `.env` variables that do
/// NOT satisfy `env_prefix` — they must never appear in client output.
/// Values are never stored or returned, only their names and a redaction.
pub fn scan_code_for_secrets(
    code: &str,
    file: &str,
    leaked_env: &[(String, String)],
) -> Vec<SecretFinding> {
    scan_code_for_secrets_full(code, file, leaked_env, &[])
}

/// [`scan_code_for_secrets`] plus caller-supplied regexes
/// (`security.secretPatterns`, SECURITY-100 goal 18) — org-specific
/// credential shapes merged into the hard-finding tier.
pub fn scan_code_for_secrets_full(
    code: &str,
    file: &str,
    leaked_env: &[(String, String)],
    extra_patterns: &[regex::Regex],
) -> Vec<SecretFinding> {
    use std::sync::LazyLock;
    static PATTERNS: LazyLock<Vec<(&'static str, regex::Regex)>> = LazyLock::new(|| {
        SECRET_PATTERNS
            .iter()
            .map(|(kind, p)| (*kind, regex::Regex::new(p).expect("static secret pattern")))
            .collect()
    });
    // Line starts computed once: counting newlines from the top for every
    // finding was quadratic on a large bundle.
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(code.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let line_of = |pos: usize| line_starts.partition_point(|&s| s <= pos);

    let (literals, assigned) = quoted_runs(code);

    // One pass over the code per pattern that can match at all: on every
    // core when it is long.
    static NEEDLES: LazyLock<regex::Regex> = LazyLock::new(|| {
        let all: Vec<&str> = SECRET_NEEDLES.iter().copied().flatten().copied().collect();
        regex::Regex::new(&all.join("|").replace('.', r"\.")).expect("static needles")
    });
    let any = NEEDLES.is_match(code);
    let possible = |needles: &[&str]| match needles {
        [] => assigned,
        needles => any && needles.iter().any(|n| code.contains(n)),
    };
    let patterns: Vec<(&str, &regex::Regex)> = extra_patterns
        .iter()
        .map(|re| ("custom secret pattern", re))
        .chain(
            PATTERNS
                .iter()
                .zip(SECRET_NEEDLES)
                .filter(|(_, needles)| possible(needles))
                .map(|((kind, re), _)| (*kind, re)),
        )
        .collect();
    let look = |(kind, re): &(&str, &regex::Regex)| -> Vec<SecretFinding> {
        re.find_iter(code)
            .map(|m| SecretFinding {
                file: file.to_string(),
                line: line_of(m.start()),
                column: column_at(code, m.start()),
                kind: kind.to_string(),
                redacted: redact(m.as_str()),
                hard: true,
            })
            .collect()
    };
    let mut findings: Vec<SecretFinding> = if code.len() < 64 * 1024 {
        patterns.iter().flat_map(look).collect()
    } else {
        use rayon::prelude::*;
        let found: Vec<Vec<SecretFinding>> = patterns.par_iter().map(look).collect();
        found.into_iter().flatten().collect()
    };

    for (name, value) in leaked_env {
        if value.len() < MIN_ENV_VALUE_LEN {
            continue;
        }
        // The emitted bundle contains the serde_json-escaped form of the
        // value (quotes, backslashes, control chars escaped), not the raw
        // .env text — check both so a secret containing `"` or a newline
        // is still caught.
        let json_inner = serde_json::to_string(value).unwrap_or_default();
        let json_inner = json_inner.trim_matches('"');
        // Encoded renderings (SECURITY-100 goal 17): a bundler that emits a
        // base64/hex representation still ships the secret — check those
        // forms too, not just the raw + JSON-escaped text.
        let b64 = base64_encode(value.as_bytes());
        let hex_form = hex::encode(value.as_bytes());
        let candidates: [&str; 4] = [value.as_str(), json_inner, b64.as_str(), hex_form.as_str()];
        if let Some((pos, _)) = candidates
            .iter()
            .filter(|c| !c.is_empty())
            .filter_map(|c| code.find(c).map(|p| (p, *c)))
            .min_by_key(|(p, _)| *p)
        {
            let line = line_of(pos);
            let column = column_at(code, pos);
            findings.push(SecretFinding {
                file: file.to_string(),
                line,
                column,
                kind: format!("non-public env value `{name}` inlined"),
                redacted: redact(value),
                hard: true,
            });
        }
    }

    // Entropy tier: quoted literals that look random. Skip strings inside
    // sourcemap data URLs and integrity attributes — both are legitimately
    // high-entropy.
    for literal in literals {
        let pos = literal.start - 1;
        let s = &code[literal];
        // SRI / CSP digests (`sha256-`/`sha384-`/`sha512-` + base64) are
        // public integrity metadata, not secrets.
        if s.starts_with("sha256-") || s.starts_with("sha384-") || s.starts_with("sha512-") {
            continue;
        }
        if shannon_entropy(s) > 4.5 {
            let line = line_of(pos);
            let column = column_at(code, pos);
            findings.push(SecretFinding {
                file: file.to_string(),
                line,
                column,
                kind: "high-entropy string (possible secret)".to_string(),
                redacted: redact(s),
                hard: false,
            });
        }
    }

    findings
}

/// Render findings for the console. Hard findings and warnings are split so
/// the caller can fail the build on the former only.
pub fn format_secret_findings(findings: &[SecretFinding]) -> String {
    let mut out = String::new();
    for f in findings {
        let marker = if f.hard { "✗" } else { "?" };
        out.push_str(&format!(
            "  {marker} {}:{} — {} ({})\n",
            f.file, f.line, f.kind, f.redacted
        ));
    }
    out
}

// ── Utility ───────────────────────────────────────────────────────────

fn base64_encode(data: &[u8]) -> String {
    general_purpose::STANDARD.encode(data)
}

// ── Canonical JSON + document signing ─────────────────────────────────
//
// The route manifest (`__pledge_ps_manifest.json`) is signed over a
// canonical JSON serialization — object keys sorted recursively, compact
// (no whitespace), primitives in standard JSON form. PledgeStack's
// `bundler-pledgepack/manifest.ts` reproduces these exact bytes to verify
// the Ed25519 signature, so the canonical form is a cross-repo contract:
// DO NOT change it without a matching change there and a bump to
// `PLEDGESTACK_MANIFEST_SCHEMA_VERSION`.
//
// Constraint both sides rely on: the manifest contains only JSON
// primitives, arrays and objects — numbers are small integers, strings
// are valid UTF-8. Non-integer floats would serialize differently across
// serde_json and JSON.stringify.

/// Serialize `v` canonically: sorted object keys recursively, compact.
pub fn canonical_json(v: &serde_json::Value) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical(v, &mut out);
    out
}

fn write_canonical(v: &serde_json::Value, out: &mut Vec<u8>) {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            out.push(b'{');
            // Sort explicitly — serde_json::Map order depends on the
            // `preserve_order` feature flag elsewhere in the build graph.
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(serde_json::to_string(k).unwrap_or_default().as_bytes());
                out.push(b':');
                write_canonical(&map[*k], out);
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        // Primitives serialize identically under serde_json and
        // JSON.stringify for this contract's value domain.
        _ => out.extend_from_slice(serde_json::to_string(v).unwrap_or_default().as_bytes()),
    }
}

/// Sign `document`'s canonical JSON form with the Ed25519 key derived
/// from `sign_env`'s value (same derivation as `PLEDGE_DIST_SIGN_KEY`).
/// Returns `(signature_hex, verifying_key_hex)`, or `None` when the env
/// var is unset. `signature`/`public_key` fields already inside the
/// document are excluded from the payload before signing.
pub fn sign_document_with_env_key(
    document: &serde_json::Value,
    sign_env: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let seed = std::env::var(sign_env).ok().map(zeroize::Zeroizing::new);
    let Some(seed) = seed else {
        return Ok(None);
    };
    let mut unsigned = document.clone();
    if let Some(obj) = unsigned.as_object_mut() {
        obj.remove("signature");
        obj.remove("public_key");
    }
    let payload = canonical_json(&unsigned);
    let (sk, vk) = pledgepack_cache::advanced::derive_signing_keypair(seed.as_bytes());
    use ed25519_dalek::Signer;
    Ok(Some((
        hex::encode(sk.sign(&payload).to_bytes()),
        hex::encode(vk.to_bytes()),
    )))
}

// ── Signed output manifest ────────────────────────────────────────────
//
// `dist/.pledge-manifest.json` binds every emitted file to a sha256 digest
// and — when `PLEDGE_DIST_SIGN_KEY` is set — an Ed25519 signature over the
// manifest payload. `pledgepack verify-dist <dir>` recomputes the hashes
// and checks the signature against `PLEDGE_DIST_TRUSTED_KEYS`, so a
// deployer can prove the artifact they serve is the artifact that was
// built (tamper-evidence on the CDN/origin side, not just the registry).

pub const DIST_MANIFEST_NAME: &str = ".pledge-manifest.json";
/// Seed for the Ed25519 signing key (same derivation convention as
/// `PLEDGE_CACHE_SIGN_KEY`). The raw env value is the seed, not hex.
pub const DIST_SIGN_KEY_ENV: &str = "PLEDGE_DIST_SIGN_KEY";
/// Comma-separated hex Ed25519 verifying keys accepted by `verify-dist`.
pub const DIST_TRUSTED_KEYS_ENV: &str = "PLEDGE_DIST_TRUSTED_KEYS";

/// SECURITY-100 goal 39: per-plugin provenance recorded in the output
/// manifest — who signed what actually ran, keyed by content hash. A
/// plugin's *source* hash (not the path) makes builds
/// reproducible-attributable: the same plugin under a different path
/// records identically.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginProvenance {
    /// Plugin's declared `name` field.
    pub name: String,
    /// Declared version from the signature sidecar, when signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Lowercase-hex blake3 of the exact plugin source evaluated.
    pub source_hash: String,
    /// Signer identity from the `.sig.json` sidecar; `None` = unsigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer_identity: Option<String>,
    /// Signer's Ed25519 public key (hex) when signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer_public_key: Option<String>,
}

/// The plugin-security posture a build ran under — recorded so a manifest
/// produced with verification disabled is visibly distinguishable from a
/// hardened build. Count only: trusted keys themselves are never recorded.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestPluginSecurity {
    /// Whether `plugin_security.require_signed` was on for the build.
    pub require_signed: bool,
    /// How many signer identities were trusted during the build.
    pub trusted_signer_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DistManifest {
    /// Manifest format version — verifiers must refuse unknown versions.
    /// v2 adds `plugins`/`pluginSecurity` provenance (SECURITY-100 goal 39);
    /// v1 manifests (no provenance fields) still verify.
    pub version: u32,
    pub tool: String,
    /// Hash of the build configuration — binds files to the build inputs.
    pub config_hash: String,
    /// Relative path → lowercase hex sha256, sorted for canonical output.
    pub files: std::collections::BTreeMap<String, String>,
    /// Provenance of every plugin that ran during the build (v2+).
    #[serde(default)]
    pub plugins: Vec<PluginProvenance>,
    /// Plugin-security posture of the build (v2+).
    #[serde(default)]
    pub plugin_security: ManifestPluginSecurity,
    /// Hex Ed25519 signature over [`manifest_payload`], if signed.
    pub signature: Option<String>,
    /// Hex verifying key of the signer. Transport only — trust comes from
    /// `PLEDGE_DIST_TRUSTED_KEYS`, never from a key the manifest carries.
    pub public_key: Option<String>,
    /// ID of the signing key ([`dist_key_id`]), inside the signed payload
    /// (v3+). Lets verifiers pick the right key while several are trusted
    /// during a rotation, and refuse a revoked one by ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
}

/// Environment variable listing revoked dist-manifest signer keys:
/// comma-separated hex public keys or key IDs. Lines of the keyring
/// revocation list (`~/.pledge/keys/revoked`) are honoured too.
pub const DIST_REVOKED_KEYS_ENV: &str = "PLEDGE_DIST_REVOKED_KEYS";

/// Stable ID of a dist signing key: the first 16 bytes of
/// sha256(public key), hex.
pub fn dist_key_id(key: &ed25519_dalek::VerifyingKey) -> String {
    hex::encode(&sha2::Sha256::digest(key.to_bytes())[..16])
}

/// Canonical bytes covered by the signature: JSON of the unsigned fields
/// (BTreeMap ordering makes this deterministic). v1 signs only the four
/// original fields so old manifests still verify; v2 additionally binds
/// plugin provenance + security posture into the signed payload — a
/// manifest whose plugins or verification state was altered will not
/// verify.
fn manifest_payload(m: &DistManifest) -> anyhow::Result<Vec<u8>> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PayloadV1<'a> {
        version: u32,
        tool: &'a str,
        config_hash: &'a str,
        files: &'a std::collections::BTreeMap<String, String>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PayloadV2<'a> {
        version: u32,
        tool: &'a str,
        config_hash: &'a str,
        files: &'a std::collections::BTreeMap<String, String>,
        plugins: &'a [PluginProvenance],
        plugin_security: &'a ManifestPluginSecurity,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PayloadV3<'a> {
        version: u32,
        tool: &'a str,
        config_hash: &'a str,
        files: &'a std::collections::BTreeMap<String, String>,
        plugins: &'a [PluginProvenance],
        plugin_security: &'a ManifestPluginSecurity,
        key_id: &'a Option<String>,
    }
    let bytes = if m.version >= 3 {
        serde_json::to_vec(&PayloadV3 {
            version: m.version,
            tool: &m.tool,
            config_hash: &m.config_hash,
            files: &m.files,
            plugins: &m.plugins,
            plugin_security: &m.plugin_security,
            key_id: &m.key_id,
        })?
    } else if m.version <= 1 {
        serde_json::to_vec(&PayloadV1 {
            version: m.version,
            tool: &m.tool,
            config_hash: &m.config_hash,
            files: &m.files,
        })?
    } else {
        serde_json::to_vec(&PayloadV2 {
            version: m.version,
            tool: &m.tool,
            config_hash: &m.config_hash,
            files: &m.files,
            plugins: &m.plugins,
            plugin_security: &m.plugin_security,
        })?
    };
    Ok(bytes)
}

/// Hash every file under `out_dir` and write `.pledge-manifest.json`,
/// signing it when `PLEDGE_DIST_SIGN_KEY` is present. The manifest binds
/// files to a hash of the resolved [`PledgeConfig`] so a manifest produced
/// under different build settings cannot match. `plugins` is the
/// provenance of every plugin that ran (SECURITY-100 goal 39); the
/// plugin-security posture is derived from `config`. Returns whether the
/// manifest was signed.
/// Hash of the config that is identical across machines and runs
/// (ROADMAP goal 38, CONTRACT §7): keys are sorted (serde_json `Value`
/// maps are BTreeMaps, so HashMap fields lose their random order) and the
/// absolute project root is replaced by `.` everywhere.
pub fn reproducible_config_hash(config: &crate::config::PledgeConfig) -> String {
    fn norm_path(p: &str) -> String {
        let p = p.strip_prefix(r"\\?\").unwrap_or(p);
        p.replace('\\', "/").trim_end_matches('/').to_string()
    }
    fn relativize(v: &mut serde_json::Value, roots: &[String]) {
        match v {
            serde_json::Value::String(s) => {
                // Compare in one spelling: forward slashes, no `\\?\` prefix
                // (paths in the config may use either separator).
                let norm = norm_path(s);
                for r in roots {
                    if !r.is_empty()
                        && norm.starts_with(r.as_str())
                        && matches!(norm.as_bytes().get(r.len()), None | Some(b'/'))
                    {
                        let rest = norm[r.len()..].trim_start_matches('/');
                        *s = if rest.is_empty() {
                            ".".to_string()
                        } else {
                            format!("./{}", rest.replace('\\', "/"))
                        };
                        break;
                    }
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|x| relativize(x, roots)),
            serde_json::Value::Object(m) => m.values_mut().for_each(|x| relativize(x, roots)),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(config).unwrap_or(serde_json::Value::Null);
    let root = config.root.to_string_lossy().to_string();
    let canon = config
        .root
        .canonicalize()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut roots = vec![norm_path(&root), norm_path(&canon)];
    roots.sort_by_key(|r| std::cmp::Reverse(r.len()));
    relativize(&mut value, &roots);
    hex::encode(sha2::Sha256::digest(canonical_json(&value)))
}

pub fn write_dist_manifest(
    out_dir: &Path,
    config: &crate::config::PledgeConfig,
    plugins: &[PluginProvenance],
) -> anyhow::Result<bool> {
    let config_hash = reproducible_config_hash(config);
    // Zeroizing so the env-read seed's heap copy is scrubbed after the
    // keypair is derived (SECURITY-100 goal 16).
    let seed = std::env::var(DIST_SIGN_KEY_ENV)
        .ok()
        .map(zeroize::Zeroizing::new);
    write_dist_manifest_with_seed(
        out_dir,
        &config_hash,
        seed.as_deref().map(|s| s.as_str()),
        plugins,
        &ManifestPluginSecurity {
            require_signed: config.plugin_security.require_signed,
            trusted_signer_count: config.plugin_security.trusted_keys.len(),
        },
    )
}

/// Recursive file listing without an extra dep; `seen_dirs` holds
/// canonicalized directories so a symlinked-dir cycle can't loop forever.
fn collect_files(
    dir: &Path,
    seen_dirs: &mut std::collections::HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if let Ok(canon) = std::fs::canonicalize(dir)
        && !seen_dirs.insert(canon)
    {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files(&p, seen_dirs, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

/// Lower-level variant taking a precomputed `config_hash`, an explicit
/// signing seed (`None` = unsigned), and the manifest v2 provenance.
/// Tests use this to avoid env races.
pub fn write_dist_manifest_with_seed(
    out_dir: &Path,
    config_hash: &str,
    signing_seed: Option<&str>,
    plugins: &[PluginProvenance],
    plugin_security: &ManifestPluginSecurity,
) -> anyhow::Result<bool> {
    let mut files = std::collections::BTreeMap::new();
    let mut paths = Vec::new();
    collect_files(out_dir, &mut std::collections::HashSet::new(), &mut paths);
    // Only the manifest itself is left out of its own hash list.
    paths.retain(|p| p.strip_prefix(out_dir).unwrap_or(p) != Path::new(DIST_MANIFEST_NAME));
    let hashed: Vec<std::io::Result<(String, String)>> = {
        use rayon::prelude::*;
        paths
            .par_iter()
            .map(|path| {
                let rel = path.strip_prefix(out_dir).unwrap_or(path);
                let content = std::fs::read(path)?;
                Ok((
                    rel.to_string_lossy().replace('\\', "/"),
                    hex::encode(sha2::Sha256::digest(&content)),
                ))
            })
            .collect()
    };
    for file in hashed {
        let (name, hash) = file?;
        files.insert(name, hash);
    }

    let mut manifest = DistManifest {
        version: 3,
        tool: format!("pledgepack {}", env!("CARGO_PKG_VERSION")),
        config_hash: config_hash.to_string(),
        files,
        plugins: plugins.to_vec(),
        plugin_security: plugin_security.clone(),
        signature: None,
        public_key: None,
        key_id: None,
    };

    let signed = if let Some(seed) = signing_seed {
        let (sk, vk) = pledgepack_cache::advanced::derive_signing_keypair(seed.as_bytes());
        manifest.key_id = Some(dist_key_id(&vk));
        let payload = manifest_payload(&manifest)?;
        use ed25519_dalek::Signer;
        manifest.signature = Some(hex::encode(sk.sign(&payload).to_bytes()));
        manifest.public_key = Some(hex::encode(vk.to_bytes()));
        true
    } else {
        false
    };

    let json = serde_json::to_string_pretty(&manifest)?;
    std::fs::write(out_dir.join(DIST_MANIFEST_NAME), json)?;
    Ok(signed)
}

/// What `verify-dist` found wrong — empty means clean.
pub struct DistVerifyReport {
    pub missing_manifest: bool,
    pub unsigned: bool,
    pub signature_valid: Option<bool>,
    pub changed_files: Vec<String>,
    pub missing_files: Vec<String>,
    pub extra_files: Vec<String>,
    pub errors: Vec<String>,
    /// ID of the key the signature verified against, when it did.
    pub signer_key_id: Option<String>,
}

/// Trust inputs for [`verify_dist_manifest_with`].
#[derive(Default)]
pub struct DistTrust {
    /// Trusted signer keys; empty means "self-signed check only".
    pub trusted: Vec<ed25519_dalek::VerifyingKey>,
    /// Revoked keys, as hex public keys or key IDs (lowercase hex).
    pub revoked: Vec<String>,
}

impl DistTrust {
    /// Read `PLEDGE_DIST_TRUSTED_KEYS`, `PLEDGE_DIST_REVOKED_KEYS` and the
    /// keyring revocation list.
    pub fn from_env() -> Self {
        let trusted = std::env::var(DIST_TRUSTED_KEYS_ENV)
            .map(|v| v.split(',').filter_map(parse_verifying_key).collect())
            .unwrap_or_default();
        let mut revoked: Vec<String> = std::env::var(DIST_REVOKED_KEYS_ENV)
            .map(|v| {
                v.split(',')
                    .map(|k| k.trim().to_ascii_lowercase())
                    .filter(|k| !k.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if let Some(path) = crate::plugin_registry::revocation_list_path()
            && let Ok(text) = std::fs::read_to_string(path)
        {
            revoked.extend(
                text.lines()
                    .map(|l| l.trim().to_ascii_lowercase())
                    .filter(|l| !l.is_empty() && !l.starts_with('#')),
            );
        }
        Self { trusted, revoked }
    }

    fn is_revoked(&self, key: &ed25519_dalek::VerifyingKey) -> bool {
        let hex_key = hex::encode(key.to_bytes());
        let id = dist_key_id(key);
        self.revoked.iter().any(|r| *r == hex_key || *r == id)
    }
}

fn parse_verifying_key(k: &str) -> Option<ed25519_dalek::VerifyingKey> {
    let b = hex::decode(k.trim()).ok()?;
    let arr: [u8; 32] = b.as_slice().try_into().ok()?;
    ed25519_dalek::VerifyingKey::from_bytes(&arr).ok()
}

/// Recompute every hash in `dir` and compare with the manifest; verify the
/// Ed25519 signature when trusted keys are available via
/// `PLEDGE_DIST_TRUSTED_KEYS` (or when the manifest carries its signer key
/// — reported as self-signed, integrity-only).
pub fn verify_dist_manifest(dir: &Path) -> anyhow::Result<DistVerifyReport> {
    verify_dist_manifest_with(dir, &DistTrust::from_env())
}

/// [`verify_dist_manifest`] with explicit trust inputs (no env reads).
pub fn verify_dist_manifest_with(
    dir: &Path,
    trust: &DistTrust,
) -> anyhow::Result<DistVerifyReport> {
    let mut report = DistVerifyReport {
        missing_manifest: false,
        unsigned: false,
        signature_valid: None,
        changed_files: Vec::new(),
        missing_files: Vec::new(),
        extra_files: Vec::new(),
        errors: Vec::new(),
        signer_key_id: None,
    };

    let manifest_path = dir.join(DIST_MANIFEST_NAME);
    let raw = match std::fs::read_to_string(&manifest_path) {
        Ok(r) => r,
        Err(_) => {
            report.missing_manifest = true;
            return Ok(report);
        }
    };
    let manifest: DistManifest = serde_json::from_str(&raw)?;
    if !(1..=3).contains(&manifest.version) {
        report
            .errors
            .push(format!("unknown manifest version {}", manifest.version));
        // Not "unknown, so a warning": an unverifiable manifest fails.
        report.signature_valid = Some(false);
        return Ok(report);
    }

    // Hash the files actually on disk.
    let mut seen = std::collections::BTreeMap::new();
    let mut paths = Vec::new();
    collect_files(dir, &mut std::collections::HashSet::new(), &mut paths);
    for path in paths {
        let rel = path.strip_prefix(dir).unwrap_or(&path);
        // Only the manifest itself: a `.pledge-manifest.json` in a
        // subdirectory is an ordinary (and unexpected) file.
        if rel == Path::new(DIST_MANIFEST_NAME) {
            continue;
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        match std::fs::read(&path) {
            Ok(content) => {
                seen.insert(rel_str, hex::encode(sha2::Sha256::digest(&content)));
            }
            Err(e) => report.errors.push(format!("read {}: {}", rel_str, e)),
        }
    }
    for (path, want) in &manifest.files {
        match seen.get(path) {
            Some(got) if got != want => report.changed_files.push(path.clone()),
            Some(_) => {}
            None => report.missing_files.push(path.clone()),
        }
    }
    for path in seen.keys() {
        if !manifest.files.contains_key(path) {
            report.extra_files.push(path.clone());
        }
    }

    match (&manifest.signature, &manifest.public_key) {
        (Some(sig_hex), _) => {
            // Trust roots: env-provided keys first; the embedded key is a
            // self-integrity check only (an attacker could re-sign with a
            // swapped key, so it is reported but not "trusted").
            let env_keys = &trust.trusted;
            let embedded_key = manifest.public_key.as_deref().and_then(parse_verifying_key);
            let sig_bytes = match hex::decode(sig_hex) {
                Ok(b) => b,
                Err(_) => {
                    report.errors.push("manifest signature is not hex".into());
                    report.signature_valid = Some(false);
                    return Ok(report);
                }
            };
            let sig_arr: [u8; 64] = match sig_bytes.as_slice().try_into() {
                Ok(a) => a,
                Err(_) => {
                    report.errors.push("manifest signature is malformed".into());
                    report.signature_valid = Some(false);
                    return Ok(report);
                }
            };
            let signature = ed25519_dalek::Signature::from_bytes(&sig_arr);
            let payload = manifest_payload(&manifest)?;
            use ed25519_dalek::Verifier;
            let key_pool: Vec<&ed25519_dalek::VerifyingKey> = if env_keys.is_empty() {
                embedded_key.iter().collect()
            } else {
                env_keys.iter().collect()
            };
            // A v3 manifest names its key: only that key may verify it.
            let key_pool: Vec<&ed25519_dalek::VerifyingKey> = match &manifest.key_id {
                Some(id) => key_pool
                    .into_iter()
                    .filter(|k| dist_key_id(k) == *id)
                    .collect(),
                None => key_pool,
            };
            if manifest.version >= 3 && manifest.key_id.is_none() {
                report.errors.push("v3 manifest has no key ID".into());
                report.signature_valid = Some(false);
                return Ok(report);
            }
            let signer = key_pool
                .iter()
                .find(|k| k.verify(&payload, &signature).is_ok());
            match signer {
                Some(k) if trust.is_revoked(k) => {
                    report.signature_valid = Some(false);
                    report
                        .errors
                        .push(format!("signer key {} is revoked", dist_key_id(k)));
                }
                Some(k) => {
                    report.signature_valid = Some(true);
                    report.signer_key_id = Some(dist_key_id(k));
                }
                None => report.signature_valid = Some(false),
            }
            if env_keys.is_empty() {
                report.errors.push(format!(
                    "manifest is signed but {DIST_TRUSTED_KEYS_ENV} is unset — \
                     verified against the embedded key (integrity only, \
                     authenticity unproven)"
                ));
            }
        }
        _ => {
            report.unsigned = true;
            // With trusted keys configured, a signature is required: deleting
            // it must not turn a forged manifest into a mere warning.
            if !trust.trusted.is_empty() {
                report.signature_valid = Some(false);
                report.errors.push(format!(
                    "manifest is unsigned but {DIST_TRUSTED_KEYS_ENV} requires a signature"
                ));
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CLI fuzz crash (2026-12-16): a non-ASCII character between
    /// attributes made the scanner slice inside it.
    #[test]
    fn tag_attr_skips_non_ascii_between_attributes() {
        let tag = "<script type=\"module\" \u{10b40}src=\"/src/index.ts\">";
        assert_eq!(tag_attr(tag, "type"), Some("module"));
        assert_eq!(tag_attr("<a \u{e9}=1 \u{10b40} b=2>", "b"), Some("2"));
        assert_eq!(tag_attr("<x \u{10b40}>", "src"), None);
    }

    #[test]
    fn test_sri_hash() {
        let hash = generate_sri_hash(b"test content");
        assert!(hash.starts_with("sha384-"));
    }

    #[test]
    fn sri_injects_into_module_scripts_and_stylesheets() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), b"console.log(1)").unwrap();
        std::fs::write(dir.path().join("style.css"), b"body{}").unwrap();
        let html = r#"<html><head>
<link rel="stylesheet" href="/style.css">
<script type="module" src="/app.js"></script>
<script src="/app.js"></script>
</head></html>"#;
        let out = inject_sri_into_html(html, dir.path());
        assert_eq!(out.matches("integrity=\"sha384-").count(), 3, "{out}");
        assert_eq!(out.matches("crossorigin=\"anonymous\"").count(), 3);
    }

    #[test]
    fn sri_injects_into_preload_hints() {
        // goal 5: modulepreload/preload fetch the same attack surface as
        // scripts — they must get integrity too.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("chunk.js"), b"export default 1").unwrap();
        let html = r#"<link rel="modulepreload" href="/chunk.js">
<link rel="preload" href="/chunk.js" as="script">
<link rel="icon" href="/favicon.ico">"#;
        let out = inject_sri_into_html(html, dir.path());
        assert_eq!(out.matches("integrity=\"sha384-").count(), 2, "{out}");
        assert!(!out.contains("favicon.ico\" integrity"), "{out}");
    }

    #[test]
    fn detects_inline_event_handlers() {
        // goal 8: `on*=` attributes require 'unsafe-inline' — flag them.
        let html = r#"<button onclick="x()">go</button>
<img src="a.png" ONERROR=alert(1)>
<div data-onload="not-a-handler">ok</div>"#;
        let found = detect_inline_handlers(html);
        assert!(found.contains(&"onclick".to_string()), "{found:?}");
        assert!(found.contains(&"onerror".to_string()), "{found:?}");
        assert!(!found.iter().any(|h| h.contains("data")), "{found:?}");
        assert!(detect_inline_handlers("<a href=\"/\">clean</a>").is_empty());
    }

    /// BUGS-2026-12-17 (left out, pledgepack): the meta CSP carries no
    /// header-only directives; the `_headers` policy keeps them.
    #[test]
    fn csp_meta_tag_has_no_header_only_directives() {
        let mut g = CspGenerator::new();
        g.set_report_uri(Some("https://r.example/csp"));
        let full = g.generate();
        assert!(
            full.contains("frame-ancestors 'none'") && full.contains("report-uri"),
            "{full}"
        );
        let html = inject_csp_meta("<html><head></head><body></body></html>", &full);
        assert!(!html.contains("frame-ancestors"), "{html}");
        assert!(!html.contains("report-uri"), "{html}");
        assert!(html.contains("script-src 'self'"), "{html}");
        assert_eq!(meta_csp(&full), g.generate_meta());
        assert_eq!(
            meta_csp("sandbox; default-src 'self'"),
            "default-src 'self'"
        );
    }

    #[test]
    fn csp_wasm_and_trusted_types_directives() {
        // goals 4 + 6: wasm adds wasm-src/'wasm-unsafe-eval'; trusted types
        // adds the require-trusted-types-for directive.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("m.wasm"), b"\0asm").unwrap();
        let sec = crate::config::SecurityConfig {
            coep: true,
            trusted_types: true,
            ..Default::default()
        };
        let csp = generate_csp_from_build("<html></html>", dir.path(), &sec);
        assert!(csp.contains("wasm-src 'self'"), "{csp}");
        assert!(csp.contains("'wasm-unsafe-eval'"), "{csp}");
        assert!(csp.contains("require-trusted-types-for 'script'"), "{csp}");
        let headers = std::fs::read_to_string(dir.path().join("_headers")).unwrap();
        assert!(headers.contains("Permissions-Policy"), "{headers}");
        assert!(
            headers.contains("Cross-Origin-Embedder-Policy: require-corp"),
            "{headers}"
        );
        assert!(
            headers.contains("Cross-Origin-Opener-Policy: same-origin\n"),
            "{headers}"
        );
    }

    #[test]
    fn dist_manifest_roundtrip_and_tamper_detection() {
        // goal 10: emitted manifest verifies a clean dir and flags tampering.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), b"<html/>").unwrap();
        std::fs::write(dir.path().join("app.js"), b"1+1").unwrap();
        write_dist_manifest_with_seed(
            dir.path(),
            "deadbeef",
            None,
            &[],
            &ManifestPluginSecurity::default(),
        )
        .unwrap();
        assert!(dir.path().join(DIST_MANIFEST_NAME).exists());

        let report = verify_dist_manifest(dir.path()).unwrap();
        assert!(
            report.changed_files.is_empty(),
            "{:?}",
            report.changed_files
        );
        assert!(report.missing_files.is_empty());
        assert!(report.extra_files.is_empty());
        assert!(report.unsigned);

        // Tamper: modify one file, add another, delete a third.
        std::fs::write(dir.path().join("app.js"), b"alert(1)").unwrap();
        std::fs::write(dir.path().join("evil.js"), b"x").unwrap();
        let report = verify_dist_manifest(dir.path()).unwrap();
        assert_eq!(report.changed_files, vec!["app.js".to_string()]);
        assert_eq!(report.extra_files, vec!["evil.js".to_string()]);

        std::fs::remove_file(dir.path().join("index.html")).unwrap();
        let report = verify_dist_manifest(dir.path()).unwrap();
        assert_eq!(report.missing_files, vec!["index.html".to_string()]);
    }

    /// ROADMAP-2 goal 174: the key ID is signed; during a rotation both
    /// keys verify their own manifests; a revoked key (by hex or ID) is
    /// refused even while still trusted; a swapped key ID fails.
    #[test]
    fn dist_manifest_key_rotation_and_revocation() {
        let (_, old_key) = pledgepack_cache::advanced::derive_signing_keypair(b"old-seed");
        let (_, new_key) = pledgepack_cache::advanced::derive_signing_keypair(b"new-seed");
        let build = |seed: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("app.js"), b"bundle").unwrap();
            write_dist_manifest_with_seed(
                dir.path(),
                "c",
                Some(seed),
                &[],
                &ManifestPluginSecurity::default(),
            )
            .unwrap();
            dir
        };
        let old_dir = build("old-seed");
        let new_dir = build("new-seed");
        let raw = std::fs::read_to_string(old_dir.path().join(DIST_MANIFEST_NAME)).unwrap();
        let m: DistManifest = serde_json::from_str(&raw).unwrap();
        assert_eq!(m.version, 3);
        assert_eq!(m.key_id.as_deref(), Some(dist_key_id(&old_key).as_str()));

        let rotating = DistTrust {
            trusted: vec![old_key, new_key],
            revoked: vec![],
        };
        for (dir, key) in [(&old_dir, &old_key), (&new_dir, &new_key)] {
            let r = verify_dist_manifest_with(dir.path(), &rotating).unwrap();
            assert_eq!(r.signature_valid, Some(true), "{:?}", r.errors);
            assert_eq!(r.signer_key_id, Some(dist_key_id(key)));
            assert!(r.errors.is_empty(), "{:?}", r.errors);
        }

        // Only the new key trusted: the old manifest no longer verifies.
        let rotated = DistTrust {
            trusted: vec![new_key],
            revoked: vec![],
        };
        let r = verify_dist_manifest_with(old_dir.path(), &rotated).unwrap();
        assert_eq!(r.signature_valid, Some(false));

        // Revoked by key ID, then by hex key: refused even though trusted.
        for revoked in [dist_key_id(&old_key), hex::encode(old_key.to_bytes())] {
            let trust = DistTrust {
                trusted: vec![old_key, new_key],
                revoked: vec![revoked],
            };
            let r = verify_dist_manifest_with(old_dir.path(), &trust).unwrap();
            assert_eq!(r.signature_valid, Some(false));
            assert!(
                r.errors.iter().any(|e| e.contains("revoked")),
                "{:?}",
                r.errors
            );
            let r = verify_dist_manifest_with(new_dir.path(), &trust).unwrap();
            assert_eq!(r.signature_valid, Some(true), "{:?}", r.errors);
        }

        // The key ID is signed: pointing it at the other key breaks it.
        let mut forged = m.clone();
        forged.key_id = Some(dist_key_id(&new_key));
        std::fs::write(
            old_dir.path().join(DIST_MANIFEST_NAME),
            serde_json::to_string_pretty(&forged).unwrap(),
        )
        .unwrap();
        let r = verify_dist_manifest_with(old_dir.path(), &rotating).unwrap();
        assert_eq!(r.signature_valid, Some(false));
    }

    #[test]
    fn dist_manifest_signature_verifies() {
        // goal 10: signed manifests verify against the embedded key pool.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), b"bundle").unwrap();
        let signed = write_dist_manifest_with_seed(
            dir.path(),
            "c",
            Some("test-seed"),
            &[],
            &ManifestPluginSecurity::default(),
        )
        .unwrap();
        assert!(signed);
        let report = verify_dist_manifest(dir.path()).unwrap();
        assert_eq!(report.signature_valid, Some(true));
        assert!(
            report.errors.iter().any(|e| e.contains("integrity only")),
            "expected self-signed warning: {:?}",
            report.errors
        );
    }

    /// SECURITY-100 goal 39: manifest v2 binds plugin provenance + the
    /// plugin-security posture into the signed payload — editing either
    /// invalidates the signature.
    #[test]
    fn manifest_v2_binds_plugin_provenance_into_signature() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), b"bundle").unwrap();
        let plugins = vec![PluginProvenance {
            name: "my-plugin".into(),
            version: Some("1.2.3".into()),
            source_hash: "deadbeef".into(),
            signer_identity: Some("@me".into()),
            signer_public_key: Some("ab".repeat(32)),
        }];
        let sec = ManifestPluginSecurity {
            require_signed: true,
            trusted_signer_count: 1,
        };
        write_dist_manifest_with_seed(dir.path(), "c", Some("test-seed"), &plugins, &sec).unwrap();

        let raw = std::fs::read_to_string(dir.path().join(DIST_MANIFEST_NAME)).unwrap();
        let manifest: DistManifest = serde_json::from_str(&raw).unwrap();
        assert_eq!(manifest.version, 3);
        assert_eq!(manifest.plugins.len(), 1);
        assert_eq!(manifest.plugins[0].signer_identity.as_deref(), Some("@me"));
        assert!(manifest.plugin_security.require_signed);
        assert_eq!(manifest.plugin_security.trusted_signer_count, 1);

        let report = verify_dist_manifest(dir.path()).unwrap();
        assert_eq!(report.signature_valid, Some(true), "{:?}", report.errors);

        // Tamper with recorded provenance → signature must no longer verify.
        let mut m = manifest.clone();
        m.plugins[0].signer_identity = Some("@attacker".into());
        std::fs::write(
            dir.path().join(DIST_MANIFEST_NAME),
            serde_json::to_string_pretty(&m).unwrap(),
        )
        .unwrap();
        let report = verify_dist_manifest(dir.path()).unwrap();
        assert_eq!(report.signature_valid, Some(false));

        // Tamper with the security posture → also fails.
        let mut m = manifest;
        m.plugin_security.require_signed = false;
        std::fs::write(
            dir.path().join(DIST_MANIFEST_NAME),
            serde_json::to_string_pretty(&m).unwrap(),
        )
        .unwrap();
        let report = verify_dist_manifest(dir.path()).unwrap();
        assert_eq!(report.signature_valid, Some(false));
    }

    #[test]
    fn sri_skips_external_and_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let html = r#"<script src="https://cdn.example.com/x.js"></script>
<script src="../escape.js"></script>"#;
        let out = inject_sri_into_html(html, dir.path());
        assert!(!out.contains("integrity="), "{out}");
    }

    #[test]
    fn test_csp_generation() {
        let mut csp_gen = CspGenerator::new();
        csp_gen.analyze_html(r#"<script>console.log("hello")</script>"#);
        let csp = csp_gen.generate();
        assert!(csp.contains("script-src"));
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("object-src 'none'"));
    }

    #[test]
    fn test_osv_vuln_to_finding() {
        let v = serde_json::json!({
            "id": "GHSA-xxxx-yyyy-zzzz",
            "aliases": ["CVE-2024-1234"],
            "summary": "Prototype pollution",
            "database_specific": {"severity": "HIGH"},
            "affected": [{
                "ranges": [{"events": [{"introduced": "0"}, {"fixed": "4.17.21"}]}]
            }]
        });
        let f = osv_vuln_to_finding("lodash", "4.17.20", &v);
        assert_eq!(f.package, "lodash");
        assert_eq!(f.severity, VulnerabilitySeverity::High);
        assert_eq!(f.cve.as_deref(), Some("CVE-2024-1234"));
        assert_eq!(f.patch_version.as_deref(), Some("4.17.21"));
        assert!(f.url.as_deref().unwrap().contains("GHSA-xxxx-yyyy-zzzz"));
    }

    #[test]
    fn test_osv_unknown_severity_defaults_medium() {
        let f = osv_vuln_to_finding("pkg", "1.0.0", &serde_json::json!({"id": "X"}));
        assert_eq!(f.severity, VulnerabilitySeverity::Medium);
        assert!(f.cve.is_none());
    }

    #[test]
    fn test_license_check() {
        let licenses = vec![
            LicenseInfo {
                package: "react".into(),
                version: "18.0.0".into(),
                license: "MIT".into(),
                path: PathBuf::from("nm/react"),
            },
            LicenseInfo {
                package: "gpl-pkg".into(),
                version: "1.0.0".into(),
                license: "GPL-3.0".into(),
                path: PathBuf::from("nm/gpl"),
            },
        ];
        let result = check_license_compliance(&licenses, &["MIT", "Apache-2.0"], &["GPL"]);
        assert!(!result.compliant);
    }

    #[test]
    fn test_base64_encode() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode(b"hi"), "aGk=");
    }

    #[test]
    fn the_quick_look_finds_what_the_patterns_find() {
        assert_eq!(SECRET_NEEDLES.len(), SECRET_PATTERNS.len());
        let literal = regex::Regex::new(r#"["'`]([A-Za-z0-9+/=_\-]{24,})["'`]"#).unwrap();
        let patterns: Vec<regex::Regex> = SECRET_PATTERNS
            .iter()
            .map(|(_, p)| regex::Regex::new(p).unwrap())
            .collect();
        // Pieces of secrets and of what surrounds them, put together at
        // random (a fixed seed), so that most of the ends and edges occur.
        let pieces = [
            "\"",
            "'",
            "`",
            "\"",
            "'",
            ":",
            "=",
            " ",
            "\n",
            "\u{a0}",
            ".",
            "é",
            "k",
            "_",
            "-",
            "/",
            "api_key",
            "API-Key",
            "auth\u{212a}token",
            "clientSecret",
            "access_token",
            "AKIA",
            "ghp_",
            "github_pat_",
            "AIza",
            "xoxb-",
            "xoxq-",
            "sk_live_",
            "npm_",
            "SG.",
            "PRIVATE KEY",
            "-----BEGIN ",
            "-----",
            "RSA ",
            "ABCDEFGHIJ0123456789",
            "abcdefghijklmnopqrstuvwx",
            "abcdefghijklmnopqrstuvw",
            "ABCDEFGHIJKLMNOP",
            "abcdefghijklmnopqrstuvwxyz0123456789",
            "a1.b2.c3.d4.e5.f6.g7.h8.i9",
            "0123456789012345678901.0123456789012345678901234567890123456789012",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut matched = vec![0; patterns.len()];
        let mut literals = 0;
        for _ in 0..60_000 {
            let mut code = String::new();
            for _ in 0..8 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                code.push_str(pieces[(seed % pieces.len() as u64) as usize]);
            }
            let (runs, assigned) = quoted_runs(&code);
            let expected: Vec<_> = literal
                .captures_iter(&code)
                .map(|c| c.get(1).unwrap().range())
                .collect();
            assert_eq!(runs, expected, "{code}");
            literals += runs.len();
            for (i, pattern) in patterns.iter().enumerate() {
                if pattern.is_match(&code) {
                    matched[i] += 1;
                    let needles = SECRET_NEEDLES[i];
                    let looked = match needles {
                        [] => assigned,
                        _ => needles.iter().any(|n| code.contains(n)),
                    };
                    assert!(looked, "{} in {code}", SECRET_PATTERNS[i].0);
                }
            }
        }
        assert!(
            literals > 100 && matched.iter().filter(|n| **n > 0).count() >= 8,
            "{literals} {matched:?}"
        );
    }

    #[test]
    fn scan_detects_github_token() {
        let code = r#"const t = "ghp_abcdefghijklmnopqrstuvwxyz0123456789AB";"#;
        let findings = scan_code_for_secrets(code, "chunk.js", &[]);
        assert!(findings.iter().any(|f| f.hard && f.kind == "GitHub token"));
    }

    #[test]
    fn scan_detects_private_key_block() {
        let code = "const pem = \"-----BEGIN RSA PRIVATE KEY-----\\nMIIC...\"";
        let findings = scan_code_for_secrets(code, "chunk.js", &[]);
        assert!(
            findings
                .iter()
                .any(|f| f.hard && f.kind == "private key block")
        );
    }

    #[test]
    fn scan_detects_leaked_env_value() {
        let leaked = vec![(
            "DB_PASSWORD".to_string(),
            "sup3r-s3cret-p4ssw0rd".to_string(),
        )];
        let code = r#"const cfg = { pass: "sup3r-s3cret-p4ssw0rd" };"#;
        let findings = scan_code_for_secrets(code, "chunk.js", &leaked);
        assert!(
            findings
                .iter()
                .any(|f| f.hard && f.kind.contains("DB_PASSWORD")),
            "expected env-leak finding, got {findings:?}"
        );
        // The value itself must never appear in the report — only a redaction.
        assert!(!format_secret_findings(&findings).contains("sup3r-s3cret"));
    }

    /// SECURITY-100 goal 17: a leaked env value encoded as base64 or hex
    /// (a bundler/plugin emitting `atob("…")` or `\x` escapes) is still a
    /// leak — the scanner must match every encoded rendering.
    #[test]
    fn scan_detects_base64_and_hex_env_value_forms() {
        let secret = "sup3r-s3cret-p4ssw0rd";
        let leaked = vec![("DB_PASSWORD".to_string(), secret.to_string())];
        for code in [
            format!("const p = atob(\"{}\");", base64_encode(secret.as_bytes())),
            format!("const p = \"{}\";", hex::encode(secret.as_bytes())),
        ] {
            let findings = scan_code_for_secrets(&code, "chunk.js", &leaked);
            assert!(
                findings
                    .iter()
                    .any(|f| f.hard && f.kind.contains("DB_PASSWORD")),
                "encoded form missed in {code}: {findings:?}"
            );
        }
    }

    /// SECURITY-100 goal 18: `security.secretPatterns` regexes are merged
    /// into the hard-finding tier — org-specific credential shapes get the
    /// same build-failing treatment as the built-ins.
    #[test]
    fn scan_merges_custom_secret_patterns_as_hard_findings() {
        let code = r#"const tok = "ACME-PROD-9f8e7d6c5b4a";"#;
        let extra = vec![regex::Regex::new(r"ACME-(?:PROD|STAGE)-[0-9a-f]{12}").unwrap()];
        let findings = scan_code_for_secrets_full(code, "c.js", &[], &extra);
        assert!(
            findings
                .iter()
                .any(|f| f.hard && f.kind == "custom secret pattern"),
            "{findings:?}"
        );
        // Without the custom pattern the org token is not a known shape.
        let baseline = scan_code_for_secrets(code, "c.js", &[]);
        assert!(
            baseline
                .iter()
                .all(|f| f.kind != "custom secret pattern" && !f.hard),
            "{baseline:?}"
        );
    }

    #[test]
    fn scan_ignores_clean_code_and_short_env_values() {
        let code = "export function add(a, b) { return a + b; }";
        let leaked = vec![
            ("MODE".to_string(), "production".to_string()), // 10 chars — below min
            ("PORT".to_string(), "3000".to_string()),
        ];
        let findings = scan_code_for_secrets(code, "chunk.js", &leaked);
        assert!(
            findings.iter().all(|f| !f.hard),
            "clean code produced hard findings: {findings:?}"
        );
    }

    #[test]
    fn scan_redaction_never_reveals_full_secret() {
        let code = "const k = \"AKIAIOSFODNN7EXAMPLE\";";
        let findings = scan_code_for_secrets(code, "c.js", &[]);
        let report = format_secret_findings(&findings);
        assert!(!report.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(report.contains("AKIA"));
    }

    /// PP-10: canonical_json must be byte-stable regardless of input key
    /// order — this is the exact byte string PledgeStack recomputes.
    #[test]
    fn canonical_json_sorts_keys_recursively() {
        let a: serde_json::Value =
            serde_json::from_str(r#"{"b":1,"a":{"d":2,"c":[3,4]}}"#).unwrap();
        let b: serde_json::Value =
            serde_json::from_str(r#"{"a":{"c":[3,4],"d":2},"b":1}"#).unwrap();
        let canon = super::canonical_json(&a);
        assert_eq!(canon, super::canonical_json(&b));
        assert_eq!(
            String::from_utf8(canon).unwrap(),
            r#"{"a":{"c":[3,4],"d":2},"b":1}"#
        );
    }

    /// PP-10: sign_document_with_env_key produces a signature that verifies
    /// under the emitted public key over the canonical payload (excluding
    /// the envelope fields) — and returns None when the env var is unset.
    /// One test so the env mutation can't race a sibling.
    #[test]
    fn sign_document_with_env_key_round_trip() {
        let doc: serde_json::Value = serde_json::from_str(
            r#"{"schema_version":1,"frontend":[{"path":"/","file":"app/page.js"}],"signature":"ignored","public_key":"ignored"}"#,
        )
        .unwrap();
        // SAFETY: a private var name — no other test touches it, so the
        // mutation can't race (and can't collide with the denylist test in
        // env.rs, which owns PLEDGE_DIST_SIGN_KEY).
        const TEST_ENV: &str = "PLEDGE_TEST_SIGN_ENV";
        unsafe { std::env::remove_var(TEST_ENV) };
        assert!(
            super::sign_document_with_env_key(&doc, TEST_ENV)
                .unwrap()
                .is_none(),
            "unset env → unsigned"
        );

        unsafe { std::env::set_var(TEST_ENV, "canonical-sign-test-seed") };
        let res = super::sign_document_with_env_key(&doc, TEST_ENV);
        unsafe { std::env::remove_var(TEST_ENV) };
        let (sig_hex, pk_hex) = res.unwrap().expect("env var set → signed");

        // Rebuild the payload exactly the way a verifier would: strip the
        // envelope fields, canonicalize, verify.
        let mut unsigned = doc.clone();
        let obj = unsigned.as_object_mut().unwrap();
        obj.remove("signature");
        obj.remove("public_key");
        let payload = super::canonical_json(&unsigned);

        use ed25519_dalek::{Signature, Verifier, VerifyingKey};
        let pk_bytes = hex::decode(&pk_hex).unwrap();
        let vk = VerifyingKey::from_bytes(&pk_bytes.try_into().unwrap()).unwrap();
        let sig_bytes = hex::decode(&sig_hex).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        assert!(
            vk.verify(&payload, &sig).is_ok(),
            "signature must verify over canonical payload"
        );
        // Tampered payload must not verify.
        let mut tampered = unsigned;
        tampered["schema_version"] = serde_json::json!(99);
        assert!(
            vk.verify(&super::canonical_json(&tampered), &sig).is_err(),
            "tampered payload must not verify"
        );
    }
}

#[cfg(test)]
mod tag_scan_tests {
    use super::*;

    /// BUGS-2026-12-17 pledgepack #5: a commented-out `<script>` is not a
    /// tag, so the strict-dynamic bootstrap lands at the real first script.
    #[test]
    fn strict_dynamic_keeps_crossorigin_nomodule_and_decodes_entities() {
        let html = r#"<head><script type="module" src="/a.js?x=1&amp;y=2" crossorigin="use-credentials"></script><script nomodule src="/legacy.js"></script></head>"#;
        let out = strict_dynamic_bootstrap(html);
        assert!(
            out.contains(r#"["/a.js?x=1&y=2","","module","use-credentials",0]"#),
            "{out}"
        );
        assert!(out.contains(r#"["/legacy.js","","","",1]"#), "{out}");
        // Modern browsers skip `nomodule` entries; the TT policy only admits listed URLs.
        assert!(out.contains("if(s[4]&&m)return"));
        assert!(out.contains("if(L[i][0]===u)return u;throw"));
        assert_eq!(decode_attr_entities("a&#38;b&#x26;c&bogus"), "a&b&c&bogus");
    }

    #[test]
    fn strict_dynamic_ignores_commented_out_scripts() {
        let html = "<html><head><!-- <script src=\"/old.js\"></script> -->\
                    <script type=\"module\" src=\"/app.js\"></script></head></html>";
        let out = strict_dynamic_bootstrap(html);
        let comment_end = out.find("-->").unwrap();
        let boot = out.find("(function(){").unwrap();
        assert!(boot > comment_end, "bootstrap inside the comment: {out}");
        assert!(out.contains("/app.js"));
        assert!(
            !out.contains("\"/old.js\",\""),
            "commented script was loaded: {out}"
        );
        assert!(out.contains("<!-- <script src=\"/old.js\"></script> -->"));
    }

    #[test]
    fn tag_scan_skips_comments_and_raw_text() {
        let html = "<!--><script src=a></script>\
                    <script>var s = \"<script src=b>\";</script>\
                    <style>a::after{content:\"<link rel=x>\"}</style>\
                    <!-- <link rel=stylesheet href=c> --!><link rel=stylesheet href=d>";
        let tags: Vec<&str> = tag_spans(html, &["script", "link"])
            .into_iter()
            .map(|(s, e)| &html[s..e])
            .collect();
        assert_eq!(
            tags,
            vec!["<script src=a>", "<script>", "<link rel=stylesheet href=d>"]
        );
        assert!(detect_inline_handlers("<!-- <a onclick=x> --><p>").is_empty());
    }
}

#[cfg(test)]
mod ops_guide_tests {
    /// ROADMAP goal 99: docs/SECURITY.md's deployment guide lists every
    /// header the `_headers` generator emits (so the guide cannot drift).
    #[test]
    fn ops_guide_lists_every_generated_header() {
        let doc = include_str!("../../../docs/SECURITY.md");
        let a = doc.find("<!-- ops-headers -->").expect("marker");
        let b = doc.find("<!-- /ops-headers -->").expect("marker");
        let listed = &doc[a..b];
        let generated = super::CspGenerator::new().generate_headers_file(std::path::Path::new("."));
        for line in generated.lines().skip(1) {
            let name = line.trim().split(':').next().unwrap();
            assert!(listed.contains(&format!("`{name}`")), "guide misses {name}");
        }
    }
}

#[cfg(test)]
mod osv_cache_tests {
    use super::*;

    /// SECURITY-100 #58 / ROADMAP goal 60: the OSV result cache is MAC'd; a
    /// forged plain-JSON "clean" cache is ignored.
    #[test]
    fn osv_result_cache_is_macd_and_forgeries_are_ignored() {
        let root = std::env::temp_dir().join(format!("pp_osv_mac_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut results = HashMap::new();
        results.insert("left-pad@1.0.0".to_string(), Vec::new());
        write_osv_cache(&root, &results);
        let back = read_osv_cache(&root).expect("own cache verifies");
        assert!(back.results.contains_key("left-pad@1.0.0"));

        let forged = serde_json::json!({ "fetched_at": u64::MAX / 2, "results": {} });
        std::fs::write(osv_cache_path(&root), forged.to_string()).unwrap();
        assert!(
            read_osv_cache(&root).is_none(),
            "unsigned JSON is not trusted"
        );

        write_osv_cache(&root, &results);
        let mut raw = std::fs::read(osv_cache_path(&root)).unwrap();
        let last = raw.len() - 2;
        raw[last] ^= 1;
        std::fs::write(osv_cache_path(&root), raw).unwrap();
        assert!(
            read_osv_cache(&root).is_none(),
            "tampered cache is not trusted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod csp_props {
    proptest::proptest! {
        /// Mirrors fuzz/fuzz_targets/csp_analyzer.rs.
        #[test]
        fn csp_analyzer_never_panics_and_page_content_cannot_add_directives(
            html in "(<script>|</script>|<style>|</style>|<script src=x>|;|'|\"|\n|script-src \\*|[a-z ]|é){0,40}"
        ) {
            let mut csp = super::CspGenerator::new();
            csp.analyze_html(&html);
            let policy = csp.generate();
            proptest::prop_assert!(!policy.contains(['\n', '\r']));
            let names: Vec<&str> = policy.split("; ").map(|d| d.split(' ').next().unwrap()).collect();
            let fresh = super::CspGenerator::new().generate();
            let expected: Vec<&str> = fresh.split("; ").map(|d| d.split(' ').next().unwrap()).collect();
            proptest::prop_assert_eq!(names, expected);
        }
    }
}

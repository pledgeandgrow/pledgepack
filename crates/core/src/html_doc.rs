//! Structural helpers for injecting tags into an HTML document.
//!
//! ROADMAP goal 1 / CONTRACT §6: "HTML without `<head>` gets one; nothing is
//! written outside `<html>`." Every build-time injection site (CSS links,
//! preloads, CSP meta, critical CSS, plugin tags, entry scripts) goes through
//! [`normalize_document`] first and then the `inject_*` helpers here, so an
//! `index.html` template that omits `<head>`, `<body>` or even `<html>` still
//! produces a well-formed document.
//!
//! Tag matching is ASCII case-insensitive and requires a tag-name boundary,
//! so `<header>` is never mistaken for `<head>`.

/// Find the byte range `(start, end)` of the first opening tag `<name ...>`
/// at or after `from`. `end` is one past the closing `>`.
pub fn find_open_tag(html: &str, name: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = html.as_bytes();
    let n = name.len();
    let mut i = from;
    while i < bytes.len() {
        let rel = html[i..].find('<')?;
        let start = i + rel;
        let after = start + 1;
        if after + n <= bytes.len()
            && html
                .get(after..after + n)
                .is_some_and(|t| t.eq_ignore_ascii_case(name))
            && bytes
                .get(after + n)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            let gt = html[after + n..].find('>')? + after + n + 1;
            return Some((start, gt));
        }
        i = after;
    }
    None
}

/// Find the byte offset of the last closing tag `</name>` (case-insensitive).
pub fn rfind_close_tag(html: &str, name: &str) -> Option<usize> {
    let needle = format!("</{}", name.to_ascii_lowercase());
    let lower = html.to_ascii_lowercase();
    let mut search_end = lower.len();
    while let Some(pos) = lower[..search_end].rfind(&needle) {
        let after = pos + needle.len();
        if lower
            .as_bytes()
            .get(after)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
        {
            return Some(pos);
        }
        search_end = pos;
    }
    None
}

/// End offset of a leading `<!DOCTYPE ...>` (after any BOM/whitespace/comments).
fn doctype_end(html: &str) -> Option<usize> {
    let trimmed_start = html.len()
        - html
            .trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n'])
            .len();
    let rest = &html[trimmed_start..];
    // `get` rather than slicing: byte 9 may fall inside a multi-byte char.
    if rest
        .get(..9)
        .is_some_and(|p| p.eq_ignore_ascii_case("<!doctype"))
    {
        rest.find('>').map(|i| trimmed_start + i + 1)
    } else {
        None
    }
}

/// Make sure `html` has `<html>`, `<head>…</head>` and `<body>…</body>`, in
/// that order, with nothing after `</html>`. A document that already has all
/// of them is returned unchanged (byte for byte).
pub fn normalize_document(html: &str) -> String {
    let mut out = html.to_string();

    // 1. <html> wrapper: everything after the doctype goes inside it.
    if find_open_tag(&out, "html", 0).is_none() {
        let at = doctype_end(&out).unwrap_or(0);
        let (pre, post) = out.split_at(at);
        let body = post.trim_start_matches(['\r', '\n']);
        let nl = if pre.is_empty() { "" } else { "\n" };
        out = format!("{pre}{nl}<html>\n{body}");
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("</html>\n");
    } else if rfind_close_tag(&out, "html").is_none() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("</html>\n");
    }

    // 2. <head>: insert right after the <html ...> open tag when missing.
    let (_, html_open_end) = find_open_tag(&out, "html", 0).expect("ensured above");
    if find_open_tag(&out, "head", html_open_end).is_none() {
        out.insert_str(html_open_end, "\n<head>\n</head>");
    } else if rfind_close_tag(&out, "head").is_none() {
        // `<head>` opened but never closed: close it before <body> or </html>.
        let at = find_open_tag(&out, "body", 0)
            .map(|(s, _)| s)
            .or_else(|| rfind_close_tag(&out, "html"))
            .unwrap_or(out.len());
        out.insert_str(at, "</head>\n");
    }

    // 3. <body>: wrap everything between </head> and </html>.
    let head_close = rfind_close_tag(&out, "head").expect("ensured above");
    let html_close = rfind_close_tag(&out, "html").expect("ensured above");
    // Clamp: on malformed input (`</head ` with no `>`), the next `>` may
    // belong to `</html>` itself.
    let head_close_end = (head_close + out[head_close..].find('>').map_or(7, |i| i + 1))
        .min(html_close.max(head_close));
    match find_open_tag(&out, "body", head_close_end) {
        None => {
            let html_close = html_close.max(head_close_end);
            let inner = out[head_close_end..html_close]
                .trim_matches(['\r', '\n'])
                .to_string();
            let sep = if inner.is_empty() { "" } else { "\n" };
            let replaced = format!("\n<body>{sep}{inner}\n</body>\n");
            out.replace_range(head_close_end..html_close, &replaced);
        }
        Some(_) => {
            if rfind_close_tag(&out, "body").is_none() {
                let html_close = rfind_close_tag(&out, "html").expect("ensured above");
                out.insert_str(html_close, "</body>\n");
            }
        }
    }

    // 4. Nothing after </html>: move stray trailing markup into <body>.
    let html_close = rfind_close_tag(&out, "html").expect("ensured above");
    let html_close_end =
        (html_close + out[html_close..].find('>').map_or(7, |i| i + 1)).min(out.len());
    let trailing = out[html_close_end..].trim().to_string();
    if !trailing.is_empty() {
        out.truncate(html_close_end);
        out.push('\n');
        // Malformed input can leave no `</body>` here (`</html` before
        // `<html`): put the markup before `</html>` rather than drop it.
        let at = rfind_close_tag(&out, "body").unwrap_or(html_close);
        out.insert_str(at, &format!("{trailing}\n"));
    }
    out
}

/// Insert `snippet` just before `</head>` (normalizing the document first).
pub fn inject_head_end(html: &str, snippet: &str) -> String {
    let mut out = normalize_document(html);
    // Malformed input (e.g. `</html <html>`) can defeat normalization; fall
    // back to a position that still keeps the snippet inside the document.
    let pos = rfind_close_tag(&out, "head")
        .or_else(|| find_open_tag(&out, "html", 0).map(|(_, e)| e))
        .unwrap_or(0);
    let mut s = snippet.to_string();
    if !s.ends_with('\n') {
        s.push('\n');
    }
    out.insert_str(pos, &s);
    out
}

/// Insert `snippet` right after the `<head ...>` open tag.
pub fn inject_head_start(html: &str, snippet: &str) -> String {
    let mut out = normalize_document(html);
    let html_open_end = find_open_tag(&out, "html", 0).map_or(0, |(_, e)| e);
    let end = find_open_tag(&out, "head", html_open_end)
        .or_else(|| find_open_tag(&out, "head", 0))
        .map_or(html_open_end, |(_, e)| e);
    out.insert_str(end, &format!("\n{}", snippet.trim_end()));
    out
}

/// Insert `snippet` just before `</body>`.
pub fn inject_body_end(html: &str, snippet: &str) -> String {
    let mut out = normalize_document(html);
    let pos = rfind_close_tag(&out, "body")
        .or_else(|| rfind_close_tag(&out, "html"))
        .unwrap_or(out.len());
    let mut s = snippet.to_string();
    if !s.ends_with('\n') {
        s.push('\n');
    }
    out.insert_str(pos, &s);
    out
}

/// Insert `snippet` right after the `<body ...>` open tag.
pub fn inject_body_start(html: &str, snippet: &str) -> String {
    let mut out = normalize_document(html);
    let head_close = rfind_close_tag(&out, "head").unwrap_or(0);
    let end = find_open_tag(&out, "body", head_close)
        .or_else(|| find_open_tag(&out, "body", 0))
        .map_or(out.len(), |(_, e)| e);
    out.insert_str(end, &format!("\n{}", snippet.trim_end()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fuzz crash (html_doc target, 2026-12-16): `</html` before `<html`
    /// left no `</body>`, and the markup after `</html>` was dropped instead
    /// of moved, taking an existing tag with it.
    #[test]
    fn markup_after_html_close_is_kept_without_a_body_close() {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode("QDwNDQ0NAAA8PGg8L2h0bWwNDQ11DSYNDQAAPFg8/////////////////////////////z7///////8x//////////////////////////8BADw8Pi08aHRtbA0NDXr/////////Pv/////i////////////////////QEA8PDw8PEBAPP88PDw8Wzw8bf9ldGEgbmFtZT0iZnoiPjwKPDw8PDxARDxAPDw8PDx0YSBuYW1lPSIxDWZ6Ii0NQEA8PDw8XTxAQDz/Wzw8bWV0YSBuYW1lPSJmeiI+PDw8")
            .unwrap();
        let html = String::from_utf8_lossy(&bytes);
        let tag = "<meta name=\"fz\">";
        let before = html.matches(tag).count();
        assert_eq!(normalize_document(&html).matches(tag).count(), before);
        for out in [
            inject_head_end(&html, tag),
            inject_head_start(&html, tag),
            inject_body_end(&html, tag),
            inject_body_start(&html, tag),
        ] {
            assert_eq!(out.matches(tag).count(), before + 1, "{out:?}");
        }
    }

    /// Parse with html5ever (via scraper) and return its parse errors. An
    /// empty list means the document is well formed per the HTML spec's
    /// tree-construction rules.
    fn parse_errors(html: &str) -> Vec<String> {
        let doc = scraper::Html::parse_document(html);
        doc.errors.iter().map(|e| e.to_string()).collect()
    }

    fn assert_wellformed(html: &str) {
        let errs = parse_errors(html);
        assert!(errs.is_empty(), "parse errors {errs:?} in:\n{html}");
        let lower = html.to_ascii_lowercase();
        let end = lower.rfind("</html>").expect("has </html>");
        assert!(
            lower[end + 7..].trim().is_empty(),
            "content after </html>:\n{html}"
        );
        assert_eq!(lower.matches("<head>").count(), 1, "{html}");
        assert_eq!(lower.matches("<body").count(), 1, "{html}");
    }

    #[test]
    fn html_without_head_gets_one_and_stays_valid() {
        let src = "<!DOCTYPE html>\n<html>\n<body>\n<div id=\"root\"></div>\n</body>\n</html>\n";
        let out = inject_head_end(src, r#"<link rel="stylesheet" href="/a.css">"#);
        let out = inject_head_start(
            &out,
            r#"<meta http-equiv="Content-Security-Policy" content="x">"#,
        );
        let out = inject_body_end(&out, r#"<script type="module" src="/a.js"></script>"#);
        assert_wellformed(&out);
        let head = out.find("<head>").unwrap();
        let link = out.find("<link").unwrap();
        let meta = out.find("<meta").unwrap();
        let head_close = out.find("</head>").unwrap();
        assert!(head < meta && meta < link && link < head_close, "{out}");
    }

    #[test]
    fn bare_fragment_is_wrapped_in_html_head_body() {
        let src = "<!doctype html>\n<div id=\"root\"></div>";
        let out = inject_head_end(src, "<link rel=\"stylesheet\" href=\"/a.css\">");
        let out = inject_body_end(&out, "<script type=\"module\" src=\"/a.js\"></script>");
        assert_wellformed(&out);
        assert!(out.starts_with("<!doctype html>"), "{out}");
    }

    #[test]
    fn complete_document_is_unchanged_by_normalize() {
        let src = "<!DOCTYPE html>\n<html lang=\"en\">\n<head><title>x</title></head>\n<body></body>\n</html>\n";
        assert_eq!(normalize_document(src), src);
    }

    #[test]
    fn header_element_is_not_mistaken_for_head() {
        let src = "<!DOCTYPE html><html><body><header>h</header></body></html>";
        let out = inject_head_end(src, "<meta charset=\"utf-8\">");
        assert_wellformed(&out);
        assert!(out.find("<meta").unwrap() < out.find("<header>").unwrap());
    }

    #[test]
    fn trailing_markup_after_html_moves_into_body() {
        let src = "<!DOCTYPE html><html><head></head><body></body></html>\n<p>late</p>";
        let out = normalize_document(src);
        assert_wellformed(&out);
        assert!(out.find("<p>late</p>").unwrap() < out.find("</body>").unwrap());
    }

    #[test]
    fn uppercase_tags_are_recognized() {
        let src = "<!DOCTYPE html><HTML><HEAD></HEAD><BODY></BODY></HTML>";
        let out = inject_head_end(src, "<meta charset=\"utf-8\">");
        assert!(
            out.find("<meta").unwrap() < out.find("</HEAD>").unwrap(),
            "{out}"
        );
    }

    proptest::proptest! {
        /// ROADMAP goal 70: the tag scanner and injectors never panic on
        /// arbitrary (including non-ASCII, unbalanced) input and always
        /// add the injected snippet. Mirrors fuzz/fuzz_targets/html_doc.rs.
        #[test]
        fn html_doc_never_panics_and_always_injects(
            html in "(<|>|/|!|head|body|html|HEAD|é|ルート| |\"|=|[a-z]){0,60}"
        ) {
            let tag = "<meta name=\"fz\">";
            let _ = find_open_tag(&html, "head", 0);
            let _ = rfind_close_tag(&html, "body");
            let _ = normalize_document(&html);
            for out in [
                inject_head_end(&html, tag),
                inject_head_start(&html, tag),
                inject_body_end(&html, tag),
                inject_body_start(&html, tag),
            ] {
                proptest::prop_assert!(out.matches(tag).count() > html.matches(tag).count());
            }
        }
    }
}

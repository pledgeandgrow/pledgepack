//! `url(…)` references of a stylesheet, found by reading CSS tokens: a
//! `url(` in a comment or in a string is not one.

/// Replace the target of every `url(…)`. `f` gets the target without quotes
/// and returns the new one, or `None` to keep it as written.
pub fn rewrite(css: &str, mut f: impl FnMut(&str) -> Option<String>) -> String {
    if !contains_url(css) {
        return css.to_string();
    }
    let b = css.as_bytes();
    let mut out = String::with_capacity(css.len() + 64);
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = css[i + 2..].find("*/").map_or(b.len(), |p| i + p + 4);
            }
            q @ (b'"' | b'\'') => i = string_end(b, i, q),
            b'u' | b'U'
                if b.len() - i > 4
                    && b[i..i + 4].eq_ignore_ascii_case(b"url(")
                    && !(i > 0 && is_name_byte(b[i - 1])) =>
            {
                let mut start = i + 4;
                while b.get(start).is_some_and(u8::is_ascii_whitespace) {
                    start += 1;
                }
                let (inner, close) = match b.get(start) {
                    Some(&q @ (b'"' | b'\'')) => {
                        let end = string_end(b, start, q);
                        let inner_end = end.saturating_sub(1).max(start + 1);
                        let close = css.get(end..).and_then(|r| r.find(')')).map(|p| end + p);
                        ((start + 1).min(b.len())..inner_end.min(b.len()), close)
                    }
                    _ => {
                        let mut end = start;
                        while end < b.len() && b[end] != b')' {
                            end += if b[end] == b'\\' { 2 } else { 1 };
                        }
                        let end = end.min(b.len());
                        (start..end, (end < b.len()).then_some(end))
                    }
                };
                let Some(close) = close else {
                    break; // unterminated: the parser reports it
                };
                let target = css.get(inner).unwrap_or("").trim();
                if let Some(new) = f(target) {
                    out.push_str(&css[copied..i]);
                    out.push_str(&format!("url({})", quoted(&new)));
                    copied = close + 1;
                }
                i = close + 1;
            }
            _ => i += 1,
        }
    }
    out.push_str(&css[copied..]);
    out
}

/// Move `@charset` and the `@import`s left in a stylesheet to its top:
/// browsers ignore them after the first rule, which is where joining files
/// puts them.
pub fn hoist_imports(css: &str) -> std::borrow::Cow<'_, str> {
    if !css.contains("@import") && !css.contains("@charset") {
        return css.into();
    }
    let b = css.as_bytes();
    let (mut charset, mut imports, mut rest) = (None, Vec::new(), String::new());
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = css[i + 2..].find("*/").map_or(b.len(), |p| i + p + 4);
            }
            q @ (b'"' | b'\'') => i = string_end(b, i, q),
            b'@' if css[i..].starts_with("@import") || css[i..].starts_with("@charset") => {
                let mut end = i + 1;
                let mut depth = 0;
                while end < b.len() && (depth > 0 || b[end] != b';') {
                    match b[end] {
                        q @ (b'"' | b'\'') => {
                            end = string_end(b, end, q);
                            continue;
                        }
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    end += 1;
                }
                let statement = &css[i..end];
                if statement.starts_with("@charset") {
                    charset.get_or_insert(statement);
                } else if !imports.contains(&statement) {
                    imports.push(statement);
                }
                rest.push_str(&css[copied..i]);
                i = (end + 1).min(b.len());
                copied = i;
            }
            _ => i += 1,
        }
    }
    rest.push_str(&css[copied..]);
    let mut out = String::with_capacity(css.len() + 2);
    for statement in charset.into_iter().chain(imports) {
        out.push_str(statement);
        out.push_str(";\n");
    }
    out.push_str(&rest);
    out.into()
}

fn contains_url(css: &str) -> bool {
    css.as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"url("))
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b >= 0x80
}

/// Index just past the string starting at `i`.
fn string_end(b: &[u8], i: usize, quote: u8) -> usize {
    let mut j = i + 1;
    while j < b.len() && b[j] != quote {
        j += if b[j] == b'\\' { 2 } else { 1 };
    }
    (j + 1).min(b.len())
}

/// The target as written inside `url(…)`: quoted only when it must be.
fn quoted(url: &str) -> String {
    let plain = !url.is_empty()
        && url.chars().all(|c| {
            !c.is_whitespace() && !c.is_control() && !matches!(c, '"' | '\'' | '(' | ')' | '\\')
        });
    if plain {
        url.to_string()
    } else {
        format!("\"{}\"", url.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Whether a target names a file next to the stylesheet: not a URL, an
/// address on the server, a fragment or `data:`.
pub fn is_relative(target: &str) -> bool {
    !target.is_empty() && !target.starts_with(['/', '#', '\\', '~', '@']) && !target.contains(':')
}

/// `target` split before its `?query` or `#fragment`.
pub fn split_suffix(target: &str) -> (&str, &str) {
    target.split_at(target.find(['?', '#']).unwrap_or(target.len()))
}

/// Make the relative targets of a stylesheet in `from` right for one in
/// `to` (both directories, `/`-separated, absolute).
pub fn rebase(css: &str, from: &std::path::Path, to: &std::path::Path) -> String {
    if from == to {
        return css.to_string();
    }
    let norm = |p: &std::path::Path| crate::normalize_path(p);
    rewrite(css, |target| {
        if !is_relative(target) {
            return None;
        }
        let (file, suffix) = split_suffix(target);
        let mut parts: Vec<String> = norm(from).split('/').map(String::from).collect();
        for seg in file.split('/') {
            match seg {
                "." | "" => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s.to_string()),
            }
        }
        let base = norm(to);
        let base: Vec<&str> = base.split('/').collect();
        let same = base.iter().zip(&parts).take_while(|(a, b)| *a == b).count();
        if same == 0 {
            return None;
        }
        let mut rel = "../".repeat(base.len() - same);
        if rel.is_empty() {
            rel.push_str("./");
        }
        rel.push_str(&parts[same..].join("/"));
        Some(format!("{rel}{suffix}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(css: &str) -> String {
        rewrite(css, |t| Some(t.to_uppercase()))
    }

    #[test]
    fn only_real_urls_are_rewritten() {
        assert_eq!(
            up("/* url(a) */ a{b:url( 'c d' ) x;c:\"url(e)\";d:URL(f.png)}"),
            "/* url(a) */ a{b:url(\"C D\") x;c:\"url(e)\";d:url(F.PNG)}"
        );
        assert_eq!(up("a{b:my-url(x)}"), "a{b:my-url(x)}");
        assert_eq!(up("a{b:url(a\\)b)}"), "a{b:url(\"A\\\\)B\")}");
        for broken in ["url(", "a{b:url('x", "url(\"", "url(é"] {
            assert_eq!(up(broken), broken);
        }
        assert_eq!(rewrite("a{b:url(x)}", |_| None), "a{b:url(x)}");
    }

    #[test]
    fn rebased_urls_name_the_same_file() {
        use std::path::Path;
        let css = "a{b:url(./i.png);c:url(../x/f.woff2?v=1#a);d:url(/abs.png);e:url(data:a,b)}";
        assert_eq!(
            rebase(css, Path::new("/p/src/ui"), Path::new("/p/src")),
            "a{b:url(./ui/i.png);c:url(./x/f.woff2?v=1#a);d:url(/abs.png);e:url(data:a,b)}"
        );
        assert_eq!(
            rebase(
                "a{b:url(i.png)}",
                Path::new("/p/lib"),
                Path::new("/p/src/a")
            ),
            "a{b:url(../../lib/i.png)}"
        );
    }
}

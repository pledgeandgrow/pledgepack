//! `url(…)` references of a stylesheet, found by reading CSS tokens: a
//! `url(` in a comment or in a string is not one.

/// Replace the target of every `url(…)`, and of the strings of an
/// `image-set()`, which are addresses too. `f` gets the target without quotes
/// and returns the new one, or `None` to keep it as written.
pub fn rewrite(css: &str, mut f: impl FnMut(&str) -> Option<String>) -> String {
    if !contains_url(css) {
        return css.to_string();
    }
    let b = css.as_bytes();
    let mut out = String::with_capacity(css.len() + 64);
    let (mut i, mut copied) = (0, 0);
    // For each open parenthesis: is it that of an `image-set(`?
    let mut open = Vec::new();
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = css[i + 2..].find("*/").map_or(b.len(), |p| i + p + 4);
            }
            q @ (b'"' | b'\'') => {
                let end = string_end(b, i, q);
                if open.last() == Some(&true)
                    && let Some(new) = css.get(i + 1..end - 1).and_then(&mut f)
                {
                    out.push_str(&css[copied..i]);
                    out.push_str(&format!("url({})", quoted(&new)));
                    copied = end;
                }
                i = end;
            }
            b'(' => {
                open.push(ends_with_name(&b[..i], b"image-set"));
                i += 1;
            }
            b')' => {
                open.pop();
                i += 1;
            }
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

/// An `@import` statement of a stylesheet.
#[derive(Debug, PartialEq)]
pub struct ImportRule {
    /// The statement, its `;` included.
    pub span: std::ops::Range<usize>,
    pub specifier: String,
    /// What follows the address: `layer`, `supports()`, media.
    pub conditions: String,
}

/// The `@import` statements of a stylesheet: not those in a comment or a
/// string. One without its `;` ends with its line.
pub fn import_rules(css: &str) -> Vec<ImportRule> {
    let b = css.as_bytes();
    let mut rules = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'*') => i = comment_end(css, i),
            q @ (b'"' | b'\'') => i = string_end(b, i, q),
            b'@' if css[i..].starts_with("@import")
                && !b.get(i + 7).is_some_and(|c| is_name_byte(*c)) =>
            {
                // The statement without its comments.
                let mut text = String::new();
                let (mut end, mut from, mut depth) = (i + 7, i + 7, 0i32);
                let mut line_end = None;
                let mut closed = false;
                while end < b.len() {
                    match b[end] {
                        q @ (b'"' | b'\'') => {
                            end = string_end(b, end, q);
                            continue;
                        }
                        b'/' if depth == 0 && b.get(end + 1) == Some(&b'*') => {
                            text.push_str(&css[from..end]);
                            text.push(' ');
                            end = comment_end(css, end);
                            from = end;
                            continue;
                        }
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        b'\n'
                            if line_end.is_none()
                                && !(text.clone() + &css[from..end]).trim().is_empty() =>
                        {
                            line_end = Some((end, text.clone() + &css[from..end]));
                        }
                        b';' if depth <= 0 => {
                            closed = true;
                            break;
                        }
                        b'{' | b'}' if depth <= 0 => break,
                        _ => {}
                    }
                    end += 1;
                }
                let end = end.min(b.len());
                text.push_str(&css[from.min(end)..end]);
                let mut end = end + usize::from(closed);
                if !closed && let Some((at, line)) = line_end {
                    (end, text) = (at, line);
                }
                if let Some((specifier, conditions)) = import_target(text.trim()) {
                    rules.push(ImportRule {
                        span: i..end,
                        specifier,
                        conditions,
                    });
                }
                i = end.max(i + 7);
            }
            _ => i += 1,
        }
    }
    rules
}

/// The address at the start of `"a.css" print` or `url(a.css) print`, and
/// what follows it.
fn import_target(text: &str) -> Option<(String, String)> {
    let b = text.as_bytes();
    let (address, after) = match b.first()? {
        &q @ (b'"' | b'\'') => {
            let end = string_end(b, 0, q);
            (text.get(1..end - 1)?, text.get(end..)?)
        }
        _ if b.len() > 4 && b[..4].eq_ignore_ascii_case(b"url(") => {
            let inner = text[4..].trim_start();
            let at = text.len() - inner.len();
            match inner.as_bytes().first()? {
                &q @ (b'"' | b'\'') => {
                    let end = string_end(b, at, q);
                    let close = end + text.get(end..)?.find(')')?;
                    (text.get(at + 1..end - 1)?, &text[close + 1..])
                }
                _ => {
                    let close = inner.find(')')?;
                    (inner[..close].trim(), &inner[close + 1..])
                }
            }
        }
        _ => return None,
    };
    (!address.is_empty()).then(|| (address.to_string(), after.trim().to_string()))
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
        .any(|w| w.eq_ignore_ascii_case(b"url(") || w.eq_ignore_ascii_case(b"set("))
}

fn ends_with_name(before: &[u8], name: &[u8]) -> bool {
    before.len() >= name.len() && before[before.len() - name.len()..].eq_ignore_ascii_case(name)
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b >= 0x80
}

/// Index just past the comment starting at `i`.
fn comment_end(css: &str, i: usize) -> usize {
    css[i + 2..].find("*/").map_or(css.len(), |p| i + p + 4)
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
        // The strings of an `image-set()` are addresses, those in `type()` not.
        assert_eq!(
            up("a{b:-webkit-image-set('a.png' 1x, url(b.png) type(\"image/png\") 2x);c:\"d\"}"),
            "a{b:-webkit-image-set(url(A.PNG) 1x, url(B.PNG) type(\"image/png\") 2x);c:\"d\"}"
        );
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

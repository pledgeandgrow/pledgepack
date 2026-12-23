//! Files an HTML page names: icons, images, media, linked stylesheets and
//! the `url(…)`s of its `<style>` elements. The page's text is kept byte for
//! byte except for the addresses.

/// What an address in a page is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ref {
    /// `<link rel="stylesheet">`.
    Stylesheet,
    /// Anything copied as it is.
    File,
    /// Not an address: the text of a `<style>` element.
    Style,
}

/// Replace addresses. `f` gets each one (entities decoded) and returns the
/// new one, or `None` to keep it.
pub(crate) fn rewrite(html: &str, mut f: impl FnMut(Ref, &str) -> Option<String>) -> String {
    let b = html.as_bytes();
    let mut out = String::with_capacity(html.len() + 64);
    let (mut i, mut copied) = (0, 0);
    while let Some(p) = html[i..].find('<') {
        let start = i + p;
        if html[start..].starts_with("<!--") {
            i = html[start..].find("-->").map_or(b.len(), |e| start + e + 3);
            continue;
        }
        let name_end = html[start + 1..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .map_or(b.len(), |e| start + 1 + e);
        let name = html[start + 1..name_end].to_ascii_lowercase();
        if name.is_empty() {
            i = start + 1;
            continue;
        }
        let (attrs, end) = attributes(html, name_end);
        let get = |n: &str| {
            attrs
                .iter()
                .find(|a| a.name == n)
                .map(|a| decode_entities(&html[a.start..a.end]))
        };
        for a in &attrs {
            let Some(kind) = kind_of(&name, &a.name, &get) else {
                continue;
            };
            let value = decode_entities(&html[a.start..a.end]);
            let new = if a.name.ends_with("srcset") {
                srcset(&value, |url| f(kind, url))
            } else {
                f(kind, value.trim())
            };
            if let Some(new) = new {
                out.push_str(&html[copied..a.start]);
                let new = crate::html::escape_html_attr(&new);
                if a.quoted {
                    out.push_str(&new);
                } else {
                    out.push_str(&format!("\"{new}\""));
                }
                copied = a.end;
            }
        }
        i = end;
        // Raw text: no tags inside.
        if matches!(name.as_str(), "script" | "style" | "textarea" | "title") {
            let close = find_close(&html[i..], &name).map_or(b.len(), |c| i + c);
            if name == "style"
                && let Some(css) = f(Ref::Style, &html[i..close])
            {
                out.push_str(&html[copied..i]);
                out.push_str(&css);
                copied = close;
            }
            i = close;
        }
    }
    out.push_str(&html[copied..]);
    out
}

fn kind_of(tag: &str, attr: &str, get: &dyn Fn(&str) -> Option<String>) -> Option<Ref> {
    match (tag, attr) {
        ("img" | "source", "src" | "srcset")
        | ("video", "src" | "poster")
        | ("audio" | "track" | "embed" | "input", "src")
        | ("object", "data") => Some(Ref::File),
        // Module scripts are the build's entries.
        ("script", "src") => (!get("type")
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("module")))
        .then_some(Ref::File),
        ("link", "href" | "imagesrcset") => {
            let rel = get("rel")?.to_ascii_lowercase();
            let has = |r: &str| rel.split_whitespace().any(|x| x == r);
            if has("stylesheet") {
                Some(Ref::Stylesheet)
            } else if [
                "icon",
                "apple-touch-icon",
                "mask-icon",
                "manifest",
                "preload",
            ]
            .iter()
            .any(|r| has(r))
            {
                Some(Ref::File)
            } else {
                None
            }
        }
        _ => None,
    }
}

struct Attr {
    name: String,
    /// The value's bytes, without quotes.
    start: usize,
    end: usize,
    quoted: bool,
}

/// Attributes of a tag from just past its name, and the offset past its `>`.
fn attributes(html: &str, mut i: usize) -> (Vec<Attr>, usize) {
    let b = html.as_bytes();
    let mut out = Vec::new();
    while i < b.len() {
        match b[i] {
            b'>' => return (out, i + 1),
            c if c.is_ascii_whitespace() || c == b'/' => i += 1,
            _ => {
                let start = i;
                i += 1;
                while i < b.len()
                    && !b[i].is_ascii_whitespace()
                    && !matches!(b[i], b'=' | b'>' | b'/')
                {
                    i += 1;
                }
                let name = html.get(start..i).unwrap_or("").to_ascii_lowercase();
                while i < b.len() && b[i].is_ascii_whitespace() {
                    i += 1;
                }
                if b.get(i) != Some(&b'=') {
                    continue;
                }
                i += 1;
                while i < b.len() && b[i].is_ascii_whitespace() {
                    i += 1;
                }
                let quote = b.get(i).copied().filter(|c| matches!(c, b'"' | b'\''));
                let start = i + usize::from(quote.is_some());
                let end = html
                    .get(start..)
                    .and_then(|rest| match quote {
                        Some(q) => rest.find(q as char),
                        None => rest.find(|c: char| c.is_ascii_whitespace() || c == '>'),
                    })
                    .map_or(b.len(), |e| start + e);
                if start > b.len() {
                    break;
                }
                out.push(Attr {
                    name,
                    start,
                    end,
                    quoted: quote.is_some(),
                });
                i = end + usize::from(quote.is_some());
            }
        }
    }
    (out, b.len())
}

/// `<script type="module">` elements that hold code with imports: the range
/// of the whole element and of its code.
pub(crate) fn inline_modules(html: &str) -> Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    let mut found = Vec::new();
    let mut i = 0;
    while let Some(p) = html[i..].find('<') {
        let start = i + p;
        if html[start..].starts_with("<!--") {
            i = html[start..]
                .find("-->")
                .map_or(html.len(), |e| start + e + 3);
            continue;
        }
        i = start + 1;
        if !html
            .get(i..i + 6)
            .is_some_and(|n| n.eq_ignore_ascii_case("script"))
        {
            continue;
        }
        let (attrs, code) = attributes(html, i + 6);
        let end = find_close(&html[code..], "script").map_or(html.len(), |e| code + e);
        let close = html[end..].find('>').map_or(html.len(), |e| end + e + 1);
        i = close;
        let module = attrs.iter().any(|a| {
            a.name == "type" && html[a.start..a.end].trim().eq_ignore_ascii_case("module")
        });
        if !module || attrs.iter().any(|a| a.name == "src") {
            continue;
        }
        let imports = crate::import_scan::scan(
            &html[code..end],
            std::path::Path::new("inline.js"),
            crate::module::ModuleKind::JavaScript,
        );
        if imports.is_some_and(|i| !i.is_empty()) {
            found.push((start..close, code..end));
        }
    }
    found
}

/// The page without the elements [`inline_modules`] finds.
pub(crate) fn without_inline_modules(html: &str) -> String {
    let mut out = html.to_string();
    for (element, _) in inline_modules(html).into_iter().rev() {
        out.replace_range(element, "");
    }
    out
}

fn find_close(html: &str, name: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(p) = html[from..].find("</") {
        let at = from + p;
        if html
            .get(at + 2..at + 2 + name.len())
            .is_some_and(|t| t.eq_ignore_ascii_case(name))
        {
            return Some(at);
        }
        from = at + 2;
    }
    None
}

/// `a.png 1x, b.png 2x` with each address replaced.
fn srcset(value: &str, mut f: impl FnMut(&str) -> Option<String>) -> Option<String> {
    let mut changed = false;
    // A comma inside an address (`data:`) is not followed by a space.
    let parts: Vec<String> = value
        .split(", ")
        .flat_map(|p| p.split(",\n"))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|part| {
            let (url, rest) = part.split_once(char::is_whitespace).unwrap_or((part, ""));
            match f(url) {
                Some(new) => {
                    changed = true;
                    format!("{new} {rest}").trim_end().to_string()
                }
                None => part.to_string(),
            }
        })
        .collect();
    changed.then(|| parts.join(", "))
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// `My%20logo.png` → `My logo.png`; text that is not an escape stays.
pub(crate) fn decode_percent(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: Option<&u8>| c.and_then(|c| (*c as char).to_digit(16));
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (hex(b.get(i + 1)), hex(b.get(i + 2)))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_found_and_the_rest_is_kept() {
        let html = r#"<!-- <img src="no.png"> --><link rel=icon href=/i.svg><link rel="canonical" href="/c">
<link href='a.css' rel="stylesheet"><img alt="a>b" src="x.png" srcset="x.png 1x, y.png 2x">
<script src="old.js"></script><script type="module" src="/m.ts">"<img src='z'>"</script>
<style>a{b:url(c.png)}</style><a href="d.png">x</a>"#;
        let mut seen = Vec::new();
        let out = rewrite(html, |kind, v| {
            seen.push((kind, v.to_string()));
            (kind != Ref::Style).then(|| format!("N/{}", v.trim_start_matches('/')))
        });
        let files: Vec<&str> = seen.iter().map(|(_, v)| v.as_str()).collect();
        assert_eq!(
            files,
            [
                "/i.svg",
                "a.css",
                "x.png",
                "x.png",
                "y.png",
                "old.js",
                "a{b:url(c.png)}"
            ]
        );
        assert_eq!(seen[1].0, Ref::Stylesheet);
        assert!(out.contains("href=\"N/i.svg\"><link rel=\"canonical\" href=\"/c\">"));
        assert!(out.contains("href='N/a.css'"));
        assert!(out.contains("srcset=\"N/x.png 1x, N/y.png 2x\""));
        assert!(out.contains("<!-- <img src=\"no.png\"> -->"));
        assert!(out.contains("<a href=\"d.png\">"));
        assert_eq!(rewrite(html, |_, _| None), html);
    }

    #[test]
    fn module_scripts_written_in_the_page_are_found() {
        let html = "<!-- <script type=module>import 'x'</script> --><script>import('y')</script>\
                    <SCRIPT type='module' nonce=a>import './a.js'; f('<b>');</SCRIPT><p>\
                    <script type=\"module\">f()</script><script type=module src=a.js></script>";
        let found = inline_modules(html);
        assert_eq!(found.len(), 1);
        assert_eq!(&html[found[0].1.clone()], "import './a.js'; f('<b>');");
        let rest = without_inline_modules(html);
        assert!(
            !rest.contains("nonce") && rest.contains("</script><p><script"),
            "{rest}"
        );
        assert!(inline_modules("<script type=module>import 'x'").len() == 1);
    }

    #[test]
    fn broken_html_is_no_problem() {
        for html in [
            "<",
            "<img src=",
            "<img src=\"é",
            "<style>",
            "<a é=",
            "<img src='a' <é>",
            "<!--",
        ] {
            assert_eq!(rewrite(html, |_, _| None), html);
            rewrite(html, |_, _| Some("x".into()));
        }
        assert_eq!(decode_percent("a%20b%zz%"), "a b%zz%");
    }
}

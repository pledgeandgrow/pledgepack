// HTML processing — index.html as entry point
//
// Parses index.html to extract:
//   - <script type="module" src="..."> → entry points
//   - <link rel="stylesheet" href="..."> → CSS dependencies
//   - <meta> tags → metadata
//   - <title> → page title
//
// During build, processes the HTML to:
//   - Replace script src with hashed output filenames
//   - Inject CSS <link> tags for extracted styles
//   - Add preload/prefetch hints
//   - Inject meta tags from config

use anyhow::Result;
use scraper::{Html, Selector};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::info;

/// Parsed HTML entry point information
#[derive(Debug, Clone)]
pub struct HtmlEntry {
    /// Script src paths found in the HTML (e.g., ["/src/index.tsx"])
    pub scripts: Vec<String>,
    /// CSS stylesheet links found in the HTML
    pub stylesheets: Vec<String>,
    /// Module preload scripts
    pub module_preloads: Vec<String>,
    /// Page title
    pub title: Option<String>,
    /// Meta tags (name → content)
    pub meta: HashMap<String, String>,
    /// Raw HTML content
    pub html: String,
}

/// Process an HTML file as an entry point
pub fn process_html(html_path: &PathBuf) -> Result<HtmlEntry> {
    let html = std::fs::read_to_string(html_path)?;

    let scripts = extract_script_srcs(&html);
    let stylesheets = extract_stylesheet_links(&html);
    let module_preloads = extract_module_preloads(&html);
    let title = extract_title(&html);
    let meta = extract_meta_tags(&html);

    info!(
        "HTML entry: {} scripts, {} stylesheets, {} preloads",
        scripts.len(),
        stylesheets.len(),
        module_preloads.len()
    );

    Ok(HtmlEntry {
        scripts,
        stylesheets,
        module_preloads,
        title,
        meta,
        html,
    })
}

/// Escape a value for use inside a double-quoted HTML attribute
/// (SECURITY-100 goal 7). Config/adapter-supplied strings are *data*, not
/// markup — a `"` or `<` must never break out of the attribute.
pub fn escape_html_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Escape a value for use as HTML text content (element bodies like
/// `<title>`) — quotes don't need escaping outside attributes.
pub fn escape_html_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Generate production HTML with hashed asset references
/// Supports multiple entry scripts, CSS links, module preloads, preload/prefetch hints
pub fn generate_production_html(
    template_html: &str,
    entry_scripts: &[(String, String)], // (original_src, hashed_filename)
    css_files: &[String],
    additional_meta: &HashMap<String, String>,
) -> String {
    generate_production_html_with_base(
        template_html,
        entry_scripts,
        css_files,
        additional_meta,
        "/",
    )
}

/// Generate production HTML with hashed asset references and base path
pub fn generate_production_html_with_base(
    template_html: &str,
    entry_scripts: &[(String, String)],
    css_files: &[String],
    additional_meta: &HashMap<String, String>,
    base: &str,
) -> String {
    let base = base.trim_end_matches('/');
    let prefix = if base.is_empty() {
        String::new()
    } else {
        base.to_string()
    };

    let mut html = template_html.to_string();

    // Replace script src references with hashed versions
    for (original, hashed) in entry_scripts {
        let old_src = format!(r#"src="{}""#, original);
        let new_src = format!(r#"src="{}/{}""#, prefix, hashed);
        html = html.replace(&old_src, &new_src);
    }

    // Inject CSS <link> tags before </head>
    let css_links: String = css_files
        .iter()
        .map(|css| {
            format!(
                r#"    <link rel="stylesheet" href="{}/{}" />"#,
                prefix,
                escape_html_attr(css)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    if !css_links.is_empty() {
        html = crate::html_doc::inject_head_end(&html, &css_links);
    }

    // Inject additional meta tags
    let meta_tags: String = additional_meta
        .iter()
        .map(|(name, content)| {
            format!(
                r#"    <meta name="{}" content="{}" />"#,
                escape_html_attr(name),
                escape_html_attr(content)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    if !meta_tags.is_empty() {
        html = crate::html_doc::inject_head_end(&html, &meta_tags);
    }

    html
}

/// Generate production HTML with full preload/prefetch and modulepreload support
#[allow(clippy::too_many_arguments)]
pub fn generate_production_html_with_preloads(
    template_html: &str,
    entry_scripts: &[(String, String)],
    css_files: &[String],
    async_chunks: &[String],
    module_preload: bool,
    preload: bool,
    prefetch: bool,
    additional_meta: &HashMap<String, String>,
) -> String {
    generate_production_html_with_preloads_and_base(
        template_html,
        entry_scripts,
        css_files,
        async_chunks,
        module_preload,
        preload,
        prefetch,
        additional_meta,
        "/",
    )
}

/// Generate production HTML with full preload/prefetch, modulepreload, and base path support
#[allow(clippy::too_many_arguments)]
pub fn generate_production_html_with_preloads_and_base(
    template_html: &str,
    entry_scripts: &[(String, String)],
    css_files: &[String],
    async_chunks: &[String],
    module_preload: bool,
    preload: bool,
    prefetch: bool,
    additional_meta: &HashMap<String, String>,
    base: &str,
) -> String {
    let base = base.trim_end_matches('/');
    let prefix = if base.is_empty() {
        String::new()
    } else {
        base.to_string()
    };

    let mut html = template_html.to_string();

    // Replace script src references with hashed versions for all entry scripts
    for (original, hashed) in entry_scripts {
        let old_src = format!(r#"src="{}""#, original);
        let new_src = format!(r#"src="{}/{}""#, prefix, escape_html_attr(hashed));
        html = html.replace(&old_src, &new_src);
    }

    let mut head_injections = String::new();

    // CSS links
    for css in css_files {
        head_injections.push_str(&format!(
            r#"    <link rel="stylesheet" href="{}/{}" />"#,
            prefix,
            escape_html_attr(css)
        ));
        head_injections.push('\n');
    }

    // Module preload directives for async chunks
    if module_preload {
        for chunk in async_chunks {
            head_injections.push_str(&format!(
                r#"    <link rel="modulepreload" href="{}/{}" />"#,
                prefix,
                escape_html_attr(chunk)
            ));
            head_injections.push('\n');
        }
    }

    // Preload directives for critical assets (first CSS file)
    if preload && !css_files.is_empty() {
        head_injections.push_str(&format!(
            r#"    <link rel="preload" href="{}/{}" as="style" />"#,
            prefix,
            escape_html_attr(&css_files[0])
        ));
        head_injections.push('\n');
    }

    // Prefetch directives for async chunks
    if prefetch {
        for chunk in async_chunks {
            head_injections.push_str(&format!(
                r#"    <link rel="prefetch" href="{}/{}" />"#,
                prefix,
                escape_html_attr(chunk)
            ));
            head_injections.push('\n');
        }
    }

    // Meta tags
    for (name, content) in additional_meta {
        head_injections.push_str(&format!(
            r#"    <meta name="{}" content="{}" />"#,
            escape_html_attr(name),
            escape_html_attr(content)
        ));
        head_injections.push('\n');
    }

    if !head_injections.is_empty() {
        html = crate::html_doc::inject_head_end(&html, &head_injections);
    }

    html
}

/// Generate a default index.html if none exists
pub fn generate_default_html(entry: &str, title: &str) -> String {
    generate_default_html_with_base(entry, title, "/")
}

/// Generate a default index.html with base path support
pub fn generate_default_html_with_base(entry: &str, title: &str, base: &str) -> String {
    let base = base.trim_end_matches('/');
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <title>{title}</title>
</head>
<body>
    <div id="root"></div>
    <script type="module" src="{base}/{entry}"></script>
</body>
</html>"#,
        title = escape_html_text(title),
        base = escape_html_attr(base),
        entry = escape_html_attr(entry),
    )
}

/// Extract <script type="module" src="..."> src paths
/// Uses the `scraper` crate for proper HTML parsing — handles attributes
/// containing `>`, self-closing tags, single-quoted and unquoted attributes.
fn extract_script_srcs(html: &str) -> Vec<String> {
    let document = Html::parse_document(html);
    let selector = Selector::parse("script[src]").unwrap();
    document
        .select(&selector)
        .filter(|el| {
            el.value()
                .attr("type")
                .map(|t| t.eq_ignore_ascii_case("module"))
                .unwrap_or(false)
        })
        .filter_map(|el| el.value().attr("src"))
        .map(|s| s.to_string())
        .collect()
}

/// An HTML page of the project.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// The file it is read from.
    pub file: PathBuf,
    /// Its name in the output: `index.html`, `admin.html`.
    pub output: String,
    /// Its module scripts: as written, and as project-relative paths. Code
    /// written in the page itself has no address there.
    pub scripts: Vec<(String, String)>,
}

/// The pages of a project: the main one first, then every other `*.html` in
/// the root, `src/`, or any subfolder that loads one of the project's modules.
/// A page at `admin/index.html` writes to `admin/index.html` in the output.
/// The dev server serves the same ones.
pub fn pages(config: &crate::config::PledgeConfig) -> Vec<Page> {
    let main = config.html_page();
    let mut out: Vec<Page> = main
        .iter()
        .map(|file| Page {
            file: file.clone(),
            output: "index.html".to_string(),
            scripts: page_scripts(config, file),
        })
        .collect();
    if config.html_entry.is_some() {
        return out;
    }

    // Recursively collect every *.html under root (skipping out_dir, cache,
    // public dir and node_modules).  index.html at root stays "index.html";
    // admin/index.html stays "admin/index.html"; about.html at root stays
    // "about.html".
    let mut html_files: Vec<PathBuf> = Vec::new();
    let skipped: Vec<PathBuf> = [config.out_dir.as_path(), &config.cache.dir]
        .into_iter()
        .map(|dir| config.root.join(dir))
        .chain([config.root.join(&config.dev_server.public_dir)])
        .collect();
    collect_html_files(&config.root, &skipped, &mut html_files);
    html_files.sort();

    for file in html_files {
        // Skip files already covered by the main entry (root index.html).
        if let Some(main_file) = main.first() {
            if &file == main_file {
                continue;
            }
        }
        let rel = file.strip_prefix(&config.root).unwrap_or(&file);
        let output = crate::normalize_path(rel);
        // Skip root index.html (handled by main entry) and html files that
        // don't load any module.
        let is_root_index = output == "index.html"
            && file.parent().is_some_and(|p| p == config.root.as_path());
        if is_root_index {
            continue;
        }
        let scripts = page_scripts(config, &file);
        if !scripts.is_empty() && out.iter().all(|p| p.output != output) {
            out.push(Page {
                file,
                output,
                scripts,
            });
        }
    }
    out
}

/// Recursively collect every `*.html` file under `root`, skipping `skipped`
/// directories and anything below a nested `package.json` (a project of its
/// own).
fn collect_html_files(
    dir: &Path,
    skipped: &[PathBuf],
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                if !path.join("package.json").is_file()
                    && !skipped.iter().any(|s| path.starts_with(s))
                    && !path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))
                    && path.file_name().is_some_and(|n| n != "node_modules")
                {
                    collect_html_files(&path, skipped, out);
                }
            } else if path.extension().is_some_and(|e| e == "html") {
                out.push(path);
            }
        }
    }
}

/// The pages below other folders (`admin/index.html`) that load a module of
/// the project: the dev server shows them, a build leaves them out.
pub fn unbuilt_pages(config: &crate::config::PledgeConfig) -> Vec<String> {
    let root = &config.root;
    let skipped: Vec<PathBuf> = [config.out_dir.as_path(), &config.cache.dir]
        .into_iter()
        .map(|dir| root.join(dir))
        .chain([root.join(&config.dev_server.public_dir)])
        .collect();
    let built = pages(config);
    let mut found = Vec::new();
    let mut folders = vec![(root.clone(), 0)];
    while let Some((folder, depth)) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let name = name.to_string_lossy();
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if is_dir {
                if depth < 4
                    && !name.starts_with('.')
                    && name != "node_modules"
                    && !skipped.contains(&path)
                    // A project of its own.
                    && !path.join("package.json").is_file()
                {
                    folders.push((path, depth + 1));
                }
            } else if name.ends_with(".html")
                && path.parent() != Some(root)
                && path.parent() != Some(&root.join("src"))
                && built.iter().all(|p| p.file != path)
                && std::fs::read_to_string(&path).is_ok_and(|html| {
                    module_scripts(&html).iter().any(|src| {
                        let from = match src.strip_prefix('/') {
                            Some(rest) => root.join(rest),
                            None => path.with_file_name(src),
                        };
                        from.is_file()
                    })
                })
            {
                let rel = path.strip_prefix(root).unwrap_or(&path);
                found.push(crate::normalize_path(rel));
            }
        }
    }
    found.sort();
    found
}

fn page_scripts(
    config: &crate::config::PledgeConfig,
    page: &std::path::Path,
) -> Vec<(String, String)> {
    let Ok(html) = std::fs::read_to_string(page) else {
        return Vec::new();
    };
    let root = &config.root;
    let dir = page.parent().unwrap_or(root);
    let mut scripts: Vec<(String, String)> = module_scripts(&html)
        .into_iter()
        .filter_map(|src| {
            let rel = src.trim_start_matches('/');
            if crate::asset_emit::public_file(config, &format!("/{rel}")).is_some() {
                return None;
            }
            let places = if src.starts_with('/') {
                [root.join(rel), dir.join(rel)]
            } else {
                [dir.join(rel), root.join(rel)]
            };
            let file = places
                .iter()
                .map(|p| crate::transform::lexical_normalize(p))
                .find(|p| p.is_file())?;
            let rel = file.strip_prefix(root).ok()?;
            Some((src, crate::normalize_path(rel)))
        })
        .collect();
    // Code written in the page is a module of its own, built like the others.
    // A relative import in it starts at the page.
    let stem = page.file_stem().and_then(|s| s.to_str()).unwrap_or("page");
    for (i, (_, code)) in crate::html_files::inline_modules(&html)
        .into_iter()
        .enumerate()
    {
        let from = crate::normalize_path(dir.strip_prefix(root).unwrap_or(dir));
        let code = crate::import_scan::rewrite(
            &html[code],
            std::path::Path::new("inline.js"),
            crate::module::ModuleKind::JavaScript,
            |import| {
                let s = &import.specifier;
                let relative = s.starts_with("./") || s.starts_with("../");
                let path = std::path::Path::new(&from).join(s);
                let path = crate::normalize_path(&crate::transform::lexical_normalize(&path));
                relative.then(|| format!("/{}", path.trim_start_matches('/')))
            },
        )
        .unwrap_or_default();
        let rel = format!("node_modules/.pledge-cache/pages/{stem}-{i}.js");
        let file = root.join(&rel);
        let same = std::fs::read_to_string(&file).is_ok_and(|old| old == code);
        let written = same
            || file
                .parent()
                .is_some_and(|d| std::fs::create_dir_all(d).is_ok())
                && std::fs::write(&file, code).is_ok();
        if written {
            scripts.push((String::new(), rel));
        } else {
            tracing::warn!("Cannot write {}", crate::display_path(&file));
        }
    }
    scripts
}

/// Make the module scripts of the project's pages entries of the build.
/// Without an `entry` in the config they are the only ones.
pub fn adopt_entries(config: &mut crate::config::PledgeConfig) {
    let exists =
        |config: &crate::config::PledgeConfig, entry: &String| config.root.join(entry).is_file();
    if !config.entry_explicit && !config.entry.iter().any(|e| exists(config, e)) {
        if let Some(entry) = crate::config::PledgeConfig::default_entry(&config.root) {
            config.entry = vec![entry];
        } else if config
            .resolve_app_dir()
            .is_some_and(|d| config.root.join(d).is_dir())
        {
            // The routes under `app/` are the entry.
            config.entry.clear();
        }
    }
    let mut scripts: Vec<String> = Vec::new();
    for (_, script) in pages(config).into_iter().flat_map(|p| p.scripts) {
        if !scripts.contains(&script) {
            scripts.push(script);
        }
    }
    if scripts.is_empty() {
        return;
    }
    if !config.entry_explicit {
        config.entry = scripts;
        return;
    }
    let same = |a: &str, b: &str| {
        crate::normalize_path_str(a).trim_start_matches("./") == b.trim_start_matches("./")
    };
    for script in scripts {
        if !config.entry.iter().any(|e| same(e, &script)) {
            config.entry.push(script);
        }
    }
}

/// `src` of the page's own module scripts, in order (no other origins).
pub fn module_scripts(html: &str) -> Vec<String> {
    extract_script_srcs(html)
        .into_iter()
        .filter(|s| !s.starts_with("//") && !s.contains("://"))
        .map(|s| s.split(['?', '#']).next().unwrap_or_default().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Extract <link rel="stylesheet" href="..."> href paths
fn extract_stylesheet_links(html: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut search_pos = 0;

    while let Some(pos) = html[search_pos..].find("<link") {
        let abs_pos = search_pos + pos;
        let rest = &html[abs_pos..];

        if let Some(end) = rest.find('>') {
            let tag = &rest[..end];

            if tag.contains(r#"rel="stylesheet""#) || tag.contains("rel='stylesheet'") {
                if let Some(href_start) = tag.find(r#"href=""#) {
                    let href_rest = &tag[href_start + 6..];
                    if let Some(href_end) = href_rest.find('"') {
                        links.push(href_rest[..href_end].to_string());
                    }
                } else if let Some(href_start) = tag.find("href='") {
                    let href_rest = &tag[href_start + 6..];
                    if let Some(href_end) = href_rest.find('\'') {
                        links.push(href_rest[..href_end].to_string());
                    }
                }
            }
        }

        search_pos = abs_pos + 1;
    }

    links
}

/// Extract <link rel="modulepreload" href="..."> href paths
fn extract_module_preloads(html: &str) -> Vec<String> {
    let mut preloads = Vec::new();
    let mut search_pos = 0;

    while let Some(pos) = html[search_pos..].find("<link") {
        let abs_pos = search_pos + pos;
        let rest = &html[abs_pos..];

        if let Some(end) = rest.find('>') {
            let tag = &rest[..end];

            if tag.contains("modulepreload")
                && let Some(href_start) = tag.find(r#"href=""#)
            {
                let href_rest = &tag[href_start + 6..];
                if let Some(href_end) = href_rest.find('"') {
                    preloads.push(href_rest[..href_end].to_string());
                }
            }
        }

        search_pos = abs_pos + 1;
    }

    preloads
}

/// Extract <title>...</title>
/// Uses `scraper` so <title> tags with attributes (e.g. <title id="...">)
/// are matched correctly.
fn extract_title(html: &str) -> Option<String> {
    let document = Html::parse_document(html);
    let selector = Selector::parse("title").unwrap();
    document
        .select(&selector)
        .next()
        .map(|el| el.text().collect::<String>().trim().to_string())
}

/// Extract <meta name="..." content="..."> tags
fn extract_meta_tags(html: &str) -> HashMap<String, String> {
    let mut meta = HashMap::new();
    let mut search_pos = 0;

    while let Some(pos) = html[search_pos..].find("<meta") {
        let abs_pos = search_pos + pos;
        let rest = &html[abs_pos..];

        if let Some(end) = rest.find('>') {
            let tag = &rest[..end];

            let name = extract_attr(tag, "name");
            let content = extract_attr(tag, "content");

            if let (Some(n), Some(c)) = (name, content) {
                meta.insert(n, c);
            }
        }

        search_pos = abs_pos + 1;
    }

    meta
}

/// Extract an attribute value from an HTML tag
fn extract_attr(tag: &str, attr: &str) -> Option<String> {
    let pattern = format!(r#"{}=""#, attr);
    if let Some(start) = tag.find(&pattern) {
        let rest = &tag[start + pattern.len()..];
        if let Some(end) = rest.find('"') {
            return Some(rest[..end].to_string());
        }
    }

    let pattern = format!("{}='", attr);
    if let Some(start) = tag.find(&pattern) {
        let rest = &tag[start + pattern.len()..];
        if let Some(end) = rest.find('\'') {
            return Some(rest[..end].to_string());
        }
    }

    None
}

/// Minify HTML for production — removes comments, whitespace, redundant attributes
pub fn minify_html(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut in_comment = false;
    let mut prev_char = '\0';
    let mut chars = html.chars().peekable();

    while let Some(c) = chars.next() {
        if in_comment {
            // Check for end of comment -->
            if c == '-' && chars.peek() == Some(&'-') {
                chars.next();
                if chars.peek() == Some(&'>') {
                    chars.next();
                    in_comment = false;
                }
            }
            continue;
        }

        if c == '<' {
            result.push(c);
            // Check for HTML comment: last emitted char is '<' followed by "!--"
            if result.ends_with('<') && chars.peek() == Some(&'!') {
                // Look ahead for <!--
                let mut lookahead = chars.clone();
                lookahead.next(); // !
                if lookahead.next() == Some('-') && lookahead.next() == Some('-') {
                    // Strip the comment entirely — remove the '<' we just pushed
                    result.pop();
                    chars.next(); // consume !
                    chars.next(); // consume -
                    chars.next(); // consume -
                    in_comment = true;
                    continue;
                }
            }
            in_tag = true;
            continue;
        }

        if c == '>' && in_tag {
            in_tag = false;
            result.push(c);
            prev_char = '>';
            continue;
        }

        if in_tag {
            result.push(c);
            continue;
        }

        // Outside tags: collapse whitespace
        if c.is_whitespace() {
            if prev_char != ' ' && prev_char != '\n' && prev_char != '\t' && prev_char != '\r' {
                result.push(' ');
                prev_char = ' ';
            }
        } else {
            result.push(c);
            prev_char = c;
        }
    }

    // Remove spaces between tags
    result = result.replace("> <", "><");

    // Remove trailing whitespace before </tag>
    result = result.replace("  </", "</");
    result = result.replace(" </", "</");

    result.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_script_srcs() {
        let html = r#"
            <script type="module" src="/src/index.tsx"></script>
            <script src="legacy.js"></script>
            <script type="module" src="/src/app.ts"></script>
        "#;
        let scripts = extract_script_srcs(html);
        assert_eq!(scripts, vec!["/src/index.tsx", "/src/app.ts"]);
    }

    #[test]
    fn a_page_the_build_leaves_out_is_named() {
        let t = tempfile::tempdir().unwrap();
        let page = r#"<script type="module" src="./m.js"></script>"#;
        for (file, text) in [
            ("index.html", page),
            ("about.html", page),
            ("m.js", ""),
            ("admin/index.html", page),
            ("admin/m.js", ""),
            ("docs/plain.html", "<h1>No module</h1>"),
            ("dist/admin/index.html", page),
            ("dist/admin/m.js", ""),
            ("public/x/index.html", page),
            ("public/x/m.js", ""),
            ("examples/one/package.json", "{}"),
            ("examples/one/index.html", page),
            ("examples/one/m.js", ""),
        ] {
            let file = t.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        let config = crate::config::PledgeConfig {
            root: t.path().to_path_buf(),
            out_dir: "dist".into(),
            ..Default::default()
        };
        assert_eq!(unbuilt_pages(&config), ["admin/index.html"]);
        assert_eq!(pages(&config).len(), 2);
    }

    #[test]
    fn test_extract_title() {
        let html = "<html><head><title>My App</title></head></html>";
        assert_eq!(extract_title(html), Some("My App".to_string()));
    }

    #[test]
    fn test_extract_meta_tags() {
        let html = r#"<meta name="viewport" content="width=device-width" />"#;
        let meta = extract_meta_tags(html);
        assert_eq!(
            meta.get("viewport"),
            Some(&"width=device-width".to_string())
        );
    }

    #[test]
    fn goal7_meta_values_are_attr_escaped() {
        // SECURITY-100 goal 7: config/adapter-supplied strings are data —
        // a quote must not break out of the attribute.
        let mut meta = HashMap::new();
        meta.insert("desc".to_string(), "x\" onload=\"alert(1)".to_string());
        let out =
            generate_production_html("<html><head></head><body></body></html>", &[], &[], &meta);
        assert!(!out.contains("\" onload="), "{out}");
        assert!(out.contains("&quot;"), "{out}");
    }

    #[test]
    fn goal7_title_and_entry_escaped() {
        let out = generate_default_html(
            "app\"></script><script>evil()//",
            "x</title><img onerror=1>",
        );
        assert!(!out.contains("</title><img"), "{out}");
        assert!(out.contains("&lt;/title&gt;"), "{out}");
        assert!(out.contains("&quot;"), "{out}");
    }
}

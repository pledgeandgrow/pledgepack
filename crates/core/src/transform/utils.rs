// Source maps and Web Worker import transforms

use std::path::Path;

/// Generate a source map for a transformed file.
/// Uses a simple V3 source map format with the original source content.
/// In "nosources" mode, sourcesContent is omitted for security.
pub(super) fn generate_source_map(
    file_path: &str,
    original_source: &str,
    _generated_code: &str,
) -> String {
    let file_name = Path::new(file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");

    let source_map = serde_json::json!({
        "version": 3,
        "file": file_name.replace(".tsx", ".js").replace(".ts", ".js").replace(".jsx", ".js"),
        "sourceRoot": "",
        "sources": [file_name],
        "sourcesContent": [original_source],
        "mappings": "",
        "names": []
    });

    source_map.to_string()
}

/// Apply source map mode to an Oxc-generated source map JSON string.
/// - "nosources": removes sourcesContent for security
/// - "hidden": returns as-is (no sourceMappingURL comment is added by caller)
pub(super) fn apply_source_map_mode(map_json: &str, mode: &str) -> String {
    if mode == "nosources"
        && let Ok(mut map) = serde_json::from_str::<serde_json::Value>(map_json)
    {
        if let Some(obj) = map.as_object_mut() {
            obj.remove("sourcesContent");
        }
        return map.to_string();
    }
    map_json.to_string()
}

/// Generate a source map with configurable nosources mode
pub(super) fn generate_source_map_mode(
    file_path: &str,
    original_source: &str,
    _generated_code: &str,
    mode: &str,
) -> String {
    let file_name = Path::new(file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");

    let mut map = serde_json::json!({
        "version": 3,
        "file": file_name.replace(".tsx", ".js").replace(".ts", ".js").replace(".jsx", ".js"),
        "sourceRoot": "",
        "sources": [file_name],
        "mappings": "",
        "names": []
    });

    if mode != "nosources" {
        map["sourcesContent"] = serde_json::json!([original_source]);
    }

    map.to_string()
}

/// Transform Web Worker patterns
/// new Worker(new URL('./worker.ts', import.meta.url))
/// → new Worker('/src/worker.js')
/// Also handles SharedWorker and { type: 'module' } options
/// Also handles ?worker and ?sharedworker import suffixes:
///   import MyWorker from './worker.ts?worker'
///   → const MyWorker = () => new Worker('/src/worker.js')
pub(super) fn transform_worker_imports(
    code: &str,
    file_path: &str,
    root: &Path,
    base: &str,
) -> String {
    let mut result = code.to_string();

    let worker_patterns = ["new Worker(new URL(", "new SharedWorker(new URL("];

    for worker_pattern in &worker_patterns {
        let mut from = 0;
        while let Some(found) = result[from..].find(worker_pattern) {
            let start = from + found;
            // `new URL(` starts after the constructor's own `(`.
            let url_start = start + worker_pattern.len() - "new URL(".len();
            let after = &result[start + worker_pattern.len()..];
            // Minified output prints the literal as a template (`...`).
            let Some(quote_char) = after
                .chars()
                .next()
                .filter(|c| matches!(c, '"' | '\'' | '`'))
            else {
                from = start + 1;
                continue;
            };
            let Some(end) = after[1..].find(quote_char) else {
                break;
            };
            let specifier = &after[1..1 + end];
            if quote_char == '`' && specifier.contains("${") {
                from = start + 1;
                continue;
            }
            // `new URL("spec", import.meta.url)` ends at its first `)`
            // (the base has no parentheses); any options argument after it
            // (`{ type: 'module' }`) is kept.
            let rest_at = start + worker_pattern.len() + 1 + end + 1;
            let Some(close) = result[rest_at..].find(')') else {
                break;
            };
            if !result[rest_at..rest_at + close].contains("import.meta.url") {
                from = start + 1;
                continue;
            }
            let clean_spec = specifier
                .trim_end_matches("?worker")
                .trim_end_matches("?sharedworker");
            let url = worker_url(clean_spec, file_path, root, base);
            let replacement = trusted_worker_url(&url);
            result.replace_range(url_start..rest_at + close + 1, &replacement);
            from = url_start + replacement.len();
        }
    }

    for (suffix, constructor) in &[
        ("?worker", "new Worker"),
        ("?sharedworker", "new SharedWorker"),
    ] {
        let mut search_pos = 0;
        while let Some(pos) = result[search_pos..].find("from") {
            let abs_pos = search_pos + pos;
            // Minified code has no space there.
            let import_pattern = match &result[abs_pos + 4..] {
                r if r.starts_with(" \"") => "from \"",
                r if r.starts_with('"') => "from\"",
                _ => {
                    search_pos = abs_pos + 4;
                    continue;
                }
            };
            let after = &result[abs_pos + import_pattern.len()..];
            if let Some(end) = after.find('"') {
                let specifier = &after[..end];
                if specifier.ends_with(suffix) {
                    let clean_spec = specifier.trim_end_matches(suffix);
                    let url = worker_url(clean_spec, file_path, root, base);
                    if let Some(import_start) = result[..abs_pos].rfind("import ") {
                        let import_end = abs_pos + import_pattern.len() + end + 1;
                        let between = &result[import_start + 7..abs_pos];
                        let var_name = between.trim().trim_end_matches("from").trim();
                        if !var_name.is_empty() {
                            let replacement = format!(
                                "const {} = function(o) {{ return {}({}, o); }}",
                                var_name,
                                constructor,
                                trusted_worker_url(&url)
                            );
                            result.replace_range(import_start..import_end, &replacement);
                            search_pos = import_start + replacement.len();
                            continue;
                        }
                    }
                }
            }
            search_pos = abs_pos + 1;
        }
    }

    result
}

/// The worker URL as a Trusted Types `TrustedScriptURL` when the page
/// enforces Trusted Types (`new Worker(url)` is a TT sink, ROADMAP-2 goal
/// 162): a `pledge#worker` policy that accepts only this build-time URL,
/// created at the call site and never exposed. Without Trusted Types the
/// plain string is used.
fn trusted_worker_url(url: &str) -> String {
    format!(
        "(function(u){{var t=globalThis.trustedTypes;return t&&t.createPolicy?t.createPolicy(\"pledge#worker\",{{createScriptURL:function(x){{if(x!==u)throw new TypeError(\"pledge#worker: \"+x);return x}}}}).createScriptURL(u):u}})(\"{url}\")"
    )
}

/// URL under `base` for a worker specifier: resolved relative to the importing
/// file (not blindly stripped of `./`/`../`), rooted at the project root, with
/// TypeScript extensions mapped to `.js`.
fn worker_url(spec: &str, file_path: &str, root: &Path, base: &str) -> String {
    use crate::normalize_path_str;
    let mut segs: Vec<String> = Vec::new();
    if spec.starts_with("./") || spec.starts_with("../") {
        let file = normalize_path_str(file_path);
        let root = normalize_path_str(&root.to_string_lossy());
        let dir_rel = file
            .strip_prefix(root.trim_end_matches('/'))
            .unwrap_or(&file)
            .trim_start_matches('/');
        let dir = Path::new(dir_rel)
            .parent()
            .map(|p| normalize_path_str(&p.to_string_lossy()));
        segs.extend(
            dir.unwrap_or_default()
                .split('/')
                .filter(|s| !s.is_empty())
                .map(String::from),
        );
    }
    for part in spec.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other.to_string()),
        }
    }
    let mut url = segs.join("/");
    for ext in [".tsx", ".ts", ".jsx", ".mts"] {
        if let Some(stem) = url.strip_suffix(ext) {
            url = format!("{stem}.js");
            break;
        }
    }
    format!("{base}{url}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_url_is_resolved_relative_to_importer_and_maps_ts_to_js() {
        let root = Path::new("/proj");
        let code = r#"const w = new Worker(new URL("./worker.ts", import.meta.url));"#;
        let out = transform_worker_imports(code, "/proj/src/app.tsx", root, "/");
        assert!(
            out.starts_with("const w = new Worker((function(u){"),
            "{out}"
        );
        assert!(out.ends_with(r#"})("/src/worker.js"));"#), "{out}");
        let out = transform_worker_imports(code, "/proj/src/app.tsx", root, "/site/");
        assert!(out.ends_with(r#"})("/site/src/worker.js"));"#), "{out}");

        let code = r#"const w = new Worker(new URL("../lib/w.js", import.meta.url));"#;
        let out = transform_worker_imports(code, "/proj/src/app/main.ts", root, "/");
        assert!(out.ends_with(r#"})("/src/lib/w.js"));"#), "{out}");
    }

    #[test]
    fn worker_imports_are_found_in_minified_code() {
        let root = Path::new("/proj");
        for code in [
            r#"import W from "./w.ts?worker";"#,
            r#"import W from"./w.ts?worker";"#,
        ] {
            let out = transform_worker_imports(code, "/proj/src/app.ts", root, "/");
            assert!(out.starts_with("const W = function(o)"), "{out}");
            assert!(out.contains(r#"("/src/w.js")"#), "{out}");
        }
        let code = r#"import a from"./a";export*from"./b";"#;
        assert_eq!(
            transform_worker_imports(code, "/proj/src/app.ts", root, "/"),
            code
        );
    }

    #[test]
    fn worker_options_are_kept_and_the_url_goes_through_a_pinned_tt_policy() {
        let root = Path::new("/proj");
        let code = r#"new Worker(new URL('./job.worker.ts', import.meta.url), { type: "module" }); new SharedWorker(new URL(`./s.ts`,import.meta.url));"#;
        let out = transform_worker_imports(code, "/proj/src/app.ts", root, "/");
        assert!(
            out.contains(r#"})("/src/job.worker.js"), { type: "module" });"#),
            "{out}"
        );
        assert!(
            out.contains(r#"new SharedWorker((function(u){"#)
                && out.contains(r#"})("/src/s.js"));"#),
            "{out}"
        );
        assert!(
            out.contains("pledge#worker") && out.contains("if(x!==u)throw"),
            "{out}"
        );
        assert!(!out.contains("import.meta.url"), "{out}");
        // A `new URL` without `import.meta.url` is not a bundled worker.
        let code = r#"new Worker(new URL("./w.js", location.href));"#;
        assert_eq!(
            transform_worker_imports(code, "/proj/src/app.ts", root, "/"),
            code
        );
    }
}

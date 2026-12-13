// Advanced build features (env builds, post-build hooks, concurrency).
// Web Components compilation, module federation, GraphQL codegen and
// conditional-exports resolution were removed (ROADMAP goal 26): PledgeStack
// used none of them. The "110, 115-120" numbers in the
// section headers below are historical feature IDs from the retired v2
// feature list, kept only as stable anchors; ROADMAP goal 18.

use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;

// ─── 117: Environment-specific builds ─────────────────────────────────

pub fn load_env_file(root: &Path, env_name: &str) -> HashMap<String, String> {
    let env_path = root.join(format!(".env.{}", env_name));
    let mut vars = HashMap::new();
    if let Ok(content) = std::fs::read_to_string(&env_path) {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(eq) = line.find('=') {
                let key = line[..eq].trim().to_string();
                let val = line[eq + 1..]
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string();
                vars.insert(key, val);
            }
        }
    }
    vars
}

pub fn resolve_node_env(env_vars: &HashMap<String, String>, is_production: bool) -> String {
    if let Some(node_env) = env_vars.get("NODE_ENV") {
        return node_env.clone();
    }
    if is_production {
        "production".to_string()
    } else {
        "development".to_string()
    }
}

// ─── 118: Post-build optimization hooks ───────────────────────────────

#[derive(Debug, Clone)]
pub struct PostBuildContext {
    pub out_dir: std::path::PathBuf,
    pub html_path: Option<std::path::PathBuf>,
    pub chunks: Vec<String>,
    pub assets: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PostBuildResult {
    pub html_modified: bool,
    pub sitemap_generated: bool,
    pub meta_tags_added: Vec<String>,
    pub warnings: Vec<String>,
}

pub fn run_post_build_hooks(ctx: &PostBuildContext) -> Result<PostBuildResult> {
    let mut result = PostBuildResult::default();
    if let Some(ref html_path) = ctx.html_path
        && html_path.exists()
    {
        let sitemap = generate_sitemap(&ctx.out_dir, &ctx.chunks);
        std::fs::write(ctx.out_dir.join("sitemap.xml"), &sitemap)?;
        result.sitemap_generated = true;
        let html = std::fs::read_to_string(html_path)?;
        let (modified_html, added_tags) = inject_meta_tags(&html);
        if !added_tags.is_empty() {
            std::fs::write(html_path, &modified_html)?;
            result.html_modified = true;
            result.meta_tags_added = added_tags;
        }
    }
    Ok(result)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn generate_sitemap(_out_dir: &Path, chunks: &[String]) -> String {
    let mut urls = vec![
        "  <url><loc>/</loc><changefreq>daily</changefreq><priority>1.0</priority></url>"
            .to_string(),
    ];
    for chunk in chunks {
        if chunk.ends_with(".html") {
            let path = chunk.trim_end_matches(".html");
            if !path.is_empty() {
                // SECURITY-100 #67: file names are XML-escaped into <loc>.
                urls.push(format!("  <url><loc>/{}</loc><changefreq>weekly</changefreq><priority>0.8</priority></url>", xml_escape(path)));
            }
        }
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n{}\n</urlset>",
        urls.join("\n")
    )
}

fn inject_meta_tags(html: &str) -> (String, Vec<String>) {
    let mut tags = Vec::new();
    let mut result = html.to_string();
    if !result.contains("name=\"viewport\"") {
        tags.push(
            r#"<meta name="viewport" content="width=device-width, initial-scale=1.0" />"#
                .to_string(),
        );
    }
    if !result.contains("charset=") {
        tags.push(r#"<meta charset="UTF-8" />"#.to_string());
    }
    if !tags.is_empty() {
        // ROADMAP goal 1: never write before <!doctype>; synthesize <head>.
        result = crate::html_doc::inject_head_end(&result, &tags.join("\n"));
    }
    (result, tags)
}

// ─── 120: Build concurrency control ───────────────────────────────────

pub fn determine_parallelism(configured: Option<usize>) -> usize {
    if let Some(n) = configured
        && n > 0
    {
        return n;
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    cores.min(16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_env() {
        let d = std::env::temp_dir();
        let p = d.join(".env.test_pledge");
        std::fs::write(&p, "NODE_ENV=staging\nAPI_URL=https://stg.example.com\n").unwrap();
        let v = load_env_file(&d, "test_pledge");
        assert_eq!(v.get("NODE_ENV"), Some(&"staging".to_string()));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn test_resolve_node_env() {
        let v = HashMap::new();
        assert_eq!(resolve_node_env(&v, true), "production");
        assert_eq!(resolve_node_env(&v, false), "development");
        let mut v2 = HashMap::new();
        v2.insert("NODE_ENV".to_string(), "staging".to_string());
        assert_eq!(resolve_node_env(&v2, true), "staging");
    }

    #[test]
    fn test_determine_parallelism() {
        assert_eq!(determine_parallelism(Some(8)), 8);
        assert_eq!(
            determine_parallelism(Some(0)),
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(16)
        );
        let auto = determine_parallelism(None);
        assert!(auto > 0 && auto <= 16);
    }

    #[test]
    fn test_sitemap_generation() {
        let ctx = PostBuildContext {
            out_dir: std::env::temp_dir(),
            html_path: None,
            chunks: vec!["index.html".to_string(), "about.html".to_string()],
            assets: vec![],
        };
        let sitemap = generate_sitemap(&ctx.out_dir, &ctx.chunks);
        assert!(sitemap.contains("<urlset"));
        assert!(sitemap.contains("<loc>/</loc>"));
    }

    /// SECURITY-100 #67 / ROADMAP goal 74: hostile page names cannot break
    /// out of `<loc>`.
    #[test]
    fn sitemap_escapes_hostile_page_names() {
        let xml = generate_sitemap(Path::new("."), &["a</loc><evil>&\"'.html".to_string()]);
        assert!(
            xml.contains("<loc>/a&lt;/loc&gt;&lt;evil&gt;&amp;&quot;&apos;</loc>"),
            "{xml}"
        );
        assert_eq!(xml.matches("<loc>").count(), xml.matches("</loc>").count());
    }
}

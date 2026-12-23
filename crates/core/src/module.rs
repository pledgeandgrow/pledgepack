use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Unique identifier for a module in the graph
pub type ModuleId = u32;

/// Type of a resolved module
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModuleKind {
    JavaScript,
    TypeScript,
    Jsx,
    Tsx,
    Css,
    Json,
    Asset,
    Wasm,
    Vue,
    Svelte,
    Astro,
    Worker,
    SharedWorker,
    Mdx,
    Graphql,
    Yaml,
    Csv,
    Tsv,
    Sass,
    Toml,
    Shader,
    Unknown,
}

impl ModuleKind {
    pub fn from_extension(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            ".tsx" => Self::Tsx,
            ".ts" => Self::TypeScript,
            ".jsx" => Self::Jsx,
            ".mts" | ".cts" => Self::TypeScript,
            ".js" | ".mjs" | ".cjs" => Self::JavaScript,
            ".css" => Self::Css,
            ".json" => Self::Json,
            ".wasm" => Self::Wasm,
            ".vue" => Self::Vue,
            ".svelte" => Self::Svelte,
            ".astro" => Self::Astro,
            ".worker.js" | ".worker.ts" => Self::Worker,
            // `.wc.tsx` Web Component compilation was removed (ROADMAP goal
            // 26): these are ordinary TSX/JSX modules now.
            ".wc.tsx" => Self::Tsx,
            ".wc.jsx" => Self::Jsx,
            ".mdx" => Self::Mdx,
            ".graphql" | ".gql" => Self::Graphql,
            ".yaml" | ".yml" => Self::Yaml,
            ".csv" => Self::Csv,
            ".tsv" => Self::Tsv,
            ".scss" | ".sass" => Self::Sass,
            ".toml" => Self::Toml,
            ".glsl" | ".frag" | ".vert" | ".comp" | ".wgsl" => Self::Shader,
            ".png" | ".jpg" | ".jpeg" | ".gif" | ".svg" | ".webp" | ".ico" | ".woff" | ".woff2"
            | ".ttf" | ".otf" | ".eot" | ".mp4" | ".webm" | ".mp3" | ".wav" | ".pdf" | ".avif"
            | ".apng" | ".bmp" | ".jfif" | ".cur" | ".ogg" | ".oga" | ".ogv" | ".opus"
            | ".flac" | ".aac" | ".m4a" | ".mov" | ".txt" | ".webmanifest" | ".vtt" | ".html"
            | ".htm" | ".xml" | ".zip" | ".bin" | ".glb" | ".gltf" | ".hdr" | ".obj" | ".mtl"
            | ".md" => Self::Asset,
            _ => Self::Unknown,
        }
    }

    /// Classify a file by its full name. Unlike [`from_extension`](Self::from_extension)
    /// (which only ever sees the last extension, so the compound `.worker.js` /
    /// `.worker.ts` arms can never match there), this recognises
    /// `*.worker.js` / `*.worker.ts` files as [`ModuleKind::Worker`].
    pub fn from_path(path: &std::path::Path) -> Self {
        // `x.svg?raw`, `x.css?url`: a value about the file, whatever it is.
        // `x.css?inline` is still compiled as CSS.
        if let Some((file, query)) = split_query(path) {
            let kind = Self::from_path(&file);
            return if query == "inline" && matches!(kind, Self::Css | Self::Sass) {
                kind
            } else {
                Self::Asset
            };
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if name.ends_with(".worker.js") || name.ends_with(".worker.ts") {
            return Self::Worker;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        Self::from_extension(&ext)
    }

    pub fn is_typescript(&self) -> bool {
        matches!(self, Self::TypeScript | Self::Tsx)
    }

    pub fn is_jsx(&self) -> bool {
        matches!(self, Self::Jsx | Self::Tsx)
    }
}

/// The file and the query of a module path such as `logo.svg?raw`. Only the
/// queries that ask for a value about a file count, so a file whose own name
/// has a `?` stays a file.
pub fn split_query(path: &std::path::Path) -> Option<(std::path::PathBuf, String)> {
    let name = path.file_name()?.to_str()?;
    let (file, query) = name.rsplit_once('?')?;
    let known = matches!(query, "raw" | "url" | "inline" | "no-inline" | "sprite");
    (known && !file.is_empty()).then(|| (path.with_file_name(file), query.to_string()))
}

/// The file on disk behind a module path: the path without such a query.
pub fn file_of(path: &std::path::Path) -> std::borrow::Cow<'_, std::path::Path> {
    match split_query(path) {
        Some((file, _)) => std::borrow::Cow::Owned(file),
        None => std::borrow::Cow::Borrowed(path),
    }
}

/// A fully resolved module — ready to be parsed and transformed
#[derive(Debug, Clone)]
pub struct ResolvedModule {
    pub id: ModuleId,
    pub path: PathBuf,
    pub kind: ModuleKind,
    /// Raw source content (read from filesystem)
    pub source: Vec<u8>,
    /// Content hash for cache invalidation
    pub content_hash: u64,
}

impl ResolvedModule {
    pub fn extension(&self) -> String {
        self.path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_path_recognises_worker_files() {
        use std::path::Path;
        assert_eq!(
            ModuleKind::from_path(Path::new("src/a.worker.ts")),
            ModuleKind::Worker
        );
        assert_eq!(
            ModuleKind::from_path(Path::new("src/A.Worker.JS")),
            ModuleKind::Worker
        );
        assert_eq!(
            ModuleKind::from_path(Path::new("src/a.ts")),
            ModuleKind::TypeScript
        );
        assert_eq!(
            ModuleKind::from_path(Path::new("src/workerish.js")),
            ModuleKind::JavaScript
        );
        // The old extension-only lookup can never see a compound extension.
        assert_eq!(ModuleKind::from_extension(".ts"), ModuleKind::TypeScript);
    }

    #[test]
    fn a_query_asks_for_a_value_about_the_file() {
        use std::path::Path;
        let kind = |p: &str| ModuleKind::from_path(Path::new(p));
        assert_eq!(kind("a/x.ts?raw"), ModuleKind::Asset);
        assert_eq!(kind("a/x.css?url"), ModuleKind::Asset);
        assert_eq!(kind("a/x.css?inline"), ModuleKind::Css);
        assert_eq!(&*file_of(Path::new("a/x.ts?raw")), Path::new("a/x.ts"));
        assert_eq!(&*file_of(Path::new("a/x?y.ts")), Path::new("a/x?y.ts"));
    }

    #[test]
    fn from_extension_is_case_insensitive() {
        assert_eq!(ModuleKind::from_extension(".PNG"), ModuleKind::Asset);
        assert_eq!(ModuleKind::from_extension(".TSX"), ModuleKind::Tsx);
        assert_eq!(ModuleKind::from_extension(".Css"), ModuleKind::Css);
    }
}

//! Files a build copies next to its chunks: imported images, fonts, media,
//! WebAssembly, and what stylesheets and pages point at.

use anyhow::Result;
use std::path::{Path, PathBuf};

/// Where a build puts the files its modules and stylesheets name.
#[derive(Debug, Clone)]
pub(crate) enum Assets {
    /// Next to the chunk, as `new URL("./x", import.meta.url)` (CONTRACT-V3
    /// client chunks are ES modules).
    BesideChunk(PathBuf),
    /// In `<out>/assets/`, named by address: chunks loaded by a classic
    /// `<script>` have no `import.meta`.
    Folder {
        dir: PathBuf,
        /// Address of the folder, ending in `/`.
        url: String,
    },
    /// In the file itself, as `data:` URLs (single-file output).
    Inline,
    /// Leave every address as compiled (server chunks).
    Keep,
}

impl Assets {
    /// Write `path`'s file and return its name, or the `data:` URL.
    fn place(&self, path: &Path, bytes: &[u8], out: &mut Vec<String>) -> Result<String> {
        let dir = match self {
            Assets::BesideChunk(dir) | Assets::Folder { dir, .. } => dir,
            Assets::Keep => return Ok(crate::normalize_path(path)),
            Assets::Inline => {
                use base64::Engine as _;
                return Ok(format!(
                    "data:{};base64,{}",
                    crate::mime::guess(&path.to_string_lossy()),
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                ));
            }
        };
        let name = hashed_name(path, bytes);
        let target = dir.join(&name);
        if !target.exists() {
            std::fs::create_dir_all(dir)?;
            // Chunks render in parallel: a file another one writes at the
            // same time has the same bytes, so only a missing file counts.
            if let Err(e) = std::fs::write(&target, bytes)
                && !target.exists()
            {
                return Err(e.into());
            }
        }
        if !out.contains(&name) {
            out.push(name.clone());
        }
        Ok(name)
    }

    /// JavaScript for the address of `path`; `None` when it is not a file.
    pub(crate) fn js_url(&self, path: &Path, out: &mut Vec<String>) -> Result<Option<String>> {
        match std::fs::read(path) {
            Ok(bytes) => self.js_bytes(path, &bytes, out).map(Some),
            Err(_) => Ok(None),
        }
    }

    /// [`js_url`](Self::js_url) for content that replaces the file's own.
    pub(crate) fn js_bytes(
        &self,
        path: &Path,
        bytes: &[u8],
        out: &mut Vec<String>,
    ) -> Result<String> {
        let placed = self.place(path, bytes, out)?;
        Ok(match self {
            Assets::BesideChunk(_) => format!(
                "new URL({},import.meta.url).href",
                crate::bundle::js_str_pub(&format!("./{placed}"))
            ),
            Assets::Folder { url, .. } => crate::bundle::js_str_pub(&format!("{url}{placed}")),
            Assets::Inline | Assets::Keep => crate::bundle::js_str_pub(&placed),
        })
    }

    /// The same place, for a stylesheet that itself goes there.
    pub(crate) fn beside_assets(&self) -> Assets {
        match self {
            Assets::Folder { dir, .. } => Assets::BesideChunk(dir.clone()),
            other => other.clone(),
        }
    }

    /// The address of a placed file as a stylesheet of the build writes it.
    fn css_url(&self, placed: &str) -> String {
        match self {
            Assets::BesideChunk(_) => format!("./{placed}"),
            Assets::Folder { .. } => format!("./assets/{placed}"),
            Assets::Inline | Assets::Keep => placed.to_string(),
        }
    }

    /// `css` (of the file `css_path`) with its `url(…)`s pointing at copies
    /// in the output. A `?query`/`#hash` suffix is kept; URLs, `data:` and
    /// fragments are left alone, and so is a missing file, with a warning.
    pub(crate) fn rewrite_css(
        &self,
        css: &str,
        css_path: &Path,
        config: &crate::config::PledgeConfig,
        resolve: &dyn Fn(&str, &Path) -> Option<PathBuf>,
        out: &mut Vec<String>,
    ) -> Result<String> {
        if matches!(self, Assets::Keep) {
            return Ok(css.to_string());
        }
        let base = css_path.parent().unwrap_or(Path::new("."));
        let mut failed: Option<anyhow::Error> = None;
        let new = crate::css_urls::rewrite(css, |target| {
            let (file, suffix) = crate::css_urls::split_suffix(target);
            let found = if crate::css_urls::is_relative(target) {
                // `a%20b.png` is `a b.png`.
                let decoded = base.join(crate::html_files::decode_percent(file));
                let places = [base.join(file), decoded];
                places.into_iter().find(|f| f.is_file()).or_else(|| {
                    tracing::warn!(
                        "{}: url({target}) names a file that does not exist",
                        crate::diagnostics::display_file(&css_path.to_string_lossy(), &config.root)
                    );
                    None
                })
            } else if let Some(rest) = target.strip_prefix('/') {
                // A file of `public/` under a site that is not at the root.
                let base_path = config.base_path();
                return (base_path != "/"
                    && !rest.starts_with('/')
                    && !target.starts_with(&base_path)
                    && public_file(config, file).is_some())
                .then(|| config.asset_url(rest));
            } else {
                let spec = file.strip_prefix('~').unwrap_or(file);
                (crate::import_scan::is_bare(spec) && !target.contains(':'))
                    .then(|| resolve(spec, css_path))
                    .flatten()
            }?;
            if !is_shippable(&found, &config.root) {
                return None;
            }
            let placed = std::fs::read(&found)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| self.place(&found, &bytes, out));
            match placed {
                Ok(p) => Some(format!("{}{suffix}", self.css_url(&p))),
                Err(e) => {
                    failed.get_or_insert(e);
                    None
                }
            }
        });
        match failed {
            Some(e) => Err(e),
            None => Ok(new),
        }
    }
}

/// `<stem>.<hash8>.<ext>`: the content hash lets the file be cached forever.
pub(crate) fn hashed_name(path: &Path, bytes: &[u8]) -> String {
    let stem: String = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    let stem = if stem.is_empty() { "asset" } else { &stem };
    let ext: String = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let hash = &blake3::hash(bytes).to_hex()[..8];
    if ext.is_empty() {
        format!("{stem}.{hash}")
    } else {
        format!("{stem}.{hash}.{ext}")
    }
}

/// A file a stylesheet, a page or an import may make public. From a
/// `node_modules` tree (pnpm's `.pnpm` store included), any file whose name
/// does not start with `.`; otherwise only a file of the project, of its
/// workspace or of a package linked into its `node_modules`, that is not a
/// dotfile or in a dot-directory. So a dependency's `url(../../../.env)` or
/// `url(../../../../.ssh/id_rsa)` is never shipped.
pub fn is_publishable(target: &Path, root: &Path) -> bool {
    let Ok(real) = target.canonicalize() else {
        return false;
    };
    let hidden = |p: &Path| {
        p.components().any(|c| {
            matches!(c, std::path::Component::Normal(n) if n.to_string_lossy().starts_with('.'))
        })
    };
    if real.file_name().is_none_or(|n| hidden(Path::new(n))) {
        return false;
    }
    if real.components().any(|c| c.as_os_str() == "node_modules") {
        return true;
    }
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    match real.strip_prefix(&root) {
        Ok(rel) => !hidden(rel),
        Err(_) => {
            crate::ecosystem::within_workspace(&real, &root)
                || linked_packages(&root.join("node_modules"))
                    .iter()
                    .any(|p| real.strip_prefix(p).is_ok_and(|rel| !hidden(rel)))
        }
    }
}

/// Where the links in a `node_modules` folder lead (`npm link`, `file:`).
fn linked_packages(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_symlink()) {
            found.extend(path.canonicalize());
        } else if entry.file_name().to_string_lossy().starts_with('@') {
            found.extend(linked_packages(&path));
        }
    }
    found
}

/// [`is_publishable`], with a warning when it is not.
pub(crate) fn is_shippable(target: &Path, root: &Path) -> bool {
    let ok = is_publishable(target, root);
    if !ok {
        tracing::warn!(
            "not copying {}: outside the project or a hidden file",
            crate::display_path(target)
        );
    }
    ok
}

/// The project's folder of files served as they are.
pub(crate) fn public_dir(config: &crate::config::PledgeConfig) -> Option<PathBuf> {
    let name = config.dev_server.public_dir.trim();
    if name.is_empty() {
        return None;
    }
    let root = config.root.canonicalize().ok()?;
    let dir = config.root.join(name).canonicalize().ok()?;
    // Never the project itself: that would publish its sources.
    (dir.is_dir() && dir != root && dir.starts_with(&root)).then_some(dir)
}

/// The `public/` file served at `url` (`/logo.png`).
pub(crate) fn public_file(config: &crate::config::PledgeConfig, url: &str) -> Option<PathBuf> {
    let rel = url.trim_start_matches('/');
    if rel.is_empty() || rel.split('/').any(|s| s == "..") {
        return None;
    }
    let file = public_dir(config)?.join(rel);
    file.is_file().then_some(file)
}

/// Copy `public/` into the output, as the dev server serves it. Files that
/// hold settings or secrets (`.env`, `.git`, `.DS_Store`: every hidden name
/// but `.well-known`) stay behind, and so do links that leave the project.
pub(crate) fn copy_public_dir(
    config: &crate::config::PledgeConfig,
    out_dir: &Path,
) -> Result<usize> {
    let Some(dir) = public_dir(config) else {
        return Ok(0);
    };
    let out = out_dir.canonicalize()?;
    if out.starts_with(&dir) || dir.starts_with(&out) {
        return Ok(0);
    }
    let root = config.root.canonicalize()?;
    let mut copied = 0;
    let mut stack = vec![(dir, out)];
    while let Some((from, to)) = stack.pop() {
        for entry in std::fs::read_dir(&from)?.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') && name != ".well-known" {
                continue;
            }
            let Ok(real) = entry.path().canonicalize() else {
                continue;
            };
            if !real.starts_with(&root) {
                tracing::warn!(
                    "not copying {}: it links outside the project",
                    crate::display_path(&entry.path())
                );
                continue;
            }
            let target = to.join(&name);
            if real.is_dir() {
                // A link to a folder above would never end.
                if from.starts_with(&real) {
                    continue;
                }
                std::fs::create_dir_all(&target)?;
                stack.push((real, target));
            } else {
                std::fs::copy(&real, &target)?;
                copied += 1;
            }
        }
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashed_names_are_safe_and_follow_the_content() {
        let a = hashed_name(Path::new("a/My photo (1).PNG"), b"x");
        assert!(a.starts_with("My-photo--1-.") && a.ends_with(".png"), "{a}");
        assert_ne!(a, hashed_name(Path::new("a/My photo (1).PNG"), b"y"));
        assert!(hashed_name(Path::new("LICENSE"), b"x").starts_with("LICENSE."));
    }

    #[test]
    fn public_files_are_copied_without_the_hidden_ones() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        for f in [
            "public/robots.txt",
            "public/img/a.png",
            "public/.well-known/security.txt",
            "public/.env",
            "public/.git/config",
        ] {
            let f = root.join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "x").unwrap();
        }
        let out = root.join("dist");
        std::fs::create_dir_all(&out).unwrap();
        let mut config = crate::config::PledgeConfig {
            root: root.to_path_buf(),
            ..Default::default()
        };
        assert_eq!(copy_public_dir(&config, &out).unwrap(), 3);
        assert!(out.join("robots.txt").is_file());
        assert!(out.join("img/a.png").is_file());
        assert!(out.join(".well-known/security.txt").is_file());
        assert!(!out.join(".env").exists() && !out.join(".git").exists());
        assert!(public_file(&config, "/robots.txt").is_some());
        assert!(public_file(&config, "/../dist/robots.txt").is_none());
        // `publicDir: "."` must not publish the project.
        config.dev_server.public_dir = ".".into();
        assert_eq!(copy_public_dir(&config, &out).unwrap(), 0);
    }
}

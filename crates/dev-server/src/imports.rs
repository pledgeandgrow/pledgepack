//! Where a served module's imports point: the address of each specifier.
//!
//! One resolver answers for the dev server and the production build
//! ([`pledgepack_core::engine::module_resolver`]): aliases, tsconfig `paths`,
//! extensions, `index` files, workspace packages and package.json maps mean
//! the same in both. Packages are pre-bundled when the server starts, or on
//! the first import the start-up scan did not see.

use pledgepack_core::dep_bundler::{DepBundler, project_file_url};
use pledgepack_core::import_scan::{self, ImportKind, ImportRef};
use pledgepack_core::{ModuleKind, PledgeConfig};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

/// A module after its imports were given addresses.
#[derive(Debug, Default)]
pub struct Rewritten {
    pub code: String,
    /// Every specifier of the new code.
    pub imports: Vec<String>,
    /// Imports of the project's own code that name nothing.
    pub missing: Vec<ImportRef>,
}

pub struct Imports {
    config: PledgeConfig,
    /// The project's real path.
    root: PathBuf,
    resolver: pledgepack_resolver::Resolver,
    bundler: Mutex<DepBundler>,
    /// Specifier → address, as project files import it.
    deps: RwLock<BTreeMap<String, String>>,
    /// Files a served module imports. A file outside the project root (a
    /// workspace package) or of a data format is servable only through this.
    imported: RwLock<HashSet<PathBuf>>,
}

impl Rewritten {
    /// Replace specifiers: a plugin gave them an address.
    pub fn apply(&mut self, urls: &HashMap<String, String>) {
        let get = |spec: &str| urls.get(spec).cloned();
        if let Some(code) =
            import_scan::rewrite(&self.code, Path::new("m.js"), ModuleKind::JavaScript, |i| {
                get(&i.specifier)
            })
        {
            self.code = code;
        }
        for i in &mut self.imports {
            if let Some(url) = get(i) {
                *i = url;
            }
        }
    }
}

/// The browser loads these as they are.
fn is_url(specifier: &str) -> bool {
    specifier.starts_with('/')
        || ["http:", "https:", "data:", "blob:"]
            .iter()
            .any(|s| specifier.starts_with(s))
}

/// Queries that ask for something other than the module itself.
const QUERY_FLAGS: &[&str] = &["raw", "url", "inline", "no-inline", "sprite"];

/// Whether `query` has `flag` (`?raw`, `?import&raw`, `?raw=`).
pub fn has_flag(query: Option<&str>, flag: &str) -> bool {
    query.is_some_and(|q| {
        q.split('&')
            .any(|kv| kv.split('=').next().unwrap_or(kv) == flag)
    })
}

impl Imports {
    pub fn new(config: &PledgeConfig) -> Self {
        let imports = Self {
            config: config.clone(),
            root: config
                .root
                .canonicalize()
                .unwrap_or_else(|_| config.root.clone()),
            resolver: pledgepack_core::engine::module_resolver(config),
            bundler: Mutex::new(DepBundler::new()),
            deps: Default::default(),
            imported: Default::default(),
        };
        imports.pre_bundle();
        imports
    }

    /// Pre-bundle what the project imports, all under
    /// `node_modules/.pledge-deps/`. Failures are not fatal: the import
    /// itself reports them.
    fn pre_bundle(&self) {
        if !self.config.root.join("node_modules").is_dir() {
            return;
        }
        let Ok(mut bundler) = self.bundler.lock() else {
            return;
        };
        match bundler.pre_bundle(&self.config) {
            Ok(found) => {
                if !found.is_empty() {
                    tracing::info!("Pre-bundled {} dependencies into .pledge-deps", found.len());
                }
                // An ES package is served from its own files.
                for dep in &found {
                    self.remember(&dep.source_path);
                }
                if let Ok(mut deps) = self.deps.write() {
                    deps.extend(found.into_iter().map(|d| (d.specifier, d.url)));
                }
            }
            Err(e) => tracing::warn!("Dependency pre-bundling failed: {e}"),
        }
    }

    /// Pre-bundled specifiers and their addresses.
    pub fn deps(&self) -> BTreeMap<String, String> {
        self.deps.read().map(|d| d.clone()).unwrap_or_default()
    }

    /// The address of a package import, pre-bundling it when needed.
    pub fn package_url(&self, specifier: &str, importer: &Path) -> Option<String> {
        let own = !in_node_modules(importer);
        if own && let Some(url) = self.deps.read().ok()?.get(specifier) {
            return Some(url.clone());
        }
        let mut bundler = self.bundler.lock().ok()?;
        let dep = bundler
            .dependency(specifier, importer, &self.config, &self.resolver)
            .map_err(|e| tracing::debug!("{specifier}: {e}"))
            .ok()?;
        drop(bundler);
        // Files a re-export shim (or the import itself) points at.
        self.remember(&dep.source_path);
        if own {
            tracing::info!("Pre-bundled {specifier} on first import");
            if let Ok(mut deps) = self.deps.write() {
                deps.insert(specifier.to_string(), dep.url.clone());
            }
        }
        Some(dep.url)
    }

    /// A CommonJS file served at `/<path>` as an ES module: bundled with
    /// what it requires, over the registry the pre-bundles share.
    pub fn bundle_commonjs(&self, path: &str, file: &Path) -> Option<String> {
        let nm = self.config.root.join("node_modules");
        let nm = nm.canonicalize().unwrap_or(nm);
        DepBundler::bundle_cjs(path, file, &nm, &self.resolver)
            .map_err(|e| tracing::warn!("{path}: {e:#}"))
            .ok()
    }

    /// The address of a plugin's module: a real file has its own, anything
    /// else goes through `/@id/`. A NUL cannot be in a URL; it is written
    /// `__x00__`, as in Vite.
    pub fn id_url(&self, id: &str) -> String {
        let file = Path::new(id);
        if file.is_absolute() && file.is_file() {
            let file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
            self.remember(&file);
            return self.file_url(&file);
        }
        let mut url = String::from("/@id/");
        for b in id.replace('\0', "__x00__").bytes() {
            match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => url.push(b as char),
                b'/' | b':' | b'.' | b'-' | b'_' | b'@' | b'~' | b'$' => url.push(b as char),
                _ => url.push_str(&format!("%{b:02X}")),
            }
        }
        url
    }

    /// The CSS with its `url(…)`s absolute: in a `<style>` a relative one
    /// means relative to the page, not to the stylesheet.
    pub fn absolute_css_urls(&self, css: &str, file: &Path) -> String {
        let dir = file.parent().unwrap_or(file);
        pledgepack_core::css_urls::rewrite(css, |target| {
            let (path, suffix) = pledgepack_core::css_urls::split_suffix(target);
            let found = if pledgepack_core::css_urls::is_relative(target) {
                let decoded = pledgepack_core::decode_percent(path);
                let file = dir.join(path).canonicalize();
                file.or_else(|_| dir.join(decoded).canonicalize()).ok()?
            } else {
                // `~pkg/font.woff2`, `@/logo.svg`.
                let spec = path.strip_prefix('~').filter(|p| !p.starts_with('/'));
                let spec = spec.unwrap_or(path);
                if !import_scan::is_bare(spec) {
                    return None;
                }
                self.resolver.resolve_fresh(spec, file).ok()?
            };
            found.is_file().then(|| {
                self.remember(&found);
                format!("{}{suffix}", self.file_url(&found))
            })
        })
    }

    /// Paths of the files a stylesheet `@import`s, loads with Sass or composes
    /// from, nested ones included.
    pub fn css_imports(&self, css: &str, file: &Path) -> Vec<String> {
        let file = file.to_string_lossy();
        let read = pledgepack_core::transform::stylesheet_inputs(css, &file, &self.config);
        read.iter()
            .map(|f| self.file_url(f).trim_start_matches('/').to_string())
            .collect()
    }

    /// Let the browser ask for `file`. A path in a stylesheet or a package
    /// must not open the rest of the disk: outside the project the rule is
    /// that of the build's output.
    fn remember(&self, file: &Path) {
        if self.is_imported(file) {
            return;
        }
        if !file.starts_with(&self.root)
            && !pledgepack_core::is_publishable(file, &self.root)
            && !crate::fs_guard::allowed_roots(&self.root)
                .iter()
                .any(|r| file.starts_with(r))
        {
            tracing::warn!(
                "{} is outside the project and its workspace, so it is not served. {} can list more folders.",
                pledgepack_core::display_path(file),
                crate::fs_guard::FS_ALLOW_ENV
            );
            return;
        }
        if let Ok(mut seen) = self.imported.write()
            && seen.len() < 200_000
        {
            seen.insert(file.to_path_buf());
        }
    }

    /// Whether a served module imports `file` (a canonical path).
    pub fn is_imported(&self, file: &Path) -> bool {
        self.imported.read().is_ok_and(|s| s.contains(file))
    }

    /// The address of a file on disk.
    fn file_url(&self, file: &Path) -> String {
        if let Some(url) = project_file_url(file, &self.config.root) {
            return url;
        }
        let nm = self.config.root.join("node_modules");
        let nm = nm.canonicalize().unwrap_or(nm);
        match file.strip_prefix(&nm) {
            Ok(rel) => format!("/node_modules/{}", pledgepack_core::normalize_path(rel)),
            Err(_) => format!(
                "/@fs/{}",
                pledgepack_core::normalize_path(file).trim_start_matches('/')
            ),
        }
    }

    /// The address of `specifier` as written in `importer` (its file on
    /// disk). `None`: leave it as it is (a URL, or nothing was found).
    fn address(&self, specifier: &str, importer: &Path) -> Option<String> {
        let (path, query) = match specifier.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (specifier, None),
        };
        let bare = import_scan::is_bare(path);
        let relative = path.starts_with('.');
        if !bare && !relative {
            // `/src/x`: already an address, unless it needs an extension.
            if !path.starts_with('/') || path.starts_with("//") {
                return None;
            }
            let file = self.resolver.resolve_fresh(path, importer).ok()?;
            let url = project_file_url(&file, &self.config.root)?;
            self.remember(&file);
            return Some(with_query(&url, query, &file));
        }
        if bare {
            // `pkg/style.css?url` asks for the file, not for a bundle.
            let file = self.resolver.resolve_fresh(path, importer).ok();
            let wants_file = QUERY_FLAGS.iter().any(|f| has_flag(query, f));
            if let Some(file) = &file
                && (wants_file || !import_scan::is_script(ModuleKind::from_path(file)))
                && !pledgepack_resolver::is_browser_disabled_module(file)
            {
                self.remember(file);
                return Some(with_query(&self.file_url(file), query, file));
            }
            let url = self.package_url(path, importer)?;
            return Some(match query {
                Some(q) => format!("{url}?{q}"),
                None => url,
            });
        }
        let file = self.resolver.resolve_fresh(path, importer).ok()?;
        if pledgepack_resolver::is_browser_disabled_module(&file) {
            // package.json `browser: { "./node.js": false }`: empty module.
            return Some("data:text/javascript,".to_string());
        }
        self.remember(&file);
        // Keep the relative spelling when only the extension or `/index.ts`
        // was missing; `./x.js` written for `x.ts` gets the real name, so
        // the file is one module however it is imported. Across the
        // project's edge (`../../ui/x` from `/src/a.ts`) the browser would
        // stop at `/`, so that needs the full address.
        let inside = |f: &Path| project_file_url(f, &self.config.root).is_some();
        if inside(&file) != inside(importer) {
            return Some(with_query(&self.file_url(&file), query, &file));
        }
        let found = pledgepack_core::normalize_path(&file);
        let url = [
            "", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".mts", ".cjs", ".json", ".css",
        ]
        .iter()
        .map(|ext| format!("{path}{ext}"))
        .chain(
            ["ts", "tsx", "js", "jsx", "mjs"]
                .iter()
                .map(|ext| format!("{}/index.{ext}", path.trim_end_matches('/'))),
        )
        .find(|spelled| {
            let tail = spelled.trim_start_matches(['.', '/']);
            !tail.is_empty()
                && (found.ends_with(&format!("/{tail}")))
                && importer
                    .parent()
                    .is_some_and(|dir| same_file(&dir.join(spelled), &file))
        })
        .unwrap_or_else(|| self.file_url(&file));
        Some(with_query(&url, query, &file))
    }

    /// Give every import of `code` (served as `url_path`, stored in
    /// `file`) an address the browser can load.
    pub fn rewrite(&self, code: &str, file: &Path) -> Rewritten {
        let own = !in_node_modules(file);
        let mut imports = Vec::new();
        let mut missing = Vec::new();
        let new = import_scan::rewrite(code, Path::new("m.js"), ModuleKind::JavaScript, |i| {
            // `new Worker(new URL("x", …))` is a URL already.
            if i.kind == ImportKind::Worker || i.kind == ImportKind::Require {
                return None;
            }
            let new = self.address(&i.specifier, file);
            imports.push(new.clone().unwrap_or_else(|| i.specifier.clone()));
            if new.is_none() && own && !is_url(&i.specifier) {
                missing.push(i.clone());
            }
            new
        });
        imports.sort();
        imports.dedup();
        Rewritten {
            code: new.unwrap_or_else(|| code.to_string()),
            imports,
            missing,
        }
    }

    /// The import map of a page. Modules import by address; the map is for
    /// inline scripts and for code a tool adds to the page. Any installed
    /// package works: `/@id/<name>` pre-bundles it on request, so nothing is
    /// fetched from another server. With a v2 policy only the packages the
    /// app imports are listed.
    pub fn import_map(&self) -> String {
        let mut map = serde_json::Map::new();
        let mut add = |k: String, v: String| {
            map.insert(k, serde_json::Value::String(v));
        };
        if self.config.dev_server.contract.is_none() {
            for name in installed_packages(&self.config.root.join("node_modules")) {
                add(format!("{name}/"), format!("/@id/{name}/"));
                add(name.clone(), format!("/@id/{name}"));
            }
        }
        for (spec, url) in self.deps() {
            add(spec, url);
        }
        // The map is embedded inside a `<script type="importmap">` tag: a
        // package name containing `</script>` must not break out. `<` is
        // valid JSON in escape form and decodes identically.
        serde_json::json!({ "imports": map })
            .to_string()
            .replace('<', "\\u003c")
    }

    /// The located "cannot resolve" error for an import of `source` (the
    /// file as written).
    pub fn missing_error(&self, import: &ImportRef, source: &str, file: &Path) -> String {
        let spec = &import.specifier;
        let kind = ModuleKind::from_path(file);
        let at = import_scan::scan(source, file, kind)
            .unwrap_or_default()
            .into_iter()
            .find(|i| &i.specifier == spec);
        let (start, len) = at.map_or((0, 0), |i| (i.start, i.end - i.start));
        pledgepack_core::diagnostics::diagnostic_at(
            &pledgepack_core::diagnostics::display_file(&file.to_string_lossy(), &self.config.root),
            source,
            start,
            len,
            format!("Cannot resolve module: {spec}"),
            import_scan::missing_help(spec, file, &self.config.root),
        )
        .to_string()
    }
}

/// `url` with its query, plus the `import` marker for a file that is not a
/// script: the server then answers with a module instead of the bytes.
fn with_query(url: &str, query: Option<&str>, file: &Path) -> String {
    let kind = ModuleKind::from_path(file);
    let plain = import_scan::is_script(kind) || kind == ModuleKind::Css;
    let mut q: Vec<&str> = query.into_iter().filter(|q| !q.is_empty()).collect();
    if !plain && !has_flag(query, "import") {
        q.insert(0, "import");
    }
    if q.is_empty() {
        url.to_string()
    } else {
        format!("{url}?{}", q.join("&"))
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    a.canonicalize().is_ok_and(|a| a == b)
}

fn in_node_modules(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str() == "node_modules")
}

/// Names of the packages in a `node_modules` folder, scoped ones included.
fn installed_packages(dir: &Path) -> Vec<String> {
    let list = |dir: &Path| -> Vec<String> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect()
    };
    let mut out = Vec::new();
    for name in list(dir) {
        if name.starts_with('@') {
            out.extend(
                list(&dir.join(&name))
                    .into_iter()
                    .map(|sub| format!("{name}/{sub}")),
            );
        } else {
            out.push(name);
        }
    }
    out.sort();
    out
}

/// Who imports whom, for hot updates: module → its importers.
#[derive(Debug, Default)]
pub struct ImportGraph {
    importers: HashMap<String, HashSet<String>>,
    /// Module → what it imported when last served, to drop stale edges.
    imports: HashMap<String, Vec<String>>,
}

impl ImportGraph {
    /// `module` now imports exactly `deps`.
    pub fn set(&mut self, module: &str, deps: Vec<String>) {
        for old in self.imports.remove(module).unwrap_or_default() {
            if let Some(set) = self.importers.get_mut(&old) {
                set.remove(module);
                if set.is_empty() {
                    self.importers.remove(&old);
                }
            }
        }
        for dep in &deps {
            self.importers
                .entry(dep.clone())
                .or_default()
                .insert(module.to_string());
        }
        self.imports.insert(module.to_string(), deps);
    }

    /// Every module that depends on `path`, directly or not: nearest first,
    /// each once.
    pub fn dependents(&self, path: &str) -> Vec<String> {
        let mut seen: HashSet<&str> = HashSet::from([path]);
        let mut out: Vec<String> = Vec::new();
        let mut level = vec![path];
        while !level.is_empty() {
            let mut next: Vec<&str> = level
                .iter()
                .filter_map(|m| self.importers.get(*m))
                .flatten()
                .map(String::as_str)
                .filter(|m| seen.insert(m))
                .collect();
            next.sort_unstable();
            out.extend(next.iter().map(|m| m.to_string()));
            level = next;
        }
        out
    }
}

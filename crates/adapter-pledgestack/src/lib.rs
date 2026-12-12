// PledgeStack adapter: React frontend + Rust backend
//
// Manifest contract (CONTRACT.md v2 §5) — this adapter (pledgepack, the
// bundler) owns:
//   - Route discovery (app/, server/, middleware)
//   - Route manifest generation (__pledge_ps_manifest.json, schema v2)
// The PledgeStack framework layer (pledgejs/packages/bundler-pledgepack)
// consumes the manifest for production path resolution.
// `.psx`/`.ps` files were removed on both sides (CONTRACT §8, ROADMAP goal
// 77): they are no longer discovered or copied.
//
// Handles:
//   - app/ directory routing (React .tsx pages, like Next.js App Router)
//   - app/api/*/route.ts for API route handlers (PledgeStack convention)
//   - server/ directory for Rust backend (.rs files)
//   - Middleware from root middleware.ts or app/middleware.ts
//   - Route manifest generation
//   - Frontend SSR/SSG detection
//   - Route groups (group), optional catch-all [[...slug]], parallel routes @slot
//
// File conventions (PledgeStack):
//   app/page.tsx              -> GET /          (React page)
//   app/about/page.tsx        -> GET /about     (React page)
//   app/blog/[slug]/page.tsx  -> GET /blog/:slug (dynamic route)
//   app/blog/[...slug]/page.tsx -> GET /blog/*slug (catch-all)
//   app/blog/[[...slug]]/page.tsx -> GET /blog/*slug (optional catch-all)
//   app/(marketing)/page.tsx  -> GET /          (route group — skipped from URL)
//   app/@analytics/page.tsx   -> parallel route (skipped from URL)
//   app/layout.tsx            -> shared layout wrapper
//   app/template.tsx          -> like layout but re-renders on navigation
//   app/loading.tsx           -> loading UI for route segment
//   app/error.tsx             -> error boundary for route segment
//   app/global-error.tsx      -> root-level error boundary
//   app/not-found.tsx         -> 404 page
//   app/head.tsx              -> per-segment head metadata
//   app/api/hello/route.ts    -> /api/hello     (API route handler)
//   app/middleware.ts         -> middleware (applies to all routes)
//   middleware.ts             -> root middleware (PledgeStack convention)
//   server/api/users.rs       -> /api/users     (Rust API handler)
//   server/lib.rs             -> server entry point

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// PledgeStack adapter configuration
pub struct PledgeStackAdapter {
    /// Project root
    pub root: PathBuf,
    /// Detected frontend routes (from app/)
    pub frontend_routes: Vec<FrontendRoute>,
    /// Detected API routes (from app/api/*/route.ts or server/api/*.rs)
    pub api_routes: Vec<ApiRoute>,
    /// Detected backend routes (from server/ — Rust .rs)
    pub backend_routes: Vec<BackendRoute>,
    /// Detected middleware
    pub middleware: Vec<MiddlewareEntry>,
    /// Server entry point file (if any)
    pub server_entry: Option<PathBuf>,
    /// Root layout file (app/layout.tsx)
    pub root_layout: Option<String>,
    /// Global not-found page (app/not-found.tsx)
    pub not_found: Option<String>,
    /// Global error boundary (app/global-error.tsx)
    pub global_error: Option<String>,
}

/// A frontend route (React page)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrontendRoute {
    /// URL path (e.g., "/", "/about", "/blog/:slug")
    pub path: String,
    /// File path relative to project root
    pub file: String,
    /// Dynamic segments (e.g., ["slug"] for /blog/[slug])
    pub params: Vec<String>,
    /// Whether this page supports SSR
    pub ssr: bool,
    /// Whether this page is static (SSG)
    pub static_gen: bool,
    /// Layout file for this route (nearest parent layout)
    pub layout: Option<String>,
    /// Template file for this route (re-renders on navigation)
    pub template: Option<String>,
    /// Loading component for this route
    pub loading: Option<String>,
    /// Error boundary for this route
    pub error_boundary: Option<String>,
    /// Head component for this route
    pub head: Option<String>,
    /// Route type (page or api)
    pub route_type: FrontendRouteType,
}

/// Type of frontend route
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum FrontendRouteType {
    /// React page component (page.tsx)
    Page,
    /// API route handler (route.ts/route.tsx)
    ApiRoute,
}

/// An API route handler (from app/api/*/route.ts)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiRoute {
    /// URL path (e.g., "/api/hello", "/api/users/:id")
    pub path: String,
    /// File path relative to project root
    pub file: String,
    /// Dynamic segments (e.g., ["id"] for /api/users/[id])
    pub params: Vec<String>,
    /// HTTP methods exported (GET, POST, etc.)
    pub methods: Vec<String>,
}

/// A backend route (Rust API handler)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendRoute {
    /// HTTP method (GET, POST, PUT, DELETE, PATCH)
    pub method: String,
    /// URL path (e.g., "/api/users", "/api/users/:id")
    pub path: String,
    /// File path relative to project root
    pub file: String,
    /// Function name in the Rust source
    pub handler: String,
    /// File extension type
    pub ext: BackendExt,
    /// Dynamic segments (e.g., ["id"] for /api/users/[id])
    pub params: Vec<String>,
}

/// Middleware entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MiddlewareEntry {
    /// File path relative to project root
    pub file: String,
    /// Middleware name (derived from filename)
    pub name: String,
    /// File extension type
    pub ext: BackendExt,
    /// Routes this middleware applies to (empty = all)
    pub applies_to: Vec<String>,
}

/// Supported backend file extensions
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendExt {
    /// Standard Rust file
    Rs,
    /// JavaScript/TypeScript middleware (`middleware.ts` and friends)
    Js,
}

impl BackendExt {
    /// Extensions discovered under `server/` (Rust only — `.psx`/`.ps`
    /// were removed, CONTRACT §8).
    pub const ALL: &[&str] = &["rs"];

    /// Parse from file extension
    pub fn from_ext(ext: &str) -> Option<Self> {
        match ext.to_lowercase().as_str() {
            "rs" => Some(Self::Rs),
            _ => None,
        }
    }
}

/// Route manifest generated by the adapter.
///
/// `schema_version` (PR-100 goal 81) lets a consumer
/// (PledgeStack's `bundler-pledgepack` adapter, via `loadManifest` in
/// `packages/bundler-pledgepack/src/index.ts`) detect a shape mismatch
/// explicitly instead of a manifest field silently being `undefined` after
/// an incompatible PledgePack upgrade. Bump `RouteManifest::SCHEMA_VERSION`
/// whenever a field is added, removed, or changes meaning — additive
/// changes (a new optional field) don't strictly require a bump, but bump
/// anyway when in doubt; consumers should treat an unrecognized *newer*
/// version as "unknown, proceed cautiously" rather than reject outright, so
/// old PledgeStack versions keep working against a newer schema for as long
/// as they can.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteManifest {
    /// Manifest schema version — see [`RouteManifest::SCHEMA_VERSION`].
    #[serde(default)]
    pub schema_version: u32,
    /// Frontend routes (pages)
    pub frontend: Vec<FrontendRoute>,
    /// API routes (from app/api/*/route.ts)
    pub api: Vec<ApiRoute>,
    /// Backend routes (from server/ — Rust)
    pub backend: Vec<BackendRoute>,
    /// Middleware
    pub middleware: Vec<MiddlewareEntry>,
    /// Server entry point (relative path, if any)
    pub server_entry: Option<String>,
    /// Root layout file
    pub root_layout: Option<String>,
    /// Global not-found page
    pub not_found: Option<String>,
    /// Global error boundary
    pub global_error: Option<String>,

    // ── v2 (CONTRACT §5) ──────────────────────────────────────────────
    /// Version of the pledgepack binary that wrote this manifest.
    #[serde(default)]
    pub pledgepack_version: String,
    /// Per-route client assets, JS size and capability grant.
    #[serde(default)]
    pub routes: Vec<RouteEntry>,
    /// CSP hashes PledgeStack needs for a strict policy.
    #[serde(default)]
    pub csp: CspHashes,
    /// Build provenance (inputs hash, policy hash, reproducibility).
    #[serde(default)]
    pub build: BuildInfo,
    /// Module or package → capability names it uses (ROADMAP goal 41).
    #[serde(default)]
    pub capabilities_report: std::collections::BTreeMap<String, Vec<String>>,

    // ── v3 (CONTRACT-V3 §4) — absent from v2 manifests ────────────────
    /// Entry id → its own chunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<std::collections::BTreeMap<String, EntryV3>>,
    /// Server bundles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerV3>,
    /// Images, fonts and other files the client loads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets: Option<Vec<AssetV3>>,
    /// Dynamically imported chunk → integrity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lazy: Option<std::collections::BTreeMap<String, String>>,
    /// Licences of every bundled package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licenses_file: Option<String>,
    /// ROADMAP-2 goal 172: packages in the build (bundled or external)
    /// that run install scripts or carry native code. Not part of
    /// CONTRACT-V3 §4; additive (CONTRACT-NOTES 2026-12-12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_report: Option<std::collections::BTreeMap<String, InstallReportEntry>>,
    /// ROADMAP-2 goal 123: with policy `chunk_imports: "import_map"`, the
    /// import map the page needs (specifiers → out-dir-relative files, and
    /// each file's integrity). Additive (CONTRACT-NOTES 2026-12-12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_map: Option<ImportMapV3>,
}

/// `import_map` of manifest v3 (ROADMAP-2 goal 123).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportMapV3 {
    /// `@pp-chunk/<name>` → `client/<name>.<hash>.js`.
    pub imports: std::collections::BTreeMap<String, String>,
    /// `client/<name>.<hash>.js` → `sha384-…`.
    pub integrity: std::collections::BTreeMap<String, String>,
}

/// `install_report[package]` (ROADMAP-2 goal 172).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InstallReportEntry {
    /// Installed version (`package.json` `version`).
    pub version: String,
    /// Lifecycle scripts npm runs on install: `preinstall`, `install`,
    /// `postinstall`.
    pub install_scripts: Vec<String>,
    /// Builds or ships a native addon (`binding.gyp`, `gypfile`, `.node`).
    pub native: bool,
    /// Left in `node_modules` by the server build (`server.externals`).
    pub external: bool,
}

/// `entries[id]` of manifest v3.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EntryV3 {
    /// `runtime`, `route` or `island`.
    pub kind: String,
    pub file: String,
    pub integrity: String,
    pub bytes: u64,
    pub gzip: u64,
    pub brotli: u64,
    /// Chunks the entry chunk imports (all statically).
    pub imports: Vec<String>,
    pub css: Vec<String>,
}

/// `routes[].js_transfer` of manifest v3.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsTransfer {
    pub raw: u64,
    pub gzip: u64,
    pub brotli: u64,
}

/// `server` block of manifest v3.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerV3 {
    pub entries: std::collections::BTreeMap<String, ServerEntryV3>,
    pub externals: Vec<String>,
}

/// `server.entries[id]` of manifest v3.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerEntryV3 {
    pub file: String,
    pub capabilities: Vec<String>,
}

/// `assets[]` of manifest v3.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AssetV3 {
    pub file: String,
    pub integrity: String,
    pub bytes: u64,
    pub routes: Vec<String>,
}

/// One route in manifest v2's `routes` array.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RouteEntry {
    /// URL path (`/orders`).
    pub path: String,
    /// Project-relative route module (clean relative path; see
    /// CONTRACT-NOTES 2026-12-11 on why this is the source module).
    pub file: String,
    /// Client assets this route loads, under the output dir.
    pub client_assets: Vec<ClientAsset>,
    /// Sum of `bytes` over script assets.
    pub js_bytes: u64,
    /// Effective capability grant of the route module (qualifiers kept so
    /// pledgejs can enforce hosts/paths at run time).
    pub capabilities: Vec<String>,
    /// v3: entry ids the route loads (runtime first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<String>>,
    /// v3: chunks to `modulepreload`, dependencies first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preload: Option<Vec<String>>,
    /// v3: raw, gzip and brotli bytes of every chunk in `preload`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub js_transfer: Option<JsTransfer>,
}

/// A client asset with its SRI hash.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientAsset {
    pub file: String,
    pub integrity: String,
    pub bytes: u64,
    /// `script` or `style`.
    pub kind: String,
}

/// `csp` block of manifest v2.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CspHashes {
    pub script_hashes: Vec<String>,
    pub style_hashes: Vec<String>,
}

/// `build` block of manifest v2.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildInfo {
    /// `sha256-<base64>` over sources, lockfile, policy and pledgepack version.
    pub inputs_hash: String,
    pub reproducible: bool,
    /// `sha256-<base64>` of the build policy file, when one was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_hash: Option<String>,
}

/// The v2 additions computed by the CLI after emit.
#[derive(Debug, Clone, Default)]
pub struct ManifestV2Extras {
    pub routes: Vec<RouteEntry>,
    pub csp: CspHashes,
    pub build: BuildInfo,
    pub capabilities_report: std::collections::BTreeMap<String, Vec<String>>,
}

/// The v3 additions computed by the CLI after a CONTRACT-V3 build.
#[derive(Debug, Clone, Default)]
pub struct ManifestV3Extras {
    pub entries: std::collections::BTreeMap<String, EntryV3>,
    pub server: Option<ServerV3>,
    pub assets: Vec<AssetV3>,
    pub lazy: std::collections::BTreeMap<String, String>,
    pub licenses_file: Option<String>,
    pub install_report: std::collections::BTreeMap<String, InstallReportEntry>,
    pub import_map: Option<ImportMapV3>,
}

impl RouteManifest {
    /// Current manifest schema version. Bump when `RouteManifest`'s shape
    /// changes in a way a consumer should know about. See the struct's doc
    /// comment. Re-exports `pledgepack_core::PLEDGESTACK_MANIFEST_SCHEMA_VERSION`
    /// — the shared constant `pledgepack-dev-server` also stamps onto its
    /// `/__pledge_router` response header, so both surfaces agree by
    /// construction rather than by two constants staying in sync manually.
    pub const SCHEMA_VERSION: u32 = pledgepack_core::PLEDGESTACK_MANIFEST_SCHEMA_VERSION;
}

impl PledgeStackAdapter {
    /// Create a new adapter for the given project root
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            frontend_routes: Vec::new(),
            api_routes: Vec::new(),
            backend_routes: Vec::new(),
            middleware: Vec::new(),
            server_entry: None,
            root_layout: None,
            not_found: None,
            global_error: None,
        }
    }

    /// Discover all routes -- frontend (app/), API routes, backend (server/), middleware
    pub fn discover(&mut self) -> Result<()> {
        self.discover_frontend_routes()?;
        self.discover_api_routes()?;
        self.discover_backend_routes()?;
        self.discover_middleware()?;
        self.discover_server_entry()?;
        Ok(())
    }

    /// Scan app/ directory for React frontend routes
    fn discover_frontend_routes(&mut self) -> Result<()> {
        let app_dir = self.root.join("app");
        if !app_dir.exists() || !app_dir.is_dir() {
            return Ok(());
        }

        // Detect root-level files
        self.root_layout = find_convention_file(
            &app_dir,
            &["layout.tsx", "layout.ts", "layout.jsx", "layout.js"],
        )
        .map(|p| relative_path(&self.root, &p));
        self.not_found = find_convention_file(
            &app_dir,
            &[
                "not-found.tsx",
                "not-found.ts",
                "not-found.jsx",
                "not-found.js",
            ],
        )
        .map(|p| relative_path(&self.root, &p));
        self.global_error = find_convention_file(
            &app_dir,
            &[
                "global-error.tsx",
                "global-error.ts",
                "global-error.jsx",
                "global-error.js",
            ],
        )
        .map(|p| relative_path(&self.root, &p));

        self.scan_app_directory(&app_dir, &app_dir, "")?;
        Ok(())
    }

    /// Recursively scan app/ directory for page.tsx and route.ts files
    fn scan_app_directory(&mut self, app_dir: &Path, dir: &Path, prefix: &str) -> Result<()> {
        let entries = std::fs::read_dir(dir)
            .with_context(|| format!("Failed to read app directory: {}", dir.display()))?;

        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();

            if path.is_dir() {
                // Skip private folders (starting with _ or .), node_modules,
                // and symlinked directories. A directory symlink followed
                // here could walk this scan outside `app_dir` entirely, and
                // a symlink cycle could hang the scan. `entry.file_type()` reports the symlink itself
                // (unlike `path.is_dir()`, which follows it), so this check
                // has to use that, not `path.is_dir()`.
                if name.starts_with('_')
                    || name.starts_with('.')
                    || name == "node_modules"
                    || entry.file_type().map(|t| t.is_symlink()).unwrap_or(false)
                {
                    continue;
                }

                // Route groups (group) — skipped from URL, but still scanned
                if name.starts_with('(') && name.ends_with(')') {
                    self.scan_app_directory(app_dir, &path, prefix)?;
                    continue;
                }

                // Parallel routes @slot — skipped from URL, but still scanned
                if name.starts_with('@') {
                    self.scan_app_directory(app_dir, &path, prefix)?;
                    continue;
                }

                let route_segment = parse_route_segment(&name);
                let new_prefix = if prefix.is_empty() {
                    format!("/{}", route_segment)
                } else {
                    format!("{}/{}", prefix, route_segment)
                };
                self.scan_app_directory(app_dir, &path, &new_prefix)?;
            } else if path.is_file() {
                let is_page = matches!(
                    name.as_str(),
                    "page.tsx" | "page.ts" | "page.jsx" | "page.js"
                );
                let is_route = matches!(
                    name.as_str(),
                    "route.tsx" | "route.ts" | "route.jsx" | "route.js"
                );

                if is_page {
                    let route_path = if prefix.is_empty() {
                        "/".to_string()
                    } else {
                        prefix.to_string()
                    };
                    let params = extract_params(&route_path);
                    let rel_file = relative_path(&self.root, &path);
                    let (ssr, static_gen) = detect_render_mode(&path);

                    // Find layout, template, loading, error, head for this route
                    let route_dir = path.parent().unwrap_or(app_dir);
                    let layout = self.find_nearest_layout(app_dir, route_dir);
                    let template = find_convention_file(
                        route_dir,
                        &["template.tsx", "template.ts", "template.jsx", "template.js"],
                    )
                    .map(|p| relative_path(&self.root, &p));
                    let loading = find_convention_file(
                        route_dir,
                        &["loading.tsx", "loading.ts", "loading.jsx", "loading.js"],
                    )
                    .map(|p| relative_path(&self.root, &p));
                    let error_boundary = find_convention_file(
                        route_dir,
                        &["error.tsx", "error.ts", "error.jsx", "error.js"],
                    )
                    .map(|p| relative_path(&self.root, &p));
                    let head = find_convention_file(
                        route_dir,
                        &["head.tsx", "head.ts", "head.jsx", "head.js"],
                    )
                    .map(|p| relative_path(&self.root, &p));

                    self.frontend_routes.push(FrontendRoute {
                        path: route_path,
                        file: rel_file,
                        params,
                        ssr,
                        static_gen,
                        layout,
                        template,
                        loading,
                        error_boundary,
                        head,
                        route_type: FrontendRouteType::Page,
                    });
                } else if is_route {
                    // Route handler files are discovered separately in discover_api_routes
                    // but we also handle them here for app/ routes outside api/
                    let route_path = if prefix.is_empty() {
                        "/".to_string()
                    } else {
                        prefix.to_string()
                    };
                    let params = extract_params(&route_path);
                    let rel_file = relative_path(&self.root, &path);
                    let methods = detect_route_methods(&path);

                    self.api_routes.push(ApiRoute {
                        path: route_path,
                        file: rel_file,
                        params,
                        methods,
                    });
                }
            }
        }
        Ok(())
    }

    /// Find the nearest layout file by walking up from route_dir to app_dir
    fn find_nearest_layout(&self, app_dir: &Path, route_dir: &Path) -> Option<String> {
        let mut current = route_dir;
        loop {
            if let Some(layout_path) = find_convention_file(
                current,
                &["layout.tsx", "layout.ts", "layout.jsx", "layout.js"],
            ) {
                return Some(relative_path(&self.root, &layout_path));
            }
            if current == app_dir {
                break;
            }
            current = current.parent().unwrap_or(app_dir);
        }
        None
    }

    /// Scan app/ directory for API route handlers (route.ts/route.tsx)
    fn discover_api_routes(&mut self) -> Result<()> {
        let app_dir = self.root.join("app");
        if !app_dir.exists() || !app_dir.is_dir() {
            return Ok(());
        }
        self.scan_api_routes_in_app(&app_dir, &app_dir, "")?;
        Ok(())
    }

    /// Recursively scan app/ for route.ts files (API handlers)
    #[allow(clippy::only_used_in_recursion)]
    fn scan_api_routes_in_app(&mut self, app_dir: &Path, dir: &Path, prefix: &str) -> Result<()> {
        let entries = std::fs::read_dir(dir).with_context(|| {
            format!(
                "Failed to read app directory for API routes: {}",
                dir.display()
            )
        })?;

        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();

            if path.is_dir() {
                // See the matching comment in `scan_app_directory` above.
                if name.starts_with('_')
                    || name.starts_with('.')
                    || name == "node_modules"
                    || entry.file_type().map(|t| t.is_symlink()).unwrap_or(false)
                {
                    continue;
                }

                // Route groups and parallel routes — skipped from URL
                if name.starts_with('(') && name.ends_with(')') {
                    self.scan_api_routes_in_app(app_dir, &path, prefix)?;
                    continue;
                }
                if name.starts_with('@') {
                    self.scan_api_routes_in_app(app_dir, &path, prefix)?;
                    continue;
                }

                let route_segment = parse_route_segment(&name);
                let new_prefix = if prefix.is_empty() {
                    format!("/{}", route_segment)
                } else {
                    format!("{}/{}", prefix, route_segment)
                };
                self.scan_api_routes_in_app(app_dir, &path, &new_prefix)?;
            } else if path.is_file()
                && matches!(
                    name.as_str(),
                    "route.tsx" | "route.ts" | "route.jsx" | "route.js"
                )
            {
                let route_path = if prefix.is_empty() {
                    "/".to_string()
                } else {
                    prefix.to_string()
                };
                let params = extract_params(&route_path);
                let rel_file = relative_path(&self.root, &path);
                let methods = detect_route_methods(&path);

                // Only add if not already discovered by scan_app_directory
                if !self.api_routes.iter().any(|r| r.file == rel_file) {
                    self.api_routes.push(ApiRoute {
                        path: route_path,
                        file: rel_file,
                        params,
                        methods,
                    });
                }
            }
        }
        Ok(())
    }

    /// Scan server/ directory for Rust backend routes (.rs)
    fn discover_backend_routes(&mut self) -> Result<()> {
        let server_api_dir = self.root.join("server").join("api");
        if !server_api_dir.exists() || !server_api_dir.is_dir() {
            return Ok(());
        }
        self.scan_api_directory(&server_api_dir, "/api")?;
        Ok(())
    }

    /// Recursively scan server/api/ for .rs route files
    fn scan_api_directory(&mut self, dir: &Path, prefix: &str) -> Result<()> {
        let entries = std::fs::read_dir(dir)
            .with_context(|| format!("Failed to read server/api directory: {}", dir.display()))?;

        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();

            if path.is_dir() {
                // See the matching comment in `scan_app_directory` above.
                if name.starts_with('_')
                    || name.starts_with('.')
                    || name == "node_modules"
                    || entry.file_type().map(|t| t.is_symlink()).unwrap_or(false)
                {
                    continue;
                }
                let route_segment = parse_route_segment(&name);
                let new_prefix = format!("{}/{}", prefix, route_segment);
                self.scan_api_directory(&path, &new_prefix)?;
            } else if path.is_file() {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if let Some(backend_ext) = BackendExt::from_ext(ext) {
                    let routes = extract_backend_routes(&path, prefix, backend_ext, &self.root)?;
                    self.backend_routes.extend(routes);
                }
            }
        }
        Ok(())
    }

    /// Scan for middleware files (root middleware.ts, app/middleware.ts, or server/middleware/)
    fn discover_middleware(&mut self) -> Result<()> {
        // Check root-level middleware.ts (PledgeStack convention)
        let root_mw_candidates = [
            "middleware.ts",
            "middleware.tsx",
            "middleware.js",
            "middleware.jsx",
        ];
        for candidate in &root_mw_candidates {
            let path = self.root.join(candidate);
            if path.exists() {
                let rel_file = relative_path(&self.root, &path);
                let mw_name = "root".to_string();
                self.middleware.push(MiddlewareEntry {
                    file: rel_file,
                    name: mw_name,
                    ext: BackendExt::Js,
                    applies_to: Vec::new(),
                });
                break;
            }
        }

        // Check app/middleware.ts (PledgeStack convention)
        let app_mw_candidates = [
            "middleware.ts",
            "middleware.tsx",
            "middleware.js",
            "middleware.jsx",
        ];
        for candidate in &app_mw_candidates {
            let path = self.root.join("app").join(candidate);
            if path.exists() {
                let rel_file = relative_path(&self.root, &path);
                let mw_name = "app".to_string();
                // Avoid duplicates
                if !self.middleware.iter().any(|m| m.file == rel_file) {
                    self.middleware.push(MiddlewareEntry {
                        file: rel_file,
                        name: mw_name,
                        ext: BackendExt::Js,
                        applies_to: Vec::new(),
                    });
                }
                break;
            }
        }

        // Check server/middleware/ directory (Rust backend middleware)
        let mw_dir = self.root.join("server").join("middleware");
        if mw_dir.exists() && mw_dir.is_dir() {
            let entries = std::fs::read_dir(mw_dir)?;
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if !path.is_file() {
                    continue;
                }
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if let Some(backend_ext) = BackendExt::from_ext(ext) {
                    let mw_name = name.split('.').next().unwrap_or("middleware").to_string();
                    let rel_file = relative_path(&self.root, &path);
                    self.middleware.push(MiddlewareEntry {
                        file: rel_file,
                        name: mw_name,
                        ext: backend_ext,
                        applies_to: Vec::new(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Find server entry point (server/lib.rs or server/main.rs)
    fn discover_server_entry(&mut self) -> Result<()> {
        let server_dir = self.root.join("server");
        if !server_dir.exists() || !server_dir.is_dir() {
            return Ok(());
        }
        for candidate in &["lib.rs", "main.rs"] {
            let path = server_dir.join(candidate);
            if path.exists() {
                self.server_entry = Some(path);
                break;
            }
        }
        Ok(())
    }

    /// Generate a route manifest
    pub fn manifest(&self) -> RouteManifest {
        RouteManifest {
            schema_version: RouteManifest::SCHEMA_VERSION,
            frontend: self.frontend_routes.clone(),
            api: self.api_routes.clone(),
            backend: self.backend_routes.clone(),
            middleware: self.middleware.clone(),
            server_entry: self.server_entry.as_ref().and_then(|p| {
                p.strip_prefix(&self.root)
                    .ok()
                    .map(pledgepack_core::normalize_path)
            }),
            root_layout: self.root_layout.clone(),
            not_found: self.not_found.clone(),
            global_error: self.global_error.clone(),
            pledgepack_version: env!("CARGO_PKG_VERSION").to_string(),
            routes: Vec::new(),
            csp: CspHashes::default(),
            build: BuildInfo::default(),
            capabilities_report: Default::default(),
            entries: None,
            server: None,
            assets: None,
            lazy: None,
            licenses_file: None,
            install_report: None,
            import_map: None,
        }
    }

    /// `(route path, project-relative file)` for every JS route: pages and
    /// API route handlers, sorted by path then file.
    pub fn js_routes(&self) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = self
            .frontend_routes
            .iter()
            .map(|r| (r.path.clone(), r.file.clone()))
            .chain(
                self.api_routes
                    .iter()
                    .map(|r| (r.path.clone(), r.file.clone())),
            )
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Write the route manifest to a JSON file. When
    /// `PLEDGE_DIST_SIGN_KEY` is set the manifest is signed: `signature`
    /// and `public_key` envelope fields are added over the canonical JSON
    /// form (see `pledgepack_core::security::canonical_json`), which
    /// PledgeStack's `pledge start` verifies against
    /// `PLEDGE_DIST_TRUSTED_KEYS` before trusting the route table.
    pub fn write_manifest(&self, out_path: &Path) -> Result<()> {
        self.write_manifest_v2(out_path, ManifestV2Extras::default())
    }

    /// [`write_manifest`](Self::write_manifest) with the v2 blocks filled in.
    pub fn write_manifest_v2(&self, out_path: &Path, extras: ManifestV2Extras) -> Result<()> {
        self.write_manifest_v3(out_path, extras, None)
    }

    /// Write manifest v3 (CONTRACT-V3 §4) when `v3` is given, else v2.
    /// All v2 fields are kept; signing is unchanged.
    pub fn write_manifest_v3(
        &self,
        out_path: &Path,
        extras: ManifestV2Extras,
        v3: Option<ManifestV3Extras>,
    ) -> Result<()> {
        let mut manifest = self.manifest();
        manifest.routes = extras.routes;
        manifest.csp = extras.csp;
        manifest.build = extras.build;
        manifest.capabilities_report = extras.capabilities_report;
        if let Some(v3) = v3 {
            manifest.schema_version = pledgepack_core::PLEDGESTACK_MANIFEST_SCHEMA_VERSION_V3;
            manifest.entries = Some(v3.entries);
            manifest.server = v3.server;
            manifest.assets = Some(v3.assets);
            manifest.lazy = Some(v3.lazy);
            manifest.licenses_file = v3.licenses_file;
            manifest.install_report = (!v3.install_report.is_empty()).then_some(v3.install_report);
            manifest.import_map = v3.import_map;
        }
        let mut value = serde_json::to_value(&manifest)?;
        if let Some((signature, public_key)) =
            pledgepack_core::security::sign_document_with_env_key(
                &value,
                pledgepack_core::security::DIST_SIGN_KEY_ENV,
            )?
        {
            let obj = value
                .as_object_mut()
                .expect("route manifest serializes to an object");
            obj.insert("signature".into(), signature.into());
            obj.insert("public_key".into(), public_key.into());
        }
        let json = serde_json::to_string_pretty(&value)?;
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out_path, json)?;
        Ok(())
    }
}

/// Extract dynamic params from a route path (e.g., "/blog/:slug" -> ["slug"])
fn extract_params(path: &str) -> Vec<String> {
    path.split('/')
        .filter_map(|seg| {
            seg.strip_prefix(':')
                .or_else(|| seg.strip_prefix('*'))
                .map(|rest| rest.to_string())
        })
        .collect()
}

/// Parse a route segment from a directory name, handling dynamic segments,
/// catch-all, optional catch-all, route groups, and parallel routes.
fn parse_route_segment(name: &str) -> String {
    if name.starts_with("[[") && name.ends_with("]]") {
        // Optional catch-all: [[...slug]]
        let inner = &name[2..name.len() - 2];
        if let Some(rest) = inner.strip_prefix("...") {
            return format!("*{}", rest);
        }
        return name.to_string();
    }
    if name.starts_with('[') && name.ends_with(']') {
        let inner = &name[1..name.len() - 1];
        if let Some(rest) = inner.strip_prefix("...") {
            // Catch-all: [...slug]
            return format!("*{}", rest);
        }
        // Dynamic param: [slug]
        return format!(":{}", inner);
    }
    name.to_string()
}

/// Find the first matching file from a list of candidate names in a directory
fn find_convention_file(dir: &Path, candidates: &[&str]) -> Option<PathBuf> {
    for name in candidates {
        let path = dir.join(name);
        if path.exists() {
            return Some(path);
        }
    }
    None
}

/// Get a path relative to the root, with forward slashes
fn relative_path(root: &Path, path: &Path) -> String {
    pledgepack_core::normalize_path(path.strip_prefix(root).unwrap_or(path))
}

/// Detect HTTP methods exported by a route handler file
///
/// Uses a line-by-line scan that skips comment lines (single-line `//` and
/// block `/* */` comments) so that method names appearing inside comments or
/// string literals are not mistaken for real exports. Only `export const`,
/// `export function`, and `export async function` declarations at the start of
/// a (trimmed) line are recognized.
fn detect_route_methods(path: &Path) -> Vec<String> {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let methods = ["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"];
    let mut found = Vec::new();
    let mut in_block_comment = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("/*") {
            if !trimmed.contains("*/") {
                in_block_comment = true;
            }
            continue;
        }
        if trimmed.starts_with("//") {
            continue;
        }

        for method in &methods {
            if (trimmed.starts_with(&format!("export const {}", method))
                || trimmed.starts_with(&format!("export async function {}", method))
                || trimmed.starts_with(&format!("export function {}", method)))
                && !found.contains(&method.to_string())
            {
                found.push(method.to_string());
            }
        }
    }

    if found.is_empty() {
        found.push("GET".to_string());
    }
    found
}

/// Detect whether a page supports SSR or is static
///
/// Uses a line-by-line scan that skips comment lines (single-line `//` and
/// block `/* */` comments) so that directives appearing inside comments or
/// string literals are not mistaken for real exports. Recognizes
/// `getServerSideProps`, `getStaticProps`, `generateStaticParams`,
/// `export const dynamic`, and `export const revalidate` declarations.
fn detect_render_mode(path: &Path) -> (bool, bool) {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let mut has_ssr = false;
    let mut has_ssg = false;
    let mut in_block_comment = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("/*") {
            if !trimmed.contains("*/") {
                in_block_comment = true;
            }
            continue;
        }
        if trimmed.starts_with("//") {
            continue;
        }

        if trimmed.contains("getServerSideProps") {
            has_ssr = true;
        }
        if trimmed.contains("getStaticProps") || trimmed.contains("generateStaticParams") {
            has_ssg = true;
        }
        // Match export const dynamic = 'force-dynamic' etc.
        if trimmed.contains("export const dynamic") {
            if trimmed.contains("force-dynamic") {
                has_ssr = true;
            }
            if trimmed.contains("force-static") {
                has_ssg = true;
            }
        }
        if trimmed.contains("export const revalidate") {
            if trimmed.contains("revalidate = 0") || trimmed.contains("revalidate=0") {
                has_ssr = true;
            } else {
                has_ssg = true;
            }
        }
    }

    (has_ssr, has_ssg)
}

/// Extract backend routes from a .rs file by scanning for #[route(...)] macros
fn extract_backend_routes(
    path: &Path,
    prefix: &str,
    ext: BackendExt,
    root: &Path,
) -> Result<Vec<BackendRoute>> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read backend route file: {}", path.display()))?;

    let rel_file = relative_path(root, path);

    let mut routes = Vec::new();
    let mut pending: Option<(String, String)> = None;

    for line in content.lines() {
        let trimmed = line.trim();

        if (trimmed.starts_with("#[route(") || trimmed.starts_with("#[pledge::route("))
            && let Some((method, route_path)) = parse_route_attr(trimmed)
        {
            // Combine directory prefix with route path
            let full_path = if route_path.starts_with('/') {
                if prefix.is_empty() {
                    route_path.clone()
                } else {
                    format!("{}{}", prefix, route_path)
                }
            } else {
                format!("{}/{}", prefix, route_path)
            };
            pending = Some((method, full_path));
        }

        if let Some((method, route_path)) = &pending
            && let Some(fn_name) = extract_fn_name(trimmed)
        {
            let params = extract_params(route_path);
            routes.push(BackendRoute {
                method: method.clone(),
                path: route_path.clone(),
                file: rel_file.clone(),
                handler: fn_name,
                ext,
                params,
            });
            pending = None;
        }
    }

    Ok(routes)
}

/// Parse a #[route(...)] attribute line to extract method and path
fn parse_route_attr(line: &str) -> Option<(String, String)> {
    let inner = line
        .strip_prefix("#[route(")
        .or_else(|| line.strip_prefix("#[pledge::route("))
        .and_then(|s| s.strip_suffix(")]"))
        .unwrap_or("");

    // Check for key-value format first: method = "GET", path = "/api/users"
    if inner.contains('=') {
        let mut method = None;
        let mut path = None;
        for part in inner.split(',') {
            let part = part.trim();
            if let Some(val) = part.strip_prefix("method") {
                let val = val.trim();
                if let Some(quoted) = val.strip_prefix("=") {
                    method = Some(quoted.trim().trim_matches('"').to_string());
                }
            } else if let Some(val) = part.strip_prefix("path") {
                let val = val.trim();
                if let Some(quoted) = val.strip_prefix("=") {
                    path = Some(quoted.trim().trim_matches('"').to_string());
                }
            }
        }
        return match (method, path) {
            (Some(m), Some(p)) => Some((m, p)),
            _ => None,
        };
    }

    // Simple format: GET, "/api/users"
    if let Some(comma_pos) = inner.find(',') {
        let method = inner[..comma_pos].trim().trim_matches('"').to_string();
        let path = inner[comma_pos + 1..].trim().trim_matches('"').to_string();
        if !method.is_empty() && !path.is_empty() {
            return Some((method, path));
        }
    }

    None
}

/// Extract function name from a `pub async fn name(` or `pub fn name(` line
fn extract_fn_name(line: &str) -> Option<String> {
    let line = line.trim();
    if let Some(fn_pos) = line.find("fn ") {
        let after_fn = &line[fn_pos + 3..];
        if let Some(paren_pos) = after_fn.find('(') {
            let name = after_fn[..paren_pos].trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_backend_ext_from_str() {
        assert_eq!(BackendExt::from_ext("rs"), Some(BackendExt::Rs));
        assert_eq!(BackendExt::from_ext("psx"), None, ".psx was removed");
        assert_eq!(BackendExt::from_ext("ps"), None, ".ps was removed");
        assert_eq!(BackendExt::from_ext("tsx"), None);
    }

    #[test]
    fn test_extract_params() {
        assert_eq!(extract_params("/blog/:slug"), vec!["slug"]);
        assert_eq!(
            extract_params("/api/users/:id/posts/:post_id"),
            vec!["id", "post_id"]
        );
        assert_eq!(extract_params("/"), Vec::<String>::new());
    }

    #[test]
    fn test_parse_route_attr_simple() {
        let result = parse_route_attr(r#"#[route(GET, "/api/users")]"#);
        assert_eq!(result, Some(("GET".to_string(), "/api/users".to_string())));
    }

    #[test]
    fn test_parse_route_attr_qualified() {
        let result = parse_route_attr(r#"#[pledge::route(POST, "/api/auth")]"#);
        assert_eq!(result, Some(("POST".to_string(), "/api/auth".to_string())));
    }

    #[test]
    fn test_parse_route_attr_kv() {
        let result = parse_route_attr(r#"#[route(method = "DELETE", path = "/api/users/:id")]"#);
        assert_eq!(
            result,
            Some(("DELETE".to_string(), "/api/users/:id".to_string()))
        );
    }

    #[test]
    fn test_extract_fn_name() {
        assert_eq!(
            extract_fn_name("pub async fn list_users("),
            Some("list_users".to_string())
        );
        assert_eq!(
            extract_fn_name("pub fn handler("),
            Some("handler".to_string())
        );
        assert_eq!(extract_fn_name("fn not_pub("), Some("not_pub".to_string()));
        assert_eq!(extract_fn_name("not a function"), None);
    }

    /// PP-10: `write_manifest` emits the signature envelope only when
    /// `PLEDGE_DIST_SIGN_KEY` is set — one test so the env mutation can't
    /// race a sibling.
    #[test]
    fn write_manifest_signs_only_when_dist_key_set() {
        let root = tempfile::tempdir().unwrap();
        let adapter = PledgeStackAdapter::new(root.path());
        let out = tempfile::tempdir().unwrap();
        let manifest_path = out.path().join("__pledge_ps_manifest.json");

        // SAFETY: this is the only test in the crate touching the var.
        unsafe { std::env::remove_var(pledgepack_core::security::DIST_SIGN_KEY_ENV) };
        adapter.write_manifest(&manifest_path).unwrap();
        let unsigned: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert!(unsigned.get("signature").is_none());
        assert!(unsigned.get("public_key").is_none());

        unsafe {
            std::env::set_var(
                pledgepack_core::security::DIST_SIGN_KEY_ENV,
                "test-seed-pp10",
            )
        };
        adapter.write_manifest(&manifest_path).unwrap();
        unsafe { std::env::remove_var(pledgepack_core::security::DIST_SIGN_KEY_ENV) };
        let signed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let sig = signed["signature"].as_str().expect("signature emitted");
        let pk = signed["public_key"].as_str().expect("public_key emitted");
        assert_eq!(sig.len(), 128, "64-byte hex signature");
        assert_eq!(pk.len(), 64, "32-byte hex verifying key");
        assert!(sig.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(pk.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// CONTRACT §9: the golden manifest v2 parses into the production types
    /// and serializes back to the same JSON (every v1 field kept).
    #[test]
    fn contract_golden_manifest_v2_matches_types() {
        let text = include_str!("../../../tests/fixtures/contract/manifest-v2.json");
        let m: RouteManifest = serde_json::from_str(text).unwrap();
        assert_eq!(m.schema_version, 2);
        assert_eq!(m.schema_version, RouteManifest::SCHEMA_VERSION);
        assert_eq!(m.routes[0].path, "/orders");
        assert!(
            m.routes[0].client_assets[0]
                .integrity
                .starts_with("sha384-")
        );
        let back = serde_json::to_value(&m).unwrap();
        let orig: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(back, orig);
    }

    /// CONTRACT-V3 §4: the manifest v3 golden file parses into the
    /// production types and serializes back to the same JSON.
    #[test]
    fn contract_v3_golden_manifest_matches_types() {
        let text = include_str!("../../../tests/fixtures/contract-v3/manifest-v3.json");
        let m: RouteManifest = serde_json::from_str(text).unwrap();
        assert_eq!(m.schema_version, 3);
        let entries = m.entries.as_ref().unwrap();
        assert_eq!(entries["route:/orders"].kind, "route");
        let orders = m.routes.iter().find(|r| r.path == "/orders").unwrap();
        let t = orders.js_transfer.unwrap();
        assert_eq!(t.raw, orders.js_bytes);
        assert_eq!(
            orders.entries.as_deref().unwrap(),
            ["runtime", "route:/orders", "island:OrdersTable"]
        );
        assert!(
            m.server
                .as_ref()
                .unwrap()
                .entries
                .contains_key("server:main")
        );
        let back = serde_json::to_value(&m).unwrap();
        let orig: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(back, orig);
    }

    #[test]
    fn manifest_is_schema_v2_with_v1_fields() {
        let root = tempfile::tempdir().unwrap();
        let m = PledgeStackAdapter::new(root.path()).manifest();
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["schema_version"], 2);
        for k in [
            "frontend",
            "api",
            "backend",
            "middleware",
            "server_entry",
            "root_layout",
            "not_found",
            "global_error",
            "pledgepack_version",
            "routes",
            "csp",
            "build",
            "capabilities_report",
        ] {
            assert!(v.get(k).is_some(), "missing {k}");
        }
        assert_eq!(v["pledgepack_version"], env!("CARGO_PKG_VERSION"));
    }
}

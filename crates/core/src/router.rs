// File-based routing — PledgeStack/Next.js-style app directory convention
//
// Scans an `app/` directory and builds a route table from the file system:
//   app/page.tsx              → /
//   app/about/page.tsx        → /about
//   app/blog/[slug]/page.tsx  → /blog/:slug
//   app/blog/[...slug]/page.tsx → /blog/*slug
//   app/blog/[[...slug]]/page.tsx → /blog/*slug (optional catch-all)
//   app/(marketing)/page.tsx → / (route group — skipped from URL)
//   app/@analytics/page.tsx  → parallel route (skipped from URL)
//   app/layout.tsx            → shared layout wrapper
//   app/template.tsx          → like layout but re-renders on navigation
//   app/loading.tsx           → loading UI for route segment
//   app/error.tsx             → error boundary for route segment
//   app/global-error.tsx      → root-level error boundary
//   app/not-found.tsx         → 404 page
//   app/head.tsx              → per-segment head metadata
//   app/route.ts              → API route handler (GET, POST, etc.)
//   app/api/hello/route.ts    → /api/hello (API route handler)
//   app/middleware.ts         → middleware (applies to all routes)

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A single route discovered from the app directory
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Route {
    /// URL path pattern (e.g., "/", "/about", "/blog/:slug")
    pub pattern: String,
    /// Relative file path from project root (e.g., "app/about/page.tsx")
    pub file: String,
    /// Route segments parsed from the path (e.g., ["blog", ":slug"])
    pub segments: Vec<RouteSegment>,
    /// Layout file for this route if one exists (nearest parent layout)
    pub layout: Option<String>,
    /// Template file for this route if one exists (re-renders on navigation)
    pub template: Option<String>,
    /// Loading component for this route if one exists
    pub loading: Option<String>,
    /// Error boundary for this route if one exists
    pub error_boundary: Option<String>,
    /// Head component for this route if one exists
    pub head: Option<String>,
    /// Depth in the route tree (0 = root)
    pub depth: usize,
    /// Route type (page, api route handler, or page with API)
    pub route_type: RouteType,
}

impl Route {
    /// The route ends in an optional catch-all (`[[...rest]]`), which also
    /// matches the bare prefix; a required `[...rest]` does not.
    pub fn optional_catch_all(&self) -> bool {
        self.segments
            .iter()
            .rev()
            .find(|s| s.is_url_segment())
            .is_some_and(|s| matches!(s, RouteSegment::OptionalCatchAll(_)))
    }
}

/// Type of route discovered
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum RouteType {
    /// React page component (page.tsx)
    Page,
    /// API route handler (route.ts/route.tsx)
    ApiRoute,
}

/// A parsed route segment
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum RouteSegment {
    /// Static segment (e.g., "about")
    Static(String),
    /// Dynamic param (e.g., [slug] → :slug)
    Param(String),
    /// Catch-all param (e.g., [...slug] → *slug)
    CatchAll(String),
    /// Optional catch-all (e.g., [[...slug]] → *slug, matches with or without)
    OptionalCatchAll(String),
    /// Route group (e.g., (marketing) — skipped from URL pattern)
    Group(String),
    /// Parallel route slot (e.g., @analytics — skipped from URL pattern)
    Slot(String),
}

impl RouteSegment {
    /// Convert segment to URL pattern string
    pub fn to_pattern(&self) -> String {
        match self {
            RouteSegment::Static(s) => s.clone(),
            RouteSegment::Param(p) => format!(":{}", p),
            RouteSegment::CatchAll(p) => format!("*{}", p),
            RouteSegment::OptionalCatchAll(p) => format!("*{}", p),
            RouteSegment::Group(_) => String::new(), // Skipped from URL
            RouteSegment::Slot(_) => String::new(),  // Skipped from URL
        }
    }

    /// Whether this segment contributes to the URL pattern
    pub fn is_url_segment(&self) -> bool {
        !matches!(self, RouteSegment::Group(_) | RouteSegment::Slot(_))
    }
}

/// The full route table discovered from the app directory
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteTable {
    /// All page routes sorted by specificity (static before dynamic)
    pub routes: Vec<Route>,
    /// Root layout if one exists (app/layout.tsx)
    pub root_layout: Option<String>,
    /// Global not-found page (app/not-found.tsx)
    pub not_found: Option<String>,
    /// Global error boundary (app/global-error.tsx)
    pub global_error: Option<String>,
    /// Root middleware (app/middleware.ts)
    pub middleware: Option<String>,
    /// The app directory path relative to root
    pub app_dir: String,
}

/// Page file names that define a route
const PAGE_FILES: &[&str] = &["page.tsx", "page.ts", "page.jsx", "page.js"];

/// Route handler file names (API endpoints)
const ROUTE_FILES: &[&str] = &["route.tsx", "route.ts", "route.jsx", "route.js"];

/// Layout file names
const LAYOUT_FILES: &[&str] = &["layout.tsx", "layout.ts", "layout.jsx", "layout.js"];

/// Template file names (like layout but re-renders on navigation)
const TEMPLATE_FILES: &[&str] = &["template.tsx", "template.ts", "template.jsx", "template.js"];

/// Loading file names
const LOADING_FILES: &[&str] = &["loading.tsx", "loading.ts", "loading.jsx", "loading.js"];

/// Error boundary file names
const ERROR_FILES: &[&str] = &["error.tsx", "error.ts", "error.jsx", "error.js"];

/// Not-found file names
const NOT_FOUND_FILES: &[&str] = &[
    "not-found.tsx",
    "not-found.ts",
    "not-found.jsx",
    "not-found.js",
];

/// Global error boundary file names
const GLOBAL_ERROR_FILES: &[&str] = &[
    "global-error.tsx",
    "global-error.ts",
    "global-error.jsx",
    "global-error.js",
];

/// Head file names (per-segment head metadata)
const HEAD_FILES: &[&str] = &["head.tsx", "head.ts", "head.jsx", "head.js"];

/// Middleware file names
const MIDDLEWARE_FILES: &[&str] = &[
    "middleware.ts",
    "middleware.tsx",
    "middleware.js",
    "middleware.jsx",
];

/// Scan the app directory and build a route table
pub fn scan_app_dir(root: &Path, app_dir: &str) -> anyhow::Result<RouteTable> {
    let app_path = root.join(app_dir);
    if !app_path.is_dir() {
        return Ok(RouteTable {
            routes: vec![],
            root_layout: None,
            not_found: None,
            global_error: None,
            middleware: None,
            app_dir: app_dir.to_string(),
        });
    }

    let mut routes: Vec<Route> = vec![];
    let root_layout = find_file(&app_path, LAYOUT_FILES).map(|p| relative_path(root, &p));

    let not_found = find_file(&app_path, NOT_FOUND_FILES).map(|p| relative_path(root, &p));

    let global_error = find_file(&app_path, GLOBAL_ERROR_FILES).map(|p| relative_path(root, &p));

    let middleware = find_file(&app_path, MIDDLEWARE_FILES).map(|p| relative_path(root, &p));

    // Recursively scan for page and route handler files
    scan_dir_for_routes(root, &app_path, &app_path, &mut routes, 0)?;

    // Sort routes: static segments before dynamic, shallower before deeper
    routes.sort_by(|a, b| {
        for (sa, sb) in a.segments.iter().zip(b.segments.iter()) {
            let rank_a = match sa {
                RouteSegment::Static(_) => 0,
                RouteSegment::Param(_) => 1,
                RouteSegment::CatchAll(_) => 2,
                RouteSegment::OptionalCatchAll(_) => 3,
                RouteSegment::Group(_) => 0,
                RouteSegment::Slot(_) => 0,
            };
            let rank_b = match sb {
                RouteSegment::Static(_) => 0,
                RouteSegment::Param(_) => 1,
                RouteSegment::CatchAll(_) => 2,
                RouteSegment::OptionalCatchAll(_) => 3,
                RouteSegment::Group(_) => 0,
                RouteSegment::Slot(_) => 0,
            };
            if rank_a != rank_b {
                return rank_a.cmp(&rank_b);
            }
        }
        a.segments.len().cmp(&b.segments.len())
    });

    // Attach layouts, templates, loading, error, and head to routes
    for route in &mut routes {
        let route_file_path = root.join(&route.file);
        let route_dir = route_file_path.parent().unwrap_or(&app_path).to_path_buf();
        let mut current_dir = route_dir.as_path();
        let mut best_layout: Option<String> = None;
        let mut best_template: Option<String> = None;

        // Walk up from the route's directory to find the nearest layout and template
        loop {
            if best_layout.is_none()
                && let Some(layout_path) = find_file(current_dir, LAYOUT_FILES)
            {
                best_layout = Some(relative_path(root, &layout_path));
            }
            if best_template.is_none()
                && let Some(template_path) = find_file(current_dir, TEMPLATE_FILES)
            {
                best_template = Some(relative_path(root, &template_path));
            }
            if current_dir == app_path.as_path() {
                break;
            }
            current_dir = match current_dir.parent() {
                Some(p) if p >= app_path.as_path() => p,
                _ => break,
            };
        }

        route.layout = best_layout.or_else(|| root_layout.clone());
        route.template = best_template;

        // Find loading, error, and head (nearest in the route's directory)
        route.loading = find_file(&route_dir, LOADING_FILES).map(|p| relative_path(root, &p));
        route.error_boundary = find_file(&route_dir, ERROR_FILES).map(|p| relative_path(root, &p));
        route.head = find_file(&route_dir, HEAD_FILES).map(|p| relative_path(root, &p));
    }

    Ok(RouteTable {
        routes,
        root_layout,
        not_found,
        global_error,
        middleware,
        app_dir: app_dir.to_string(),
    })
}

/// Recursively scan a directory for page and route handler files
fn scan_dir_for_routes(
    root: &Path,
    app_path: &Path,
    dir: &Path,
    routes: &mut Vec<Route>,
    depth: usize,
) -> anyhow::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }

    // Check if this directory has a page file
    if let Some(page_path) = find_file(dir, PAGE_FILES) {
        let segments = parse_route_segments(dir, app_path);
        validate_route_segments(&segments, &relative_path(root, dir))?;
        let pattern = build_pattern(&segments);
        let file = relative_path(root, &page_path);

        routes.push(Route {
            pattern,
            file,
            segments,
            layout: None,
            template: None,
            loading: None,
            error_boundary: None,
            head: None,
            depth,
            route_type: RouteType::Page,
        });
    }

    // Check if this directory has a route handler file (API endpoint)
    if let Some(route_path) = find_file(dir, ROUTE_FILES) {
        let segments = parse_route_segments(dir, app_path);
        validate_route_segments(&segments, &relative_path(root, dir))?;
        let pattern = build_pattern(&segments);
        let file = relative_path(root, &route_path);

        routes.push(Route {
            pattern,
            file,
            segments,
            layout: None,
            template: None,
            loading: None,
            error_boundary: None,
            head: None,
            depth,
            route_type: RouteType::ApiRoute,
        });
    }

    // Recurse into subdirectories
    let entries = std::fs::read_dir(dir)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            // Skip private folders (starting with _)
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && (name.starts_with('_') || name.starts_with('.'))
            {
                continue;
            }
            scan_dir_for_routes(root, app_path, &path, routes, depth + 1)?;
        }
    }

    Ok(())
}

/// Refuse route directories whose dynamic segments are pathological
/// (SECURITY-100 #63, ROADMAP goal 71): a param name must be a JavaScript
/// identifier that is not a prototype key, a name may appear once per route,
/// and a route has at most one catch-all, as its last URL segment. With
/// these rules every route is matched segment by segment in linear time.
pub fn validate_route_segments(segments: &[RouteSegment], dir: &str) -> anyhow::Result<()> {
    fn is_ident(name: &str) -> bool {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
            && name.len() <= 64
    }
    let url: Vec<&RouteSegment> = segments.iter().filter(|s| s.is_url_segment()).collect();
    let mut seen = std::collections::HashSet::new();
    for (i, seg) in url.iter().enumerate() {
        let (name, catch_all) = match seg {
            RouteSegment::Param(n) => (n, false),
            RouteSegment::CatchAll(n) | RouteSegment::OptionalCatchAll(n) => (n, true),
            _ => continue,
        };
        if !is_ident(name) || matches!(name.as_str(), "__proto__" | "constructor" | "prototype") {
            anyhow::bail!(
                "route directory {dir}: parameter name `{name}` must be an identifier \
                 (letters, digits, `_`, `$`; not a prototype key)"
            );
        }
        if !seen.insert(name.as_str()) {
            anyhow::bail!("route directory {dir}: parameter `{name}` appears twice");
        }
        if catch_all && i + 1 != url.len() {
            anyhow::bail!(
                "route directory {dir}: catch-all `{name}` must be the last segment of the route"
            );
        }
    }
    Ok(())
}

/// Parse route segments from a directory path relative to the app root
fn parse_route_segments(dir: &Path, app_path: &Path) -> Vec<RouteSegment> {
    let rel = dir.strip_prefix(app_path).unwrap_or(dir);

    let mut segments = vec![];
    for comp in rel.components() {
        let name = comp.as_os_str().to_string_lossy().to_string();
        if name.is_empty() || name == "." {
            continue;
        }

        if name.starts_with("[[") && name.ends_with("]]") {
            // Optional catch-all: [[...slug]]
            let inner = &name[2..name.len() - 2];
            if let Some(rest) = inner.strip_prefix("...") {
                segments.push(RouteSegment::OptionalCatchAll(rest.to_string()));
            }
        } else if name.starts_with('[') && name.ends_with(']') {
            let inner = &name[1..name.len() - 1];
            if let Some(rest) = inner.strip_prefix("...") {
                // Catch-all: [...slug]
                segments.push(RouteSegment::CatchAll(rest.to_string()));
            } else {
                // Dynamic param: [slug]
                segments.push(RouteSegment::Param(inner.to_string()));
            }
        } else if name.starts_with('(') && name.ends_with(')') {
            // Route group: (marketing) — skipped from URL
            segments.push(RouteSegment::Group(name[1..name.len() - 1].to_string()));
        } else if let Some(rest) = name.strip_prefix('@') {
            // Parallel route slot: @analytics — skipped from URL
            segments.push(RouteSegment::Slot(rest.to_string()));
        } else {
            segments.push(RouteSegment::Static(name));
        }
    }

    segments
}

/// Build a URL pattern from route segments (skips groups and slots)
fn build_pattern(segments: &[RouteSegment]) -> String {
    let url_segments: Vec<String> = segments
        .iter()
        .filter(|s| s.is_url_segment())
        .map(|s| s.to_pattern())
        .collect();

    if url_segments.is_empty() {
        return "/".to_string();
    }
    format!("/{}", url_segments.join("/"))
}

/// Find the first matching file from a list of candidate names in a directory
fn find_file(dir: &Path, candidates: &[&str]) -> Option<PathBuf> {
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
    crate::normalize_path(path.strip_prefix(root).unwrap_or(path))
}

impl RouteTable {
    /// Generate a virtual router module that imports all pages and exports a match function
    pub fn generate_router_module(&self) -> String {
        self.render_router_module("Pledge", "/")
    }

    /// Generate a virtual router module with relative imports for production build.
    /// `relative_prefix` is the path from the generated module's directory to the project root
    /// (e.g., "../../" if the module is in .pledge/gen/).
    pub fn generate_router_module_build(&self, relative_prefix: &str) -> String {
        self.render_router_module("Pledge build", relative_prefix)
    }

    /// Shared body for the dev and build router modules — one template so the
    /// two can't drift apart.
    fn render_router_module(&self, generator: &str, prefix: &str) -> String {
        let imports = self.generate_imports(prefix);
        let routes_js = self.generate_routes_js();
        let not_found_var = self.generate_not_found_var(prefix);
        let global_error_var = self.generate_global_error_var(prefix);
        let middleware_var = self.generate_middleware_var(prefix);

        format!(
            r#"// Auto-generated by {generator} — do not edit
// File-based routing from app/ directory

import React from "react";
{imports}

const routes = [
{routes_js}];

const notFound = {not_found_var};
const globalError = {global_error_var};
const middleware = {middleware_var};

// Segment-by-segment matcher: "/blog/:slug" matches one non-empty segment,
// "*rest" (last segment only) the remainder — at least one segment, unless
// the route is an optional catch-all ([[...rest]]). No regular expression
// is built from route names, so matching is linear in the path
// (SECURITY-100 #63).
function matchRoute(pattern, pathname, optional) {{
  if (pattern === "/") return pathname === "/" ? {{}} : null;
  const pp = pattern.split("/");
  const sp = pathname.split("/");
  const params = {{}};
  for (let i = 1; i < pp.length; i++) {{
    const p = pp[i];
    if (p[0] === "*") {{
      const rest = sp.slice(i).join("/");
      if (rest === "" && !optional) return null;
      params[p.slice(1)] = rest;
      return params;
    }}
    if (i >= sp.length) return null;
    if (p[0] === ":") {{
      if (sp[i] === "") return null;
      params[p.slice(1)] = sp[i];
    }} else if (p !== sp[i]) {{
      return null;
    }}
  }}
  return sp.length === pp.length ? params : null;
}}

export function render(pathname) {{
  for (const route of routes) {{
    if (route.type === "api") continue;
    const params = matchRoute(route.pattern, pathname, route.optional);
    if (params) {{
      // Pages receive `{{ params }}` (the same props contract as SSR), and
      // loading.tsx is a Suspense fallback — not a wrapper component.
      let element = React.createElement(route.component, {{ params }});
      if (route.loading) {{
        element = React.createElement(React.Suspense, {{ fallback: React.createElement(route.loading) }}, element);
      }}
      if (route.template) {{
        element = React.createElement(route.template, {{ children: element, params }});
      }}
      if (route.layout) {{
        element = React.createElement(route.layout, {{ children: element, params }});
      }}
      return element;
    }}
  }}
  if (notFound) return React.createElement(notFound);
  return null;
}}

export {{ routes, middleware }};

export function getApiHandler(pathname, method) {{
  for (const route of routes) {{
    if (route.type !== "api") continue;
    const params = matchRoute(route.pattern, pathname, route.optional);
    if (params) {{
      const handler = route.handler && route.handler[method];
      if (handler) return {{ handler, params }};
    }}
  }}
  return null;
}}
"#
        )
    }

    /// Generate import statements for all routes
    fn generate_imports(&self, prefix: &str) -> String {
        let mut imports = String::new();
        for (i, route) in self.routes.iter().enumerate() {
            if route.route_type == RouteType::ApiRoute {
                // API route handlers use named exports (GET, POST, etc.) —
                // import as namespace, not default
                let import_name = format!("Api{}", i);
                imports.push_str(&format!(
                    "import * as {} from {};\n",
                    import_name,
                    crate::bundle::js_str_pub(&format!("{}{}", prefix, route.file))
                ));
                continue;
            }

            let import_name = format!("Page{}", i);
            imports.push_str(&format!(
                "import {} from {};\n",
                import_name,
                crate::bundle::js_str_pub(&format!("{}{}", prefix, route.file))
            ));

            if let Some(layout) = &route.layout {
                let layout_name = format!("Layout{}", i);
                imports.push_str(&format!(
                    "import {} from {};\n",
                    layout_name,
                    crate::bundle::js_str_pub(&format!("{}{}", prefix, layout))
                ));
            }
            if let Some(template) = &route.template {
                let template_name = format!("Template{}", i);
                imports.push_str(&format!(
                    "import {} from {};\n",
                    template_name,
                    crate::bundle::js_str_pub(&format!("{}{}", prefix, template))
                ));
            }
            if let Some(loading) = &route.loading {
                let loading_name = format!("Loading{}", i);
                imports.push_str(&format!(
                    "import {} from {};\n",
                    loading_name,
                    crate::bundle::js_str_pub(&format!("{}{}", prefix, loading))
                ));
            }
            if let Some(error) = &route.error_boundary {
                let error_name = format!("Error{}", i);
                imports.push_str(&format!(
                    "import {} from {};\n",
                    error_name,
                    crate::bundle::js_str_pub(&format!("{}{}", prefix, error))
                ));
            }
            if let Some(head) = &route.head {
                let head_name = format!("Head{}", i);
                imports.push_str(&format!(
                    "import {} from {};\n",
                    head_name,
                    crate::bundle::js_str_pub(&format!("{}{}", prefix, head))
                ));
            }
        }
        // Import not-found component
        if let Some(nf) = &self.not_found {
            imports.push_str(&format!(
                "import NotFound from {};\n",
                crate::bundle::js_str_pub(&format!("{}{}", prefix, nf))
            ));
        }
        // Import global error boundary
        if let Some(ge) = &self.global_error {
            imports.push_str(&format!(
                "import GlobalError from {};\n",
                crate::bundle::js_str_pub(&format!("{}{}", prefix, ge))
            ));
        }
        // Import middleware
        if let Some(mw) = &self.middleware {
            imports.push_str(&format!(
                "import Middleware from {};\n",
                crate::bundle::js_str_pub(&format!("{}{}", prefix, mw))
            ));
        }
        imports
    }

    /// Generate the routes JavaScript array
    fn generate_routes_js(&self) -> String {
        let mut routes_js = String::new();
        for (i, route) in self.routes.iter().enumerate() {
            let type_str = match route.route_type {
                RouteType::Page => "\"page\"",
                RouteType::ApiRoute => "\"api\"",
            };

            if route.route_type == RouteType::ApiRoute {
                // API routes use namespace import — handler is the module object
                // with named exports (GET, POST, PUT, DELETE, etc.)
                let handler_name = format!("Api{}", i);
                routes_js.push_str(&format!(
                    "  {{ pattern: {}, optional: {}, handler: {}, layout: null, template: null, loading: null, error: null, head: null, type: {} }},\n",
                    crate::bundle::js_str_pub(&route.pattern), route.optional_catch_all(), handler_name, type_str
                ));
                continue;
            }

            let import_name = format!("Page{}", i);
            let layout_str = route
                .layout
                .as_ref()
                .map(|_| format!("Layout{}", i))
                .map(|n| n.to_string())
                .unwrap_or_else(|| "null".to_string());
            let template_str = route
                .template
                .as_ref()
                .map(|_| format!("Template{}", i))
                .map(|n| n.to_string())
                .unwrap_or_else(|| "null".to_string());
            let loading_str = route
                .loading
                .as_ref()
                .map(|_| format!("Loading{}", i))
                .map(|n| n.to_string())
                .unwrap_or_else(|| "null".to_string());
            let error_str = route
                .error_boundary
                .as_ref()
                .map(|_| format!("Error{}", i))
                .map(|n| n.to_string())
                .unwrap_or_else(|| "null".to_string());
            let head_str = route
                .head
                .as_ref()
                .map(|_| format!("Head{}", i))
                .map(|n| n.to_string())
                .unwrap_or_else(|| "null".to_string());

            routes_js.push_str(&format!(
                "  {{ pattern: {}, optional: {}, component: {}, layout: {}, template: {}, loading: {}, error: {}, head: {}, type: {} }},\n",
                crate::bundle::js_str_pub(&route.pattern), route.optional_catch_all(), import_name, layout_str, template_str, loading_str, error_str, head_str, type_str
            ));
        }
        routes_js
    }

    /// Generate the not-found variable reference
    fn generate_not_found_var(&self, _prefix: &str) -> String {
        if self.not_found.is_some() {
            "NotFound".to_string()
        } else {
            "null".to_string()
        }
    }

    /// Generate the global error variable reference
    fn generate_global_error_var(&self, _prefix: &str) -> String {
        if self.global_error.is_some() {
            "GlobalError".to_string()
        } else {
            "null".to_string()
        }
    }

    /// Generate the middleware variable reference
    fn generate_middleware_var(&self, _prefix: &str) -> String {
        if self.middleware.is_some() {
            "Middleware".to_string()
        } else {
            "null".to_string()
        }
    }

    /// Check if a pathname matches any route
    pub fn match_path(&self, pathname: &str) -> Option<&Route> {
        self.routes
            .iter()
            .find(|&route| {
                path_matches_pattern(&route.pattern, pathname, route.optional_catch_all())
            })
            .map(|v| v as _)
    }
}

/// Check if a pathname matches a pattern (simple version). A trailing
/// `*rest` needs at least one non-empty segment unless `optional` (an
/// `[[...rest]]` route; BUGS-2026-12-17 pledgepack #42).
fn path_matches_pattern(pattern: &str, pathname: &str, optional: bool) -> bool {
    if pattern == "/" {
        return pathname == "/";
    }

    let pattern_parts: Vec<&str> = pattern.trim_start_matches('/').split('/').collect();
    let path_parts: Vec<&str> = pathname.trim_start_matches('/').split('/').collect();

    if let Some(last) = pattern_parts.last()
        && last.starts_with('*')
    {
        let fixed = pattern_parts.len() - 1;
        if path_parts.len() < fixed {
            return false;
        }
        let rest_empty = path_parts[fixed..].iter().all(|s| s.is_empty());
        if rest_empty && !optional {
            return false;
        }
        return pattern_parts[..fixed]
            .iter()
            .zip(&path_parts[..fixed])
            .all(|(pp, xp)| (pp.starts_with(':') && !xp.is_empty()) || pp == xp);
    }

    if pattern_parts.len() != path_parts.len() {
        return false;
    }

    for (pp, xp) in pattern_parts.iter().zip(path_parts.iter()) {
        if pp.starts_with(':') || pp.starts_with('*') {
            continue;
        }
        if pp != xp {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_app_dir(root: &Path, files: &[(&str, &str)]) -> RouteTable {
        for (rel_path, content) in files {
            let full = root.join("app").join(rel_path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&full, content).unwrap();
        }
        scan_app_dir(root, "app").unwrap()
    }

    #[test]
    fn test_scan_simple_page() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[("page.tsx", "export default function Home() {}")],
        );
        assert_eq!(table.routes.len(), 1);
        assert_eq!(table.routes[0].pattern, "/");
        assert_eq!(table.routes[0].file, "app/page.tsx");
        assert_eq!(table.routes[0].route_type, RouteType::Page);
    }

    #[test]
    fn test_scan_nested_page() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[("about/page.tsx", "export default function About() {}")],
        );
        assert_eq!(table.routes.len(), 1);
        assert_eq!(table.routes[0].pattern, "/about");
        assert_eq!(table.routes[0].file, "app/about/page.tsx");
    }

    #[test]
    fn test_scan_dynamic_param() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[(
                "blog/[slug]/page.tsx",
                "export default function BlogPost() {}",
            )],
        );
        assert_eq!(table.routes.len(), 1);
        assert_eq!(table.routes[0].pattern, "/blog/:slug");
        assert!(matches!(
            &table.routes[0].segments[1],
            RouteSegment::Param(s) if s == "slug"
        ));
    }

    #[test]
    fn test_scan_catch_all() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[(
                "docs/[...path]/page.tsx",
                "export default function Doc() {}",
            )],
        );
        assert_eq!(table.routes.len(), 1);
        assert_eq!(table.routes[0].pattern, "/docs/*path");
        assert!(matches!(
            &table.routes[0].segments[1],
            RouteSegment::CatchAll(s) if s == "path"
        ));
    }

    #[test]
    fn test_scan_optional_catch_all() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[(
                "shop/[[...category]]/page.tsx",
                "export default function Shop() {}",
            )],
        );
        assert_eq!(table.routes.len(), 1);
        assert_eq!(table.routes[0].pattern, "/shop/*category");
        assert!(matches!(
            &table.routes[0].segments[1],
            RouteSegment::OptionalCatchAll(s) if s == "category"
        ));
    }

    #[test]
    fn test_scan_route_group() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[(
                "(marketing)/page.tsx",
                "export default function Marketing() {}",
            )],
        );
        assert_eq!(table.routes.len(), 1);
        assert_eq!(table.routes[0].pattern, "/");
        assert!(matches!(
            &table.routes[0].segments[0],
            RouteSegment::Group(s) if s == "marketing"
        ));
    }

    #[test]
    fn test_scan_parallel_route() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[(
                "@analytics/page.tsx",
                "export default function Analytics() {}",
            )],
        );
        assert_eq!(table.routes.len(), 1);
        assert_eq!(table.routes[0].pattern, "/");
        assert!(matches!(
            &table.routes[0].segments[0],
            RouteSegment::Slot(s) if s == "analytics"
        ));
    }

    #[test]
    fn test_scan_api_route() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[("api/hello/route.ts", "export function GET() {}")],
        );
        assert_eq!(table.routes.len(), 1);
        assert_eq!(table.routes[0].pattern, "/api/hello");
        assert_eq!(table.routes[0].route_type, RouteType::ApiRoute);
    }

    #[test]
    fn test_scan_multiple_routes() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("page.tsx", "export default function Home() {}"),
                ("about/page.tsx", "export default function About() {}"),
                ("blog/[slug]/page.tsx", "export default function Post() {}"),
                ("api/users/route.ts", "export function GET() {}"),
            ],
        );
        assert_eq!(table.routes.len(), 4);
    }

    #[test]
    fn test_scan_layout_detection() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("layout.tsx", "export default function RootLayout() {}"),
                ("page.tsx", "export default function Home() {}"),
                (
                    "about/layout.tsx",
                    "export default function AboutLayout() {}",
                ),
                ("about/page.tsx", "export default function About() {}"),
            ],
        );
        assert!(table.root_layout.is_some());
        let about_route = table.routes.iter().find(|r| r.pattern == "/about").unwrap();
        assert!(about_route.layout.is_some());
        let home_route = table.routes.iter().find(|r| r.pattern == "/").unwrap();
        assert!(home_route.layout.is_some());
    }

    #[test]
    fn test_scan_middleware_detection() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("middleware.ts", "export function middleware() {}"),
                ("page.tsx", "export default function Home() {}"),
            ],
        );
        assert!(table.middleware.is_some());
    }

    #[test]
    fn test_scan_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("not-found.tsx", "export default function NotFound() {}"),
                ("page.tsx", "export default function Home() {}"),
            ],
        );
        assert!(table.not_found.is_some());
    }

    #[test]
    fn test_scan_global_error() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                (
                    "global-error.tsx",
                    "export default function GlobalError() {}",
                ),
                ("page.tsx", "export default function Home() {}"),
            ],
        );
        assert!(table.global_error.is_some());
    }

    #[test]
    fn test_scan_empty_app_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("app")).unwrap();
        let table = scan_app_dir(dir.path(), "app").unwrap();
        assert!(table.routes.is_empty());
        assert!(table.root_layout.is_none());
    }

    #[test]
    fn test_scan_nonexistent_app_dir() {
        let dir = tempfile::tempdir().unwrap();
        let table = scan_app_dir(dir.path(), "app").unwrap();
        assert!(table.routes.is_empty());
    }

    #[test]
    fn test_route_segment_to_pattern() {
        assert_eq!(
            RouteSegment::Static("about".to_string()).to_pattern(),
            "about"
        );
        assert_eq!(
            RouteSegment::Param("slug".to_string()).to_pattern(),
            ":slug"
        );
        assert_eq!(
            RouteSegment::CatchAll("path".to_string()).to_pattern(),
            "*path"
        );
        assert_eq!(
            RouteSegment::OptionalCatchAll("cat".to_string()).to_pattern(),
            "*cat"
        );
        assert_eq!(RouteSegment::Group("grp".to_string()).to_pattern(), "");
        assert_eq!(RouteSegment::Slot("slot".to_string()).to_pattern(), "");
    }

    #[test]
    fn test_route_segment_is_url_segment() {
        assert!(RouteSegment::Static("a".to_string()).is_url_segment());
        assert!(RouteSegment::Param("p".to_string()).is_url_segment());
        assert!(!RouteSegment::Group("g".to_string()).is_url_segment());
        assert!(!RouteSegment::Slot("s".to_string()).is_url_segment());
    }

    #[test]
    fn test_path_matches_pattern_static() {
        assert!(path_matches_pattern("/", "/", false));
        assert!(!path_matches_pattern("/", "/about", false));
        assert!(path_matches_pattern("/about", "/about", false));
        assert!(!path_matches_pattern("/about", "/blog", false));
    }

    #[test]
    fn test_path_matches_pattern_dynamic() {
        assert!(path_matches_pattern(
            "/blog/:slug",
            "/blog/hello-world",
            false
        ));
        assert!(path_matches_pattern("/blog/:slug", "/blog/123", false));
        assert!(!path_matches_pattern("/blog/:slug", "/blog", false));
        assert!(!path_matches_pattern("/blog/:slug", "/blog/a/b", false));
    }

    #[test]
    fn test_path_matches_pattern_catch_all() {
        assert!(path_matches_pattern("/docs/*path", "/docs/a", false));
        assert!(path_matches_pattern("/docs/*path", "/docs/a/b/c", false));
        // BUGS-2026-12-17 pledgepack #42: a required catch-all needs a
        // segment; only the optional one matches the bare prefix.
        assert!(!path_matches_pattern("/docs/*path", "/docs", false));
        assert!(!path_matches_pattern("/docs/*path", "/docs/", false));
        assert!(path_matches_pattern("/docs/*path", "/docs", true));
        assert!(!path_matches_pattern("/docs/*path", "/blog/a", false));
    }

    #[test]
    fn test_route_table_match_path() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("page.tsx", "export default function Home() {}"),
                ("about/page.tsx", "export default function About() {}"),
                ("blog/[slug]/page.tsx", "export default function Post() {}"),
            ],
        );
        assert!(table.match_path("/").is_some());
        assert!(table.match_path("/about").is_some());
        assert!(table.match_path("/blog/my-post").is_some());
        assert!(table.match_path("/nonexistent").is_none());
    }

    /// BUGS-2026-12-17 pledgepack #42: `[...slug]` needs a segment,
    /// `[[...slug]]` does not — in the Rust matcher and the generated
    /// client router alike.
    #[test]
    fn required_catch_all_does_not_match_zero_segments() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("blog/[...slug]/page.tsx", "export default function P() {}"),
                (
                    "docs/[[...slug]]/page.tsx",
                    "export default function D() {}",
                ),
            ],
        );
        assert!(table.match_path("/blog/a/b").is_some());
        assert!(table.match_path("/blog").is_none());
        assert!(table.match_path("/docs").is_some());
        assert!(table.match_path("/docs/x").is_some());
        let module = table.generate_router_module();
        assert!(module.contains("optional: false"), "{module}");
        assert!(module.contains("optional: true"), "{module}");
        let start = module.find("function matchRoute").unwrap();
        let end = module.find("export function render").unwrap();
        let script = format!(
            "{}\nconsole.log(JSON.stringify([matchRoute('/blog/*slug','/blog',false),matchRoute('/blog/*slug','/blog/',false),matchRoute('/blog/*slug','/blog/a/b',false),matchRoute('/docs/*slug','/docs',true)]));",
            &module[start..end]
        );
        std::fs::write(dir.path().join("m.js"), script).unwrap();
        if let Ok(o) = std::process::Command::new("node")
            .arg("m.js")
            .current_dir(dir.path())
            .output()
        {
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            assert_eq!(
                String::from_utf8_lossy(&o.stdout).trim(),
                r#"[null,null,{"slug":"a/b"},{"slug":""}]"#
            );
        }
    }

    #[test]
    fn test_generate_router_module_contains_imports() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("page.tsx", "export default function Home() {}"),
                ("about/page.tsx", "export default function About() {}"),
            ],
        );
        let module = table.generate_router_module();
        assert!(module.contains("import Page0 from \"/app/page.tsx\""));
        assert!(module.contains("import Page1 from \"/app/about/page.tsx\""));
        assert!(module.contains("export function render(pathname)"));
        assert!(module.contains("export function getApiHandler(pathname, method)"));
    }

    #[test]
    fn test_generate_router_module_api_namespace_import() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("page.tsx", "export default function Home() {}"),
                ("api/hello/route.ts", "export function GET() {}"),
            ],
        );
        let module = table.generate_router_module();
        assert!(module.contains("import * as Api1 from \"/app/api/hello/route.ts\""));
        assert!(module.contains("handler: Api1"));
    }

    #[test]
    fn test_generate_router_module_skips_api_in_render() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("page.tsx", "export default function Home() {}"),
                ("api/hello/route.ts", "export function GET() {}"),
            ],
        );
        let module = table.generate_router_module();
        assert!(module.contains("if (route.type === \"api\") continue;"));
    }

    #[test]
    fn test_generate_router_module_build_relative_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[("page.tsx", "export default function Home() {}")],
        );
        let module = table.generate_router_module_build("../../");
        assert!(module.contains("import Page0 from \"../../app/page.tsx\""));
    }

    #[test]
    fn test_generate_router_module_page_props_and_loading_suspense() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("page.tsx", "export default function Home() {}"),
                ("loading.tsx", "export default function Loading() {}"),
                ("blog/[slug]/page.tsx", "export default function Post() {}"),
            ],
        );
        for module in [
            table.generate_router_module(),
            table.generate_router_module_build("../../"),
        ] {
            // Pages get `{ params }` like SSR — spreading params as props made
            // `({ params }) => params.slug` throw on every dynamic route.
            assert!(module.contains("React.createElement(route.component, { params })"));
            assert!(!module.contains("React.createElement(route.component, params)"));
            // loading.tsx is a Suspense fallback; rendering it as a wrapper
            // showed the fallback forever and dropped the page.
            assert!(module.contains(
                "React.createElement(React.Suspense, { fallback: React.createElement(route.loading) }, element)"
            ));
            assert!(!module.contains("React.createElement(route.loading, { children: element })"));
            // Params come from the segment matcher (no RegExp built from
            // route text): `:name` takes one segment, `*name` the rest.
            assert!(module.contains("params[p.slice(1)] = sp[i];"));
            assert!(module.contains(r#"const rest = sp.slice(i).join("/");"#));
            assert!(module.contains("params[p.slice(1)] = rest;"));
            assert!(!module.contains("new RegExp"));
        }
    }

    #[test]
    fn test_generate_router_module_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("page.tsx", "export default function Home() {}"),
                ("not-found.tsx", "export default function NotFound() {}"),
            ],
        );
        let module = table.generate_router_module();
        assert!(module.contains("import NotFound from \"/app/not-found.tsx\""));
        assert!(module.contains("const notFound = NotFound"));
    }

    #[test]
    fn test_generate_router_module_middleware() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("page.tsx", "export default function Home() {}"),
                ("middleware.ts", "export function middleware() {}"),
            ],
        );
        let module = table.generate_router_module();
        assert!(module.contains("import Middleware from \"/app/middleware.ts\""));
        assert!(module.contains("const middleware = Middleware"));
    }

    #[test]
    fn test_route_sorting_static_before_dynamic() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("blog/[slug]/page.tsx", "export default function Post() {}"),
                (
                    "blog/latest/page.tsx",
                    "export default function Latest() {}",
                ),
            ],
        );
        let latest_idx = table
            .routes
            .iter()
            .position(|r| r.pattern == "/blog/latest");
        let slug_idx = table.routes.iter().position(|r| r.pattern == "/blog/:slug");
        assert!(latest_idx < slug_idx);
    }

    #[test]
    fn psx_files_are_not_routes() {
        // `.psx` was removed (CONTRACT §8): a stray page.psx is ignored.
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[("page.psx", "export default function Home() {}")],
        );
        assert!(table.routes.is_empty());
    }

    #[test]
    fn test_private_dirs_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let table = create_app_dir(
            dir.path(),
            &[
                ("page.tsx", "export default function Home() {}"),
                ("_components/Button.tsx", "export function Button() {}"),
            ],
        );
        assert_eq!(table.routes.len(), 1);
    }
}

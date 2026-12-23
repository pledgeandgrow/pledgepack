//! Dev server with HMR support
//!
//! Serves modules on-demand (lazy bundling like Turbopack):
//!   1. Browser requests / → serve index.html
//!   2. index.html loads /src/index.tsx → transform on-the-fly with Oxc
//!   3. Import specifiers rewritten to browser-compatible URLs
//!   4. File changes → notify watcher → WebSocket push → HMR update

use anyhow::Result;
use axum::{
    Router,
    extract::{Path, State, WebSocketUpgrade, ws::Message},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use pledgepack_core::diagnostics as pledge_diagnostics;
use pledgepack_core::module::ModuleKind;
use pledgepack_core::transform as pledge_transform;
use pledgepack_core::{BuildEngine, PledgeConfig, normalize_path};
// Printing goes through `term`: no colour codes in files and pipes, no panic
// when a pipe closes.
#[allow(unused_macros)]
macro_rules! println {
    () => { pledgepack_core::term::out("\n") };
    ($($t:tt)*) => { pledgepack_core::term::out(&(format!($($t)*) + "\n")) };
}
#[allow(unused_macros)]
macro_rules! print {
    ($($t:tt)*) => { pledgepack_core::term::out(&format!($($t)*)) };
}
#[allow(unused_macros)]
macro_rules! eprintln {
    () => { pledgepack_core::term::err("\n") };
    ($($t:tt)*) => { pledgepack_core::term::err(&(format!($($t)*) + "\n")) };
}
#[allow(unused_macros)]
macro_rules! eprint {
    ($($t:tt)*) => { pledgepack_core::term::err(&format!($($t)*)) };
}

#[cfg(not(feature = "js-plugins"))]
pub mod js_plugins_off;
#[cfg(not(feature = "js-plugins"))]
use js_plugins_off as pledgepack_js_plugin_host;
#[cfg(not(feature = "js-plugins"))]
use js_plugins_off::JsPluginHost;
#[cfg(feature = "js-plugins")]
use pledgepack_js_plugin_host::JsPluginHost;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{RwLock, mpsc};
use tracing::{info, warn};

pub use plugin_hooks::PluginHookService;

mod dev_cache;
mod fs_guard;
mod hmr_diff;
mod imports;
mod lazy_pipeline;
mod middleware;
mod origin_guard;
mod plugin_hooks;
mod shell_generator;
mod watcher;

/// Entry points for `fuzz/` (ROADMAP goal 70 / SECURITY-100 #62). Not a
/// stable API.
#[doc(hidden)]
pub mod fuzzing {
    use std::path::{Path, PathBuf};

    /// The request-path guard: `Some(path)` only for a servable file, which
    /// is always inside `root`.
    pub fn resolve_request(root: &Path, request_path: &str) -> Option<PathBuf> {
        let rel = request_path.trim_start_matches(['/', '\\']);
        let candidate = root.join(rel);
        crate::fs_guard::resolve_servable(root, request_path, &candidate).ok()
    }

    /// The dev import-map builder over the project at `root`.
    pub fn import_map(root: &Path) -> String {
        let config = pledgepack_core::config::PledgeConfig {
            root: root.to_path_buf(),
            ..Default::default()
        };
        crate::imports::Imports::new(&config).import_map()
    }
}

/// Maximum number of entries in the transformed-module cache before eviction.
const MAX_MODULE_CACHE_SIZE: usize = 1000;
/// Maximum response body size for files served by the dev server (100 MB).
const MAX_RESPONSE_SIZE: usize = 100 * 1024 * 1024;

/// Insert into a bounded `HashMap`, evicting an existing entry when at capacity.
///
/// This is an approximate (amortized) bound rather than a true LRU — `HashMap`
/// keeps no insertion order and the `lru` crate is not a dependency, so we
/// evict the first key yielded by the map's iterator. Existing keys are
/// refreshed in place without counting against the limit.
fn bounded_insert<V>(map: &mut HashMap<String, V>, key: String, value: V, max_entries: usize) {
    if !map.contains_key(&key) && map.len() >= max_entries {
        // Evict an entry to make room (approximate eviction — see doc comment)
        if let Some(evict_key) = map.keys().next().cloned() {
            map.remove(&evict_key);
        }
    }
    map.insert(key, value);
}

/// Canonicalize `path`, walking up to its nearest existing ancestor and
/// re-appending the (non-existent) trailing components if `path` itself
/// doesn't exist. Falls back to `path` unchanged if no ancestor exists
/// (e.g. a bare relative path with no existing parent).
fn canonicalize_from_nearest_ancestor(path: &std::path::Path) -> std::path::PathBuf {
    let mut ancestor = path;
    let mut trailing: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        match std::fs::canonicalize(ancestor) {
            Ok(mut resolved) => {
                for part in trailing.iter().rev() {
                    resolved.push(part);
                }
                return resolved;
            }
            Err(_) => match ancestor.parent() {
                Some(parent) => {
                    if let Some(name) = ancestor.file_name() {
                        trailing.push(name);
                    }
                    ancestor = parent;
                }
                None => return path.to_path_buf(),
            },
        }
    }
}

/// Returns true if `path` is within `base` after canonicalization.
/// Handles `..` traversal attempts safely.
fn is_path_within(path: &std::path::Path, base: &std::path::Path) -> bool {
    // Lexical check first, before any filesystem call. A request part that
    // is absolute or carries a Windows prefix (`\\host\share`, `C:\`)
    // replaced `base` in the caller's `base.join(..)`. Canonicalizing such a
    // path is itself the attack on Windows: for `\\host\share` the OS
    // connects to that host and sends the user's NTLM hash.
    // The same pass refuses a `..` that climbs above `base`: the canonical
    // fallback below cannot be trusted with it, because
    // `canonicalize_from_nearest_ancestor` drops `..` components that sit
    // under directories that do not exist.
    let Ok(rest) = path.strip_prefix(base) else {
        return false;
    };
    let mut depth = 0usize;
    for c in rest.components() {
        match c {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => return false,
            std::path::Component::ParentDir => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            std::path::Component::CurDir => {}
            std::path::Component::Normal(_) => depth += 1,
        }
    }
    // First, try canonicalization — this resolves symlinks, so a symlink inside
    // the project root pointing outside it cannot bypass the check.
    //
    // `path` frequently doesn't exist yet (a candidate file the caller is
    // about to check before it's written, or a path under a directory that
    // was never created — e.g. no `public/` dir in the project root), so
    // `canonicalize(path)` fails while `canonicalize(base)` (the project
    // root, which always exists) succeeds. Comparing an un-resolved `path`
    // against a resolved `base` then spuriously fails whenever `base` sits
    // behind a symlink the OS resolves transparently — macOS's
    // `/var` -> `/private/var` temp-dir symlink, or Windows' `\\?\`
    // extended-length prefix on canonicalized paths — even though `path`
    // and `base` describe the same real location. Resolve `path` from its
    // nearest existing ancestor instead, so both sides go through the same
    // symlink/prefix resolution.
    let canonical_base = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
    let canonical_path = canonicalize_from_nearest_ancestor(path);

    if canonical_path.starts_with(&canonical_base) {
        return true;
    }

    // Fall back to lexical normalization for paths that don't exist yet
    // (canonicalize fails on non-existent paths)
    let mut normalized = std::path::PathBuf::new();
    for component in canonical_path.components() {
        match component {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized.starts_with(&canonical_base)
}

/// A Unix domain socket listener for the dev server (Unix platforms only)
/// so [`serve_conns`] can accept connections on a `tokio::net::UnixListener`.
#[cfg(unix)]
struct UnixSocketListener {
    listener: tokio::net::UnixListener,
}

#[cfg(unix)]
impl axum::serve::Listener for UnixSocketListener {
    type Io = tokio::net::UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok(pair) => return pair,
                Err(e) => {
                    tracing::warn!("Unix socket accept error: {}", e);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// SECURITY-100 goal 22 (second half): the socket file's 0600 mode stops
/// other local users from *connecting*, but mode bits can be loosened by
/// ACLs or an admin — verify the peer's effective uid matches ours at
/// accept time as the second layer. Fail closed when the platform can't
/// tell us who connected.
#[cfg(unix)]
fn peer_uid_matches(stream: &tokio::net::UnixStream) -> bool {
    use std::os::unix::io::AsRawFd;
    peer_uid(stream.as_raw_fd()).is_some_and(|uid| uid == unsafe { libc::geteuid() })
}

/// The effective uid of the process on the other end of `fd`, or `None`
/// when the platform call fails.
#[cfg(target_os = "linux")]
fn peer_uid(fd: std::os::unix::io::RawFd) -> Option<libc::uid_t> {
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        ) != 0
        {
            return None;
        }
        Some(cred.uid)
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn peer_uid(fd: std::os::unix::io::RawFd) -> Option<libc::uid_t> {
    unsafe {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        if libc::getpeereid(fd, &mut uid, &mut gid) != 0 {
            return None;
        }
        Some(uid)
    }
}

/// Bind the unix socket: remove a stale file left by a previous run, bind,
/// then restrict the socket to its owner (0600) — SECURITY-100 goal 22.
/// Without the chmod the umask decides (often 0755), letting any local user
/// drive the dev server and its filesystem exposure.
#[cfg(unix)]
fn bind_unix_listener(socket_path: &str) -> Result<tokio::net::UnixListener> {
    // Only a leftover socket is removed: a regular file at this path (a
    // mistyped `unix_socket`) must never be deleted.
    if let Ok(meta) = std::fs::symlink_metadata(socket_path) {
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_socket() {
            anyhow::bail!("{socket_path} exists and is not a socket; refusing to replace it");
        }
        std::fs::remove_file(socket_path)?;
    }
    let listener = tokio::net::UnixListener::bind(socket_path)?;
    std::fs::set_permissions(
        socket_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    Ok(listener)
}

/// Start the dev server on a Unix domain socket instead of TCP (Unix only).
/// Removes a stale socket file before binding and cleans it up on shutdown.
#[cfg(unix)]
async fn start_unix_server(app: axum::Router, socket_path: &str) -> Result<()> {
    let listener = bind_unix_listener(socket_path)?;
    tracing::info!("Dev server listening on unix://{}", socket_path);
    let result = serve_conns(
        UnixSocketListener { listener },
        |stream| async move {
            if peer_uid_matches(&stream) {
                Some(stream)
            } else {
                tracing::warn!("unix-socket client with foreign uid rejected");
                None
            }
        },
        app,
        shutdown_signal(),
    )
    .await;
    // Clean up the socket file on shutdown
    let _ = std::fs::remove_file(socket_path);
    result
}

/// An accepted connection that holds a semaphore permit against the global
/// connection cap for its entire lifetime — dropped (freeing the slot) when
/// the connection closes.
struct PermitIo<I> {
    io: I,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl<I: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for PermitIo<I> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<I: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for PermitIo<I> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_write(cx, data)
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

/// Drive connections on `listener` through `app` — SECURITY-100 goal 24:
/// slow-loris and connection-exhaustion defenses that `axum::serve` cannot
/// express (it hides hyper's own accept loop):
///
/// - **Header-read timeout**: a connection that hasn't completed its HTTP/1
///   request head within `PLEDGE_DEV_HEADER_READ_TIMEOUT_SECS` (default 15)
///   is dropped by hyper. Body/handler time is covered separately by the
///   `TimeoutLayer` in the guard stack.
/// - **Connection cap**: at most `PLEDGE_DEV_MAX_CONNECTIONS` (default 2048,
///   `0` = unlimited) sockets are held open at once; excess accepts are
///   closed immediately rather than queued, so a flood of held-open or
///   stalled sockets can't starve real clients.
/// - **TLS handshakes run per-connection** inside `wrap` under a timeout —
///   a client that opens TCP but never completes the handshake used to
///   stall the whole accept loop.
///
/// `wrap` converts an accepted stream into the IO hyper serves, and may
/// return `None` to refuse (TLS handshake failure, unix peer-uid check).
/// Graceful drain on Ctrl+C via `GracefulShutdown`.
async fn serve_conns<L, I, W, Fut>(
    mut listener: L,
    wrap: W,
    app: Router,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()>
where
    L: axum::serve::Listener,
    L::Io: Send + 'static,
    W: Fn(L::Io) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Option<I>> + Send,
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use hyper_util::{
        rt::{TokioExecutor, TokioIo, TokioTimer},
        server::{conn::auto, graceful::GracefulShutdown},
    };

    let max_conns = max_connections(std::env::var("PLEDGE_DEV_MAX_CONNECTIONS").ok().as_deref());
    let header_read_timeout = std::time::Duration::from_secs(
        std::env::var("PLEDGE_DEV_HEADER_READ_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(15),
    );

    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(max_conns));
    let grace = GracefulShutdown::new();
    let mut conns = tokio::task::JoinSet::new();

    loop {
        let (stream, _addr) = tokio::select! {
            biased;
            _ = shutdown_rx.wait_for(|v| *v) => break,
            accepted = listener.accept() => accepted,
        };

        let Ok(permit) = sem.clone().try_acquire_owned() else {
            tracing::warn!("dev-server connection cap ({max_conns}) reached — dropping connection");
            drop(stream);
            continue;
        };

        let wrap = wrap.clone();
        let app = app.clone();
        let watcher = grace.watcher();
        conns.spawn(async move {
            let Some(io) = wrap(stream).await else {
                return; // refused (TLS failure, peer check) — slot freed
            };
            let io = PermitIo {
                io,
                _permit: permit,
            };
            let svc = hyper::service::service_fn(
                move |req: hyper::Request<hyper::body::Incoming>| {
                    let app = app.clone();
                    async move {
                        tower::ServiceExt::oneshot(app, req.map(axum::body::Body::new))
                            .await
                    }
                },
            );
            let mut builder = auto::Builder::new(TokioExecutor::new());
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(header_read_timeout);
            builder.http2().timer(TokioTimer::new());
            let conn =
                builder.serve_connection_with_upgrades(TokioIo::new(io), svc);
            if let Err(e) = watcher.watch(conn).await {
                tracing::debug!("connection error: {e}");
            }
        });
    }

    // Stop accepting, then let in-flight connections drain.
    grace.shutdown().await;
    while conns.join_next().await.is_some() {}
    Ok(())
}
/// every axum route handler.
///
/// All mutable fields are behind `RwLock` so handlers can be serviced
/// concurrently on the multi-threaded tokio runtime.
pub struct DevServerState {
    /// The build engine used to transform modules on demand.
    pub engine: RwLock<BuildEngine>,
    /// The resolved PledgePack configuration for this server.
    pub config: Arc<PledgeConfig>,
    /// Sender side of the HMR broadcast channel; file watcher events are
    /// pushed here and forwarded to all connected browser clients.
    pub hmr_tx: mpsc::UnboundedSender<HmrUpdate>,
    /// Per-client senders for each connected HMR WebSocket.
    /// One bounded queue per browser (`HMR_CLIENT_QUEUE`): a stalled tab is
    /// dropped rather than buffering module updates without limit.
    pub hmr_clients: RwLock<Vec<mpsc::Sender<HmrUpdate>>>,
    /// Import graph: module path → set of modules that import it (dependents)
    pub import_graph: RwLock<imports::ImportGraph>,
    /// Lazy-initialized transform pipeline (cold boot optimization)
    pub lazy_pipeline: RwLock<lazy_pipeline::LazyPipeline>,
    /// Module cache: path → last transformed output (for HMR diff computation)
    pub module_cache: RwLock<std::collections::HashMap<String, String>>,
    /// Import patterns per module: path → sorted import specifiers (for on-demand optimization)
    pub import_patterns: RwLock<std::collections::HashMap<String, Vec<String>>>,
    /// Middleware chain for request processing
    pub middleware_chain: RwLock<Vec<middleware::MiddlewareFn>>,
    /// Multi-entry HTML files: entry name → HTML content
    pub entries: RwLock<Vec<EntryConfig>>,
    /// Per-module plugin hooks (`resolveId` for `/@id/` virtual modules,
    /// `load`, chained `transform`) driven through the same
    /// [`pledgepack_core::plugin_hooks::PluginHooks`] trait as production
    /// builds. `None` when no plugin defines any of those hooks.
    pub plugin_hooks: Option<Arc<PluginHookService>>,
    /// Persistent transform cache (goal 136).
    pub dev_cache: dev_cache::DevCache,
    /// Component edits keep the page's state (React Refresh).
    pub fast_refresh: bool,
    /// Where each import points (aliases, packages, pre-bundles).
    pub imports: imports::Imports,
    /// Pages render an import map; listing every package costs a directory
    /// walk, so it is made once.
    pub import_map: std::sync::OnceLock<String>,
    /// ROADMAP-2 goal 141 (CONTRACT-V3 §6): `node_modules/…` files a served
    /// module imports. With a v2 policy only these, the import map's
    /// targets and the pre-bundles are served from `node_modules`.
    pub node_modules_imported: std::sync::RwLock<std::collections::HashSet<String>>,
    /// `node_modules/…` targets of the import map (computed once).
    pub import_map_targets: std::sync::OnceLock<std::collections::HashSet<String>>,
}

impl DevServerState {
    fn import_map(&self) -> &str {
        self.import_map.get_or_init(|| self.imports.import_map())
    }

    /// Whether a served module imports `file`, so it may be served although
    /// it is outside the project or not of a servable type.
    fn is_imported_file(&self, request_path: &str, file: &std::path::Path) -> bool {
        fs_guard::resolve_imported(&self.config.root, request_path, file, |f| {
            self.imports.is_imported(f)
        })
        .is_some()
    }

    /// Goal 141: remember the `node_modules` files `imports` (specifiers of
    /// the served module `path`) point at.
    fn record_node_modules_imports(&self, path: &str, imports: &[String]) {
        if self.config.dev_server.contract.is_none() {
            return;
        }
        if let Ok(mut seen) = self.node_modules_imported.write() {
            for dep in imports {
                let n = normalize_module_path(dep, path);
                let n = n.split(['?', '#']).next().unwrap_or(&n);
                if n.starts_with("node_modules/") && seen.len() < 200_000 {
                    seen.insert(n.to_string());
                }
            }
        }
    }

    /// Goal 141: may `path` (request path without the leading `/`) be read
    /// from `node_modules`? Always outside `node_modules` and without a v2
    /// policy; with one, only resolved modules: pre-bundles, import-map
    /// targets and files a served module imports.
    fn node_modules_allowed(&self, path: &str) -> bool {
        if self.config.dev_server.contract.is_none() {
            return true;
        }
        // Normalize before the prefix checks: `.pledge-deps/%2e%2e/pkg/x.js`
        // or `src/../node_modules/x.js` must not pass as "outside node_modules"
        // or "a pre-bundle". Any `..` (after decoding) is refused outright.
        let Some(norm) = normalize_node_modules_request(path) else {
            return false;
        };
        let lower = norm.to_ascii_lowercase();
        if !lower.starts_with("node_modules/") || lower.starts_with("node_modules/.pledge-deps/") {
            return true;
        }
        let key = norm.as_str();
        if self
            .node_modules_imported
            .read()
            .is_ok_and(|s| s.contains(key))
        {
            return true;
        }
        self.import_map_targets
            .get_or_init(|| {
                let json = self.import_map().replace("\\u003c", "<");
                let mut out = std::collections::HashSet::new();
                fn walk(v: &serde_json::Value, out: &mut std::collections::HashSet<String>) {
                    match v {
                        serde_json::Value::String(s) if s.starts_with("/node_modules/") => {
                            out.insert(s.trim_start_matches('/').to_string());
                        }
                        serde_json::Value::Object(m) => m.values().for_each(|x| walk(x, out)),
                        _ => {}
                    }
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
                    walk(&v, &mut out);
                }
                out
            })
            .contains(key)
    }
}

/// Configuration for a multi-entry dev server
#[derive(Debug, Clone)]
pub struct EntryConfig {
    /// Entry name (e.g., "index", "admin", "mobile")
    pub name: String,
    /// HTML file path relative to root
    pub html_file: String,
    /// JS entry module path
    pub entry_module: String,
}

/// An HMR update message sent to browser clients over the
/// `/__pledge_hmr` WebSocket.
///
/// Serialized as JSON; optional fields are omitted when absent so the
/// payload stays small. The `update_type` discriminant (e.g.
/// `"js-update"`, `"css-update"`, `"error"`, `"full-reload"`) tells the
/// client runtime how to apply the update.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct HmrUpdate {
    /// Update kind discriminator (serialized as `"type"`).
    #[serde(rename = "type")]
    pub update_type: String,
    /// Project-relative path of the module that changed.
    pub path: String,
    /// Human-readable message (used for error overlays).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// File where an error originated, if different from `path`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Replacement CSS payload for `css-update` messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub css: Option<String>,
    /// Error stack trace for the overlay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    /// 1-based line number of an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// 1-based column number of an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    /// Modules that depend on the changed module (HMR boundary walk).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deps: Vec<String>,
    /// When true, instructs the client to reload the whole page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_reload: Option<bool>,
    /// Partial update: line-level diff for HMR (feature 10)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<hmr_diff::LineDiff>,
    /// Full module code for fallback when diff can't be applied
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_code: Option<String>,
    /// CSS Modules class name mappings (original → scoped) for HMR remapping
    #[serde(skip_serializing_if = "Option::is_none", rename = "moduleMap")]
    pub module_map: Option<serde_json::Value>,
    /// CONTRACT-V3 §6 message (`pledge:diagnostics`, `pledge:update`,
    /// `pledge:error`): sent as-is instead of the fields above.
    #[serde(skip)]
    pub raw: Option<serde_json::Value>,
}

impl HmrUpdate {
    /// A CONTRACT-V3 §6 message: `{"type": kind, ...payload}`.
    pub fn contract(kind: &str, payload: serde_json::Value) -> Self {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), serde_json::Value::String(kind.into()));
        if let serde_json::Value::Object(m) = payload {
            obj.extend(m);
        }
        Self {
            update_type: kind.to_string(),
            raw: Some(serde_json::Value::Object(obj)),
            ..Default::default()
        }
    }

    /// The JSON text sent on the socket.
    pub fn to_wire(&self) -> serde_json::Result<String> {
        match &self.raw {
            Some(v) => serde_json::to_string(v),
            None => serde_json::to_string(self),
        }
    }
}

/// ROADMAP-2 goal 143: absolute paths of the project in dev error text
/// become project-relative POSIX paths. Every spelling of the root is
/// removed (`\\?\C:\app\`, `C:\app\`, `C:/app/`, any case of the drive),
/// and backslashes in what follows are turned into `/`.
pub fn project_relative(root: &std::path::Path, text: &str) -> String {
    let mut roots: Vec<String> = Vec::new();
    for r in [Some(root.to_path_buf()), root.canonicalize().ok()]
        .into_iter()
        .flatten()
    {
        let s = r.to_string_lossy().to_string();
        let plain = s
            .strip_prefix(r"\\?\UNC\")
            .map(|u| format!(r"\\{u}"))
            .or_else(|| s.strip_prefix(r"\\?\").map(str::to_string))
            .unwrap_or_else(|| s.clone());
        for v in [s.clone(), plain.clone(), format!(r"\\?\{plain}")] {
            let v = v.trim_end_matches(['\\', '/']).to_string();
            roots.push(v.replace('\\', "/"));
            roots.push(v);
        }
    }
    roots.retain(|r| !r.is_empty());
    roots.sort_by_key(|r| std::cmp::Reverse(r.len()));
    roots.dedup();
    // Lowercased once: this runs on whole diagnostics documents.
    let roots_lower: Vec<String> = roots.iter().map(|r| r.to_ascii_lowercase()).collect();
    let first_bytes: Vec<u8> = roots_lower.iter().map(|r| r.as_bytes()[0]).collect();
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    'outer: while i < text.len() {
        let b = lower.as_bytes()[i];
        for (r, r_lower) in roots.iter().zip(&roots_lower) {
            if !first_bytes.contains(&b) {
                break;
            }
            if lower[i..].starts_with(r_lower.as_str()) {
                let mut j = i + r.len();
                if text[j..].starts_with(['\\', '/']) {
                    j += 1;
                }
                // The path that follows, up to whitespace, a quote or `:line`.
                let end = text[j..]
                    .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ')' | ':'))
                    .map(|k| j + k)
                    .unwrap_or(text.len());
                out.push_str(&text[j..end].replace('\\', "/"));
                i = end;
                continue 'outer;
            }
        }
        let c = text[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// `pledge:error` payload (CONTRACT-V3 §6) for a failed transform.
fn contract_error(
    message: &str,
    file: &str,
    rel_file: &str,
    location: Option<(usize, usize)>,
) -> HmrUpdate {
    let (line, column) = location.unwrap_or((0, 0));
    let frame = if line > 0 {
        std::fs::read_to_string(file)
            .ok()
            .map(|src| pledgepack_core::policy::code_frame(&src, line as u32, column.max(1) as u32))
            .unwrap_or_default()
    } else {
        String::new()
    };
    HmrUpdate::contract(
        "pledge:error",
        serde_json::json!({
            "message": message,
            "file": rel_file,
            "line": line,
            "column": column,
            "frame": frame,
        }),
    )
}

/// Install the ring crypto provider once for rustls/reqwest.
/// Required because we use rustls-no-provider feature for cross-compilation.
fn ensure_crypto_provider() {
    use std::sync::OnceLock;
    static PROVIDER: OnceLock<()> = OnceLock::new();
    PROVIDER.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Build the dev server router as a standalone app (for testing and embedding).
/// Returns a `Router` with all core routes and state configured.
///
/// # Panics
/// Panics if `dev_server.middleware` contains an entry that cannot be
/// executed; use [`try_create_app`] for the non-panicking variant.
pub fn create_app(config: PledgeConfig) -> Router {
    try_create_app(config).expect("invalid dev_server.middleware configuration")
}

/// Like [`create_app`], but returns an error instead of panicking when
/// `dev_server.middleware` contains an unsupported entry.
pub fn try_create_app(config: PledgeConfig) -> Result<Router> {
    try_create_app_with_plugin_hooks(config, None)
}

/// [`try_create_app`] with per-module plugin hooks attached (see
/// [`DevServerState::plugin_hooks`] and [`PluginHookService::spawn`]).
pub fn try_create_app_with_plugin_hooks(
    config: PledgeConfig,
    plugin_hooks: Option<Arc<PluginHookService>>,
) -> Result<Router> {
    let (hmr_tx, _hmr_rx) = mpsc::unbounded_channel::<HmrUpdate>();

    let engine = BuildEngine::new(Arc::new(config.clone()));

    // Unsupported middleware entries are an error, never silently dropped.
    let middleware_fns = middleware::build_chain(&config.dev_server.middleware)?;
    let extra_headers = middleware::response_headers(&middleware_fns);

    let entries = detect_entries(&config);
    let entry_routes = entries.clone();
    let imports = imports::Imports::new(&config);

    let state = Arc::new(DevServerState {
        engine: RwLock::new(engine),
        config: config.clone().into(),
        hmr_tx,
        hmr_clients: RwLock::new(Vec::new()),
        import_graph: Default::default(),
        lazy_pipeline: RwLock::new(lazy_pipeline::LazyPipeline::new()),
        module_cache: RwLock::new(std::collections::HashMap::new()),
        import_patterns: RwLock::new(std::collections::HashMap::new()),
        middleware_chain: RwLock::new(middleware_fns),
        entries: RwLock::new(entries),
        plugin_hooks,
        dev_cache: dev_cache::DevCache::for_config(&config),
        imports,
        fast_refresh: pledgepack_core::refresh::enabled(&config),
        import_map: Default::default(),
        node_modules_imported: Default::default(),
        import_map_targets: Default::default(),
    });

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/__pledge_hmr", get(hmr_websocket_handler))
        .route("/__pledge_hmr_client.js", get(hmr_client_handler))
        .route("/__pledge_refresh_runtime.js", get(refresh_runtime_handler))
        .route("/__pledge_error", get(error_overlay_handler))
        .route("/__pledge_dev_cache", get(dev_cache_stats_handler))
        .route("/__pledge_router", get(router_handler))
        .route("/__pledge_entry", get(entry_module_handler))
        .route("/__pledge_shell", get(shell_preview_handler))
        .route("/__pledge_ssr/{*path}", get(ssr_module_handler))
        .route("/@fs/{*path}", get(virtual_fs_handler))
        .route("/@id/{*path}", get(virtual_id_handler))
        .route("/__pledge_public/{*path}", get(public_dir_handler))
        // CSP violation reports (SECURITY-100 goal 2): point
        // `report-uri /__pledge_csp_report` at the dev server and violations
        // land in the dev log. Body capped — reports are tiny and an
        // unauthenticated endpoint shouldn't buffer attacker-sized bodies.
        .route(
            "/__pledge_csp_report",
            post(csp_report_handler).route_layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        );
    let app = add_entry_routes(app, &entry_routes)
        .route("/{*path}", get(app_route_handler))
        .with_state(state);

    // SECURITY-100 goal 21: the embeddable router must carry the same guard
    // stack as `serve()` — proxy routes, compression, body limit, security
    // headers, dev CSP, CORS policy, access-token gate, origin guard, and
    // rate limiting. Before this it dropped everything except origin guard.
    let access_token = dev_access_token(&config);
    Ok(apply_dev_guard_stack(
        app,
        &config,
        access_token,
        extra_headers,
    ))
}

/// Access-token resolution shared by `serve()` and `create_app` (goal 21):
/// explicit token wins, `""` is an explicit opt-out, and a non-loopback
/// bind with no configured token auto-generates one.
fn dev_access_token(config: &PledgeConfig) -> Option<String> {
    match &config.dev_server.access_token {
        Some(t) if t.is_empty() => None,
        Some(t) => Some(t.clone()),
        None if !pledgepack_core::config::is_loopback_host(&config.dev_server.host) => {
            Some(pledgepack_core::security::generate_random_token(16))
        }
        None => None,
    }
}

/// The shared dev-server guard stack (SECURITY-100 goal 21) — applied by
/// both `serve()` and the embeddable `create_app` router so the two can
/// never drift apart again.
///
/// Order matters: proxy routes are merged before the layers so they sit
/// behind the token gate and rate limit; the rate limit is outermost (a
/// token brute-force attempt is limited too); origin guard runs first
/// among the checks.
fn apply_dev_guard_stack(
    app: Router,
    config: &PledgeConfig,
    access_token: Option<String>,
    extra_headers: Vec<(HeaderName, HeaderValue)>,
) -> Router {
    // Proxy routes are merged BEFORE the middleware layers below so they sit
    // behind the same access-token gate, rate limit, and security headers as
    // every other route (merging them afterwards left them unauthenticated).
    let app = add_proxy_routes(app, &config.proxy);

    // CORS: default to same-origin only (`CorsLayer::new()` with no
    // `allow_origin` emits no `Access-Control-*` headers at all, so a
    // browser's own same-origin policy applies). `DevServerCors::Any` opts
    // back into the previous unconditional wildcard behavior. See goal 16 —
    // this previously applied `Access-Control-Allow-Origin: *` to every
    // route unconditionally, including the raw-filesystem `/@fs/*` handler.
    let cors_layer = match config.dev_server.cors {
        pledgepack_core::config::DevServerCors::Any => tower_http::cors::CorsLayer::new()
            .allow_origin(tower_http::cors::Any)
            .allow_methods(tower_http::cors::Any)
            .allow_headers(tower_http::cors::Any),
        pledgepack_core::config::DevServerCors::SameOrigin => tower_http::cors::CorsLayer::new(),
    };

    // CSP: wires the existing (previously build-report-only) CspGenerator
    // into actual dev-server response headers (goal 19). Relaxed relative to
    // a production CSP — `'unsafe-inline'`/`'unsafe-eval'` are required for
    // the injected HMR client `<script>` and for HMR's dynamic
    // module-replacement eval — appropriate for a local dev tool, not
    // intended as the policy a production build should ship.
    let build_has_csp = config.security.as_ref().is_some_and(|s| s.csp != "off");
    let dev_csp = if config.dev_server.contract.is_none() && !build_has_csp {
        // The app ships without a policy: an API call, web font or image
        // that works in the build works here too. What stays protects the
        // dev server's own pages.
        "object-src 'none'; base-uri 'self'; frame-ancestors 'none'".to_string()
    } else {
        let mut csp = pledgepack_core::security::CspGenerator::new();
        csp.add_script_src("'unsafe-inline'");
        csp.add_script_src("'unsafe-eval'");
        csp.add_style_src("'unsafe-inline'");
        csp.generate()
    };
    let csp_header_value = HeaderValue::from_str(&dev_csp)
        .unwrap_or_else(|_| HeaderValue::from_static("default-src 'self'"));

    let mut app = app
        .layer(
            tower_http::compression::CompressionLayer::new()
                .gzip(true)
                .br(true)
                .quality(tower_http::CompressionLevel::Fastest),
        )
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            10 * 1024 * 1024,
        ))
        // SECURITY-100 goal 24: slow-loris / connection-exhaustion defense.
        // A request that can't finish headers+handler within the window is
        // dropped; concurrent connections are capped so a flood of held-open
        // sockets can't starve real clients.
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            std::time::Duration::from_secs(
                std::env::var("PLEDGE_DEV_REQUEST_TIMEOUT_SECS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(30),
            ),
        ))
        .layer(tower::limit::ConcurrencyLimitLayer::new(max_connections(
            std::env::var("PLEDGE_DEV_MAX_CONNECTIONS").ok().as_deref(),
        )))
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::if_not_present(
                header::X_FRAME_OPTIONS,
                HeaderValue::from_static("DENY"),
            ),
        )
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::if_not_present(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        )
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::if_not_present(
                HeaderName::from_static("referrer-policy"),
                HeaderValue::from_static("strict-origin-when-cross-origin"),
            ),
        )
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::if_not_present(
                header::CONTENT_SECURITY_POLICY,
                csp_header_value,
            ),
        )
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::if_not_present(
                HeaderName::from_static("x-pledgepack-schema-version"),
                // Stamped on every response (not just `/__pledge_router`) so
                // any consumer can check compatibility without depending on a
                // specific route's response shape. Computed from the same
                // `pledgepack_core::PLEDGESTACK_MANIFEST_SCHEMA_VERSION`
                // constant `RouteManifest::SCHEMA_VERSION` re-exports, so the
                // two surfaces can't drift apart.
                // CONTRACT-V3 §6: `3` when serving with a v2 policy.
                HeaderValue::from_str(
                    &if config.dev_server.contract.is_some() {
                        pledgepack_core::PLEDGESTACK_MANIFEST_SCHEMA_VERSION_V3
                    } else {
                        pledgepack_core::PLEDGESTACK_MANIFEST_SCHEMA_VERSION
                    }
                    .to_string(),
                )
                .unwrap_or_else(|_| HeaderValue::from_static("0")),
            ),
        )
        .layer(cors_layer);

    // `dev_server.middleware` `headers` entries.
    app = apply_response_headers(app, extra_headers);

    // Access-token gate (goal 18): only added when a token is actually
    // required (explicitly configured, or auto-generated because the server
    // is bound to a non-loopback address). Loopback binds with no explicit
    // token stay open, matching prior behavior for the common (safe) case.
    if let Some(expected_token) = access_token {
        // Shared, rotatable token (SECURITY-100 goal 19): the gate reads the
        // current value on every request so `POST /__pledge_token_rotate`
        // can invalidate a leaked token without a restart.
        let token_lock = Arc::new(std::sync::RwLock::new(expected_token));
        let tls = config.https.is_some();

        // Rotation endpoint — sits behind the same gate (added before the
        // layer) so only a caller holding the current token can rotate it.
        // Body: the new token, or empty to auto-generate. When the token was
        // loaded from `PLEDGE_DEV_TOKEN_FILE` the file is rewritten (0600)
        // so the on-disk handoff stays in sync.
        let rotate_lock = token_lock.clone();
        app = app.route(
            "/__pledge_token_rotate",
            axum::routing::post(move |req: axum::extract::Request| {
                let lock = rotate_lock.clone();
                async move {
                    let body = axum::body::to_bytes(req.into_body(), 1024)
                        .await
                        .unwrap_or_default();
                    let new_token = match std::str::from_utf8(&body).map(str::trim) {
                        Ok("") => pledgepack_core::security::generate_random_token(16),
                        Ok(s) if is_acceptable_dev_token(s) => s.to_string(),
                        _ => {
                            return (
                                StatusCode::BAD_REQUEST,
                                "token must be 16-128 characters of A-Z, a-z, 0-9, - or _",
                            )
                                .into_response();
                        }
                    };
                    *lock.write().unwrap() = new_token.clone();
                    if let Ok(path) = std::env::var("PLEDGE_DEV_TOKEN_FILE")
                        && let Err(e) = write_token_file(&path, &new_token)
                    {
                        tracing::warn!("token rotated but token-file update failed: {e}");
                    }
                    info!("Dev-server access token rotated");
                    (
                        [(header::CACHE_CONTROL, "no-store")],
                        axum::Json(serde_json::json!({ "token": new_token })),
                    )
                        .into_response()
                }
            }),
        );

        app = app.layer(axum::middleware::from_fn(move |req, next| {
            let lock = token_lock.clone();
            async move {
                let expected: Arc<str> = Arc::from(lock.read().unwrap().as_str());
                require_access_token(expected, tls, req, next).await
            }
        }));
    }

    // Origin/Host validation, added after the token gate so it runs first.
    app = apply_origin_guard(app, config);

    // Global rate limit: a generous cap (not per-client — `tower`'s
    // RateLimitLayer has no client-identity concept) against a runaway HMR
    // reconnect loop or a malicious local script hammering the server.
    // Applied outermost (added last, so it wraps everything including the
    // access-token check above — a token brute-force attempt is limited
    // too). `DEV_SERVER_RATE_LIMIT_PER_SEC` lets this be raised or disabled
    // (`0` = disabled) for large projects with many legitimately concurrent
    // requests.
    let rate_limit_per_sec: u64 = std::env::var("DEV_SERVER_RATE_LIMIT_PER_SEC")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    if rate_limit_per_sec > 0 {
        // `RateLimit<S>`'s inner state (the leaky-bucket counter) can't
        // implement `Clone` in a way that shares that state across clones —
        // `BufferLayer` moves the limiter onto a background worker and hands
        // out Clone channel handles; `HandleErrorLayer` outermost converts
        // `Buffer`'s `BoxError` into a response (axum requires `Infallible`).
        let rate_limit_stack = tower::ServiceBuilder::new()
            .layer(axum::error_handling::HandleErrorLayer::new(
                |err: tower::BoxError| async move {
                    tracing::error!("dev-server rate limiter failed: {err}");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "rate limiter unavailable",
                    )
                },
            ))
            .layer(tower::buffer::BufferLayer::new(1024))
            .layer(tower::limit::RateLimitLayer::new(
                rate_limit_per_sec,
                std::time::Duration::from_secs(1),
            ));
        app = app.layer(rate_limit_stack);
    }
    app
}

/// Attach the response headers configured via `dev_server.middleware`
/// (`headers` entries) to every response.
fn apply_response_headers(app: Router, headers: Vec<(HeaderName, HeaderValue)>) -> Router {
    if headers.is_empty() {
        return app;
    }
    let headers = Arc::new(headers);
    app.layer(axum::middleware::from_fn(
        move |req, next: axum::middleware::Next| {
            let headers = headers.clone();
            async move {
                let mut resp = next.run(req).await;
                for (k, v) in headers.iter() {
                    resp.headers_mut().insert(k.clone(), v.clone());
                }
                resp
            }
        },
    ))
}

/// Origin/Host validation (cross-site WebSocket hijacking and DNS-rebinding
/// protection) for every route — see `origin_guard.rs`.
fn apply_origin_guard(app: Router, config: &PledgeConfig) -> Router {
    let mut policy = origin_guard::OriginPolicy::new(
        &config.dev_server.host,
        matches!(
            config.dev_server.cors,
            pledgepack_core::config::DevServerCors::Any
        ),
    );
    if let Some(c) = &config.dev_server.contract {
        policy = policy.with_allowed_hosts(&c.allowed_hosts);
    }
    let policy = Arc::new(policy);
    app.layer(axum::middleware::from_fn(move |req, next| {
        let policy = policy.clone();
        async move { origin_guard::enforce(policy, req, next).await }
    }))
}

/// Start the dev server and run until shutdown (Ctrl+C).
///
/// Builds the axum router, starts the native file watcher for HMR when
/// `config.dev_server.hmr` is enabled, and binds on
/// `config.dev_server.host`/`config.dev_server.port`. Supports HTTPS via
/// `config.https` and Unix domain sockets via `config.dev_server.unix_socket`
/// (Unix platforms only).
///
/// The `engine` is used for on-demand module transforms. This function
/// only returns when the server shuts down or fails to bind.
pub async fn serve(engine: BuildEngine, config: &PledgeConfig) -> Result<()> {
    serve_and_tell(engine, config, |_| {}).await
}

/// [`serve`], calling `listening` with the addresses it is bound to: with
/// port 0 the system chooses one. For tests.
#[doc(hidden)]
pub async fn serve_and_tell(
    engine: BuildEngine,
    config: &PledgeConfig,
    listening: impl FnOnce(&[std::net::SocketAddr]),
) -> Result<()> {
    ensure_crypto_provider();
    let start = std::time::Instant::now();
    let port = config.dev_server.port;
    let host = config.dev_server.host.clone();

    // Non-loopback exposure: warn loudly, and require an access token unless
    // the user explicitly opted out. See PR-100 goals
    // 17-18 — binding to e.g. `0.0.0.0` for LAN device testing previously
    // gave zero indication that it also exposes `/@fs/*` (arbitrary
    // read-within-project-root) to everyone on the network.
    let is_loopback = pledgepack_core::config::is_loopback_host(&host);
    let access_token: Option<String> = match &config.dev_server.access_token {
        Some(t) if t.is_empty() => None, // explicit opt-out
        Some(t) => Some(t.clone()),
        None if !is_loopback => Some(pledgepack_core::security::generate_random_token(16)),
        None => None,
    };
    // envPrefix floor: a "" / "*" prefix would expose every environment
    // variable to transformed modules. `pledge build` refuses outright; in
    // dev we warn loudly — the served code still leaks, but killing the dev
    // server over a config warning would be worse DX.
    if config.env_prefix.iter().any(|p| p.is_empty() || p == "*") {
        eprintln!(
            "  \x1b[31m⚠ envPrefix contains an empty/\"*\" entry — ALL environment variables,\x1b[0m"
        );
        eprintln!(
            "    including .env secrets, will be inlined into served modules. `pledge build`"
        );
        eprintln!("    refuses this configuration; fix envPrefix before deploying.");
        eprintln!();
    }

    if !is_loopback {
        eprintln!();
        eprintln!(
            "  \x1b[33m⚠ pledgepack dev is bound to a non-loopback address ({}).\x1b[0m",
            host
        );
        eprintln!(
            "    This exposes your project's source files (via /@fs/*) to anyone who can reach"
        );
        eprintln!("    this host and port — e.g. others on the same network.");
        if let Some(ref token) = access_token {
            eprintln!(
                "    An access token is required: connect with ?token={} (or the X-Pledge-Token header).",
                token
            );
        } else {
            eprintln!(
                "    \x1b[31mAccess-token protection is disabled (dev_server.access_token set to \"\").\x1b[0m"
            );
        }
        eprintln!();
    }

    let (hmr_tx, hmr_rx) = mpsc::unbounded_channel::<HmrUpdate>();

    // Start native file watcher if HMR is enabled
    if config.dev_server.hmr {
        let watch_root = config.root.clone();
        let tx = hmr_tx.clone();
        let server_entry = config.server_entry.clone();
        let watcher_config = config.clone();
        // A dedicated OS thread, NOT `tokio::spawn`: the watcher loop blocks
        // on a std channel forever, which starves a current-thread runtime
        // (the server never accepts) and pins a worker on a multi-thread one.
        // The plugin host is built inside the thread so the non-`Send` QuickJS
        // host never crosses threads.
        let spawned = std::thread::Builder::new()
            .name("pledge-hmr-watcher".into())
            .spawn(move || {
                start_native_file_watcher(watch_root, tx, server_entry, &watcher_config);
            });
        if let Err(e) = spawned {
            warn!("could not start the file watcher thread: {e}");
        }
    }

    // Build middleware chain from config. Entries that cannot be executed are
    // a hard error (before anything is started), never silently ignored.
    let middleware_fns = middleware::build_chain(&config.dev_server.middleware)?;
    let extra_headers = middleware::response_headers(&middleware_fns);
    if !middleware_fns.is_empty() {
        info!(
            "Middleware chain: {} functions registered",
            middleware_fns.len()
        );
    }

    // Detect multi-entry HTML files
    // Per-module plugin hooks live on their own thread (QuickJS is `!Send`);
    // `configureServer` is NOT re-run for this second host instance.
    let serve_plugin_hooks = {
        let cfg = config.clone();
        PluginHookService::spawn(move || {
            let host = load_dev_plugin_host_with(&cfg, false)?;
            host.plugins()
                .iter()
                .any(|p| p.has_resolve_id || p.has_load || p.has_transform)
                .then(|| Box::new(host) as Box<dyn pledgepack_core::plugin_hooks::PluginHooks>)
        })
    };
    if serve_plugin_hooks.is_some() {
        info!("Plugin hooks (resolveId/load/transform) active for dev module serving");
    }

    let entries = detect_entries(config);
    if entries.len() > 1 {
        info!("Multi-entry dev server: {} entries detected", entries.len());
        for entry in &entries {
            info!(
                "  Entry '{}': {} → {}",
                entry.name, entry.html_file, entry.entry_module
            );
        }
    }

    // Vite-style dependency pre-bundling at server boot: bare imports are
    // resolved once, CJS deps get an ESM interop wrapper, and all bundled
    // deps are served from node_modules/.pledge-deps/ instead of being
    // re-resolved/transformed per request (or fetched from a CDN).
    let imports = imports::Imports::new(config);

    let state = Arc::new(DevServerState {
        engine: RwLock::new(engine),
        config: config.clone().into(),
        hmr_tx,
        hmr_clients: RwLock::new(Vec::new()),
        import_graph: Default::default(),
        lazy_pipeline: RwLock::new(lazy_pipeline::LazyPipeline::new()),
        module_cache: RwLock::new(std::collections::HashMap::new()),
        import_patterns: RwLock::new(std::collections::HashMap::new()),
        middleware_chain: RwLock::new(middleware_fns),
        entries: RwLock::new(entries),
        plugin_hooks: serve_plugin_hooks,
        dev_cache: dev_cache::DevCache::for_config(config),
        imports,
        fast_refresh: pledgepack_core::refresh::enabled(config),
        import_map: Default::default(),
        node_modules_imported: Default::default(),
        import_map_targets: Default::default(),
    });

    // Spawn HMR broadcast task
    let hmr_state = state.clone();
    tokio::spawn(async move {
        hmr_broadcast_loop(hmr_state, hmr_rx).await;
    });

    // Build router with all stateful routes first
    let mut app = Router::new()
        .route("/", get(index_handler))
        .route("/__pledge_hmr", get(hmr_websocket_handler))
        .route("/__pledge_hmr_client.js", get(hmr_client_handler))
        .route("/__pledge_refresh_runtime.js", get(refresh_runtime_handler))
        .route("/__pledge_error", get(error_overlay_handler))
        .route("/__pledge_dev_cache", get(dev_cache_stats_handler))
        .route("/__pledge_router", get(router_handler))
        .route("/__pledge_entry", get(entry_module_handler))
        .route("/__pledge_shell", get(shell_preview_handler))
        .route("/__pledge_ssr/{*path}", get(ssr_module_handler))
        .route("/@fs/{*path}", get(virtual_fs_handler))
        .route("/@id/{*path}", get(virtual_id_handler))
        .route("/__pledge_public/{*path}", get(public_dir_handler))
        .route(
            "/__pledge_csp_report",
            post(csp_report_handler).route_layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        );

    // Add multi-entry routes (e.g., /admin, /mobile) if configured
    {
        let entries = state.entries.read().await;
        app = add_entry_routes(app, &entries);
    }

    // Add catch-all route last
    let app = app
        .route("/{*path}", get(app_route_handler))
        .with_state(state.clone());

    let app = apply_dev_guard_stack(app, config, access_token, extra_headers);

    // Execute configureServer hooks from JS plugins — same trust policy as
    // `config.plugins` (deny unsigned by default, opt out via
    // plugin_security.require_signed = false).
    // With HMR enabled the host lives on the file-watcher thread (QuickJS
    // contexts are not `Send`) so `handleHotUpdate` can run there; otherwise
    // it is only needed for `configureServer` and is dropped right away.
    if !config.dev_server.hmr {
        let _ = load_dev_plugin_host(config);
    }

    let elapsed_ms = start.elapsed().as_millis();

    // Unix domain socket support (Unix platforms only): when
    // `dev_server.unix_socket` is configured, listen on the socket path
    // instead of a TCP host:port.
    #[cfg(unix)]
    if let Some(ref socket_path) = config.dev_server.unix_socket {
        println!("\n  \x1b[32mReady in {}ms\x1b[0m\n", elapsed_ms);
        return start_unix_server(app, socket_path).await;
    }
    #[cfg(not(unix))]
    if config.dev_server.unix_socket.is_some() {
        tracing::warn!(
            "dev_server.unix_socket is only supported on Unix platforms; falling back to TCP"
        );
    }

    // Bind every listener up-front so the banner reports what is really
    // listening (`localhost` => both 127.0.0.1 and ::1).
    let listeners = bind_dev_port(&host, port, config.dev_server.any_port).await?;
    let bound: Vec<std::net::SocketAddr> = listeners
        .iter()
        .filter_map(|l| l.local_addr().ok())
        .collect();
    listening(&bound);
    let scheme = if config.https.is_some() {
        "https"
    } else {
        "http"
    };

    if config.dev_server.open {
        // The port really bound, and a name a browser can open.
        let port = bound.first().map_or(port, |a| a.port());
        let name = if host == "0.0.0.0" || host == "::" || host == "[::]" {
            "localhost"
        } else {
            host.as_str()
        };
        open_browser(&format!("{scheme}://{name}:{port}"));
    }

    // HTTPS support
    if let Some(ref https_config) = config.https {
        let cert_path = &https_config.cert;
        let key_path = &https_config.key;

        if !cert_path.exists() || !key_path.exists() {
            info!("HTTPS enabled but cert/key not found — generating self-signed certificate...");
            generate_self_signed_cert(cert_path, key_path)?;
            info!(
                "Self-signed certificate generated at {}",
                pledgepack_core::display_path(cert_path)
            );
        }

        // Use tokio-rustls for TLS
        let cert = match std::fs::read(cert_path) {
            Ok(c) => c,
            Err(e) => anyhow::bail!("Failed to read cert: {}", e),
        };
        let key = match std::fs::read(key_path) {
            Ok(k) => k,
            Err(e) => anyhow::bail!("Failed to read key: {}", e),
        };

        // Parse cert and key using rustls-pki-types PemObject API
        use rustls_pki_types::pem::PemObject;
        // Private key material must not be world-readable (SECURITY-100
        // goal 23) — enforce 0600 on whatever key path is in use, generated
        // or user-supplied.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(key_path, std::fs::Permissions::from_mode(0o600));
        }
        let cert_chain = rustls_pki_types::CertificateDer::pem_slice_iter(&cert)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| anyhow::anyhow!("Failed to parse cert: {}", e))?;
        let key_der = rustls_pki_types::PrivateKeyDer::from_pem_slice(&key)
            .map_err(|e| anyhow::anyhow!("Failed to parse key: {}", e))?;

        let mut tls_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(cert_chain.into_iter().collect(), key_der)
            .map_err(|e| anyhow::anyhow!("Failed to build TLS config: {}", e))?;
        tls_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        let tls_acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(tls_config));

        announce_listening(scheme, &host, &bound, elapsed_ms);

        // TLS handshake happens per connection inside `serve_conns` under a
        // timeout — a client that opens TCP and stalls the handshake no
        // longer blocks the accept loop (SECURITY-100 goal 24).
        let handshake_timeout = std::time::Duration::from_secs(
            std::env::var("PLEDGE_DEV_HEADER_READ_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(15),
        );
        let servers = listeners.into_iter().map(|listener| {
            let acceptor = tls_acceptor.clone();
            let app = app.clone();
            let rx = shutdown_signal();
            async move {
                serve_conns(
                    listener,
                    move |stream| {
                        let acceptor = acceptor.clone();
                        async move {
                            match tokio::time::timeout(handshake_timeout, acceptor.accept(stream))
                                .await
                            {
                                Ok(Ok(tls)) => Some(tls),
                                Ok(Err(e)) => {
                                    tracing::warn!("TLS handshake error: {e}");
                                    None
                                }
                                Err(_) => {
                                    tracing::warn!("TLS handshake timed out");
                                    None
                                }
                            }
                        }
                    },
                    app,
                    rx,
                )
                .await
            }
        });
        futures_util::future::try_join_all(servers).await?;
    } else {
        announce_listening(scheme, &host, &bound, elapsed_ms);
        let servers = listeners.into_iter().map(|listener| {
            let app = app.clone();
            let rx = shutdown_signal();
            async move { serve_conns(listener, |s| async move { Some(s) }, app, rx).await }
        });
        futures_util::future::try_join_all(servers).await?;
    }

    Ok(())
}

/// [`bind_listeners`], moving on to the next free port when nobody chose
/// this one.
async fn bind_dev_port(
    host: &str,
    port: u16,
    any_port: bool,
) -> Result<Vec<tokio::net::TcpListener>> {
    let taken = |e: &anyhow::Error| {
        e.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
    };
    match bind_listeners(host, port).await {
        Err(e) if taken(&e) && any_port => {
            for next in (1..=20).filter_map(|n| port.checked_add(n)) {
                match bind_listeners(host, next).await {
                    Err(e) if taken(&e) => {}
                    other => {
                        println!("  \x1b[33mPort {port} is in use, trying {next}\x1b[0m");
                        return other;
                    }
                }
            }
            anyhow::bail!("Ports {port} to {} are all in use", port.saturating_add(20))
        }
        Err(e) if taken(&e) => anyhow::bail!(
            "Port {port} is already in use. Stop the program that uses it, or choose another \
             port with --port"
        ),
        other => other,
    }
}

/// Bind the dev server's TCP listener(s) for `host:port`.
///
/// `localhost` is bound on BOTH loopback families (127.0.0.1 and ::1): binding
/// only whichever address the resolver returns first (::1 on Windows) makes
/// `http://127.0.0.1:<port>` refuse connections. IPv6 loopback is optional (it
/// may be disabled), but IPv4 must succeed. Any other host binds exactly the
/// address it names.
async fn bind_listeners(host: &str, port: u16) -> Result<Vec<tokio::net::TcpListener>> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    if host.eq_ignore_ascii_case("localhost") {
        let v4 = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(|e| {
                anyhow::Error::from(e).context(format!("Failed to bind 127.0.0.1:{port}"))
            })?;
        // With port 0 the OS picks one: reuse it for the IPv6 twin.
        let v6_port = v4.local_addr().map(|a| a.port()).unwrap_or(port);
        let mut out = vec![v4];
        match tokio::net::TcpListener::bind((Ipv6Addr::LOCALHOST, v6_port)).await {
            Ok(v6) => out.push(v6),
            Err(e) => tracing::debug!("IPv6 loopback [::1]:{v6_port} not bound: {e}"),
        }
        return Ok(out);
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let listener = tokio::net::TcpListener::bind((bare, port))
        .await
        .map_err(|e| anyhow::Error::from(e).context(format!("Failed to bind {host}:{port}")))?;
    Ok(vec![listener])
}

/// A `watch` receiver that flips to `true` on Ctrl+C, and on unix also on
/// SIGTERM and SIGHUP (`docker stop`, the npm wrapper forwarding a signal),
/// so several servers (one per listener) drain and clean up together.
fn shutdown_signal() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        if wait_for_shutdown().await {
            tracing::info!("Shutdown signal received, draining connections...");
            let _ = tx.send(true);
        }
    });
    rx
}

#[cfg(unix)]
async fn wait_for_shutdown() -> bool {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return tokio::signal::ctrl_c().await.is_ok();
    };
    tokio::select! {
        r = tokio::signal::ctrl_c() => r.is_ok(),
        _ = term.recv() => true,
        _ = hup.recv() => true,
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown() -> bool {
    tokio::signal::ctrl_c().await.is_ok()
}

/// Format an address as a URL (`[::1]` brackets for IPv6).
fn url_for(scheme: &str, ip: std::net::IpAddr, port: u16) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => format!("{scheme}://{v4}:{port}"),
        std::net::IpAddr::V6(v6) => format!("{scheme}://[{v6}]:{port}"),
    }
}

/// The LAN URLs to advertise: only for listeners actually bound to a
/// non-loopback address (`0.0.0.0`/`::` => this machine's LAN IP). Loopback
/// binds are not reachable from the network, so they yield nothing.
fn network_urls(
    scheme: &str,
    bound: &[std::net::SocketAddr],
    lan_ip: Option<std::net::IpAddr>,
) -> Vec<String> {
    let mut urls = Vec::new();
    for addr in bound {
        let ip = addr.ip();
        let url = if ip.is_unspecified() {
            lan_ip.map(|lan| url_for(scheme, lan, addr.port()))
        } else if !ip.is_loopback() {
            Some(url_for(scheme, ip, addr.port()))
        } else {
            None
        };
        if let Some(u) = url
            && !urls.contains(&u)
        {
            urls.push(u);
        }
    }
    urls
}

/// Print the "Ready" banner plus the addresses that are really listening.
fn announce_listening(scheme: &str, host: &str, bound: &[std::net::SocketAddr], elapsed_ms: u128) {
    println!("\n  \x1b[32mReady in {}ms\x1b[0m\n", elapsed_ms);
    // PledgeStack drops lines of this form and prints its own address.
    let mut own: Vec<String> = bound
        .iter()
        .map(|addr| match addr.ip() {
            ip if ip.is_loopback() || ip.is_unspecified() => {
                format!("{scheme}://localhost:{}", addr.port())
            }
            ip => url_for(scheme, ip, addr.port()),
        })
        .collect();
    own.dedup();
    for url in own {
        println!("  \x1b[90m→\x1b[0m {url}/");
    }
    if bound.is_empty() {
        println!("  \x1b[90m→\x1b[0m {scheme}://{host}/");
    }
    for url in network_urls(scheme, bound, local_ip_address::local_ip().ok()) {
        println!("  \x1b[90m→\x1b[0m {url}  \x1b[90m(on your network)\x1b[0m");
    }
    println!();
}

/// Cookie name used to remember a validated dev-server access token (see
/// [`require_access_token`]) so the browser doesn't need to repeat
/// `?token=...` on every request — notably including the HMR WebSocket
/// handshake, which the injected client script opens with a fixed URL it
/// doesn't know to append a token to. Browsers attach cookies to a WS
/// handshake automatically (it's a plain HTTP GET with an Upgrade header),
/// so this covers that case with no client-script changes needed.
/// Cookie names for the dev-server access token (SECURITY-100 goal 30):
/// `__Host-` prefix is used when serving over TLS — it requires `Secure` +
/// `Path=/` + no `Domain`, so the cookie can't be set or overridden from a
/// subdomain. Plain HTTP (loopback dev) can't carry `Secure`, so it keeps
/// the legacy name; the strongest guarantees only exist where TLS does.
const ACCESS_TOKEN_COOKIE: &str = "pledge_token";
const ACCESS_TOKEN_COOKIE_TLS: &str = "__Host-pledge_token";

/// Length-independent-timing comparison so the access token can't be
/// recovered byte-by-byte from response latency.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

fn token_from_query(uri: &axum::http::Uri) -> Option<String> {
    uri.query()?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "token").then(|| v.to_string())
    })
}

fn token_from_cookie(headers: &HeaderMap, tls: bool) -> Option<String> {
    let cookie_header = headers.get(header::COOKIE)?.to_str().ok()?;
    // Over TLS only the `__Host-` cookie is honored — a leftover plain-name
    // cookie (settable by a subdomain under HTTPS) is ignored on purpose.
    let accepted = if tls {
        &[ACCESS_TOKEN_COOKIE_TLS][..]
    } else {
        &[ACCESS_TOKEN_COOKIE, ACCESS_TOKEN_COOKIE_TLS][..]
    };
    cookie_header.split(';').find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        accepted.contains(&k).then(|| v.to_string())
    })
}

/// Write a dev-token handoff file with owner-only permissions (0600) so
/// `?token=` never has to appear in shell history or bookmarks
/// (SECURITY-100 goal 19).
///
/// The token goes to a temporary file created 0600 (never readable by other
/// users, even briefly), which is then renamed over `path`. A symlink planted
/// at `path` is replaced, not followed.
pub fn write_token_file(path: &str, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    let target = std::path::Path::new(path);
    let tmp = target.with_file_name(format!(
        ".{}.{}.tmp",
        target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "pledge-token".into()),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let _ = std::fs::remove_file(&tmp);
    let written = options
        .open(&tmp)
        .and_then(|mut f| f.write_all(format!("{token}\n").as_bytes()))
        .and_then(|()| std::fs::rename(&tmp, target));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// A dev token set by hand must be long enough not to be guessed, and safe
/// to put in a cookie and a URL.
fn is_acceptable_dev_token(token: &str) -> bool {
    (16..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// URI for logs with any `token=`/`key=`/`signature=` query value stripped —
/// request logs must never contain credentials (SECURITY-100 goal 29).
pub fn sanitize_uri_for_log(uri: &axum::http::Uri) -> String {
    let path = uri.path();
    match uri.query() {
        None => path.to_string(),
        Some(q) => {
            let scrubbed: Vec<String> = q
                .split('&')
                .map(|pair| {
                    let key = pair.split('=').next().unwrap_or("");
                    if is_credential_param(key) {
                        format!("{key}=<redacted>")
                    } else {
                        pair.to_string()
                    }
                })
                .collect();
            format!("{path}?{}", scrubbed.join("&"))
        }
    }
}

/// A query parameter that likely carries a credential: `access_token`,
/// `api_key`, `apikey`, `X-Amz-Signature`, `client_secret`, `password`,
/// an OAuth `code`...
fn is_credential_param(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k == "code"
        || [
            "token",
            "key",
            "secret",
            "pass",
            "auth",
            "sig",
            "credential",
        ]
        .iter()
        .any(|needle| k.contains(needle))
}

fn token_from_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-pledge-token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Middleware gating every route behind `expected_token`, checked (in
/// order) against `?token=`, the `X-Pledge-Token` header, and a
/// `pledge_token` cookie. On success via query param, sets that cookie so
/// subsequent requests (including the HMR WebSocket handshake) don't need
/// to repeat it. See PR-100 goal 18.
async fn require_access_token(
    expected_token: Arc<str>,
    tls: bool,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let query_token = token_from_query(req.uri());
    let matches = |candidate: Option<String>| {
        candidate.is_some_and(|c| constant_time_eq(c.as_bytes(), expected_token.as_bytes()))
    };
    let query_ok = matches(query_token.clone());
    let authorized = query_ok
        || matches(token_from_header(req.headers()))
        || matches(token_from_cookie(req.headers(), tls));

    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            "pledgepack dev: this server requires an access token because it is bound to a \
             non-loopback address.\nOpen the URL printed at startup (it includes ?token=...), \
             or pass the token via the X-Pledge-Token header.",
        )
            .into_response();
    }

    let mut response = next.run(req).await;
    // Only remember the token when the query token itself was the valid one
    // (previously any `?token=` value — even a wrong one, alongside a valid
    // header — caused the cookie to be issued).
    if query_ok
        && let Ok(cookie) = HeaderValue::from_str(&if tls {
            // `__Host-` guarantees: Secure + Path=/ + no Domain — the cookie
            // can't be planted by a sibling subdomain or sent over HTTP.
            format!(
                "{ACCESS_TOKEN_COOKIE_TLS}={expected_token}; Path=/; HttpOnly; SameSite=Strict; Secure"
            )
        } else {
            format!("{ACCESS_TOKEN_COOKIE}={expected_token}; Path=/; HttpOnly; SameSite=Strict")
        })
    {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

/// Serve the virtual router module for file-based routing in dev mode
async fn router_handler(State(state): State<Arc<DevServerState>>) -> Response {
    // Scan the app directory and generate the router module
    if let Some(app_dir) = state.config.resolve_app_dir() {
        match pledgepack_core::router::scan_app_dir(&state.config.root, &app_dir) {
            Ok(route_table) => {
                let router_module = route_table.generate_router_module();
                return (
                    [
                        (
                            header::CONTENT_TYPE,
                            "application/javascript; charset=utf-8",
                        ),
                        (header::CACHE_CONTROL, "no-cache"),
                    ],
                    router_module,
                )
                    .into_response();
            }
            Err(e) => {
                let error_body = format!(
                    "console.error('[pledge] Router generation error: ' + {});\nexport function render() {{ return null; }}",
                    serde_json::to_string(&e.to_string())
                        .unwrap_or_else(|_| "\"unknown\"".to_string())
                );
                return (
                    [
                        (
                            header::CONTENT_TYPE,
                            "application/javascript; charset=utf-8",
                        ),
                        (header::CACHE_CONTROL, "no-cache"),
                    ],
                    error_body,
                )
                    .into_response();
            }
        }
    }

    // No app directory — return a minimal router that renders nothing
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        "export function render() { return null; }".to_string(),
    )
        .into_response()
}

/// Serve the auto-generated entry module (replaces static entry.tsx)
async fn entry_module_handler() -> Response {
    let entry_code = shell_generator::generate_entry_module();
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        entry_code,
    )
        .into_response()
}

/// Shell preview endpoint — shows the generated HTML shell for debugging
async fn shell_preview_handler(State(state): State<Arc<DevServerState>>) -> Response {
    let (html_attrs, head_content) =
        match shell_generator::try_extract_shell_from_project(&state.config.root) {
            Some((attrs, head)) => (attrs, head),
            None => (
                "lang=\"en\"".to_string(),
                "<title>PledgeStack</title>".to_string(),
            ),
        };

    let import_map = state.import_map();

    // Show the raw shell (without HMR script) for inspection
    let shell = shell_generator::generate_html_shell(
        &html_attrs,
        &head_content,
        "<!-- HMR script injected here -->",
        import_map,
    );

    let escaped = shell
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");

    let html = format!(
        r#"<!DOCTYPE html>
<html>
<head><meta charset="UTF-8"><title>Pledge Shell Preview</title>
<style>
  body {{ font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; background: #1a1a1a; color: #e0e0e0; padding: 2rem; }}
  h1 {{ color: #6c63ff; }}
  pre {{ background: #0d0d0d; border: 1px solid #333; border-radius: 8px; padding: 1.5rem; overflow: auto; font-size: 0.85rem; line-height: 1.6; }}
  .info {{ color: #888; margin-bottom: 1rem; }}
</style>
</head>
<body>
  <h1>Pledge Shell Preview</h1>
  <div class="info">This is the auto-generated HTML shell from layout.tsx. HMR script is shown as a comment.</div>
  <pre>{}</pre>
</body>
</html>"#,
        escaped
    );

    Html(html).into_response()
}

/// The browser-side HMR client: WebSocket reconnect with backoff, module/CSS/
/// framework hot-update handling, the error overlay, and the runtime-error
/// hooks. Single source of truth — this previously existed as three inline
/// copies (index, SPA-fallback, and multi-entry handlers) that had diverged:
/// only one had framework `.vue`/`.svelte` HMR and the full error overlay.
///
/// CONTRACT §6 / ROADMAP goals 34 and 36: the client is an external script
/// (`/__pledge_hmr_client.js`), so a dev page needs no inline `<script>`,
/// and it writes DOM sinks only through the `pledge#hmr` Trusted Types
/// policy (or textContent).
const HMR_CLIENT_JS: &str = include_str!("hmr_client.js");
/// The tag injected into served HTML.
const HMR_CLIENT_TAG: &str = r#"<script src="/__pledge_hmr_client.js"></script>"#;

/// `import.meta.hot` of one module.
const HOT_JS: &str = include_str!("hot.js");

/// `GET /__pledge_hmr_client.js`.
async fn hmr_client_handler() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        HMR_CLIENT_JS,
    )
}

/// Insert the HMR client `<script>` block immediately before the first
/// `</body>`; when the document has no body close tag, append one.
fn inject_hmr_client(html: &mut String) {
    // ROADMAP goal 1: a page without <body> gets one; nothing is written
    // after </html>.
    *html = pledgepack_core::html_doc::inject_body_end(html, HMR_CLIENT_TAG);
}

/// CONTRACT-V3 §6 / goal 134: with `dev.fast_refresh`, load the React
/// Refresh runtime first in `<head>` so it hooks React before React DOM
/// loads.
fn inject_refresh_runtime(html: &mut String, config: &PledgeConfig) {
    if pledgepack_core::refresh::enabled(config) {
        // After the import map (which must precede every module script),
        // before everything else.
        if let Some(at) = html.find("type=\"importmap\"")
            && let Some(close) = html[at..].find("</script>")
        {
            let pos = at + close + "</script>".len();
            html.insert_str(pos, &format!("\n{REFRESH_RUNTIME_TAG}"));
        } else {
            *html = pledgepack_core::html_doc::inject_head_start(html, REFRESH_RUNTIME_TAG);
        }
    }
}

const REFRESH_RUNTIME_TAG: &str =
    r#"<script type="module" src="/__pledge_refresh_runtime.js"></script>"#;

/// The React Refresh runtime module (`react-refresh/runtime` from the
/// project's `node_modules`), exposed as `window.__pledge_refresh`.
const REFRESH_RUNTIME_JS: &str = r#"import RefreshRuntime from "react-refresh/runtime";
RefreshRuntime.injectIntoGlobalHook(window);
window.$RefreshReg$ = () => {};
window.$RefreshSig$ = () => (type) => type;
let pending = null;
const modules = {};
window.__pledge_refresh = {
  register(type, id) { RefreshRuntime.register(type, id); },
  has(path) { return path in modules; },
  hooks(path, now) {
    // State cannot be kept when the hooks it belongs to changed.
    if (path in modules && modules[path] !== now) location.reload();
    modules[path] = now;
  },
  perform() {
    if (pending) return pending;
    pending = Promise.resolve().then(() => { pending = null; RefreshRuntime.performReactRefresh(); });
    return pending;
  },
};
"#;

async fn refresh_runtime_handler(State(state): State<Arc<DevServerState>>) -> Response {
    let file = state.config.root.join("__pledge_refresh_runtime.js");
    let code = state.imports.rewrite(REFRESH_RUNTIME_JS, &file).code;
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        code,
    )
        .into_response()
}

/// `PLEDGE_DEV_MAX_CONNECTIONS` → the connection / in-flight request cap.
/// Default 2048; `0` means unlimited (documented), which must become the
/// semaphore maximum — `ConcurrencyLimitLayer::new(0)` hangs every request.
fn max_connections(raw: Option<&str>) -> usize {
    match raw.and_then(|v| v.trim().parse::<usize>().ok()) {
        Some(0) => tokio::sync::Semaphore::MAX_PERMITS,
        Some(n) => n.min(tokio::sync::Semaphore::MAX_PERMITS),
        None => 2048,
    }
}

/// Auto-generate the HTML shell from `layout.tsx` (no static index.html).
fn generated_shell(state: &DevServerState) -> String {
    let (html_attrs, head_content) =
        match shell_generator::try_extract_shell_from_project(&state.config.root) {
            Some((attrs, head)) => (attrs, head),
            None => (
                "lang=\"en\"".to_string(),
                "<title>PledgeStack</title>".to_string(),
            ),
        };
    shell_generator::generate_html_shell(&html_attrs, &head_content, "", state.import_map())
}

/// The HTML document served for `/` and for every client-side route — deep
/// links must get the same document as `/`.
///
/// Convention: `html_entry`, else `<base>/index.html` (base auto-detected:
/// app/ → src/app/ → src/), then the root `index.html`, then `generate()`.
/// `./x` URLs are rewritten to `/<base>/x` only when the document really was
/// read from `<base>/` — a root `index.html`'s `./src/main.tsx` already names
/// the right file, and prefixing it gave `/src/src/main.tsx`.
fn shell_document(config: &PledgeConfig, generate: impl FnOnce() -> String) -> String {
    let (html_path, base_dir) = if let Some(entry) = &config.html_entry {
        (config.root.join(entry), None)
    } else {
        let base = config.resolve_base_dir();
        let html = match &base {
            Some(b) => config.root.join(b).join("index.html"),
            None => config.root.join("index.html"),
        };
        (html, base)
    };

    if let Ok(mut html) = std::fs::read_to_string(&html_path) {
        if let Some(base) = base_dir {
            // e.g. ./index.tsx → /src/index.tsx, ./styles.css → /src/styles.css
            let prefix = format!("/{}", base);
            html = html.replace("src=\"./", &format!("src=\"{}/", prefix));
            html = html.replace("src='./", &format!("src='{}/", prefix));
            html = html.replace("href=\"./", &format!("href=\"{}/", prefix));
            html = html.replace("href='./", &format!("href='{}/", prefix));
        }
        return fill_page(config, &html);
    }
    let root_html = config.root.join("index.html");
    if root_html != html_path
        && let Ok(html) = std::fs::read_to_string(&root_html)
    {
        return fill_page(config, &html);
    }
    generate()
}

/// `%NAME%` in a page, as the build fills it in.
fn fill_page(config: &PledgeConfig, html: &str) -> String {
    let env =
        pledgepack_core::env::EnvVars::load_shared(&config.root, config.mode, &config.env_prefix);
    env.fill_html(html, &config.env_prefix, "/")
}

/// Add the import map as the first thing in `<head>` (one after a module
/// script started loading is ignored), unless the page has its own.
fn inject_import_map(html: &mut String, import_map: &str) {
    if html.contains("type=\"importmap\"") {
        return;
    }
    let tag = format!("<script type=\"importmap\">\n{import_map}\n</script>\n");
    if html.contains("</head>") {
        *html = pledgepack_core::html_doc::inject_head_start(html, &tag);
    } else if let Some(at) = html.find("<body") {
        html.insert_str(at, &format!("{tag}\n"));
    } else {
        html.insert_str(0, &format!("{tag}\n"));
    }
}

/// Serve the index.html shell
async fn index_handler(State(state): State<Arc<DevServerState>>) -> impl IntoResponse {
    let mut html = shell_document(&state.config, || generated_shell(&state));

    inject_import_map(&mut html, state.import_map());

    inject_hmr_client(&mut html);
    inject_refresh_runtime(&mut html, &state.config);

    Html(html)
}

/// Handle app-style routes: serve index.html for non-asset paths, fall back to module_handler for assets
async fn app_route_handler(
    State(state): State<Arc<DevServerState>>,
    Path(path): Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    headers: HeaderMap,
) -> Response {
    // If the path looks like a static asset (has a file extension), serve it as a module
    let has_extension = path
        .rsplit('/')
        .next()
        .map(|last| last.contains('.'))
        .unwrap_or(false);

    if has_extension {
        let request = ModuleRequest::new(query, &headers);
        return module_handler(state, path, request).await;
    }

    // Non-asset path — serve the index.html shell for client-side routing
    // This enables both app-router and SPA-style routing. Same document as
    // `/` (including its root-index fallback).
    let mut html = shell_document(&state.config, || generated_shell(&state));

    inject_import_map(&mut html, state.import_map());

    // Inject HMR client script before </body>
    inject_hmr_client(&mut html);
    inject_refresh_runtime(&mut html, &state.config);

    Html(html).into_response()
}

/// Error overlay endpoint — returns error info as JSON for programmatic access
/// Collect CSP violation reports and surface them in the dev log.
/// Unauthenticated by design (browsers POST reports cross-origin with no
/// Origin header); the handler only logs — nothing to forge — and the body
/// cap on the route keeps attacker-sized payloads out of memory.
async fn csp_report_handler(body: axum::body::Bytes) -> StatusCode {
    match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(report) => {
            let violation = report.get("csp-report").unwrap_or(&report);
            warn!(
                "CSP violation report: {}",
                serde_json::to_string(violation)
                    .unwrap_or_default()
                    .chars()
                    .take(2000)
                    .collect::<String>()
            );
        }
        Err(_) => warn!(
            "CSP violation report: malformed body ({} bytes)",
            body.len()
        ),
    }
    StatusCode::NO_CONTENT
}

async fn error_overlay_handler(State(_state): State<Arc<DevServerState>>) -> Response {
    // Return a simple page that can be used to display errors
    let html = r#"<!DOCTYPE html>
<html>
<head><meta charset="UTF-8"><title>Pledge Error</title></head>
<body style="background:#1a1a1a;color:#ff4444;font-family:monospace;padding:2rem;">
<h1>&#9888; Pledge Build Error</h1>
<p>Check the console for details.</p>
</body>
</html>"#;
    Html(html).into_response()
}

/// JS module served in place of a module whose transform failed. The path and
/// message are JSON-encoded: raw interpolation into a `'...'` literal broke
/// (and allowed code injection) whenever the message contained a quote or
/// newline.
fn transform_error_module(path: &str, message: &str) -> String {
    let quoted_path = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".to_string());
    let quoted_msg = serde_json::to_string(message).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "/* Pledge Transform Error */\nconsole.error('[pledge] Transform error in ' + {quoted_path} + ': ' + {quoted_msg});\nthrow new Error('Transform error: ' + {quoted_msg});"
    )
}

/// Map the `/@fs/<path>` wildcard to a filesystem path: POSIX absolute paths
/// arrive without their leading `/`, but Windows drive paths (`C:/proj/a.js`)
/// must be used as-is — prefixing `/` yields an invalid `/C:/...`.
fn fs_path_from_request(path: &str) -> std::path::PathBuf {
    let b = path.as_bytes();
    if (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') || path.starts_with('/') {
        std::path::PathBuf::from(path)
    } else {
        std::path::PathBuf::from(format!("/{}", path))
    }
}

fn denied_response(d: fs_guard::Denied) -> Response {
    match d {
        fs_guard::Denied::NotFound => (StatusCode::NOT_FOUND, "Not found").into_response(),
        fs_guard::Denied::Forbidden => (StatusCode::FORBIDDEN, "Access denied").into_response(),
    }
}

/// Whether a request is an ES-module import (as opposed to a plain fetch):
/// an explicit `?import` marker, or a browser module-script fetch
/// (`Sec-Fetch-Dest: script`). Only matters for JSON files: they are served
/// wrapped as a JS module for imports and as `application/json` otherwise.
fn wants_module(query: Option<&str>, headers: &HeaderMap) -> bool {
    let has_import_flag = query.is_some_and(|q| {
        q.split('&')
            .any(|kv| kv == "import" || kv.starts_with("import="))
    });
    has_import_flag
        || headers
            .get("sec-fetch-dest")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("script"))
}

/// Serve a transformed module on-demand
/// A project module transformed for Node (pledgejs ROADMAP-2 goal 109).
///
/// `pledge dev` renders pages in Node from source; its module hook fetches
/// every project file it imports from here instead of running esbuild in the
/// Node process. The transform is the build's own (TypeScript, JSX, the
/// project's decorators and `.env` defines) with a Node target: no Fast
/// Refresh, no browser import rewriting; bare imports stay as written for
/// Node to resolve. `?jsx=<import source>` sets the JSX import source for a
/// file without its own `@jsxImportSource` pragma (`pledgestack/html` for
/// `render: 'html'` apps). Same token, path and deny-list checks as every
/// other module request; `node_modules` is refused (Node loads it itself).
async fn ssr_module_handler(
    State(state): State<Arc<DevServerState>>,
    Path(path): Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let root = &state.config.root;
    let full_path = root.join(&path);
    if !is_path_within(&full_path, root) {
        return (StatusCode::FORBIDDEN, "Path traversal denied").into_response();
    }
    if path.split(['/', '\\']).any(|seg| seg == "node_modules") {
        return (StatusCode::FORBIDDEN, "node_modules is loaded by Node").into_response();
    }
    let kind = match full_path.extension().and_then(|e| e.to_str()) {
        Some("ts" | "mts" | "cts") => ModuleKind::TypeScript,
        Some("tsx") => ModuleKind::Tsx,
        Some("jsx") => ModuleKind::Jsx,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "Only .ts, .tsx, .jsx and .mts are transformed",
            )
                .into_response();
        }
    };
    if let Err(d) = fs_guard::resolve_servable(root, &path, &full_path) {
        return denied_response(d);
    }
    let source = match tokio::fs::read_to_string(&full_path).await {
        Ok(s) if s.len() > MAX_RESPONSE_SIZE => {
            return (StatusCode::PAYLOAD_TOO_LARGE, "Module too large").into_response();
        }
        Ok(s) => s,
        Err(_) => return (StatusCode::NOT_FOUND, "Module not found").into_response(),
    };
    let jsx = query.as_deref().and_then(ssr_jsx_import_source);
    let source = match jsx {
        // A leading pragma comment keeps every line where it was, so the
        // source map and stack traces still point at the right lines.
        Some(import_source) if !source.contains("@jsxImportSource") => {
            format!("/** @jsxImportSource {import_source} */ {source}")
        }
        _ => source,
    };
    let mut config = (*state.config).clone();
    config.target =
        pledgepack_core::config::TargetConfig::Single(pledgepack_core::config::Target::Node);
    let file = normalize_path(&full_path);
    match pledge_transform::transform(&source, kind, &file, false, &config) {
        Ok(out) => {
            let mut code = out.code;
            if let Some(map) = out.source_map {
                use base64::Engine as _;
                code.push_str("\n//# sourceMappingURL=data:application/json;base64,");
                code.push_str(&base64::engine::general_purpose::STANDARD.encode(map));
                code.push('\n');
            }
            (
                [
                    (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                code,
            )
                .into_response()
        }
        Err(e) => (StatusCode::UNPROCESSABLE_ENTITY, format!("{file}: {e:#}")).into_response(),
    }
}

/// The `jsx=` value of an SSR module request, when it is a package name
/// (`react`, `pledgestack/html`, `@scope/pkg/sub`): anything else is ignored.
fn ssr_jsx_import_source(query: &str) -> Option<&str> {
    let value = query.split('&').find_map(|kv| kv.strip_prefix("jsx="))?;
    let ok = !value.is_empty()
        && value.len() <= 214
        && !value.starts_with(['.', '/'])
        && !value.contains("..")
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '/' | '-' | '_' | '.'));
    ok.then_some(value)
}

/// What a request for a file wants back.
#[derive(Debug, Clone, Default)]
struct ModuleRequest {
    query: Option<String>,
    /// An ES module import (see [`wants_module`]).
    module: bool,
    /// A `<link rel="stylesheet">`: the CSS itself.
    stylesheet: bool,
}

impl ModuleRequest {
    fn new(query: Option<String>, headers: &HeaderMap) -> Self {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase()
        };
        let module = wants_module(query.as_deref(), headers);
        Self {
            stylesheet: !module
                && (header("sec-fetch-dest") == "style"
                    || header("accept").starts_with("text/css")
                    || imports::has_flag(query.as_deref(), "direct")),
            module,
            query,
        }
    }

    fn flag(&self, name: &str) -> bool {
        imports::has_flag(self.query.as_deref(), name)
    }

    /// The query asks for a module about the file (`?raw`, `?url`, …).
    fn wants_value(&self) -> bool {
        self.flag("raw") || self.flag("url") || self.flag("inline")
    }
}

/// A response that must be asked for again on every load.
fn fresh(content_type: &str, body: impl IntoResponse) -> Response {
    let mut response = body.into_response();
    let headers = response.headers_mut();
    if let Ok(v) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

const JS: &str = "application/javascript; charset=utf-8";

/// `export default <value>;` for a string value.
fn string_module(value: &str) -> Response {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
    if json.len() > MAX_RESPONSE_SIZE {
        return (StatusCode::PAYLOAD_TOO_LARGE, "Response too large").into_response();
    }
    fresh(JS, format!("export default {json};\n"))
}

/// A file as it is on disk.
async fn file_response(file: &std::path::Path) -> Response {
    match tokio::fs::read(file).await {
        Ok(content) if content.len() > MAX_RESPONSE_SIZE => {
            (StatusCode::PAYLOAD_TOO_LARGE, "Response too large").into_response()
        }
        Ok(content) => fresh(
            &pledgepack_core::mime::content_type(&file.to_string_lossy()),
            content,
        ),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read").into_response(),
    }
}

/// The file a request path without its extension (or with a compiled one)
/// means: `/src/utils` and `/src/utils.js` for `src/utils.ts`.
fn source_for(path: &std::path::Path) -> Option<std::path::PathBuf> {
    const EXTENSIONS: &[&str] = &[
        "tsx", "ts", "jsx", "js", "mjs", "css", "json", "vue", "svelte",
    ];
    // `./user.service` is `user.service.ts`: append before replacing.
    let appended = EXTENSIONS.iter().map(|ext| {
        let mut name = path.as_os_str().to_os_string();
        name.push(".");
        name.push(ext);
        std::path::PathBuf::from(name)
    });
    let replaced = EXTENSIONS.iter().map(|ext| path.with_extension(ext));
    appended.chain(replaced).find(|p| p.is_file())
}

async fn module_handler(
    state: Arc<DevServerState>,
    path: String,
    request: ModuleRequest,
) -> Response {
    // First, try serving from the configured public directory (static assets)
    let public_dir = &state.config.dev_server.public_dir;
    let public_root = state.config.root.join(public_dir);
    let public_path = public_root.join(&path);

    // Security: prevent path traversal via `../` in the request path
    if !is_path_within(&public_path, &state.config.root) {
        return (StatusCode::FORBIDDEN, "Path traversal denied").into_response();
    }

    // Served as a static asset only from inside the public directory: a
    // `..` that stays in the project must not serve raw source as an asset.
    if is_path_within(&public_path, &public_root) && public_path.is_file() {
        return match fs_guard::resolve_servable(&state.config.root, &path, &public_path) {
            Ok(canonical) => file_response(&canonical).await,
            Err(d) => denied_response(d),
        };
    }

    let full_path = state.config.root.join(&path);

    // Security: prevent path traversal via `../` in the request path
    if !is_path_within(&full_path, &state.config.root) {
        return (StatusCode::FORBIDDEN, "Path traversal denied").into_response();
    }

    // Goal 141: with a v2 policy, node_modules files only when resolved.
    if !state.node_modules_allowed(&path) {
        return (
            StatusCode::FORBIDDEN,
            "Access denied: not a module this app imports",
        )
            .into_response();
    }

    let full_path = if full_path.exists() {
        full_path
    } else {
        match source_for(&full_path) {
            Some(p) => p,
            None => return (StatusCode::NOT_FOUND, "Module not found").into_response(),
        }
    };

    // Deny-list / allowed-roots / extension allowlist on the final resolved
    // file (after the extension fallback above, and after symlink resolution).
    // (The canonical path is only used for validation; the un-prefixed path is
    // kept for reading so downstream tooling never sees `\\?\` paths.)
    let is_json = full_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let guarded = if is_json && request.module {
        fs_guard::resolve_servable_module(&state.config.root, &path, &full_path)
    } else {
        fs_guard::resolve_servable(&state.config.root, &path, &full_path)
    };
    if let Err(d) = guarded
        && !(request.module && state.is_imported_file(&path, &full_path))
    {
        return denied_response(d);
    }
    serve_file(state, path, full_path, request).await
}

/// Answer a request for `full_path`, a file that passed the guards and is
/// served at `/<path>`.
async fn serve_file(
    state: Arc<DevServerState>,
    path: String,
    full_path: std::path::PathBuf,
    request: ModuleRequest,
) -> Response {
    // Determine module kind from extension
    let ext_str = full_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e))
        .unwrap_or_default();
    let kind = ModuleKind::from_extension(&ext_str);
    let is_script = pledgepack_core::import_scan::is_script(kind);
    let is_style = matches!(kind, ModuleKind::Css | ModuleKind::Sass);

    // `?url`: where the file is. `?raw`: its text, untouched.
    if request.flag("url") {
        return string_module(&format!("/{path}"));
    }
    if request.flag("raw") {
        return match tokio::fs::read(&full_path).await {
            Ok(bytes) => string_module(&String::from_utf8_lossy(&bytes)),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read").into_response(),
        };
    }
    if !is_script && !is_style {
        // Images, fonts, documents, data: the bytes, unless imported.
        if !request.module && !request.wants_value() {
            if kind == ModuleKind::Asset && matches!(ext_str.as_str(), ".html" | ".htm") {
                return html_page(&state, &full_path).await;
            }
            return file_response(&full_path).await;
        }
        if matches!(kind, ModuleKind::Asset | ModuleKind::Unknown) && !request.flag("sprite") {
            if !request.flag("inline") {
                return string_module(&format!("/{path}"));
            }
            return match tokio::fs::read(&full_path).await {
                Ok(bytes) => {
                    use base64::Engine as _;
                    string_module(&format!(
                        "data:{};base64,{}",
                        pledgepack_core::mime::guess(&path),
                        base64::engine::general_purpose::STANDARD.encode(bytes)
                    ))
                }
                Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read").into_response(),
            };
        }
    }

    // Read source via Zig I/O
    let source = match pledgepack_native_sys::read_file(full_path.to_str().unwrap_or("")) {
        Ok(content) => content,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read").into_response(),
    };

    if source.len() > MAX_RESPONSE_SIZE {
        return (StatusCode::PAYLOAD_TOO_LARGE, "Response too large").into_response();
    }

    let source = state
        .config
        .css
        .precompiled(&state.config.root, &full_path)
        .unwrap_or(source);
    let source_str = String::from_utf8_lossy(&source).to_string();

    // Dependency pre-bundles are finished ES modules (CommonJS bundled into
    // a shared registry, or re-export shims): served as written, never
    // wrapped or transformed again.
    if path.starts_with("node_modules/.pledge-deps/") {
        state.record_node_modules_imports(&path, &extract_imports(&source_str));
        return fresh(JS, source_str);
    }

    // A CommonJS file imported by name (`pkg/lib/x.cjs`, or the project's
    // own): the browser has no `require`, so it is bundled like a CommonJS
    // package, over the same registry (one React, however it is reached).
    if kind == ModuleKind::JavaScript
        && pledgepack_core::dep_bundler::is_commonjs(&source_str)
        && let Some(code) = state.imports.bundle_commonjs(&path, &full_path)
    {
        return fresh(JS, code);
    }

    let in_node_modules = path.split('/').any(|s| s == "node_modules");

    // Plugin `load` (may replace the file's content) then the chained
    // `transform` hooks, exactly as the production build applies them - before
    // the built-in transform. `node_modules` is skipped (dev serves
    // dependencies untouched, and running JS hooks per dependency file would
    // dominate cold start). The plugin map traces the result back to the file.
    let mut plugin_map: Option<String> = None;
    let source_str = match state.plugin_hooks.as_ref() {
        Some(hooks) if !in_node_modules => {
            let id = normalize_path(&full_path);
            match run_plugin_module_hooks(hooks, &id, source_str).await {
                Ok((code, map)) => {
                    plugin_map = map;
                    code
                }
                Err(e) => {
                    return plugin_hook_error_response(
                        &state,
                        &path,
                        full_path.to_str().unwrap_or(""),
                        &e,
                    );
                }
            }
        }
        _ => source_str,
    };

    // Transform using Oxc (JSX → JS, TS type stripping) or Lightning CSS
    // Uses lazy pipeline initialization (feature 11: cold boot optimization)
    // The transform pipeline (Oxc, Lightning CSS) is only loaded on first request
    let file_path = full_path.to_str().unwrap_or("");
    let transform_output = {
        // The lock guards the pipeline's flags only. The transform itself
        // runs outside it, on a blocking thread: holding the write lock
        // across it made every module wait for the one before it, so a
        // page's modules were transformed one at a time (ROADMAP-2 goal
        // 137).
        state.lazy_pipeline.write().await.ensure_initialized();
        let st = state.clone();
        let (src, fp) = (source_str.clone(), file_path.to_string());
        let result = tokio::task::spawn_blocking(move || {
            // Goal 136: reuse a transform from an earlier `pledge dev` run.
            let cache_key = st.dev_cache.key(&src, kind, &fp, &st.config);
            if let Some(hit) = cache_key.as_deref().and_then(|k| st.dev_cache.get(k)) {
                return Ok(hit);
            }
            let r = pledge_transform::transform(&src, kind, &fp, false, &st.config);
            if let (Ok(out), Some(k)) = (&r, cache_key.as_deref()) {
                st.dev_cache.put(k, out);
            }
            r
        })
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("transform task failed: {e}")));
        match result {
            Ok(output) => output,
            Err(e) => {
                let clean = project_relative(&state.config.root, &format!("{:#}", e));
                return module_error(&state, &path, file_path, &clean);
            }
        }
    };

    // `enforce: 'post'` plugin transforms run on the compiled JavaScript,
    // after the built-in transform, as in the production build (goal 68).
    let mut transform_output = transform_output;
    if let Some(hooks) = state.plugin_hooks.as_ref()
        && !in_node_modules
        && !transform_output.is_css
    {
        let id = normalize_path(&full_path);
        match hooks.transform_post(&transform_output.code, &id).await {
            Ok(Some(r)) => {
                transform_output.source_map = match (transform_output.source_map.take(), r.map) {
                    (Some(prev), Some(map)) => {
                        pledgepack_core::sourcemap_compose::compose_source_maps(&map, &prev)
                    }
                    _ => None,
                };
                transform_output.code = r.code;
            }
            Ok(None) => {}
            Err(e) => {
                return plugin_hook_error_response(&state, &path, &id, &e);
            }
        }
    }

    // Track import patterns for on-demand dependency optimization (feature 15)
    {
        let import_patterns = state.import_patterns.read().await;
        if !import_patterns.contains_key(&path) {
            drop(import_patterns);
            let mut import_patterns = state.import_patterns.write().await;
            import_patterns.insert(path.clone(), extract_imports(&source_str));
        }
    }

    // Cache the transformed module for HMR diff computation (feature 10)
    // Bounded to MAX_MODULE_CACHE_SIZE entries — evicts an entry when full.
    {
        let mut module_cache = state.module_cache.write().await;
        bounded_insert(
            &mut module_cache,
            path.clone(),
            transform_output.code.clone(),
            MAX_MODULE_CACHE_SIZE,
        );
    }

    if transform_output.is_css {
        let css = state
            .imports
            .absolute_css_urls(&transform_output.code, &full_path);
        // A stylesheet changes with the files it `@import`s.
        let parts = state.imports.css_imports(&source_str, &full_path);
        state.import_graph.write().await.set(&path, parts);
        // Fonts and images of a package's stylesheet.
        let mut urls = Vec::new();
        pledgepack_core::css_urls::rewrite(&css, |u| {
            urls.push(u.to_string());
            None
        });
        state.record_node_modules_imports(&path, &urls);
        let map = transform_output.css_modules.as_deref();
        let css = match map {
            Some(map) => pledgepack_core::transform::scope_css_module_classes(&css, map),
            None => css,
        };
        if request.stylesheet {
            return fresh("text/css; charset=utf-8", css);
        }
        if request.flag("inline") {
            return string_module(&css);
        }
        let js = style_module(&css, map, &path);
        if js.len() > MAX_RESPONSE_SIZE {
            return (StatusCode::PAYLOAD_TOO_LARGE, "Response too large").into_response();
        }
        return fresh(JS, js);
    }

    // A module that names its own file (`.wasm`) names it by its address.
    let own = format!("/{}", pledgepack_core::normalize_path_str(file_path));
    if kind == ModuleKind::Wasm {
        transform_output.code = transform_output
            .code
            .replace(&own, &format!("/{path}"))
            .replace(
                &format!("{}.simd.wasm", own.trim_end_matches(".wasm")),
                &format!("/{}.simd.wasm", path.trim_end_matches(".wasm")),
            );
    }

    // JS/TS files: rewrite imports and add HMR boundary
    let mut rewritten = state.imports.rewrite(&transform_output.code, &full_path);
    if !in_node_modules
        && let Some(hooks) = state.plugin_hooks.as_ref()
        && let Err(e) = resolve_with_plugins(&state, hooks, &full_path, &mut rewritten).await
    {
        return plugin_hook_error_response(&state, &path, file_path, &e);
    }
    if let Some(import) = rewritten.missing.first() {
        let message = state.imports.missing_error(import, &source_str, &full_path);
        // A file that is not there breaks the page: show it on the page. A
        // package may still come from the page's own import map.
        if import.specifier.starts_with('.') {
            return module_error(&state, &path, file_path, &message);
        }
        warn!("{message}");
    }
    // Chain the plugins' map into the built-in transform's map so the browser
    // maps back to the file on disk, not the plugin's intermediate output.
    let source_map = match (
        transform_output.source_map.as_deref(),
        plugin_map.as_deref(),
    ) {
        (Some(outer), Some(inner)) => Some(
            pledgepack_core::sourcemap_compose::compose_source_maps(outer, inner)
                .unwrap_or_else(|| outer.to_string()),
        ),
        (Some(outer), None) => Some(outer.to_string()),
        _ => None,
    };
    serve_js_module(&path, &rewritten, source_map.as_deref(), &state).await
}

/// Imports a plugin's `resolveId` answers for: a virtual module is loaded
/// through `/@id/`, a file from its own address.
async fn resolve_with_plugins(
    state: &DevServerState,
    hooks: &PluginHookService,
    file: &std::path::Path,
    rewritten: &mut imports::Rewritten,
) -> Result<()> {
    let importer = normalize_path(file);
    let mut found: HashMap<String, String> = HashMap::new();
    for import in &rewritten.missing {
        let spec = &import.specifier;
        if found.contains_key(spec) {
            continue;
        }
        if let Some(r) = hooks.resolve_id(spec, Some(&importer)).await?
            && !r.external
        {
            found.insert(spec.clone(), state.imports.id_url(&r.id));
        }
    }
    if !found.is_empty() {
        rewritten
            .missing
            .retain(|i| !found.contains_key(&i.specifier));
        rewritten.apply(&found);
    }
    Ok(())
}

/// A page of the project requested by its file name (`/about.html`).
async fn html_page(state: &DevServerState, file: &std::path::Path) -> Response {
    match tokio::fs::read_to_string(file).await {
        Ok(html) => {
            let mut html = fill_page(&state.config, &html);
            inject_import_map(&mut html, state.import_map());
            inject_hmr_client(&mut html);
            inject_refresh_runtime(&mut html, &state.config);
            Html(html).into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read").into_response(),
    }
}

/// Report a module that cannot be served: to connected pages (the overlay)
/// and as a module that throws the message.
fn module_error(
    state: &Arc<DevServerState>,
    path: &str,
    file_path: &str,
    message: &str,
) -> Response {
    let location = pledge_diagnostics::parse_location(message);
    let rel_file = project_relative(&state.config.root, file_path);
    let _ = state.hmr_tx.send(HmrUpdate {
        update_type: "error".to_string(),
        path: path.to_string(),
        message: Some(message.to_string()),
        file: Some(rel_file.clone()),
        stack: Some(message.to_string()),
        line: location.map(|l| l.0 as u32),
        column: location.map(|l| l.1 as u32),
        ..Default::default()
    });
    if state.config.dev_server.contract.is_some() {
        let _ = state.hmr_tx.send(contract_error(
            message,
            file_path,
            &rel_file,
            location.map(|l| (l.0, l.1)),
        ));
    }
    fresh(JS, transform_error_module(path, message))
}

/// The module for an imported stylesheet: puts it in the page (one `<style>`
/// per file, replaced when the file changes) and, for a CSS Module, exports
/// the class names.
fn style_module(css: &str, classes: Option<&[(String, String)]>, path: &str) -> String {
    let json = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    let mut js = format!(
        r#"const __css = {};
const __styleId = '__pledge_style_' + {};
let __existing = document.getElementById(__styleId);
if (!__existing) {{
  __existing = document.createElement('style');
  __existing.id = __styleId;
  document.head.appendChild(__existing);
}}
__existing.textContent = __css;
"#,
        json(css),
        json(path)
    );
    if let Some(classes) = classes {
        let mut object = String::new();
        for (i, (original, scoped)) in classes.iter().enumerate() {
            object.push_str(&format!("  {}: {},\n", json(original), json(scoped)));
            // `import { btn } from './x.module.css'`, as in the build. The
            // class may be called `document` or `class`: only the exported
            // name says so.
            if pledgepack_core::is_valid_js_ident(original) && original != "default" {
                js.push_str(&format!(
                    "const __c{i} = {};\nexport {{ __c{i} as {original} }};\n",
                    json(scoped)
                ));
            }
        }
        js.push_str(&format!(
            "const __classes = {{\n{object}}};\n(window.__pledge_css_classes = window.__pledge_css_classes || {{}})[{}] = __classes;\nexport default __classes;\n",
            json(path)
        ));
    }
    js
}

/// [`style_module`] for a CSS Module whose class names are still the
/// author's. Scoping goes through the same helper as the production emit, so
/// `.btn` leaves `.btn-primary` alone.
#[cfg(test)]
fn css_module_dev_js(css: &str, classes: &[(String, String)], path: &str) -> String {
    let css = pledgepack_core::transform::scope_css_module_classes(css, classes);
    style_module(&css, Some(classes), path)
}

/// Run the plugin `load` hook (replacing `code` when a plugin provides the
/// module) and then the chained `transform` hooks for `id`. Returns the final
/// code and a source map tracing it back to the module's origin (`None` when
/// no plugin in the chain supplied a usable map).
async fn run_plugin_module_hooks(
    hooks: &PluginHookService,
    id: &str,
    code: String,
) -> Result<(String, Option<String>)> {
    match hooks.load(id).await? {
        Some(loaded) => run_plugin_transform(hooks, id, loaded.code, loaded.map).await,
        None => run_plugin_transform(hooks, id, code, None).await,
    }
}

/// The chained `transform` half of [`run_plugin_module_hooks`]: `map` is the
/// map already relating `code` to the module's origin (from `load`).
async fn run_plugin_transform(
    hooks: &PluginHookService,
    id: &str,
    code: String,
    map: Option<String>,
) -> Result<(String, Option<String>)> {
    let Some(t) = hooks.transform(&code, id).await? else {
        return Ok((code, map));
    };
    let map = match (t.map, map.as_deref()) {
        // Both supplied maps: compose (transform output -> load output -> origin).
        (Some(t_map), Some(l_map)) => {
            pledgepack_core::sourcemap_compose::compose_source_maps(&t_map, l_map)
        }
        // The input has no map (it IS the origin): the transform map is relative to it.
        (Some(t_map), None) => Some(t_map),
        // Code changed without a map: lineage broken, report none.
        (None, _) => None,
    };
    Ok((t.code, map))
}

/// Respond to a failing plugin hook the same way a failing built-in
/// transform does.
fn plugin_hook_error_response(
    state: &Arc<DevServerState>,
    path: &str,
    file_path: &str,
    e: &anyhow::Error,
) -> Response {
    let message = project_relative(&state.config.root, &format!("{e:#}"));
    module_error(state, path, file_path, &message)
}

/// Serve a JS module with HMR polyfill, dependency tracking, and source maps
async fn serve_js_module(
    path: &str,
    module: &imports::Rewritten,
    source_map: Option<&str>,
    state: &Arc<DevServerState>,
) -> Response {
    // Track imports in the dependency graph for cascading HMR updates
    let transformed = module.code.as_str();
    state.record_node_modules_imports(path, &module.imports);
    let deps = module
        .imports
        .iter()
        .map(|dep| {
            let dep = normalize_module_path(dep, path);
            dep.split(['?', '#']).next().unwrap_or(&dep).to_string()
        })
        .collect();
    state.import_graph.write().await.set(path, deps);

    // `import.meta.hot`, defined ahead of the module's own code.
    let mut hmr_polyfill = HOT_JS.replace(
        "__PLEDGE_ID__",
        &serde_json::to_string(&path).unwrap_or_else(|_| "\"\"".to_string()),
    );
    // Browsers have no `import.meta.env`; the reads the transform left are
    // of the object itself and of `BASE_URL`.
    if transformed.contains("import.meta.env") {
        hmr_polyfill.push_str(&format!(
            "import.meta.env={};\n",
            pledgepack_core::bundle::meta_env_object(false, "/")
        ));
    }

    // The code starts below the polyfill: so do the map's lines.
    let source_map = source_map.map(|m| shift_source_map(m, hmr_polyfill.matches('\n').count()));

    let mut module_with_hmr = format!("{hmr_polyfill}{transformed}");
    if source_map.is_some()
        && let Some(at) = module_with_hmr.rfind("//# sourceMappingURL=")
        && !module_with_hmr[at..].trim_end().contains('\n')
    {
        // The transform names a `.map` file only a build writes.
        module_with_hmr.truncate(at);
    }

    // CONTRACT-V3 §6 / goal 134: React Refresh registration for modules
    // that export only components.
    if state.fast_refresh
        && (path.ends_with(".tsx") || path.ends_with(".jsx"))
        && !path.contains("node_modules")
        && let Some(exports) = pledgepack_core::refresh::component_exports(transformed, "m.js")
    {
        module_with_hmr.push_str(&pledgepack_core::refresh::registration_code(
            path.trim_start_matches('/'),
            &exports,
        ));
        module_with_hmr.push_str(&pledgepack_core::refresh::hooks_code(
            path.trim_start_matches('/'),
            transformed,
        ));
    }

    // Append sourceMappingURL comment for debuggable stack traces
    if let Some(sm) = &source_map
        && !sm.is_empty()
    {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(sm.as_bytes());
        module_with_hmr.push_str(&format!(
            "\n//# sourceMappingURL=data:application/json;base64,{}\n",
            encoded
        ));
    }

    if module_with_hmr.len() > MAX_RESPONSE_SIZE {
        return (StatusCode::PAYLOAD_TOO_LARGE, "Response too large").into_response();
    }

    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        module_with_hmr,
    )
        .into_response()
}

/// `map` for the same code moved down by `lines` lines.
fn shift_source_map(map: &str, lines: usize) -> String {
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(map) else {
        return map.to_string();
    };
    if let Some(sections) = v.get_mut("sections").and_then(|s| s.as_array_mut()) {
        for section in sections {
            if let Some(line) = section.pointer_mut("/offset/line") {
                *line = (line.as_u64().unwrap_or(0) + lines as u64).into();
            }
        }
    } else if let Some(serde_json::Value::String(mappings)) = v.get_mut("mappings") {
        mappings.insert_str(0, &";".repeat(lines));
    }
    // One file: name it as its neighbours see it, not by its place on disk.
    if let Some(serde_json::Value::Array(sources)) = v.get_mut("sources")
        && let [serde_json::Value::String(only)] = sources.as_mut_slice()
    {
        *only = only.rsplit(['/', '\\']).next().unwrap_or(only).to_string();
    }
    v.to_string()
}

/// Normalize a relative import specifier to an absolute module path
fn normalize_module_path(specifier: &str, importer: &str) -> String {
    if specifier.starts_with('/') {
        return specifier.trim_start_matches('/').to_string();
    }
    if specifier.starts_with("./") || specifier.starts_with("../") {
        // Resolve relative to importer's directory
        let importer_dir = importer.rfind('/').map(|i| &importer[..i]).unwrap_or("");
        let parts: Vec<&str> = specifier.split('/').collect();
        let mut path_parts: Vec<&str> = importer_dir.split('/').filter(|s| !s.is_empty()).collect();
        for part in parts {
            match part {
                "." => {}
                ".." => {
                    path_parts.pop();
                }
                _ => {
                    path_parts.push(part);
                }
            }
        }
        return path_parts.join("/");
    }
    specifier.to_string()
}

/// WebSocket endpoint for HMR updates
/// Supports per-message deflate compression (feature 12) via axum's WebSocket upgrade
async fn hmr_websocket_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<DevServerState>>,
) -> Response {
    // SECURITY-100 goal 25: cap frame/message size so a hostile page can't
    // exhaust dev-server memory with giant frames; oversized or malformed
    // frames cause axum to close the socket.
    ws.max_frame_size(64 * 1024)
        .max_message_size(256 * 1024)
        .on_upgrade(move |socket| handle_hmr_connection(socket, state))
}

/// Wraps a serialized HMR update for the wire. Always a Text frame, whatever
/// its size: the browser client does `JSON.parse(event.data)`, and for a
/// Binary frame `event.data` is a Blob, so large updates were silently dropped.
fn hmr_wire_message(json: String) -> Message {
    Message::Text(json.into())
}

async fn handle_hmr_connection(socket: axum::extract::ws::WebSocket, state: Arc<DevServerState>) {
    info!("HMR client connected");

    // Split socket into sender and receiver
    let (mut socket_tx, mut socket_rx) = socket.split();

    // Send initial connection confirmation
    let hello = serde_json::json!({
        "type": "connected",
        "message": "Pledge HMR connected"
    });
    // Must be awaited: a `SinkExt::send` future that is merely dropped never
    // writes anything, so clients previously never received this message.
    if socket_tx
        .send(Message::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return;
    }

    // Register this client to receive HMR updates
    let (client_tx, mut client_rx) = mpsc::channel::<HmrUpdate>(HMR_CLIENT_QUEUE);
    {
        let mut clients = state.hmr_clients.write().await;
        clients.push(client_tx.clone());
        // Goal 76: a "currently connected clients" diagnostic — logged on
        // every connect/disconnect rather than only queryable on demand, so
        // it shows up in the same terminal output a developer is already
        // watching, without needing a separate endpoint to poll.
        info!("HMR client connected ({} total)", clients.len());
    }

    // CONTRACT-V3 §6: a new client gets the current diagnostics document.
    // Read only once the client is registered, and queued like any update:
    // a document pushed while the client connected (a page reloading right
    // after an edit) then reaches it either way, and only once the set
    // changes again would it be sent otherwise.
    if let Some(c) = state.config.dev_server.contract.as_ref()
        && c.live_diagnostics
        && let Some(doc) = c.last_diagnostics.lock().ok().and_then(|d| d.clone())
    {
        let _ = client_tx.try_send(HmrUpdate::contract("pledge:diagnostics", doc));
    }
    drop(client_tx);

    // Spawn a task to forward HMR updates to this WebSocket client
    // Spawn a task to forward HMR updates to this WebSocket client.
    // Always Text frames: the browser client `JSON.parse`s `event.data`,
    // which is a Blob for Binary frames (see `hmr_wire_message`).
    let send_task = tokio::spawn(async move {
        while let Some(update) = client_rx.recv().await {
            let json = match update.to_wire() {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("Failed to serialize HMR update: {}", e);
                    continue; // Skip this update instead of sending garbage
                }
            };
            if socket_tx.send(hmr_wire_message(json)).await.is_err() {
                break;
            }
        }
    });

    // Keep connection alive — handle incoming messages (ping/pong).
    // SECURITY-100 goal 25: message-rate cap — a client flooding messages
    // starves the broadcast loop; exceed it and the socket is closed.
    let mut msg_count: u32 = 0;
    let mut window_start = std::time::Instant::now();
    while let Some(msg) = socket_rx.next().await {
        if window_start.elapsed() > std::time::Duration::from_secs(10) {
            msg_count = 0;
            window_start = std::time::Instant::now();
        }
        msg_count += 1;
        if msg_count > 100 {
            tracing::warn!("HMR client exceeded message rate limit — closing");
            break;
        }
        match msg {
            Ok(Message::Ping(_)) => {
                // axum auto-responds to pings, but we can also handle explicitly
            }
            Ok(Message::Close(_)) | Err(_) => {
                info!("HMR client disconnected");
                break;
            }
            _ => {}
        }
    }

    // Clean up: remove this client from the registered list
    send_task.abort();
    // Wait for the aborted task to drop its receiver so the `is_closed()`
    // sweep below removes this client's sender now, not at some later
    // disconnect.
    let _ = send_task.await;
    {
        let mut clients = state.hmr_clients.write().await;
        clients.retain(|tx| !tx.is_closed());
        info!("HMR client disconnected ({} remaining)", clients.len());
    }
}

/// Native file watcher — uses platform-specific APIs (ReadDirectoryChangesW/inotify/FSEvents)
/// with automatic fallback to notify crate
/// Load `<root>/plugins/*.js` into a JS plugin host under the configured
/// signing/capability policy (deny-unsigned by default; opt out with
/// `plugin_security.require_signed = false`) and run `configureServer`.
/// Returns `None` when there is no plugins dir or the trust check failed.
fn load_dev_plugin_host(config: &PledgeConfig) -> Option<JsPluginHost> {
    load_dev_plugin_host_with(config, true)
}

/// [`load_dev_plugin_host`], optionally skipping `configureServer` (the
/// per-module hook host is a second instance of the same plugins and must not
/// run their server-configuration side effects twice).
fn load_dev_plugin_host_with(
    config: &PledgeConfig,
    run_configure_server: bool,
) -> Option<JsPluginHost> {
    let plugins_dir = config.root.join("plugins");
    if !plugins_dir.is_dir() {
        return None;
    }
    #[cfg(not(feature = "js-plugins"))]
    {
        let _ = run_configure_server;
        warn!(
            "Skipping the plugins/ directory: {}",
            js_plugins_off::not_built()
        );
        None
    }
    #[cfg(feature = "js-plugins")]
    load_dev_plugins(config, &plugins_dir, run_configure_server)
}

#[cfg(feature = "js-plugins")]
fn load_dev_plugins(
    config: &PledgeConfig,
    plugins_dir: &std::path::Path,
    run_configure_server: bool,
) -> Option<JsPluginHost> {
    let mut plugin_host = JsPluginHost::new();
    let (verifier, auditor) = config.plugin_security.policy();
    if let Some(v) = verifier {
        plugin_host = plugin_host.with_signing_verifier(v);
    }
    if let Some(a) = auditor {
        plugin_host = plugin_host.with_capability_auditor(a);
    }
    match plugin_host.load_dir(plugins_dir) {
        Ok(()) => {
            let middlewares = if run_configure_server {
                plugin_host.configure_server()
            } else {
                Vec::new()
            };
            for mw in &middlewares {
                info!(
                    "[plugin:{}] configureServer registered middleware ({} bytes)",
                    mw.plugin_name,
                    mw.source.len()
                );
            }
            Some(plugin_host)
        }
        Err(e) => {
            warn!(
                "Skipping plugins/ dir plugins — trust check failed: {e} \
                 (set plugin_security.require_signed = false to load unsigned plugins)"
            );
            None
        }
    }
}

/// What the dev server should do with a changed file after the plugins'
/// `handleHotUpdate` hooks have run (Vite semantics: the returned module
/// list *replaces* the default affected-module set).
#[derive(Debug, PartialEq, Eq)]
enum HotUpdatePlan {
    /// No plugin claimed the change — normal single-file update.
    Default,
    /// A plugin returned an empty list — suppress the update entirely.
    Suppress,
    /// A plugin returned an explicit module list — update exactly those.
    Modules(Vec<String>),
}

fn plan_hot_update(result: Option<pledgepack_js_plugin_host::HotUpdateResult>) -> HotUpdatePlan {
    match result {
        None => HotUpdatePlan::Default,
        Some(r) if r.module_ids.is_empty() => HotUpdatePlan::Suppress,
        Some(r) => HotUpdatePlan::Modules(r.module_ids),
    }
}

fn start_native_file_watcher(
    root: PathBuf,
    tx: mpsc::UnboundedSender<HmrUpdate>,
    server_entry: Option<String>,
    dev_config: &PledgeConfig,
) {
    let mut plugin_host = load_dev_plugin_host(dev_config);
    let has_contract = dev_config.dev_server.contract.is_some();
    let mut config = watcher::WatcherConfig::default();
    if !has_contract {
        // A build next to the dev server does not reload its pages.
        // (PledgeStack generates sources inside its output folder.)
        let below_root = |dir: &std::path::Path| {
            let dir = dir.strip_prefix(&root).unwrap_or(dir);
            let dir = dir.strip_prefix(".").unwrap_or(dir);
            let holds_sources = dev_config
                .entry
                .iter()
                .any(|e| std::path::Path::new(e.trim_start_matches("./")).starts_with(dir));
            (dir.is_relative() && dir.components().next().is_some() && !holds_sources)
                .then(|| dir.to_path_buf())
        };
        config.ignore_paths.extend(below_root(&dev_config.out_dir));
    }
    let rx = watcher::start_watcher(&root, config);

    // Determine server-only directories/patterns from server_entry
    let server_dirs = compute_server_dirs(&root, &server_entry);

    // Process events from the native watcher and send HMR updates
    while let Ok(event) = rx.recv() {
        let rel_path = normalize_path(event.path.strip_prefix(&root).unwrap_or(&event.path));

        // What the server read once, when it started.
        if !has_contract && needs_restart(&rel_path) {
            println!(
                "  \x1b[33m{rel_path} changed.\x1b[0m Restart the dev server to use the new values."
            );
            continue;
        }

        let ext = event
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        // Check if this is a server-only file change
        let is_server_file = is_server_file(&rel_path, &server_dirs, &server_entry);

        if is_server_file {
            info!(
                "Server file changed: {} — triggering graceful reload",
                rel_path
            );

            // Send "server-reload" notification so clients know to expect a brief pause
            let reload_start = HmrUpdate {
                update_type: "server-reload".to_string(),
                path: rel_path.clone(),
                message: Some("Server code changed — reloading...".to_string()),
                file: None,
                css: None,
                stack: None,
                line: None,
                column: None,
                deps: Vec::new(),
                full_reload: None,
                diff: None,
                full_code: None,
                module_map: None,
                raw: None,
            };
            let _ = tx.send(reload_start);

            // Brief delay to let clients process the notification
            std::thread::sleep(std::time::Duration::from_millis(100));

            // Send "server-reload-complete" so clients know the server is back
            let reload_done = HmrUpdate {
                update_type: "server-reload-complete".to_string(),
                path: rel_path.clone(),
                message: Some("Server code reloaded successfully".to_string()),
                file: None,
                css: None,
                stack: None,
                line: None,
                column: None,
                deps: Vec::new(),
                full_reload: None,
                diff: None,
                full_code: None,
                module_map: None,
                raw: None,
            };
            let _ = tx.send(reload_done);
            continue;
        }

        // Let plugins' `handleHotUpdate` hooks decide which modules to update.
        let plan = match plugin_host.as_mut() {
            Some(host) => {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                plan_hot_update(host.handle_hot_update(&rel_path, timestamp))
            }
            None => HotUpdatePlan::Default,
        };
        let targets: Vec<String> = match plan {
            HotUpdatePlan::Default => vec![rel_path.clone()],
            HotUpdatePlan::Suppress => {
                info!("handleHotUpdate suppressed HMR update for {}", rel_path);
                continue;
            }
            HotUpdatePlan::Modules(ids) => ids,
        };

        let contract = dev_config.dev_server.contract.as_ref();
        for target in targets {
            if let Some(c) = contract {
                // CONTRACT-V3 §6: `pledge:update` replaces the legacy JS
                // update; CSS keeps the legacy message (it carries the CSS)
                // and gets a `pledge:update` with `kind: "css"` too.
                let module = target
                    .split(['?', '#'])
                    .next()
                    .unwrap_or(&target)
                    .trim_start_matches('/')
                    .to_string();
                let mut kind = contract_update_kind(&root, &module, c.fast_refresh);
                // The browser must not get this file's own text: what it
                // shows is the finished stylesheet, which PledgeStack
                // rebuilds when the page asks for it.
                if kind == "css"
                    && dev_config
                        .css
                        .precompiled(&root, &root.join(&module))
                        .is_some()
                {
                    kind = "reload";
                }
                let _ = tx.send(HmrUpdate::contract(
                    "pledge:update",
                    serde_json::json!({ "modules": [module], "kind": kind }),
                ));
                if kind != "css" {
                    continue;
                }
            }
            // Read the new file content for diff computation. Both the changed
            // file itself and plugin-returned module ids go through fs_guard:
            // the watcher sees deny-listed files too (`secrets.json`,
            // `pledge.config.ts`, `.pledge/build-policy.json`), and a plugin's
            // `handleHotUpdate` return value is untrusted input.
            let target_path = hmr_content_path(&root, &target, &rel_path, &event.path);
            let target_is_css = target_path
                .as_deref()
                .unwrap_or(std::path::Path::new(&target))
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or(ext)
                == "css";
            let new_content = target_path
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok());

            let update = HmrUpdate {
                update_type: "update".to_string(),
                path: target,
                message: None,
                file: None,
                css: if target_is_css {
                    new_content.clone()
                } else {
                    None
                },
                stack: None,
                line: None,
                column: None,
                deps: Vec::new(),
                full_reload: None,
                diff: None,
                full_code: new_content,
                module_map: None,
                raw: None,
            };
            let _ = tx.send(update);
        }
        if let Some(c) = contract {
            push_live_diagnostics(c, &tx);
        }
    }
}

/// Remove the dev-server access-token cookies (plain and `__Host-` TLS
/// variant) from a `Cookie` header value. `None` when nothing is left.
fn strip_access_token_cookies(raw: &str) -> Option<String> {
    let kept: Vec<&str> = raw
        .split(';')
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let name = pair.split('=').next().unwrap_or("").trim();
            !(name.eq_ignore_ascii_case(ACCESS_TOKEN_COOKIE)
                || name.eq_ignore_ascii_case(ACCESS_TOKEN_COOKIE_TLS))
        })
        .collect();
    (!kept.is_empty()).then(|| kept.join("; "))
}

/// The file whose contents may be attached to an HMR update for `target`, or
/// `None` when fs_guard refuses it. The update itself is still broadcast (the
/// client re-fetches the module through fs_guard), it just carries no content.
fn hmr_content_path(
    root: &std::path::Path,
    target: &str,
    rel_path: &str,
    changed: &std::path::Path,
) -> Option<PathBuf> {
    let cleaned = target
        .split(['?', '#'])
        .next()
        .unwrap_or(target)
        .trim_start_matches('/');
    let candidate = if target == rel_path {
        changed.to_path_buf()
    } else {
        root.join(cleaned)
    };
    match fs_guard::resolve_servable(root, cleaned, &candidate) {
        Ok(p) => Some(p),
        Err(_) => {
            info!("HMR: not attaching contents of protected file {}", target);
            None
        }
    }
}

/// `pledge:update` kind for a changed module (CONTRACT-V3 §6).
fn contract_update_kind(root: &std::path::Path, module: &str, fast_refresh: bool) -> &'static str {
    let lower = module.to_ascii_lowercase();
    if lower.ends_with(".css") || lower.ends_with(".scss") || lower.ends_with(".sass") {
        return "css";
    }
    if fast_refresh && (lower.ends_with(".tsx") || lower.ends_with(".jsx")) {
        let Ok(src) = std::fs::read_to_string(root.join(module)) else {
            return "reload";
        };
        // A component, or a file that no longer parses: refresh. For the
        // second, the re-import gets the transform error (`pledge:error`),
        // the page stays as it was, and the fix refreshes it; a reload
        // would only render the same error again, without the overlay's
        // build item.
        if pledgepack_core::refresh::component_exports(&src, module).is_some()
            || !pledgepack_core::refresh::parses(&src, module)
        {
            return "refresh";
        }
    }
    "reload"
}

/// CONTRACT-V3 §6 `dev.live_diagnostics`: rerun the policy checks and push
/// the document when the set of diagnostics changed.
fn push_live_diagnostics(
    c: &pledgepack_core::config::DevContract,
    tx: &mpsc::UnboundedSender<HmrUpdate>,
) {
    if !c.live_diagnostics {
        return;
    }
    let Some(diagnose) = &c.diagnose else {
        return;
    };
    let doc = diagnose();
    let Ok(mut last) = c.last_diagnostics.lock() else {
        return;
    };
    let same = last
        .as_ref()
        .is_some_and(|l| l.get("diagnostics") == doc.get("diagnostics"));
    if same {
        return;
    }
    *last = Some(doc.clone());
    let _ = tx.send(HmrUpdate::contract("pledge:diagnostics", doc));
}

/// Files that only count when the dev server starts: its configuration and
/// the `.env` files.
fn needs_restart(rel_path: &str) -> bool {
    rel_path.starts_with(".env")
        || matches!(
            rel_path,
            "pledge.json"
                | "pledge.config.ts"
                | "pledge.config.js"
                | "pledge.config.mjs"
                | "pledge.config.json"
                | "tsconfig.json"
                | "jsconfig.json"
        )
}

/// Compute server-only directories from the server_entry config
fn compute_server_dirs(root: &std::path::Path, server_entry: &Option<String>) -> Vec<String> {
    let mut dirs = Vec::new();
    if let Some(entry) = server_entry {
        // Derive server directory from entry path (e.g., "server/index.ts" → "server")
        if let Some(parent) = std::path::Path::new(entry).parent()
            && !parent.as_os_str().is_empty()
        {
            dirs.push(normalize_path(parent));
        }
    }
    // Common SSR/API directories
    for common in &["api", "server", "src/api", "src/server", "app/api"] {
        if root.join(common).is_dir() {
            dirs.push(common.to_string());
        }
    }
    dirs
}

/// Check if a file path is a server-only file
fn is_server_file(rel_path: &str, server_dirs: &[String], server_entry: &Option<String>) -> bool {
    // Check if it's the server entry file itself
    if let Some(entry) = server_entry
        && rel_path == entry.as_str()
    {
        return true;
    }
    // Check if it's in a server directory — on a `/` boundary, so
    // `app/api-docs/page.tsx` is not inside `app/api`.
    server_dirs.iter().any(|dir| {
        let dir = dir.trim_end_matches('/');
        rel_path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Detect multi-entry HTML files in the project root
/// Looks for index.html, admin.html, mobile.html, etc.
fn detect_entries(config: &PledgeConfig) -> Vec<EntryConfig> {
    let mut entries = Vec::new();

    // Check for explicit html_entry in config
    if let Some(ref html_entry) = config.html_entry {
        let entry_module = config.entry.first().cloned().unwrap_or_default();
        entries.push(EntryConfig {
            name: "index".to_string(),
            html_file: html_entry.clone(),
            entry_module,
        });
        return entries;
    }

    // Auto-detect HTML files in root and src directories
    let check_dirs = [config.root.clone(), config.root.join("src")];

    for dir in &check_dirs {
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries_iter) = std::fs::read_dir(dir) {
            for entry in entries_iter.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with(".html") {
                    continue;
                }

                let entry_name = name.trim_end_matches(".html").to_string();

                // Skip non-entry HTML files (like error pages)
                if entry_name == "error" || entry_name == "404" {
                    continue;
                }

                // Find the corresponding entry module
                let entry_module = if entry_name == "index" {
                    config
                        .entry
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "src/index.tsx".to_string())
                } else {
                    // Look for matching JS/TS file
                    let candidates = [
                        format!("src/{}.tsx", entry_name),
                        format!("src/{}.ts", entry_name),
                        format!("src/{}/index.tsx", entry_name),
                        format!("src/{}/index.ts", entry_name),
                        format!("{}.tsx", entry_name),
                        format!("{}.ts", entry_name),
                    ];
                    candidates
                        .iter()
                        .find(|c| config.root.join(c).exists())
                        .cloned()
                        .unwrap_or_else(|| format!("src/{}.tsx", entry_name))
                };

                let html_rel = path
                    .strip_prefix(&config.root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .to_string();

                entries.push(EntryConfig {
                    name: entry_name,
                    html_file: html_rel,
                    entry_module,
                });
            }
        }
    }

    // If no entries found, default to index
    if entries.is_empty() {
        entries.push(EntryConfig {
            name: "index".to_string(),
            html_file: "index.html".to_string(),
            entry_module: config
                .entry
                .first()
                .cloned()
                .unwrap_or_else(|| "src/index.tsx".to_string()),
        });
    }

    entries
}

/// Registers `/{name}` for every non-index entry (feature 13). The route has
/// no path capture, so the entry name is bound into the handler here rather
/// than extracted with `Path<String>` (which made every such route a 500).
fn add_entry_routes(
    mut app: Router<Arc<DevServerState>>,
    entries: &[EntryConfig],
) -> Router<Arc<DevServerState>> {
    for entry in entries.iter().filter(|e| e.name != "index") {
        // Route syntax characters would make `Router::route` panic.
        if entry.name.is_empty() || entry.name.contains(['{', '}', '*', '/']) {
            continue;
        }
        let entry_path = format!("/{}", entry.name);
        let name = entry.name.clone();
        app = app.route(
            &entry_path,
            get(move |State(state): State<Arc<DevServerState>>| {
                entry_index_handler(state, name.clone())
            }),
        );
        info!("Multi-entry route: {} → {}", entry_path, entry.html_file);
    }
    app
}

/// Entry index handler for multi-entry dev server (feature 13)
/// Serves the HTML file for a specific entry point (e.g., /admin → admin.html)
async fn entry_index_handler(state: Arc<DevServerState>, entry_name: String) -> Response {
    let entries = state.entries.read().await;
    let entry = entries.iter().find(|e| e.name == entry_name);

    let entry = match entry {
        Some(e) => e,
        None => return (StatusCode::NOT_FOUND, "Entry not found").into_response(),
    };
    let html_path = state.config.root.join(&entry.html_file);

    let mut html = match std::fs::read_to_string(&html_path) {
        Ok(content) => fill_page(&state.config, &content),
        Err(_) => {
            // Auto-generate HTML shell from layout.tsx
            let (html_attrs, head_content) =
                match shell_generator::try_extract_shell_from_project(&state.config.root) {
                    Some((attrs, head)) => (attrs, head),
                    None => (
                        "lang=\"en\"".to_string(),
                        format!("<title>Pledge — {}</title>", entry.name),
                    ),
                };
            shell_generator::generate_html_shell(&html_attrs, &head_content, "", state.import_map())
        }
    };

    inject_import_map(&mut html, state.import_map());

    inject_hmr_client(&mut html);
    inject_refresh_runtime(&mut html, &state.config);

    Html(html).into_response()
}

/// Broadcast HMR updates to all connected WebSocket clients
/// Also computes dependent modules from the import graph for cascading HMR updates
/// and computes line-level diffs for partial HMR updates (feature 10)
/// and tracks import pattern changes for on-demand optimization (feature 15)
async fn hmr_broadcast_loop(
    state: Arc<DevServerState>,
    mut hmr_rx: mpsc::UnboundedReceiver<HmrUpdate>,
) {
    while let Some(mut update) = hmr_rx.recv().await {
        info!("HMR update: {} (type: {})", update.path, update.update_type);

        // Compute line-level diff for partial HMR updates (feature 10)
        if update.update_type == "update"
            && let Some(ref full_code) = update.full_code
        {
            let module_cache = state.module_cache.read().await;
            if let Some(old_code) = module_cache.get(&update.path) {
                let diff = hmr_diff::compute_diff(old_code, full_code);
                if diff.is_small_default() {
                    update.diff = Some(diff);
                } else {
                    update.diff = None;
                }
            }
            drop(module_cache);

            let mut module_cache = state.module_cache.write().await;
            bounded_insert(
                &mut module_cache,
                update.path.clone(),
                full_code.clone(),
                MAX_MODULE_CACHE_SIZE,
            );
        }

        // CSS Modules: compute class name mappings for HMR remapping
        // When a .module.css changes, transform it to get the new scoped class names
        // and include the mapping in the update so clients can re-import the module
        if update.update_type == "update"
            && update.path.ends_with(".module.css")
            && let Some(ref full_code) = update.full_code
        {
            let mut lazy_pipeline = state.lazy_pipeline.write().await;
            lazy_pipeline.ensure_initialized();
            let kind = ModuleKind::from_extension(".css");
            let file = state.config.root.join(update.path.trim_start_matches('/'));
            let file = file.to_string_lossy();
            if let Ok(css_output) =
                pledge_transform::transform(full_code, kind, &file, false, &state.config)
                && let Some(ref css_module_map) = css_output.css_modules
            {
                let map: serde_json::Map<String, serde_json::Value> = css_module_map
                    .iter()
                    .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                    .collect();
                update.module_map = Some(serde_json::Value::Object(map));
            }
        }

        // Track import pattern changes for on-demand optimization (feature 15)
        if update.update_type == "update"
            && let Some(ref new_code) = update.full_code
        {
            let new_imports = extract_imports(new_code);
            let import_patterns = state.import_patterns.read().await;
            let old_imports = import_patterns.get(&update.path);
            let imports_changed = old_imports.is_none_or(|old| {
                old.len() != new_imports.len()
                    || old.iter().zip(new_imports.iter()).any(|(a, b)| a != b)
            });
            drop(import_patterns);

            if imports_changed {
                info!(
                    "Import patterns changed for {}, re-optimizing dependencies",
                    update.path
                );
                let mut import_patterns = state.import_patterns.write().await;
                import_patterns.insert(update.path.clone(), new_imports);
                let mut lazy_pipeline = state.lazy_pipeline.write().await;
                lazy_pipeline.mark_deps_dirty(&update.path);
            }
        }

        // Compute dependent modules that need cascading updates
        if update.update_type == "update" {
            update.deps = state.import_graph.read().await.dependents(&update.path);
        }

        // Broadcast to all registered client channels. A client whose queue
        // is full (a backgrounded tab, a stalled socket) is dropped: its
        // socket closes and the browser reconnects with a fresh page.
        let mut clients = state.hmr_clients.write().await;
        clients.retain(|client_tx| match client_tx.try_send(update.clone()) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!("HMR client is not keeping up; disconnecting it");
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        });
    }
}

/// Updates queued per HMR client before it is considered stalled.
const HMR_CLIENT_QUEUE: usize = 256;

/// Specifiers a script imports, sorted, each once.
fn extract_imports(code: &str) -> Vec<String> {
    let mut imports: Vec<String> =
        pledgepack_core::import_scan::scan(code, std::path::Path::new("m.tsx"), ModuleKind::Tsx)
            .unwrap_or_default()
            .into_iter()
            .map(|i| i.specifier)
            .collect();
    imports.sort();
    imports.dedup();
    imports
}

/// Normalize a configured proxy prefix (`"/api"`, `"api/"`, `"/api/"`) to
/// `"/api"`. Returns `None` for an empty / root-only prefix, which would
/// shadow every app route.
fn normalize_proxy_prefix(path: &str) -> Option<String> {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(format!("/{trimmed}"))
    }
}

/// Build the upstream URL for a proxied request.
///
/// `request_path` is the full incoming path (including the prefix) and
/// `query` the raw query string, if any — the query string must be forwarded
/// or `/api/users?id=1` silently loses its parameters.
fn proxy_upstream_url(
    target: &str,
    prefix: &str,
    rewrite: bool,
    request_path: &str,
    query: Option<&str>,
) -> Option<String> {
    let target = target.trim_end_matches('/');
    let rest = request_path.strip_prefix(prefix).unwrap_or(request_path);
    // A `..` (including percent-encoded) in the remainder can escape the
    // proxied path prefix at the upstream — refuse instead of forwarding.
    // Backslash too: some upstreams (IIS, some Node static servers) treat it
    // as a separator, so `..%5C..%5Cadmin` would climb out as well.
    let decoded = percent_decode(rest);
    if decoded.split(['/', '\\']).any(|seg| seg == "..") {
        return None;
    }
    let mut url = if rewrite {
        format!("{target}{rest}")
    } else {
        format!("{target}{prefix}{rest}")
    };
    // Never forward the dev-server access token to the upstream backend.
    if let Some(q) = query {
        let filtered: Vec<&str> = q
            .split('&')
            .filter(|pair| {
                let key = pair.split('=').next().unwrap_or("");
                !key.eq_ignore_ascii_case("token")
            })
            .collect();
        if !filtered.is_empty() {
            url.push('?');
            url.push_str(&filtered.join("&"));
        }
    }
    Some(url)
}

/// Goal 141: request path (no leading `/`) with the query dropped, percent
/// escapes decoded and `.`/empty segments removed. `None` if any segment is
/// `..`, so traversal cannot hop into or out of `node_modules/.pledge-deps/`.
fn normalize_node_modules_request(path: &str) -> Option<String> {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let decoded = percent_decode(path);
    let mut segs = Vec::new();
    for seg in decoded.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => return None,
            s => segs.push(s),
        }
    }
    Some(segs.join("/"))
}

/// Minimal percent-decoder for the `..`-check above (query strings are left
/// encoded; only the path remainder is inspected).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| -> Option<u8> {
                match c {
                    b'0'..=b'9' => Some(c - b'0'),
                    b'a'..=b'f' => Some(c - b'a' + 10),
                    b'A'..=b'F' => Some(c - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// SECURITY-100 goal 27: upstream allowlist. The proxy target comes from
/// config, but a hostile/mangled config (or a plugin-generated one) must
/// not turn the dev server into an SSRF pivot: only `http(s)` schemes and
/// ports that a dev backend plausibly uses are accepted. `ws://` targets
/// are refused on purpose — configure `http(s)` and the ws handler derives
/// `ws(s)://` itself. Privileged ports other than 80/443 (22, 25, 389, …)
/// are refused; no dev backend lives there.
fn upstream_target_allowed(target: &str) -> Result<(), String> {
    let url =
        reqwest::Url::parse(target).map_err(|e| format!("unparseable target {target:?}: {e}"))?;
    match url.scheme() {
        "http" | "https" => {}
        s => {
            return Err(format!(
                "scheme {s:?} not allowed — proxy targets must be http(s)"
            ));
        }
    }
    let port = url.port_or_known_default().unwrap_or(0);
    if matches!(port, 80 | 443) || port >= 1024 {
        Ok(())
    } else {
        Err(format!(
            "upstream port {port} refused — only 80/443 and >=1024 are allowed"
        ))
    }
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "transfer-encoding"
            | "te"
            | "trailer"
            | "upgrade"
    )
}

/// Register the configured `proxy` entries on `app`. Each entry serves both
/// `<prefix>` and `<prefix>/{*rest}` (HTTP and, when `ws` is set, WebSocket
/// upgrades on the same route — axum forbids two handlers on one path+method).
fn add_proxy_routes(mut app: Router, proxies: &[pledgepack_core::config::ProxyConfig]) -> Router {
    for proxy in proxies {
        if let Err(why) = upstream_target_allowed(&proxy.target) {
            warn!(
                "Ignoring proxy entry {} → {}: {why}",
                proxy.path, proxy.target
            );
            continue;
        }
        let Some(prefix) = normalize_proxy_prefix(&proxy.path) else {
            warn!(
                "Ignoring proxy entry with empty path (target {}): it would shadow every route",
                proxy.target
            );
            continue;
        };
        info!(
            "Proxy: {} → {}{}{}",
            prefix,
            proxy.target,
            if proxy.rewrite { " (rewrite)" } else { "" },
            if proxy.ws { " (ws)" } else { "" }
        );
        let ctx = Arc::new((prefix.clone(), proxy.clone()));
        // `Result<..>` rather than `Option<..>`: `WebSocketUpgrade` has no
        // `OptionalFromRequestParts` impl, and a plain HTTP request must fall
        // through to the HTTP proxy instead of being rejected.
        let handler = move |ws: Result<
            WebSocketUpgrade,
            axum::extract::ws::rejection::WebSocketUpgradeRejection,
        >,
                            req: axum::extract::Request| {
            let ctx = ctx.clone();
            async move { proxy_request(ws.ok(), req, &ctx.0, &ctx.1).await }
        };
        app = app
            .route(&prefix, axum::routing::any(handler.clone()))
            .route(&format!("{prefix}/{{*rest}}"), axum::routing::any(handler));
    }
    app
}

async fn proxy_request(
    ws: Option<WebSocketUpgrade>,
    req: axum::extract::Request,
    prefix: &str,
    proxy: &pledgepack_core::config::ProxyConfig,
) -> Response {
    let Some(target_url) = proxy_upstream_url(
        &proxy.target,
        prefix,
        proxy.rewrite,
        req.uri().path(),
        req.uri().query(),
    ) else {
        warn!(
            "proxy: refused upstream escape for {}",
            sanitize_uri_for_log(req.uri())
        );
        return (StatusCode::BAD_REQUEST, "Path escapes proxy prefix").into_response();
    };

    if let Some(ws) = ws
        && proxy.ws
    {
        return ws.on_upgrade(move |socket| ws_proxy_handler(socket, target_url));
    }

    proxy_handler(req, &target_url, &proxy.headers).await
}

/// Proxy handler for dev server API proxying.
/// Forwards the request (method, headers, body) to `target_url` and relays
/// the response. Redirects are NOT followed — they are relayed to the browser.
async fn proxy_handler(
    req: axum::extract::Request,
    target_url: &str,
    extra_headers: &std::collections::HashMap<String, String>,
) -> Response {
    use std::sync::OnceLock;
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    let Some(client) = CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(10))
                // Between reads, not overall: a long-lived stream (SSE) stays
                // open while it sends, a hung upstream is cut off.
                .read_timeout(std::time::Duration::from_secs(60))
                .build()
                .ok()
        })
        .as_ref()
    else {
        return (StatusCode::BAD_GATEWAY, "Proxy client unavailable").into_response();
    };

    let (parts, body) = req.into_parts();
    info!(
        "Proxy: {} {} → {}",
        parts.method,
        parts.uri.path(),
        target_url
    );

    let req_method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes())
        .unwrap_or(reqwest::Method::GET);

    const MAX_PROXY_BODY: usize = 100 * 1024 * 1024; // 100 MB
    let body_bytes = match axum::body::to_bytes(body, MAX_PROXY_BODY).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (StatusCode::PAYLOAD_TOO_LARGE, "Body too large").into_response();
        }
    };

    // SECURITY-100 goal 27: cap in-flight upstream connections per host so a
    // burst of proxied requests can't exhaust the upstream (or the dev
    // server's own connection pool) — excess requests get a fast 429 rather
    // than queueing unboundedly.
    let upstream_host = target_url
        .split("://")
        .nth(1)
        .map(|h| h.split('/').next().unwrap_or("").to_string())
        .unwrap_or_default();
    let permit = {
        static PERMITS: OnceLock<
            std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>,
        > = OnceLock::new();
        let sem = {
            let mut map = PERMITS
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
                .lock()
                .unwrap();
            map.entry(upstream_host)
                .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(128)))
                .clone()
        };
        match tokio::sync::Semaphore::try_acquire_owned(sem) {
            Ok(p) => p,
            Err(_) => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    "too many in-flight upstream requests",
                )
                    .into_response();
            }
        }
    };

    let mut request = client.request(req_method, target_url);
    for (name, value) in parts.headers.iter() {
        let n = name.as_str();
        // `host` must describe the upstream, `content-length` is recomputed,
        // and the dev-server access token must not leak to the backend.
        // `referer` is stripped (SECURITY-100 goal 27): the browser address
        // may carry `?token=` or a private path that must not leak upstream.
        if is_hop_by_hop(n) || matches!(n, "host" | "content-length" | "x-pledge-token" | "referer")
        {
            continue;
        }
        if n == "cookie" {
            // Strip the `pledge_token` / `__Host-pledge_token` cookie pairs;
            // forward the rest.
            if let Ok(raw) = value.to_str() {
                let Some(kept) = strip_access_token_cookies(raw) else {
                    continue;
                };
                request = request.header("cookie", kept);
            }
            continue;
        }
        request = request.header(n, value.as_bytes());
    }
    for (k, v) in extra_headers {
        request = request.header(k.as_str(), v.as_str());
    }
    let request = request.body(body_bytes);

    match request.send().await {
        Ok(resp) => {
            let status = resp.status();
            let headers = resp.headers().clone();
            // Bound the upstream response: a misbehaving/hijacked backend
            // must not exhaust dev-server memory.
            const MAX_UPSTREAM_BODY: usize = 100 * 1024 * 1024;
            if resp
                .content_length()
                .is_some_and(|n| n > MAX_UPSTREAM_BODY as u64)
            {
                return (StatusCode::PAYLOAD_TOO_LARGE, "Upstream body too large").into_response();
            }
            // Relayed as it arrives (SSE and streaming endpoints work), and
            // cut off past the cap. The per-host permit is held until the
            // stream ends, not just until the headers arrive.
            use futures_util::StreamExt;
            let mut relayed = 0usize;
            let stream = resp.bytes_stream().map(move |chunk| {
                let _held = &permit;
                let c = chunk.map_err(|e| {
                    tracing::warn!("Proxy body read error: {}", e);
                    std::io::Error::other(e)
                })?;
                relayed += c.len();
                if relayed > MAX_UPSTREAM_BODY {
                    return Err(std::io::Error::other("upstream body too large"));
                }
                Ok(c)
            });

            let mut response = axum::response::Response::new(axum::body::Body::from_stream(stream));
            *response.status_mut() =
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            for (key, value) in headers.iter() {
                let k = key.as_str();
                if is_hop_by_hop(k) || k == "content-length" {
                    continue;
                }
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_bytes(value.as_bytes()),
                ) {
                    // `append`, not `insert`: repeated headers (Set-Cookie)
                    // must all survive.
                    response.headers_mut().append(name, val);
                }
            }
            response
        }
        Err(e) => {
            tracing::warn!("Proxy error: {}", e);
            (StatusCode::BAD_GATEWAY, format!("Proxy error: {}", e)).into_response()
        }
    }
}

/// WebSocket proxy handler — bridges client WebSocket to target WebSocket
async fn ws_proxy_handler(client_socket: axum::extract::ws::WebSocket, target_url: String) {
    // Convert http(s):// to ws(s)://
    let ws_url = target_url
        .replacen("http://", "ws://", 1)
        .replacen("https://", "wss://", 1);

    info!("WS Proxy: connecting to {}", ws_url);

    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    // Connect to the target WebSocket
    let (target_socket, _) = match tokio_tungstenite::connect_async(&ws_url).await {
        Ok(conn) => conn,
        Err(e) => {
            tracing::warn!("WS Proxy connection failed: {}", e);
            return;
        }
    };

    let (client_sink, client_stream) = client_socket.split();
    let (target_sink, target_stream) = target_socket.split();

    // Convert client messages to tungstenite messages and forward
    let client_to_target = client_stream
        .filter_map(|msg| async {
            match msg {
                Ok(axum::extract::ws::Message::Text(text)) => {
                    Some(Ok(Message::Text(text.to_string().into())))
                }
                Ok(axum::extract::ws::Message::Binary(bin)) => Some(Ok(Message::Binary(bin))),
                Ok(axum::extract::ws::Message::Ping(data)) => Some(Ok(Message::Ping(data))),
                Ok(axum::extract::ws::Message::Pong(data)) => Some(Ok(Message::Pong(data))),
                Ok(axum::extract::ws::Message::Close(_)) => Some(Ok(Message::Close(None))),
                Err(_) => None,
            }
        })
        .forward(target_sink);

    // Convert target messages to client messages and forward
    let target_to_client = target_stream
        .filter_map(|msg| async {
            match msg {
                Ok(Message::Text(text)) => Some(Ok(axum::extract::ws::Message::Text(
                    text.to_string().into(),
                ))),
                Ok(Message::Binary(bin)) => Some(Ok(axum::extract::ws::Message::Binary(bin))),
                Ok(Message::Ping(data)) => Some(Ok(axum::extract::ws::Message::Ping(data))),
                Ok(Message::Pong(data)) => Some(Ok(axum::extract::ws::Message::Pong(data))),
                Ok(Message::Close(_)) => Some(Ok(axum::extract::ws::Message::Close(None))),
                Ok(_) => None,
                Err(_) => None,
            }
        })
        .forward(client_sink);

    tokio::select! {
        _ = client_to_target => {},
        _ = target_to_client => {},
    }

    info!("WS Proxy: connection closed");
}

/// Virtual file system handler — /@fs/<path> serves files from absolute paths
/// This mirrors Vite's /@fs/ virtual module system for internal module resolution
async fn virtual_fs_handler(
    State(state): State<Arc<DevServerState>>,
    Path(path): Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    headers: HeaderMap,
) -> Response {
    // /@fs/ serves files from absolute paths on the filesystem, but only
    // inside the allowed roots (project root + `PLEDGE_DEV_FS_ALLOW`) or
    // imported by a served module (a workspace package next to the app),
    // never secrets (deny-list), and only module/asset extensions. The guard
    // canonicalizes (symlinks, case, 8.3 names) and rejects `::$DATA`
    // streams and trailing dots/spaces.
    let full_path = fs_path_from_request(&path);
    let canonical = match fs_guard::resolve_servable(&state.config.root, &path, &full_path) {
        Ok(c) => c,
        Err(d) => {
            if !state.is_imported_file(&path, &full_path) {
                return denied_response(d);
            }
            match full_path.canonicalize() {
                Ok(c) => c,
                Err(_) => return denied_response(d),
            }
        }
    };
    // Goal 141: the same rule as for `/node_modules/…`, whatever the route.
    if let Some(url) = state.config.root.canonicalize().ok().and_then(|root| {
        let rel = canonical.strip_prefix(&root).ok()?;
        Some(normalize_path(rel))
    }) && !state.node_modules_allowed(&url)
        && !state.imports.is_imported(&canonical)
    {
        return denied_response(fs_guard::Denied::Forbidden);
    }
    let request = ModuleRequest::new(query, &headers);
    if request.module || request.stylesheet || request.wants_value() {
        let full_path = std::path::PathBuf::from(pledgepack_core::display_path(&canonical));
        return serve_file(state, format!("@fs/{path}"), full_path, request).await;
    }
    file_response(&canonical).await
}

/// Virtual ID handler — /@id/<id> serves modules by virtual identifier
/// Used for resolving bare module specifiers and internal module IDs
async fn virtual_id_handler(
    State(state): State<Arc<DevServerState>>,
    Path(path): Path<String>,
) -> Response {
    // /@id/ resolves virtual module IDs to actual files.
    //
    // SECURITY: every branch below joins `path` (attacker-controlled — it's
    // the raw URL path segment) onto `state.config.root`. Unlike
    // `virtual_fs_handler` above, this function previously never checked
    // the joined path stayed within the project root before reading it —
    // a request like `/@id/../../../../etc/passwd` (or its `..%2f`-encoded
    // form, which axum's `Path` extractor already decodes before this
    // function sees it) would `.join()` straight through the `..`
    // components and read arbitrary files outside the project, served back
    // to the requester. Fixed by checking `is_path_within` (the same guard
    // `public_dir_handler` already uses below) before every read. See
    // PR-100 goal 77 — found while writing adversarial
    // tests for this handler, not merely confirming an existing guard.
    //
    // Every branch is additionally gated by `fs_guard::resolve_servable`
    // (deny-list for secrets, extension allowlist, symlink/short-name
    // resolution), applied to the file actually read.
    //
    // Plugin virtual modules: `resolveId` then `load` (then the chained
    // `transform`s), before any file-system lookup. Vite escapes the NUL that
    // prefixes virtual ids as `__x00__` in URLs.
    if let Some(hooks) = state.plugin_hooks.as_ref() {
        let requested = path.replace("__x00__", "\0");
        let id = match hooks.resolve_id(&requested, None).await {
            Ok(Some(r)) if r.external => None,
            Ok(Some(r)) => Some(r.id),
            Ok(None) => Some(requested.clone()),
            Err(e) => return plugin_hook_error_response(&state, &path, &requested, &e),
        };
        if let Some(id) = id {
            match hooks.load(&id).await {
                Ok(Some(loaded)) => {
                    let (code, map) =
                        match run_plugin_transform(hooks, &id, loaded.code, loaded.map).await {
                            Ok(v) => v,
                            Err(e) => return plugin_hook_error_response(&state, &path, &id, &e),
                        };
                    if code.len() > MAX_RESPONSE_SIZE {
                        return (StatusCode::PAYLOAD_TOO_LARGE, "Response too large")
                            .into_response();
                    }
                    // A virtual module's imports resolve from the project root.
                    let importer = state.config.root.join("__virtual__.js");
                    let mut rewritten = state.imports.rewrite(&code, &importer);
                    if let Err(e) =
                        resolve_with_plugins(&state, hooks, &importer, &mut rewritten).await
                    {
                        return plugin_hook_error_response(&state, &path, &id, &e);
                    }
                    return serve_js_module(&path, &rewritten, map.as_deref(), &state).await;
                }
                Ok(None) => {}
                Err(e) => return plugin_hook_error_response(&state, &path, &id, &e),
            }
        }
    }

    // A project file, by its path.
    let root_path = state.config.root.join(&path);
    if root_path.is_file()
        && is_path_within(&root_path, &state.config.root)
        && let Ok(guarded) = fs_guard::resolve_servable(&state.config.root, &path, &root_path)
    {
        return file_response(&guarded).await;
    }

    // A package or a file of one: import maps point here for packages the
    // start-up scan did not see. Pre-bundled now, then asked for at its own
    // address, so the page has one copy. With a v2 policy only what a served
    // module imports is pre-bundled.
    if state.config.dev_server.contract.is_none()
        && !path.starts_with('.')
        && !path.contains("..")
        && pledgepack_core::import_scan::is_bare(&path)
    {
        let importer = state.config.root.join("index.html");
        let name = path.clone();
        let st = state.clone();
        let url = tokio::task::spawn_blocking(move || st.imports.package_url(&name, &importer))
            .await
            .ok()
            .flatten();
        if let Some(url) = url
            && let Ok(location) = HeaderValue::from_str(&url)
        {
            return (
                StatusCode::TEMPORARY_REDIRECT,
                [
                    (header::LOCATION, location),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
                ],
            )
                .into_response();
        }
    }

    (StatusCode::NOT_FOUND, "Virtual module not found").into_response()
}

/// Public directory handler — serves static assets from the configured public directory
async fn public_dir_handler(
    State(state): State<Arc<DevServerState>>,
    Path(path): Path<String>,
    request_headers: HeaderMap,
) -> Response {
    let public_dir = &state.config.dev_server.public_dir;
    let public_root = state.config.root.join(public_dir);
    let public_path = public_root.join(&path);

    // Security: the request must stay inside the public directory, not just
    // the project (`..%2Fsrc%2Fapi%2Fadmin.ts` would serve raw source).
    if !is_path_within(&public_path, &public_root) {
        return (StatusCode::FORBIDDEN, "Path traversal denied").into_response();
    }

    if !public_path.is_file() {
        return (StatusCode::NOT_FOUND, "Static asset not found").into_response();
    }
    let public_path = match fs_guard::resolve_servable(&state.config.root, &path, &public_path) {
        Ok(p) => p,
        Err(d) => return denied_response(d),
    };

    if let Ok(content) = tokio::fs::read(&public_path).await {
        if content.len() > MAX_RESPONSE_SIZE {
            return (StatusCode::PAYLOAD_TOO_LARGE, "Response too large").into_response();
        }
        let content_type = guess_content_type(&path);

        // Compute ETag from content hash for conditional requests
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        content.hash(&mut hasher);
        let etag = format!("\"{:x}\"", hasher.finish());

        // Check If-None-Match for conditional request — return 304 if ETag matches
        if let Some(if_none_match) = request_headers.get("if-none-match")
            && if_none_match == etag.as_bytes()
        {
            return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag.as_str())]).into_response();
        }

        return (
            [
                (header::CONTENT_TYPE, content_type),
                // Revalidate every time: an edited public file must show up
                // on reload; the ETag keeps that a cheap 304.
                (header::CACHE_CONTROL, "no-cache".to_string()),
                (header::ETAG, etag),
            ],
            content,
        )
            .into_response();
    }

    (StatusCode::NOT_FOUND, "Static asset not found").into_response()
}

/// `Content-Type` of a static file, from its extension.
fn guess_content_type(path: &str) -> String {
    pledgepack_core::mime::content_type(path)
}

/// Open the default browser to the given URL.
/// Uses the `opener` crate for cross-platform support (Windows, macOS, Linux, WSL).
fn open_browser(url: &str) {
    match opener::open(url) {
        Ok(_) => info!("Opened browser at {}", url),
        Err(e) => tracing::warn!("Failed to open browser: {}", e),
    }
}

/// Generate a self-signed TLS certificate and private key for local HTTPS dev server.
/// Uses rcgen to create a certificate valid for localhost and the local IP.
fn generate_self_signed_cert(
    cert_path: &std::path::Path,
    key_path: &std::path::Path,
) -> anyhow::Result<()> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};

    let mut san_names = vec!["localhost".to_string()];
    if let Ok(ip) = local_ip_address::local_ip() {
        san_names.push(ip.to_string());
    }

    let mut params = CertificateParams::new(san_names.clone())?;

    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "PledgePack Dev Server");
    dn.push(DnType::OrganizationName, "PledgePack");
    params.distinguished_name = dn;

    let key_pair = KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;

    std::fs::write(cert_path, cert.pem())?;
    std::fs::write(key_path, key_pair.serialize_pem())?;

    Ok(())
}

#[cfg(test)]
mod css_module_dev_tests {
    /// `.btn` is scoped as a whole class name: `.btn-primary` keeps its
    /// own name (the dev server used a plain `replace`).
    #[test]
    fn dev_css_module_scopes_whole_class_names() {
        let map = vec![("btn".to_string(), "btn_h1".to_string())];
        let js = super::css_module_dev_js(".btn{a:1}.btn-primary{b:2}", &map, "/a.module.css");
        assert!(js.contains(r#".btn_h1{a:1}.btn-primary{b:2}"#), "{js}");
        assert!(js.contains(r#""btn": "btn_h1""#), "{js}");
    }

    /// The module uses `document` and `window` itself.
    #[test]
    fn a_class_may_have_the_name_of_anything() {
        let map: Vec<(String, String)> = ["window", "document", "class", "default", "a-b", "__css"]
            .iter()
            .map(|n| (n.to_string(), format!("_{n}_h")))
            .collect();
        let js = super::style_module("", Some(&map), "/a.module.css");
        assert!(
            pledgepack_core::bundle::chunk_syntax_errors(&js, "m.js").is_empty(),
            "{js}"
        );
        for name in ["window", "document", "class", "__css"] {
            assert!(js.contains(&format!(" as {name} }};")), "{js}");
            assert!(
                name == "__css" || !js.contains(&format!("const {name} ")),
                "{js}"
            );
        }
        assert!(!js.contains("as default"), "{js}");
    }
}

#[cfg(test)]
mod hot_update_plan_tests {
    use super::*;
    use pledgepack_js_plugin_host::HotUpdateResult;

    #[test]
    fn no_plugin_claim_means_default_update() {
        assert_eq!(plan_hot_update(None), HotUpdatePlan::Default);
    }

    #[test]
    fn empty_module_list_suppresses_the_update() {
        let r = HotUpdateResult { module_ids: vec![] };
        assert_eq!(plan_hot_update(Some(r)), HotUpdatePlan::Suppress);
    }

    #[test]
    fn explicit_module_list_replaces_the_default_set() {
        let r = HotUpdateResult {
            module_ids: vec!["src/a.ts".into(), "src/b.ts".into()],
        };
        assert_eq!(
            plan_hot_update(Some(r)),
            HotUpdatePlan::Modules(vec!["src/a.ts".into(), "src/b.ts".into()])
        );
    }
}

#[cfg(test)]
mod review_regression_tests {
    use super::*;
    use tower::ServiceExt;

    /// BUGS-2026-12-17 #15: `PLEDGE_DEV_MAX_CONNECTIONS=0` is documented as
    /// unlimited; `ConcurrencyLimitLayer::new(0)` made every request hang.
    #[tokio::test]
    async fn max_connections_zero_means_unlimited_not_zero() {
        assert_eq!(max_connections(None), 2048);
        assert_eq!(max_connections(Some("16")), 16);
        assert_eq!(max_connections(Some("junk")), 2048);
        let cap = max_connections(Some("0"));
        assert_eq!(cap, tokio::sync::Semaphore::MAX_PERMITS);
        let svc = tower::ServiceBuilder::new()
            .layer(tower::limit::ConcurrencyLimitLayer::new(cap))
            .service(tower::service_fn(|_: ()| async {
                Ok::<_, std::convert::Infallible>(7)
            }));
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), svc.oneshot(()))
            .await
            .expect("request must not hang with an unlimited cap");
        assert_eq!(out.unwrap(), 7);
    }

    /// BUGS-2026-12-17 #16/#17: with a `src/` dir but only a root
    /// `index.html`, `./src/main.tsx` must not become `/src/src/main.tsx`,
    /// and every route (`/`, deep links) gets that same document.
    #[test]
    fn root_index_fallback_is_not_rebased_and_is_shared_by_deep_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("index.html"),
            r#"<script type="module" src="./src/main.tsx"></script>"#,
        )
        .unwrap();
        let config = PledgeConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };
        let html = shell_document(&config, || "GENERATED".to_string());
        assert!(html.contains(r#"src="./src/main.tsx""#), "{html}");
        assert!(!html.contains("/src/src/"), "{html}");

        // A `src/index.html` is the base-dir document and is rebased.
        std::fs::write(
            dir.path().join("src/index.html"),
            r#"<script type="module" src="./main.tsx"></script>"#,
        )
        .unwrap();
        let html = shell_document(&config, || "GENERATED".to_string());
        assert!(html.contains(r#"src="/src/main.tsx""#), "{html}");

        // No document anywhere → the generated shell.
        let empty = tempfile::tempdir().unwrap();
        let config = PledgeConfig {
            root: empty.path().to_path_buf(),
            ..Default::default()
        };
        assert_eq!(
            shell_document(&config, || "GENERATED".to_string()),
            "GENERATED"
        );
    }

    /// BUGS-2026-12-17 #18: server dirs match on a `/` boundary.
    #[test]
    fn server_dir_match_respects_the_path_boundary() {
        let dirs = vec!["app/api".to_string(), "server".to_string()];
        assert!(is_server_file("app/api/route.ts", &dirs, &None));
        assert!(is_server_file("server/index.ts", &dirs, &None));
        assert!(!is_server_file("app/api-docs/page.tsx", &dirs, &None));
        assert!(!is_server_file("server.config.ts", &dirs, &None));
        assert!(is_server_file(
            "entry.ts",
            &dirs,
            &Some("entry.ts".to_string())
        ));
    }

    #[test]
    fn is_path_within_refuses_a_request_that_replaced_the_root() {
        let root = std::env::temp_dir().join("pledge-within-root");
        std::fs::create_dir_all(&root).unwrap();
        assert!(is_path_within(&root.join("src/app.ts"), &root));
        assert!(is_path_within(&root.join("src/../app.ts"), &root));
        assert!(!is_path_within(&root.join("../outside.ts"), &root));
        // `..` under directories that do not exist: the canonical fallback
        // dropped these and called the path contained.
        assert!(!is_path_within(
            &root.join("missing/../../outside.ts"),
            &root
        ));
        // An absolute request part replaces the root in `join`, which is
        // exactly the case under test.
        #[cfg(unix)]
        {
            #[allow(clippy::join_absolute_paths)]
            let absolute = root.join("/etc/passwd");
            assert!(!is_path_within(&absolute, &root));
        }
        // `GET /%5c%5chost%5cshare%5cx.js`: refused lexically, so the UNC
        // path is never canonicalized (which would contact `host`).
        // The absolute argument to `join` is the point of the test.
        #[cfg(windows)]
        #[allow(clippy::join_absolute_paths)]
        {
            assert!(!is_path_within(&root.join(r"\\host\share\x.js"), &root));
            assert!(!is_path_within(&root.join(r"C:\Windows\win.ini"), &root));
        }
    }

    #[test]
    fn constant_time_eq_matches_only_identical_slices() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn extract_imports_survives_multibyte_char_after_dynamic_import_paren() {
        // `search_from = after_pattern + 1` used to land mid-character.
        let imports = extract_imports("const m = await import(\u{e9}\u{e9}); import x from 'a';");
        assert!(imports.contains(&"a".to_string()));
    }

    #[test]
    fn rewrite_imports_points_aliases_at_the_files_they_stand_for() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for file in [
            "components/Button.tsx",
            "components/ui/index.ts",
            "lib/a.ts",
        ] {
            let file = root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "export {}").unwrap();
        }
        let alias = |from: &str, to: String| pledgepack_core::PathAlias {
            from: from.to_string(),
            to,
        };
        let absolute = root.join("components").to_string_lossy().into_owned();
        let aliases = vec![
            alias("@", "./".to_string()),
            alias("@/components", absolute),
            alias("~", "/lib".to_string()),
        ];
        let config = PledgeConfig {
            root: root.to_path_buf(),
            resolve_alias: aliases,
            ..Default::default()
        };
        let imports = imports::Imports::new(&config);
        let rewrite = |code: &str| imports.rewrite(code, &root.join("app/page.tsx")).code;
        for (from, to) in [
            ("@/components/Button", "/components/Button.tsx"),
            ("@/components/ui", "/components/ui/index.ts"),
            ("@/lib/a", "/lib/a.ts"),
            ("~/a", "/lib/a.ts"),
            // Packages whose name begins like an alias stay packages.
            ("@scope/pkg", "@scope/pkg"),
            ("~other", "~other"),
        ] {
            assert_eq!(
                rewrite(&format!("import {{ x }} from \"{from}\";")),
                format!("import {{ x }} from \"{to}\";")
            );
            assert_eq!(
                rewrite(&format!("import('{from}')")),
                format!("import('{to}')")
            );
        }
    }

    #[test]
    fn rewrite_imports_survives_multibyte_char_after_dynamic_import_paren() {
        let out = imports::Imports::new(&PledgeConfig::default())
            .rewrite(
                "import(\u{6a21}\u{5757}); foo('./bar');",
                std::path::Path::new("src/main.ts"),
            )
            .code;
        // The unrelated string literal must not be treated as the import's
        // specifier.
        assert!(out.contains("foo('./bar')"), "got: {out}");
    }

    #[test]
    fn a_component_file_that_stops_parsing_refreshes_instead_of_reloading() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, src: &str| std::fs::write(dir.path().join(name), src).unwrap();
        write(
            "Counter.tsx",
            "export function Counter() { return <b>1</b>; }\n",
        );
        write(
            "Broken.tsx",
            "export function Counter() { return (\n<div>>>; }\n",
        );
        write("util.tsx", "export const n = 1;\n");
        write("style.css", "a{}\n");
        let kind = |m: &str, fr: bool| contract_update_kind(dir.path(), m, fr);
        assert_eq!(kind("Counter.tsx", true), "refresh");
        assert_eq!(kind("Broken.tsx", true), "refresh");
        assert_eq!(kind("util.tsx", true), "reload");
        assert_eq!(kind("Broken.tsx", false), "reload");
        assert_eq!(kind("style.css", true), "css");
    }

    #[test]
    fn transform_error_module_escapes_quotes_and_newlines() {
        let js = transform_error_module("src/a'b.ts", "it's \"bad\"\n');alert(1);//");
        // banner line + console.error + throw = exactly 3 lines: the newline
        // in the message must be escaped, not emitted raw.
        assert_eq!(js.lines().count(), 3, "got: {js}");
        assert!(js.contains("\n"));
        let quoted = serde_json::to_string(
            "it's \"bad\"
');alert(1);//",
        )
        .unwrap();
        assert!(js.contains(&quoted), "message not JSON-encoded in: {js}");
    }

    #[test]
    fn fs_path_from_request_keeps_windows_drive_paths() {
        assert_eq!(
            fs_path_from_request("C:/proj/src/a.js"),
            std::path::PathBuf::from("C:/proj/src/a.js")
        );
        assert_eq!(
            fs_path_from_request("home/u/a.js"),
            std::path::PathBuf::from("/home/u/a.js")
        );
    }

    #[test]
    fn proxy_upstream_url_forwards_query_and_honours_rewrite() {
        assert_eq!(
            proxy_upstream_url("http://b:1/", "/api", false, "/api/users", Some("id=1&x=2"))
                .as_deref(),
            Some("http://b:1/api/users?id=1&x=2")
        );
        assert_eq!(
            proxy_upstream_url("http://b:1", "/api", true, "/api/users", None).as_deref(),
            Some("http://b:1/users")
        );
        // The dev-server access token must never reach the upstream, and a
        // `..` remainder must not escape the proxy prefix.
        assert_eq!(
            proxy_upstream_url("http://b:1", "/api", true, "/api/u", Some("token=abc&id=1"))
                .as_deref(),
            Some("http://b:1/u?id=1")
        );
        assert!(proxy_upstream_url("http://b:1", "/api", true, "/api/../x", None).is_none());
        assert!(proxy_upstream_url("http://b:1", "/api", true, "/api/%2e%2e/x", None).is_none());
        assert_eq!(normalize_proxy_prefix("api/"), Some("/api".to_string()));
        assert_eq!(normalize_proxy_prefix("/"), None);
    }

    #[tokio::test]
    async fn proxy_routes_build_and_forward_query_headers_and_cookies() {
        ensure_crypto_provider();
        // Backend echoing what it received, and setting two cookies.
        let backend = Router::new().route(
            "/api/echo",
            axum::routing::post(
                |headers: HeaderMap, uri: axum::http::Uri, body: String| async move {
                    let mut resp = Response::new(axum::body::Body::from(format!(
                        "{}|{}|{}|{}",
                        uri.query().unwrap_or(""),
                        headers
                            .get("x-custom")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or(""),
                        headers
                            .get("x-added")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or(""),
                        body
                    )));
                    resp.headers_mut()
                        .append(header::SET_COOKIE, HeaderValue::from_static("a=1"));
                    resp.headers_mut()
                        .append(header::SET_COOKIE, HeaderValue::from_static("b=2"));
                    resp
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, backend).await.ok();
        });

        let cfg = pledgepack_core::config::ProxyConfig {
            path: "/api".into(),
            target: format!("http://{addr}"),
            rewrite: false,
            headers: [("x-added".to_string(), "yes".to_string())].into(),
            ws: true,
        };
        // Panicked at construction with axum 0.8 (`/*rest` syntax, and a
        // second handler on the same path when `ws` was set).
        let app = add_proxy_routes(Router::new(), &[cfg]);

        let resp = app
            .oneshot(
                axum::http::Request::post("/api/echo?id=7")
                    .header("x-custom", "hello")
                    .body(axum::body::Body::from("payload"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get_all(header::SET_COOKIE).iter().count(), 2);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(&body[..], b"id=7|hello|yes|payload");
    }
}

#[cfg(test)]
mod bind_and_banner_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    fn sa(ip: IpAddr, port: u16) -> SocketAddr {
        SocketAddr::new(ip, port)
    }

    #[test]
    fn network_line_only_for_non_loopback_binds() {
        let lan: Option<IpAddr> = Some("192.168.1.28".parse().unwrap());
        // localhost => 127.0.0.1 + ::1: nothing listens on the LAN address.
        let loop_both = [
            sa(Ipv4Addr::LOCALHOST.into(), 3000),
            sa(Ipv6Addr::LOCALHOST.into(), 3000),
        ];
        assert!(network_urls("http", &loop_both, lan).is_empty());
        // 0.0.0.0 => the LAN address is reachable.
        let any = [sa(Ipv4Addr::UNSPECIFIED.into(), 3000)];
        assert_eq!(
            network_urls("http", &any, lan),
            vec!["http://192.168.1.28:3000".to_string()]
        );
        // ...unless no LAN IP is known.
        assert!(network_urls("http", &any, None).is_empty());
        // A specific LAN bind advertises exactly that address.
        let one = [sa("10.0.0.5".parse().unwrap(), 8080)];
        assert_eq!(
            network_urls("https", &one, lan),
            vec!["https://10.0.0.5:8080".to_string()]
        );
    }

    #[test]
    fn urls_bracket_ipv6() {
        assert_eq!(
            url_for("http", Ipv6Addr::LOCALHOST.into(), 3000),
            "http://[::1]:3000"
        );
    }

    #[tokio::test]
    async fn localhost_binds_v4_and_v6_on_the_same_port() {
        let ls = bind_listeners("localhost", 0).await.unwrap();
        let addrs: Vec<SocketAddr> = ls.iter().map(|l| l.local_addr().unwrap()).collect();
        assert!(
            addrs
                .iter()
                .any(|a| a.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
        if std::net::TcpListener::bind("[::1]:0").is_ok() && addrs.len() > 1 {
            assert_eq!(addrs[0].port(), addrs[1].port());
            assert!(addrs[1].ip().is_loopback() && addrs[1].is_ipv6());
        }
    }

    #[tokio::test]
    async fn explicit_host_binds_only_that_address() {
        let ls = bind_listeners("127.0.0.1", 0).await.unwrap();
        assert_eq!(ls.len(), 1);
        let ls = bind_listeners("[::1]", 0).await;
        if let Ok(ls) = ls {
            assert_eq!(ls.len(), 1);
        }
    }

    #[test]
    fn module_requests_are_recognised() {
        let mut h = HeaderMap::new();
        assert!(!wants_module(None, &h));
        assert!(!wants_module(Some("t=1"), &h));
        assert!(wants_module(Some("import"), &h));
        assert!(wants_module(Some("t=1&import"), &h));
        h.insert("sec-fetch-dest", HeaderValue::from_static("script"));
        assert!(wants_module(None, &h));
        h.insert("sec-fetch-dest", HeaderValue::from_static("empty"));
        assert!(!wants_module(None, &h));
    }

    #[test]
    fn json_specifiers_are_marked_as_module_imports() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["data.json", "a.ts", "b.tsx", "m.ts"] {
            std::fs::write(dir.path().join(file), "1").unwrap();
        }
        let imports = imports::Imports::new(&PledgeConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        });
        let rewrite = |spec: &str| {
            imports
                .rewrite(&format!("import '{spec}'"), &dir.path().join("m.ts"))
                .code
        };
        assert_eq!(rewrite("./data.json"), "import './data.json?import'");
        assert_eq!(rewrite("./a.ts"), "import './a.ts'");
        assert_eq!(rewrite("./b"), "import './b.tsx'");
    }
}

#[cfg(test)]
mod hmr_client_tests {
    use super::*;

    #[test]
    fn hmr_client_is_a_single_balanced_script_tag() {
        // The client used to live as three diverging inline copies. It now
        // comes from `hmr_client.html` — pin the essential surface so a future
        // edit can't silently drop a capability (framework HMR, CSS updates,
        // the error overlay, WS reconnect).
        assert_eq!(HMR_CLIENT_TAG.matches("<script").count(), 1);
        assert_eq!(HMR_CLIENT_TAG.matches("</script>").count(), 1);
        for marker in [
            "__pledge_connect_ws",
            "__pledge_hmr_modules",
            "__pledge_vue_components",
            "__pledge_svelte_components",
            "__pledge_fast_refresh",
            "__pledge_hot_accept_callbacks",
            "pledge:hmr-success",
            "showPledgeError",
            "updatePledgeCSS",
            "unhandledrejection",
            ".vue",
            ".svelte",
        ] {
            assert!(HMR_CLIENT_JS.contains(marker), "missing {marker}");
        }
    }

    /// ROADMAP goal 36 / CONTRACT §6: the HMR client is external (no
    /// inline script in served HTML) and never assigns raw strings to DOM
    /// sinks — script URLs go through the `pledge#hmr` Trusted Types policy.
    #[test]
    fn hmr_client_is_external_and_trusted_types_safe() {
        assert!(HMR_CLIENT_TAG.contains("src=\"/__pledge_hmr_client.js\""));
        assert!(
            !HMR_CLIENT_TAG.contains("<script>"),
            "no inline script body"
        );
        let code: String = HMR_CLIENT_JS
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for sink in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "onclick=",
            "eval(",
            "new Function",
        ] {
            assert!(!code.contains(sink), "HMR client uses raw sink {sink}");
        }
        assert!(code.contains("createPolicy('pledge#hmr'"));
        for line in code.lines().filter(|l| l.contains(".src =")) {
            assert!(
                line.contains("__pledge_script_url("),
                "raw script URL: {line}"
            );
        }
    }

    #[test]
    fn inject_hmr_client_places_script_before_body_close_once() {
        let mut html = "<html><body><div>app</div></body></html>".to_string();
        inject_hmr_client(&mut html);
        let script_at = html.find("<script").unwrap();
        let body_close = html.find("</body>").unwrap();
        assert!(script_at < body_close);
        assert_eq!(html.matches("</body>").count(), 1);
    }

    #[test]
    fn inject_hmr_client_appends_when_no_body_tag() {
        let mut html = "<html><div>app</div></html>".to_string();
        inject_hmr_client(&mut html);
        assert!(html.contains(HMR_CLIENT_TAG));
        assert!(html.trim_end().ends_with("</body>\n</html>"), "{html}");
    }

    // ── Goal 21: create_app guard-stack parity ────────────────────────

    #[tokio::test]
    async fn create_app_applies_guard_headers_and_token_gate() {
        use tower::ServiceExt;
        let root = std::env::temp_dir().join("pledge-devapp-parity");
        std::fs::create_dir_all(&root).unwrap();
        let config = PledgeConfig {
            root,
            dev_server: pledgepack_core::config::DevServerConfig {
                access_token: Some("secret-token".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        let app = create_app(config);

        // No token → the same 401 the serve() path returns.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/@fs/src/main.tsx")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Correct token via header → passes the gate; guard headers present.
        let resp = app
            .oneshot(
                axum::http::Request::get("/")
                    .header("x-pledge-token", "secret-token")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let h = resp.headers();
        assert_eq!(h.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(h.get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
        assert!(h.contains_key(header::CONTENT_SECURITY_POLICY));
        assert!(h.contains_key("x-pledgepack-schema-version"));
        assert_eq!(
            h.get("referrer-policy").unwrap(),
            "strict-origin-when-cross-origin"
        );
    }

    #[tokio::test]
    async fn multi_entry_route_serves_its_html() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("index.html"),
            "<html><body>main</body></html>",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("admin.html"),
            "<html><body>ADMIN-ENTRY</body></html>",
        )
        .unwrap();
        let config = PledgeConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };
        let resp = create_app(config)
            .oneshot(
                axum::http::Request::get("/admin")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("ADMIN-ENTRY"), "{body}");
    }

    #[test]
    fn large_hmr_updates_go_out_as_text_frames() {
        let json = format!(
            "{{\"type\":\"update\",\"code\":\"{}\"}}",
            "x".repeat(10_000)
        );
        match hmr_wire_message(json.clone()) {
            Message::Text(t) => assert_eq!(t.as_str(), json),
            other => panic!("expected a Text frame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn create_app_csp_report_endpoint_accepts_and_caps() {
        use tower::ServiceExt;
        let root = std::env::temp_dir().join("pledge-devapp-csp");
        std::fs::create_dir_all(&root).unwrap();
        let config = PledgeConfig {
            root,
            ..Default::default()
        };
        let app = create_app(config);

        let resp = app
            .oneshot(
                axum::http::Request::post("/__pledge_csp_report")
                    .header("content-type", "application/csp-report")
                    .body(axum::body::Body::from(
                        r#"{"csp-report":{"blocked-uri":"eval"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }
}

/// SECURITY-100 section C: named regression tests for goals 22/27/29.
/// (21, 23–26, 28, 30 are covered by `create_app_*`, `adversarial_corpus_*`,
/// the e2e suites and `fs_guard` tests; 25's caps live on the WS upgrade.)
#[cfg(test)]
mod security_100_c_tests {
    use super::*;

    // ── Goal 29: credentials must never reach access logs ─────────────
    #[test]
    fn sanitize_uri_for_log_strips_credential_params() {
        let uri: axum::http::Uri =
            "/api/x?token=abc123&id=1&signature=deadbeef&auth=bearer+y&page=2"
                .parse()
                .unwrap();
        let out = sanitize_uri_for_log(&uri);
        assert!(!out.contains("abc123"), "token leaked: {out}");
        assert!(!out.contains("deadbeef"), "signature leaked: {out}");
        assert!(!out.contains("bearer"), "auth value leaked: {out}");
        assert!(out.contains("token=<redacted>"));
        assert!(
            out.contains("id=1") && out.contains("page=2"),
            "safe params kept: {out}"
        );
        // No query at all → plain path.
        let uri: axum::http::Uri = "/a/b.js".parse().unwrap();
        assert_eq!(sanitize_uri_for_log(&uri), "/a/b.js");
    }

    // ── Goal 27: proxy upstream allowlist ──────────────────────────────
    #[test]
    fn proxy_upstream_allowlist_accepts_http_https_on_sane_ports() {
        for t in [
            "http://localhost:8080",
            "https://api.internal:443",
            "http://127.0.0.1",
            "http://backend:3000/api",
            "https://edge.example.com:8443",
        ] {
            assert!(upstream_target_allowed(t).is_ok(), "{t} wrongly refused");
        }
    }

    #[test]
    fn proxy_upstream_allowlist_refuses_ssrf_pivots() {
        for t in [
            "file:///etc/passwd",
            "gopher://internal:70/x",
            "ftp://internal/x",
            "ws://localhost:9000", // configure http(s); ws is derived internally
            "http://internal:22",
            "http://internal:25",
            "https://ldap.internal:389",
            "not a url",
        ] {
            assert!(upstream_target_allowed(t).is_err(), "{t} wrongly allowed");
        }
    }

    #[tokio::test]
    async fn disallowed_proxy_targets_register_no_route() {
        use tower::ServiceExt;
        let cfg = pledgepack_core::config::ProxyConfig {
            path: "/api".into(),
            target: "gopher://internal:70".into(),
            rewrite: false,
            headers: Default::default(),
            ws: false,
        };
        let app = add_proxy_routes(Router::new(), &[cfg]);
        // A refused target registers nothing — the request falls through to
        // 404 rather than being proxied to a banned scheme.
        let resp = app
            .oneshot(
                axum::http::Request::get("/api/x")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // ── Goal 24: stalled request heads are dropped ─────────────────────
    #[tokio::test]
    async fn header_read_timeout_closes_stalled_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        unsafe { std::env::set_var("PLEDGE_DEV_HEADER_READ_TIMEOUT_SECS", "1") };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let app = Router::new().route("/", get(|| async { "ok" }));
        tokio::spawn(serve_conns(listener, |s| async move { Some(s) }, app, rx));

        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").await.unwrap();
        let mut buf = [0u8; 64];
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), c.read(&mut buf)).await;
        match res {
            Ok(Ok(0)) | Ok(Err(_)) => {}
            Ok(Ok(n)) => panic!("stalled request was served {n} bytes"),
            Err(_) => panic!("stalled connection not dropped within 10s"),
        }
        let _ = tx.send(true);
    }

    // ── Goal 19: token rotation invalidates the old credential ────────
    #[test]
    fn dev_tokens_set_by_hand_must_be_long_and_url_safe() {
        assert!(is_acceptable_dev_token("rotated-token-0123456789"));
        assert!(!is_acceptable_dev_token("short"));
        assert!(!is_acceptable_dev_token("has spaces in the token ok"));
        assert!(!is_acceptable_dev_token("semi;colon-token-0123456789"));
        assert!(!is_acceptable_dev_token(&"a".repeat(129)));
    }

    #[tokio::test]
    async fn token_rotation_replaces_the_accepted_credential() {
        use tower::ServiceExt;
        let root = std::env::temp_dir().join("pledge-devapp-rotate");
        std::fs::create_dir_all(&root).unwrap();
        let config = PledgeConfig {
            root,
            dev_server: pledgepack_core::config::DevServerConfig {
                access_token: Some("old-token".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let app = create_app(config);

        // Rotation without the current token is refused — the endpoint
        // sits behind the same gate, so an unauthenticated caller can't
        // DoS the credential.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::post("/__pledge_token_rotate")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // The token holder rotates to a new credential.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::post("/__pledge_token_rotate")
                    .header("x-pledge-token", "old-token")
                    .body(axum::body::Body::from("rotated-token-0123456789"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // The leaked credential is dead.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/")
                    .header("x-pledge-token", "old-token")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // The replacement passes the same gate.
        let resp = app
            .oneshot(
                axum::http::Request::get("/")
                    .header("x-pledge-token", "rotated-token-0123456789")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // ── Goal 22: unix socket owner-only + peer uid check ───────────────
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_is_owner_only_and_peer_checked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dev.sock");
        let listener = bind_unix_listener(path.to_str().unwrap()).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "socket must be owner-only, got {mode:o}");

        // Our own uid connects and passes the peer check.
        let client = tokio::net::UnixStream::connect(&path).await.unwrap();
        let (peer, _) = listener.accept().await.unwrap();
        assert!(peer_uid_matches(&peer));
        drop(client);

        // A stale socket from a previous run is replaced, not a bind error
        // (dropping the listener leaves its socket file behind).
        drop(listener);
        assert!(path.exists());
        let listener = bind_unix_listener(path.to_str().unwrap()).unwrap();
        drop(listener);

        // Anything else at that path is refused and left untouched.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"mine").unwrap();
        let err = bind_unix_listener(path.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("not a socket"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"mine");
    }
}

#[cfg(test)]
mod cookie_hardening_tests {
    use super::*;

    /// SECURITY-100 #30: over TLS only the `__Host-` cookie is honoured; a
    /// plain-name cookie (settable from a subdomain) is ignored. Plain HTTP
    /// loopback accepts both.
    #[test]
    fn tls_honours_only_host_prefixed_token_cookie() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, "pledge_token=plain".parse().unwrap());
        assert_eq!(token_from_cookie(&h, true), None);
        assert_eq!(token_from_cookie(&h, false).as_deref(), Some("plain"));
        h.insert(
            header::COOKIE,
            "pledge_token=plain; __Host-pledge_token=hosted"
                .parse()
                .unwrap(),
        );
        assert_eq!(token_from_cookie(&h, true).as_deref(), Some("hosted"));
    }
}

#[cfg(test)]
mod bug_audit_security_tests {
    use super::*;

    /// BUGS-2026-12-17 pledgepack #1: the watcher must not attach the
    /// contents of a deny-listed file to an HMR update.
    #[test]
    fn hmr_never_reads_deny_listed_changed_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("secrets.json"), "{\"k\":\"v\"}").unwrap();
        std::fs::write(root.join("app.js"), "export {}").unwrap();
        let secret = root.join("secrets.json");
        assert_eq!(
            hmr_content_path(root, "secrets.json", "secrets.json", &secret),
            None
        );
        let app = root.join("app.js");
        assert!(hmr_content_path(root, "app.js", "app.js", &app).is_some());
        // Plugin-returned ids are guarded the same way.
        assert_eq!(
            hmr_content_path(root, "/secrets.json", "app.js", &app),
            None
        );
    }

    /// #2: both token cookies are stripped before proxying.
    #[test]
    fn proxy_strips_host_prefixed_token_cookie() {
        assert_eq!(
            strip_access_token_cookies("a=1; __Host-pledge_token=t; pledge_token=u; b=2")
                .as_deref(),
            Some("a=1; b=2")
        );
        assert_eq!(strip_access_token_cookies("__Host-pledge_token=t"), None);
    }

    /// #6: `..` (encoded or not) cannot slip past the goal-141 prefix checks.
    #[test]
    fn node_modules_request_rejects_dot_dot() {
        assert_eq!(
            normalize_node_modules_request("node_modules/.pledge-deps/%2e%2e/pkg/x.js"),
            None
        );
        assert_eq!(
            normalize_node_modules_request("src/%2E%2E/node_modules/pkg/x.js"),
            None
        );
        assert_eq!(
            normalize_node_modules_request("src/../node_modules/pkg/x.js"),
            None
        );
        assert_eq!(
            normalize_node_modules_request("./node_modules//pkg/x.js?v=1").as_deref(),
            Some("node_modules/pkg/x.js")
        );
    }
}

#[cfg(test)]
mod import_map_props {
    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]
        /// Mirrors fuzz/fuzz_targets/import_map.rs: hostile package names and
        /// package.json fields never break out of the `<script type=importmap>`
        /// and the map stays valid JSON.
        #[test]
        fn import_map_is_json_without_raw_angle_brackets(
            name in "[a-z][a-z0-9<>\"'`-]{0,12}",
            field in "(</script>|<|\"|\\\\|\\.|/|[a-z]){0,20}"
        ) {
            let dir = tempfile::tempdir().unwrap();
            let pkg = dir.path().join("node_modules").join(&name);
            if std::fs::create_dir_all(&pkg).is_ok() {
                let pj = serde_json::json!({
                    "name": name, "version": "1.0.0", "module": field,
                    "exports": { ".": { "import": field } }
                });
                std::fs::write(pkg.join("package.json"), pj.to_string()).unwrap();
                let map = crate::fuzzing::import_map(dir.path());
                proptest::prop_assert!(!map.contains('<'), "{map}");
                proptest::prop_assert!(serde_json::from_str::<serde_json::Value>(&map).is_ok(), "{map}");
            }
        }
    }
}

/// `GET /__pledge_dev_cache`: persistent transform cache counters (goal 136).
async fn dev_cache_stats_handler(State(state): State<Arc<DevServerState>>) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        state.dev_cache.stats_json(),
    )
        .into_response()
}

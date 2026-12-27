// Pledge CLI — the entry point
//
// Usage:
//   pledgepack dev          Start dev server with HMR
//   pledgepack build        Production build
//   pledgepack serve        Preview production build
//   pledgepack cache clear  Clear the filesystem cache
//   pledgepack bench        Run benchmarks

// Global allocator — mimalloc by default for better multi-threaded performance.
// Use `--features jemalloc` for heap profiling and leak detection.
// Note: jemalloc is only available on non-Windows platforms.
#[cfg(not(all(feature = "jemalloc", not(target_os = "windows"))))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use clap::{Parser, Subcommand};
use pledgepack_core::compression;
use pledgepack_core::config::BuildMode;
use pledgepack_core::config::Framework;
use pledgepack_core::config_validate;
use pledgepack_core::detect;
use pledgepack_core::doctor;
use pledgepack_core::edge;
use pledgepack_core::env::EnvVars;
use pledgepack_core::html;
use pledgepack_core::migrate;
use pledgepack_core::{BuildEngine, PledgeConfig};
#[cfg(not(feature = "js-plugins"))]
use pledgepack_dev_server::js_plugins_off::JsPluginHost;
#[cfg(feature = "js-plugins")]
use pledgepack_js_plugin_host::JsPluginHost;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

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

mod contract;
mod contract_v3;
mod crash;
mod env_cmds;
mod json_out;
mod redact;
mod watch;

/// The `tsconfig.json` `pledgepack init` writes into a TypeScript project
/// that has none; only the JSX settings differ per framework.
fn template_tsconfig(template: &str) -> serde_json::Value {
    let mut opts = serde_json::json!({
        "target": "ES2022",
        "useDefineForClassFields": true,
        "lib": ["ES2022", "DOM", "DOM.Iterable"],
        "module": "ESNext",
        "moduleResolution": "bundler",
        "strict": true,
        "noEmit": true,
        "isolatedModules": true,
        "esModuleInterop": true,
        "resolveJsonModule": true,
        "skipLibCheck": true
    });
    let map = opts.as_object_mut().expect("object literal");
    match template {
        "vanilla" => {
            map.insert("jsx".into(), "preserve".into());
        }
        // pledge / react (React runtime) and anything unknown.
        _ => {
            map.insert("jsx".into(), "react-jsx".into());
        }
    }
    serde_json::json!({
        "compilerOptions": opts,
        "include": ["src", "app", "pledge-env.d.ts"]
    })
}

/// Write `tsconfig.json` into a project unless one exists.
fn ensure_tsconfig(project_dir: &std::path::Path, template: &str) -> Result<()> {
    let path = project_dir.join("tsconfig.json");
    if !path.exists() {
        std::fs::write(
            path,
            serde_json::to_string_pretty(&template_tsconfig(template))?
                + "
",
        )?;
    }
    Ok(())
}

#[derive(Parser)]
#[command(
    // Display name: users invoke this through the `pledgepack` npm bin.
    // The binary file itself stays `pledge`/`pledge.exe`; without `bin_name`
    // clap would print `pledge.exe` in usage strings.
    name = "pledgepack",
    bin_name = "pledgepack",
    version,
    about = "The Rust+Zig build engine of PledgeStack: incremental builds, signed plugins, and policy-checked output"
)]
struct Cli {
    /// Project root directory (default: current directory)
    #[arg(long, global = true)]
    root: Option<Utf8PathBuf>,

    /// Config file path (default: auto-detect pledge.json)
    #[arg(long, global = true)]
    config: Option<Utf8PathBuf>,

    /// Treat config-file problems (unknown / misspelled keys) as errors
    #[arg(long, global = true)]
    strict: bool,

    /// Framework adapter to run. Without it (and without --policy)
    /// pledgepack is a plain bundler: no sitemap, no route manifest
    #[arg(long, global = true, value_enum)]
    framework: Option<contract::FrameworkFlag>,

    /// PledgeStack build policy (`.pledge/build-policy.json`). Enables the
    /// capability, secret, boundary, budget and CSP checks; violations exit
    /// with code 3 and are written to `.pledge/build-diagnostics.json`
    #[arg(long, global = true)]
    policy: Option<PathBuf>,

    /// Print one JSON document on stdout (schemas in docs/cli-json/);
    /// everything printed for people goes to stderr instead
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the dev server with HMR
    Dev {
        /// Port to serve on
        #[arg(short, long)]
        port: Option<u16>,

        /// Host to bind to
        #[arg(long)]
        host: Option<String>,

        /// Open browser on start
        #[arg(long)]
        open: bool,

        /// Enable HTTPS dev server (auto-generates self-signed certs if not provided)
        #[arg(long)]
        https: bool,

        /// Read the dev access token from this file instead of the CLI/env —
        /// keeps it out of shell history (0600 recommended)
        #[arg(long)]
        token_file: Option<String>,

        /// Unix socket path to listen on (Unix only, overrides --port/--host)
        #[arg(long)]
        socket: Option<String>,
    },

    /// Create a production build
    Build {
        /// Output directory
        #[arg(short, long)]
        out_dir: Option<Utf8PathBuf>,

        /// Disable source maps
        #[arg(long)]
        no_sourcemap: bool,

        /// Enable build profiling (timing per phase). `--profile=<file>`
        /// also writes a Chrome trace (chrome://tracing, Perfetto) of every
        /// build phase to that file
        #[arg(long, num_args = 0..=1, require_equals = true, value_name = "FILE")]
        profile: Option<Option<PathBuf>>,

        /// Watch mode — rebuild on file change
        #[arg(long)]
        watch: bool,

        /// Verify build output integrity after emit
        #[arg(long)]
        verify: bool,

        /// Run TypeScript type checking during build (#71)
        #[arg(long)]
        type_check: bool,

        /// Check bundle size budgets and exit non-zero on violations (#102)
        #[arg(long)]
        check_budgets: bool,

        /// Environment-specific build (#117)
        /// Loads .env.{env} and sets process.env.NODE_ENV accordingly
        #[arg(long)]
        env: Option<String>,

        /// Make no network request: the remote cache and webhooks are off
        /// (also `build.offline` or `PLEDGE_OFFLINE=1`)
        #[arg(long)]
        offline: bool,

        /// Build even when nothing changed since the last build
        #[arg(long)]
        force: bool,
    },

    /// Preview a production build with compression
    Preview {
        /// Port to serve on
        #[arg(short, long)]
        port: Option<u16>,

        /// Host to bind to
        #[arg(long)]
        host: Option<String>,

        /// Output directory to serve (overrides config.out_dir)
        #[arg(long)]
        out_dir: Option<PathBuf>,
    },

    /// Serve a production build (alias for preview)
    Serve {
        /// Port to serve on
        #[arg(short, long)]
        port: Option<u16>,

        /// Host to bind to
        #[arg(long)]
        host: Option<String>,

        /// Output directory to serve (overrides config.out_dir)
        #[arg(long)]
        out_dir: Option<PathBuf>,
    },

    /// Add Pledgepack to an existing project (migrates config from Vite/webpack/CRA)
    Init {
        /// Force overwrite existing pledge.config.ts
        #[arg(long)]
        force: bool,

        /// Skip framework detection, use this framework (react, vue,
        /// svelte, …). Not `--framework`: that global flag picks the build
        /// adapter, and sharing its name panicked in clap (goal 166 fuzz).
        #[arg(long = "use-framework", value_name = "FRAMEWORK")]
        use_framework: Option<String>,
    },

    /// Diagnose build issues, config problems, and performance bottlenecks
    Doctor,

    /// Migrate config from Vite/webpack/CRA/Next.js to pledge.config.ts
    Migrate {
        /// Dry run — show what would be migrated without writing files
        #[arg(long)]
        dry_run: bool,
    },

    /// Validate config and show field suggestions
    Config,

    /// Analyze bundle size with interactive treemap
    Analyze {
        /// Port to serve the analysis on
        #[arg(short, long)]
        port: Option<u16>,

        /// Generate interactive dependency graph instead of treemap (#104)
        #[arg(long)]
        graph: bool,

        /// Report on a CONTRACT-V3 build instead of rebuilding: read this
        /// manifest v3 (`.pledge/__pledge_ps_manifest.json`) and its chunks
        #[arg(long)]
        manifest: Option<PathBuf>,

        /// Write the report (HTML) here instead of serving it
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Run tests (Vitest-compatible API)
    Test {
        /// Test file pattern (glob)
        #[arg(short, long)]
        pattern: Option<String>,

        /// Watch mode
        #[arg(short, long)]
        watch: bool,

        /// UI mode (browser)
        #[arg(long)]
        ui: bool,

        /// Visual regression testing — screenshot comparison (#75)
        #[arg(long)]
        visual: bool,

        /// Update visual baselines instead of comparing
        #[arg(long)]
        update_baselines: bool,
    },

    /// Manage the cache
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },

    /// Run benchmarks
    Bench {
        /// Compare against a baseline ref (git commit hash or name) (#103)
        #[arg(long)]
        baseline: Option<String>,

        /// Regression threshold percentage (default: 10.0) (#103)
        #[arg(long)]
        threshold: Option<f64>,
    },

    /// Generate TypeScript declarations for env variables
    GenerateEnvTypes,

    /// Generate shell completion scripts (`pledgepack completions bash`)
    Completions {
        /// Shell to generate completions for (bash, zsh, fish, powershell, elvish)
        #[arg(value_name = "SHELL", conflicts_with = "shell")]
        shell_arg: Option<String>,

        /// Shell to generate completions for (same as the positional argument)
        #[arg(short, long)]
        shell: Option<String>,
    },

    /// Generate man pages for package managers (Homebrew, Scoop, etc.)
    Manpages {
        /// Output directory for man page files
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Generate JSON Schema for pledge.config.ts / pledge.json
    /// Useful for IDE autocompletion and config validation
    Schema {
        /// Output file path (default: stdout)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Open the PledgePack Playground — interactive transform REPL (#66)
    Playground {
        /// Port to serve the playground on
        #[arg(short, long)]
        port: Option<u16>,
    },

    /// Manage PledgePack plugins — search, install, list, docs (#67, #68, #69)
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },

    /// Analyze why a module is included in the bundle (#82)
    Why {
        /// Module name or path to trace
        module: String,
    },

    /// Clean build artifacts and caches
    Clean {
        /// Also remove node_modules/.cache
        #[arg(long)]
        deep: bool,
    },

    /// Self-update PledgePack to the latest (or a specific) version
    Update {
        /// Version to update to (default: latest)
        #[arg(long)]
        version: Option<String>,
    },

    /// Explain why a module is in its client chunk: the chunk, and the
    /// import chain from every entry point that loads it (needs --policy
    /// with a schema_version 2 build policy)
    Explain {
        /// Module path, relative to the project root
        module: PathBuf,
    },

    /// Verify a build output directory against its signed .pledge-manifest.json
    /// (SECURITY-100 goal 10) — recomputes sha256 for every file and checks
    /// the Ed25519 signature against PLEDGE_DIST_TRUSTED_KEYS
    VerifyDist {
        /// Output directory containing .pledge-manifest.json (default: the
        /// configured output directory)
        dir: Option<std::path::PathBuf>,

        /// Compare against a second build tree instead: exit 0 when both
        /// are byte-identical, else 1 listing the differing files
        /// (reproducible-build check, CONTRACT §7)
        #[arg(long)]
        against: Option<std::path::PathBuf>,
    },

    /// Environment surface audit and .env tooling (SECURITY-100 goals 11, 13, 14)
    Env {
        #[command(subcommand)]
        action: EnvAction,
    },

    /// Git hook management — install a pre-commit secret scanner (goal 12)
    Hooks {
        #[command(subcommand)]
        action: HooksAction,
    },
}

#[derive(Subcommand)]
enum EnvAction {
    /// Report which env vars will be inlined into the client bundle and run
    /// .env hygiene checks (world-readable, git-tracked, gitignore coverage)
    Audit,
    /// Emit .env.example with values stripped (safe to commit)
    Example,
}

#[derive(Subcommand)]
enum HooksAction {
    /// Install a pre-commit hook scanning staged diffs for secrets
    Install,
    /// Scan staged changes (invoked by the installed hook)
    Run,
}

#[derive(Subcommand)]
enum PluginAction {
    /// Search the npm registry for PledgePack plugins
    Search {
        /// Search query (optional)
        query: Option<String>,
    },

    /// Install a plugin from npm
    Install {
        /// Plugin package name
        name: String,

        /// Install as dev dependency
        #[arg(long)]
        dev: bool,
    },

    /// List installed PledgePack plugins
    List,

    /// Pin the configured plugins by hash in pledge-plugins.lock; builds
    /// then refuse a plugin that changed or is not listed
    Lock,

    /// Scaffold a new plugin project (#68)
    Create {
        /// Plugin name
        name: String,

        /// Plugin description
        #[arg(long)]
        description: Option<String>,

        /// Author name
        #[arg(long)]
        author: Option<String>,
    },

    /// Generate API docs from a plugin source file (#69)
    Docs {
        /// Path to the plugin source file (index.js or index.ts)
        file: PathBuf,

        /// Output file path (default: stdout)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Sign a plugin file — writes a `<file>.sig.json` trust sidecar that
    /// plugin hosts verify at load time (see `plugin_security` config)
    Sign {
        /// Path to the plugin file to sign
        file: PathBuf,

        /// Signer identity (e.g. "@myorg" or "github:username")
        #[arg(long)]
        identity: String,

        /// Ed25519 secret key (64 hex chars). Defaults to the
        /// PLEDGEPACK_PLUGIN_SIGNING_KEY environment variable, then the
        /// signing keyring (~/.pledge/keys) when exactly one key is saved.
        #[arg(long)]
        secret_key: Option<String>,

        /// Signing keyring key name to use (from `keygen --save <name>`)
        #[arg(long)]
        key: Option<String>,

        /// Capability to declare in the sidecar (repeatable), e.g.
        /// --capability fs:read --capability network
        #[arg(long = "capability")]
        capabilities: Vec<String>,

        /// Directory a WASM plugin may read as a WASI preopen, relative to
        /// the plugin file's directory (repeatable). Requires
        /// --capability fs:read or fs:write.
        #[arg(long = "wasi-preopen")]
        wasi_preopens: Vec<String>,

        /// WASM resource limit override as key=value (repeatable): one of
        /// fuel_per_call, lifetime_fuel, memory_bytes, table_elements.
        /// Overrides can only tighten the host defaults.
        #[arg(long = "wasi-limit", value_name = "KEY=VALUE")]
        wasi_limits: Vec<String>,
    },

    /// Generate a fresh Ed25519 keypair for plugin signing
    Keygen {
        /// Save the secret key into the signing keyring
        /// (~/.pledge/keys/plugin-<name>.key, mode 0600) so later
        /// `plugin sign` runs can use it without --secret-key
        #[arg(long)]
        save: Option<String>,
    },

    /// Revoke a signer public key: appends it to the keyring revocation
    /// list (~/.pledge/keys/revoked). Verifiers reject the key from then on,
    /// even if it is still listed in plugin_security.trusted_keys.
    Revoke {
        /// Ed25519 public key to revoke (64 hex chars)
        #[arg(long)]
        public_key: String,
    },
}

#[derive(Subcommand)]
enum CacheAction {
    /// Clear the filesystem cache
    Clear,
    /// Show cache statistics
    Stats,
    /// Write a fresh local integrity key and remove everything MAC'd under
    /// the old one (packs, module graph, OSV results)
    RotateKey,
}

/// Frameworks removed in 0.5.0 (ROADMAP goals 21-24).
fn unsupported_framework(f: &Framework) -> Option<&'static str> {
    match f {
        Framework::Vue => Some("vue"),
        Framework::Svelte => Some("svelte"),
        Framework::Solid => Some("solid"),
        Framework::Next => Some("next"),
        Framework::TanStack => Some("tanstack"),
        Framework::Astro => Some("astro"),
        Framework::Pledge | Framework::React | Framework::Auto => None,
    }
}

/// Environment for `pledge update`'s npm install (ROADMAP goal 86): the
/// npm postinstall refuses binaries without a verified cosign signature.
const SELF_UPDATE_ENV: &[(&str, &str)] = &[("PLEDGE_REQUIRE_SIGNATURE", "1")];

/// `pledge cache clear` deletes the configured cache directory: refuse a
/// value that would take the project (or more) with it, e.g. `cache.dir: "."`
/// or `".."`, or the home directory.
fn refuse_unsafe_cache_dir(cache_dir: &std::path::Path, root: &std::path::Path) -> Result<()> {
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let cache = canon(cache_dir);
    let root = canon(root);
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|h| canon(std::path::Path::new(&h)));
    let is_filesystem_root = cache.parent().is_none();
    if root.starts_with(&cache) || home.as_deref() == Some(cache.as_path()) || is_filesystem_root {
        anyhow::bail!(
            "refusing to clear cache.dir {}: it is the project, one of its parents or the home directory; \
             set cache.dir to a dedicated folder such as node_modules/.pledge-cache",
            pledgepack_core::display_path(cache_dir)
        );
    }
    Ok(())
}

/// `pledgepack preview` / `pledgepack serve`: serve the build output.
/// A missing output directory is an error (exit 1) for both, so a script
/// that serves before building fails instead of "succeeding".
async fn serve_static(
    command: &str,
    port: Option<u16>,
    host: Option<String>,
    out_dir: Option<std::path::PathBuf>,
    config: &pledgepack_core::PledgeConfig,
) -> Result<()> {
    let chosen = port;
    let port = port.unwrap_or(4000);
    let host = host.unwrap_or_else(|| "127.0.0.1".to_string());
    let out_dir = out_dir.unwrap_or_else(|| config.out_dir.clone());
    let out_dir = if out_dir.is_absolute() {
        out_dir
    } else {
        config.root.join(out_dir)
    };
    if !out_dir.exists() {
        anyhow::bail!(
            "Output directory '{}' not found. Run `pledgepack build` first.",
            pledgepack_core::display_path(&out_dir)
        );
    }
    let mut site = static_site_service(&out_dir);
    // The build's addresses start with `base`: they have to work here too.
    let base = config.base_path();
    let base = match base.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, path)| path),
        None => base.trim_start_matches('.'),
    };
    let base = base.trim_matches('/');
    if !base.is_empty() && !base.contains(['{', '}', '*']) {
        site = axum::Router::new()
            .nest_service(&format!("/{base}"), site.clone())
            .fallback_service(site);
    }
    let (app, serve_token) = apply_serve_gate(site, &host, config.dev_server.access_token.clone());
    // `::1` and `[::1]` both work; URLs need the brackets.
    let bare_host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let url_host = if bare_host.contains(':') {
        format!("[{bare_host}]")
    } else {
        bare_host.clone()
    };
    let taken = |e: &std::io::Error| e.kind() == std::io::ErrorKind::AddrInUse;
    let mut listener = tokio::net::TcpListener::bind((bare_host.as_str(), port)).await;
    // Nobody asked for 4000: the next free one will do.
    let mut next = port;
    while chosen.is_none() && next < port + 20 && listener.as_ref().is_err_and(taken) {
        next += 1;
        listener = tokio::net::TcpListener::bind((bare_host.as_str(), next)).await;
    }
    let listener = listener.map_err(|e| {
        if taken(&e) {
            anyhow::anyhow!(
                "Port {port} is already in use. Stop the program that uses it, or choose another \
                 port with --port"
            )
        } else {
            anyhow::anyhow!("Failed to bind {url_host}:{port}: {e}")
        }
    })?;
    // The real one: port 0 means "any free port".
    let port = listener.local_addr().map_or(port, |a| a.port());
    match &serve_token {
        Some(tok) => println!(
            "\n  \x1b[36mpledgepack {command}\x1b[0m — serving {} on http://{url_host}:{port}?token={tok}\n  \x1b[33m(preview server — for build verification, not production exposure)\x1b[0m\n",
            pledgepack_core::display_path(&out_dir),
        ),
        None => println!(
            "\n  \x1b[36mpledgepack {command}\x1b[0m — serving {} on http://{url_host}:{port}\n",
            pledgepack_core::display_path(&out_dir),
        ),
    }
    axum::serve(listener, app).await?;
    Ok(())
}

/// Every file a build wrote for browsers: name, size, and size as servers
/// send it (compressible files only). Largest first.
fn output_files(out_dir: &std::path::Path) -> Vec<(String, u64, Option<u64>)> {
    let mut out = Vec::new();
    let mut folders = vec![out_dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let Ok(rel) = path.strip_prefix(out_dir) else {
                continue;
            };
            let name = pledgepack_core::normalize_path(rel);
            // Written for tools and servers, not for browsers.
            if name.starts_with('.')
                || name.starts_with('_') && !name.ends_with(".js")
                || name == "manifest.json"
                || [".map", ".gz", ".br"].iter().any(|e| name.ends_with(e))
            {
                continue;
            }
            let Ok(bytes) = entry.metadata().map(|m| m.len()) else {
                continue;
            };
            let text = [".js", ".css", ".html", ".svg", ".json", ".txt", ".wasm"]
                .iter()
                .any(|e| name.ends_with(e));
            let gzip = (text && bytes < 32 << 20)
                .then(|| std::fs::read(&path).ok())
                .flatten()
                .map(|data| compression::gzip_bytes(&data).len() as u64);
            out.push((name, bytes, gzip));
        }
    }
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// Stylesheets PledgeJS compiled for this build (`css.precompiledDir`).
fn precompiled_styles(config: &PledgeConfig) -> Vec<PathBuf> {
    match config.css.precompiled_dir.as_deref() {
        Some(dir) if !dir.is_empty() => files_under(&config.root.join(dir)),
        _ => Vec::new(),
    }
}

fn files_under(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut folders = vec![dir.to_path_buf()];
    let mut files = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// Ends a build that would give what is already there. `false` when what it
/// said cannot be read: then it builds.
fn report_unchanged(
    config: &PledgeConfig,
    built: &pledgepack_core::unchanged::Built,
    start: std::time::Instant,
) -> Result<bool> {
    let mut data = built.report.clone();
    if !data.is_object() {
        return Ok(false);
    }
    let modules = built.modules.len();
    let out_dir = config.root.join(&config.out_dir);
    // Signed again: the key may be another one, and other tools may have
    // added files to the folder.
    if let Err(e) = pledgepack_core::security::write_dist_manifest(&out_dir, config, &[]) {
        tracing::warn!("failed to write dist manifest: {}", e);
    }
    let ms = start.elapsed().as_millis() as u64;
    println!(
        "  \x1b[32m✓\x1b[0m Nothing changed: {modules} modules checked in {ms}ms, the output is \
         up to date (`--force` builds anyway)\n"
    );
    data["duration_ms"] = ms.into();
    if !data["modules_cached"].is_null() {
        data["modules"] = 0.into();
        data["modules_cached"] = modules.into();
        let files: Option<Vec<(String, u64, Option<u64>)>> =
            data["output"].as_array().map(|files| {
                files
                    .iter()
                    .filter_map(|f| {
                        Some((
                            f["file"].as_str()?.to_string(),
                            f["bytes"].as_u64()?,
                            f["gzip"].as_u64(),
                        ))
                    })
                    .collect()
            });
        print_output_files(config, &files.unwrap_or_default());
    }
    json_out::set_data(data);
    Ok(true)
}

/// The size table after a build.
fn print_output_files(config: &PledgeConfig, files: &[(String, u64, Option<u64>)]) {
    const SHOWN: usize = 20;
    let kb = |bytes: u64| format!("{:.2} kB", bytes as f64 / 1000.0);
    let out_dir = config.root.join(&config.out_dir);
    let folder =
        pledgepack_core::display_path(out_dir.strip_prefix(&config.root).unwrap_or(&out_dir));
    let width = files
        .iter()
        .take(SHOWN)
        .map(|f| f.0.chars().count())
        .max()
        .unwrap_or(0);
    for (name, bytes, gzip) in files.iter().take(SHOWN) {
        let gzip = gzip
            .map(|g| format!("  gzip {:>10}", kb(g)))
            .unwrap_or_default();
        println!(
            "  \x1b[90m{folder}/\x1b[0m{name:<width$}  {:>11}\x1b[90m{gzip}\x1b[0m",
            kb(*bytes)
        );
    }
    if files.len() > SHOWN {
        let rest: u64 = files[SHOWN..].iter().map(|f| f.1).sum();
        println!(
            "  \x1b[90m… and {} more files, {}\x1b[0m",
            files.len() - SHOWN,
            kb(rest)
        );
    }
    println!();
}

/// The error for a side command that is not built into this binary
/// (ROADMAP goal 25).
#[cfg(not(feature = "extras"))]
fn extras_not_built(command: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "`pledge {command}` is not built into this binary: the playground, \
         visual regression, i18n and the test runner are optional since 0.5.0. \
         Install a build with them: `cargo install --git \
         https://github.com/pledgeandgrow/pledgepack pledgepack-cli --features extras`"
    )
}

/// ROADMAP-2 goal 175: every release archive under `dir` that postinstall
/// kept with its Sigstore bundle (`<archive>.sigstore.json`) must be
/// included in a trusted transparency log. Finding none is an error.
fn verify_installed_release(dir: &std::path::Path) -> Result<usize> {
    let trusted = pledgepack_core::transparency::trusted_logs_from_env()?;
    let mut checked = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            let name = p.to_string_lossy();
            let Some(archive) = name.strip_suffix(".sigstore.json") else {
                continue;
            };
            let bundle = std::fs::read_to_string(&p)?;
            let bytes = std::fs::read(archive)
                .with_context(|| format!("{archive}: the archive its bundle names is missing"))?;
            let r = pledgepack_core::transparency::verify_bundle(&bundle, &bytes, &trusted)
                .with_context(|| pledgepack_core::display_path(std::path::Path::new(archive)))?;
            tracing::info!("{archive}: in {} at index {}", r.log_origin, r.log_index);
            checked += 1;
        }
    }
    if checked == 0 {
        anyhow::bail!(
            "no release archive with a transparency-log bundle under {}",
            pledgepack_core::display_path(dir)
        );
    }
    Ok(checked)
}

/// `--profile` output path (goal 147).
static PROFILE_OUT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Stack of the thread the CLI runs on. Windows gives the main thread
/// 1 MiB; debug builds of the command dispatcher (one large `match`) plus
/// deep recursion such as man-page rendering overflowed it now and then.
const MAIN_STACK_BYTES: usize = pledgepack_core::engine::DEEP_STACK_BYTES;

fn main() {
    let worker = std::thread::Builder::new()
        .name("pledgepack".into())
        .stack_size(MAIN_STACK_BYTES)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                // Reserved, not used: only deeply nested code fills it.
                .thread_stack_size(pledgepack_core::engine::DEEP_STACK_BYTES)
                .enable_all()
                .build()
                .expect("tokio runtime")
                .block_on(async_main())
        })
        .expect("spawn the CLI thread");
    if worker.join().is_err() {
        // The panic hook already reported it; same code as a main-thread panic.
        std::process::exit(101);
    }
}

/// The error for a command removed outright (`dashboard` in 0.5.0, `create`
/// after it), so old docs and scripts get a pointer instead of clap's
/// "unrecognized subcommand".
fn removed_command_error(raw_args: &[String]) -> Option<&'static str> {
    match raw_args.iter().find(|a| !a.starts_with('-'))?.as_str() {
        "dashboard" => Some(
            "`pledge dashboard` (the build telemetry dashboard) was removed in 0.5.0. \
             PledgePack no longer records build history.",
        ),
        "create" => Some(
            "`pledgepack create` was removed: Pledgepack is a bundler and no longer \
             scaffolds apps. For a new PledgeStack app run `npm create pledge-app@latest`; \
             to add Pledgepack to an existing project run `pledgepack init`.",
        ),
        _ => None,
    }
}

async fn async_main() {
    // ROADMAP-2 goal 195: a panic writes a redacted local crash report.
    crash::install();
    crash::maybe_force_panic();
    // ROADMAP-2 goal 197: a flag removed since 0.4.2 is refused with a
    // pointer to `pledge migrate` instead of clap's generic error.
    let raw_args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if let Some(msg) = pledgepack_core::migrate::retired_flag_error(&raw_args) {
        eprintln!("error: {msg}");
        std::process::exit(2);
    }
    // Commands removed outright, with no replacement flag to migrate.
    if let Some(msg) = removed_command_error(&raw_args) {
        eprintln!("error: {msg}");
        std::process::exit(2);
    }
    let cli = Cli::parse();
    // ROADMAP-2 goal 193: `--json` puts one envelope on stdout.
    let command = command_name(&cli.command);
    if cli.json {
        json_out::enable();
    }
    // `run()`'s future is large (every subcommand's locals); keep it on the
    // heap so debug builds don't overflow Windows' 1 MiB main-thread stack.
    let result = Box::pin(run(cli)).await;
    if let Some(p) = PROFILE_OUT.get()
        && let Err(e) = pledgepack_core::profile::write(p)
    {
        eprintln!("warning: could not write the profile {}: {e}", p.display());
    }
    if let Err(e) = result {
        // CONTRACT §4: policy violations exit with code 3 after the
        // diagnostics file has been written.
        if let Some(v) = e.downcast_ref::<pledgepack_core::policy::PolicyViolation>() {
            eprint!("{}", v.diagnostics.render());
            eprintln!("error: {v}");
            json_out::finish(
                command,
                pledgepack_core::policy::DIAGNOSTICS_EXIT_CODE,
                Some(serde_json::json!({
                    "kind": "policy",
                    "message": v.to_string(),
                    "diagnostics": serde_json::to_value(&v.diagnostics.diagnostics)
                        .unwrap_or_default(),
                })),
            );
            std::process::exit(pledgepack_core::policy::DIAGNOSTICS_EXIT_CODE);
        }
        // SECURITY-100 goal 15: error chains can embed env values (e.g. a
        // failing config line) — scrub known credential values before print.
        let msg = redact::redact_known_secrets(&format!("{:#}", e));
        // Source diagnostics arrive already rendered as `error: ...` with a
        // code frame; anything else gets the prefix.
        if msg.starts_with("error:") {
            eprintln!("{}", msg);
        } else {
            eprintln!("error: {}", msg);
        }
        json_out::finish(
            command,
            1,
            Some(serde_json::json!({
                "kind": "error",
                "message": msg.strip_prefix("error: ").unwrap_or(&msg),
            })),
        );
        std::process::exit(1);
    }
    json_out::finish(command, 0, None);
}

/// The command path the `--json` envelope names (`cache stats`, `build`).
fn command_name(c: &Commands) -> &'static str {
    match c {
        Commands::Dev { .. } => "dev",
        Commands::Build { .. } => "build",
        Commands::Preview { .. } => "preview",
        Commands::Serve { .. } => "serve",
        Commands::Init { .. } => "init",
        Commands::Doctor => "doctor",
        Commands::Migrate { .. } => "migrate",
        Commands::Config => "config",
        Commands::Analyze { .. } => "analyze",
        Commands::Test { .. } => "test",
        Commands::Cache { action } => match action {
            CacheAction::Clear => "cache clear",
            CacheAction::Stats => "cache stats",
            CacheAction::RotateKey => "cache rotate-key",
        },
        Commands::Bench { .. } => "bench",
        Commands::GenerateEnvTypes => "generate-env-types",
        Commands::Completions { .. } => "completions",
        Commands::Manpages { .. } => "manpages",
        Commands::Schema { .. } => "schema",
        Commands::Playground { .. } => "playground",
        Commands::Plugin { action } => match action {
            PluginAction::Search { .. } => "plugin search",
            PluginAction::Install { .. } => "plugin install",
            PluginAction::List => "plugin list",
            PluginAction::Lock => "plugin lock",
            PluginAction::Create { .. } => "plugin create",
            PluginAction::Docs { .. } => "plugin docs",
            PluginAction::Sign { .. } => "plugin sign",
            PluginAction::Keygen { .. } => "plugin keygen",
            PluginAction::Revoke { .. } => "plugin revoke",
        },
        Commands::Why { .. } => "why",
        Commands::Clean { .. } => "clean",
        Commands::Update { .. } => "update",
        Commands::Explain { .. } => "explain",
        Commands::VerifyDist { .. } => "verify-dist",
        Commands::Env { action } => match action {
            EnvAction::Audit => "env audit",
            EnvAction::Example => "env example",
        },
        Commands::Hooks { action } => match action {
            HooksAction::Install => "hooks install",
            HooksAction::Run => "hooks run",
        },
    }
}

/// Every command path [`command_name`] can return; the schema test checks
/// each has a documented schema.
#[cfg(test)]
const ALL_COMMANDS: &[&str] = &[
    "dev",
    "build",
    "preview",
    "serve",
    "init",
    "doctor",
    "migrate",
    "config",
    "analyze",
    "test",
    "cache clear",
    "cache stats",
    "cache rotate-key",
    "bench",
    "generate-env-types",
    "completions",
    "manpages",
    "schema",
    "playground",
    "plugin search",
    "plugin install",
    "plugin list",
    "plugin lock",
    "plugin create",
    "plugin docs",
    "plugin sign",
    "plugin keygen",
    "plugin revoke",
    "why",
    "clean",
    "update",
    "explain",
    "verify-dist",
    "env audit",
    "env example",
    "hooks install",
    "hooks run",
];

async fn run(cli: Cli) -> Result<()> {
    // Install miette's graphical error handler for rich diagnostics
    miette::set_hook(Box::new(|_| {
        Box::new(miette::MietteHandlerOpts::new().build())
    }))
    .ok();

    // Initialize logging — through a redacting writer so credential-named
    // env values (SECRET/TOKEN/KEY/…) can never reach log output
    // (SECURITY-100 goal 15).
    tracing_subscriber::fmt()
        .with_env_filter(
            // What matters is printed; `RUST_LOG=info` shows each step.
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_ansi(pledgepack_core::term::stderr_color())
        .with_target(std::env::var_os("RUST_LOG").is_some())
        .with_writer(redact::RedactingMakeWriter)
        .init();

    // Goal 147: `build --profile=<file>` records the build phases; the
    // trace is written when the command ends, also when it fails.
    if let Commands::Build {
        profile: Some(Some(p)),
        ..
    } = &cli.command
    {
        pledgepack_core::profile::enable();
        let _ = PROFILE_OUT.set(p.clone());
    }

    // Fail fast on a bad `--root` instead of half-working (e.g. trying to
    // create a cache directory underneath a path that does not exist).
    if let Some(explicit_root) = cli.root.as_ref()
        && !explicit_root.as_std_path().is_dir()
    {
        anyhow::bail!(
            "Project root does not exist: {}",
            pledgepack_core::display_path(explicit_root.as_std_path())
        );
    }
    let root = cli.root.unwrap_or_else(|| Utf8PathBuf::from("."));
    let root_path = root.as_std_path().to_path_buf();
    // ROADMAP goal 197: `migrate` removes config keys retired since 0.5.0
    // before the config is loaded (loading refuses them).
    let mut retired_keys = 0usize;
    if let Commands::Migrate { dry_run } = &cli.command {
        // ROADMAP goal 30: one config surface — legacy file names first.
        for line in pledgepack_core::migrate::rename_legacy_config(&root_path, *dry_run)? {
            println!("  \x1b[32m✓\x1b[0m {line}");
            retired_keys += 1;
        }
        for line in pledgepack_core::migrate::retire_keys(&root_path, *dry_run)? {
            println!("  \x1b[32m✓\x1b[0m {line}");
            retired_keys += 1;
        }
        for line in pledgepack_core::migrate::retire_flags(&root_path, *dry_run)? {
            println!("  \x1b[32m✓\x1b[0m {line}");
            retired_keys += 1;
        }
        if *dry_run
            && PledgeConfig::find_config_file(&root_path).is_some_and(|p| {
                std::fs::read_to_string(&p).is_ok_and(|c| {
                    pledgepack_core::migrate::RETIRED_KEYS
                        .iter()
                        .any(|(k, _, _)| c.contains(&format!("\"{k}\"")))
                })
            })
        {
            println!("\n  \x1b[90mDry run — no files written\x1b[0m\n");
            return Ok(());
        }
    }
    let cli_config_path = cli.config.as_ref().map(|p| p.as_std_path().to_path_buf());
    let (mut config, config_issues) = if let Some(config_path) = cli.config {
        PledgeConfig::load_file_checked(config_path.as_std_path())?
    } else {
        PledgeConfig::load_checked(&root_path)?
    };
    let strict = cli.strict || config.strict;
    anchor_config_to_root(&mut config, root_path);
    // ROADMAP goals 21-24: PledgeStack is React-only. A config that names a
    // removed framework is an error, not a silent React build.
    if let Some(name) = unsupported_framework(&config.framework) {
        anyhow::bail!(
            "framework \"{name}\" is not supported: PledgePack is the React-only build \
             engine of PledgeStack (Vue, Svelte, Astro, Solid, Next and TanStack support \
             was removed in 0.5.0). Use \"react\", \"pledgestack\" or \"auto\"."
        );
    }

    // CONTRACT §2/§3: build policy and framework selection.
    let (policy, policy_bytes) = match cli.policy.as_ref() {
        Some(p) => {
            let (pol, bytes) = contract::load_policy(p, &config.root)?;
            (Some(pol), Some(bytes))
        }
        None => (None, None),
    };
    let pledgestack_mode = contract::pledgestack_mode(cli.framework, policy.as_ref());
    if pledgestack_mode {
        config.framework = Framework::Pledge;
    }
    if let Some(ref pol) = policy {
        contract::apply_policy_to_config(&mut config, pol);
    }

    // ROADMAP goal 30: legacy config file names still load, with a warning.
    if matches!(cli.command, Commands::Build { .. } | Commands::Dev { .. })
        && let Some(w) = cli_config_path
            .clone()
            .or_else(|| PledgeConfig::find_config_file(&config.root))
            .and_then(|p| PledgeConfig::legacy_config_warning(&p))
    {
        eprintln!("warning: {w}");
    }
    // Unknown / misspelled config keys: a warning by default, an error under
    // `strict` / `--strict`. `pledge config` reports them itself.
    if !config_issues.is_empty()
        && matches!(cli.command, Commands::Build { .. } | Commands::Dev { .. })
    {
        let label = if strict { "error" } else { "warning" };
        for issue in &config_issues {
            eprintln!(
                "{}: {}{}",
                label,
                issue.message,
                issue
                    .suggestion
                    .as_ref()
                    .map(|s| format!(" — {}", s))
                    .unwrap_or_default()
            );
        }
        if strict {
            anyhow::bail!(
                "{} unknown config field(s) found (strict mode). Fix or remove them, or drop --strict.",
                config_issues.len()
            );
        }
    }
    // CONTRACT-V3: a v2 policy supplies the entries (possibly none for a
    // zero-JS app); missing entry files are PP-ENT-001, not this message.
    let v2_policy = policy.as_ref().is_some_and(|p| p.is_v2());
    if !v2_policy {
        html::adopt_entries(&mut config);
        tracing::info!("Entry points: {:?}", config.entry);
    }
    if matches!(cli.command, Commands::Build { .. } | Commands::Dev { .. })
        && !v2_policy
        && let Some(guidance) = config_validate::missing_entry_guidance(&config)
    {
        anyhow::bail!("{}", guidance);
    }

    // Feature 94: Apply plugin presets
    if !config.presets.is_empty() {
        pledgepack_core::ecosystem::apply_presets(&mut config)?;
        tracing::info!("Applied {} presets", config.presets.len());
    }

    // Feature 98: Detect workspace for monorepo support
    if let Some(ref ws_config) = config.workspaces
        && ws_config.enabled
        && let Some(ws) = pledgepack_core::ecosystem::detect_workspace(&config.root)
    {
        tracing::info!(
            "Workspace detected: {} packages ({})",
            ws.packages.len(),
            ws.package_manager
        );

        // Feature 100: Shared cache at workspace root
        if ws_config.shared_cache {
            let shared_cache = pledgepack_core::ecosystem::resolve_shared_cache_dir(&ws, ws_config);
            config.cache.dir = shared_cache;
            tracing::info!(
                "Shared cache: {}",
                pledgepack_core::display_path(&config.cache.dir)
            );
        }
    }

    match cli.command {
        Commands::Dev {
            port,
            host,
            open,
            https,
            token_file,
            socket,
        } => {
            if let Some(p) = port {
                config.dev_server.port = p;
                config.dev_server.any_port = false;
            }
            if let Some(h) = host {
                config.dev_server.host = h;
            }
            if open {
                config.dev_server.open = true;
            }
            if https && config.https.is_none() {
                // SECURITY-100 goal 23: per-project private dir, not shared
                // /tmp — a world-readable temp dir leaks the dev private key
                // to every local account. 0700 on the dir, 0600 on the key.
                let cert_dir = config.root.join(".pledge").join("dev-certs");
                std::fs::create_dir_all(&cert_dir).ok();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&cert_dir, std::fs::Permissions::from_mode(0o700));
                }
                let _ = std::fs::write(
                    cert_dir.join(".gitignore"),
                    "# generated dev TLS material — never commit\n*\n",
                );
                config.https = Some(pledgepack_core::config::HttpsConfig {
                    cert: cert_dir.join("dev-cert.pem"),
                    key: cert_dir.join("dev-key.pem"),
                });
            }
            if let Some(ref sock) = socket {
                config.dev_server.unix_socket = Some(sock.clone());
            }
            // SECURITY-100 goal 19: `--token-file` handoff — read the token
            // from a file so it never appears in shell history/bookmarks.
            // Recorded in PLEDGE_DEV_TOKEN_FILE so the rotation endpoint can
            // keep the file in sync.
            if let Some(ref tf) = token_file {
                let tok = std::fs::read_to_string(tf)
                    .map(|s| s.trim().to_string())
                    .map_err(|e| anyhow::anyhow!("--token-file {tf}: {e}"))?;
                if tok.is_empty() {
                    anyhow::bail!("--token-file {tf} is empty");
                }
                config.dev_server.access_token = Some(tok);
                unsafe { std::env::set_var("PLEDGE_DEV_TOKEN_FILE", tf) };
            }
            apply_dev_token_env(&mut config);
            config.mode = pledgepack_core::config::BuildMode::Development;

            // CONTRACT §3–§4 in dev: run the graph checks once at startup
            // and write the diagnostics file for the devtools security
            // panel, but keep serving — the build gate is `pledge build`.
            if let Some(ref pol) = policy {
                // Goal 139: reruns parse only the files that changed.
                let facts = Arc::new(pledgepack_core::policy_graph::FactsCache::new());
                let file = contract::dev_diagnostics(&config, pol, Some(&facts));
                if let Err(e) = file.write(&config.root) {
                    tracing::warn!("could not write build diagnostics: {e}");
                }
                eprint!("{}", file.render());
                // CONTRACT-V3 §6: a v2 policy's `dev` block drives the dev
                // server (allowed hosts, pledge:* messages, Fast Refresh,
                // live diagnostics, schema header 3).
                if pol.is_v2() {
                    let root = config.root.clone();
                    let config2 = config.clone();
                    let pol2 = pol.clone();
                    let diagnose: pledgepack_core::config::DiagnoseFn = Arc::new(move || {
                        let file = contract::dev_diagnostics(&config2, &pol2, Some(&facts));
                        if let Err(e) = file.write(&root) {
                            tracing::warn!("could not write build diagnostics: {e}");
                        }
                        serde_json::to_value(&file).unwrap_or_default()
                    });
                    config.dev_server.contract = Some(pledgepack_core::config::DevContract {
                        allowed_hosts: pol.dev.allowed_hosts.clone(),
                        live_diagnostics: pol.dev.live_diagnostics,
                        fast_refresh: pol.dev.fast_refresh,
                        diagnose: Some(diagnose),
                        last_diagnostics: Arc::new(std::sync::Mutex::new(Some(
                            serde_json::to_value(&file).unwrap_or_default(),
                        ))),
                    });
                }
            }

            println!(
                "\n  \x1b[36mpledgepack\x1b[0m {} dev server starting...",
                env!("CARGO_PKG_VERSION")
            );

            let engine = BuildEngine::new(Arc::new(config.clone()));
            pledgepack_dev_server::serve(engine, &config).await?;
        }

        Commands::Build {
            out_dir,
            no_sourcemap,
            profile,
            watch,
            verify,
            check_budgets,
            env,
            type_check,
            offline,
            force,
        } => {
            // ROADMAP goal 40: offline builds; otherwise name every network
            // input the config declares.
            if offline || std::env::var("PLEDGE_OFFLINE").is_ok_and(|v| v == "1" || v == "true") {
                config.build.offline = true;
                println!(
                    "  \x1b[90moffline: no network requests (remote cache and webhooks off)\x1b[0m"
                );
            } else {
                for input in config.network_inputs() {
                    println!("  \x1b[90mnetwork input: {input}\x1b[0m");
                }
            }
            if let Some(out) = out_dir {
                let out = out.into_std_path_buf();
                // A `--out` given on the command line is relative to the cwd.
                config.out_dir = std::path::absolute(&out).unwrap_or(out);
            }
            // Before the work, not after it. (A contract build never empties
            // the whole folder and checks the part it does.)
            if !policy.as_ref().is_some_and(|p| p.is_v2()) {
                pledgepack_core::engine::ensure_safe_out_dir(
                    &config.root.join(&config.out_dir),
                    &config,
                )?;
            }
            if watch {
                return watch::run(&config);
            }
            if no_sourcemap {
                config.source_maps = false;
            }
            // ROADMAP goal 42 / CONTRACT §6: production output carries no
            // source maps unless the config sets `sourceMaps` explicitly.
            if !config.source_maps_explicit {
                config.source_maps = false;
            }
            if profile.is_some() {
                config.profile = true;
            }
            if verify {
                config.build.verify_output = true;
            }
            if type_check {
                config.build.type_check = true;
            }
            if check_budgets {
                config.budgets.enabled = true;
            }
            config.mode = pledgepack_core::config::BuildMode::Production;

            // Feature 117: Environment-specific builds
            if let Some(ref env_name) = env {
                let env_vars = pledgepack_core::advanced::load_env_file(&config.root, env_name);
                let node_env = pledgepack_core::advanced::resolve_node_env(&env_vars, true);
                println!(
                    "  \x1b[90m→\x1b[0m Environment: {} (NODE_ENV={})",
                    env_name, node_env
                );
                // Apply env vars to config define
                for (key, val) in &env_vars {
                    config
                        .define
                        .insert(format!("process.env.{}", key), format!("\"{}\"", val));
                }
                config.define.insert(
                    "process.env.NODE_ENV".to_string(),
                    format!("\"{}\"", node_env),
                );
            }

            // Load JS plugins (signature/capability policy enforced) and run
            // their `buildStart` hooks BEFORE the build so they can prepare
            // state the build depends on.
            let plugin_host: Option<JsPluginHost> = if !config.plugins.is_empty() {
                #[cfg(not(feature = "js-plugins"))]
                {
                    return Err(pledgepack_dev_server::js_plugins_off::not_built());
                }
                #[cfg(feature = "js-plugins")]
                {
                    let mut host = JsPluginHost::new();
                    let (verifier, auditor) = config.plugin_security.policy();
                    if let Some(v) = verifier {
                        host = host.with_signing_verifier(v);
                    }
                    if let Some(a) = auditor {
                        host = host.with_capability_auditor(a);
                    }
                    // Plugin paths are project-relative (like `entry`), not
                    // cwd-relative: with `--root` the two differ. A configured
                    // plugin that does not exist is an error — silently building
                    // without it would ship output the plugin was meant to shape.
                    let plugin_paths: Vec<String> = config
                        .plugins
                        .iter()
                        .map(|p| {
                            let path = std::path::Path::new(p);
                            if path.is_absolute() {
                                p.clone()
                            } else {
                                config.root.join(path).to_string_lossy().into_owned()
                            }
                        })
                        .collect();
                    if let Some(missing) = plugin_paths
                        .iter()
                        .find(|p| !std::path::Path::new(p.as_str()).is_file())
                    {
                        anyhow::bail!("Configured plugin not found: {missing}");
                    }
                    // ROADMAP-2 goal 184: pinned plugins must match the lockfile.
                    if let pledgepack_core::plugin_lock::LockStatus::Verified(n) =
                        pledgepack_core::plugin_lock::check_plugin_lock(
                            &config.root,
                            &config.plugins,
                        )?
                    {
                        println!("  \x1b[32m✓\x1b[0m {n} plugin(s) match pledge-plugins.lock");
                    }
                    host.load_plugins(&plugin_paths).map_err(|e| {
                    anyhow::anyhow!(
                        "{e}\n  → To load unsigned plugins set `plugin_security.require_signed = false`, \
                         or sign the plugin (`pledgepack plugin sign <path>`) and add the signer's \
                         public key to `plugin_security.trusted_keys`."
                    )
                })?;
                    if host.plugins().len() != plugin_paths.len() {
                        anyhow::bail!(
                            "Only {} of {} configured plugins loaded (see the error above) — refusing to build without them",
                            host.plugins().len(),
                            plugin_paths.len()
                        );
                    }
                    tracing::info!("Loaded {} JS plugins", host.plugins().len());
                    host.build_start()?;
                    Some(host)
                }
            } else {
                None
            };

            println!("\n  \x1b[36mpledge\x1b[0m building for production...\n");

            // ROADMAP-3 goal 313: nothing changed, nothing to do.
            let contract_build = policy.as_ref().is_some_and(|p| p.is_v2());
            let unchanged = if pledgestack_mode && !contract_build {
                None
            } else {
                let _phase = pledgepack_core::profile::phase("look_for_changes");
                let config_text = cli_config_path
                    .clone()
                    .or_else(|| PledgeConfig::find_config_file(&config.root))
                    .and_then(|p| std::fs::read(p).ok())
                    .unwrap_or_default();
                let styles: Vec<u8> = precompiled_styles(&config)
                    .iter()
                    .flat_map(|p| {
                        let name = pledgepack_core::normalize_path(p).into_bytes();
                        [name, vec![0], std::fs::read(p).unwrap_or_default(), vec![0]].concat()
                    })
                    .collect();
                let start = std::time::Instant::now();
                let unchanged = pledgepack_core::unchanged::Unchanged::look(
                    &config,
                    &[
                        policy_bytes.as_deref().unwrap_or_default(),
                        &config_text,
                        &styles,
                        &[strict as u8, contract_build as u8, pledgestack_mode as u8],
                    ],
                );
                if !force
                    && let Some(built) = unchanged.as_ref().and_then(|u| u.same())
                    // Installed packages are compared with the lockfile
                    // every time.
                    && policy.as_ref().is_none_or(|p| {
                        contract_v3::integrity_diagnostics(&config, p, &built.modules).is_empty()
                    })
                    && report_unchanged(&config, built, start)?
                {
                    return Ok(());
                }
                unchanged
            };

            // CONTRACT-V3: a schema_version 2 policy takes the client/server
            // build path (manifest v3, diagnostics v2). v1 stays as in 0.5.0.
            if let Some(pol) = policy.as_ref().filter(|p| p.is_v2()) {
                let start = std::time::Instant::now();
                let config_file = cli_config_path
                    .clone()
                    .or_else(|| PledgeConfig::find_config_file(&config.root));
                let hooks: Option<&dyn pledgepack_core::plugin_hooks::PluginHooks> = plugin_host
                    .as_ref()
                    .map(|h| h as &dyn pledgepack_core::plugin_hooks::PluginHooks);
                let summary = contract_v3::build(contract_v3::V3Build {
                    config: &config,
                    config_file: config_file.as_deref(),
                    policy: pol,
                    policy_bytes: policy_bytes.as_deref().unwrap_or_default(),
                    hooks,
                })?;
                if let Some(ref host) = plugin_host {
                    host.generate_bundle()?;
                    host.build_end()?;
                }
                for w in &summary.warnings {
                    eprintln!("  \x1b[33m⚠ {}\x1b[0m {}", w.code, w.message);
                }
                let out_dir_full = config.root.join(&config.out_dir);
                let provenance: &[pledgepack_core::security::PluginProvenance] = plugin_host
                    .as_ref()
                    .map(|h| h.plugin_provenance())
                    .unwrap_or(&[]);
                if let Err(e) = pledgepack_core::security::write_dist_manifest(
                    &out_dir_full,
                    &config,
                    provenance,
                ) {
                    tracing::warn!("failed to write dist manifest: {}", e);
                }
                println!(
                    "  \x1b[32m✓ pledgestack\x1b[0m __pledge_ps_manifest.json (schema v3) written: {} client chunk(s)",
                    summary.chunks
                );
                // ROADMAP-2 goal 122: server bundle size per entry.
                for (id, e) in summary.server_report.iter().flat_map(|r| &r.entries) {
                    println!(
                        "  \x1b[90mserver\x1b[0m {id}: {} bytes in {} file(s), {} module(s)",
                        e.bytes,
                        e.files.len(),
                        e.modules
                    );
                }
                println!(
                    "  \x1b[32m✓\x1b[0m Built {} modules in {}ms",
                    summary.modules,
                    start.elapsed().as_millis()
                );
                let data = serde_json::json!({
                    "out_dir": pledgepack_core::display_path(&out_dir_full),
                    "manifest_schema_version": 3,
                    "modules": summary.modules,
                    "chunks": summary.chunks,
                    "duration_ms": start.elapsed().as_millis() as u64,
                    "warnings": serde_json::to_value(&summary.warnings)?,
                    "server": summary.server_report.as_ref().map(serde_json::to_value).transpose()?,
                });
                json_out::set_data(data.clone());
                if let Some(unchanged) = unchanged {
                    let _phase = pledgepack_core::profile::phase("remember_build");
                    // Warnings of the policy are in its diagnostics file and
                    // printed again; anything else logged is not.
                    if redact::warned() || !summary.warnings.is_empty() {
                        unchanged.forget();
                    } else {
                        let entries = pol.entries.iter().map(|e| &e.file);
                        let server = pol.server_entries().iter().map(|e| &e.file);
                        let mut also: Vec<PathBuf> =
                            entries.chain(server).map(|f| config.root.join(f)).collect();
                        let packages = config.root.join("node_modules");
                        also.extend(
                            summary
                                .externals
                                .iter()
                                .map(|name| packages.join(name).join("package.json"))
                                .filter(|p| p.is_file()),
                        );
                        let diagnostics = config.root.join(".pledge/build-diagnostics.json");
                        unchanged.remember(pledgepack_core::unchanged::Built {
                            read: summary.read_files,
                            modules: summary.module_paths,
                            also,
                            owned: vec![out_dir_full.join("client")],
                            files: files_under(&out_dir_full.join("server"))
                                .into_iter()
                                .chain([out_dir_full.join("__pledge_ps_manifest.json")])
                                .collect(),
                            shared: std::fs::read_to_string(&diagnostics)
                                .map(|text| (diagnostics, text))
                                .into_iter()
                                .collect(),
                            report: data,
                        });
                    }
                }
                return Ok(());
            }

            // CONTRACT §3–§4 / ROADMAP 31–33: capability, secret and
            // boundary checks run before bundling (exit 3 on violations).
            let graph_report = match policy.as_ref() {
                Some(pol) => {
                    let (_, routes) = contract::discover_routes(&config.root)?;
                    Some(contract::pre_build_checks(&config, pol, &routes)?)
                }
                None => None,
            };

            use indicatif::{ProgressBar, ProgressStyle};
            let pb = ProgressBar::new(4);
            let style = ProgressStyle::with_template(
                "  {spinner:.green} {msg} [{bar:30.cyan/blue}] {pos}/{len}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("█░");
            pb.set_style(style);

            let profile_start = std::time::Instant::now();

            pb.set_message("Building modules");
            let mut engine = BuildEngine::new(Arc::new(config.clone()));
            // Per-module plugin hooks (resolveId/load/transform during the
            // build; renderChunk/transformIndexHtml at emit) are driven by the
            // same host that runs the lifecycle hooks.
            let plugin_hooks: Option<&dyn pledgepack_core::plugin_hooks::PluginHooks> = plugin_host
                .as_ref()
                .map(|h| h as &dyn pledgepack_core::plugin_hooks::PluginHooks);
            let result = engine.build_with_hooks(plugin_hooks)?;
            pb.inc(1);

            // #71: Type checking during build
            if config.build.type_check {
                pb.set_message("Type checking");
                let tc_result = pledgepack_core::type_check::run_type_check(&config.root)?;
                if !tc_result.success {
                    pb.finish_and_clear();
                    println!("\n  \x1b[31m✗ Type check failed:\x1b[0m\n");
                    print!(
                        "{}",
                        pledgepack_core::type_check::format_type_check_result(&tc_result)
                    );
                    anyhow::bail!("Type check failed with {} error(s)", tc_result.errors.len());
                } else {
                    println!(
                        "  \x1b[32m✓\x1b[0m {}",
                        pledgepack_core::type_check::format_type_check_result(&tc_result)
                    );
                }
            }

            pb.set_message("Optimizing chunks");
            let optimize_start = std::time::Instant::now();
            // Run optimizer (tree shaking, code splitting, vendor/shared chunks)
            // Use optimize_with_config for manual_chunks and inline_dynamic_imports support
            let entry_ids = engine.entry_ids();
            let mut optimizer = pledgepack_optimizer::Optimizer::for_config(&config);
            let chunks = {
                let _phase = pledgepack_core::profile::phase("optimize");
                let graph_guard = engine.graph();
                optimizer.optimize_with_config(
                    &entry_ids,
                    engine.modules(),
                    &graph_guard,
                    &config.build,
                )?
            };
            tracing::info!("Optimizer: {} chunks", chunks.len());
            let optimize_ms = optimize_start.elapsed().as_millis();
            pb.inc(1);

            pb.set_message("Emitting output");
            let emit_start = std::time::Instant::now();
            // Convert optimizer chunks to core EmitChunk and emit as chunk files
            // instead of per-module files. This wires the optimizer's code-splitting
            // decisions (vendor/shared/entry chunks) into the final output.
            // Export-demand analysis from the optimizer drives
            // statement-level export pruning during emit (dead `export`
            // declarations/getters are dropped inside kept modules).
            let export_demand = pledgepack_core::engine::ExportDemand {
                used: optimizer.used_exports().clone(),
                opaque: optimizer.export_opaque().clone(),
                effects: optimizer.stub_effects().clone(),
            };
            let mut emit_chunks: Vec<pledgepack_core::engine::EmitChunk> = chunks
                .iter()
                .map(|c| pledgepack_core::engine::EmitChunk {
                    id: c.id.clone(),
                    modules: c.modules.clone(),
                    is_entry: c.chunk_type == pledgepack_optimizer::ChunkType::Entry,
                    is_async: false,
                    stubbed: Vec::new(),
                    export_demand: Some(export_demand.clone()),
                })
                .collect();

            // Tree-shaken modules still need a `__pp.def` registration so
            // `__pp.req` resolves — attach all stubs to the first chunk.
            if let Some(first) = emit_chunks.first_mut() {
                first.stubbed = optimizer.stubbed_modules().to_vec();
            }

            // Code splitting: modules reachable only through `import()` are
            // moved out of the optimizer's static chunks into one async chunk
            // per dynamic-import root. The runtime loads them on demand via
            // `__pp.dyn` + the emitted __pp manifest.
            if !config.build.inline_dynamic_imports {
                let async_set = engine.async_module_set();
                if !async_set.is_empty() {
                    for chunk in emit_chunks.iter_mut() {
                        chunk.modules.retain(|m| !async_set.contains(m));
                    }
                    let async_chunks = engine.async_chunks(Some(export_demand.clone()));
                    emit_chunks.extend(async_chunks);
                    emit_chunks.retain(|c| !c.modules.is_empty() || c.is_entry);
                }
            }

            {
                let _phase = pledgepack_core::profile::phase("emit_chunks");
                engine.emit_with_chunks_hooks(&emit_chunks, plugin_hooks)?;
            }
            let emit_ms = emit_start.elapsed().as_millis();
            pb.inc(1);

            let _finish = pledgepack_core::profile::phase("finish");
            // Generate env type declarations if enabled
            if config.env_dts {
                let env = EnvVars::load(&config.root, BuildMode::Production, &config.env_prefix);
                env.write_dts(&config.root, &config.env_prefix)?;
            }

            // File-based routing: scan app/ directory if auto-detected or configured
            // Generate __pledge_router with build-relative imports so it resolves in dist/
            if let Some(app_dir) = config.resolve_app_dir() {
                let route_table = pledgepack_core::router::scan_app_dir(&config.root, &app_dir)?;
                if !route_table.routes.is_empty() {
                    tracing::info!(
                        "App router: {} routes from {}/",
                        route_table.routes.len(),
                        app_dir
                    );
                    for route in &route_table.routes {
                        tracing::info!("  {} → {}", route.pattern, route.file);
                    }
                    // Generate virtual router module with relative imports for build output
                    let out_dir_full = config.root.join(&config.out_dir);
                    // Calculate relative prefix from out_dir back to project root.
                    // config.out_dir may be absolute (`--out` is resolved via
                    // std::path::absolute) and config.root is canonicalized —
                    // canonicalize both sides so strip_prefix matches, then
                    // count only the components *relative to the project root*.
                    // Counting the absolute path's components emits one "../"
                    // per drive-level segment.
                    let rel_out = std::fs::canonicalize(&out_dir_full)
                        .ok()
                        .and_then(|p| p.strip_prefix(&config.root).ok().map(|r| r.to_path_buf()))
                        .or_else(|| {
                            out_dir_full
                                .strip_prefix(&config.root)
                                .ok()
                                .map(|r| r.to_path_buf())
                        })
                        .unwrap_or_else(|| config.out_dir.clone());
                    let depth = rel_out.components().count();
                    let prefix = "../".repeat(depth);
                    let router_module = route_table.generate_router_module_build(&prefix);
                    let router_path = out_dir_full.join("__pledge_router.js");
                    std::fs::write(&router_path, &router_module)?;
                    tracing::info!(
                        "  Generated router: {}",
                        pledgepack_core::display_path(&router_path)
                    );
                }
            }

            pb.finish_and_clear();

            // Plugin lifecycle: `generateBundle` sees the fully emitted output,
            // then `buildEnd` closes the build (`buildStart` ran before it).
            if let Some(ref host) = plugin_host {
                host.generate_bundle()?;
                host.build_end()?;
            }

            // Generate edge bundle if configured
            if let Some(ref edge_target) = config.edge_target
                && let Some(target) = edge::EdgeTarget::parse_target(edge_target)
            {
                let out_dir = config.root.join(&config.out_dir);
                let bundle_code = engine.collect_bundle_code()?;
                edge::generate_edge_bundle(target, &bundle_code, None, &out_dir)?;
            }

            let total_ms = profile_start.elapsed().as_millis();

            // Output size, reported to the build webhook.
            let out_dir_full = config.root.join(&config.out_dir);
            let bundle_size: u64 = if out_dir_full.exists() {
                std::fs::read_dir(&out_dir_full)
                    .ok()
                    .map(|entries| {
                        entries
                            .filter_map(|e| e.ok())
                            .filter_map(|e| e.metadata().ok())
                            .map(|m| m.len())
                            .sum()
                    })
                    .unwrap_or(0)
            } else {
                0
            };
            // Send build webhook (#105)
            if config.webhooks.enabled && !config.build.offline {
                let event = pledgepack_core::webhooks::BuildEvent {
                    event: "build.complete".to_string(),
                    success: true,
                    duration_ms: total_ms,
                    modules_built: result.modules_built,
                    modules_cached: result.modules_cached,
                    bundle_size: bundle_size as usize,
                    chunk_count: chunks.len(),
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                    error: None,
                };
                let _ = pledgepack_core::webhooks::send_webhook(&config.webhooks, event)
                    .await
                    .map_err(|e| {
                        tracing::warn!("Webhook delivery failed: {}", e);
                    });
            }

            // Check bundle size budgets (#102)
            if config.budgets.enabled {
                // The files browsers download, not the sources they came from.
                let written: std::collections::BTreeMap<String, serde_json::Value> =
                    std::fs::read(out_dir_full.join("manifest.json"))
                        .ok()
                        .and_then(|t| serde_json::from_slice(&t).ok())
                        .unwrap_or_default();
                let chunk_sizes: Vec<(String, usize)> = written
                    .iter()
                    .filter_map(|(id, entry)| {
                        let file = entry.get("file")?.as_str()?;
                        let size = std::fs::metadata(out_dir_full.join(file)).ok()?.len();
                        Some((id.clone(), size as usize))
                    })
                    .collect();
                let violations = pledgepack_core::budgets::check_budgets(
                    &out_dir_full,
                    &config.budgets,
                    &chunk_sizes,
                )?;

                if !violations.is_empty() {
                    // GitHub Actions annotation format
                    if std::env::var("GITHUB_ACTIONS").is_ok() {
                        print!(
                            "{}",
                            pledgepack_core::budgets::format_github_annotations(&violations)
                        );
                    }
                    // Print violations
                    for v in &violations {
                        println!("  \x1b[31m✗ budget\x1b[0m {}", v.message);
                    }
                    anyhow::bail!("Budget check failed with {} violation(s)", violations.len());
                } else {
                    println!("  \x1b[32m✓ budgets\x1b[0m all within limits");
                }
            }

            // a11y linting (#108)
            if config.a11y.enabled {
                let html_path = config.root.join(&config.out_dir).join("index.html");
                if html_path.exists() {
                    let html_content = std::fs::read_to_string(&html_path)?;
                    let violations = pledgepack_core::a11y::lint_html(&html_content, &config.a11y)?;
                    if !violations.is_empty() {
                        print!("{}", pledgepack_core::a11y::format_violations(&violations));
                        if config.a11y.fail_on_error
                            && violations
                                .iter()
                                .any(|v| v.severity == pledgepack_core::a11y::Severity::Error)
                        {
                            anyhow::bail!("a11y linting failed with {} error(s)", violations.iter().filter(|v| v.severity == pledgepack_core::a11y::Severity::Error).count());
                        }
                    } else {
                        println!("  \x1b[32m✓ a11y\x1b[0m no violations found");
                    }
                }
            }

            // Feature 118: Post-build optimization hooks (sitemap, meta
            // tags). PledgeStack-only (CONTRACT §2, ROADMAP goal 13): a
            // plain build gets no sitemap and no injected meta tags.
            if pledgestack_mode {
                let out_dir_full = config.root.join(&config.out_dir);
                let html_path = out_dir_full.join("index.html");
                let chunk_names: Vec<String> = chunks.iter().map(|c| c.id.clone()).collect();
                let ctx = pledgepack_core::advanced::PostBuildContext {
                    out_dir: out_dir_full.clone(),
                    html_path: if html_path.exists() {
                        Some(html_path)
                    } else {
                        None
                    },
                    chunks: chunk_names,
                    assets: vec![],
                };
                let pb_result = pledgepack_core::advanced::run_post_build_hooks(&ctx)?;
                if pb_result.sitemap_generated {
                    println!("  \x1b[32m✓ post-build\x1b[0m sitemap.xml generated");
                }
                if pb_result.html_modified {
                    println!(
                        "  \x1b[32m✓ post-build\x1b[0m HTML meta tags injected: {} tag(s)",
                        pb_result.meta_tags_added.len()
                    );
                }
                for warning in &pb_result.warnings {
                    println!("  \x1b[33m⚠ post-build\x1b[0m {}", warning);
                }
            }

            // Feature 113: Service worker caching strategies
            if let Some(ref sw_cfg) = config.sw
                && !sw_cfg.caching.is_empty()
            {
                let runtime_rules: Vec<pledgepack_core::service_worker::RuntimeCacheRule> = sw_cfg
                    .caching
                    .iter()
                    .map(|r| pledgepack_core::service_worker::RuntimeCacheRule {
                        pattern: r.pattern.clone(),
                        strategy: match r.strategy.as_str() {
                            "cache-first" => {
                                pledgepack_core::service_worker::CacheStrategy::CacheFirst
                            }
                            "network-first" => {
                                pledgepack_core::service_worker::CacheStrategy::NetworkFirst
                            }
                            "stale-while-revalidate" => {
                                pledgepack_core::service_worker::CacheStrategy::StaleWhileRevalidate
                            }
                            "network-only" => {
                                pledgepack_core::service_worker::CacheStrategy::NetworkOnly
                            }
                            "cache-only" => {
                                pledgepack_core::service_worker::CacheStrategy::CacheOnly
                            }
                            _ => pledgepack_core::service_worker::CacheStrategy::NetworkFirst,
                        },
                    })
                    .collect();
                let sw_config = pledgepack_core::service_worker::ServiceWorkerConfig {
                    cache_name: sw_cfg.cache_name.clone(),
                    precache: vec![],
                    runtime_caching: runtime_rules,
                    offline_fallback: sw_cfg.offline_fallback.clone(),
                    skip_waiting: true,
                    clients_claim: true,
                };
                let sw_code = pledgepack_core::service_worker::generate_service_worker(&sw_config);
                let sw_path = config.root.join(&config.out_dir).join("sw.js");
                std::fs::write(&sw_path, &sw_code)?;
                println!(
                    "  \x1b[32m✓ service worker\x1b[0m {} caching rule(s) → sw.js",
                    sw_cfg.caching.len()
                );
            }

            // #81: SRI (Subresource Integrity) hashes
            // #82: CSP (Content Security Policy) generation
            // ROADMAP goal 37: SRI is on by default — a project without a
            // `security` block gets the defaults (sha384 SRI, no CSP).
            {
                let sec_cfg = &config.security.clone().unwrap_or_default();
                let out_dir_full = config.root.join(&config.out_dir);
                let mut sri_done = false;
                let mut csp_done = false;
                // `index.html` last: `_headers` holds its policy.
                let mut pages: Vec<PathBuf> = html::pages(&config)
                    .iter()
                    .map(|p| out_dir_full.join(&p.output))
                    .collect();
                let index = out_dir_full.join("index.html");
                pages.retain(|p| *p != index);
                pages.push(index);
                for html_path in pages {
                    if sec_cfg.sri && html_path.exists() {
                        let html = std::fs::read_to_string(&html_path)?;
                        let html_with_sri = pledgepack_core::security::inject_sri_into_html_based(
                            &html,
                            &out_dir_full,
                            &sec_cfg.sri_algorithm,
                            &config.base,
                        );
                        std::fs::write(&html_path, &html_with_sri)?;
                        sri_done = true;
                    }

                    if (sec_cfg.csp == "auto" || sec_cfg.csp == "strict-dynamic")
                        && html_path.exists()
                    {
                        let mut html = std::fs::read_to_string(&html_path)?;
                        // Goal 177: one hashed bootstrap loads the scripts.
                        if sec_cfg.csp == "strict-dynamic" {
                            html = pledgepack_core::security::strict_dynamic_bootstrap(&html);
                            std::fs::write(&html_path, &html)?;
                        }
                        // Inline `on*=` handlers can't run under CSP without
                        // 'unsafe-inline' — strict refuses to ship them, other
                        // presets warn loudly (SECURITY-100 goal 8).
                        let handlers = pledgepack_core::security::detect_inline_handlers(&html);
                        if !handlers.is_empty() {
                            let strict = config.is_security_strict();
                            let msg = format!(
                                "inline event handler(s) in emitted HTML: {}",
                                handlers.join(", ")
                            );
                            if strict {
                                anyhow::bail!(
                                    "Build refused (security preset 'strict'): {msg}. \
                                 Move handlers into a bundled script — inline \
                                 handlers require 'unsafe-inline' and defeat the CSP."
                                );
                            }
                            eprintln!("  \x1b[33m⚠\x1b[0m {}", msg);
                        }
                        let csp = pledgepack_core::security::generate_csp_from_build_based(
                            &html,
                            &out_dir_full,
                            sec_cfg,
                            &config.base,
                        );
                        // `_headers` only applies on Netlify-style hosts — also
                        // embed the policy as a <meta> tag so it works anywhere.
                        let html_with_csp = pledgepack_core::security::inject_csp_meta(&html, &csp);
                        if html_with_csp != html {
                            std::fs::write(&html_path, &html_with_csp)?;
                        }
                        tracing::info!("CSP generated: {}", csp);
                        csp_done = true;
                    }
                }
                if sri_done {
                    println!("  \x1b[32m✓ SRI\x1b[0m integrity hashes injected into HTML");
                }
                if csp_done {
                    println!("  \x1b[32m✓ CSP\x1b[0m _headers file + <meta> fallback generated");
                }
            }

            // Compressed copies, once no later step changes a file they copy
            // (meta tags, sw.js, SRI and CSP all edit the output).
            if config.compress_gzip || config.compress_brotli {
                let compress_start = std::time::Instant::now();
                let out_dir = config.root.join(&config.out_dir);
                if out_dir.exists() {
                    let stats = compression::compress_directory(
                        &out_dir,
                        config.compress_gzip,
                        config.compress_brotli,
                    )?;
                    if stats.files_compressed > 0 {
                        println!(
                            "  \x1b[32m✓\x1b[0m Compressed {} files (gzip: {:.1}KB, brotli: {:.1}KB)",
                            stats.files_compressed,
                            stats.gzipped_bytes as f64 / 1024.0,
                            stats.brotli_bytes as f64 / 1024.0,
                        );
                    }
                }
                let compress_ms = compress_start.elapsed().as_millis();
                tracing::info!("Compression: {}ms", compress_ms);
            }

            // CONTRACT §4–§6: PledgeStack route manifest v2, JS budgets,
            // inline-script check and the diagnostics file (exit 3 on errors).
            if pledgestack_mode {
                let out_dir_abs = config.root.join(&config.out_dir);
                let out_dir_abs = out_dir_abs.canonicalize().unwrap_or(out_dir_abs);
                let mut async_chunk_of = std::collections::BTreeMap::new();
                let chunk_files: std::collections::BTreeMap<String, serde_json::Value> =
                    std::fs::read_to_string(out_dir_abs.join("manifest.json"))
                        .ok()
                        .and_then(|t| serde_json::from_str(&t).ok())
                        .unwrap_or_default();
                for c in emit_chunks.iter().filter(|c| c.is_async) {
                    let Some(file) = chunk_files
                        .get(&c.id)
                        .and_then(|v| v.get("file"))
                        .and_then(|v| v.as_str())
                    else {
                        continue;
                    };
                    for m in &c.modules {
                        if let Some(module) = engine.modules().get(m) {
                            let p = module.path.canonicalize().unwrap_or(module.path.clone());
                            async_chunk_of.insert(p, file.to_string());
                        }
                    }
                }
                let module_paths: Vec<PathBuf> =
                    engine.modules().values().map(|m| m.path.clone()).collect();
                let config_file = cli_config_path
                    .clone()
                    .or_else(|| PledgeConfig::find_config_file(&config.root));
                let warnings = contract::post_emit(contract::PostEmit {
                    config: &config,
                    config_file: config_file.as_deref(),
                    policy: policy.as_ref(),
                    policy_bytes: policy_bytes.as_deref(),
                    graph: graph_report.as_ref(),
                    emit: contract::EmitInfo {
                        out_dir: out_dir_abs,
                        async_chunk_of,
                        module_paths,
                    },
                })?;
                for w in &warnings {
                    eprintln!("  \x1b[33m⚠ {}\x1b[0m {}", w.code, w.message);
                }
                println!(
                    "  \x1b[32m✓ pledgestack\x1b[0m __pledge_ps_manifest.json (schema v2) written"
                );
            }

            // Post-build secret re-scan: the emit-time scan runs before sw.js,
            // the SRI-rewritten index.html, and the CSP _headers file exist —
            // re-scan now so files written by post-build steps are verified too.
            // The files are final from here on.
            let sizes = {
                let out_dir = config.root.join(&config.out_dir);
                std::thread::spawn(move || output_files(&out_dir))
            };
            let finished = unchanged.map(|unchanged| {
                unchanged.look_again(pledgepack_core::unchanged::Built {
                    read: engine.read_files(),
                    modules: engine.modules().values().map(|m| m.path.clone()).collect(),
                    also: Vec::new(),
                    owned: vec![config.root.join(&config.out_dir)],
                    files: Some(config.root.join("pledge-env.d.ts"))
                        .filter(|p| config.env_dts && p.is_file())
                        .into_iter()
                        .collect(),
                    shared: Vec::new(),
                    report: serde_json::Value::Null,
                })
            });
            if config
                .security
                .as_ref()
                .map(|s| s.secret_scan)
                .unwrap_or(true)
            {
                let _p = pledgepack_core::profile::phase("finish_secret_scan");
                engine.scan_emitted_for_secrets(&config.root.join(&config.out_dir))?;
            }

            // Signed output manifest (SECURITY-100 goal 10) — every emitted
            // file is sha256'd into dist/.pledge-manifest.json; with
            // PLEDGE_DIST_SIGN_KEY set it's Ed25519-signed for `verify-dist`.
            {
                let out_dir_full = config.root.join(&config.out_dir);
                let provenance: &[pledgepack_core::security::PluginProvenance] = plugin_host
                    .as_ref()
                    .map(|h| h.plugin_provenance())
                    .unwrap_or(&[]);
                match pledgepack_core::security::write_dist_manifest(
                    &out_dir_full,
                    &config,
                    provenance,
                ) {
                    Ok(true) => println!(
                        "  \x1b[32m✓ manifest\x1b[0m .pledge-manifest.json written + signed"
                    ),
                    Ok(false) => println!(
                        "  \x1b[32m✓ manifest\x1b[0m .pledge-manifest.json written \
                         (unsigned — set PLEDGE_DIST_SIGN_KEY to sign)"
                    ),
                    Err(e) => tracing::warn!("failed to write dist manifest: {}", e),
                }
            }

            if config.profile {
                println!("  \x1b[32m✓\x1b[0m Build profile:\n");
                let mut profile_table = comfy_table::Table::new();
                profile_table
                    .load_preset(comfy_table::presets::UTF8_FULL)
                    .apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS)
                    .set_content_arrangement(comfy_table::ContentArrangement::Dynamic);
                profile_table
                    .set_header(vec!["Phase", "Time (ms)"])
                    .add_row(vec!["Parse + Transform", &result.duration_ms.to_string()])
                    .add_row(vec!["Optimize", &optimize_ms.to_string()])
                    .add_row(vec!["Emit", &emit_ms.to_string()])
                    .add_row(vec!["Total", &total_ms.to_string()]);
                println!("{}\n", profile_table);
            } else {
                println!(
                    "  \x1b[32m✓\x1b[0m Built {} modules ({} cached) in {}ms\n",
                    result.modules_built, result.modules_cached, total_ms
                );
            }
            let output = {
                let _p = pledgepack_core::profile::phase("finish_sizes");
                sizes
                    .join()
                    .unwrap_or_else(|_| output_files(&config.root.join(&config.out_dir)))
            };
            print_output_files(&config, &output);
            let data = serde_json::json!({
                "output": output.iter().map(|(file, bytes, gzip)| serde_json::json!({
                    "file": file, "bytes": bytes, "gzip": gzip,
                })).collect::<Vec<_>>(),
                "out_dir": pledgepack_core::display_path(&config.root.join(&config.out_dir)),
                "manifest_schema_version": if pledgestack_mode { serde_json::json!(2) } else { serde_json::Value::Null },
                "modules": result.modules_built,
                "modules_cached": result.modules_cached,
                "duration_ms": total_ms as u64,
            });
            json_out::set_data(data.clone());
            // ROADMAP-2 goal 127: identical copies are bundled once; a
            // package bundled in several versions is reported.
            let duplicates = engine.duplicate_package_versions();
            if let Some(finished) = finished {
                let _phase = pledgepack_core::profile::phase("remember_build");
                let warned = redact::warned() || !duplicates.is_empty();
                finished.remember((!warned).then_some(data));
            }
            for (name, versions) in duplicates {
                let list = versions
                    .iter()
                    .map(|(v, dir)| {
                        let dir = dir.strip_prefix(&config.root).unwrap_or(dir);
                        format!("{v} ({})", pledgepack_core::normalize_path(dir))
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                eprintln!(
                    "  \x1b[33m⚠\x1b[0m Package {name} is bundled in {} versions: {list}",
                    versions.len()
                );
            }
        }

        Commands::Preview {
            port,
            host,
            out_dir,
        } => {
            serve_static("preview", port, host, out_dir, &config).await?;
        }

        Commands::Init {
            force,
            use_framework,
        } => {
            let root = config.root.as_path();
            let framework_override = use_framework.clone();

            // Check if pledge.config.ts already exists
            let config_exists = root.join("pledge.config.ts").exists()
                || root.join("pledge.config.js").exists()
                || root.join("pledge.config.json").exists()
                || root.join("pledge.json").exists();

            if config_exists && !force {
                println!("\n  \x1b[33mpledge config already exists\x1b[0m\n");
                println!("  Use \x1b[36mpledgepack init --force\x1b[0m to overwrite\n");
                return Ok(());
            }

            // Detect project framework
            let detection = detect::detect_project(root);

            let framework_name =
                use_framework.unwrap_or_else(|| detection.framework.as_str().to_string());

            println!("\n  \x1b[36mpledgepack init\x1b[0m — adding Pledgepack to your project\n");
            println!("  \x1b[90mDetected:\x1b[0m");
            println!("    Framework:      {}", framework_name);
            println!(
                "    TypeScript:     {}",
                if detection.typescript { "yes" } else { "no" }
            );
            println!(
                "    CSS:            {}",
                detection.css_preprocessor.as_str()
            );
            println!("    Package mgr:    {}", detection.package_manager.as_str());
            println!("    Build tool:     {}", detection.build_tool.as_str());
            println!("    Entry:          {}", detection.entry_file);
            println!();

            // Interactive confirm if in a TTY
            if std::io::IsTerminal::is_terminal(&std::io::stdin()) && !force {
                let proceed = inquire::Confirm::new("Proceed with these settings?")
                    .with_default(true)
                    .prompt();
                match proceed {
                    Ok(true) => {}
                    Ok(false) => {
                        println!("\n  \x1b[33mCancelled.\x1b[0m\n");
                        return Ok(());
                    }
                    Err(_) => {}
                }
            }

            // Generate config. When the project already has a Vite / webpack /
            // CRA / Next config its settings (port, alias, outDir, define, ...)
            // are carried over — the same mapping `pledge migrate` uses.
            let config_path = root.join("pledge.config.ts");
            let config_content = match migrate::migrate_config(root) {
                Ok(mut migrated) => {
                    if let Some(fw) = &framework_override {
                        migrate::set_top_level(
                            &mut migrated.config,
                            "framework",
                            serde_json::json!(fw),
                        );
                        migrated.config_content = migrate::render_config_ts(&migrated.config);
                    }
                    std::fs::write(&config_path, &migrated.config_content)?;
                    println!(
                        "  \x1b[32m✓\x1b[0m Created pledge.config.ts (settings migrated from {})",
                        migrated.source_file
                    );
                    for field in &migrated.migrated_fields {
                        println!("      \x1b[90m{}\x1b[0m", field);
                    }
                    for warning in &migrated.warnings {
                        println!("      \x1b[33m! {}\x1b[0m", warning);
                    }
                    migrated.config_content
                }
                Err(_) => {
                    let mut content = detect::generate_config(&detection);
                    if let Some(fw) = &framework_override {
                        content = content.replacen(
                            &format!("framework: '{}'", detection.framework.pledge_framework()),
                            &format!("framework: '{}'", fw),
                            1,
                        );
                    }
                    std::fs::write(&config_path, &content)?;
                    println!("  \x1b[32m✓\x1b[0m Created pledge.config.ts");
                    content
                }
            };
            let _ = config_content;

            // TypeScript projects need a tsconfig.json.
            if detection.typescript && !root.join("tsconfig.json").exists() {
                ensure_tsconfig(root, detection.framework.pledge_framework())?;
                println!("  \x1b[32m✓\x1b[0m Created tsconfig.json");
            }

            // Add dev/build/preview scripts without touching existing ones,
            // and report only what actually changed.
            let pkg_path = root.join("package.json");
            if pkg_path.exists() {
                let pkg_content = std::fs::read_to_string(&pkg_path)?;
                match detect::add_missing_scripts(
                    &pkg_content,
                    &[
                        ("dev", "pledgepack dev"),
                        ("build", "pledgepack build"),
                        ("preview", "pledgepack preview"),
                    ],
                ) {
                    Some(patch) => {
                        // Also declare pledgepack as a devDependency so the
                        // scripts resolve without a global install.
                        let version = format!("^{}", env!("CARGO_PKG_VERSION"));
                        let with_dep = detect::add_missing_entries(
                            &patch.text,
                            "devDependencies",
                            &[("pledgepack", &version)],
                        );
                        let (text, dep_added) = match with_dep {
                            Some(dp) => (dp.text, !dp.added.is_empty()),
                            None => (patch.text.clone(), false),
                        };
                        if !patch.added.is_empty() || dep_added {
                            std::fs::write(&pkg_path, &text)?;
                            if !patch.added.is_empty() {
                                println!(
                                    "  \x1b[32m✓\x1b[0m Added package.json scripts: {}",
                                    patch.added.join(", ")
                                );
                            }
                            if dep_added {
                                println!(
                                    "  \x1b[32m✓\x1b[0m Added devDependency: pledgepack {}",
                                    version
                                );
                            }
                        }
                        for (name, existing) in &patch.kept {
                            println!(
                                "  \x1b[90m•\x1b[0m Kept existing script \"{}\": \"{}\" (not overwritten)",
                                name, existing
                            );
                        }
                    }
                    None => println!(
                        "  \x1b[33m!\x1b[0m Could not update package.json scripts (unexpected format) — add \"dev\": \"pledgepack dev\" and \"build\": \"pledgepack build\" manually"
                    ),
                }
            }

            // Update .gitignore
            let gitignore_path = root.join(".gitignore");
            let gitignore = if gitignore_path.exists() {
                std::fs::read_to_string(&gitignore_path).unwrap_or_default()
            } else {
                String::new()
            };

            let mut new_gitignore = gitignore.clone();
            for entry in [".pledge/", "pledge-env.d.ts"] {
                if !new_gitignore.contains(entry) {
                    if !new_gitignore.is_empty() && !new_gitignore.ends_with('\n') {
                        new_gitignore.push('\n');
                    }
                    new_gitignore.push_str(entry);
                    new_gitignore.push('\n');
                }
            }
            if new_gitignore != gitignore {
                std::fs::write(&gitignore_path, &new_gitignore)?;
                println!("  \x1b[32m✓\x1b[0m Updated .gitignore");
            }

            // Create .env if it doesn't exist
            let env_path = root.join(".env");
            if !env_path.exists() {
                std::fs::write(
                    &env_path,
                    "# Pledge environment variables\nPLEDGE_APP_NAME=My App\n",
                )?;
                println!("  \x1b[32m✓\x1b[0m Created .env");
            }

            // Create index.html if it doesn't exist
            let html_path = root.join("index.html");
            if !html_path.exists() {
                let project_name = std::path::Path::new(".")
                    .canonicalize()
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                    .unwrap_or_else(|| "My App".to_string());
                std::fs::write(
                    &html_path,
                    html::generate_default_html(&detection.entry_file, &project_name),
                )?;
                println!("  \x1b[32m✓\x1b[0m Created index.html");
            }

            println!("\n  \x1b[90mNext steps:\x1b[0m");
            println!("    {}", detection.package_manager.install_cmd());
            println!(
                "    {} pledgepack dev\n",
                detection.package_manager.dev_cmd()
            );
        }

        Commands::Doctor => {
            println!("\n  \x1b[36mpledgepack doctor\x1b[0m — running diagnostics...\n");

            let root = std::path::Path::new(".");
            let report = doctor::run_diagnostics(root, &config);
            json_out::set_data(serde_json::json!({
                "checks": report.checks.iter().map(|c| serde_json::json!({
                    "category": c.category.label().to_lowercase(),
                    "status": format!("{:?}", c.status).to_lowercase(),
                    "name": c.name,
                    "message": c.message,
                    "suggestion": c.suggestion,
                })).collect::<Vec<_>>(),
                "summary": {
                    "passed": report.summary.passed,
                    "warnings": report.summary.warnings,
                    "failed": report.summary.failed,
                    "info": report.summary.info,
                },
            }));

            // Group by category
            let categories = [
                doctor::DiagnosticCategory::Config,
                doctor::DiagnosticCategory::Dependencies,
                doctor::DiagnosticCategory::Performance,
                doctor::DiagnosticCategory::Project,
                doctor::DiagnosticCategory::Security,
            ];

            for category in &categories {
                let checks: Vec<&doctor::DiagnosticCheck> = report
                    .checks
                    .iter()
                    .filter(|c| &c.category == category)
                    .collect();

                if checks.is_empty() {
                    continue;
                }

                println!("  \x1b[1m{}\x1b[0m", category.label());
                for check in checks {
                    print!("    {} {} ", check.status.icon(), check.name);
                    if check.status == doctor::DiagnosticStatus::Pass {
                        println!("\x1b[90m{}\x1b[0m", check.message);
                    } else {
                        println!("{}", check.message);
                    }
                    if let Some(ref suggestion) = check.suggestion {
                        println!("       \x1b[36m→ {}\x1b[0m", suggestion);
                    }
                }
                println!();
            }

            // Summary
            println!("  \x1b[1mSummary\x1b[0m");
            println!(
                "    {} passed, {} warnings, {} failed, {} info",
                report.summary.passed,
                report.summary.warnings,
                report.summary.failed,
                report.summary.info,
            );

            if report.summary.failed > 0 {
                println!(
                    "\n  \x1b[31m{} issue(s) need attention\x1b[0m\n",
                    report.summary.failed
                );
            } else if report.summary.warnings > 0 {
                println!(
                    "\n  \x1b[33m{} warning(s) — project should work but consider fixing\x1b[0m\n",
                    report.summary.warnings
                );
            } else {
                println!("\n  \x1b[32mAll checks passed!\x1b[0m\n");
            }

            // #83: Dependency vulnerability scanning
            println!("  \x1b[1mSecurity Audit\x1b[0m");
            let vulns = pledgepack_core::security::scan_vulnerabilities(root);
            println!(
                "{}",
                pledgepack_core::security::format_vulnerability_report(&vulns)
            );
            println!();

            // #84: License compliance checking
            println!("  \x1b[1mLicense Compliance\x1b[0m");
            let licenses = pledgepack_core::security::scan_licenses(root);
            if licenses.is_empty() {
                println!("  \x1b[90m— no node_modules found (run npm install first)\x1b[0m");
            } else {
                let result = pledgepack_core::security::check_license_compliance(
                    &licenses,
                    &[],                      // no whitelist by default
                    &["GPL-3.0", "AGPL-3.0"], // blacklist copyleft by default
                );
                println!(
                    "{}",
                    pledgepack_core::security::format_license_report(&result)
                );
            }
            println!();
        }

        Commands::Migrate { dry_run } => {
            println!("\n  \x1b[36mpledgepack migrate\x1b[0m — migrating config to Pledgepack\n");

            let root = config.root.as_path();
            match migrate::migrate_config(root) {
                Ok(result) => {
                    println!("  \x1b[90mSource:\x1b[0m detected {}\n", result.source_file);

                    if !result.migrated_fields.is_empty() {
                        println!("  \x1b[32mMigrated fields:\x1b[0m");
                        for field in &result.migrated_fields {
                            println!("    • {}", field);
                        }
                    }

                    if !result.warnings.is_empty() {
                        println!("\n  \x1b[33mWarnings:\x1b[0m");
                        for warning in &result.warnings {
                            println!("    • {}", warning);
                        }
                    }

                    if dry_run {
                        println!("\n  \x1b[90mDry run — no files written\x1b[0m");
                        println!("\n  \x1b[1mGenerated pledge.config.ts:\x1b[0m\n");
                        println!("{}", result.config_content);
                    } else {
                        let out_path = root.join("pledge.config.ts");
                        if out_path.exists() {
                            let backup = root.join("pledge.config.ts.bak");
                            std::fs::copy(&out_path, &backup)?;
                            println!(
                                "  \x1b[90mExisting pledge.config.ts backed up to pledge.config.ts.bak\x1b[0m"
                            );
                        }
                        std::fs::write(&out_path, &result.config_content)?;
                        println!("\n  \x1b[32m✓\x1b[0m Written to pledge.config.ts\n");
                        println!(
                            "  \x1b[90mNext: update package.json scripts to use `pledgepack dev` / `pledgepack build`\x1b[0m\n"
                        );
                    }
                }
                Err(_) if retired_keys > 0 => {
                    println!(
                        "\n  \x1b[32m✓\x1b[0m Config updated; no other bundler config to migrate\n"
                    );
                }
                Err(e) => {
                    eprintln!("\n  \x1b[31m✗\x1b[0m {}\n", e);
                    eprintln!(
                        "  \x1b[90mSupported: vite.config.{{ts,js,mjs}}, webpack.config.{{ts,js,cjs,mjs}}, config-overrides.js, next.config.{{ts,js,mjs}}\x1b[0m\n"
                    );
                    anyhow::bail!("Migration failed: {}", e);
                }
            }
        }

        Commands::Config => {
            println!("\n  \x1b[36mpledge config\x1b[0m — validating configuration\n");

            let mut problems = 0usize;
            let mut json_issues: Vec<serde_json::Value> = Vec::new();
            let mut json_file: Option<String> = None;

            // Validate the config file's *raw* object (not the deserialized
            // struct, which has already dropped any key it did not recognise).
            let config_file = match cli_config_path.as_ref() {
                Some(p) => Some(p.clone()),
                None => PledgeConfig::find_config_file(&config.root),
            };
            match config_file {
                Some(config_path) => {
                    let content = std::fs::read_to_string(&config_path)?;
                    json_file = Some(pledgepack_core::display_path(&config_path));
                    match PledgeConfig::raw_config_value(&content, &config_path) {
                        Some(json) => {
                            // Unknown keys come from the JSON schema via
                            // `config_issues` (find_unknown_fields at load);
                            // value checks (ports, frameworks, ...) come from
                            // the validator — the schema is the single source
                            // of truth for which fields exist.
                            let mut errors = config_issues.clone();
                            errors.extend(config_validate::validate_config_values(&json));
                            json_issues = errors
                                .iter()
                                .map(|e| {
                                    serde_json::json!({
                                        "field": e.field,
                                        "message": e.message,
                                        "suggestion": e.suggestion,
                                    })
                                })
                                .collect();
                            if errors.is_empty() {
                                println!("  \x1b[32m✓\x1b[0m Config is valid — no issues found\n");
                            } else {
                                problems += errors.len();
                                let label = if strict { "error" } else { "warning" };
                                println!(
                                    "  \x1b[33m{} config issue(s) found ({}s in {}):\x1b[0m\n",
                                    errors.len(),
                                    label,
                                    pledgepack_core::display_path(&config_path)
                                );
                                print!("{}", config_validate::format_errors(&errors));
                            }
                        }
                        None => {
                            println!(
                                "  \x1b[33m⚠\x1b[0m Could not read {} statically — check its syntax\n",
                                pledgepack_core::display_path(&config_path)
                            );
                        }
                    }
                }
                None => {
                    println!("  \x1b[33m⚠\x1b[0m No config file found — using defaults\n");
                    println!("  \x1b[90mRun `pledgepack init` to generate a config file\x1b[0m\n");
                }
            }

            let entry_guidance = config_validate::missing_entry_guidance(&config);
            json_out::set_data(serde_json::json!({
                "config_file": json_file,
                "issues": json_issues,
                "entry_missing": entry_guidance.is_some(),
                "effective": {
                    "entry": &config.entry,
                    "framework": serde_json::to_value(config.framework)?,
                    "out_dir": pledgepack_core::display_path(&config.out_dir),
                    "dev_server": { "host": &config.dev_server.host, "port": config.dev_server.port },
                    "hmr": config.dev_server.hmr,
                    "source_maps": config.source_maps,
                    "cache": { "enabled": config.cache.enabled, "dir": pledgepack_core::display_path(&config.cache.dir) },
                    "plugins": config.plugins.len(),
                },
            }));
            if let Some(g) = &entry_guidance {
                eprintln!("  \x1b[31m✗\x1b[0m {}\n", g);
            }

            // Show current effective config
            println!("  \x1b[1mCurrent configuration:\x1b[0m\n");
            println!("    Entry:          {:?}", config.entry);
            println!("    Framework:      {:?}", config.framework);
            println!(
                "    Out dir:        {}",
                pledgepack_core::display_path(&config.out_dir)
            );
            println!(
                "    Dev server:     {}:{}",
                config.dev_server.host, config.dev_server.port
            );
            println!(
                "    HMR:            {}",
                if config.dev_server.hmr {
                    "enabled"
                } else {
                    "disabled"
                }
            );
            println!(
                "    Source maps:    {}",
                if config.source_maps {
                    "enabled"
                } else {
                    "disabled"
                }
            );
            println!(
                "    Cache:          {} ({})",
                if config.cache.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                pledgepack_core::display_path(&config.cache.dir)
            );
            println!("    Env prefix:     {:?}", config.env_prefix);
            println!("    Plugins:        {} configured", config.plugins.len());
            if let Some(ref edge) = config.edge_target {
                println!("    Edge target:    {}", edge);
            }
            println!();

            if entry_guidance.is_some() {
                anyhow::bail!("Config is missing an entry point");
            }
            if strict && problems > 0 {
                anyhow::bail!("{} config issue(s) found (strict mode)", problems);
            }
        }

        Commands::Serve {
            port,
            host,
            out_dir,
        } => {
            serve_static("serve", port, host, out_dir, &config).await?;
        }

        Commands::Cache { action } => match action {
            CacheAction::Clear => {
                let cache_dir = config.cache.dir.clone();
                json_out::set_data(serde_json::json!({
                    "cache_dir": pledgepack_core::display_path(&cache_dir),
                    "cleared": cache_dir.exists(),
                }));
                if cache_dir.exists() {
                    refuse_unsafe_cache_dir(&cache_dir, &config.root)?;
                    std::fs::remove_dir_all(&cache_dir)?;
                    println!(
                        "\n  \x1b[32m✓\x1b[0m Cache cleared: {}\n",
                        pledgepack_core::display_path(&cache_dir)
                    );
                } else {
                    println!("\n  \x1b[90mCache directory does not exist\x1b[0m\n");
                }
            }
            CacheAction::Stats => {
                let cache_dir = config.cache.dir.clone();
                if cache_dir.exists() {
                    let entries = std::fs::read_dir(&cache_dir)?
                        .filter_map(|e| e.ok())
                        .count();
                    json_out::set_data(serde_json::json!({
                        "cache_dir": pledgepack_core::display_path(&cache_dir),
                        "exists": true,
                        "entries": entries,
                    }));
                    println!(
                        "\n  Cache: {}\n  Entries: {}\n",
                        pledgepack_core::display_path(&cache_dir),
                        entries
                    );
                } else {
                    json_out::set_data(serde_json::json!({
                        "cache_dir": pledgepack_core::display_path(&cache_dir),
                        "exists": false,
                        "entries": 0,
                    }));
                    println!("\n  \x1b[90mNo cache directory\x1b[0m\n");
                }
            }
            CacheAction::RotateKey => {
                let cache_dir = config.root.join(&config.cache.dir);
                let report = pledgepack_cache::rotate_local_integrity_key(&cache_dir)?;
                json_out::set_data(serde_json::json!({
                    "cache_dir": pledgepack_core::display_path(&cache_dir),
                    "invalidated": report.invalidated.len(),
                }));
                println!(
                    "\n  \x1b[32m✓\x1b[0m New cache key for {}\n  Invalidated {} file(s) signed with the old key\n",
                    pledgepack_core::display_path(&cache_dir),
                    report.invalidated.len()
                );
            }
        },

        Commands::Bench {
            baseline,
            threshold,
        } => {
            println!("\n  \x1b[36mpledgepack bench\x1b[0m — benchmarking build performance\n");

            config.mode = pledgepack_core::config::BuildMode::Production;

            let runs = 5;
            let mut times: Vec<u128> = Vec::new();

            for i in 0..runs {
                // Clear in-memory cache between runs by creating a new engine
                // (disk cache stays warm to measure incremental performance)
                let mut engine = BuildEngine::new(Arc::new(config.clone()));
                let result = engine.build().await?;

                let ms = result.duration_ms;
                times.push(ms);

                println!(
                    "  Run {}/{}: {} modules ({} cached) in {}ms",
                    i + 1,
                    runs,
                    result.modules_built,
                    result.modules_cached,
                    ms
                );
            }

            // Calculate statistics
            times.sort();
            let min = times.first().unwrap_or(&0);
            let max = times.last().unwrap_or(&0);
            let avg: u128 = times.iter().sum::<u128>() / times.len() as u128;
            let median = times[times.len() / 2];

            println!("\n  \x1b[32mBenchmark Results\x1b[0m ({} runs)\n", runs);

            let mut bench_table = comfy_table::Table::new();
            bench_table
                .load_preset(comfy_table::presets::UTF8_FULL)
                .apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS)
                .set_content_arrangement(comfy_table::ContentArrangement::Dynamic);
            bench_table
                .set_header(vec!["Metric", "Time (ms)"])
                .add_row(vec!["Min", &min.to_string()])
                .add_row(vec!["Max", &max.to_string()])
                .add_row(vec!["Avg", &avg.to_string()])
                .add_row(vec!["Median", &median.to_string()]);
            println!("{}", bench_table);
            println!();

            // Performance regression detection (#103)
            if let Some(ref baseline_ref) = baseline {
                let threshold = threshold.unwrap_or(10.0);
                let report = pledgepack_core::bench::compare_with_baseline(
                    &config.root,
                    baseline_ref,
                    median,
                    threshold,
                )?;

                if let Some(ref r) = report {
                    println!("{}", r.format());
                } else {
                    println!(
                        "  \x1b[32m✓ No regression\x1b[0m baseline={} median={}ms",
                        baseline_ref, median
                    );
                }
            }

            // Record benchmark result
            let git_ref = std::process::Command::new("git")
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| "current".to_string());

            let _ = pledgepack_core::bench::record_bench(
                &config.root,
                &git_ref,
                median,
                times.len(),
                0,
            );
        }

        Commands::Analyze {
            port,
            graph,
            manifest,
            out,
        } => {
            let json = cli.json;
            // ROADMAP-2 goal 192: the report of a CONTRACT-V3 build, from
            // its manifest v3, raw and brotli.
            if let Some(manifest) = manifest {
                let report = pledgepack_core::bundle_report::report_from_manifest(&manifest)?;
                if json {
                    json_out::set_data(serde_json::to_value(&report)?);
                    return Ok(());
                }
                let out = out.unwrap_or_else(|| {
                    manifest
                        .parent()
                        .unwrap_or(std::path::Path::new("."))
                        .join("bundle-report.html")
                });
                std::fs::write(&out, pledgepack_core::bundle_report::render_html(&report))?;
                println!(
                    "  \x1b[32m✓\x1b[0m bundle report: {} ({} files, {} routes; {} bytes raw, {} brotli)",
                    pledgepack_core::display_path(&out),
                    report.files.len(),
                    report.routes.len(),
                    report.totals.raw,
                    report.totals.brotli
                );
                return Ok(());
            }
            println!("\n  \x1b[36mpledgepack analyze\x1b[0m — analyzing bundle...\n");

            // Same build + analysis as `pledge why` (production, minified).
            let (_engine, analysis) = pledgepack_core::analyzer::build_and_analyze(&config).await?;
            let html_output = if graph {
                // Generate interactive dependency graph (#104)
                let cycles = pledgepack_core::analyzer::detect_circular_deps(&analysis);
                if !cycles.is_empty() {
                    println!(
                        "  \x1b[33m⚠ {} circular dependency(s) detected:\x1b[0m",
                        cycles.len()
                    );
                    for cycle in &cycles {
                        println!("    \x1b[31m{}\x1b[0m", cycle.join(" → "));
                    }
                    println!();
                }
                pledgepack_core::analyzer::generate_dependency_graph_html(&analysis)
            } else {
                pledgepack_core::analyzer::generate_analysis_html(&analysis)
            };

            println!(
                "  \x1b[32m✓\x1b[0m {}\n",
                pledgepack_core::analyzer::format_size_summary(&analysis)
            );
            let root = pledgepack_core::normalize_path(&config.root) + "/";
            let mut largest: Vec<_> = analysis.modules.iter().collect();
            largest.sort_by(|a, b| {
                (b.transformed_size.cmp(&a.transformed_size)).then_with(|| a.path.cmp(&b.path))
            });
            for m in largest.iter().take(10) {
                println!(
                    "  {}  \x1b[90m{}\x1b[0m",
                    m.path.strip_prefix(&root).unwrap_or(&m.path),
                    pledgepack_core::analyzer::format_module_sizes(m)
                );
            }
            if let Some(out) = out {
                std::fs::write(&out, html_output)?;
                println!(
                    "\n  \x1b[32m✓\x1b[0m Report: {}\n",
                    pledgepack_core::display_path(&out)
                );
                return Ok(());
            }
            // A script or CI job has nobody to open a page.
            if port.is_none() && !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                println!("\n  \x1b[90m--out <file> writes the full report as a page\x1b[0m\n");
                return Ok(());
            }

            let app = axum::Router::new().route(
                "/",
                axum::routing::get(
                    move || async move { axum::response::Html(html_output.clone()) },
                ),
            );

            let listener = match (
                tokio::net::TcpListener::bind(("127.0.0.1", port.unwrap_or(4200))).await,
                port,
            ) {
                (Ok(listener), _) => listener,
                // Nobody asked for 4200.
                (Err(_), None) => tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?,
                (Err(e), Some(port)) => anyhow::bail!("Cannot listen on port {port}: {e}"),
            };
            println!(
                "\n  \x1b[90mAnalysis server: http://localhost:{}\x1b[0m\n",
                listener.local_addr()?.port()
            );
            axum::serve(listener, app).await?;
        }

        Commands::Test {
            pattern,
            watch,
            ui,
            visual,
            update_baselines,
        } => {
            #[cfg(feature = "extras")]
            {
                println!("\n  \x1b[36mpledgepack test\x1b[0m — running tests...\n");

                // `-p` overrides the configured `test.include` patterns.
                let include: Vec<String> = match &pattern {
                    Some(p) => vec![p.clone()],
                    None if config.test.include.is_empty() => {
                        vec!["**/*.{test,spec}.{js,ts,jsx,tsx}".to_string()]
                    }
                    None => config.test.include.clone(),
                };
                let pattern = include.join(", ");

                // Search the whole project (tests/, __tests__/, src/, ...), not
                // just src/; the build output directory is never entered.
                let test_files = pledgepack_core::config::discover_test_files(
                    &config.root,
                    &include,
                    &config.test.exclude,
                    &[config.out_dir.clone()],
                );

                if test_files.is_empty() {
                    println!(
                        "  \x1b[33mNo test files found matching: {}\x1b[0m\n",
                        pattern
                    );
                    return Ok(());
                }

                println!("  Found {} test file(s)\n", test_files.len());

                let mut all_summaries: Vec<(
                    String,
                    pledgepack_js_plugin_host::test_runner::TestSummary,
                )> = Vec::new();
                let mut total_passed = 0;
                let mut total_failed = 0;
                let mut total_skipped = 0;

                for test_file in &test_files {
                    let rel = pledgepack_core::normalize_path(
                        test_file.strip_prefix(&config.root).unwrap_or(test_file),
                    );

                    let summary =
                        match pledgepack_js_plugin_host::test_runner::run_test_file_with_config(
                            test_file,
                            &config.test,
                            &config.root,
                            &config,
                        ) {
                            Ok(s) => s,
                            Err(e) => {
                                eprintln!("  \x1b[31m✗\x1b[0m {} — error: {}", rel, e);
                                total_failed += 1;
                                continue;
                            }
                        };

                    if summary.results.is_empty() {
                        println!("  \x1b[90m○ {} (no tests)\x1b[0m", rel);
                        total_skipped += 1;
                        continue;
                    }

                    // Print suite header
                    if !summary.results.is_empty() {
                        println!("\n  \x1b[90m{}\x1b[0m", rel);
                    }

                    for result in &summary.results {
                        let suite_label = if result.suite.is_empty() {
                            String::new()
                        } else {
                            format!(" \x1b[90m{}\x1b[0m ›", result.suite)
                        };

                        match result.status {
                            pledgepack_js_plugin_host::test_runner::TestStatus::Passed => {
                                println!(
                                    "    \x1b[32m✓\x1b[0m{} {} \x1b[90m({}ms)\x1b[0m",
                                    suite_label, result.name, result.duration_ms
                                );
                            }
                            pledgepack_js_plugin_host::test_runner::TestStatus::Failed => {
                                println!("    \x1b[31m✗\x1b[0m{} {}", suite_label, result.name);
                                if let Some(err) = &result.error {
                                    println!("      \x1b[31m  {}\x1b[0m", err);
                                }
                            }
                            pledgepack_js_plugin_host::test_runner::TestStatus::Skipped => {
                                println!(
                                    "    \x1b[90m○\x1b[0m{} {} \x1b[90m(skipped)\x1b[0m",
                                    suite_label, result.name
                                );
                            }
                        }
                    }

                    total_passed += summary.passed;
                    total_failed += summary.failed;
                    total_skipped += summary.skipped;
                    all_summaries.push((rel, summary));
                }

                println!(
                    "\n  \x1b[32mTests:\x1b[0m  {} passed, {} skipped, {} failed\n",
                    total_passed, total_skipped, total_failed
                );

                // Coverage report
                if config.test.coverage {
                    println!(
                        "  \x1b[90mCoverage report ({}):\x1b[0m",
                        config.test.coverage_reporter
                    );
                    println!(
                        "  \x1b[90m  Coverage data collected from {} file(s)\x1b[0m\n",
                        all_summaries.len()
                    );
                }

                // #75: Visual regression testing
                if visual {
                    println!(
                        "  \x1b[36mVisual regression testing\x1b[0m — screenshot comparison\n"
                    );

                    let vr_config = pledgepack_extras::visual_regression::VisualRegressionConfig {
                        enabled: true,
                        update_baselines,
                        ..Default::default()
                    };

                    // Use dev server port for capturing screenshots
                    let port = config.dev_server.port;

                    match pledgepack_extras::visual_regression::run_visual_tests(&vr_config, port) {
                        Ok(report) => {
                            print!(
                                "\n{}",
                                pledgepack_extras::visual_regression::format_visual_report(&report)
                            );

                            if report.failed > 0 {
                                // Generate HTML report
                                let html =
                                pledgepack_extras::visual_regression::generate_visual_html_report(
                                    &report,
                                );
                                let report_path =
                                    config.root.join(".pledge").join("visual-report.html");
                                std::fs::create_dir_all(
                                    report_path.parent().unwrap_or(&config.root),
                                )?;
                                std::fs::write(&report_path, &html)?;
                                println!(
                                    "  \x1b[90mVisual report: {}\x1b[0m\n",
                                    pledgepack_core::display_path(&report_path)
                                );

                                if !update_baselines {
                                    anyhow::bail!(
                                        "Visual regression: {} page(s) failed",
                                        report.failed
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("  \x1b[31m✗ Visual regression failed: {}\x1b[0m\n", e);
                        }
                    }
                }

                // Exit non-zero when tests fail so CI can detect failures.
                // Watch and UI modes keep running instead of exiting.
                if total_failed > 0 && !watch && !ui {
                    anyhow::bail!("{} test(s) failed", total_failed);
                }

                if watch {
                    println!("  \x1b[90mWatch mode — press Ctrl+C to exit\x1b[0m\n");
                    use notify::{EventKind, RecursiveMode, Watcher, recommended_watcher};
                    use std::sync::mpsc::channel;
                    use std::time::{Duration, Instant};

                    let (tx, rx) = channel::<notify::Result<notify::Event>>();
                    let mut watcher =
                        recommended_watcher(move |res: notify::Result<notify::Event>| {
                            let _ = tx.send(res);
                        })?;
                    // Watch each top-level directory that holds a test file (a
                    // recursive watch of the project root would include
                    // node_modules).
                    let mut watch_roots: Vec<PathBuf> = Vec::new();
                    for f in &test_files {
                        let rel = f.strip_prefix(&config.root).unwrap_or(f);
                        let mut comps = rel.components();
                        let first = comps.next();
                        let target = match (first, comps.next()) {
                            (Some(c), Some(_)) => config.root.join(c.as_os_str()),
                            _ => config.root.clone(),
                        };
                        if !watch_roots.contains(&target) {
                            watch_roots.push(target);
                        }
                    }
                    for w in &watch_roots {
                        let mode = if *w == config.root {
                            RecursiveMode::NonRecursive
                        } else {
                            RecursiveMode::Recursive
                        };
                        watcher.watch(w, mode)?;
                    }

                    let debounce_ms = Duration::from_millis(300);
                    let mut last_change: Option<Instant> = None;

                    loop {
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(Ok(event)) => {
                                let is_relevant = matches!(
                                    event.kind,
                                    EventKind::Modify(_)
                                        | EventKind::Create(_)
                                        | EventKind::Remove(_)
                                );
                                if !is_relevant {
                                    continue;
                                }
                                let has_src = event.paths.iter().any(|p| {
                                    let s = p.to_string_lossy();
                                    !s.contains("node_modules")
                                        && !s.contains(".pledge")
                                        && !s.contains("target")
                                });
                                if has_src {
                                    last_change = Some(Instant::now());
                                }
                            }
                            Ok(Err(e)) => {
                                tracing::warn!("Watch error: {}", e);
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                if let Some(last) = last_change
                                    && last.elapsed() >= debounce_ms
                                {
                                    println!(
                                        "\n  \x1b[36mpledgepack test\x1b[0m — re-running tests...\n"
                                    );
                                    total_passed = 0;
                                    total_failed = 0;
                                    total_skipped = 0;
                                    for test_file in &test_files {
                                        let rel = pledgepack_core::normalize_path(
                                            test_file
                                                .strip_prefix(&config.root)
                                                .unwrap_or(test_file),
                                        );
                                        let summary = match pledgepack_js_plugin_host::test_runner::run_test_file_with_config(
                                            test_file,
                                            &config.test,
                                            &config.root,
                                            &config,
                                        ) {
                                            Ok(s) => s,
                                            Err(e) => {
                                                eprintln!("  \x1b[31m✗\x1b[0m {} — error: {}", rel, e);
                                                total_failed += 1;
                                                continue;
                                            }
                                        };
                                        for result in &summary.results {
                                            match result.status {
                                                pledgepack_js_plugin_host::test_runner::TestStatus::Passed => {
                                                    println!("  \x1b[32m✓\x1b[0m {} › {}", result.suite, result.name);
                                                }
                                                pledgepack_js_plugin_host::test_runner::TestStatus::Failed => {
                                                    println!("  \x1b[31m✗\x1b[0m {} › {}", result.suite, result.name);
                                                    if let Some(err) = &result.error {
                                                        println!("    \x1b[31m{}\x1b[0m", err);
                                                    }
                                                }
                                                pledgepack_js_plugin_host::test_runner::TestStatus::Skipped => {
                                                    println!("  \x1b[90m○\x1b[0m {} › {} (skipped)", result.suite, result.name);
                                                }
                                            }
                                        }
                                        total_passed += summary.passed;
                                        total_failed += summary.failed;
                                        total_skipped += summary.skipped;
                                    }
                                    println!(
                                        "\n  \x1b[32mTests:\x1b[0m  {} passed, {} skipped, {} failed\n",
                                        total_passed, total_skipped, total_failed
                                    );
                                    last_change = None;
                                }
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                break;
                            }
                        }
                    }
                }

                if ui {
                    println!("  \x1b[36mUI mode\x1b[0m — generating test report...\n");

                    let html = pledgepack_js_plugin_host::test_runner::generate_html_report(
                        &all_summaries,
                    );
                    let report_path = config.root.join(".pledge").join("test-report.html");
                    std::fs::create_dir_all(report_path.parent().unwrap_or(&config.root))?;
                    std::fs::write(&report_path, &html)?;

                    println!(
                        "  \x1b[32m✓\x1b[0m Test report written to {}\n",
                        pledgepack_core::display_path(&report_path)
                    );

                    // Serve the report on a local server
                    let ui_port = 5174;
                    let html_output = html.clone();
                    let app = axum::Router::new().route(
                        "/",
                        axum::routing::get(move || async move {
                            axum::response::Html(html_output.clone())
                        }),
                    );

                    let addr = format!("127.0.0.1:{}", ui_port);
                    println!("  \x1b[90mTest UI running at http://{}\x1b[0m\n", addr);

                    // Auto-open browser
                    #[cfg(target_os = "windows")]
                    std::process::Command::new("cmd")
                        .args(["/C", "start", "", &format!("http://{}", addr)])
                        .spawn()
                        .ok();

                    let listener = tokio::net::TcpListener::bind(&addr).await?;
                    axum::serve(listener, app).await?;
                }
            }
            #[cfg(not(feature = "extras"))]
            {
                let _ = (&config, pattern, watch, ui, visual, update_baselines);
                return Err(extras_not_built("test"));
            }
        }

        Commands::GenerateEnvTypes => {
            println!(
                "\n  \x1b[36mpledge generate-env-types\x1b[0m — generating .d.ts for import.meta.env\n"
            );

            let env = EnvVars::load(&config.root, config.mode, &config.env_prefix);
            let dts_path = env.write_dts(&config.root, &config.env_prefix)?;
            json_out::set_data(serde_json::json!({
                "file": pledgepack_core::normalize_path(&dts_path),
            }));

            println!(
                "  \x1b[32m✓\x1b[0m Generated {}\n",
                pledgepack_core::normalize_path(&dts_path)
            );
        }

        Commands::Completions { shell_arg, shell } => {
            use clap::CommandFactory;
            use clap_complete::Shell;

            let shell_name = match shell_arg.or(shell) {
                Some(s) => s,
                None if !std::io::IsTerminal::is_terminal(&std::io::stdin()) => {
                    anyhow::bail!(
                        "No shell given. Usage: pledgepack completions <bash|zsh|fish|powershell|elvish>"
                    );
                }
                None => {
                    let options = vec!["bash", "zsh", "fish", "powershell", "elvish"];
                    let ans = inquire::Select::new("Select shell", options).prompt();
                    match ans {
                        Ok(s) => s.to_string(),
                        Err(_) => {
                            println!("\n  \x1b[33mCancelled.\x1b[0m\n");
                            return Ok(());
                        }
                    }
                }
            };

            let shell_enum = match shell_name.as_str() {
                "bash" => Shell::Bash,
                "zsh" => Shell::Zsh,
                "fish" => Shell::Fish,
                "powershell" | "pwsh" => Shell::PowerShell,
                "elvish" => Shell::Elvish,
                other => {
                    anyhow::bail!(
                        "Unknown shell: {}. Supported shells: bash, zsh, fish, powershell, elvish",
                        other
                    );
                }
            };

            let mut cmd = Cli::command();
            // The npm bin is `pledgepack` — completions must complete that name.
            let bin_name = "pledgepack";
            // Banner goes to stderr so `pledgepack completions bash > file` is a
            // clean, sourceable script.
            eprintln!(
                "\n  \x1b[36mpledgepack completions\x1b[0m — generating {} completions\n",
                shell_name
            );
            if json_out::active() {
                let mut script: Vec<u8> = Vec::new();
                clap_complete::generate(shell_enum, &mut cmd, bin_name, &mut script);
                json_out::set_data(serde_json::json!({
                    "shell": shell_name,
                    "script": String::from_utf8_lossy(&script),
                }));
            } else {
                clap_complete::generate(shell_enum, &mut cmd, bin_name, &mut std::io::stdout());
            }
            eprintln!(
                "\n  \x1b[32m✓\x1b[0m Add the output to your shell's completion directory or source it in your rc file.\n"
            );
        }

        Commands::Manpages { output } => {
            use clap::CommandFactory;

            let out_dir = output.unwrap_or_else(|| PathBuf::from("."));
            std::fs::create_dir_all(&out_dir)?;

            let cmd = Cli::command();
            // The npm bin is `pledgepack` — man pages are generated for that name.
            let bin_name = "pledgepack";

            println!(
                "\n  \x1b[36mpledgepack manpages\x1b[0m — generating man pages in {}\n",
                pledgepack_core::display_path(&out_dir)
            );

            // Generate main man page
            let man = clap_mangen::Man::new(cmd.clone());
            let mut buffer: Vec<u8> = Vec::new();
            man.render(&mut buffer)?;
            let man_path = out_dir.join(format!("{}.1", bin_name));
            std::fs::write(&man_path, &buffer)?;
            let mut written = vec![pledgepack_core::display_path(&man_path)];
            println!(
                "  \x1b[32m✓\x1b[0m {}",
                pledgepack_core::display_path(&man_path)
            );

            // Generate subcommand man pages
            for sub in cmd.get_subcommands() {
                let name = sub.get_name();
                let sub_man = clap_mangen::Man::new(sub.clone());
                let mut sub_buffer: Vec<u8> = Vec::new();
                if sub_man.render(&mut sub_buffer).is_ok() {
                    let sub_path = out_dir.join(format!("{}-{}.1", bin_name, name));
                    if std::fs::write(&sub_path, &sub_buffer).is_ok() {
                        written.push(pledgepack_core::display_path(&sub_path));
                        println!(
                            "  \x1b[32m✓\x1b[0m {}",
                            pledgepack_core::display_path(&sub_path)
                        );
                    }
                }
            }

            println!(
                "\n  \x1b[32m✓\x1b[0m Man pages generated. Install to /usr/local/share/man/man1/\n"
            );
            json_out::set_data(serde_json::json!({ "files": written }));
        }

        Commands::Schema { output } => {
            let schema = pledgepack_core::generate_config_schema()?;
            let pretty = serde_json::to_string_pretty(&schema)?;

            if let Some(path) = output {
                std::fs::write(&path, &pretty)?;
                json_out::set_data(serde_json::json!({
                    "output": pledgepack_core::display_path(&path),
                }));
                println!(
                    "  \x1b[32m✓\x1b[0m JSON Schema written to {}",
                    pledgepack_core::display_path(&path)
                );
            } else if json_out::active() {
                json_out::set_data(serde_json::json!({ "schema": schema }));
            } else {
                println!("{}", pretty);
            }
        }

        Commands::Playground { port } => {
            #[cfg(feature = "extras")]
            {
                let port = port.unwrap_or(8080);
                println!("\n  \x1b[36mpledge playground\x1b[0m — interactive transform REPL\n");
                pledgepack_extras::playground::serve_playground(port)?;
            }
            #[cfg(not(feature = "extras"))]
            {
                let _ = (&config, port);
                return Err(extras_not_built("playground"));
            }
        }

        Commands::Plugin { action } => match action {
            PluginAction::Search { query } => {
                println!("\n  \x1b[36mpledge plugin search\x1b[0m — searching npm registry...\n");
                let q = query.as_deref();
                match pledgepack_core::plugin_registry::search_plugins(q) {
                    Ok(plugins) => {
                        if plugins.is_empty() {
                            println!("  \x1b[33mNo plugins found\x1b[0m\n");
                        } else {
                            println!("  \x1b[32mFound {} plugin(s):\x1b[0m\n", plugins.len());
                            print!(
                                "{}",
                                pledgepack_core::plugin_registry::format_plugin_list(&plugins)
                            );
                        }
                    }
                    Err(e) => {
                        anyhow::bail!("Search failed: {}", e);
                    }
                }
            }
            PluginAction::Install { name, dev } => {
                println!("\n  \x1b[36mpledge plugin install\x1b[0m\n");
                if let Err(e) = pledgepack_core::plugin_registry::install_plugin(&name, dev) {
                    anyhow::bail!("Install failed: {}", e);
                }
            }
            PluginAction::Lock => {
                if config.plugins.is_empty() {
                    println!("No plugins configured; nothing to lock.");
                } else {
                    let path = pledgepack_core::plugin_lock::write_plugin_lock(
                        &config.root,
                        &config.plugins,
                    )?;
                    println!(
                        "  \x1b[32m✓\x1b[0m pinned {} plugin(s) in {}",
                        config.plugins.len(),
                        path.display()
                    );
                }
            }
            PluginAction::List => {
                println!("\n  \x1b[36mpledge plugin list\x1b[0m — installed plugins\n");
                let root = std::path::Path::new(".");
                match pledgepack_core::plugin_registry::list_installed_plugins(root) {
                    Ok(plugins) => {
                        if plugins.is_empty() {
                            println!("  \x1b[90mNo plugins installed\x1b[0m\n");
                        } else {
                            print!(
                                "{}",
                                pledgepack_core::plugin_registry::format_plugin_list(&plugins)
                            );
                        }
                    }
                    Err(e) => {
                        anyhow::bail!("{}", e);
                    }
                }
            }
            PluginAction::Create {
                name,
                description,
                author,
            } => {
                println!("\n  \x1b[36mpledge plugin create\x1b[0m — scaffolding new plugin\n");

                let opts = pledgepack_core::plugin_template::PluginTemplateOptions {
                    name: name.clone(),
                    description: description
                        .unwrap_or_else(|| format!("PledgePack plugin: {}", name)),
                    author: author.unwrap_or_else(|| "Your Name".to_string()),
                    hooks: pledgepack_core::plugin_template::PluginHook::all(),
                };

                let out_dir = std::path::PathBuf::from(&name);
                match pledgepack_core::plugin_template::scaffold_plugin(&opts, &out_dir) {
                    Ok(()) => {
                        println!(
                            "  \x1b[32m✓\x1b[0m Plugin scaffolded: {}\n",
                            pledgepack_core::display_path(&out_dir)
                        );
                        println!("  \x1b[90mcd {} && npx pledgepack dev\x1b[0m\n", name);
                    }
                    Err(e) => {
                        anyhow::bail!("Failed: {}", e);
                    }
                }
            }
            PluginAction::Docs { file, output } => {
                println!("\n  \x1b[36mpledge plugin docs\x1b[0m — generating API docs\n");

                let source = match std::fs::read_to_string(&file) {
                    Ok(s) => s,
                    Err(e) => {
                        anyhow::bail!(
                            "Cannot read {}: {}",
                            pledgepack_core::display_path(&file),
                            e
                        );
                    }
                };

                match pledgepack_core::plugin_docs::generate_plugin_docs(&source) {
                    Ok(docs) => {
                        let markdown = pledgepack_core::plugin_docs::render_markdown(&docs);
                        if let Some(out_path) = output {
                            std::fs::write(&out_path, &markdown)?;
                            println!(
                                "  \x1b[32m✓\x1b[0m Docs written to {}\n",
                                pledgepack_core::display_path(&out_path)
                            );
                        } else {
                            println!("{}", markdown);
                        }
                    }
                    Err(e) => {
                        anyhow::bail!("Failed: {}", e);
                    }
                }
            }
            PluginAction::Sign {
                file,
                identity,
                secret_key,
                key,
                capabilities,
                wasi_preopens,
                wasi_limits,
            } => {
                // Key resolution order (goal 37): explicit --key name →
                // --secret-key → env var → the keyring's single entry.
                let key = if let Some(n) = key {
                    Some(pledgepack_core::plugin_registry::load_keyring_key(&n)?)
                } else if let Some(k) =
                    secret_key.or_else(|| std::env::var("PLEDGEPACK_PLUGIN_SIGNING_KEY").ok())
                {
                    Some(k)
                } else {
                    pledgepack_core::plugin_registry::default_keyring_key()?
                };
                let Some(key) = key else {
                    anyhow::bail!(
                        "No signing key — pass --secret-key, --key <name>, set \
                         PLEDGEPACK_PLUGIN_SIGNING_KEY, or save one with \
                         `pledgepack plugin keygen --save <name>`"
                    );
                };
                let caps: Vec<pledgepack_core::plugin_system::PluginCapability> = capabilities
                    .iter()
                    .map(|c| pledgepack_core::plugin_system::PluginCapability::parse(c))
                    .collect();
                // SECURITY-100 goals 41–43: WASM sandbox policy fields the
                // sidecar can declare — preopens and per-plugin limit
                // overrides the WASM host enforces at load time.
                let mut wasm_policy = pledgepack_core::plugin_system::WasmSidecarPolicy {
                    preopens: wasi_preopens,
                    ..Default::default()
                };
                for kv in &wasi_limits {
                    let (k, v) = kv.split_once('=').ok_or_else(|| {
                        anyhow::anyhow!("--wasi-limit expects key=value, got {kv:?}")
                    })?;
                    let value: u64 = v.trim().parse().map_err(|_| {
                        anyhow::anyhow!(
                            "--wasi-limit value must be a non-negative integer, got {v:?}"
                        )
                    })?;
                    match k.trim() {
                        "fuel_per_call" => wasm_policy.limits.fuel_per_call = Some(value),
                        "lifetime_fuel" => wasm_policy.limits.lifetime_fuel = Some(value),
                        "memory_bytes" => wasm_policy.limits.memory_bytes = Some(value),
                        "table_elements" => wasm_policy.limits.table_elements = Some(value),
                        other => anyhow::bail!(
                            "unknown --wasi-limit key {other:?} (expected fuel_per_call, \
                             lifetime_fuel, memory_bytes, or table_elements)"
                        ),
                    }
                }
                match pledgepack_core::plugin_registry::sign_plugin(
                    &file,
                    &identity,
                    &key,
                    &caps,
                    &wasm_policy,
                ) {
                    Ok(sidecar) => {
                        println!(
                            "  \x1b[32m✓\x1b[0m Signed {} → {}",
                            pledgepack_core::display_path(&file),
                            pledgepack_core::display_path(&sidecar)
                        );
                        println!(
                            "  \x1b[90m→\x1b[0m Consumers must add `\"{identity}\": \"<public-key>\"` \
                             to plugin_security.trusted_keys for this plugin to load\n"
                        );
                    }
                    Err(e) => {
                        anyhow::bail!("Failed: {}", e);
                    }
                }
            }
            PluginAction::Keygen { save } => {
                let (secret, public) = pledgepack_core::plugin_registry::generate_signing_key();
                println!("\n  \x1b[36mPlugin signing keypair\x1b[0m (keep the secret private)\n");
                println!("  public key:  {public}\n");
                if let Some(name) = save {
                    let path = pledgepack_core::plugin_registry::save_keyring_key(&name, &secret)?;
                    println!(
                        "  \x1b[32m✓\x1b[0m secret key saved to {} (mode 0600)",
                        pledgepack_core::display_path(&path)
                    );
                    println!(
                        "  \x1b[90m→\x1b[0m Sign with `pledgepack plugin sign <file> --identity <id> --key {name}`"
                    );
                } else {
                    println!("  secret key:  {secret}");
                    println!(
                        "  \x1b[90m→\x1b[0m Save it: `pledgepack plugin keygen --save <name>`, then sign with --key <name>"
                    );
                }
                println!("  \x1b[90m→\x1b[0m Consumers trust via plugin_security.trusted_keys\n");
            }
            PluginAction::Revoke { public_key } => {
                let path = pledgepack_core::plugin_registry::revoke_public_key(&public_key)?;
                println!(
                    "  \x1b[32m✓\x1b[0m Revoked {} → {}\n  \x1b[90m→\x1b[0m Verifiers reject this key from now on, even if still in trusted_keys\n",
                    &public_key[..public_key.len().min(16)],
                    pledgepack_core::display_path(&path)
                );
            }
        },

        Commands::Why { module } => {
            println!(
                "\n  \x1b[36mpledge why\x1b[0m — analyzing why '{}' is in the bundle\n",
                module
            );

            // Same build + analysis as `pledge analyze` (production, minified),
            // so both commands report identical sizes for the same project.
            let (_engine, analysis) = pledgepack_core::analyzer::build_and_analyze(&config).await?;
            let chains = pledgepack_core::analyzer::find_import_chains(&analysis, &module);

            // Paths as the project writes them.
            let root = pledgepack_core::normalize_path(&config.root) + "/";
            let short = |path: &str| path.strip_prefix(&root).unwrap_or(path).to_string();
            if chains.is_empty() {
                let files: Vec<String> = analysis.modules.iter().map(|m| short(&m.path)).collect();
                let stems: Vec<&str> = files
                    .iter()
                    .filter_map(|f| f.rsplit('/').next()?.split('.').next())
                    .collect();
                let wanted = module.rsplit('/').next().unwrap_or(&module);
                let wanted = wanted.split('.').next().unwrap_or(wanted);
                let near = config_validate::find_closest_match(wanted, &stems)
                    .and_then(|stem| {
                        files.iter().find(|f| {
                            f.rsplit('/').next().and_then(|n| n.split('.').next()) == Some(&stem)
                        })
                    })
                    .map(|f| format!(" Did you mean {f}?"))
                    .unwrap_or_default();
                anyhow::bail!("'{module}' is not in the bundle.{near}");
            }
            for (i, chain) in chains.iter().enumerate() {
                println!("  \x1b[90mChain #{}:\x1b[0m", i + 1);
                for (j, mod_name) in chain.iter().enumerate() {
                    let color = if j == 0 { 36 } else { 90 };
                    println!("  \x1b[{color}m→\x1b[0m {}", short(mod_name));
                }
                println!();
            }
            // Sizes of the matched module(s), labelled raw / minified / gzip.
            let needle = module.to_lowercase();
            for m in analysis
                .modules
                .iter()
                .filter(|m| m.path.to_lowercase().contains(&needle))
            {
                println!(
                    "  \x1b[90m{}\x1b[0m  {}",
                    short(&m.path),
                    pledgepack_core::analyzer::format_module_sizes(m)
                );
            }
            println!(
                "\n  \x1b[90mBundle: {}\x1b[0m\n",
                pledgepack_core::analyzer::format_size_summary(&analysis)
            );
        }

        Commands::Clean { deep } => {
            println!("\n  \x1b[36mpledgepack clean\x1b[0m — cleaning build artifacts...\n");
            let root = config.root.clone();
            let out_dir = root.join(&config.out_dir);
            let mut dirs_to_clean = vec![
                root.join(".pledge"),
                root.join(".pledge-cache"),
                root.join("node_modules/.pledge-cache"),
                root.join(&config.cache.dir),
            ];
            // `dist` only when a build of ours made it.
            let dist = root.join("dist");
            if dist
                .join(pledgepack_core::security::DIST_MANIFEST_NAME)
                .is_file()
            {
                dirs_to_clean.push(dist);
            }
            // A build refuses such a folder too: it holds sources.
            match pledgepack_core::engine::ensure_safe_out_dir(&out_dir, &config) {
                Ok(()) => dirs_to_clean.push(out_dir),
                Err(e) => eprintln!("  \x1b[33m⚠\x1b[0m {e}"),
            }
            if deep {
                dirs_to_clean.push(root.join("node_modules/.cache"));
            }
            for dir in &dirs_to_clean {
                if dir.is_dir() {
                    let shown =
                        pledgepack_core::display_path(dir.strip_prefix(&root).unwrap_or(dir));
                    println!("  \x1b[90mRemoving {shown}...\x1b[0m");
                    if let Err(e) = std::fs::remove_dir_all(dir) {
                        eprintln!("  \x1b[33m⚠\x1b[0m Failed to remove {shown}: {e}");
                    }
                }
            }
            println!("\n  \x1b[32m✓\x1b[0m Done.\n");
        }

        Commands::Update { version } => {
            println!("\n  \x1b[36mpledgepack update\x1b[0m — checking for updates...\n");

            let target_version = version.unwrap_or_else(|| "latest".to_string());
            // `pledgepack@{version}` becomes an npm spec — a URL
            // (`pledgepack@https://evil/x.tgz`) or flag-like value must not
            // reach the package manager.
            let valid_spec = !target_version.is_empty()
                && target_version.len() <= 64
                && target_version.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '^' | '~')
                });
            if !valid_spec {
                anyhow::bail!(
                    "Invalid version '{}': expected a semver version or dist-tag like `latest`, `1.2.3`, `beta.2`",
                    target_version
                );
            }

            // Check if installed via npm (global). On Windows `npm` is a
            // `npm.cmd` batch shim — `Command::new("npm")` can't resolve it,
            // so spell the extension out (std routes .cmd through cmd.exe).
            let npm_bin = if cfg!(target_os = "windows") {
                "npm.cmd"
            } else {
                "npm"
            };
            let npm_result = std::process::Command::new(npm_bin)
                .args(["list", "-g", "pledgepack", "--depth=0"])
                .output();

            if let Ok(output) = npm_result
                && output.status.success()
            {
                println!("  \x1b[90mUpdating via npm...\x1b[0m");
                // ROADMAP goal 86 / SECURITY-100 #88: the update path makes
                // postinstall's cosign check mandatory — no signature, no
                // update (a plain `npm install` keeps it best-effort).
                let mut cmd = std::process::Command::new(npm_bin);
                cmd.args(["install", "-g", &format!("pledgepack@{}", target_version)]);
                for (k, v) in SELF_UPDATE_ENV {
                    cmd.env(k, v);
                }
                let status = cmd.status();
                if status.as_ref().is_ok_and(|s| s.success()) {
                    // ROADMAP-2 goal 175: the binary being replaced checks
                    // that the new archive is in a trusted transparency log.
                    let root = std::process::Command::new(npm_bin)
                        .args(["root", "-g"])
                        .output()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    let pkg_bin = PathBuf::from(root).join("pledgepack").join("bin");
                    let n = verify_installed_release(&pkg_bin).map_err(|e| {
                        anyhow::anyhow!(
                            "pledgepack@{target_version} was installed but failed the transparency-log check: {e:#}. \
                             Do not run it; reinstall a release whose inclusion verifies"
                        )
                    })?;
                    println!("  \x1b[32m✓\x1b[0m transparency log: {n} archive(s) included");
                    println!(
                        "\n  \x1b[32m✓\x1b[0m Updated to pledgepack@{}\n",
                        target_version
                    );
                } else {
                    // A failed install must not exit 0: scripts and CI rely on it.
                    let why = match &status {
                        Ok(s) => s.to_string(),
                        Err(e) => e.to_string(),
                    };
                    anyhow::bail!(
                        "npm install -g pledgepack@{target_version} failed ({why}); try it manually"
                    );
                }
                return Ok(());
            }

            // Fallback: suggest manual update
            println!("  \x1b[33m⚠\x1b[0m Could not determine installation method.\n");
            println!("  \x1b[90mTo update manually:\x1b[0m");
            println!("    npm:    npm install -g pledgepack@{}", target_version);
            println!(
                "    source: cargo install --git https://github.com/pledgeandgrow/pledgepack pledgepack-cli\n"
            );
        }

        Commands::Explain { module } => {
            let pol = policy.as_ref().filter(|p| p.is_v2()).ok_or_else(|| {
                anyhow::anyhow!(
                    "`pledge explain` needs a schema_version 2 build policy: \
                     pass --policy <file> (PledgeStack writes .pledge/build-policy.json)"
                )
            })?;
            let x = contract_v3::explain(&config, pol, &module)?;
            if cli.json {
                json_out::set_data(serde_json::to_value(&x)?);
            } else {
                print!("{}", contract_v3::render_explanation(&x));
            }
        }
        Commands::VerifyDist {
            dir,
            against: Some(other),
        } => {
            let dir = dir.unwrap_or_else(|| config.root.join(&config.out_dir));
            let diff = contract::compare_trees(&dir, &other)?;
            json_out::set_data(serde_json::json!({
                "identical": diff.is_empty(),
                "differing_files": &diff,
            }));
            if diff.is_empty() {
                println!(
                    "  \x1b[32m✓\x1b[0m {} and {} are byte-identical",
                    dir.display(),
                    other.display()
                );
            } else {
                for f in &diff {
                    eprintln!("  \x1b[31m✗ differs:\x1b[0m {f}");
                }
                eprintln!("{} file(s) differ", diff.len());
                json_out::finish(
                    "verify-dist",
                    1,
                    Some(serde_json::json!({
                        "kind": "error",
                        "message": format!("{} file(s) differ", diff.len()),
                    })),
                );
                std::process::exit(1);
            }
        }

        Commands::VerifyDist { dir, against: None } => {
            let dir = dir.unwrap_or_else(|| config.root.join(&config.out_dir));
            let report = pledgepack_core::security::verify_dist_manifest(&dir)?;
            json_out::set_data(serde_json::json!({
                "manifest_found": !report.missing_manifest,
                "changed_files": &report.changed_files,
                "missing_files": &report.missing_files,
                "extra_files": &report.extra_files,
                "signature_valid": report.signature_valid,
                "signer_key_id": &report.signer_key_id,
                "errors": &report.errors,
            }));
            let mut failed = false;
            if report.missing_manifest {
                eprintln!(
                    "  \x1b[31m✗\x1b[0m no {} in {}",
                    pledgepack_core::security::DIST_MANIFEST_NAME,
                    dir.display()
                );
                failed = true;
            } else {
                for f in &report.changed_files {
                    eprintln!("  \x1b[31m✗ changed:\x1b[0m {}", f);
                    failed = true;
                }
                for f in &report.missing_files {
                    eprintln!("  \x1b[31m✗ missing:\x1b[0m {}", f);
                    failed = true;
                }
                for f in &report.extra_files {
                    eprintln!("  \x1b[33m⚠ extra (not in manifest):\x1b[0m {}", f);
                }
                match report.signature_valid {
                    Some(true) => match &report.signer_key_id {
                        Some(id) => println!("  \x1b[32m✓\x1b[0m signature valid (key {id})"),
                        None => println!("  \x1b[32m✓\x1b[0m signature valid"),
                    },
                    Some(false) => {
                        eprintln!("  \x1b[31m✗\x1b[0m signature INVALID");
                        failed = true;
                    }
                    None => {
                        eprintln!(
                            "  \x1b[33m⚠\x1b[0m manifest is unsigned — set {} at build time to sign",
                            pledgepack_core::security::DIST_SIGN_KEY_ENV
                        );
                    }
                }
                for e in &report.errors {
                    eprintln!("  \x1b[33m⚠\x1b[0m {}", e);
                }
                if !failed {
                    println!("  \x1b[32m✓\x1b[0m all files verified against manifest");
                }
            }
            if failed {
                anyhow::bail!("dist verification failed for {}", dir.display());
            }
        }

        Commands::Env { action } => match action {
            EnvAction::Audit => env_cmds::env_audit(&config)?,
            EnvAction::Example => env_cmds::env_example(&config)?,
        },

        Commands::Hooks { action } => match action {
            HooksAction::Install => env_cmds::hooks_install(&config.root)?,
            HooksAction::Run => env_cmds::hooks_run(&config.root, &config)?,
        },
    }

    Ok(())
}

/// Point `config` at `root_path` (canonicalised) and anchor its relative
/// output / cache directories to it.
///
/// `--root` may differ from the working directory. The engine writes to
/// `config.out_dir` / `config.cache.dir` as-is (cwd-relative), while the
/// post-build steps join them onto the root — anchoring relative paths to the
/// root once makes both agree.
fn anchor_config_to_root(config: &mut PledgeConfig, root_path: std::path::PathBuf) {
    config.root = std::fs::canonicalize(&root_path).unwrap_or(root_path);
    config.normalize();
    if config.out_dir.is_relative() {
        config.out_dir = config.root.join(&config.out_dir);
    }
    if config.cache.dir.is_relative() {
        config.cache.dir = config.root.join(&config.cache.dir);
    }
}

/// PledgeStack integration: `pledge dev` spawns this binary with
/// `PLEDGEPACK_DEV_TOKEN` set — the token the Node dev proxy attaches to
/// every forwarded request (`X-Pledge-Token`). It always wins over the
/// config file value, and consume-and-remove keeps it out of the process
/// environment the engine scans for envPrefix inlining (the name sits
/// outside the default `PLEDGE_` prefix, but a permissive envPrefix could
/// still catch it).
fn apply_dev_token_env(config: &mut PledgeConfig) {
    if let Ok(tok) = std::env::var("PLEDGEPACK_DEV_TOKEN") {
        if !tok.is_empty() {
            config.dev_server.access_token = Some(tok);
        }
        // SAFETY: called before any env reader other than this one runs —
        // BuildEngine::new in the dev branch is the first env consumer and
        // happens after this removal.
        unsafe { std::env::remove_var("PLEDGEPACK_DEV_TOKEN") };
    }
}

/// Static-file service shared by `pledgepack preview` and `pledgepack serve`:
///
/// * pre-compressed `.br` / `.gz` siblings are served (with the right
///   `Content-Encoding`) to clients that accept them;
/// * SPA fallback: an extensionless navigation route (`/about`, `/users/42`)
///   that is not a file gets `index.html`; a missing asset-like path
///   (`/missing.js`, `/x.map`) is a real 404, never index.html;
/// * dotfiles (`/.env`, `/.git/...`) are never served;
/// * responses carry `X-Content-Type-Options: nosniff`,
///   `Referrer-Policy`, and `Vary: Accept-Encoding` for compressible types;
///   `.map` files are `application/json`.
fn static_site_service(out_dir: &std::path::Path) -> axum::Router {
    let index_path = out_dir.join("index.html");
    let spa_fallback = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let index_path = index_path.clone();
        async move { spa_index_fallback(req, &index_path).await }
    });
    let serve_dir = tower_http::services::ServeDir::new(out_dir)
        .precompressed_gzip()
        .precompressed_br()
        .fallback(spa_fallback);
    axum::Router::new()
        .fallback_service(serve_dir)
        .layer(axum::middleware::from_fn(static_response_headers))
}

/// SECURITY-100 goal 26: `serve`/`preview` are verification tools, not a
/// production server — when bound to a non-loopback address they must not
/// be an open file server. This gate (a) requires an access token via
/// `?token=`, the `X-Pledge-Token` header, or the `__Host-pledge_token`/
/// `pledge_token` cookie, and (b) rejects requests whose `Host` header is
/// not the bound host or a loopback name (DNS-rebinding defense). On a
/// wildcard bind (`0.0.0.0` / `::`) any IP-literal Host is also accepted, so
/// the site can be opened via the machine's LAN IP: a rebinding attack needs
/// an attacker-controlled *name*, and an IP literal can't be one. A valid
/// `?token=` sets the `pledge_token` cookie (HttpOnly, SameSite=Strict,
/// Path=/) so the page's own JS/CSS requests pass the gate too. Returns the
/// token actually in force so the caller can print the gated URL.
fn apply_serve_gate(
    app: axum::Router,
    host: &str,
    configured: Option<String>,
) -> (axum::Router, Option<String>) {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;

    if pledgepack_core::config::is_loopback_host(host) {
        return (app, None);
    }
    let token = configured
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| pledgepack_core::security::generate_random_token(16));
    let expected = std::sync::Arc::new(token);
    let bound_host = host.to_string();
    let wildcard_bind = host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_unspecified());

    let expected_gate = expected.clone();
    let gated = app.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let expected = expected_gate.clone();
            let bound_host = bound_host.clone();
            async move {
                // Host allowlist: the bound host itself or a loopback name —
                // blocks DNS-rebinding via attacker-controlled names resolving
                // to the listen address.
                let host_ok = req
                    .headers()
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .map(|h| {
                        let name = h
                            .rsplit(':')
                            .next()
                            .map_or(h, |rest| h.strip_suffix(&format!(":{rest}")).unwrap_or(h));
                        let bare = name.trim_matches(|c| c == '[' || c == ']');
                        bare.eq_ignore_ascii_case(&bound_host)
                            || matches!(bare, "localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
                            || bare
                                .parse::<std::net::Ipv4Addr>()
                                .is_ok_and(|ip| ip.is_loopback())
                            || (wildcard_bind && bare.parse::<std::net::IpAddr>().is_ok())
                    })
                    .unwrap_or(false);
                if !host_ok {
                    return (StatusCode::FORBIDDEN, "host not allowed").into_response();
                }

                let ct_eq = |a: &str, b: &str| {
                    let (x, y) = (a.as_bytes(), b.as_bytes());
                    let mut diff = x.len() ^ y.len();
                    for i in 0..x.len().max(y.len()) {
                        diff |= (x.get(i).copied().unwrap_or(0) ^ y.get(i).copied().unwrap_or(0))
                            as usize;
                    }
                    diff == 0
                };
                let from_query = req.uri().query().and_then(|q| {
                    q.split('&').find_map(|p| {
                        let (k, v) = p.split_once('=')?;
                        (k == "token").then(|| v.to_string())
                    })
                });
                let from_header = req
                    .headers()
                    .get("x-pledge-token")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let from_cookie = req
                    .headers()
                    .get(header::COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|c| {
                        c.split(';').find_map(|kv| {
                            let (k, v) = kv.trim().split_once('=')?;
                            (k == "pledge_token" || k == "__Host-pledge_token")
                                .then(|| v.to_string())
                        })
                    });
                // Only a valid *query* token issues the cookie (a wrong
                // `?token=` next to a valid header must not).
                let query_ok = from_query
                    .as_deref()
                    .is_some_and(|c| ct_eq(c, expected.as_str()));
                let ok = query_ok
                    || [from_header, from_cookie]
                        .into_iter()
                        .flatten()
                        .any(|c| ct_eq(c.as_str(), expected.as_str()));
                if !ok {
                    return (
                        StatusCode::UNAUTHORIZED,
                        "pledgepack serve: an access token is required on non-loopback binds",
                    )
                        .into_response();
                }
                let mut resp = next.run(req).await;
                // Plain HTTP only (serve/preview have no TLS), so the
                // non-`__Host-` name — the same cookie the dev gate issues.
                if query_ok
                    && let Ok(cookie) = axum::http::HeaderValue::from_str(&format!(
                        "pledge_token={expected}; Path=/; HttpOnly; SameSite=Strict"
                    ))
                {
                    resp.headers_mut().insert(header::SET_COOKIE, cookie);
                }
                resp
            }
        },
    ));
    (gated, Some((*expected).clone()))
}

/// Whether the request path names a file (`/a/b.js`, `/.env`) rather than a
/// navigation route.
fn is_asset_like_path(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|last| last.contains('.'))
}

async fn spa_index_fallback(
    req: axum::extract::Request,
    index_path: &std::path::Path,
) -> axum::response::Response {
    use axum::http::{Method, StatusCode, header};
    use axum::response::IntoResponse;

    let is_read = matches!(*req.method(), Method::GET | Method::HEAD);
    let wants_html = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|a| a.contains("text/html") || a.contains("*/*"));
    if !is_read || !wants_html || is_asset_like_path(req.uri().path()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match tokio::fs::read(index_path).await {
        Ok(bytes) => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            if *req.method() == Method::HEAD {
                Vec::new()
            } else {
                bytes
            },
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Whether a `preview`/`serve` request names a hidden file or directory
/// (`.env`, `.git/config`). The check runs on the percent-decoded path, as
/// `ServeDir` decodes it: on the raw path `/%2eenv` passed and served `.env`.
/// Backslashes count as separators too (Windows reads `\.env` as a segment).
fn preview_path_is_hidden(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            decoded.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8_lossy(&decoded);
    decoded
        .split(['/', '\\'])
        .any(|seg| seg.starts_with('.') && seg != ".well-known")
}

async fn static_response_headers(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;

    let path = req.uri().path().to_string();
    // Hidden files/directories (`.env`, `.git`) are never public.
    let hidden = preview_path_is_hidden(&path);
    let mut res = if hidden {
        StatusCode::NOT_FOUND.into_response()
    } else {
        next.run(req).await
    };

    // Security headers — parity with the PledgeStack Node server's
    // DEFAULT_SECURITY_HEADERS so `pledge serve`/`preview` doesn't silently
    // downgrade the security posture relative to `pledge start`. CSP is
    // intentionally NOT emitted here: the build already injects a <meta>
    // policy (or _headers on hosts that support it), and a blanket header
    // would break apps whose markup relies on inline styles/scripts.
    // HSTS is omitted too — this server is plain HTTP and the header is
    // ignored (and useless) without TLS anyway.
    let headers = res.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        // Explicitly 0 — the legacy XSS auditor created more vectors than it
        // stopped; modern protection is CSP.
        header::X_XSS_PROTECTION,
        HeaderValue::from_static("0"),
    );
    headers.insert(
        header::HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(), geolocation=(), browsing-topics=()"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin-allow-popups"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::HeaderName::from_static("origin-agent-cluster"),
        HeaderValue::from_static("?1"),
    );
    headers.insert(
        header::HeaderName::from_static("x-permitted-cross-domain-policies"),
        HeaderValue::from_static("none"),
    );
    headers.insert(
        header::HeaderName::from_static("x-dns-prefetch-control"),
        HeaderValue::from_static("off"),
    );
    if res.status().is_success() && path.ends_with(".map") {
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let compressible = content_type.starts_with("text/")
        || content_type.contains("json")
        || content_type.contains("javascript")
        || content_type.contains("xml")
        || content_type.contains("wasm");
    if compressible || res.headers().contains_key(header::CONTENT_ENCODING) {
        let has_vary = res.headers().get_all(header::VARY).iter().any(|v| {
            v.to_str()
                .is_ok_and(|s| s.to_ascii_lowercase().contains("accept-encoding") || s == "*")
        });
        if !has_vary {
            res.headers_mut()
                .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
    }
    res
}

#[cfg(test)]
mod tests {
    // PR-100 goal 89: this 3,800+-line entry point —
    // the primary way any user actually interacts with PledgePack — had
    // zero tests before this pass. `Cli`/`Commands`/`PluginAction`/
    // `CacheAction` don't derive `Debug`/`PartialEq`, so these tests match
    // on the parsed variants directly rather than comparing structs, but
    // that's a fine, arguably more precise way to assert "this exact flag
    // combination produces this exact parsed value" anyway.
    use super::*;

    #[test]
    fn preview_hides_dotfiles_however_the_path_is_encoded() {
        for p in [
            "/.env",
            "/%2eenv",
            "/%2Eenv",
            "/%2egit/config",
            "/assets/%2e%67it/x",
            "/a%5c.env",
            "/%2e%2e/secret",
        ] {
            assert!(preview_path_is_hidden(p), "{p}");
        }
        for p in [
            "/",
            "/index.html",
            "/assets/app.2e.js",
            "/.well-known/security.txt",
            "/a%20b.png",
            "/100%",
        ] {
            assert!(!preview_path_is_hidden(p), "{p}");
        }
    }
    use clap::Parser;

    /// ROADMAP-2 goal 166: clap's own consistency checks (unique long
    /// names across global and local flags, valid defaults, …). `init`
    /// once declared a local `--framework` next to the global one, and any
    /// `pledge init --framework x` panicked.
    #[test]
    fn cli_definition_passes_clap_debug_assert() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    /// ROADMAP-2 goal 193: every leaf command has a name for the `--json`
    /// envelope and a documented `data` schema in `docs/cli-json/`.
    #[test]
    fn every_command_has_a_documented_json_schema() {
        use clap::CommandFactory;
        let mut leaves = Vec::new();
        for sub in Cli::command().get_subcommands() {
            if sub.has_subcommands() {
                for s in sub.get_subcommands() {
                    leaves.push(format!("{} {}", sub.get_name(), s.get_name()));
                }
            } else {
                leaves.push(sub.get_name().to_string());
            }
        }
        leaves.retain(|l| l != "help" && !l.ends_with(" help"));
        let mut all: Vec<String> = ALL_COMMANDS.iter().map(|s| s.to_string()).collect();
        leaves.sort();
        all.sort();
        assert_eq!(leaves, all);
        let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/cli-json");
        let envelope: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(docs.join("envelope.schema.json")).unwrap(),
        )
        .unwrap();
        let mut named: Vec<String> = envelope["properties"]["command"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        named.sort();
        assert_eq!(named, all, "envelope.schema.json command enum");
        for c in ALL_COMMANDS {
            let f = docs.join(format!("{}.schema.json", c.replace(' ', "-")));
            let v: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&f).unwrap_or_else(|e| panic!("{}: {e}", f.display())),
            )
            .unwrap();
            assert!(v["title"].as_str().unwrap().contains(c), "{c}");
        }
        // Each parsed command maps to its own name.
        let cli = Cli::try_parse_from(["pledge", "cache", "rotate-key"]).unwrap();
        assert_eq!(command_name(&cli.command), "cache rotate-key");
        let cli = Cli::try_parse_from(["pledge", "explain", "--json", "x.ts"]).unwrap();
        assert!(cli.json);
        assert_eq!(command_name(&cli.command), "explain");
    }

    #[test]
    fn init_takes_a_framework_override_without_shadowing_the_global_flag() {
        let cli =
            Cli::try_parse_from(["pledge", "init", "--force", "--use-framework", "react"]).unwrap();
        match cli.command {
            Commands::Init {
                force,
                use_framework,
            } => {
                assert!(force);
                assert_eq!(use_framework.as_deref(), Some("react"));
            }
            _ => panic!("not init"),
        }
        let cli = Cli::try_parse_from(["pledge", "init", "--framework", "pledgestack"]).unwrap();
        assert!(matches!(
            cli.framework,
            Some(contract::FrameworkFlag::Pledgestack)
        ));
    }

    /// Parse `pledge <args...>` the same way `main()` does (argv[0] is the
    /// program name clap expects but ignores for parsing purposes).
    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let mut full = vec!["pledge"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full)
    }

    // ── Global flags ──────────────────────────────────────────────────

    #[test]
    fn global_root_and_config_flags_are_optional_and_apply_to_subcommands() {
        let cli = parse(&["--root", "/tmp/proj", "--config", "custom.json", "doctor"]).unwrap();
        assert_eq!(cli.root.as_deref().map(|p| p.as_str()), Some("/tmp/proj"));
        assert_eq!(
            cli.config.as_deref().map(|p| p.as_str()),
            Some("custom.json")
        );
        assert!(matches!(cli.command, Commands::Doctor));
    }

    #[test]
    fn global_flags_default_to_none_when_omitted() {
        let cli = parse(&["doctor"]).unwrap();
        assert!(cli.root.is_none());
        assert!(cli.config.is_none());
    }

    #[test]
    fn no_subcommand_is_a_parse_error() {
        // `Commands` is a required subcommand (no #[command(subcommand)]
        // default) — omitting it entirely must fail to parse, not silently
        // pick something.
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn unknown_subcommand_is_a_parse_error() {
        assert!(parse(&["not-a-real-command"]).is_err());
    }

    // ── dev ───────────────────────────────────────────────────────────

    #[test]
    fn dev_defaults_when_no_flags_given() {
        let cli = parse(&["dev"]).unwrap();
        match cli.command {
            Commands::Dev {
                port,
                host,
                open,
                https,
                socket,
                token_file,
            } => {
                assert_eq!(port, None);
                assert_eq!(host, None);
                assert!(!open);
                assert!(!https);
                assert_eq!(socket, None);
                assert_eq!(token_file, None);
            }
            _ => panic!("expected Commands::Dev"),
        }
    }

    #[test]
    fn dev_parses_short_and_long_flags() {
        let cli = parse(&[
            "dev", "-p", "4000", "--host", "0.0.0.0", "--open", "--https",
        ])
        .unwrap();
        match cli.command {
            Commands::Dev {
                port,
                host,
                open,
                https,
                ..
            } => {
                assert_eq!(port, Some(4000));
                assert_eq!(host.as_deref(), Some("0.0.0.0"));
                assert!(open);
                assert!(https);
            }
            _ => panic!("expected Commands::Dev"),
        }
    }

    #[test]
    fn dev_port_must_be_a_valid_u16() {
        assert!(parse(&["dev", "--port", "not-a-number"]).is_err());
        assert!(parse(&["dev", "--port", "99999999"]).is_err()); // exceeds u16::MAX
    }

    // ── build ─────────────────────────────────────────────────────────

    #[test]
    fn build_boolean_flags_default_false() {
        let cli = parse(&["build"]).unwrap();
        match cli.command {
            Commands::Build {
                no_sourcemap,
                profile,
                watch,
                verify,
                type_check,
                check_budgets,
                ..
            } => {
                assert!(!no_sourcemap);
                assert!(profile.is_none());
                assert!(!watch);
                assert!(!verify);
                assert!(!type_check);
                assert!(!check_budgets);
            }
            _ => panic!("expected Commands::Build"),
        }
    }

    #[test]
    fn build_accepts_out_dir_and_env_and_multiple_flags_together() {
        let cli = parse(&[
            "build",
            "--out-dir",
            "dist",
            "--env",
            "staging",
            "--watch",
            "--verify",
            "--type-check",
        ])
        .unwrap();
        match cli.command {
            Commands::Build {
                out_dir,
                env,
                watch,
                verify,
                type_check,
                ..
            } => {
                assert_eq!(out_dir.as_deref().map(|p| p.as_str()), Some("dist"));
                assert_eq!(env.as_deref(), Some("staging"));
                assert!(watch);
                assert!(verify);
                assert!(type_check);
            }
            _ => panic!("expected Commands::Build"),
        }
    }

    // ── removed commands ─────────────────────────────────────────────

    #[test]
    fn removed_commands_get_a_pointer_not_a_parse_error() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let msg = removed_command_error(&args(&["create", "react", "my-app"])).unwrap();
        assert!(msg.contains("npm create pledge-app") && msg.contains("pledgepack init"));
        assert!(removed_command_error(&args(&["--json", "dashboard"])).is_some());
        // `plugin create` is still a command.
        assert!(removed_command_error(&args(&["plugin", "create", "x"])).is_none());
        assert!(parse(&["create"]).is_err());
    }

    // ── why (required positional arg) ────────────────────────────────

    #[test]
    fn why_requires_a_module_argument() {
        assert!(parse(&["why"]).is_err());
        let cli = parse(&["why", "lodash"]).unwrap();
        match cli.command {
            Commands::Why { module } => assert_eq!(module, "lodash"),
            _ => panic!("expected Commands::Why"),
        }
    }

    // ── nested subcommands: cache, plugin ────────────────────────────

    #[test]
    fn cache_requires_an_action_subcommand() {
        assert!(parse(&["cache"]).is_err());
        let cli = parse(&["cache", "clear"]).unwrap();
        match cli.command {
            Commands::Cache { action } => assert!(matches!(action, CacheAction::Clear)),
            _ => panic!("expected Commands::Cache"),
        }
        let cli = parse(&["cache", "stats"]).unwrap();
        match cli.command {
            Commands::Cache { action } => assert!(matches!(action, CacheAction::Stats)),
            _ => panic!("expected Commands::Cache"),
        }
    }

    #[test]
    fn update_checks_transparency_log_inclusion_offline() {
        // ROADMAP-2 goal 175: the update step verifies the installed
        // archive's inclusion proof and signed checkpoint (mocked log).
        use ed25519_dalek::SigningKey;
        let key = SigningKey::from_bytes(&[3u8; 32]);
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("win32-x64");
        std::fs::create_dir_all(&bin).unwrap();
        let archive = bin.join("pledge-x86_64-pc-windows-msvc.zip");
        std::fs::write(&archive, b"release archive").unwrap();
        let bundle = pledgepack_core::transparency::testing::bundle(
            b"release archive",
            2,
            7,
            "log.test/v1",
            &key,
        );
        std::fs::write(
            bin.join("pledge-x86_64-pc-windows-msvc.zip.sigstore.json"),
            &bundle,
        )
        .unwrap();
        use base64::Engine;
        let trusted = format!(
            "log.test/v1={}",
            base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes())
        );
        // SAFETY: test-only env mutation; this test owns the variable.
        unsafe { std::env::set_var(pledgepack_core::transparency::TRUSTED_KEYS_ENV, &trusted) };
        assert_eq!(verify_installed_release(tmp.path()).unwrap(), 1);
        // A swapped archive fails; so does an install with no bundle.
        std::fs::write(&archive, b"swapped archive").unwrap();
        assert!(verify_installed_release(tmp.path()).is_err());
        unsafe { std::env::remove_var(pledgepack_core::transparency::TRUSTED_KEYS_ENV) };
        std::fs::write(&archive, b"release archive").unwrap();
        assert!(
            verify_installed_release(tmp.path()).is_err(),
            "no trusted log must fail closed"
        );
        let empty = tempfile::tempdir().unwrap();
        assert!(verify_installed_release(empty.path()).is_err());
    }

    #[test]
    fn self_update_requires_signatures() {
        assert!(SELF_UPDATE_ENV.contains(&("PLEDGE_REQUIRE_SIGNATURE", "1")));
        // bin/postinstall.js honours exactly this variable.
        let post = include_str!("../../../bin/postinstall.js");
        assert!(post.contains("process.env.PLEDGE_REQUIRE_SIGNATURE === '1'"));
        // ROADMAP goal 89: since 0.5.0 a missing .sig/.pem/.sigstore.json is
        // refused by default; only an explicit opt-out installs without them,
        // and PLEDGE_REQUIRE_SIGNATURE overrides that opt-out.
        assert!(post.contains("process.env.PLEDGE_ALLOW_UNSIGNED === '1' && !signatureRequired()"));
        assert!(
            post.contains(
                "'No .sig/.pem could be fetched for this release — refusing to install. '"
            )
        );
    }

    #[test]
    fn plugin_install_requires_a_name_and_parses_dev_flag() {
        assert!(parse(&["plugin", "install"]).is_err()); // missing required `name`
        let cli = parse(&["plugin", "install", "@pledge/css-modules", "--dev"]).unwrap();
        match cli.command {
            Commands::Plugin { action } => match action {
                PluginAction::Install { name, dev } => {
                    assert_eq!(name, "@pledge/css-modules");
                    assert!(dev);
                }
                _ => panic!("expected PluginAction::Install"),
            },
            _ => panic!("expected Commands::Plugin"),
        }
    }

    #[test]
    fn plugin_search_query_is_optional() {
        let cli = parse(&["plugin", "search"]).unwrap();
        match cli.command {
            Commands::Plugin { action } => match action {
                PluginAction::Search { query } => assert_eq!(query, None),
                _ => panic!("expected PluginAction::Search"),
            },
            _ => panic!("expected Commands::Plugin"),
        }
    }

    // ── bench (optional f64 flag) ────────────────────────────────────

    #[test]
    fn bench_threshold_parses_as_f64() {
        let cli = parse(&["bench", "--threshold", "12.5"]).unwrap();
        match cli.command {
            Commands::Bench { threshold, .. } => assert_eq!(threshold, Some(12.5)),
            _ => panic!("expected Commands::Bench"),
        }
    }

    #[test]
    fn bench_threshold_rejects_non_numeric_value() {
        assert!(parse(&["bench", "--threshold", "fast"]).is_err());
    }

    // ── simple no-arg subcommands ─────────────────────────────────────

    #[test]
    fn parameterless_subcommands_parse() {
        assert!(matches!(
            parse(&["doctor"]).unwrap().command,
            Commands::Doctor
        ));
        assert!(matches!(
            parse(&["config"]).unwrap().command,
            Commands::Config
        ));
        assert!(matches!(
            parse(&["generate-env-types"]).unwrap().command,
            Commands::GenerateEnvTypes
        ));
    }

    // ── tsconfig helpers (used by `init`) ────────────────────────────

    #[test]
    fn removed_frameworks_are_reported_as_unsupported() {
        // ROADMAP goals 21-24.
        for gone in ["vue", "svelte", "solid", "next", "tanstack"] {
            assert!(
                unsupported_framework(&serde_json::from_value(serde_json::json!(gone)).unwrap())
                    .is_some(),
                "{gone}"
            );
        }
    }

    #[test]
    fn every_template_gets_a_valid_tsconfig_with_the_right_jsx_mode() {
        for tpl in ["pledge", "react", "vanilla"] {
            let dir = tempfile::tempdir().unwrap();
            ensure_tsconfig(dir.path(), tpl).unwrap();
            let text = std::fs::read_to_string(dir.path().join("tsconfig.json")).unwrap();
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert!(
                v["compilerOptions"]["jsx"].is_string(),
                "{tpl}: jsx option missing"
            );
            assert_eq!(v["compilerOptions"]["moduleResolution"], "bundler");
            assert!(v["include"].as_array().unwrap().iter().any(|i| i == "src"));
        }
        assert_eq!(
            template_tsconfig("react")["compilerOptions"]["jsx"],
            "react-jsx"
        );
        assert_eq!(
            template_tsconfig("vanilla")["compilerOptions"]["jsx"],
            "preserve"
        );
    }

    #[test]
    fn ensure_tsconfig_never_overwrites_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tsconfig.json"), "{\"mine\":true}").unwrap();
        ensure_tsconfig(dir.path(), "react").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tsconfig.json")).unwrap(),
            "{\"mine\":true}"
        );
    }

    // ── --root handling ───────────────────────────────────────────────

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn root_flag_anchors_relative_out_and_cache_dirs_to_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let mut config = PledgeConfig::default();
        config.out_dir = std::path::PathBuf::from("dist");
        config.cache.dir = std::path::PathBuf::from(".cache/pledge");
        anchor_config_to_root(&mut config, root.clone());
        let canon = std::fs::canonicalize(&root).unwrap();
        assert_eq!(config.root, canon);
        // Not cwd-relative: both directories live under `--root`.
        assert_eq!(config.out_dir, canon.join("dist"));
        assert_eq!(config.cache.dir, canon.join(".cache/pledge"));
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn root_flag_keeps_absolute_out_dir_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        let mut config = PledgeConfig::default();
        config.out_dir = elsewhere.clone();
        anchor_config_to_root(&mut config, tmp.path().to_path_buf());
        assert_eq!(config.out_dir, elsewhere);
    }

    // ── preview / serve static service ────────────────────────────────

    /// Minimal blocking HTTP/1.1 GET → (lower-cased header block, body).
    fn http_get(
        addr: std::net::SocketAddr,
        path: &str,
        accept_encoding: Option<&str>,
    ) -> (String, Vec<u8>) {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        if let Some(enc) = accept_encoding {
            req.push_str(&format!("Accept-Encoding: {enc}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&raw[..split]).to_lowercase();
        (head, raw[split + 4..].to_vec())
    }

    #[tokio::test]
    async fn static_service_serves_precompressed_files_and_spa_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("index.html"), "<html>INDEX</html>").unwrap();
        std::fs::write(dir.join("app.js"), "PLAIN").unwrap();
        std::fs::write(dir.join("app.js.br"), "BROTLI-BYTES").unwrap();
        std::fs::write(dir.join("app.js.gz"), "GZIP-BYTES").unwrap();
        std::fs::write(dir.join("only-gz.js"), "PLAIN2").unwrap();
        std::fs::write(dir.join("only-gz.js.gz"), "GZ2").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = static_site_service(dir);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let get = move |path: &'static str, enc: Option<&'static str>| async move {
            tokio::task::spawn_blocking(move || http_get(addr, path, enc))
                .await
                .unwrap()
        };

        // Brotli preferred when the client accepts it.
        let (head, body) = get("/app.js", Some("br, gzip")).await;
        assert!(head.contains("content-encoding: br"), "{head}");
        assert_eq!(body, b"BROTLI-BYTES");
        // Gzip when brotli is not accepted.
        let (head, body) = get("/app.js", Some("gzip")).await;
        assert!(head.contains("content-encoding: gzip"), "{head}");
        assert_eq!(body, b"GZIP-BYTES");
        // Only a .gz sibling exists.
        let (head, body) = get("/only-gz.js", Some("br, gzip")).await;
        assert!(head.contains("content-encoding: gzip"), "{head}");
        assert_eq!(body, b"GZ2");
        // No Accept-Encoding → the plain file, no Content-Encoding.
        let (head, body) = get("/app.js", None).await;
        assert!(!head.contains("content-encoding"), "{head}");
        assert_eq!(body, b"PLAIN");
        // Unknown route falls back to index.html (SPA routing).
        let (head, body) = get("/some/client/route", None).await;
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert_eq!(body, b"<html>INDEX</html>");
    }

    #[tokio::test]
    async fn static_service_applies_security_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("index.html"), "<html></html>").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = static_site_service(dir);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (head, _) = tokio::task::spawn_blocking(move || http_get(addr, "/", None))
            .await
            .unwrap();

        for expected in [
            "x-content-type-options: nosniff",
            "referrer-policy: strict-origin-when-cross-origin",
            "x-frame-options: deny",
            "x-xss-protection: 0",
            "permissions-policy: camera=(), microphone=(), geolocation=(), browsing-topics=()",
            "cross-origin-opener-policy: same-origin-allow-popups",
            "cross-origin-resource-policy: same-origin",
            "origin-agent-cluster: ?1",
            "x-permitted-cross-domain-policies: none",
            "x-dns-prefetch-control: off",
        ] {
            assert!(
                head.contains(expected),
                "missing header {expected:?} in:\n{head}"
            );
        }
        // No HSTS on plain HTTP.
        assert!(!head.contains("strict-transport-security"), "{head}");
    }

    // ── PLEDGEPACK_DEV_TOKEN contract ──────────────────────────────────

    /// Single test covering all env-var cases — Rust runs tests on parallel
    /// threads of one process, so env mutation must live in exactly one test.
    #[test]
    fn dev_token_env_contract() {
        // Set → token applied to config and consumed from the environment.
        // SAFETY: this is the only test that touches PLEDGEPACK_DEV_TOKEN.
        unsafe { std::env::set_var("PLEDGEPACK_DEV_TOKEN", "tok-123") };
        let mut config = PledgeConfig::default();
        config.dev_server.access_token = Some("config-tok".to_string());
        apply_dev_token_env(&mut config);
        assert_eq!(config.dev_server.access_token.as_deref(), Some("tok-123"));
        assert!(std::env::var("PLEDGEPACK_DEV_TOKEN").is_err());

        // Empty → does not enable the gate, still consumed.
        unsafe { std::env::set_var("PLEDGEPACK_DEV_TOKEN", "") };
        let mut config = PledgeConfig::default();
        apply_dev_token_env(&mut config);
        assert_eq!(config.dev_server.access_token, None);
        assert!(std::env::var("PLEDGEPACK_DEV_TOKEN").is_err());

        // Unset → config value untouched.
        let mut config = PledgeConfig::default();
        config.dev_server.access_token = Some("config-tok".to_string());
        apply_dev_token_env(&mut config);
        assert_eq!(
            config.dev_server.access_token.as_deref(),
            Some("config-tok")
        );
    }

    // ── SECURITY-100 goal 26: serve/preview non-loopback gate ──────────

    /// A one-route router used as the gated app below.
    fn gated_app() -> axum::Router {
        axum::Router::new().route("/", axum::routing::get(|| async { "ok" }))
    }

    #[tokio::test]
    async fn serve_gate_is_open_on_loopback() {
        use tower::ServiceExt;
        let (app, token) = apply_serve_gate(gated_app(), "127.0.0.1", None);
        assert!(token.is_none(), "loopback binds generate no token");
        let resp = app
            .oneshot(
                axum::http::Request::get("/")
                    .header("host", "anything.example")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn serve_gate_requires_token_and_allowed_host_on_lan_binds() {
        use tower::ServiceExt;
        let (app, token) = apply_serve_gate(gated_app(), "0.0.0.0", None);
        let token = token.expect("non-loopback bind must generate a token");

        // No token → 401.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/")
                    .header("host", "127.0.0.1:4000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // DNS-rebinding: attacker host name → 403 even with the token.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get(format!("/?token={token}"))
                    .header("host", "evil.example")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);

        // Correct token via query on the bound host → through.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get(format!("/?token={token}"))
                    .header("host", "0.0.0.0:4000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // Correct token via header → through.
        let resp = app
            .oneshot(
                axum::http::Request::get("/")
                    .header("host", "localhost:4000")
                    .header("x-pledge-token", token)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn serve_gate_query_token_sets_cookie_that_unlocks_assets() {
        use tower::ServiceExt;
        let (app, token) = apply_serve_gate(gated_app(), "0.0.0.0", None);
        let token = token.unwrap();

        // `?token=` from the LAN IP (wildcard bind) → 200 + cookie.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get(format!("/?token={token}"))
                    .header("host", "192.168.1.20:4000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let set_cookie = resp
            .headers()
            .get("set-cookie")
            .expect("valid ?token= must set the gate cookie")
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.starts_with(&format!("pledge_token={token};")));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        assert!(set_cookie.contains("Path=/"));

        // The follow-up asset request carries only the cookie → through.
        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/")
                    .header("host", "192.168.1.20:4000")
                    .header("cookie", cookie_pair)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // A wrong query token next to a valid header issues no cookie.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/?token=wrong")
                    .header("host", "localhost:4000")
                    .header("x-pledge-token", token.as_str())
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp.headers().get("set-cookie").is_none());

        // Names are still refused (rebinding), even on a wildcard bind.
        let resp = app
            .oneshot(
                axum::http::Request::get(format!("/?token={token}"))
                    .header("host", "rebind.example:4000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn serve_gate_specific_bind_refuses_other_ip_hosts() {
        use tower::ServiceExt;
        let (app, token) = apply_serve_gate(gated_app(), "192.168.1.20", None);
        let resp = app
            .oneshot(
                axum::http::Request::get(format!("/?token={}", token.unwrap()))
                    .header("host", "10.0.0.9:4000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }
}

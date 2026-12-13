// Doctor — diagnostics for build issues, config problems, missing deps, and perf bottlenecks.

use std::path::Path;

#[derive(Debug, Clone)]
pub struct DiagnosticReport {
    pub checks: Vec<DiagnosticCheck>,
    pub summary: DiagnosticSummary,
}

#[derive(Debug, Clone)]
pub struct DiagnosticCheck {
    pub category: DiagnosticCategory,
    pub status: DiagnosticStatus,
    pub name: String,
    pub message: String,
    pub suggestion: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticCategory {
    Config,
    Dependencies,
    Performance,
    Project,
    Security,
}

impl DiagnosticCategory {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Config => "Config",
            Self::Dependencies => "Dependencies",
            Self::Performance => "Performance",
            Self::Project => "Project",
            Self::Security => "Security",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticStatus {
    Pass,
    Warn,
    Fail,
    Info,
}

impl DiagnosticStatus {
    pub fn icon(&self) -> &'static str {
        match self {
            Self::Pass => "\x1b[32m✓\x1b[0m",
            Self::Warn => "\x1b[33m⚠\x1b[0m",
            Self::Fail => "\x1b[31m✗\x1b[0m",
            Self::Info => "\x1b[36mℹ\x1b[0m",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiagnosticSummary {
    pub passed: usize,
    pub warnings: usize,
    pub failed: usize,
    pub info: usize,
}

/// Run all diagnostic checks on a project.
pub fn run_diagnostics(root: &Path, config: &crate::config::PledgeConfig) -> DiagnosticReport {
    let mut checks = Vec::new();

    // Config checks
    checks.extend(check_config(root, config));

    // Dependency checks
    checks.extend(check_dependencies(root));

    // Performance checks
    checks.extend(check_performance(root, config));

    // Project structure checks
    checks.extend(check_project_structure(root, config));

    // Security checks
    checks.extend(check_security(root, config));

    // Toolchain checks (Windows linker shadowing, etc.)
    checks.extend(check_toolchain());

    let passed = checks
        .iter()
        .filter(|c| c.status == DiagnosticStatus::Pass)
        .count();
    let warnings = checks
        .iter()
        .filter(|c| c.status == DiagnosticStatus::Warn)
        .count();
    let failed = checks
        .iter()
        .filter(|c| c.status == DiagnosticStatus::Fail)
        .count();
    let info = checks
        .iter()
        .filter(|c| c.status == DiagnosticStatus::Info)
        .count();

    DiagnosticReport {
        checks,
        summary: DiagnosticSummary {
            passed,
            warnings,
            failed,
            info,
        },
    }
}

fn check_config(root: &Path, config: &crate::config::PledgeConfig) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();

    // Check config file exists
    let has_ts_config = root.join("pledge.config.ts").exists()
        || root.join("pledge.config.js").exists()
        || root.join("pledge.config.mjs").exists();
    let has_json_config =
        root.join("pledge.json").exists() || root.join("pledge.config.json").exists();

    if has_ts_config {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Config,
            status: DiagnosticStatus::Pass,
            name: "Config file".to_string(),
            message: "pledge.config.ts found".to_string(),
            suggestion: None,
        });
    } else if has_json_config {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Config,
            status: DiagnosticStatus::Info,
            name: "Config file".to_string(),
            message: "JSON config found — consider using pledge.config.ts for TypeScript support"
                .to_string(),
            suggestion: Some(
                "Rename to pledge.config.ts for autocompletion and type checking".to_string(),
            ),
        });
    } else {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Config,
            status: DiagnosticStatus::Warn,
            name: "Config file".to_string(),
            message: "No config file found — using defaults".to_string(),
            suggestion: Some("Run `pledgepack init` to generate a config file".to_string()),
        });
    }

    // PledgeStack apps have no SPA `entry`/`index.html` — routes under app/
    // are the entry surface; skip both checks for them.
    let is_pledgestack = is_framework_app(root, config);

    // Check entry file exists
    if !is_pledgestack {
        for entry in &config.entry {
            let entry_path = root.join(entry);
            if entry_path.exists() {
                checks.push(DiagnosticCheck {
                    category: DiagnosticCategory::Config,
                    status: DiagnosticStatus::Pass,
                    name: "Entry file".to_string(),
                    message: format!("{} exists", entry),
                    suggestion: None,
                });
            } else {
                checks.push(DiagnosticCheck {
                    category: DiagnosticCategory::Config,
                    status: DiagnosticStatus::Fail,
                    name: "Entry file".to_string(),
                    message: format!("{} not found", entry),
                    suggestion: Some(format!(
                        "Create {} or update `entry` in pledge.config.ts",
                        entry
                    )),
                });
            }
        }
    }

    // Check HTML entry
    if !is_pledgestack {
        let html_path = config.html_entry.as_deref().unwrap_or("index.html");
        if root.join(html_path).exists() {
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Config,
                status: DiagnosticStatus::Pass,
                name: "HTML entry".to_string(),
                message: format!("{} found", html_path),
                suggestion: None,
            });
        } else {
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Config,
                status: DiagnosticStatus::Warn,
                name: "HTML entry".to_string(),
                message: "index.html not found — Pledgepack will generate a default one"
                    .to_string(),
                suggestion: None,
            });
        }
    }

    // Check for conflicting build tools
    let conflicting = [
        "vite.config.ts",
        "vite.config.js",
        "webpack.config.js",
        "next.config.js",
        "next.config.ts",
    ];
    let found: Vec<&str> = conflicting
        .iter()
        .filter(|c| root.join(c).exists())
        .copied()
        .collect();
    if !found.is_empty() {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Config,
            status: DiagnosticStatus::Warn,
            name: "Conflicting configs".to_string(),
            message: format!("Found: {} — may conflict with Pledgepack", found.join(", ")),
            suggestion: Some(
                "Remove or rename conflicting config files after migration".to_string(),
            ),
        });
    }

    // Validate config fields
    checks.extend(validate_config_fields(root, config));

    checks
}

fn validate_config_fields(
    root: &Path,
    config: &crate::config::PledgeConfig,
) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();
    let valid_fields = [
        "entry",
        "outDir",
        "root",
        "mode",
        "framework",
        "alias",
        "extensions",
        "cache",
        "devServer",
        "sourceMaps",
        "resolveAlias",
        "proxy",
        "profile",
        "outputFormat",
        "conditions",
        "envPrefix",
        "envDts",
        "htmlEntry",
        "compressGzip",
        "compressBrotli",
        "image",
        "edgeTarget",
        "plugins",
    ];

    // Check for known misconfigurations
    // (PledgeStack apps route via app/ and have no `entry`.)
    if config.entry.is_empty() && !is_framework_app(root, config) {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Config,
            status: DiagnosticStatus::Fail,
            name: "Entry points".to_string(),
            message: "No entry points configured".to_string(),
            suggestion: Some("Add at least one entry file in pledge.config.ts".to_string()),
        });
    }

    if config.dev_server.port < 1024 {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Config,
            status: DiagnosticStatus::Warn,
            name: "Dev server port".to_string(),
            message: format!(
                "Port {} may require elevated privileges",
                config.dev_server.port
            ),
            suggestion: Some("Use a port above 1024 (e.g., 3000)".to_string()),
        });
    }

    if config.env_prefix.is_empty() {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Config,
            status: DiagnosticStatus::Warn,
            name: "Env prefix".to_string(),
            message: "No env prefix set — all env vars will be exposed".to_string(),
            suggestion: Some("Set envPrefix to ['PLEDGE_'] to limit exposed variables".to_string()),
        });
    }

    let _ = valid_fields; // Used for future "did you mean" checking
    checks
}

fn check_dependencies(root: &Path) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();

    let pkg_path = root.join("package.json");
    if !pkg_path.exists() {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Dependencies,
            status: DiagnosticStatus::Warn,
            name: "package.json".to_string(),
            message: "No package.json found".to_string(),
            suggestion: Some("Run `npm init` to create one".to_string()),
        });
        return checks;
    }

    let pkg_content = match std::fs::read_to_string(&pkg_path) {
        Ok(c) => c,
        Err(_) => {
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Dependencies,
                status: DiagnosticStatus::Fail,
                name: "package.json".to_string(),
                message: "Cannot read package.json".to_string(),
                suggestion: None,
            });
            return checks;
        }
    };

    let pkg: serde_json::Value = match serde_json::from_str(&pkg_content) {
        Ok(v) => v,
        Err(e) => {
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Dependencies,
                status: DiagnosticStatus::Fail,
                name: "package.json".to_string(),
                message: format!("Invalid JSON: {}", e),
                suggestion: Some("Fix JSON syntax errors in package.json".to_string()),
            });
            return checks;
        }
    };

    // Check for node_modules
    if root.join("node_modules").exists() {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Dependencies,
            status: DiagnosticStatus::Pass,
            name: "node_modules".to_string(),
            message: "Dependencies installed".to_string(),
            suggestion: None,
        });
    } else {
        let pm = if root.join("pnpm-lock.yaml").exists() {
            "pnpm install"
        } else if root.join("yarn.lock").exists() {
            "yarn"
        } else if root.join("bun.lockb").exists() {
            "bun install"
        } else {
            "npm install"
        };
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Dependencies,
            status: DiagnosticStatus::Fail,
            name: "node_modules".to_string(),
            message: "Dependencies not installed".to_string(),
            suggestion: Some(format!("Run `{}`", pm)),
        });
    }

    // Check for lock file
    let lock_files = [
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lockb",
    ];
    let has_lock = lock_files.iter().any(|f| root.join(f).exists());
    if has_lock {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Dependencies,
            status: DiagnosticStatus::Pass,
            name: "Lock file".to_string(),
            message: "Lock file found".to_string(),
            suggestion: None,
        });
    } else {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Dependencies,
            status: DiagnosticStatus::Warn,
            name: "Lock file".to_string(),
            message: "No lock file found — reproducible installs not guaranteed".to_string(),
            suggestion: Some("Commit your lock file to version control".to_string()),
        });
    }

    // Check for outdated React/React DOM
    if let Some(deps) = pkg.get("dependencies")
        && let Some(react_ver) = deps.get("react").and_then(|v| v.as_str())
        && (react_ver.starts_with("16.") || react_ver.starts_with("17."))
    {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Dependencies,
            status: DiagnosticStatus::Info,
            name: "React version".to_string(),
            message: format!(
                "React {} — consider upgrading to 18+ for automatic JSX runtime",
                react_ver
            ),
            suggestion: Some("npm install react@18 react-dom@18".to_string()),
        });
    }

    // Check for duplicate deps (same package in deps and devDeps)
    let deps_keys: Vec<String> = pkg
        .get("dependencies")
        .and_then(|d| d.as_object())
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    let dev_deps_keys: Vec<String> = pkg
        .get("devDependencies")
        .and_then(|d| d.as_object())
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();

    let duplicates: Vec<&String> = deps_keys
        .iter()
        .filter(|k| dev_deps_keys.contains(k))
        .collect();
    if !duplicates.is_empty() {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Dependencies,
            status: DiagnosticStatus::Warn,
            name: "Duplicate deps".to_string(),
            message: format!(
                "Packages in both deps and devDeps: {}",
                duplicates
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            suggestion: Some("Remove from devDependencies if already in dependencies".to_string()),
        });
    }

    checks
}

fn check_performance(root: &Path, config: &crate::config::PledgeConfig) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();

    // Check cache status
    if config.cache.enabled {
        let cache_dir = root.join(&config.cache.dir);
        if cache_dir.exists() {
            let entries = std::fs::read_dir(&cache_dir)
                .map(|d| d.filter_map(|e| e.ok()).count())
                .unwrap_or(0);
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Performance,
                status: DiagnosticStatus::Pass,
                name: "Cache".to_string(),
                message: format!("Cache enabled ({} entries)", entries),
                suggestion: None,
            });
        } else {
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Performance,
                status: DiagnosticStatus::Info,
                name: "Cache".to_string(),
                message: "Cache enabled but empty — will populate on first build".to_string(),
                suggestion: None,
            });
        }
    } else {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Performance,
            status: DiagnosticStatus::Warn,
            name: "Cache".to_string(),
            message: "Cache disabled — builds will be slower".to_string(),
            suggestion: Some(
                "Enable cache in pledge.config.ts: cache: { enabled: true }".to_string(),
            ),
        });
    }

    // Check source maps in production
    if config.mode == crate::config::BuildMode::Production && config.source_maps {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Performance,
            status: DiagnosticStatus::Info,
            name: "Source maps".to_string(),
            message: "Source maps enabled in production — increases build size".to_string(),
            suggestion: Some(
                "Set sourceMaps: false for production or use hidden source maps".to_string(),
            ),
        });
    }

    // Check compression
    if !config.compress_gzip && !config.compress_brotli {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Performance,
            status: DiagnosticStatus::Info,
            name: "Compression".to_string(),
            message: "No compression enabled — consider gzip/brotli for production".to_string(),
            suggestion: Some(
                "Enable in config: compressGzip: true, compressBrotli: true".to_string(),
            ),
        });
    } else {
        let mut types = Vec::new();
        if config.compress_gzip {
            types.push("gzip");
        }
        if config.compress_brotli {
            types.push("brotli");
        }
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Performance,
            status: DiagnosticStatus::Pass,
            name: "Compression".to_string(),
            message: format!("Compression enabled: {}", types.join(" + ")),
            suggestion: None,
        });
    }

    // Check for large node_modules
    if root.join("node_modules").exists()
        && let Ok(entries) = std::fs::read_dir(root.join("node_modules"))
    {
        let count = entries.filter_map(|e| e.ok()).count();
        if count > 500 {
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Performance,
                status: DiagnosticStatus::Warn,
                name: "Dependencies count".to_string(),
                message: format!("{} packages in node_modules — consider pruning", count),
                suggestion: Some("Run `npm prune` or audit for unused dependencies".to_string()),
            });
        }
    }

    checks
}

/// True when the project is a PledgeStack (framework-layer) app rather than a
/// bare PledgePack project: either the config opts in via
/// `framework: 'pledge'`, or the `app/` route surface exists (`app/page.*`,
/// `app/layout.*`, nested `app/**/route.*`, …). PledgeStack templates also set
/// `framework` to a UI framework ('react', 'vue', …), so the filesystem signal
/// catches what the config value alone misses.
fn is_framework_app(root: &Path, config: &crate::config::PledgeConfig) -> bool {
    if config.framework == crate::config::Framework::Pledge {
        return true;
    }
    const ROUTE_STEMS: &[&str] = &["page", "layout", "route", "loading", "error", "not-found"];
    let mut stack = vec![root.join("app")];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 512 {
                return false;
            }
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|stem| ROUTE_STEMS.contains(&stem))
                .unwrap_or(false)
            {
                return true;
            }
        }
    }
    false
}

fn check_project_structure(
    root: &Path,
    config: &crate::config::PledgeConfig,
) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();

    // Check for src directory (PledgeStack apps keep sources under app/ and
    // server/, so a missing src/ is expected, not a warning).
    let is_pledgestack = is_framework_app(root, config);
    if root.join("src").exists() {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Project,
            status: DiagnosticStatus::Pass,
            name: "src directory".to_string(),
            message: "src/ directory found".to_string(),
            suggestion: None,
        });
    } else if !is_pledgestack {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Project,
            status: DiagnosticStatus::Warn,
            name: "src directory".to_string(),
            message: "No src/ directory — entry files may not be found".to_string(),
            suggestion: Some("Create a src/ directory for your source files".to_string()),
        });
    }

    // Check for .env files
    let has_env = root.join(".env").exists();
    let has_env_local = root.join(".env.local").exists();
    if has_env || has_env_local {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Project,
            status: DiagnosticStatus::Pass,
            name: "Environment files".to_string(),
            message: if has_env_local {
                ".env and .env.local found".to_string()
            } else {
                ".env found".to_string()
            },
            suggestion: None,
        });
    } else {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Project,
            status: DiagnosticStatus::Info,
            name: "Environment files".to_string(),
            message: "No .env files — environment variables will come from process.env only"
                .to_string(),
            suggestion: Some(
                "Create .env for default vars and .env.local for local overrides".to_string(),
            ),
        });
    }

    // Check for tsconfig.json
    if root.join("tsconfig.json").exists() {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Project,
            status: DiagnosticStatus::Pass,
            name: "TypeScript config".to_string(),
            message: "tsconfig.json found".to_string(),
            suggestion: None,
        });
    } else if config.framework != crate::config::Framework::Auto {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Project,
            status: DiagnosticStatus::Warn,
            name: "TypeScript config".to_string(),
            message: "No tsconfig.json — TypeScript path aliases won't be resolved".to_string(),
            suggestion: Some(
                "Run `pledgepack create` to generate tsconfig.json or create one manually"
                    .to_string(),
            ),
        });
    }

    // Check .gitignore
    let gitignore_path = root.join(".gitignore");
    if gitignore_path.exists() {
        let gitignore = std::fs::read_to_string(&gitignore_path).unwrap_or_default();
        let missing_entries: Vec<&str> =
            [".pledge", "node_modules", ".env.local", "pledge-env.d.ts"]
                .iter()
                .filter(|entry| !gitignore.contains(*entry))
                .copied()
                .collect();

        if missing_entries.is_empty() {
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Project,
                status: DiagnosticStatus::Pass,
                name: ".gitignore".to_string(),
                message: "All Pledgepack entries present".to_string(),
                suggestion: None,
            });
        } else {
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Project,
                status: DiagnosticStatus::Warn,
                name: ".gitignore".to_string(),
                message: format!("Missing entries: {}", missing_entries.join(", ")),
                suggestion: Some(format!(
                    "Add these to .gitignore: {}",
                    missing_entries.join("\n")
                )),
            });
        }
    } else {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Project,
            status: DiagnosticStatus::Warn,
            name: ".gitignore".to_string(),
            message: "No .gitignore found".to_string(),
            suggestion: Some(
                "Create .gitignore with: .pledge/ node_modules/ .env.local".to_string(),
            ),
        });
    }

    checks
}

/// On Windows, Git Bash's coreutils `link.exe` shadows the MSVC linker when
/// `Git\usr\bin` precedes it in PATH — `cargo build` then fails with the
/// cryptic `link: extra operand ...` (the Unix link(1) tool, not the linker).
/// Only relevant when rustc's host toolchain is the MSVC triple.
#[cfg(windows)]
fn check_toolchain() -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();

    let host_is_msvc = std::process::Command::new("rustc")
        .arg("-vV")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .map(|v| {
            v.lines()
                .find(|l| l.starts_with("host:"))
                .is_some_and(|l| l.contains("msvc"))
        })
        .unwrap_or(false);
    if !host_is_msvc {
        return checks;
    }

    if let Ok(out) = std::process::Command::new("where").arg("link.exe").output() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(first) = stdout.lines().next()
            && first.to_lowercase().contains("git")
        {
            checks.push(DiagnosticCheck {
                category: DiagnosticCategory::Project,
                status: DiagnosticStatus::Warn,
                name: "Linker shadowing".to_string(),
                message: format!(
                    "`link.exe` resolves to Git's coreutils tool ({first}), not the MSVC linker"
                ),
                suggestion: Some(
                    "Build with `cargo +stable-x86_64-pc-windows-gnu`, or put MSVC's \
                     link.exe ahead of Git\\usr\\bin in PATH"
                        .to_string(),
                ),
            });
        }
    }
    checks
}

#[cfg(not(windows))]
fn check_toolchain() -> Vec<DiagnosticCheck> {
    Vec::new()
}

fn check_security(root: &Path, config: &crate::config::PledgeConfig) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();

    // SECURITY-100 goal 38: opting out of plugin signature verification is
    // a loud-mode decision — surface it in doctor so it can't be forgotten
    // in production (the load-time warning is easy to scroll past).
    if !config.plugin_security.require_signed {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Security,
            status: DiagnosticStatus::Warn,
            name: "Plugin signatures disabled".to_string(),
            message: "plugin_security.require_signed = false — plugins load WITHOUT \
                      signature or trusted-key verification"
                .to_string(),
            suggestion: Some(
                "Set plugin_security.require_signed = true and add signer keys to \
                 trusted_keys before shipping or CI"
                    .to_string(),
            ),
        });
    }
    if config.plugin_security.require_signed && config.plugin_security.trusted_keys.is_empty() {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Security,
            status: DiagnosticStatus::Warn,
            name: "No trusted plugin signers".to_string(),
            message: "require_signed is on but plugin_security.trusted_keys is empty — \
                      every signed plugin will still be refused"
                .to_string(),
            suggestion: Some(
                "Add signer identities + public keys to plugin_security.trusted_keys".to_string(),
            ),
        });
    }

    // Check if .env is gitignored
    let gitignore = std::fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
    if root.join(".env").exists() && !gitignore.contains(".env") {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Security,
            status: DiagnosticStatus::Fail,
            name: ".env in git".to_string(),
            message: ".env file exists but is not in .gitignore".to_string(),
            suggestion: Some(
                "Add .env to .gitignore immediately to prevent committing secrets".to_string(),
            ),
        });
    }

    // ROADMAP goal 91 / SECURITY-100 #91: the rest of the security
    // section — readable secrets, plain-HTTP remote cache, broad grants.
    checks.extend(check_security_posture(root, config));

    // Check for .env.local in git
    if root.join(".env.local").exists() && !gitignore.contains(".env.local") {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Security,
            status: DiagnosticStatus::Fail,
            name: ".env.local in git".to_string(),
            message: ".env.local exists but is not gitignored".to_string(),
            suggestion: Some("Add .env.local to .gitignore".to_string()),
        });
    }

    // Supply-chain pass: known-vulnerable dependencies (OSV.dev, cached
    // offline). An unavailable scan is reported, not hidden.
    let scan = crate::security::scan_vulnerabilities(root);
    if scan.source == crate::security::VulnScanSource::Unavailable {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Security,
            status: DiagnosticStatus::Warn,
            name: "Vulnerability scan unavailable".to_string(),
            message: "OSV.dev unreachable and no cached results — dependencies were NOT checked"
                .to_string(),
            suggestion: Some(
                "Run `pledge doctor` while online to populate the OSV cache".to_string(),
            ),
        });
    }
    let vulns = scan.vulnerabilities;
    for v in &vulns {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Security,
            status: match v.severity {
                crate::security::VulnerabilitySeverity::Critical
                | crate::security::VulnerabilitySeverity::High => DiagnosticStatus::Fail,
                _ => DiagnosticStatus::Warn,
            },
            name: format!("Vulnerable dep: {}", v.package),
            message: format!(
                "{}@{} — {} [{}]{}",
                v.package,
                v.version,
                v.title,
                v.severity.label(),
                v.cve
                    .as_ref()
                    .map(|c| format!(" ({c})"))
                    .unwrap_or_default()
            ),
            suggestion: v
                .patch_version
                .as_ref()
                .map(|p| format!("Upgrade to {}@{}", v.package, p)),
        });
    }

    // 2. `npm audit --json` — live registry data, best-effort. Skipped
    //    silently when npm or a lockfile is absent; audit failures degrade
    //    to Info rather than failing a diagnostics pass over a network blip.
    if root.join("package-lock.json").exists()
        && let Ok(out) = std::process::Command::new("npm")
            .args(["audit", "--json", "--omit=dev"])
            .current_dir(root)
            .output()
    {
        // npm exits non-zero when vulns exist — parse stdout regardless.
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
            && let Some(meta) = json.get("metadata").and_then(|m| m.get("vulnerabilities"))
        {
            let total: u64 = ["critical", "high", "moderate", "low"]
                .iter()
                .filter_map(|k| meta.get(*k).and_then(|v| v.as_u64()))
                .sum();
            if total > 0 {
                let critical_high = meta.get("critical").and_then(|v| v.as_u64()).unwrap_or(0)
                    + meta.get("high").and_then(|v| v.as_u64()).unwrap_or(0);
                checks.push(DiagnosticCheck {
                    category: DiagnosticCategory::Security,
                    status: if critical_high > 0 {
                        DiagnosticStatus::Fail
                    } else {
                        DiagnosticStatus::Warn
                    },
                    name: "npm audit".to_string(),
                    message: format!(
                        "npm audit: {} vulnerabilities ({} critical, {} high)",
                        total,
                        meta.get("critical").and_then(|v| v.as_u64()).unwrap_or(0),
                        meta.get("high").and_then(|v| v.as_u64()).unwrap_or(0),
                    ),
                    suggestion: Some(
                        "Run `npm audit` for details, `npm audit fix` to remediate".to_string(),
                    ),
                });
            } else {
                checks.push(DiagnosticCheck {
                    category: DiagnosticCategory::Security,
                    status: DiagnosticStatus::Pass,
                    name: "npm audit".to_string(),
                    message: "npm audit: no known vulnerabilities".to_string(),
                    suggestion: None,
                });
            }
        }
    }

    // Check for sensitive patterns in config
    for config_file in [
        "pledge.config.ts",
        "pledge.config.js",
        "pledge.config.json",
        "pledge.json",
    ] {
        let path = root.join(config_file);
        if path.exists() {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            for pattern in ["API_KEY", "SECRET", "PRIVATE_KEY", "PASSWORD", "TOKEN"] {
                if content.contains(pattern) {
                    checks.push(DiagnosticCheck {
                        category: DiagnosticCategory::Security,
                        status: DiagnosticStatus::Warn,
                        name: "Secrets in config".to_string(),
                        message: format!("Possible secret '{}' found in {}", pattern, config_file),
                        suggestion: Some(
                            "Move secrets to .env files and reference via import.meta.env"
                                .to_string(),
                        ),
                    });
                    break;
                }
            }
        }
    }

    if checks.is_empty() {
        checks.push(DiagnosticCheck {
            category: DiagnosticCategory::Security,
            status: DiagnosticStatus::Pass,
            name: "Security scan".to_string(),
            message: "No security issues found".to_string(),
            suggestion: None,
        });
    }

    checks
}

/// Security posture checks for `pledge doctor` (ROADMAP goal 91).
fn check_security_posture(
    root: &Path,
    config: &crate::config::PledgeConfig,
) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();
    let warn = |name: &str, message: String, suggestion: &str| DiagnosticCheck {
        category: DiagnosticCategory::Security,
        status: DiagnosticStatus::Warn,
        name: name.to_string(),
        message,
        suggestion: Some(suggestion.to_string()),
    };

    // .env files readable by other users (Unix permissions).
    #[cfg(unix)]
    for name in [".env", ".env.local", ".env.production"] {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(root.join(name))
            && meta.permissions().mode() & 0o004 != 0
        {
            checks.push(warn(
                "World-readable env file",
                format!("{name} is readable by every user on this machine"),
                "chmod 600 the file",
            ));
        }
    }

    // Cache and key directories other users can read or write
    // (SECURITY-100 #56). Unix only: elsewhere the profile ACLs apply.
    let mut private_dirs = vec![root.join(&config.cache.dir)];
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        private_dirs.push(Path::new(&home).join(".pledge"));
        private_dirs.push(Path::new(&home).join(".pledge").join("keys"));
    }
    for dir in private_dirs {
        if let Some(message) = pledgepack_cache::audit_dir_permissions(&dir) {
            checks.push(warn(
                "Cache directory open to other users",
                message,
                "Restrict cache and key directories to their owner (0700)",
            ));
        }
    }

    // Remote cache without pinning to a self-hosted endpoint's CA or key.
    let r = &config.cache.remote;
    if r.enabled
        && r.backend == "http"
        && r.endpoint.starts_with("https://")
        && r.trusted_certs.is_empty()
        && r.spki_pins.is_empty()
    {
        checks.push(DiagnosticCheck {
            status: DiagnosticStatus::Info,
            ..warn(
                "Remote cache TLS not pinned",
                format!("'{}' is trusted through any public CA", r.endpoint),
                "For a self-hosted cache set cache.remote.trustedCerts or cache.remote.spkiPins",
            )
        });
    }

    // Remote cache over plain HTTP or accepting unsigned entries.
    if r.enabled && (r.endpoint.starts_with("http://") || r.allow_insecure_http) {
        checks.push(DiagnosticCheck {
            status: DiagnosticStatus::Fail,
            ..warn(
                "Remote cache over HTTP",
                format!("remote cache endpoint '{}' is plain HTTP", r.endpoint),
                "Use an https:// endpoint; entries over HTTP can be rewritten on the wire",
            )
        });
    }
    if r.enabled && r.allow_unsigned {
        checks.push(warn(
            "Unsigned remote cache entries",
            "remoteCache.allowUnsigned = true accepts entries anyone with write access made"
                .to_string(),
            "Sign entries with PLEDGE_CACHE_SIGN_KEY and drop allowUnsigned",
        ));
    }

    // Weak capability grants in the PledgeStack build policy.
    let policy_path = root.join(".pledge/build-policy.json");
    if let Ok(text) = std::fs::read_to_string(&policy_path) {
        match crate::policy::BuildPolicy::parse(&text) {
            Ok(policy) => {
                for (scope, grants) in policy
                    .capabilities
                    .modules
                    .iter()
                    .chain(policy.capabilities.packages.iter())
                    .map(|(k, v)| (k.as_str(), v))
                    .chain(std::iter::once((
                        "default_app",
                        &policy.capabilities.default_app,
                    )))
                    .chain(std::iter::once((
                        "default_package",
                        &policy.capabilities.default_package,
                    )))
                {
                    let weak: Vec<&str> = grants
                        .iter()
                        .map(String::as_str)
                        .filter(|g| matches!(*g, "process" | "eval" | "fs" | "net" | "env"))
                        .collect();
                    let broad_scope = matches!(scope, "default_app" | "default_package")
                        || scope == "**"
                        || scope == "app/**";
                    if !weak.is_empty()
                        && (broad_scope || weak.iter().any(|g| matches!(*g, "process" | "eval")))
                    {
                        checks.push(warn(
                            "Broad capability grant",
                            format!("{scope} is granted {}", weak.join(", ")),
                            "Grant the narrowest capability (e.g. fs:read:./uploads, net:api.example.com) to the narrowest glob",
                        ));
                    }
                }
            }
            Err(e) => checks.push(DiagnosticCheck {
                status: DiagnosticStatus::Fail,
                ..warn(
                    "Invalid build policy",
                    format!(".pledge/build-policy.json: {e}"),
                    "Fix the policy; builds with --policy exit 3 (PP-POL-001)",
                )
            }),
        }
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ROADMAP goal 91 / SECURITY-100 #91: doctor reports plain-HTTP remote
    /// caches, unsigned remote entries and broad capability grants.
    #[test]
    fn doctor_security_section_reports_http_cache_and_broad_grants() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::PledgeConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };
        config.cache.remote.enabled = true;
        config.cache.remote.endpoint = "http://cache.example".into();
        config.cache.remote.allow_unsigned = true;
        std::fs::create_dir_all(dir.path().join(".pledge")).unwrap();
        std::fs::write(
            dir.path().join(".pledge/build-policy.json"),
            r#"{"schema_version":1,"capabilities":{"modules":{"app/**":["fs"]},"packages":{"left-pad":["process"]}}}"#,
        )
        .unwrap();
        let checks = check_security_posture(dir.path(), &config);
        let names: Vec<&str> = checks.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"Remote cache over HTTP"), "{names:?}");
        assert!(
            names.contains(&"Unsigned remote cache entries"),
            "{names:?}"
        );
        assert_eq!(
            names
                .iter()
                .filter(|n| **n == "Broad capability grant")
                .count(),
            2,
            "{names:?}"
        );
        std::fs::write(
            dir.path().join(".pledge/build-policy.json"),
            r#"{"schema_version":7}"#,
        )
        .unwrap();
        let checks = check_security_posture(dir.path(), &config);
        assert!(checks.iter().any(|c| c.name == "Invalid build policy"));
    }

    /// SECURITY-100 goal 38: opting out of plugin signature verification
    /// shows up in doctor as a warning — it can't be forgotten in
    /// production. Empty trusted_keys with verification on also warns.
    #[test]
    fn doctor_warns_when_plugin_signing_is_off_or_keyless() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::PledgeConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };

        // require_signed = false → warning.
        config.plugin_security.require_signed = false;
        let report = run_diagnostics(dir.path(), &config);
        let c = report
            .checks
            .iter()
            .find(|c| c.name == "Plugin signatures disabled")
            .expect("missing unsigned-plugin warning");
        assert_eq!(c.status, DiagnosticStatus::Warn);

        // require_signed = true but no trusted keys → warning.
        config.plugin_security.require_signed = true;
        config.plugin_security.trusted_keys.clear();
        let report = run_diagnostics(dir.path(), &config);
        let c = report
            .checks
            .iter()
            .find(|c| c.name == "No trusted plugin signers")
            .expect("missing empty-trusted-keys warning");
        assert_eq!(c.status, DiagnosticStatus::Warn);

        // require_signed = true with a key → neither warning fires.
        config
            .plugin_security
            .trusted_keys
            .insert("@me".into(), "ab".repeat(32));
        let report = run_diagnostics(dir.path(), &config);
        assert!(
            !report
                .checks
                .iter()
                .any(|c| c.name.starts_with("Plugin signatures")
                    || c.name == "No trusted plugin signers"),
            "no plugin-signing warnings when configured correctly"
        );
    }
}

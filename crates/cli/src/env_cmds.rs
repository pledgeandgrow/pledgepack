//! `pledgepack env` subcommands (SECURITY-100 goals 11, 13, 14) and
//! `pledgepack hooks` (goal 12) — env-surface audit, `.env` hygiene checks,
//! `.env.example` generation, and a secret-scanning git pre-commit hook.

use anyhow::Result;
use pledgepack_core::PledgeConfig;
use std::path::{Path, PathBuf};

const ENV_FILE_CANDIDATES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.development",
    ".env.development.local",
    ".env.production",
    ".env.production.local",
];

/// Report every variable that will be inlined into the client bundle,
/// flag `${VAR}` expansions sourced from non-public variables, and run
/// `.env` hygiene checks (goal 13): world-readable files on unix, files
/// tracked by git, and missing `.gitignore` coverage.
pub fn env_audit(config: &PledgeConfig) -> Result<()> {
    let env = pledgepack_core::env::EnvVars::load(&config.root, config.mode, &config.env_prefix);
    let is_public = |k: &str| config.env_prefix.iter().any(|p| k.starts_with(p.as_str()));

    println!("\n  \x1b[36mEnv surface audit\x1b[0m\n");
    println!(
        "  envPrefix: {}",
        if config.env_prefix.is_empty() {
            "(empty — nothing inlined)".to_string()
        } else {
            config.env_prefix.join(", ")
        }
    );

    let mut inlined: Vec<(&String, &String)> =
        env.all().iter().filter(|(k, _)| is_public(k)).collect();
    inlined.sort();
    println!("  {} variable(s) will be inlined:", inlined.len());
    for (k, _) in &inlined {
        println!("    {k}");
    }

    // `${SOURCE}` expansion check — a public var whose value came from a
    // non-public variable smuggles a secret under a public name.
    let mut flagged = 0usize;
    for (key, sources) in &env.expanded_from {
        if !is_public(key) {
            continue;
        }
        let private: Vec<&String> = sources.iter().filter(|s| !is_public(s)).collect();
        if !private.is_empty() {
            flagged += 1;
            println!(
                "  \x1b[31m✗ {key}\x1b[0m expands from non-public {} — its value ships in the bundle",
                private
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    if flagged == 0 {
        println!("  \x1b[32m✓\x1b[0m no ${{VAR}} expansions from non-public sources");
    }

    env_hygiene(&config.root);

    if flagged > 0 {
        anyhow::bail!("env audit found {} expansion leak(s)", flagged);
    }
    Ok(())
}

/// `.env` hygiene (goal 13): world-readable files, git-tracked files,
/// `.gitignore` coverage. Returns the issue count (printing is a side
/// effect — the count is what callers/tests assert on).
fn env_hygiene(root: &Path) -> usize {
    println!("\n  \x1b[36m.env hygiene\x1b[0m");
    let mut issues = 0usize;

    for name in ENV_FILE_CANDIDATES {
        let path = root.join(name);
        if !path.exists() {
            continue;
        }
        // World-readable on unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&path)
                && meta.permissions().mode() & 0o004 != 0
            {
                issues += 1;
                println!("  \x1b[33m⚠ {name} is world-readable (chmod 600 recommended)\x1b[0m");
            }
        }
        // Tracked by git → the file is committed or staged; secrets in the
        // index are a leak even if later deleted (history keeps them).
        if git_tracked(root, name) {
            issues += 1;
            println!("  \x1b[31m✗ {name} is tracked by git — secrets in history persist\x1b[0m");
        }
    }

    // .gitignore coverage: a `.env` file that exists but isn't ignored is a
    // future commit waiting to happen.
    if root.join(".env").exists() && !git_ignored(root, ".env") {
        issues += 1;
        println!("  \x1b[33m⚠ .env exists but is not gitignored\x1b[0m");
    }
    if issues == 0 {
        println!("  \x1b[32m✓\x1b[0m no hygiene issues");
    }
    issues
}

fn git_tracked(root: &Path, name: &str) -> bool {
    std::process::Command::new("git")
        .args(["ls-files", "--error-unmatch", name])
        .current_dir(root)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn git_ignored(root: &Path, name: &str) -> bool {
    std::process::Command::new("git")
        .args(["check-ignore", "-q", name])
        .current_dir(root)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `pledgepack env example` — emit `.env.example` with values stripped
/// (goal 14). Keys from every present `.env*` file, comments preserved.
pub fn env_example(config: &PledgeConfig) -> Result<()> {
    let mut keys: Vec<String> = Vec::new();
    for name in ENV_FILE_CANDIDATES {
        let path = config.root.join(name);
        if let Ok(content) = std::fs::read_to_string(&path) {
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let key = line
                    .split_once('=')
                    .map(|(k, _)| k.trim())
                    .unwrap_or_default();
                if !key.is_empty() && !keys.iter().any(|k| k == key) {
                    keys.push(key.to_string());
                }
            }
        }
    }
    let mut out = String::from(
        "# Generated by `pledgepack env example`\n# Values stripped — fill in real ones; do NOT commit secrets.\n\n",
    );
    for k in &keys {
        out.push_str(&format!("{k}=\n"));
    }
    let path = config.root.join(".env.example");
    std::fs::write(&path, &out)?;
    println!(
        "  \x1b[32m✓\x1b[0m {} keys → {}",
        keys.len(),
        path.display()
    );
    Ok(())
}

/// `pledgepack hooks install` — write a `pre-commit` hook that runs
/// `pledgepack hooks run` over the staged diff (goal 12). The hook goes in
/// the directory git actually runs hooks from (`core.hooksPath`, e.g.
/// husky's `.husky`, and the common dir for linked worktrees).
pub fn hooks_install(root: &Path) -> Result<()> {
    let hooks_dir = find_hooks_dir(root)?;
    std::fs::create_dir_all(&hooks_dir)?;
    let hook = hooks_dir.join("pre-commit");
    let script = "#!/bin/sh\n# Installed by `pledgepack hooks install` — scans the staged diff\n# for credential patterns and non-public env values.\npledgepack hooks run || exit 1\n";
    if hook.exists() {
        let existing = std::fs::read_to_string(&hook).unwrap_or_default();
        if !existing.contains("pledgepack hooks run") {
            std::fs::write(&hook, format!("{existing}\n{script}"))?;
            println!("  \x1b[32m✓\x1b[0m appended pledgepack scan to existing pre-commit hook");
        } else {
            println!("  \x1b[32m✓\x1b[0m pledgepack scan already present in pre-commit hook");
            return Ok(());
        }
    } else {
        std::fs::write(&hook, script)?;
        println!("  \x1b[32m✓\x1b[0m installed {}", hook.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// `pledgepack hooks run` — scan staged files with the same rules as the
/// build's emit-time secret scan (goal 12). Exit 1 on findings.
pub fn hooks_run(root: &Path, config: &PledgeConfig) -> Result<()> {
    // Staged file list (NUL-separated to survive odd filenames).
    let out = std::process::Command::new("git")
        .args(["diff", "--cached", "--name-only", "-z"])
        .current_dir(root)
        .output()?;
    if !out.status.success() {
        anyhow::bail!("git diff --cached failed — is this a git repo?");
    }
    let files: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| root.join(s))
        .collect();
    if files.is_empty() {
        return Ok(());
    }

    // Non-public .env values must not appear in staged sources either.
    let env = pledgepack_core::env::EnvVars::load(&config.root, config.mode, &config.env_prefix);
    let is_public = |k: &str| config.env_prefix.iter().any(|p| k.starts_with(p.as_str()));
    let leaked_env: Vec<(String, String)> = env
        .all()
        .iter()
        .filter(|(k, _)| !is_public(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let extra: Vec<regex::Regex> = config
        .security
        .as_ref()
        .map(|s| s.secret_patterns.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect();

    let mut findings = Vec::new();
    for f in &files {
        // Scan the STAGED blob, not the worktree file — the hook must check
        // exactly what is being committed.
        let blob = std::process::Command::new("git")
            .args([
                "show",
                &format!(
                    ":{}",
                    f.strip_prefix(root)
                        .unwrap_or(f)
                        .to_string_lossy()
                        .replace('\\', "/")
                ),
            ])
            .current_dir(root)
            .output()
            .ok()
            .and_then(|o| o.status.success().then_some(o.stdout))
            .and_then(|b| String::from_utf8(b).ok())
            .or_else(|| std::fs::read_to_string(f).ok());
        let Some(content) = blob else { continue };
        let name = f.to_string_lossy().to_string();
        findings.extend(pledgepack_core::security::scan_code_for_secrets_full(
            &content,
            &name,
            &leaked_env,
            &extra,
        ));
    }

    if findings.is_empty() {
        println!(
            "  \x1b[32m✓\x1b[0m staged diff clean ({} files scanned)",
            files.len()
        );
        return Ok(());
    }
    eprintln!(
        "  \x1b[31m✗ {} secret(s) in staged changes:\x1b[0m\n{}",
        findings.len(),
        pledgepack_core::security::format_secret_findings(&findings)
    );
    anyhow::bail!("commit blocked by secret scan — fix or use git commit --no-verify to bypass");
}

/// `git rev-parse --git-path hooks` — honours `core.hooksPath` and linked
/// worktrees, unlike `<git-dir>/hooks`. A relative answer is relative to
/// `root` (the command's cwd).
fn find_hooks_dir(root: &Path) -> Result<PathBuf> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--git-path", "hooks"])
        .current_dir(root)
        .output()?;
    if !out.status.success() {
        anyhow::bail!("not a git repository");
    }
    let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let p = PathBuf::from(&dir);
    Ok(if p.is_absolute() { p } else { root.join(p) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn test_config(root: &Path) -> PledgeConfig {
        PledgeConfig {
            root: root.to_path_buf(),
            ..Default::default()
        }
    }

    fn git(root: &Path, args: &[&str]) {
        let st = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("git spawn");
        assert!(st.status.success(), "git {args:?} failed");
    }

    /// Goal 14: `.env.example` keeps every key across the `.env*` files
    /// but never a value — it must be safe to commit.
    #[test]
    fn env_example_strips_values_keeps_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "# comment\nPLEDGE_URL=https://internal.example\nDB_PASS=hunter2\n",
        )
        .unwrap();
        std::fs::write(dir.path().join(".env.local"), "EXTRA=zzz\n").unwrap();
        env_example(&test_config(dir.path())).unwrap();
        let out = std::fs::read_to_string(dir.path().join(".env.example")).unwrap();
        for key in ["PLEDGE_URL=", "DB_PASS=", "EXTRA="] {
            assert!(out.contains(key), "missing {key}: {out}");
        }
        for leaked in ["hunter2", "https://internal.example", "zzz"] {
            assert!(!out.contains(leaked), "value leaked: {out}");
        }
    }

    /// Goal 11: a public var whose value expands from a non-public var
    /// smuggles a secret into the bundle — the audit must fail.
    #[test]
    fn env_audit_flags_public_expansion_from_nonpublic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "DB_PASS=hunter2\nPLEDGE_API=${DB_PASS}\n",
        )
        .unwrap();
        assert!(env_audit(&test_config(dir.path())).is_err());
    }

    /// Goal 13: a `.env` with no `.gitignore` coverage is flagged (in a
    /// non-repo the git check can't prove it's ignored → flagged).
    #[test]
    fn env_hygiene_flags_ungitignored_env() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(env_hygiene(dir.path()), 0);
        std::fs::write(dir.path().join(".env"), "X=1\n").unwrap();
        assert!(env_hygiene(dir.path()) > 0);
    }

    /// Goal 12: the pre-commit scan must reject a staged file containing
    /// a credential and pass a clean one.
    #[test]
    fn hooks_run_blocks_staged_secret() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "t@t"]);
        git(root, &["config", "user.name", "t"]);

        std::fs::write(root.join("clean.js"), "export const a = 1;\n").unwrap();
        git(root, &["add", "clean.js"]);
        assert!(hooks_run(root, &test_config(root)).is_ok());

        std::fs::write(
            root.join("leak.js"),
            "const k = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789AB\";\n",
        )
        .unwrap();
        git(root, &["add", "leak.js"]);
        let err = hooks_run(root, &test_config(root)).unwrap_err().to_string();
        assert!(err.contains("secret"), "{err}");
    }

    /// BUGS-2026-12-17 #19: with `core.hooksPath` set (husky), the hook must
    /// land where git runs hooks, not in the ignored `.git/hooks`.
    #[test]
    fn hooks_install_honours_core_hooks_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "core.hooksPath", ".husky"]);
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        hooks_install(&root.join("pkg")).unwrap();
        let hook = root.join(".husky").join("pre-commit");
        assert!(
            std::fs::read_to_string(&hook)
                .unwrap()
                .contains("pledgepack hooks run")
        );
        assert!(!root.join(".git/hooks/pre-commit").exists());
    }
}

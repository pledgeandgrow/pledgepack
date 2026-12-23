//! CLI ↔ documentation drift gate.
//!
//! Two halves:
//!
//! 1. Help snapshots — `--help` output for the binary and every subcommand is
//!    compared against `tests/snapshots/help/*.txt`. Regenerate with:
//!    `PLEDGE_UPDATE_SNAPSHOTS=1 cargo test -p pledgepack-cli --test cli_help_docs`
//!
//! 2. Docs command check — every `` `pledgepack <args>` `` invocation written in
//!    README.md / docs/*.md must reference a command path that actually exists
//!    (derived live from `pledge <path> --help`, so adding or renaming a
//!    `Commands` variant automatically updates the valid set — no second
//!    hand-maintained list to drift).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const UPDATE_ENV: &str = "PLEDGE_UPDATE_SNAPSHOTS";

fn pledge_bin() -> &'static str {
    env!("CARGO_BIN_EXE_pledge")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn snapshot_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/help")
}

fn run_help(path: &[String]) -> String {
    let mut cmd = Command::new(pledge_bin());
    cmd.args(path).arg("--help");
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("failed to run `pledge {} --help`: {e}", path.join(" ")));
    assert!(
        out.status.success(),
        "`pledge {} --help` exited with {}",
        path.join(" "),
        out.status
    );
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

/// Parse the `Commands:` section of clap help text into subcommand names.
fn subcommands_of(help: &str) -> Vec<String> {
    let mut in_commands = false;
    let mut names = Vec::new();
    for line in help.lines() {
        if in_commands {
            let trimmed = line.trim();
            if trimmed.is_empty() || !line.starts_with(' ') {
                break;
            }
            if let Some(name) = trimmed.split_whitespace().next()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                names.push(name.to_string());
            }
        } else if line.trim_end() == "Commands:" {
            in_commands = true;
        }
    }
    names
}

/// Discover the full command tree by running `--help` recursively.
fn command_tree() -> BTreeMap<Vec<String>, String> {
    let mut tree: BTreeMap<Vec<String>, String> = BTreeMap::new();
    let mut queue: Vec<Vec<String>> = vec![Vec::new()];
    while let Some(path) = queue.pop() {
        if tree.contains_key(&path) {
            continue;
        }
        let help = run_help(&path);
        for sub in subcommands_of(&help) {
            // `help` is clap's generated pseudo-subcommand — `pledge help
            // --help` exits 2, so it cannot be discovered recursively. It is
            // still accepted in docs via `valid_command_paths`.
            if sub == "help" {
                continue;
            }
            let mut child = path.clone();
            child.push(sub);
            queue.push(child);
        }
        tree.insert(path, help);
    }
    tree
}

fn snapshot_name(path: &[String]) -> String {
    if path.is_empty() {
        "root.txt".to_string()
    } else {
        format!("{}.txt", path.join("__"))
    }
}

#[test]
fn help_output_matches_snapshots() {
    let update = std::env::var(UPDATE_ENV).is_ok();
    let dir = snapshot_dir();
    if update {
        std::fs::create_dir_all(&dir).unwrap();
    }
    let tree = command_tree();
    let mut failures = Vec::new();
    for (path, help) in &tree {
        let file = dir.join(snapshot_name(path));
        if update {
            std::fs::write(&file, help).unwrap();
            continue;
        }
        if !file.is_file() {
            failures.push(format!(
                "missing snapshot for `pledge {}` — run with {UPDATE_ENV}=1 to create {}",
                path.join(" "),
                file.display()
            ));
            continue;
        }
        let expected = std::fs::read_to_string(&file)
            .unwrap()
            .replace("\r\n", "\n");
        if expected != *help {
            failures.push(format!(
                "`pledge {} --help` changed — if intentional, regenerate snapshots \
                 with {UPDATE_ENV}=1\n--- expected ---\n{}\n--- actual ---\n{}",
                path.join(" "),
                expected,
                help
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Command paths the docs may reference: every path in the discovered tree
/// except the implicit root.
fn valid_command_paths(tree: &BTreeMap<Vec<String>, String>) -> Vec<Vec<String>> {
    let mut paths: Vec<Vec<String>> = tree.keys().filter(|p| !p.is_empty()).cloned().collect();
    // clap's generated `help` pseudo-subcommand is valid but undiscoverable.
    paths.push(vec!["help".to_string()]);
    paths
}

/// Markdown files the check covers: README.md + docs/*.md (non-recursive).
fn doc_files() -> Vec<PathBuf> {
    let root = repo_root();
    let mut files = vec![root.join("README.md")];
    let docs = root.join("docs");
    if docs.is_dir() {
        for entry in std::fs::read_dir(&docs).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|e| e.to_str()) == Some("md") {
                files.push(p);
            }
        }
    }
    files
}

/// Extract `pledgepack ...` invocations from markdown: backtick spans whose
/// command token is `pledgepack`, and fenced-code lines that start with
/// `pledgepack` (optionally after `$`, `npx`, `pnpm`, `bunx`, `yarn`, `dlx`).
/// Returns (file-line, args-text).
fn pledgepack_invocations(text: &str) -> Vec<(usize, String)> {
    const RUNNERS: &[&str] = &["$", "npx", "pnpx", "pnpm", "bunx", "yarn", "dlx", "npm"];
    let mut out = Vec::new();
    let mut in_fence = false;
    for (idx, line) in text.lines().enumerate() {
        let lineno = idx + 1;
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            if let Some(pos) = tokens.iter().position(|t| *t == "pledgepack")
                && tokens[..pos].iter().all(|t| RUNNERS.contains(t))
            {
                out.push((lineno, tokens[pos + 1..].join(" ")));
            }
            continue;
        }
        // Inline code spans.
        let mut rest = line;
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            let Some(end) = after.find('`') else { break };
            let span = &after[..end];
            let tokens: Vec<&str> = span.split_whitespace().collect();
            if let Some(pos) = tokens.iter().position(|t| *t == "pledgepack")
                && tokens[..pos].iter().all(|t| RUNNERS.contains(t))
            {
                out.push((lineno, tokens[pos + 1..].join(" ")));
            }
            rest = &after[end + 1..];
        }
    }
    out
}

/// Validate one `pledgepack <args>` invocation against the command tree.
/// Returns Err(reason) when the doc references something that cannot exist.
fn check_invocation(
    args: &str,
    paths: &[Vec<String>],
    tree: &BTreeMap<Vec<String>, String>,
) -> Result<(), String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let mut matched: Vec<String> = Vec::new();
    for token in &tokens {
        if token.starts_with('-') {
            break; // flags end the command path
        }
        let mut candidate = matched.clone();
        candidate.push((*token).to_string());
        if paths.contains(&candidate) {
            matched = candidate;
            continue;
        }
        // Not a valid continuation — is it a positional arg or a mistake?
        let node = tree.get(&matched).cloned().unwrap_or_default();
        let has_subcommands = !subcommands_of(&node).is_empty();
        if has_subcommands {
            return Err(format!(
                "`{token}` is not a subcommand of `pledgepack {}`",
                matched.join(" ")
            ));
        }
        break; // leaf command — remaining tokens are positional args
    }
    Ok(())
}

#[test]
fn docs_only_reference_real_commands() {
    let tree = command_tree();
    let paths = valid_command_paths(&tree);
    let mut failures = Vec::new();
    for file in doc_files() {
        let text = match std::fs::read_to_string(&file) {
            Ok(t) => t,
            Err(_) => continue,
        };
        for (lineno, args) in pledgepack_invocations(&text) {
            if args.is_empty() {
                continue; // bare `pledgepack`
            }
            if let Err(reason) = check_invocation(&args, &paths, &tree) {
                failures.push(format!(
                    "{}:{}: `pledgepack {}` — {}",
                    file.display(),
                    lineno,
                    args,
                    reason
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "documentation references commands that do not exist:\n{}",
        failures.join("\n")
    );
}

/// ROADMAP goals 9–10: every relative markdown link in README.md and
/// docs/*.md (plus ROADMAP.md) points at a file that exists. Catches a
/// README pointing at a missing `docs/ROADMAP.md` and similar rot.
#[test]
fn docs_relative_links_resolve() {
    let root = repo_root();
    let mut files = doc_files();
    files.push(root.join("ROADMAP.md"));
    let mut failures = Vec::new();
    for file in files {
        // docs/CONTRACT.md is a verbatim copy of the cross-repo contract;
        // its links are relative to the parent `pledgestack/` directory.
        if file.file_name().is_some_and(|n| n == "CONTRACT.md") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let base = file.parent().unwrap().to_path_buf();
        let mut rest = text.as_str();
        while let Some(i) = rest.find("](") {
            let after = &rest[i + 2..];
            let Some(end) = after.find(')') else { break };
            let target = after[..end].split('#').next().unwrap_or("").trim();
            rest = &after[end..];
            if target.is_empty()
                || target.contains("://")
                || target.starts_with("mailto:")
                || target.contains(' ')
            {
                continue;
            }
            if !base.join(target).exists() {
                failures.push(format!("{}: broken link `{target}`", file.display()));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// ROADMAP goal 9 (SECURITY-100 #96): nothing outside the roadmap's own
/// history notes cites the deleted production-readiness register file.
#[test]
fn no_references_to_deleted_production_readiness_register() {
    let root = repo_root();
    let needle = ["PRODUCTION", "READINESS-100"].join("-");
    let mut hits = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if !matches!(
                    name.as_str(),
                    "target" | "node_modules" | ".git" | "zig-out" | ".zig-cache"
                ) {
                    stack.push(p);
                }
                continue;
            }
            if name == "ROADMAP.md" || name == "SECURITY-100.md" {
                continue; // history notes explain the retirement
            }
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !["rs", "md", "toml", "yml", "json", "js", "sh", "mjs", "zig"].contains(&ext) {
                continue;
            }
            if let Ok(t) = std::fs::read_to_string(&p)
                && t.contains(&needle)
            {
                hits.push(p.display().to_string());
            }
        }
    }
    assert!(hits.is_empty(), "stale register references in: {hits:?}");
}

/// ROADMAP goal 11: docs/CONNECTION.md's version and dependency range come
/// from package.json — a version bump that forgets the doc fails here.
#[test]
fn connection_doc_matches_package_version() {
    let root = repo_root();
    let pkg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("package.json")).unwrap()).unwrap();
    let version = pkg["version"].as_str().unwrap();
    let doc = std::fs::read_to_string(root.join("docs/CONNECTION.md")).unwrap();
    assert!(
        doc.contains(&format!(
            "<!-- pkg-version -->`{version}`<!-- /pkg-version -->"
        )),
        "CONNECTION.md does not state package.json version {version}"
    );
    let range = format!("\"pledgepack\": \"^{version}\"");
    assert!(doc.contains(&range), "CONNECTION.md lacks {range}");
    assert_eq!(
        env!("CARGO_PKG_VERSION"),
        version,
        "Cargo and npm versions differ"
    );
}

/// ROADMAP goal 17: the lightningcss accepted-risk note in Cargo.toml
/// carries a `review-by` date; once it passes, this test fails until the
/// risk is re-reviewed and the date moved.
#[test]
fn lightningcss_risk_review_is_not_overdue() {
    let toml = std::fs::read_to_string(repo_root().join("Cargo.toml")).unwrap();
    let line = toml
        .lines()
        .find(|l| l.trim_start().starts_with("# review-by:"))
        .expect("review-by line");
    let date = line.split(':').nth(1).unwrap().trim();
    let parts: Vec<i64> = date.split('-').map(|p| p.parse().unwrap()).collect();
    // Days since 1970-01-01 (proleptic Gregorian; Howard Hinnant's algorithm).
    let (y, m, d) = (parts[0], parts[1], parts[2]);
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let review_day = era * 146_097 + doe - 719_468;
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        / 86_400;
    assert!(
        today <= review_day,
        "lightningcss accepted-risk review was due {date}: re-check for a stable release and move the date"
    );
    // ROADMAP-2 goal 187: the entry is re-dated *with a reason* — the latest
    // review line carries a decision.
    assert!(
        toml.contains("Re-reviewed 2026-12-12") && toml.contains("Decision: keep the alpha"),
        "the lightningcss entry must record the latest review and its decision"
    );
}

/// ROADMAP goal 18: source comments must not cite numbered items of a
/// roadmap that no longer exists (the phrases are built at run time so
/// this file does not match itself).
#[test]
fn no_source_comments_cite_a_missing_roadmap() {
    let root = repo_root();
    let mut hits = Vec::new();
    let mut stack = vec![root.join("crates"), root.join("native-sys")];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if entry.file_name() != "target" {
                    stack.push(p);
                }
                continue;
            }
            if p.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            let needles = [
                ["from the", "roadmap"].join(" "),
                ["roadmap v2", "items"].join(" "),
            ];
            for (i, line) in text.lines().enumerate() {
                let l = line.to_ascii_lowercase();
                if needles.iter().any(|n| l.contains(n.as_str())) {
                    hits.push(format!("{}:{}", p.display(), i + 1));
                }
            }
        }
    }
    assert!(hits.is_empty(), "stale roadmap citations: {hits:?}");
}

/// Counts for docs/STATUS.md, computed from the tree (ROADMAP goal 19).
fn status_counts(root: &Path) -> String {
    let cargo = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let doc: toml::Value = toml::from_str(&cargo).unwrap();
    let ws = &doc["workspace"];
    let members = ws["members"].as_array().map_or(0, |a| a.len());
    let deps = ws
        .get("dependencies")
        .and_then(|d| d.as_table())
        .map_or(0, |t| t.len());
    let (mut files, mut loc, mut tests) = (0usize, 0usize, 0usize);
    let mut stack = vec![root.join("crates")];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name();
            if p.is_dir() {
                if name != "target" && name != "node_modules" {
                    stack.push(p);
                }
                continue;
            }
            if p.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            files += 1;
            loc += text.lines().filter(|l| !l.trim().is_empty()).count();
            tests += text
                .lines()
                .filter(|l| {
                    let t = l.trim();
                    t == "#[test]" || t.starts_with("#[tokio::test")
                })
                .count();
        }
    }
    format!(
        "| Measure | Value |\n|---|---|\n\
         | Workspace crates | {members} |\n\
         | Workspace dependencies (`[workspace.dependencies]`) | {deps} |\n\
         | Rust source files under `crates/` | {files} |\n\
         | Non-blank Rust lines under `crates/` | {loc} |\n\
         | `#[test]` / `#[tokio::test]` functions | {tests} |\n\
         | Version | {} |\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// ROADMAP goal 19: the counts block in docs/STATUS.md is generated.
/// `PLEDGE_UPDATE_SNAPSHOTS=1` (or `scripts/update-status.sh`) rewrites it.
#[test]
fn status_page_counts_are_current() {
    let root = repo_root();
    let path = root.join("docs/STATUS.md");
    let page = std::fs::read_to_string(&path)
        .unwrap()
        .replace("\r\n", "\n");
    let (open, close) = ("<!-- generated:counts -->\n", "<!-- /generated:counts -->");
    let a = page.find(open).expect("open marker") + open.len();
    let b = page.find(close).expect("close marker");
    let want = status_counts(&root);
    if std::env::var_os("PLEDGE_UPDATE_SNAPSHOTS").is_some() {
        let new = format!("{}{}{}", &page[..a], want, &page[b..]);
        std::fs::write(&path, new).unwrap();
        return;
    }
    assert_eq!(
        &page[a..b],
        want,
        "docs/STATUS.md counts are stale: run scripts/update-status.sh"
    );
}

/// ROADMAP goal 83 / SECURITY-100 #85: every Zig dependency in
/// build.zig.zon is pinned by content hash (a URL alone can be re-pointed).
#[test]
fn zig_dependencies_are_hash_pinned() {
    let zon = std::fs::read_to_string(repo_root().join("build.zig.zon")).unwrap();
    let deps_at = zon.find(".dependencies").expect(".dependencies");
    let body = &zon[deps_at..];
    let open = body.find('{').unwrap();
    // Find the matching close brace of `.dependencies = .{ ... }`.
    let mut depth = 0;
    let mut end = open;
    for (i, c) in body[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = open + i;
                    break;
                }
            }
            _ => {}
        }
    }
    let deps = &body[open + 1..end];
    let urls = deps.matches(".url").count();
    let hashes = deps.matches(".hash").count();
    let paths = deps.matches(".path").count();
    assert_eq!(urls, hashes, "a Zig dependency has a .url without a .hash");
    assert!(
        urls + paths >= deps.matches(".{").count(),
        "unrecognized Zig dependency form"
    );
}

/// Every `fn` name under `crates/` (for proof checks).
fn all_fn_names(root: &Path) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    let mut stack = vec![root.join("crates"), root.join("native-sys")];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if entry.file_name() != "target" {
                    stack.push(p);
                }
                continue;
            }
            if p.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            for part in text.split("fn ").skip(1) {
                let name: String = part
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    names.insert(name);
                }
            }
        }
    }
    names
}

/// `N. [x] ...` items of a register, with their text.
fn done_items(doc: &str) -> Vec<(String, String)> {
    let mut items: Vec<(String, String)> = Vec::new();
    for line in doc.lines() {
        let t = line.trim_start();
        let num: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !num.is_empty() && t[num.len()..].starts_with(". [") {
            items.push((
                format!("{num}{}", &t[num.len()..num.len() + 5]),
                line.to_string(),
            ));
        } else if t.is_empty() || t.starts_with('#') {
            items.push((String::new(), String::new()));
        } else if let Some(last) = items.last_mut() {
            last.1.push('\n');
            last.1.push_str(line);
        }
    }
    items
        .into_iter()
        .filter(|(k, _)| k.ends_with("[x]"))
        .map(|(k, v)| (k.trim_end_matches(". [x]").to_string(), v))
        .collect()
}

/// A done item is proven when it cites (in backticks) a test/function that
/// exists, a script under `scripts/`, or a `cargo`/`pledge` command — or
/// says it was removed, dropped or handed to pledgejs.
fn cites_proof(text: &str, fns: &std::collections::HashSet<String>) -> bool {
    let lower = text.to_ascii_lowercase();
    if ["handed to pledgejs", "removed", "dropped"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return true;
    }
    text.split('`').skip(1).step_by(2).any(|tick| {
        let last = tick.rsplit("::").next().unwrap_or(tick);
        fns.contains(last)
            || tick.starts_with("scripts/")
            || tick.starts_with("cargo ")
            || tick.starts_with("pledge ")
    })
}

/// ROADMAP goal 96 / SECURITY-100 #97: every `[x]` goal in ROADMAP.md,
/// ROADMAP-2.md and SECURITY-100.md names the test (or CI command) that proves it, and that
/// test exists. Like pledgejs's check-security-tests.mjs.
#[test]
fn every_done_goal_names_an_existing_test() {
    let root = repo_root();
    let fns = all_fn_names(&root);
    // Done before this checker existed; the behaviour is a code property
    // with no observable to assert on (memory scrubbing, Unix dir modes on
    // a generated cert dir). Do not add to this list.
    let grandfathered = ["SECURITY-100 #16", "SECURITY-100 #23"];
    let mut missing = Vec::new();
    for (file, label) in [
        ("ROADMAP.md", "ROADMAP"),
        ("ROADMAP-2.md", "ROADMAP-2"),
        ("ROADMAP-3.md", "ROADMAP-3"),
        ("docs/SECURITY-100.md", "SECURITY-100"),
    ] {
        let doc = std::fs::read_to_string(root.join(file)).unwrap();
        for (num, text) in done_items(&doc) {
            let id = format!("{label} #{num}");
            if !grandfathered.contains(&id.as_str()) && !cites_proof(&text, &fns) {
                missing.push(id);
            }
        }
    }
    assert!(
        missing.is_empty(),
        "done goals without a named, existing test: {missing:?}"
    );
}

/// ROADMAP goals 14-16: no performance/quality claim without a published
/// proof, and no unverified "Done" scorecard in the docs.
#[test]
fn no_unproven_marketing_claims() {
    let root = repo_root();
    let pkg = std::fs::read_to_string(root.join("package.json"))
        .unwrap()
        .to_lowercase();
    let readme = std::fs::read_to_string(root.join("README.md"))
        .unwrap()
        .to_lowercase();
    for (name, text) in [("package.json", &pkg), ("README.md", &readme)] {
        for claim in ["rollup-quality", "faster than vite", "faster-than-vite"] {
            assert!(!text.contains(claim), "{name} claims {claim:?}");
        }
    }
    assert!(
        !root.join("docs/ANALYSIS.md").exists(),
        "unverified scorecard is back"
    );
    let arch = std::fs::read_to_string(root.join("docs/ARCHITECTURE.md")).unwrap();
    assert!(
        !arch.contains('\u{2705}'),
        "ARCHITECTURE.md carries a status checkmark"
    );
}

/// ROADMAP-2 goal 138: every diagnostic code has a diagnostics v2 JSON
/// fixture (`tests/fixtures/diagnostics/<code>.json`) for the overlay. It
/// parses as a diagnostics document, round-trips unchanged and points at
/// its docs page, and any code frame matches `code_frame` for the line and
/// column it gives.
#[test]
fn every_diagnostic_code_has_a_json_fixture() {
    use pledgepack_core::policy::{DiagnosticsFile, code_frame};
    let root = repo_root();
    for code in pledgepack_core::policy::codes::ALL {
        let p = root.join(format!("tests/fixtures/diagnostics/{code}.json"));
        let text =
            std::fs::read_to_string(&p).unwrap_or_else(|_| panic!("missing {}", p.display()));
        let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
        let file: DiagnosticsFile = serde_json::from_value(raw.clone())
            .unwrap_or_else(|e| panic!("{code}: not a diagnostics document: {e}"));
        assert_eq!(file.schema_version, 2, "{code}");
        assert_eq!(
            serde_json::to_value(&file).unwrap(),
            raw,
            "{code}: round trip"
        );
        assert!(!file.diagnostics.is_empty(), "{code}");
        for d in &file.diagnostics {
            assert_eq!(d.code, *code);
            assert_eq!(d.docs.as_deref(), Some(*code));
            if let Some(frame) = &d.frame {
                let (line, col) = (d.line.unwrap(), d.column.unwrap());
                let lines: Vec<&str> = frame.lines().collect();
                let first = line as usize + 1 - (lines.len() - 1);
                let mut src = vec![String::new(); first - 1];
                src.extend(
                    lines[..lines.len() - 1]
                        .iter()
                        .map(|l| l.split_once(" | ").map(|x| x.1).unwrap_or("").to_string()),
                );
                assert_eq!(&code_frame(&src.join("\n"), line, col), frame, "{code}");
            }
        }
    }
}

/// ROADMAP-2 goals 138 and 198: every diagnostic code pledgepack can emit
/// has `docs/diagnostics/<code>.md` with cause, fix and example, and every
/// `PP-XXX-NNN` code that appears in the sources is a known code.
#[test]
fn every_diagnostic_code_has_a_docs_page() {
    let root = repo_root();
    for code in pledgepack_core::policy::codes::ALL {
        let p = root.join(format!("docs/diagnostics/{code}.md"));
        let t = std::fs::read_to_string(&p).unwrap_or_else(|_| panic!("missing {}", p.display()));
        for section in ["## Cause", "## Fix", "## Example"] {
            assert!(t.contains(section), "{code}: no {section}");
        }
        assert!(t.starts_with(&format!("# {code}: ")), "{code}: title");
    }
    let re = regex::Regex::new(r"PP-[A-Z]{3}-\d{3}").unwrap();
    let mut stack = vec![root.join("crates")];
    let mut unknown = std::collections::BTreeSet::new();
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name().is_some_and(|n| n != "target") {
                    stack.push(p);
                }
            } else if p.extension().is_some_and(|x| x == "rs")
                && p.components().any(|c| c.as_os_str() == "src")
            {
                let t = std::fs::read_to_string(&p).unwrap_or_default();
                for m in re.find_iter(&t) {
                    if !pledgepack_core::policy::codes::ALL.contains(&m.as_str()) {
                        unknown.insert(format!("{} in {}", m.as_str(), p.display()));
                    }
                }
            }
        }
    }
    assert!(unknown.is_empty(), "codes without docs: {unknown:?}");
}

/// ROADMAP-2 goal 194: the exit-code table in docs/EXIT-CODES.md matches
/// what `pledge` does — one command per documented code, and no code is
/// missing from the table.
#[test]
fn exit_codes_match_the_documented_table() {
    let root = repo_root();
    let doc = std::fs::read_to_string(root.join("docs/EXIT-CODES.md")).unwrap();
    let documented: Vec<i32> = doc
        .lines()
        .filter_map(|l| l.strip_prefix("| "))
        .filter_map(|l| l.split(' ').next()?.parse().ok())
        .collect();
    assert_eq!(documented, [0, 1, 2, 3], "{doc}");
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    std::fs::write(dir.join("pledge.json"), r#"{"entry":["src/missing.ts"]}"#).unwrap();
    std::fs::write(dir.join("p.json"), "{ not json").unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_pledge"))
            .current_dir(dir)
            .args(args)
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
            .status
            .code()
    };
    for (code, args) in [
        (0, &["--version"][..]),
        (1, &["build"][..]),
        (2, &["--no-such-flag"][..]),
        (3, &["--policy", "p.json", "build"][..]),
    ] {
        assert_eq!(run(args), Some(code), "pledge {args:?}");
    }
    assert!(
        dir.join(".pledge/build-diagnostics.json").is_file(),
        "code 3 writes the diagnostics file first"
    );
}

/// ROADMAP-2 goal 179: the security regression corpus in docs/SECURITY.md
/// §9 links every fixed security bug to a test that exists. IDs are unique
/// and in order, so a row cannot be silently dropped or renumbered.
#[test]
fn security_corpus_names_existing_tests() {
    let root = repo_root();
    let fns = all_fn_names(&root);
    let doc = std::fs::read_to_string(root.join("docs/SECURITY.md")).unwrap();
    let start = doc
        .find("<!-- security-corpus -->")
        .expect("corpus start marker");
    let end = doc
        .find("<!-- /security-corpus -->")
        .expect("corpus end marker");
    let mut problems = Vec::new();
    let mut expected = 1;
    for line in doc[start..end].lines().filter(|l| l.starts_with("| SR-")) {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        let id = cells[1];
        if id != format!("SR-{expected:02}") {
            problems.push(format!("{id}: expected SR-{expected:02}"));
        }
        expected += 1;
        let test = cells[3].trim_matches('`');
        if !fns.contains(test) {
            problems.push(format!("{id}: no test named {test}"));
        }
    }
    assert!(expected > 1, "the corpus has no rows");
    assert!(problems.is_empty(), "security corpus: {problems:?}");
}

/// SR-26: the postinstall curl fallback only speaks HTTPS, so a plain-HTTP
/// mirror cannot serve both the archive and its checksum.
#[test]
fn postinstall_downloads_are_https_only() {
    let js = std::fs::read_to_string(repo_root().join("bin/postinstall.js")).unwrap();
    assert!(
        js.contains("'--proto', '=https'"),
        "curl is not pinned to https"
    );
    assert!(!js.contains("=https,http"), "curl allows plain http");
    for line in js.lines() {
        let l = line.trim_start();
        if l.starts_with("//") || l.starts_with('*') {
            continue;
        }
        assert!(
            !l.contains("'http://") && !l.contains("\"http://"),
            "plain-http literal in postinstall: {line}"
        );
    }
}

/// ROADMAP-2 goal 186: every ignored advisory in .cargo/audit.toml and
/// deny.toml carries a dated decision (`# decision: YYYY-MM-DD ...`) and a
/// `review-by` date in its comment block, and both files ignore the same
/// advisories.
#[test]
fn audit_ignores_carry_dated_decisions() {
    fn is_date(s: &str) -> bool {
        let b = s.as_bytes();
        b.len() >= 10
            && b[..10].iter().enumerate().all(|(i, c)| {
                if i == 4 || i == 7 {
                    *c == b'-'
                } else {
                    c.is_ascii_digit()
                }
            })
    }
    let root = repo_root();
    let mut ids_per_file = Vec::new();
    for file in [".cargo/audit.toml", "deny.toml"] {
        let text = std::fs::read_to_string(root.join(file)).unwrap();
        let mut block: Vec<&str> = Vec::new();
        let mut ids = std::collections::BTreeSet::new();
        for line in text.lines() {
            let l = line.trim();
            if l.starts_with('#') {
                block.push(l);
                continue;
            }
            if let Some(id) = l.strip_prefix('"').and_then(|r| r.split('"').next())
                && id.starts_with("RUSTSEC-")
            {
                let decided = block.iter().any(|c| {
                    c.split("decision: ")
                        .nth(1)
                        .is_some_and(|d| is_date(d) && d.len() > 11)
                });
                let reviewed = block
                    .iter()
                    .any(|c| c.split("review-by: ").nth(1).is_some_and(is_date));
                assert!(decided, "{file}: {id} has no dated decision with a reason");
                assert!(reviewed, "{file}: {id} has no review-by date");
                ids.insert(id.to_string());
            }
            block.clear();
        }
        ids_per_file.push(ids);
    }
    assert_eq!(
        ids_per_file[0], ids_per_file[1],
        ".cargo/audit.toml and deny.toml ignore different advisories"
    );
}

#[test]
fn single_config_surface_schema_types_and_file_names() {
    // ROADMAP goal 30: one config object, one schema, generated types.
    let root = repo_root();
    // 1. The committed schema is what the binary accepts.
    let out = Command::new(pledge_bin()).arg("schema").output().unwrap();
    assert!(out.status.success());
    let live: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let committed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".pp-schema.json")).unwrap())
            .unwrap();
    assert_eq!(
        live, committed,
        ".pp-schema.json is stale: run `pledge schema > .pp-schema.json`"
    );

    // 2. index.d.ts is generated from that schema.
    let tmp = tempfile::tempdir().unwrap();
    let dts = tmp.path().join("index.d.ts");
    // Node cannot open `\\?\` verbatim paths.
    let plain = |p: PathBuf| PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\"));
    match Command::new("node")
        .arg(plain(root.join("scripts/generate-config-types.mjs")))
        .arg(plain(root.join(".pp-schema.json")))
        .arg(plain(dts.clone()))
        .output()
    {
        Ok(o) => {
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            let norm = |s: String| s.replace("\r\n", "\n");
            assert_eq!(
                norm(std::fs::read_to_string(&dts).unwrap()),
                norm(std::fs::read_to_string(root.join("index.d.ts")).unwrap()),
                "index.d.ts is stale: run scripts/generate-config-types.mjs"
            );
        }
        Err(_) => eprintln!("node not on PATH — skipping the types check"),
    }

    // 3. A legacy file name builds with a deprecation warning and
    //    `pledge migrate` renames it (the same object in pledge.json and
    //    pledge.config.ts is `json_and_ts_configs_load_the_same_object`).
    let body = r#"{"entry":["src/main.ts"],"outDir":"dist"}"#;
    let legacy = tempfile::tempdir().unwrap();
    let l = legacy.path();
    std::fs::create_dir_all(l.join("src")).unwrap();
    std::fs::write(l.join("src/main.ts"), "console.log(1);\n").unwrap();
    std::fs::write(l.join("pledge.config.json"), body).unwrap();
    let o = Command::new(pledge_bin())
        .arg("--root")
        .arg(l)
        .arg("build")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("pledge.config.json is deprecated"), "{err}");
    let o = Command::new(pledge_bin())
        .arg("--root")
        .arg(l)
        .arg("migrate")
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("renamed pledge.config.json to pledge.json"),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    assert!(l.join("pledge.json").exists() && !l.join("pledge.config.json").exists());
    let o = Command::new(pledge_bin())
        .arg("--root")
        .arg(l)
        .arg("build")
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&o.stderr).contains("deprecated"));
}

/// Every `.rs` file under `dir`, skipping build output.
fn rust_sources(dir: &Path, out: &mut String) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            rust_sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push_str(&std::fs::read_to_string(&p).unwrap_or_default());
            out.push('\n');
        }
    }
}

/// Whether `ident` occurs in `src` as a whole word (`_` counts as a word char).
fn uses_ident(src: &str, ident: &str) -> bool {
    let b = src.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    src.match_indices(ident).any(|(i, _)| {
        let before = i == 0 || !word(b[i - 1]);
        let j = i + ident.len();
        let after = j >= b.len() || !word(b[j]);
        before && after
    })
}

#[test]
fn workspace_has_no_unused_dependencies() {
    // ROADMAP goal 28: dependencies no crate's code names are dropped, and
    // this keeps new ones from creeping in. A dependency kept only for a
    // feature or link side effect goes in KEEP with its reason.
    const KEEP: &[(&str, &str)] = &[
        // The CLI enables miette's `fancy` renderer and installs its hook.
        ("cli", "miette"),
    ];
    let root = repo_root();
    let mut unused = Vec::new();
    let mut inherited = std::collections::HashSet::new();
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root.join("crates"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("Cargo.toml").is_file())
        .collect();
    dirs.push(root.join("native-sys"));
    for dir in dirs {
        let crate_name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let manifest: toml::Value =
            toml::from_str(&std::fs::read_to_string(dir.join("Cargo.toml")).unwrap()).unwrap();
        let mut src = String::new();
        rust_sources(&dir, &mut src);
        // ROADMAP-2 goal 154: `[target.'cfg(..)'.*]` tables too (unused
        // `libc` and `bytemuck` sat there unnoticed).
        let mut tables: Vec<(String, &toml::Value)> = Vec::new();
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(t) = manifest.get(section) {
                tables.push((section.to_string(), t));
            }
            if let Some(targets) = manifest.get("target").and_then(|t| t.as_table()) {
                for (cfg, t) in targets {
                    if let Some(t) = t.get(section) {
                        tables.push((format!("target.{cfg}.{section}"), t));
                    }
                }
            }
        }
        for (section, deps) in tables {
            let Some(deps) = deps.as_table() else {
                continue;
            };
            for (name, spec) in deps {
                if spec.get("workspace").and_then(|w| w.as_bool()) == Some(true) {
                    inherited.insert(name.clone());
                }
                if KEEP.iter().any(|(c, d)| *c == crate_name && d == name) {
                    continue;
                }
                if !uses_ident(&src, &name.replace('-', "_")) {
                    unused.push(format!("{crate_name} [{section}] {name}"));
                }
            }
        }
    }
    // Goal 154: every `[workspace.dependencies]` entry is inherited by a
    // member, and their number only goes down (70 before the goal).
    const MAX_WORKSPACE_DEPS: usize = 68;
    let ws: toml::Value =
        toml::from_str(&std::fs::read_to_string(root.join("Cargo.toml")).unwrap()).unwrap();
    let wdeps = ws["workspace"]["dependencies"].as_table().unwrap();
    for name in wdeps.keys().filter(|n| !inherited.contains(*n)) {
        unused.push(format!(
            "Cargo.toml [workspace.dependencies] {name} (no member inherits it)"
        ));
    }
    assert!(
        unused.is_empty(),
        "unused dependencies:\n{}",
        unused.join("\n")
    );
    assert!(
        wdeps.len() <= MAX_WORKSPACE_DEPS,
        "{} workspace dependencies (ceiling {MAX_WORKSPACE_DEPS})",
        wdeps.len()
    );
}

#[test]
fn new_surface_threats_name_existing_tests() {
    // ROADMAP-2 goal 180: every threat for server bundles, the dev server
    // and island loading names a mitigating test that exists.
    let root = repo_root();
    let fns = all_fn_names(&root);
    let doc = std::fs::read_to_string(root.join("docs/SECURITY.md")).unwrap();
    let start = doc
        .find("<!-- new-surface-threats -->")
        .expect("start marker");
    let end = doc
        .find("<!-- /new-surface-threats -->")
        .expect("end marker");
    let mut surfaces = std::collections::BTreeSet::new();
    let mut problems = Vec::new();
    for line in doc[start..end]
        .lines()
        .filter(|l| l.starts_with("| ") && !l.starts_with("| Surface"))
    {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        surfaces.insert(cells[1].to_string());
        let test = cells[4].trim_matches('`');
        if !fns.contains(test) {
            problems.push(format!("no test named {test}"));
        }
    }
    for s in ["Server bundles", "Dev server", "Island loading"] {
        assert!(surfaces.contains(s), "no threat rows for {s}");
    }
    assert!(problems.is_empty(), "{problems:?}");
}

#[test]
fn zig_toolchain_is_pinned_and_verified() {
    // ROADMAP-2 goal 178: every workflow installs Zig through
    // scripts/install-zig.sh, which checks the tarball against the pins in
    // toolchain/zig.sha256; the pinned version is the one build.zig.zon
    // requires; a file that does not match its pin is refused.
    let root = repo_root();
    let pins = std::fs::read_to_string(root.join("toolchain/zig.sha256")).unwrap();
    let version = pins
        .lines()
        .find_map(|l| l.strip_prefix("ZIG_VERSION "))
        .expect("ZIG_VERSION line")
        .trim()
        .to_string();
    let zon = std::fs::read_to_string(root.join("build.zig.zon")).unwrap();
    assert!(zon.contains(&format!(".minimum_zig_version = \"{version}\"")));
    let mut keys = Vec::new();
    for l in pins
        .lines()
        .filter(|l| !l.starts_with('#') && !l.starts_with("ZIG_VERSION"))
    {
        let cells: Vec<&str> = l.split_whitespace().collect();
        if cells.is_empty() {
            continue;
        }
        assert_eq!(cells.len(), 3, "{l}");
        assert!(
            cells[1].len() == 64 && cells[1].bytes().all(|b| b.is_ascii_hexdigit()),
            "{l}"
        );
        assert!(cells[2].contains(&version), "{l}");
        keys.push(cells[0].to_string());
    }
    for k in [
        "x86_64-linux",
        "aarch64-linux",
        "x86_64-macos",
        "aarch64-macos",
        "x86_64-windows",
    ] {
        assert!(keys.iter().any(|x| x == k), "no pin for {k}");
    }
    for wf in [".github/workflows/ci.yml", ".github/workflows/release.yml"] {
        let y = std::fs::read_to_string(root.join(wf)).unwrap();
        assert!(
            !y.contains("setup-zig"),
            "{wf} installs Zig without the pinned hash check"
        );
        if y.contains("zig build") {
            assert!(
                y.contains("scripts/install-zig.sh"),
                "{wf} builds with Zig but never installs the pinned one"
            );
        }
    }
    // The verifier refuses a file that is not the pinned tarball. Paths are
    // relative to the repo root, so any bash (Git Bash, WSL, Linux) finds them.
    let fake_dir = root.join("target").join("zig-verify-test");
    std::fs::create_dir_all(&fake_dir).unwrap();
    std::fs::write(fake_dir.join("zig.tar.xz"), b"not zig").unwrap();
    match Command::new("bash")
        .current_dir(&root)
        .args([
            "scripts/install-zig.sh",
            "--verify",
            "target/zig-verify-test/zig.tar.xz",
            "x86_64-linux",
        ])
        .output()
    {
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(!o.status.success(), "a non-matching file passed: {err}");
            if err.contains("install-zig") {
                assert!(err.contains("sha256 mismatch"), "{err}");
            } else {
                eprintln!("bash could not run the script ({err}) — skipping the verifier run");
            }
        }
        Err(_) => eprintln!("bash not on PATH — skipping the verifier run"),
    }
}

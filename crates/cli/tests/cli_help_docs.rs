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

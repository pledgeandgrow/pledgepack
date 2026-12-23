//! Repository gates for the CI, reproducibility and supply-chain goals of
//! ROADMAP-2 (149, 155, 181, 182, 183, 185, 196, 199) and ROADMAP goals 38
//! and 66.
//!
//! Most of those goals are "done when a CI job does X". These tests pin
//! that the jobs exist, run the right scripts and are blocking (no
//! `continue-on-error`), and run the scripts' local behaviour where they
//! can (the supply-chain store, the golden-file pins, `scripts/timed.sh`,
//! `scripts/hash-tree.mjs`, `scripts/setup --check`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// The block of job `name` in a workflow: from `  name:` to the next job.
fn job(yml: &str, name: &str) -> String {
    let yml = yml.replace("\r\n", "\n");
    let header = format!("\n  {name}:\n");
    let start = yml
        .find(&header)
        .unwrap_or_else(|| panic!("workflow has no job `{name}`"));
    let body = &yml[start + header.len()..];
    let end = body
        .match_indices('\n')
        .map(|(i, _)| i + 1)
        .find(|&i| {
            let rest = &body[i..];
            rest.len() > 2
                && rest.starts_with("  ")
                && !rest.starts_with("   ")
                && !rest.starts_with("  #")
                && rest[2..].split('\n').next().unwrap_or("").ends_with(':')
        })
        .unwrap_or(body.len());
    body[..end].to_string()
}

fn assert_blocking(block: &str, name: &str) {
    assert!(
        !block
            .lines()
            .any(|l| l.trim_start().starts_with("continue-on-error")),
        "job `{name}` must be blocking (no continue-on-error)"
    );
}

/// `bash <script> args`, or `None` when no usable bash is on PATH (the
/// Windows `bash.exe` of WSL without a distribution, for instance).
fn bash(args: &[&str], marker: &str) -> Option<std::process::Output> {
    let o = Command::new("bash")
        .current_dir(repo_root())
        .args(args)
        .output()
        .ok()?;
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    if all.contains(marker) {
        Some(o)
    } else {
        eprintln!("bash could not run {args:?} ({all}); skipping");
        None
    }
}

// ── ROADMAP-2 goal 149: release build time ───────────────────────────────

#[test]
fn release_build_time_job_tracks_a_15_minute_limit() {
    let ci = read(".github/workflows/ci.yml");
    let block = job(&ci, "release-build-time");
    assert_blocking(&block, "release-build-time");
    assert!(
        block.contains("bash scripts/timed.sh --max-seconds 900"),
        "{block}"
    );
    assert!(
        block.contains("cargo build --release --locked -p pledgepack-cli"),
        "{block}"
    );
    // Cold on purpose: no build cache in this job.
    assert!(!block.contains("rust-cache"), "{block}");
    // The script itself: over the limit is a failure (exit 3), under is not.
    if let Some(o) = bash(
        &[
            "scripts/timed.sh",
            "--max-seconds",
            "0",
            "--label",
            "t",
            "--",
            "sleep",
            "2",
        ],
        "timed.sh",
    ) {
        assert_eq!(o.status.code(), Some(3), "{o:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("over the 0s limit"));
    }
    if let Some(o) = bash(
        &["scripts/timed.sh", "--max-seconds", "600", "--", "true"],
        "timed.sh",
    ) {
        assert!(o.status.success(), "{o:?}");
    }
}

// ── ROADMAP-2 goal 181: identical output on Linux, macOS and Windows ────

#[test]
fn cross_os_output_job_compares_three_oses() {
    let ci = read(".github/workflows/ci.yml");
    let build = job(&ci, "cross-os-output");
    assert_blocking(&build, "cross-os-output");
    assert!(
        build.contains("os: [ubuntu-latest, macos-latest, windows-latest]"),
        "{build}"
    );
    assert!(build.contains("scripts/repro-build.sh"), "{build}");
    assert!(build.contains("node scripts/hash-tree.mjs"), "{build}");
    let cmp = job(&ci, "cross-os-output-compare");
    assert_blocking(&cmp, "cross-os-output-compare");
    assert!(cmp.contains("needs: cross-os-output"), "{cmp}");
    assert!(
        cmp.contains("for os in macos-latest windows-latest"),
        "{cmp}"
    );
    assert!(cmp.contains("diff -u") && cmp.contains("status=1"), "{cmp}");
}

/// ROADMAP goal 38: CI builds the fixture twice on two OSes and compares
/// all trees byte for byte (`pledge verify-dist --against`).
#[test]
fn reproducible_jobs_build_twice_on_two_oses() {
    let ci = read(".github/workflows/ci.yml");
    let build = job(&ci, "reproducible");
    assert_blocking(&build, "reproducible");
    assert!(
        build.contains("os: [ubuntu-latest, windows-latest]"),
        "{build}"
    );
    assert!(
        build.contains("repro/run1") && build.contains("repro/run2"),
        "{build}"
    );
    assert!(
        build.contains("verify-dist repro/run1 --against repro/run2"),
        "{build}"
    );
    // The fixture builds with its policy; `.pledge/` is ignored elsewhere,
    // so the file must stay tracked (it was missing before 2026-12-13).
    let tracked = Command::new("git")
        .current_dir(repo_root())
        .args([
            "ls-files",
            "--error-unmatch",
            "tests/fixtures/repro/.pledge/build-policy.json",
        ])
        .output();
    if let Ok(o) = tracked {
        assert!(
            o.status.success(),
            "tests/fixtures/repro/.pledge/build-policy.json is not tracked"
        );
    }
    let cmp = job(&ci, "reproducible-compare");
    assert_blocking(&cmp, "reproducible-compare");
    assert!(cmp.contains("needs: reproducible"), "{cmp}");
    assert!(
        cmp.contains("verify-dist repro/repro-ubuntu-latest --against repro/repro-windows-latest"),
        "{cmp}"
    );
}

#[test]
fn hash_tree_lists_files_in_a_stable_order() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("b/c")).unwrap();
    std::fs::write(t.path().join("b/c/z.js"), b"z").unwrap();
    std::fs::write(t.path().join("a.js"), b"a").unwrap();
    // Relative script path: node cannot load a verbatim (`\\?\`) path.
    let Ok(o) = Command::new("node")
        .current_dir(repo_root())
        .arg("scripts/hash-tree.mjs")
        .arg(t.path())
        .output()
    else {
        eprintln!("node not installed; skipping");
        return;
    };
    assert!(o.status.success(), "{o:?}");
    let hex = |b: &[u8]| hex_digest(&Sha256::digest(b));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        format!("{}  a.js\n{}  b/c/z.js\n", hex(b"a"), hex(b"z"))
    );
}

// ── ROADMAP-2 goal 182: reproducible pledge binaries ─────────────────────

#[test]
fn reproducible_binary_job_builds_twice_and_compares() {
    let ci = read(".github/workflows/ci.yml");
    let block = job(&ci, "reproducible-binary");
    assert_blocking(&block, "reproducible-binary");
    assert!(block.contains("runs-on: ubuntu-latest"), "{block}");
    assert!(block.contains("bash scripts/repro-binary.sh"), "{block}");
    let script = read("scripts/repro-binary.sh");
    // Two copies at different paths, remapped, with a fixed epoch, compared.
    for needle in [
        "git -C \"$ROOT\" archive",
        // Remapped by a rustc wrapper, not RUSTFLAGS (cargo would hash the
        // per-copy paths into -C metadata).
        "RUSTC_WRAPPER=\"$WRAPPER\"",
        "--remap-path-prefix=$REPRO_SRC_DIR=",
        "REPRO_SRC_DIR=\"$dir\"",
        "SOURCE_DATE_EPOCH",
        "build_copy \"$A\"",
        "build_copy \"$B\"",
        "if [ \"$HASH_A\" != \"$HASH_B\" ]",
    ] {
        assert!(script.contains(needle), "repro-binary.sh lacks {needle}");
    }
}

// ── ROADMAP-2 goal 183: `pledge verify` on the default template ──────────

#[test]
fn verify_default_template_job_runs_on_every_pull_request() {
    let ci = read(".github/workflows/ci.yml").replace("\r\n", "\n");
    let on = &ci[ci.find("\non:\n").expect("on:")..ci.find("\njobs:\n").unwrap()];
    assert!(on.contains("pull_request:"), "{on}");
    let block = job(&ci, "verify-default-template");
    assert_blocking(&block, "verify-default-template");
    assert!(block.contains("repository: ${{ github.repository_owner }}/pledgejs"));
    assert!(
        block.contains("node scripts/verify-default-template.mjs"),
        "{block}"
    );
    let script = read("scripts/verify-default-template.mjs");
    for needle in [
        "template: 'default'",
        "pledge(['verify'], appDir)",
        "cold: build caches deleted",
        "warm: caches kept",
        "tampered.code === 1",
    ] {
        assert!(
            script.contains(needle),
            "verify-default-template.mjs lacks {needle}"
        );
    }
}

// ── ROADMAP-2 goal 185: audits or exemptions for every dependency ────────

/// `(name, version)` of every crates.io package in a Cargo.lock.
fn locked_registry_crates(lock: &str) -> BTreeSet<(String, String)> {
    let v: toml::Value = toml::from_str(lock).expect("Cargo.lock parses");
    v.get("package")
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .filter(|p| {
            p.get("source")
                .and_then(|s| s.as_str())
                .is_some_and(|s| s.starts_with("registry+"))
        })
        .map(|p| {
            (
                p["name"].as_str().unwrap().to_string(),
                p["version"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

const CRITERIA: [&str; 2] = ["safe-to-deploy", "safe-to-run"];

/// Everything wrong with a cargo-vet-layout store against a lockfile.
fn vet_problems(lock: &str, config: &str, audits: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let config: toml::Value = toml::from_str(config).expect("config.toml parses");
    let audits: toml::Value = toml::from_str(audits).expect("audits.toml parses");
    let mut certified: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut exempted: BTreeSet<(String, String)> = BTreeSet::new();
    let empty = toml::value::Table::new();

    for (name, entries) in config
        .get("exemptions")
        .and_then(|e| e.as_table())
        .unwrap_or(&empty)
    {
        for e in entries.as_array().into_iter().flatten() {
            let version = e.get("version").and_then(|v| v.as_str()).unwrap_or("");
            let criteria = e.get("criteria").and_then(|v| v.as_str()).unwrap_or("");
            if !CRITERIA.contains(&criteria) {
                problems.push(format!("exemption {name}@{version}: criteria {criteria:?}"));
            }
            certified
                .entry(name.clone())
                .or_default()
                .insert(version.to_string());
            exempted.insert((name.clone(), version.to_string()));
        }
    }

    let mut deltas: Vec<(String, String, String)> = Vec::new();
    for (name, entries) in audits
        .get("audits")
        .and_then(|e| e.as_table())
        .unwrap_or(&empty)
    {
        for a in entries.as_array().into_iter().flatten() {
            let who_ok = match a.get("who") {
                Some(toml::Value::String(s)) => !s.trim().is_empty(),
                Some(toml::Value::Array(v)) => !v.is_empty(),
                _ => false,
            };
            let criteria = a.get("criteria").and_then(|v| v.as_str()).unwrap_or("");
            let notes = a.get("notes").and_then(|v| v.as_str()).unwrap_or("");
            if !who_ok || !CRITERIA.contains(&criteria) || notes.trim().is_empty() {
                problems.push(format!(
                    "audit of {name} needs `who`, `criteria` (safe-to-deploy/safe-to-run) and `notes`"
                ));
                continue;
            }
            match (
                a.get("version").and_then(|v| v.as_str()),
                a.get("delta").and_then(|v| v.as_str()),
            ) {
                (Some(v), None) => {
                    certified
                        .entry(name.clone())
                        .or_default()
                        .insert(v.to_string());
                }
                (None, Some(d)) => match d.split_once("->") {
                    Some((from, to)) => {
                        deltas.push((name.clone(), from.trim().to_string(), to.trim().to_string()))
                    }
                    None => problems.push(format!("audit of {name}: bad delta {d:?}")),
                },
                _ => problems.push(format!(
                    "audit of {name} needs exactly one of `version` or `delta`"
                )),
            }
        }
    }
    // A delta certifies its target once its base is certified.
    loop {
        let mut grew = false;
        for (name, from, to) in &deltas {
            let set = certified.entry(name.clone()).or_default();
            if set.contains(from) && set.insert(to.clone()) {
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }

    let locked = locked_registry_crates(lock);
    for (name, version) in &locked {
        if !certified.get(name).is_some_and(|s| s.contains(version)) {
            problems.push(format!(
                "{name}@{version} is in Cargo.lock but neither audited (supply-chain/audits.toml) nor exempted (supply-chain/config.toml)"
            ));
        }
    }
    for (name, version) in &exempted {
        if !locked.contains(&(name.clone(), version.clone())) {
            problems.push(format!(
                "stale exemption {name}@{version}: not in Cargo.lock any more, remove it"
            ));
        }
    }
    problems
}

#[test]
fn every_locked_crate_is_audited_or_exempted() {
    let problems = vet_problems(
        &read("Cargo.lock"),
        &read("supply-chain/config.toml"),
        &read("supply-chain/audits.toml"),
    );
    assert!(
        problems.is_empty(),
        "supply-chain store out of date:\n  {}",
        problems.join("\n  ")
    );
}

#[test]
fn supply_chain_gate_rejects_unreviewed_and_stale_entries() {
    let lock = r#"
version = 4
[[package]]
name = "a"
version = "1.0.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "b"
version = "2.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "local"
version = "0.1.0"
"#;
    let config = r#"
[cargo-vet]
version = "0.10"
[[exemptions.a]]
version = "1.0.0"
criteria = "safe-to-deploy"
[[exemptions.b]]
version = "2.0.0"
criteria = "safe-to-deploy"
"#;
    let delta = r#"
[[audits.a]]
who = "Reviewer <r@example.invalid>"
criteria = "safe-to-deploy"
delta = "1.0.0 -> 1.0.1"
notes = "Read the diff: one bounds check added."
"#;
    // The delta from the exempted 1.0.0 certifies the locked 1.0.1, but the
    // 1.0.0 exemption no longer matches anything locked.
    assert_eq!(
        vet_problems(lock, config, delta),
        vec!["stale exemption a@1.0.0: not in Cargo.lock any more, remove it".to_string()]
    );
    // Without the audit, the bumped crate is unreviewed.
    let p = vet_problems(lock, config, "[audits]\n");
    assert!(
        p.iter()
            .any(|m| m.starts_with("a@1.0.1 is in Cargo.lock but neither")),
        "{p:?}"
    );
    // An audit without notes does not count.
    let p = vet_problems(
        lock,
        config,
        &delta.replace("notes = \"Read the diff: one bounds check added.\"", ""),
    );
    assert!(p.iter().any(|m| m.contains("needs `who`")), "{p:?}");
    // A path (workspace) package needs nothing.
    assert!(!p.iter().any(|m| m.contains("local")), "{p:?}");
}

#[test]
fn supply_chain_review_is_not_overdue() {
    let config = read("supply-chain/config.toml");
    let date = config
        .lines()
        .find_map(|l| l.trim().strip_prefix("# review-by:"))
        .expect("supply-chain/config.toml has a `# review-by:` date")
        .trim()
        .to_string();
    let p: Vec<i64> = date.split('-').map(|x| x.parse().unwrap()).collect();
    // Days since 1970-01-01 (Howard Hinnant's algorithm).
    let (y, m, d) = (p[0], p[1], p[2]);
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let day = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        / 86_400;
    assert!(
        today <= day,
        "the baseline exemptions in supply-chain/config.toml were due for review on {date}"
    );
}

#[test]
fn vet_job_runs_the_supply_chain_gate() {
    let ci = read(".github/workflows/ci.yml");
    let block = job(&ci, "vet");
    assert_blocking(&block, "vet");
    assert!(
        block.contains("--test repo_gates -- supply_chain every_locked_crate"),
        "{block}"
    );
    assert!(
        block.contains("check advisories bans licenses sources"),
        "{block}"
    );
}

// ── ROADMAP-2 goal 196: Contract v3 golden files, byte for byte ──────────

#[test]
fn contract_v3_golden_files_match_their_pins() {
    let root = repo_root();
    let dir = root.join("tests/fixtures/contract-v3");
    let attrs = std::fs::read_to_string(dir.join(".gitattributes")).unwrap();
    assert!(attrs.contains("*.json -text"), "no EOL conversion: {attrs}");
    let sums = std::fs::read_to_string(dir.join("SHA256SUMS")).unwrap();
    let mut names = Vec::new();
    for line in sums.lines().filter(|l| !l.trim().is_empty()) {
        let (want, name) = line.split_once("  ").expect("`<sha256>  <file>`");
        let bytes = std::fs::read(dir.join(name)).unwrap();
        assert!(
            !bytes.contains(&b'\r'),
            "{name} has CR bytes in this checkout"
        );
        assert_eq!(hex_digest(&Sha256::digest(&bytes)), want, "{name}");
        names.push(name.to_string());
    }
    for golden in [
        "build-policy-v2.json",
        "diagnostics-v2.json",
        "manifest-v3.json",
    ] {
        assert!(
            names.iter().any(|n| n == golden),
            "SHA256SUMS does not pin {golden}"
        );
    }
    // pledgejs's copies, when a checkout is next to this one.
    let pledgejs = std::env::var_os("PLEDGEJS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("../pledgejs"));
    let theirs = pledgejs.join("packages/bundler-pledgepack/test/fixtures/contract-v3");
    if theirs.is_dir() {
        for n in &names {
            assert_eq!(
                std::fs::read(theirs.join(n)).unwrap_or_default(),
                std::fs::read(dir.join(n)).unwrap(),
                "pledgejs's {n} differs from pledgepack's"
            );
        }
    } else {
        eprintln!(
            "no pledgejs checkout at {}; compared the pins only",
            pledgejs.display()
        );
    }
    let ci = read(".github/workflows/ci.yml");
    let block = job(&ci, "contract-v3-golden");
    assert_blocking(&block, "contract-v3-golden");
    assert!(
        block.contains("bash scripts/check-contract-golden.sh pledgejs"),
        "{block}"
    );
}

// ── ROADMAP-2 goal 199: single-command contributor setup ─────────────────

#[test]
fn setup_job_runs_in_a_clean_container() {
    let ci = read(".github/workflows/ci.yml");
    let block = job(&ci, "setup-clean-container");
    assert_blocking(&block, "setup-clean-container");
    assert!(block.contains("container: ubuntu:24.04"), "{block}");
    assert!(block.contains("run: bash scripts/setup\n"), "{block}");
    assert!(block.contains("bash scripts/setup --check"), "{block}");
    assert!(block.contains("cargo test --workspace --locked"), "{block}");
    // The versions setup checks are the pinned ones.
    let msrv = read("Cargo.toml")
        .lines()
        .find_map(|l| l.strip_prefix("rust-version = \""))
        .map(|v| v.trim_end_matches('"').to_string())
        .unwrap();
    let zig = read("toolchain/zig.sha256")
        .lines()
        .find_map(|l| l.strip_prefix("ZIG_VERSION "))
        .unwrap()
        .trim()
        .to_string();
    if let Some(o) = bash(&["scripts/setup", "--check"], "pledgepack setup") {
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(
            out.contains(&format!("wants: rust >= {msrv}, zig {zig}, node >= 20.19")),
            "{out}"
        );
    }
}

// ── ROADMAP-2 goal 155 and ROADMAP goal 66: weekly comparisons ───────────

#[test]
fn weekly_differential_and_bench_jobs_exist() {
    let wf = read(".github/workflows/weekly.yml");
    assert!(
        wf.contains("schedule:") && wf.contains("cron:"),
        "not scheduled"
    );
    let diff = job(&wf, "differential");
    assert_blocking(&diff, "differential");
    assert!(diff.contains("node bench/differential/run.mjs"), "{diff}");
    assert!(diff.contains("--gate"), "{diff}");
    assert!(
        diff.contains("--ignore-scripts"),
        "installs must not run scripts"
    );
    let bench = job(&wf, "bench");
    assert!(bench.contains("node run.mjs"), "{bench}");
    // The triage file parses and every entry carries a decision and a note.
    let triage: serde_json::Value =
        serde_json::from_str(&read("bench/differential/triage.json")).unwrap();
    for (name, t) in triage["packages"].as_object().unwrap() {
        for k in ["decision", "note", "date"] {
            assert!(
                t[k].as_str().is_some_and(|s| !s.is_empty()),
                "triage entry {name} has no {k}"
            );
        }
    }
}

// ── ROADMAP-2 goal 200: 1.0 readiness review ─────────────────────────────

/// Numbers of the goals in a register that are open (`[ ]`) or partial
/// (`[~]`).
fn not_done(doc: &str) -> Vec<String> {
    doc.lines()
        .filter_map(|l| {
            let t = l.trim_start();
            let num: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
            let rest = &t[num.len()..];
            (!num.is_empty() && (rest.starts_with(". [ ]") || rest.starts_with(". [~]")))
                .then_some(num)
        })
        .collect()
}

#[test]
fn readiness_review_lists_every_open_goal() {
    let review = read("docs/READINESS-1.0.md");
    let mut missing = Vec::new();
    for (file, prefix) in [
        ("ROADMAP.md", "R1"),
        ("ROADMAP-2.md", "R2"),
        ("ROADMAP-3.md", "R3"),
        ("docs/SECURITY-100.md", "S"),
    ] {
        for n in not_done(&read(file)) {
            let id = format!("| {prefix}-{n} |");
            if !review.contains(&id) {
                missing.push(format!("{prefix}-{n}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "docs/READINESS-1.0.md has no row for these open goals: {missing:?}"
    );
}

/// Lowercase hex of a digest (sha2 0.11 digests are not `LowerHex`).
fn hex_digest(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// ROADMAP goals 80 and 82 (SECURITY-100 #82, #84): the release publishes to
/// npm with provenance, and the SBOM sits in `artifacts/` before the signing
/// loop runs, so it gets a checksum, a cosign signature, a certificate and a
/// Sigstore bundle like the archives. The v0.5.0 release carries all of them.
/// pledgepack 0.5.0's postinstall extracted the Windows zip with
/// Windows PowerShell only; run from PowerShell 7 it loaded pwsh's Archive
/// module, failed with exit 0 and left no binary. System32's bsdtar goes
/// first now, and the PowerShell fallback makes errors fatal.
#[test]
fn postinstall_extracts_windows_zips_with_system_tar_first() {
    let js = read("bin/postinstall.js").replace("\r\n", "\n");
    let f = &js[js.find("function extractZip(").expect("extractZip")..];
    let f = &f[..f.find("\n}\n").expect("end of extractZip")];
    let tar = f.find("'System32', 'tar.exe'").expect("System32 tar.exe");
    let ps = f
        .find("spawnSync('powershell'")
        .expect("PowerShell fallback");
    assert!(tar < ps, "bsdtar must be tried before PowerShell");
    assert!(f.contains("$ErrorActionPreference = 'Stop'"));
    assert!(f.contains("delete env.PSModulePath"));
    assert!(js.contains("if (!extractZip(archivePath, destDir))"));
}

#[test]
fn release_publishes_with_provenance_and_signs_the_sbom() {
    let yml = read(".github/workflows/release.yml").replace("\r\n", "\n");
    assert!(
        yml.contains("npm publish --access public --provenance"),
        "the npm publish step lost --provenance"
    );
    let sbom = yml
        .find("output-file: artifacts/sbom.cdx.json")
        .expect("the SBOM is not written into artifacts/");
    let sign = yml
        .find("- name: Sign artifacts")
        .expect("release.yml has no signing step");
    assert!(sbom < sign, "the SBOM is generated after the signing step");
    let signing = &yml[sign..];
    assert!(signing.contains("for f in *; do"));
    assert!(signing.contains("--bundle \"$f.sigstore.json\""));
    // The SBOM is not on the skip list of the signing loop.
    let skip = signing
        .lines()
        .find(|l| l.trim_start().starts_with("*.sha256|"))
        .expect("signing loop skip list");
    assert!(!skip.contains("sbom"), "the signing loop skips the SBOM");
}

/// `/// <reference types="pledgepack/client" />` finds the types of what a
/// module can import, and they cover the kinds the bundler knows.
#[test]
fn client_types_are_in_the_package() {
    let package: serde_json::Value = serde_json::from_str(&read("package.json")).unwrap();
    assert_eq!(package["exports"]["./client"]["types"], "./client.d.ts");
    let files = package["files"].as_array().unwrap();
    assert!(files.iter().any(|f| f == "client.d.ts"));
    let types = read("client.d.ts");
    for name in [
        "*.module.css",
        "*.module.scss",
        "*.css",
        "*?raw",
        "*?url",
        "*?inline",
        "*.svg",
        "*.png",
        "*.woff2",
        "*.mp4",
        "*.yaml",
        "*.toml",
        "*.csv",
    ] {
        assert!(
            types.contains(&format!("declare module '{name}'")),
            "{name}"
        );
    }
    for name in ["glob<", "hot?: PledgeHot", "env: ImportMetaEnv", "BASE_URL"] {
        assert!(types.contains(name), "{name}");
    }
}

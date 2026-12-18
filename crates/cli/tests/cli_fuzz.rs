//! ROADMAP-2 goal 166: no panics on any input — a fuzz job over the CLI
//! entry points.
//!
//! Each case writes a project whose files (`pledge.json`, `package.json`,
//! `index.html`, a TS entry, `.env`, `tsconfig.json`, a build policy, a
//! `pledge.config.ts`) are absent, valid, mutated (truncated, bytes
//! flipped, spliced) or random bytes, then runs the real `pledge` binary
//! with a generated command line. Any panic fails: exit code 101, the
//! crash hook's message, or a crash report. Errors (any other exit code)
//! are fine — returning an error is the point.
//!
//! Commands that reach the network (`update`, `plugin`, `create`), serve
//! (`dev`, `preview`, `serve`, `playground`, `analyze` without
//! `--manifest` even with `--json`, `--watch`), run other tools (`test`, `bench`) or
//! change global state (`hooks`, `cache rotate-key`, `cache clear`) are not
//! fuzzed. Generated values never contain path separators or `..`, every
//! run's working directory is a temp project, and `HOME`/`APPDATA`/temp
//! point inside it.
//!
//! `PLEDGE_FUZZ_CASES` sets the number of cases (default 24; CI's
//! `cli-fuzz` job runs more).

use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const VALID_FILES: &[(&str, &str)] = &[
    (
        "pledge.json",
        r#"{ "entry": ["src/index.ts"], "outDir": "dist", "security": { "sri": true } }"#,
    ),
    (
        "package.json",
        r#"{ "name": "fz", "version": "1.0.0", "type": "module", "dependencies": {} }"#,
    ),
    (
        "index.html",
        "<!doctype html><html><head><title>t</title></head><body><script type=\"module\" src=\"/src/index.ts\"></script></body></html>",
    ),
    (
        "src/index.ts",
        "import { x } from './x';\nconst y: number = x + 1;\nconsole.log(y, import.meta.env.MODE);\nexport default y;\n",
    ),
    ("src/x.ts", "export const x = 41;\n"),
    (".env", "PUBLIC_A=1\nSECRET_B=two\n"),
    (
        "tsconfig.json",
        r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["src/*"] } } }"#,
    ),
    (
        ".pledge/build-policy.json",
        r#"{ "schema_version": 2, "mode": "strict", "framework": "pledgestack", "entries": [ { "id": "route:/", "kind": "route", "file": "src/index.ts", "routes": ["/"] } ] }"#,
    ),
    (
        "pledge.config.ts",
        "export default { entry: ['src/index.ts'], outDir: 'dist' };\n",
    ),
];

/// What becomes of one project file.
#[derive(Debug, Clone)]
enum FileCase {
    Absent,
    Valid,
    Truncated(usize),
    Flipped(Vec<(usize, u8)>),
    Spliced(usize, String),
    Random(Vec<u8>),
}

fn file_case() -> impl Strategy<Value = FileCase> {
    prop_oneof![
        3 => Just(FileCase::Absent),
        4 => Just(FileCase::Valid),
        2 => any::<usize>().prop_map(FileCase::Truncated),
        2 => prop::collection::vec((any::<usize>(), any::<u8>()), 1..6).prop_map(FileCase::Flipped),
        2 => (any::<usize>(), "[\\PC]{0,40}").prop_map(|(at, s)| FileCase::Spliced(at, s)),
        1 => prop::collection::vec(any::<u8>(), 0..200).prop_map(FileCase::Random),
    ]
}

fn apply(valid: &str, case: &FileCase) -> Option<Vec<u8>> {
    let v = valid.as_bytes();
    Some(match case {
        FileCase::Absent => return None,
        FileCase::Valid => v.to_vec(),
        FileCase::Truncated(n) => v[..n % (v.len() + 1)].to_vec(),
        FileCase::Flipped(flips) => {
            let mut b = v.to_vec();
            for (at, byte) in flips {
                if !b.is_empty() {
                    let i = at % b.len();
                    b[i] = *byte;
                }
            }
            b
        }
        FileCase::Spliced(at, s) => {
            let i = at % (v.len() + 1);
            let mut b = v[..i].to_vec();
            b.extend_from_slice(s.as_bytes());
            b.extend_from_slice(&v[i..]);
            b
        }
        FileCase::Random(b) => b.clone(),
    })
}

/// Flags every project command accepts (`=` marks one that takes a value).
const COMMON: &[&str] = &[
    "--root=",
    "--config=",
    "--framework=",
    "--policy=",
    "--strict",
];

/// Subcommands safe to run unattended (see the module docs), with the
/// flags each accepts; `--watch`, `--port` and other blocking flags are
/// left out.
const COMMANDS: &[(&[&str], &[&str])] = &[
    (
        &["build"],
        &[
            "--out-dir=",
            "--no-sourcemap",
            "--profile",
            "--verify",
            "--type-check",
            "--check-budgets",
            "--offline",
            "--env=",
        ],
    ),
    // Without --manifest, analyze builds and then serves its treemap until
    // stopped, --json or not; with it, it reports and exits.
    (
        &["analyze", "--json", "--manifest", "dist/manifest.json"],
        &["--graph", "--out="],
    ),
    (&["doctor"], &[]),
    (&["why", "src/x.ts"], &[]),
    (&["config"], &[]),
    (&["migrate", "--dry-run"], &[]),
    (&["migrate"], &["--dry-run"]),
    (&["verify-dist", "dist"], &["--against="]),
    (&["explain", "--json", "src/x.ts"], &[]),
    (&["generate-env-types"], &[]),
    (&["schema"], &["--output="]),
    (&["completions"], &["--shell="]),
    (&["manpages", "--output", "man"], &[]),
    (&["init"], &["--force"]),
    (&["clean"], &["--deep"]),
    (&["cache", "stats"], &[]),
    (&["env", "audit"], &[]),
    (&["env", "example"], &[]),
];

/// Flags from other commands and nonsense, for the minority of cases that
/// exercise argument errors.
const FOREIGN: &[&str] = &[
    "--json",
    "--help",
    "-h",
    "--version",
    "--unknown-flag",
    "-x",
    "--shell",
    "--against",
    "--deep",
];

/// Values never form a path outside the project: no separators, no `..`.
fn value() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(".".to_string()),
        Just("dist".to_string()),
        Just("pledge.json".to_string()),
        Just("pledge.config.ts".to_string()),
        Just("src".to_string()),
        Just("production".to_string()),
        Just("pledgestack".to_string()),
        Just("react".to_string()),
        Just("bash".to_string()),
        Just(String::new()),
        Just("-".to_string()),
        Just("--".to_string()),
        Just("999999999999999999999".to_string()),
        Just("%s%n{}".to_string()),
        "[a-zA-Z0-9_ .éü日本😀=-]{0,24}".prop_filter("no ..", |s| !s.contains("..")),
    ]
}

/// A value for `flag`: a plausible one most of the time.
fn value_for(flag: &str) -> BoxedStrategy<String> {
    let plausible: &[&str] = match flag {
        "--framework" => &["pledgestack", "none"],
        "--shell" => &["bash", "zsh", "fish", "powershell", "elvish"],
        "--env" => &["production", "development", "staging"],
        "--config" => &["pledge.json", "pledge.config.ts", "tsconfig.json"],
        "--policy" => &[".pledge/build-policy.json", "pledge.json"],
        "--root" => &[".", "src"],
        "--manifest" | "--against" => &["dist/manifest.json", "dist"],
        _ => &["dist", "out", "report.json"],
    };
    let plausible: Vec<String> = plausible.iter().map(|s| s.to_string()).collect();
    prop_oneof![4 => prop::sample::select(plausible), 1 => value()].boxed()
}

fn args() -> impl Strategy<Value = Vec<String>> {
    (0..COMMANDS.len()).prop_flat_map(|ci| {
        let (cmd, own) = COMMANDS[ci];
        let valid: Vec<&'static str> = own.iter().chain(COMMON).copied().collect();
        let flag = prop_oneof![
            6 => prop::sample::select(valid).prop_flat_map(|f| {
                match f.strip_suffix('=') {
                    Some(name) => value_for(name).prop_map(move |v| vec![name.to_string(), v]).boxed(),
                    None => Just(vec![f.to_string()]).boxed(),
                }
            }),
            1 => (prop::sample::select(FOREIGN.to_vec()), prop::option::weighted(0.3, value()))
                .prop_map(|(f, v)| std::iter::once(f.to_string()).chain(v).collect()),
        ];
        (
            prop::collection::vec(flag, 0..4),
            // A stray positional argument now and then (a usage error).
            prop::option::weighted(0.1, value()).prop_map(|v| v.into_iter().collect::<Vec<_>>()),
        )
            .prop_map(move |(flags, positional)| {
                let mut a: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
                for f in flags {
                    a.extend(f);
                }
                a.extend(positional);
                a
            })
    })
}

/// Run `pledge` in `dir` with a deadline; `(exit code, stderr)`.
fn run(dir: &Path, args: &[String]) -> (Option<i32>, String) {
    let home = dir.join(".home");
    let tmp = dir.join(".tmp");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&tmp).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(args)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", &home)
        .env("LOCALAPPDATA", &home)
        .env("XDG_CACHE_HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("TMP", &tmp)
        .env("TEMP", &tmp)
        .env("TMPDIR", &tmp)
        .env("PLEDGE_CRASH_DIR", dir.join(".crash"))
        .env("NO_COLOR", "1")
        .env("CI", "1")
        .env_remove("RUST_BACKTRACE")
        .env_remove("PLEDGE_DIST_SIGN_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pledge");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut err = String::new();
            if let Some(mut s) = child.stderr.take() {
                use std::io::Read;
                let _ = s.read_to_string(&mut err);
            }
            return (status.code(), err);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return (None, "timed out after 60s".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn cli_entry_points_never_panic_on_generated_inputs() {
    let cases: u32 = std::env::var("PLEDGE_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24);
    let mut runner = TestRunner::new(Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    });
    let strategy = (
        prop::collection::vec(file_case(), VALID_FILES.len()),
        args(),
    );
    // Exit code → count, and the commands that succeeded: a fuzzer that
    // only reaches argument errors would prove nothing.
    let codes = std::cell::RefCell::new(std::collections::BTreeMap::<i32, u32>::new());
    let succeeded = std::cell::RefCell::new(std::collections::BTreeSet::<String>::new());
    let result = runner.run(&strategy, |(files, args)| {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        for ((path, valid), case) in VALID_FILES.iter().zip(&files) {
            if let Some(bytes) = apply(valid, case) {
                let p = dir.join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, bytes).unwrap();
            }
        }
        let (code, stderr) = run(dir, &args);
        let crash_reports = std::fs::read_dir(dir.join(".crash"))
            .map(|d| d.count())
            .unwrap_or(0);
        let panicked = code == Some(101)
            || stderr.contains("pledge crashed")
            || stderr.contains("panicked at")
            || crash_reports > 0;
        if panicked {
            return Err(TestCaseError::fail(format!(
                "pledge {args:?} panicked (exit {code:?}):\n{stderr}"
            )));
        }
        let Some(code) = code else {
            return Err(TestCaseError::fail(format!("pledge {args:?}: {stderr}")));
        };
        *codes.borrow_mut().entry(code).or_default() += 1;
        if code == 0 {
            succeeded.borrow_mut().insert(
                args.iter()
                    .take_while(|a| !a.starts_with('-'))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        Ok(())
    });
    if let Err(e) = result {
        panic!("{e}");
    }
    let codes = codes.into_inner();
    let ok = codes.get(&0).copied().unwrap_or(0);
    let total: u32 = codes.values().sum();
    eprintln!(
        "cli fuzz: {total} runs, exit codes {codes:?}, succeeded: {:?}",
        succeeded.borrow()
    );
    // Coverage is judged on a real sample (CI runs 300 cases).
    assert!(
        total < 100 || ok * 10 >= total,
        "only {ok} of {total} runs got past argument and config errors: {codes:?}"
    );
}

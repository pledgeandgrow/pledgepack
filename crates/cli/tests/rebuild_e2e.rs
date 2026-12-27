//! ROADMAP-3 goal 314: a rebuild reuses what it can of the last build, and
//! what it writes is byte for byte what a build from nothing writes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

/// Small, and the same on every run: a failure can be looked at again.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// The text of the project's source files, by name.
type Sources = BTreeMap<String, String>;

fn sync(root: &Path, old: &Sources, new: &Sources) {
    for name in old.keys().filter(|name| !new.contains_key(*name)) {
        std::fs::remove_file(root.join(name)).unwrap();
    }
    for (name, text) in new {
        if old.get(name) != Some(text) {
            let file = root.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
    }
}

/// Exit status, and every file of the output folder.
fn build(root: &Path) -> (bool, BTreeMap<String, Vec<u8>>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(root)
        .arg("build")
        .env_remove("PLEDGE_DIST_SIGN_KEY")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .output()
        .expect("spawn pledge");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut files = BTreeMap::new();
    let mut folders = vec![root.join("dist")];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                files.insert(name, std::fs::read(path).unwrap());
            }
        }
    }
    (out.status.success(), files, text)
}

fn module(random: &mut Random, i: usize, all: &BTreeSet<usize>) -> String {
    // Only later modules, so that every import can be satisfied.
    let later: Vec<usize> = all.range(i + 1..).copied().collect();
    let mut text = String::new();
    let mut sum = format!("{}", random.below(1000));
    let mut taken = BTreeSet::new();
    for _ in 0..random.below(4).min(later.len()) {
        let j = later[random.below(later.len())];
        if !taken.insert(j) {
            continue;
        }
        match random.below(5) {
            0 => text += &format!("import * as n{j} from './m{j}';\n"),
            1 => text += &format!("export {{ v{j} as again{j} }} from './m{j}';\n"),
            2 => {
                text += &format!("export const load{j} = () => import('./m{j}');\n");
                continue;
            }
            _ => text += &format!("import {{ v{j} }} from './m{j}';\n"),
        }
        if text.contains(&format!("* as n{j} ")) {
            sum += &format!(" + n{j}.v{j}");
        } else if text.contains(&format!("import {{ v{j} }}")) {
            sum += &format!(" + v{j}");
        }
    }
    if random.below(4) == 0 {
        text += "import './look.css';\n";
    }
    if random.below(4) == 0 {
        text += &format!("console.log('module {i} runs');\n");
    }
    // The same name in many modules, and an export nobody reads.
    text += &format!("const local: number = {sum};\n");
    text += &format!("export const v{i} = local;\n");
    text += &format!("export function unused{i}(x: number) {{ return x * local; }}\n");
    text
}

fn main_module(random: &mut Random, all: &BTreeSet<usize>) -> String {
    let ids: Vec<usize> = all.iter().copied().collect();
    let mut text = String::new();
    let used: BTreeSet<usize> = (0..5).map(|_| ids[random.below(ids.len())]).collect();
    for i in &used {
        text += &format!("import {{ v{i} }} from './m{i}';\nconsole.log(v{i});\n");
    }
    text
}

fn rebuilds_equal_clean_builds(seed: u64) {
    let keep = tempfile::tempdir().unwrap();
    // The same folder name, so that nothing depends on where it is.
    let warm = keep.path().join("warm/app");
    let mut random = Random(seed);
    let mut all: BTreeSet<usize> = (0..24).collect();
    let mut now = Sources::from([
        (
            "pledge.json".into(),
            r#"{ "entry": ["src/main.ts"], "outDir": "dist", "build": { "sourceMap": true } }"#
                .into(),
        ),
        ("src/look.css".into(), ".a { color: red }\n".into()),
    ]);
    for &i in &all {
        now.insert(format!("src/m{i}.ts"), module(&mut random, i, &all));
    }
    now.insert("src/main.ts".into(), main_module(&mut random, &all));
    let mut before = Sources::new();
    let (mut good, mut bad) = (0, 0);
    let mut history = vec![now.clone()];

    for step in 0..14 {
        sync(&warm, &before, &now);
        let clean = keep.path().join(format!("clean{step}/app"));
        sync(&clean, &Sources::new(), &now);
        // Two folders, so the two builds do not wait for each other.
        let (rebuilt, fresh) = std::thread::scope(|s| {
            let fresh = s.spawn(|| build(&clean));
            (build(&warm), fresh.join().unwrap())
        });
        assert_eq!(
            rebuilt.0, fresh.0,
            "seed {seed} step {step}\n{}\n{}",
            rebuilt.2, fresh.2
        );
        if fresh.0 {
            good += 1;
            let names =
                |files: &BTreeMap<String, Vec<u8>>| files.keys().cloned().collect::<Vec<_>>();
            assert!(fresh.1.len() > 2, "{}", fresh.2);
            assert_eq!(
                names(&rebuilt.1),
                names(&fresh.1),
                "seed {seed} step {step}"
            );
            for (name, bytes) in &fresh.1 {
                assert!(rebuilt.1[name] == *bytes, "seed {seed} step {step}: {name}");
            }
        } else {
            bad += 1;
        }

        before = now.clone();
        for _ in 0..1 + random.below(3) {
            let ids: Vec<usize> = all.iter().copied().collect();
            let i = ids[random.below(ids.len())];
            match random.below(8) {
                // Gone, although others may still import it: both must fail.
                0 if ids.len() > 12 => {
                    all.remove(&i);
                    now.remove(&format!("src/m{i}.ts"));
                }
                1 => {
                    let new = ids[ids.len() - 1] + 1;
                    all.insert(new);
                    now.insert(format!("src/m{new}.ts"), module(&mut random, new, &all));
                }
                2 => {
                    now.insert("src/main.ts".into(), main_module(&mut random, &all));
                }
                3 => {
                    let color = random.below(100);
                    now.insert(
                        "src/look.css".into(),
                        format!(".a {{ width: {color}px }}\n"),
                    );
                }
                // Everything as it was some builds ago.
                4 => {
                    now = history[random.below(history.len())].clone();
                    all = now
                        .keys()
                        .filter_map(|n| n.strip_prefix("src/m")?.strip_suffix(".ts")?.parse().ok())
                        .collect();
                }
                _ => {
                    now.insert(format!("src/m{i}.ts"), module(&mut random, i, &all));
                }
            }
        }
        history.push(now.clone());
    }
    assert!(good >= 5, "only {good} builds worked, {bad} failed");
}

#[test]
fn rebuilds_equal_clean_builds_1() {
    rebuilds_equal_clean_builds(0x9e37_79b9_7f4a_7c15);
}

#[test]
fn rebuilds_equal_clean_builds_2() {
    rebuilds_equal_clean_builds(0xd1b5_4a32_d192_ed03);
}

#[test]
fn rebuilds_equal_clean_builds_3() {
    rebuilds_equal_clean_builds(0x94d0_49bb_1331_11eb);
}

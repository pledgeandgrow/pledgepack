//! `pledge build --watch`: run the whole build again after every change.
//!
//! Each build is a run of this program without `--watch`, so a rebuild does
//! exactly what a build does (config, output, checks and all) and one that
//! fails leaves the watcher running. The transform cache makes it quick.

use anyhow::Result;
use notify::{EventKind, RecursiveMode, Watcher, recommended_watcher};
use pledgepack_core::PledgeConfig;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// Editors write a file in several steps; wait for the last one.
const QUIET: Duration = Duration::from_millis(100);

pub fn run(config: &PledgeConfig) -> Result<()> {
    let (tx, rx) = channel::<notify::Result<notify::Event>>();
    let mut watcher = recommended_watcher(move |event| {
        let _ = tx.send(event);
    })?;
    watcher.watch(&config.root, RecursiveMode::Recursive)?;

    build();
    println!("  \x1b[90mWatching for changes... (Ctrl+C to exit)\x1b[0m\n");
    while let Some(changed) = next_changes(&rx, config) {
        for path in changed {
            println!("  \x1b[33mchanged:\x1b[0m {path}");
        }
        build();
    }
    Ok(())
}

/// Waits for changes to files a build reads, until none came for [`QUIET`];
/// `None` when the watcher is gone. Only such changes prolong the wait: on
/// Linux reading a file is an event too, and a server that keeps reading the
/// output would put the next build off for ever.
fn next_changes(
    rx: &Receiver<notify::Result<notify::Event>>,
    config: &PledgeConfig,
) -> Option<BTreeSet<String>> {
    let mut changed = BTreeSet::new();
    let mut last = Instant::now();
    loop {
        let event = if changed.is_empty() {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            match QUIET.checked_sub(last.elapsed()) {
                Some(left) => rx.recv_timeout(left),
                None => return Some(changed),
            }
        };
        match event {
            Ok(Ok(event)) => {
                if matches!(
                    event.kind,
                    EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
                ) {
                    for path in event.paths.iter().filter_map(|p| relevant(p, config)) {
                        changed.insert(path);
                        last = Instant::now();
                    }
                }
            }
            Ok(Err(e)) => tracing::warn!("Watch error: {e}"),
            Err(RecvTimeoutError::Timeout) => return Some(changed),
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn build() {
    let arguments = std::env::args_os().skip(1).filter(|a| a != "--watch");
    let done = std::env::current_exe().and_then(|program| {
        std::process::Command::new(program)
            .args(arguments)
            .stdin(std::process::Stdio::null())
            .status()
    });
    match done {
        Ok(status) if status.success() => {}
        Ok(_) => eprintln!("  \x1b[31m✗ build failed\x1b[0m, waiting for the next change\n"),
        Err(e) => eprintln!("  \x1b[31m✗ cannot start the build:\x1b[0m {e}\n"),
    }
}

/// The project-relative name of a changed file a build may read; `None` for
/// what builds write and for folders of other tools.
fn relevant(path: &Path, config: &PledgeConfig) -> Option<String> {
    // `-o` gives an absolute folder, which spells the root in another way.
    let plain = |p: &Path| PathBuf::from(pledgepack_core::normalize_path(p));
    let changed = plain(path);
    let written = |dir: &Path| {
        let dir = config.root.join(dir);
        changed.starts_with(plain(&dir))
            || dir
                .canonicalize()
                .is_ok_and(|d| changed.starts_with(plain(&d)))
    };
    if written(&config.out_dir) || written(&config.cache.dir) {
        return None;
    }
    let rel = path.strip_prefix(&config.root).ok()?;
    let name = rel.file_name()?.to_str()?;
    let ours = ["pledge-env.d.ts", ".pledge", "node_modules", ".git"].contains(&name);
    let leftover = name.ends_with('~') || name.ends_with(".swp") || name.ends_with(".tmp");
    let folders = rel.parent()?.components().any(|c| {
        matches!(c, Component::Normal(d)
            if d == "node_modules" || d.to_str().is_some_and(|d| d.starts_with('.')))
    });
    if ours || leftover || folders || path.is_dir() {
        return None;
    }
    Some(pledgepack_core::normalize_path(rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_a_build_reads_start_one() {
        let root = std::env::temp_dir().join("target").join("app");
        let config = PledgeConfig {
            root: root.clone(),
            out_dir: "dist".into(),
            ..Default::default()
        };
        let ask = |p: &str| relevant(&root.join(p), &config).is_some();
        for yes in [
            "src/a.ts",
            "src/a.svg",
            ".env",
            "pledge.json",
            "src/target/x.mjs",
            "public/robots.txt",
        ] {
            assert!(ask(yes), "{yes}");
        }
        for no in [
            "dist/a.js",
            "node_modules/x/i.js",
            ".git/HEAD",
            ".pledge/gen/r.tsx",
            "pledge-env.d.ts",
            "src/a.ts~",
        ] {
            assert!(!ask(no), "{no}");
        }
    }

    #[test]
    fn reading_the_output_does_not_put_off_a_build() {
        use notify::event::{AccessKind, AccessMode, ModifyKind};
        let root = std::env::temp_dir().join("reads");
        let config = PledgeConfig {
            root: root.clone(),
            out_dir: "dist".into(),
            ..Default::default()
        };
        let (tx, rx) = channel();
        let event = |kind, p: &str| Ok(notify::Event::new(kind).add_path(root.join(p)));
        tx.send(event(EventKind::Modify(ModifyKind::Any), "src/a.ts"))
            .unwrap();
        // What Linux reports while a server reads the output again and again.
        let reads: Vec<_> = (0..150)
            .map(|_| {
                event(
                    EventKind::Access(AccessKind::Open(AccessMode::Any)),
                    "dist/index.js",
                )
            })
            .collect();
        let reader = std::thread::spawn(move || {
            for read in reads {
                std::thread::sleep(Duration::from_millis(20));
                if tx.send(read).is_err() {
                    break;
                }
            }
        });
        let start = Instant::now();
        let changed = next_changes(&rx, &config).unwrap();
        let waited = start.elapsed();
        drop(rx);
        reader.join().unwrap();
        assert_eq!(changed.into_iter().collect::<Vec<_>>(), ["src/a.ts"]);
        assert!(waited < Duration::from_secs(2), "waited {waited:?}");
    }

    #[test]
    fn the_output_folder_of_an_option_is_not_a_change() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("dist2")).unwrap();
        let absolute =
            pledgepack_core::strip_verbatim_prefix(&root.join("dist2").to_string_lossy());
        for out_dir in ["dist2".to_string(), "./dist2".to_string(), absolute] {
            let config = PledgeConfig {
                root: root.clone(),
                out_dir: out_dir.clone().into(),
                ..Default::default()
            };
            let ask = |p: &str| relevant(&root.join(p), &config);
            assert_eq!(ask("dist2/index.js"), None, "{out_dir}");
            assert_eq!(ask("dist2x.js").as_deref(), Some("dist2x.js"), "{out_dir}");
        }
    }
}

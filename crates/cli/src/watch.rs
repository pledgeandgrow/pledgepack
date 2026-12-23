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
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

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
    let mut changed = BTreeSet::new();
    loop {
        let event = if changed.is_empty() {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(QUIET)
        };
        match event {
            Ok(Ok(event)) => {
                if matches!(
                    event.kind,
                    EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
                ) {
                    changed.extend(event.paths.iter().filter_map(|p| relevant(p, config)));
                }
            }
            Ok(Err(e)) => tracing::warn!("Watch error: {e}"),
            Err(RecvTimeoutError::Timeout) => {
                for path in std::mem::take(&mut changed) {
                    println!("  \x1b[33mchanged:\x1b[0m {path}");
                }
                build();
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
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

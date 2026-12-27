//! Skips a build when nothing it reads and nothing it wrote has changed
//! (ROADMAP-3 goal 313).
//!
//! An old build must never pass for a new one, so this does not follow which
//! files a build read. It compares everything that could matter:
//!
//! - the resolved settings, every environment variable, the policy and the
//!   `pledge` program itself;
//! - the content of every file of the project, also of those nothing imports:
//!   a new file can change what an import means;
//! - the packages the build used: the content of their bundled files, styles
//!   and assets, the listing of the rest, and what is installed next to them;
//! - the files the build wrote, which must hold exactly what it wrote.
//!
//! What it knows of the last build is signed with this machine's cache key.
//! When anything is unclear there is no record, and the build runs.

use crate::config::PledgeConfig;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Above this a look at every file costs more than it can save.
const MAX_FILES: usize = 30_000;
const MAX_BYTES: u64 = 512 << 20;
/// Records of other settings or output folders kept beside this one.
const KEEP_RECORDS: usize = 16;

/// Length and time of change of each file, by path.
type Listing = BTreeMap<String, (u64, u128)>;
type Hashes = BTreeMap<String, String>;
/// Hashes of files the build has read, by normalized path.
pub type ReadFiles = std::collections::HashMap<String, String>;

/// What a finished build says about itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Built {
    /// What the build read, so that it is not read once more.
    #[serde(skip)]
    pub read: ReadFiles,
    /// Every file that became a module.
    pub modules: Vec<PathBuf>,
    /// Files and packages read without being a module.
    pub also: Vec<PathBuf>,
    /// Folders the build empties first. They must still hold what it wrote;
    /// what others added since goes, as it would in a build.
    pub owned: Vec<PathBuf>,
    /// Other files it wrote.
    pub files: Vec<PathBuf>,
    /// Files other builds write too, with their text: written again.
    pub shared: Vec<(PathBuf, String)>,
    /// What the command prints about the build.
    pub report: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
struct Record {
    settings: String,
    project: Listing,
    hashes: Hashes,
    /// Some project file was written while the build ran.
    settled: bool,
    outside: Outside,
    output: Hashes,
    built: Built,
}

/// The files a build read from outside the project, and its packages.
#[derive(Default, PartialEq, Serialize, Deserialize)]
struct Outside {
    /// Content of the files used.
    hashes: Hashes,
    /// Everything in the packages' folders, and what is installed.
    listings: BTreeMap<String, Listing>,
}

/// A finished build that [`Unchanged::look_again`] is looking at.
pub struct Finished(std::thread::JoinHandle<(Unchanged, Option<Record>)>);

impl Finished {
    /// Remembers the build with what the command printed about it (`report`),
    /// or drops what is known when there is nothing to remember it by.
    pub fn remember(self, report: Option<serde_json::Value>) {
        // A thread that panicked said so; the next build then runs, because
        // the record of the one before does not fit this output.
        let Ok((unchanged, record)) = self.0.join() else {
            return;
        };
        unchanged.keep(record.zip(report).map(|(mut record, report)| {
            record.built.report = report;
            record
        }));
    }
}

/// One build that may turn out to be the last one again.
pub struct Unchanged {
    file: PathBuf,
    key: [u8; 32],
    root: PathBuf,
    /// Folders of the project left out: output and caches.
    leave: Vec<PathBuf>,
    settings: String,
    started: SystemTime,
    before: Listing,
    last: Option<Record>,
}

impl Unchanged {
    /// Looks at the project before a build. `about` is whatever else decides
    /// the output. `None` when this build can never be skipped.
    pub fn look(config: &PledgeConfig, about: &[&[u8]]) -> Option<Self> {
        let started = SystemTime::now();
        // Plugins and type checks run code of their own, a webhook or a
        // remote cache is asked each time, and the findings are the point.
        if !config.cache.enabled
            || !config.plugins.is_empty()
            || !config.network_inputs().is_empty()
            || config.build.type_check
            || config.a11y.enabled
            || reads_elsewhere(&config.root)
        {
            return None;
        }
        let root = canonical(&config.root);
        let out_dir = canonical(&config.root.join(&config.out_dir));
        if root.starts_with(&out_dir) {
            return None;
        }
        let cache_dir = config.root.join(&config.cache.dir);
        std::fs::create_dir_all(&cache_dir).ok()?;
        let cache_dir = canonical(&cache_dir);
        let key = pledgepack_cache::local_integrity_key(&cache_dir);

        let settings = settings(config, about, &key)?;
        let place = blake3::hash(
            format!(
                "{}\0{}",
                crate::normalize_path(&root),
                crate::normalize_path(&out_dir)
            )
            .as_bytes(),
        );
        let leave = vec![out_dir, cache_dir.clone()];
        let before = list(&root, &leave, true)?;
        let file = cache_dir
            .join("unchanged")
            .join(format!("{}.json", &place.to_hex()[..32]));
        let last = std::fs::read(&file).ok().and_then(|bytes| {
            serde_json::from_slice(pledgepack_cache::verify_blob(&key, &bytes)?).ok()
        });
        Some(Self {
            file,
            key,
            root,
            leave,
            settings,
            started,
            before,
            last,
        })
    }

    /// The last build, when building again would give the same.
    pub fn same(&self) -> Option<&Built> {
        let last = self.last.as_ref()?;
        if !last.settled
            || last.settings != self.settings
            || !last.project.keys().eq(self.before.keys())
            || last
                .project
                .values()
                .zip(self.before.values())
                .any(|(old, new)| old.0 != new.0)
        {
            return None;
        }
        // Files saved since come first: they most likely differ.
        let (touched, rest): (Vec<_>, Vec<_>) = self
            .before
            .iter()
            .partition(|(name, now)| last.project.get(*name) != Some(now));
        let as_before = |files: Vec<(&String, &(u64, u128))>| {
            files
                .into_par_iter()
                .all(|(name, _)| hash_of(&self.root.join(name)).as_ref() == last.hashes.get(name))
        };
        if !as_before(touched) {
            return None;
        }
        let (project, (outside, output)) = rayon::join(
            || as_before(rest),
            || {
                rayon::join(
                    || self.outside(&last.built).is_some_and(|o| o == last.outside),
                    || output_as_before(&last.output),
                )
            },
        );
        (project && outside && output && restore(last).is_some()).then_some(&last.built)
    }

    /// Remembers the build that just ended without a warning.
    pub fn remember(self, built: Built) {
        let record = self.record(built);
        self.keep(record);
    }

    /// [`remember`](Self::remember) in two steps: looks at what the build
    /// read and wrote, in the background. All of it must be final.
    pub fn look_again(self, built: Built) -> Finished {
        Finished(std::thread::spawn(move || {
            let record = self.record(built);
            (self, record)
        }))
    }

    fn keep(&self, record: Option<Record>) {
        if let Some(record) = record {
            let payload = serde_json::to_vec(&record).unwrap_or_default();
            if let Some(dir) = self.file.parent()
                && std::fs::create_dir_all(dir).is_ok()
            {
                let _ = pledgepack_cache::atomic_write(
                    &self.file,
                    &pledgepack_cache::protect_blob(&self.key, &payload),
                );
                keep_newest(dir, KEEP_RECORDS);
                return;
            }
        }
        self.forget();
    }

    /// Drops what is known of an earlier build.
    pub fn forget(&self) {
        let _ = std::fs::remove_file(&self.file);
    }

    fn record(&self, built: Built) -> Option<Record> {
        let (hashes, (outside, output)) = rayon::join(
            || {
                let root = crate::normalize_path(&self.root);
                self.before
                    .par_iter()
                    .map(|(name, _)| {
                        let read = built.read.get(&format!("{root}/{name}"));
                        let hash = match read {
                            Some(hash) => hash.clone(),
                            None => hash_of(&self.root.join(name))?,
                        };
                        Some((name.clone(), hash))
                    })
                    .collect::<Option<Hashes>>()
            },
            || rayon::join(|| self.outside(&built), || output_of(&built)),
        );
        let (mut hashes, outside, output) = (hashes?, outside?, output?);
        // The same before the build and after the hashing: what was hashed
        // is what was built. Files the build itself writes into the project
        // are fine once they come out the same twice.
        let after = list(&self.root, &self.leave, true)?;
        let mut settled = true;
        for (name, now) in &after {
            if self.before.get(name) == Some(now) {
                continue;
            }
            let hash = hash_of(&self.root.join(name))?;
            let known = self.last.as_ref().is_some_and(|last| {
                last.hashes.get(name) == Some(&hash)
                    && last.project.get(name) == self.before.get(name)
            });
            // Its own output follows from the rest, whatever was there.
            let written = built.files.contains(&self.root.join(name));
            settled &= known || written;
            hashes.insert(name.clone(), hash);
        }
        settled &= self.before.keys().all(|name| after.contains_key(name));
        hashes.retain(|name, _| after.contains_key(name));
        // Nothing was installed or edited out there while the build ran.
        let started = nanos(self.started);
        if outside
            .listings
            .values()
            .flat_map(|l| l.values())
            .any(|(_, changed)| *changed >= started)
        {
            return None;
        }
        Some(Record {
            settings: self.settings.clone(),
            project: after,
            hashes,
            settled,
            outside,
            output,
            built,
        })
    }

    /// Everything `built` used from outside the listed part of the project.
    fn outside(&self, built: &Built) -> Option<Outside> {
        let mut files: BTreeSet<PathBuf> = BTreeSet::new();
        let mut folders: BTreeSet<PathBuf> = BTreeSet::new();
        let mut installed: BTreeSet<PathBuf> = BTreeSet::new();
        // Configuration above the project: a monorepo's lockfile, a shared
        // tsconfig, `.browserslistrc`.
        for dir in self.root.ancestors() {
            for name in ABOVE {
                let file = dir.join(name);
                if file.is_file() {
                    files.insert(file);
                }
            }
            installed.insert(dir.join("node_modules"));
        }
        files.extend(pledgepack_resolver::tsconfig_files(&self.root));

        // Looking up a real path takes longer than reading a small file, so
        // it is done only for what is not simply in the project.
        let root = format!("{}/", crate::normalize_path(&self.root));
        let elsewhere: BTreeSet<PathBuf> = built
            .modules
            .iter()
            .chain(&built.also)
            .map(|path| crate::module::file_of(path).into_owned())
            .filter(|path| {
                let path = crate::normalize_path(path);
                let own = path.strip_prefix(&root);
                own.is_none_or(|name| !self.before.contains_key(name))
            })
            .collect();
        // Gone since: not what the build used.
        let elsewhere: Vec<PathBuf> = elsewhere
            .into_par_iter()
            .map(|path| Some(canonical(&path)).filter(|p| p.is_file()))
            .collect::<Option<_>>()?;
        let mut seen_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        for path in elsewhere {
            let own = path
                .strip_prefix(&self.root)
                .ok()
                .is_some_and(|rel| self.before.contains_key(&crate::normalize_path(rel)));
            if own {
                continue;
            }
            files.insert(path.clone());
            // Generated into a folder of the project that is not listed.
            let packaged = |p: &Path| p.components().any(|c| c.as_os_str() == "node_modules");
            if path
                .strip_prefix(&self.root)
                .is_ok_and(|rel| !packaged(rel))
            {
                continue;
            }
            // Its package, and the packages that one can see.
            let dir = path.parent()?;
            if seen_dirs.contains(dir) {
                continue;
            }
            let mut package = dir;
            while !package.join("package.json").is_file() {
                if package.file_name().is_some_and(|n| n == "node_modules") {
                    return None;
                }
                package = package.parent()?;
            }
            if self.root.starts_with(package) {
                return None;
            }
            installed.extend(
                package
                    .ancestors()
                    .filter(|a| a.file_name().is_some_and(|n| n == "node_modules"))
                    .map(Path::to_path_buf),
            );
            folders.insert(package.to_path_buf());
            seen_dirs.insert(dir.to_path_buf());
        }

        let mut listings: BTreeMap<String, Listing> = folders
            .par_iter()
            .map(|dir| Some((crate::normalize_path(dir), list(dir, &self.leave, false)?)))
            .collect::<Option<_>>()?;
        for (dir, listing) in &listings {
            for name in listing.keys() {
                // Styles, fonts and images are read without being modules.
                let code = [".js", ".cjs", ".mjs", ".ts", ".cts", ".mts", ".tsx", ".jsx"]
                    .iter()
                    .chain(&[
                        ".map", ".md", ".txt", ".flow", ".node", ".exe", ".dll", ".so",
                    ])
                    .any(|ext| name.ends_with(ext));
                if !code {
                    files.insert(Path::new(dir).join(name));
                }
            }
        }
        if listings.values().map(BTreeMap::len).sum::<usize>() > MAX_FILES {
            return None;
        }
        for dir in installed {
            if let Some(names) = installed_in(&dir) {
                listings.insert(format!("{}/*", crate::normalize_path(&dir)), names);
            }
        }
        let hashes = files
            .into_par_iter()
            .map(|file| Some((crate::normalize_path(&file), hash_of(&file)?)))
            .collect::<Option<_>>()?;
        Some(Outside { hashes, listings })
    }
}

/// Files above the project that decide how it is built.
const ABOVE: &[&str] = &[
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    ".browserslistrc",
    "browserslist",
    ".pnp.cjs",
];

/// A Tailwind or PostCSS configuration may name files outside the project.
fn reads_elsewhere(root: &Path) -> bool {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            ["tailwind.config.", "postcss.config.", ".postcssrc"]
                .iter()
                .any(|start| name.starts_with(start))
        })
        .any(|e| std::fs::read_to_string(e.path()).map_or(true, |text| text.contains("..")))
}

/// One hash of all that decides the output besides files. Keyed: the
/// environment holds secrets, and this lands on disk.
fn settings(config: &PledgeConfig, about: &[&[u8]], key: &[u8; 32]) -> Option<String> {
    let mut h = blake3::Hasher::new_keyed(key);
    let mut add = |part: &[u8]| {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    };
    add(env!("CARGO_PKG_VERSION").as_bytes());
    let program = std::env::current_exe().ok()?;
    let facts = std::fs::metadata(&program).ok()?;
    add(crate::normalize_path(&program).as_bytes());
    add(&facts.len().to_le_bytes());
    add(&nanos(facts.modified().ok()?).to_le_bytes());

    // `--profile` measures a build and does not change it.
    let mut resolved = serde_json::to_value(config).ok()?;
    resolved.as_object_mut()?.remove("profile");
    add(&crate::security::canonical_json(&resolved));
    add(&[
        config.source_maps_explicit as u8,
        config.entry_explicit as u8,
    ]);
    for part in about {
        add(part);
    }
    // All of them: `.env` files can name any (`${NAME}`). Only what a shell
    // changes with every command is left out, unless it is made public.
    let mut env: Vec<_> = std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            !["_", "SHLVL", "OLDPWD"].contains(&name.as_ref())
                || config
                    .env_prefix
                    .iter()
                    .any(|p| name.starts_with(p.as_str()))
        })
        .collect();
    env.sort();
    for (name, value) in env {
        add(name.as_encoded_bytes());
        add(value.as_encoded_bytes());
    }
    Some(h.finalize().to_hex().to_string())
}

/// Every file under `dir` but those in `leave`, `.git` and `node_modules`.
/// `None` when there are too many or a folder cannot be read.
fn list(dir: &Path, leave: &[PathBuf], follow: bool) -> Option<Listing> {
    fn walk(
        dir: PathBuf,
        name: String,
        above: &[PathBuf],
        leave: &[PathBuf],
        follow: bool,
    ) -> Option<Vec<(String, (u64, u128))>> {
        let mut files = Vec::new();
        let mut folders = Vec::new();
        for entry in std::fs::read_dir(&dir).ok()? {
            let entry = entry.ok()?;
            let own = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let name = if name.is_empty() {
                own.clone()
            } else {
                format!("{name}/{own}")
            };
            let mut facts = entry.metadata().ok()?;
            if facts.is_symlink() {
                // A link to nothing is a name and no more.
                match std::fs::metadata(&path) {
                    Ok(target) if follow => facts = target,
                    _ => {
                        files.push((name, (0, nanos(facts.modified().ok()?))));
                        continue;
                    }
                }
            }
            if facts.is_dir() {
                if [".git", "node_modules", ".pledge-cache"].contains(&own.as_str()) {
                    continue;
                }
                let real = canonical(&path);
                // A folder that links to one it is in has no end.
                if !leave.contains(&real) && !above.contains(&real) {
                    folders.push((path, name, real));
                }
            } else {
                files.push((name, (facts.len(), nanos(facts.modified().ok()?))));
            }
        }
        let below: Vec<Vec<_>> = folders
            .into_par_iter()
            .map(|(path, name, real)| {
                let above = [above, &[real]].concat();
                walk(path, name, &above, leave, follow)
            })
            .collect::<Option<_>>()?;
        files.extend(below.into_iter().flatten());
        (files.len() <= MAX_FILES).then_some(files)
    }
    let files = walk(
        dir.to_path_buf(),
        String::new(),
        &[canonical(dir)],
        leave,
        follow,
    )?;
    let bytes: u64 = files.iter().map(|(_, (len, _))| len).sum();
    (bytes <= MAX_BYTES).then(|| files.into_iter().collect())
}

/// The names in a `node_modules` folder, scopes included, with the time each
/// was linked. Hidden ones are caches, but for the installer's own notes.
fn installed_in(dir: &Path) -> Option<Listing> {
    let mut names = Listing::new();
    let mut add = |dir: &Path, scope: &str| -> Option<()> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let notes = [".modules.yaml", ".package-lock.json", ".yarn-state.yml"];
            if name.starts_with('.') && !notes.contains(&name.as_str()) {
                continue;
            }
            let facts = entry.metadata().ok()?;
            // A plain folder's time also changes when a tool writes in it.
            let changed = match facts.is_dir() {
                true => 0,
                false => nanos(facts.modified().ok()?),
            };
            names.insert(format!("{scope}{name}"), (facts.len(), changed));
        }
        Some(())
    };
    add(dir, "")?;
    let scopes: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('@'))
        .collect();
    for scope in scopes {
        add(&dir.join(&scope), &format!("{scope}/"))?;
    }
    Some(names)
}

fn output_as_before(output: &Hashes) -> bool {
    output
        .par_iter()
        .all(|(file, hash)| hash_of(Path::new(file)).as_ref() == Some(hash))
}

/// Leaves the output folders as the build did.
fn restore(last: &Record) -> Option<()> {
    for dir in &last.built.owned {
        for name in list(dir, &[], false)?.keys() {
            let file = dir.join(name);
            if !last.output.contains_key(&crate::normalize_path(&file))
                && !file.ends_with(crate::security::DIST_MANIFEST_NAME)
            {
                std::fs::remove_file(file).ok()?;
            }
        }
    }
    for (file, text) in &last.built.shared {
        if std::fs::read_to_string(file).ok().as_ref() != Some(text) {
            std::fs::write(file, text).ok()?;
        }
    }
    Some(())
}

/// The content of everything a build wrote; `None` when a file is missing.
fn output_of(built: &Built) -> Option<Hashes> {
    let mut files: Vec<PathBuf> = built.files.clone();
    for dir in &built.owned {
        let names = list(dir, &[], true)?;
        files.extend(names.keys().map(|name| dir.join(name)));
    }
    files
        .into_par_iter()
        // Written again after every build, also a skipped one.
        .filter(|f| !f.ends_with(crate::security::DIST_MANIFEST_NAME))
        .map(|f| Some((crate::normalize_path(&f), hash_of(&f)?)))
        .collect()
}

fn hash_of(file: &Path) -> Option<String> {
    let bytes = std::fs::read(file).ok()?;
    Some(blake3::hash(&bytes).to_hex().to_string())
}

/// The real path, also of what does not exist yet: an output folder has the
/// same name before the first build as after it.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|_| match (path.parent(), path.file_name()) {
            (Some(dir), Some(name)) if dir != path => canonical(dir).join(name),
            _ => path.to_path_buf(),
        })
}

fn nanos(time: SystemTime) -> u128 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// Removes the oldest files of `dir` until `keep` are left.
pub(crate) fn keep_newest(dir: &Path, keep: usize) {
    let mut files: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() > keep {
        files.sort();
        for (_, old) in &files[..files.len() - keep] {
            let _ = std::fs::remove_file(old);
        }
    }
}

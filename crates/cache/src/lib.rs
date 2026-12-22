//! Function-level incremental cache
//!
//! This is the "Turbo engine" equivalent — caches the result of
//! every function in the build pipeline. When a file changes,
//! only the affected functions are re-run.
//!
//! Two storage tiers:
//!   1. In-memory (dashmap) — fast, per-session
//!   2. Filesystem (bincode) — persistent across restarts

use anyhow::Result;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod advanced;
pub mod git_cache;
pub mod remote;
#[cfg(feature = "remote")]
pub mod remote_tls;
use tracing::debug;

/// Unique key for a cached function result
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheKey {
    /// Content hash of the input file
    pub content_hash: u64,
    /// Function identifier (e.g., "swc_transform", "resolve_imports")
    pub function_id: String,
    /// Additional parameters that affect the output
    pub params_hash: u64,
}

/// Cached result of a function call
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    /// The transformed/emitted code produced by the function.
    pub code: String,
    /// Optional source map accompanying `code`.
    pub source_map: Option<String>,
    /// Dependencies recorded while producing this entry; used for
    /// invalidation when any dependency changes.
    pub deps: Vec<String>,
    /// Unix timestamp (seconds) when the entry was created.
    pub created_at: u64,
    /// Schema version for forward compatibility. Entries with a mismatched
    /// version are treated as cache misses. Defaults to 0 for entries written
    /// by older versions (which lacked this field), so they are ignored.
    #[serde(default)]
    pub version: u32,
}

/// Current cache format version. Increment when the on-disk schema changes.
/// v2: transform `deps` now includes CJS `require("x")` specifiers — v1
/// entries would silently drop those edges from the module graph.
/// v3: pack indexes record their format version inside the MAC'd header
/// (ROADMAP goal 60 / SECURITY-100 #60).
pub const CACHE_FORMAT_VERSION: u32 = 3;

/// Oldest pack format a cache directory may hold (SECURITY-100 #60). Packs
/// below it are pre-integrity formats (format 1: no MAC at all): a cache that
/// holds one is refused with an error instead of being silently skipped, so a
/// downgrade trick cannot resurrect an unauthenticated pack. Formats between
/// the floor and [`CACHE_FORMAT_VERSION`] are older but authenticated: they
/// are ignored and rebuilt. `cache.minFormatVersion` can raise the floor.
pub const CACHE_FORMAT_FLOOR: u32 = 2;

/// A cache directory holds packs older than the configured format floor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheFormatRefused {
    /// The cache directory.
    pub dir: PathBuf,
    /// The floor that was enforced.
    pub floor: u32,
    /// `(pack index file name, its format)` for every refused pack.
    pub packs: Vec<(String, u32)>,
}

impl std::fmt::Display for CacheFormatRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let oldest = self.packs.iter().map(|p| p.1).min().unwrap_or(0);
        write!(
            f,
            "cache directory {} holds {} pack(s) in format {} (oldest), below the cache format floor {}; \
             refusing to use it. Run `pledge cache clear` to remove them.",
            self.dir.display(),
            self.packs.len(),
            oldest,
            self.floor
        )
    }
}

impl std::error::Error for CacheFormatRefused {}

// ─── Local cache integrity ───────────────────────────────────────────
//
// Persisted packs and the module graph live under `node_modules/` — a
// directory every package's lifecycle scripts can write. Each committed
// file is therefore MAC'd with keyed BLAKE3 under a project key held in
// `~/.pledge/keys/` (or supplied via `PLEDGE_LOCAL_CACHE_KEY`). A forged or
// tampered pack fails verification and is skipped — a cache miss, never a
// code-injection vector.
//
// Honest limit: this does NOT defend against an attacker who can both read
// the key file and write the cache (a running postinstall can do both — at
// that point it could patch the bundler itself anyway). It defends the
// realistic cases: blind file-write primitives, a *different* project's
// scripts tampering with this project's cache, and stale/forged packs left
// behind by a removed dependency.

/// Environment variable whose value seeds the local-cache integrity key.
pub const LOCAL_CACHE_KEY_ENV: &str = "PLEDGE_LOCAL_CACHE_KEY";

/// Magic + MAC header prepended to integrity-protected files.
const PROTECTED_MAGIC: &[u8; 8] = b"PLGMAC01";
/// Pack index header from format 3 on: `PACK_MAGIC || format (u32 LE) ||
/// MAC(format || dat || rows) || rows`. A `PROTECTED_MAGIC` index is format 2;
/// an index with neither magic is format 1 (written before packs were MAC'd).
const PACK_MAGIC: &[u8; 8] = b"PLGPACK3";
const MAC_LEN: usize = 32;

/// The key file holding the local-cache integrity key of `cache_dir`:
/// `~/.pledge/keys/<blake3(canonical cache dir)>.key`. `None` without a home
/// directory.
pub fn local_key_path(cache_dir: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(cache_dir).unwrap_or_else(|_| cache_dir.to_path_buf());
    let keyid = blake3::hash(canonical.to_string_lossy().as_bytes())
        .to_hex()
        .to_string();
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(
        Path::new(&home)
            .join(".pledge")
            .join("keys")
            .join(format!("{keyid}.key")),
    )
}

/// Resolve the local-cache integrity key for a cache directory:
/// `PLEDGE_LOCAL_CACHE_KEY` seed → per-cache key file under
/// `~/.pledge/keys/` → ephemeral random key (verifies this process only).
pub fn local_integrity_key(cache_dir: &Path) -> [u8; 32] {
    use rand::RngCore;
    if let Ok(seed) = std::env::var(LOCAL_CACHE_KEY_ENV)
        && !seed.is_empty()
    {
        // Zeroizing so the seed's heap copy is scrubbed on drop rather than
        // surviving in freed memory (SECURITY-100 goal 16).
        let seed = zeroize::Zeroizing::new(seed);
        return *blake3::hash(format!("pledge-local-cache\0{}", seed.as_str()).as_bytes())
            .as_bytes();
    }
    if let Some(path) = local_key_path(cache_dir) {
        if let Ok(b) = std::fs::read(&path)
            && b.len() == 32
        {
            let b = zeroize::Zeroizing::new(b);
            return b.as_slice().try_into().unwrap();
        }
        if let Ok(k) = write_new_key(&path, false) {
            return k;
        }
    }
    // No persistent key available — ephemeral key: new entries verify within
    // this process; pre-existing packs all miss.
    let mut k = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut k);
    k
}

/// Generate a random key and write it to `path` (atomically, `0600` on unix),
/// creating `~/.pledge/keys` with `0700`.
///
/// The key is written to a temporary file created `0600`, so it is never
/// readable by others even briefly. With `replace` false (first use) it is
/// published only if no key exists yet: when two builds race to create it,
/// the loser adopts the winner's key instead of overwriting it (which made
/// the winner's packs fail verification).
fn write_new_key(path: &Path, replace: bool) -> std::io::Result<[u8; 32]> {
    use rand::RngCore;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    if let Some(pledge_home) = dir.parent() {
        harden_dir_permissions(pledge_home);
    }
    harden_dir_permissions(dir);
    let mut k = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut k);
    let tmp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        rand::random::<u32>()
    ));
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp)?;
        f.write_all(&k)?;
        f.sync_all()?;
    }
    let published = if replace {
        retry_denied(|| std::fs::rename(&tmp, path))
    } else {
        match std::fs::hard_link(&tmp, path) {
            Ok(()) => retry_denied(|| std::fs::remove_file(&tmp)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = retry_denied(|| std::fs::remove_file(&tmp));
                let existing = std::fs::read(path)?;
                return existing.as_slice().try_into().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "cache key file is not 32 bytes",
                    )
                });
            }
            // A filesystem without hard links: plain rename (no race guard).
            Err(_) => retry_denied(|| std::fs::rename(&tmp, path)),
        }
    };
    if published.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    published?;
    Ok(k)
}

/// Restrict a cache or key directory to its owner (`0700`) on unix
/// (SECURITY-100 #56). Other platforms rely on the profile directory's ACLs;
/// this is a no-op there.
pub fn harden_dir_permissions(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(dir)
            && meta.is_dir()
            && meta.permissions().mode() & 0o077 != 0
            && let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        {
            tracing::warn!("Could not restrict {:?} to 0700: {}", dir, e);
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// A warning when `dir` is readable or writable by group or others (unix
/// mode bits `0o077`); `None` when it is private, missing, or on platforms
/// without mode bits. Used by `pledge doctor` (SECURITY-100 #56).
pub fn audit_dir_permissions(dir: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir).ok()?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Some(format!(
                "{} has mode {:o}: other users can read or write it; run `chmod 700 {}`",
                dir.display(),
                mode,
                dir.display()
            ));
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

/// What [`rotate_local_integrity_key`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RotateReport {
    /// The new key file, or `None` when the key comes from
    /// `PLEDGE_LOCAL_CACHE_KEY` (rotate by changing that value).
    pub key_file: Option<PathBuf>,
    /// Files MAC'd under the old key that were removed.
    pub invalidated: Vec<PathBuf>,
}

/// `pledge cache rotate-key` (SECURITY-100 #55): write a fresh local
/// integrity key for `cache_dir` and remove everything MAC'd under the old
/// one (pack files, `module_graph.bin`, `osv-cache.json`), so nothing signed
/// with a possibly leaked key is ever read again. Fails when the key comes
/// from `PLEDGE_LOCAL_CACHE_KEY`: the environment owns that key.
pub fn rotate_local_integrity_key(cache_dir: &Path) -> Result<RotateReport> {
    if std::env::var(LOCAL_CACHE_KEY_ENV).is_ok_and(|v| !v.is_empty()) {
        anyhow::bail!(
            "the local cache key comes from {LOCAL_CACHE_KEY_ENV}; rotate it by changing that value \
             (and run `pledge cache clear`)"
        );
    }
    std::fs::create_dir_all(cache_dir)?;
    let mut report = RotateReport::default();
    if let Ok(rd) = std::fs::read_dir(cache_dir) {
        let mut files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.is_file()
                    && (p.extension().is_some_and(|x| x == "idx" || x == "dat")
                        || p.file_name()
                            .is_some_and(|n| n == "module_graph.bin" || n == "osv-cache.json"))
            })
            .collect();
        files.sort();
        // Indexes first: a pack without its index is never loaded.
        files.sort_by_key(|p| !p.extension().is_some_and(|x| x == "idx"));
        for f in files {
            retry_denied(|| std::fs::remove_file(&f))?;
            report.invalidated.push(f);
        }
    }
    let path = local_key_path(cache_dir)
        .ok_or_else(|| anyhow::anyhow!("no home directory to store the cache key in"))?;
    write_new_key(&path, true)?;
    report.key_file = Some(path);
    Ok(report)
}

fn mac_bytes(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_keyed(key);
    for p in parts {
        h.update(p);
    }
    *h.finalize().as_bytes()
}

fn ct_eq_32(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Wrap `payload` as `MAGIC || MAC(payload) || payload`.
pub fn protect_blob(key: &[u8; 32], payload: &[u8]) -> Vec<u8> {
    let mac = mac_bytes(key, &[payload]);
    let mut out = Vec::with_capacity(8 + MAC_LEN + payload.len());
    out.extend_from_slice(PROTECTED_MAGIC);
    out.extend_from_slice(&mac);
    out.extend_from_slice(payload);
    out
}

/// Verify a `protect_blob` file; returns the payload on success.
pub fn verify_blob<'a>(key: &[u8; 32], bytes: &'a [u8]) -> Option<&'a [u8]> {
    if bytes.len() < 8 + MAC_LEN || &bytes[..8] != PROTECTED_MAGIC {
        return None;
    }
    let (mac, payload) = bytes[8..].split_at(MAC_LEN);
    if !ct_eq_32(mac, &mac_bytes(key, &[payload])) {
        return None;
    }
    Some(payload)
}

/// Where one persisted entry lives inside a pack file.
#[derive(Debug, Clone, Copy)]
struct Loc {
    pack: usize,
    off: u64,
    len: u32,
}

/// One row of a pack's index file.
#[derive(Serialize, Deserialize)]
struct IndexRow {
    key: [u8; 32],
    off: u64,
    len: u32,
}

/// A pack: many encoded entries in one `.dat` file plus a `.idx` listing them.
/// Writing one file per build instead of one file per entry is what keeps the
/// disk tier cheap on filesystems where file creation is slow (Windows).
///
/// The bytes served are always the bytes that were authenticated
/// (BUGS-2026-12-17 #9): a pack loaded from disk keeps the very mapping its
/// MAC was computed over, and a pack this process wrote is mapped lazily but
/// only used if the mapping hashes to the data that was written. A `.dat`
/// swapped after verification is never read (and so never re-MAC'd by
/// `compact`).
struct Pack {
    dat: PathBuf,
    idx: PathBuf,
    mmap: std::sync::OnceLock<Option<memmap2::Mmap>>,
    /// blake3 of the expected `.dat` contents, checked when mapping lazily.
    /// `None` for a pack built with its verified mapping already in place.
    expected: Option<[u8; 32]>,
}

/// Map `path` read-only.
fn map_file(path: &std::path::Path) -> Option<memmap2::Mmap> {
    let f = std::fs::File::open(path).ok()?;
    // SAFETY: packs are immutable once committed (the .idx is written last,
    // files are replaced only by rename); a concurrent compaction only ever
    // deletes whole files. The contents are authenticated after mapping.
    unsafe { memmap2::Mmap::map(&f).ok() }
}

impl Pack {
    /// A pack whose `.dat` must hash to `expected` when it is first mapped.
    fn new(dat: PathBuf, idx: PathBuf, expected: [u8; 32]) -> Self {
        Self {
            dat,
            idx,
            mmap: std::sync::OnceLock::new(),
            expected: Some(expected),
        }
    }

    /// A pack whose mapping was already authenticated by the caller.
    fn verified(dat: PathBuf, idx: PathBuf, map: memmap2::Mmap) -> Self {
        Self {
            dat,
            idx,
            mmap: std::sync::OnceLock::from(Some(map)),
            expected: None,
        }
    }

    fn bytes(&self) -> Option<&[u8]> {
        self.mmap
            .get_or_init(|| {
                let map = map_file(&self.dat)?;
                if self.expected.as_ref() != Some(blake3::hash(&map).as_bytes()) {
                    tracing::warn!(
                        "Cache pack {:?} changed after it was written — ignoring",
                        self.dat
                    );
                    return None;
                }
                Some(map)
            })
            .as_deref()
    }
}

#[derive(Default)]
struct DiskIndex {
    map: std::collections::HashMap<[u8; 32], Loc>,
    packs: Vec<Pack>,
}

/// Pending disk writes are flushed once they reach this many bytes.
const FLUSH_BYTES: usize = 32 * 1024 * 1024;
/// When this many packs exist, they are merged into one.
const COMPACT_PACKS: usize = 16;

type PendingEntry = ([u8; 32], u64, Vec<u8>);

/// The function-level cache
pub struct FunctionCache {
    /// In-memory cache (concurrent)
    memory: Arc<DashMap<CacheKey, CacheEntry>>,
    /// Cache directory on filesystem
    cache_dir: PathBuf,
    /// Whether filesystem persistence is enabled
    persist: bool,
    /// Committed packs on disk.
    disk: std::sync::RwLock<DiskIndex>,
    /// Encoded entries not yet written (key hash, content hash, bytes) and
    /// their total size.
    pending: std::sync::Mutex<(Vec<PendingEntry>, usize)>,
    /// Keyed-BLAKE3 integrity key for persisted packs.
    integrity_key: [u8; 32],
}

impl FunctionCache {
    /// Create a new cache. When `persist` is true, entries are also written
    /// to `cache_dir` (created if missing) so they survive restarts;
    /// otherwise only the in-memory tier is used.
    ///
    /// Persisted entries are buffered and written as a single pack when the
    /// cache is [`flush`](Self::flush)ed or dropped.
    ///
    /// A directory holding packs below [`CACHE_FORMAT_FLOOR`] is not used:
    /// this constructor logs the refusal and keeps only the memory tier.
    /// Use [`open`](Self::open) to get the refusal as an error.
    pub fn new(cache_dir: PathBuf, persist: bool) -> Self {
        match Self::open(cache_dir.clone(), persist, CACHE_FORMAT_FLOOR) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("{e}");
                Self::open(cache_dir, false, CACHE_FORMAT_FLOOR)
                    .expect("a memory-only cache never reads the disk")
            }
        }
    }

    /// Like [`new`](Self::new), but a cache directory holding packs below
    /// `floor` (at least [`CACHE_FORMAT_FLOOR`]) is refused with
    /// [`CacheFormatRefused`] instead of being silently skipped.
    pub fn open(
        cache_dir: PathBuf,
        persist: bool,
        floor: u32,
    ) -> std::result::Result<Self, CacheFormatRefused> {
        let floor = floor.max(CACHE_FORMAT_FLOOR);
        let mut disk = DiskIndex::default();
        let mut integrity_key = [0u8; 32];
        if persist {
            if let Err(e) = std::fs::create_dir_all(&cache_dir) {
                tracing::warn!("Failed to create cache directory {:?}: {}", cache_dir, e);
            }
            harden_dir_permissions(&cache_dir);
            // The key is derived from the canonicalized cache dir — this
            // must run AFTER create_dir_all: canonicalize() fails on a
            // missing dir, and on Windows a successful canonicalize returns
            // a `\\?\`-prefixed path, so deriving before creation would
            // produce a different key than deriving after.
            integrity_key = local_integrity_key(&cache_dir);
            let refused = load_packs(&cache_dir, &mut disk, &integrity_key, floor);
            if !refused.is_empty() {
                return Err(CacheFormatRefused {
                    dir: cache_dir,
                    floor,
                    packs: refused,
                });
            }
        }

        Ok(Self {
            memory: Arc::new(DashMap::new()),
            cache_dir,
            persist,
            disk: std::sync::RwLock::new(disk),
            pending: std::sync::Mutex::new((Vec::new(), 0)),
            integrity_key,
        })
    }

    /// Get a cached entry
    pub fn get(&self, key: &CacheKey) -> Option<CacheEntry> {
        // Check memory first
        if let Some(entry) = self.memory.get(key) {
            debug!("Cache hit (memory): {}", key.function_id);
            return Some(entry.clone());
        }

        // Check filesystem
        if self.persist
            && let Some(entry) = self.read_from_disk(key)
        {
            // Validate schema version — treat mismatches as cache misses so
            // stale entries from older formats are ignored rather than used.
            if entry.version != CACHE_FORMAT_VERSION {
                debug!(
                    "Cache entry version mismatch ({} != {}), ignoring: {}",
                    entry.version, CACHE_FORMAT_VERSION, key.function_id
                );
                return None;
            }
            debug!("Cache hit (disk): {}", key.function_id);
            // Populate memory cache
            self.memory.insert(key.clone(), entry.clone());
            return Some(entry);
        }

        None
    }

    /// Insert a cached entry
    pub fn set(&self, key: CacheKey, entry: CacheEntry) {
        if self.persist {
            match bincode::serde::encode_to_vec(&entry, bincode::config::standard()) {
                Ok(bytes) => {
                    let khash = key_hash(&key);
                    let flush_now = {
                        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                        p.1 += bytes.len();
                        p.0.push((khash, key.content_hash, bytes));
                        p.1 >= FLUSH_BYTES
                    };
                    if flush_now {
                        self.flush();
                    }
                }
                Err(e) => tracing::warn!("Failed to encode cache entry: {}", e),
            }
        }
        self.memory.insert(key, entry);
    }

    /// Write all buffered entries to disk as one pack. Called automatically
    /// on drop; call it explicitly to make entries visible to other
    /// processes earlier.
    pub fn flush(&self) {
        if !self.persist {
            return;
        }
        let batch = {
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            p.1 = 0;
            std::mem::take(&mut p.0)
        };
        if batch.is_empty() {
            return;
        }
        if let Err(e) = self.write_pack(batch) {
            tracing::warn!("Failed to persist cache pack: {}", e);
        }
    }

    fn write_pack(&self, batch: Vec<PendingEntry>) -> Result<()> {
        let mut data = Vec::with_capacity(batch.iter().map(|b| b.2.len()).sum());
        let mut rows = Vec::with_capacity(batch.len());
        for (key, _, bytes) in &batch {
            rows.push(IndexRow {
                key: *key,
                off: data.len() as u64,
                len: bytes.len() as u32,
            });
            data.extend_from_slice(bytes);
        }
        std::fs::create_dir_all(&self.cache_dir)?;
        let pack = write_pack_files(&self.cache_dir, &data, &rows, &self.integrity_key)?;

        let mut disk = self.disk.write().unwrap_or_else(|e| e.into_inner());
        let id = disk.packs.len();
        disk.packs.push(pack);
        for r in rows {
            disk.map.insert(
                r.key,
                Loc {
                    pack: id,
                    off: r.off,
                    len: r.len,
                },
            );
        }
        if disk.packs.len() >= COMPACT_PACKS {
            self.compact(&mut disk);
        }
        Ok(())
    }

    /// Merge every live entry into a single new pack and delete the old ones.
    fn compact(&self, disk: &mut DiskIndex) {
        let mut data = Vec::new();
        let mut rows = Vec::with_capacity(disk.map.len());
        for (key, loc) in disk.map.iter() {
            let Some(bytes) = disk.packs.get(loc.pack).and_then(|p| p.bytes()) else {
                continue;
            };
            let (start, end) = (loc.off as usize, loc.off as usize + loc.len as usize);
            let Some(slice) = bytes.get(start..end) else {
                continue;
            };
            rows.push(IndexRow {
                key: *key,
                off: data.len() as u64,
                len: loc.len,
            });
            data.extend_from_slice(slice);
        }
        let merged = match write_pack_files(&self.cache_dir, &data, &rows, &self.integrity_key) {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!("Cache compaction skipped: {}", e);
                return;
            }
        };
        let old = std::mem::take(&mut disk.packs);
        disk.map.clear();
        disk.packs.push(merged);
        for r in rows {
            disk.map.insert(
                r.key,
                Loc {
                    pack: 0,
                    off: r.off,
                    len: r.len,
                },
            );
        }
        for p in old {
            let (idx, dat) = (p.idx.clone(), p.dat.clone());
            drop(p);
            // Index first, so an interrupted cleanup never leaves an index
            // pointing at a missing data file.
            let _ = std::fs::remove_file(&idx);
            let _ = std::fs::remove_file(&dat);
        }
    }

    /// Invalidate entries for a given content hash
    pub fn invalidate_by_content(&self, content_hash: u64) {
        // Persisted entries are content-addressed, so a stale one can never be
        // returned for changed content; only the session-local copies (and any
        // not-yet-written batch) need to go.
        self.memory.retain(|k, _| k.content_hash != content_hash);
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        p.0.retain(|(_, c, _)| *c != content_hash);
        p.1 = p.0.iter().map(|e| e.2.len()).sum();
    }

    /// Clear the entire cache
    pub fn clear(&self) {
        self.memory.clear();
        {
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            p.0.clear();
            p.1 = 0;
        }
        if self.persist {
            let mut disk = self.disk.write().unwrap_or_else(|e| e.into_inner());
            *disk = DiskIndex::default();
            if let Err(e) = std::fs::remove_dir_all(&self.cache_dir) {
                tracing::debug!("Failed to remove cache dir {:?}: {}", self.cache_dir, e);
            }
            if let Err(e) = std::fs::create_dir_all(&self.cache_dir) {
                tracing::warn!(
                    "Failed to recreate cache directory {:?}: {}",
                    self.cache_dir,
                    e
                );
            }
        }
    }

    /// Get cache statistics
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            entries: self.memory.len() as u64,
        }
    }

    fn read_from_disk(&self, key: &CacheKey) -> Option<CacheEntry> {
        let khash = key_hash(key);
        let disk = self.disk.read().unwrap_or_else(|e| e.into_inner());
        let loc = *disk.map.get(&khash)?;
        let bytes = disk.packs.get(loc.pack)?.bytes()?;
        let slice = bytes.get(loc.off as usize..loc.off as usize + loc.len as usize)?;
        bincode::serde::decode_from_slice::<CacheEntry, _>(slice, bincode::config::standard())
            .ok()
            .map(|(e, _)| e)
    }
}

impl Drop for FunctionCache {
    fn drop(&mut self) {
        self.flush();
    }
}

fn key_hash(key: &CacheKey) -> [u8; 32] {
    let params_bytes = bincode::serde::encode_to_vec(key, bincode::config::standard())
        .unwrap_or_else(|e| {
            tracing::warn!("Failed to serialize cache key: {}", e);
            // Use debug representation as fallback to avoid hash collision
            format!("{:?}", key).into_bytes()
        });
    *blake3::hash(&params_bytes).as_bytes()
}

fn pack_stem() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("pack-{:032x}-{}", nanos, std::process::id())
}

/// Write `data` and its index `rows` as a new pack in `dir`. The `.dat` goes
/// first and the `.idx` last: a pack without an index is ignored. The `.idx`
/// is `PACK_MAGIC || format || MAC(format || dat || rows) || rows` — the MAC
/// authenticates both files and the format version.
fn write_pack_files(
    dir: &std::path::Path,
    data: &[u8],
    rows: &[IndexRow],
    key: &[u8; 32],
) -> Result<Pack> {
    let stem = pack_stem();
    let dat = dir.join(format!("{stem}.dat"));
    let idx = dir.join(format!("{stem}.idx"));
    atomic_write(&dat, data)?;
    let rows_bytes = bincode::serde::encode_to_vec(rows, bincode::config::standard())?;
    let format = CACHE_FORMAT_VERSION.to_le_bytes();
    let mac = mac_bytes(key, &[&format, data, &rows_bytes]);
    let mut idx_bytes = Vec::with_capacity(12 + MAC_LEN + rows_bytes.len());
    idx_bytes.extend_from_slice(PACK_MAGIC);
    idx_bytes.extend_from_slice(&format);
    idx_bytes.extend_from_slice(&mac);
    idx_bytes.extend_from_slice(&rows_bytes);
    if let Err(e) = atomic_write(&idx, &idx_bytes) {
        let _ = std::fs::remove_file(&dat);
        return Err(e.into());
    }
    Ok(Pack::new(dat, idx, *blake3::hash(data).as_bytes()))
}

/// The format of a pack index file and, for format 3 and later, its MAC and
/// rows. Format 1 = no magic (written before packs were MAC'd); format 2 =
/// `PLGMAC01` header, version implied.
/// `(MAC, rows)` of a pack index.
type PackBody<'a> = (&'a [u8], &'a [u8]);

fn pack_header(raw: &[u8]) -> (u32, Option<PackBody<'_>>) {
    if raw.len() >= 12 + MAC_LEN && &raw[..8] == PACK_MAGIC {
        let format = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        let (mac, rows) = raw[12..].split_at(MAC_LEN);
        (format, Some((mac, rows)))
    } else if raw.len() >= 8 + MAC_LEN && &raw[..8] == PROTECTED_MAGIC {
        (2, None)
    } else {
        (1, None)
    }
}

/// Load every committed pack (one that has both `.idx` and `.dat`) in the
/// order they were written, so newer entries win. Packs whose MAC fails are
/// skipped; authenticated packs of an older format are ignored (rebuilt).
/// Returns the packs below `floor`: the caller refuses the directory.
fn load_packs(
    dir: &std::path::Path,
    disk: &mut DiskIndex,
    key: &[u8; 32],
    floor: u32,
) -> Vec<(String, u32)> {
    let mut refused = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return refused;
    };
    let mut idxs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "idx"))
        .collect();
    idxs.sort();
    for idx in idxs {
        let dat = idx.with_extension("dat");
        if !dat.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read(&idx) else {
            continue;
        };
        let (format, body) = pack_header(&raw);
        if format < floor {
            let name = idx
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            tracing::error!(
                "Cache pack {} is format {} — below the format floor {}",
                name,
                format,
                floor
            );
            refused.push((name, format));
            continue;
        }
        let Some((mac, rows_bytes)) = body.filter(|_| format == CACHE_FORMAT_VERSION) else {
            tracing::warn!(
                "Cache pack {:?} is format {} (current {}) — ignoring; it will be rebuilt",
                idx,
                format,
                CACHE_FORMAT_VERSION
            );
            continue;
        };
        // The MAC covers the format and the data file too — a tampered .dat
        // or a rewritten version number never verifies. It is computed over
        // the mapping that is then kept and served (#9), not over a copy.
        let Some(dat_map) = map_file(&dat) else {
            continue;
        };
        if !ct_eq_32(
            mac,
            &mac_bytes(key, &[&format.to_le_bytes(), &dat_map, rows_bytes]),
        ) {
            tracing::warn!(
                "Cache pack {:?} failed integrity verification — ignoring",
                idx
            );
            continue;
        }
        let Ok((rows, _)) = bincode::serde::decode_from_slice::<Vec<IndexRow>, _>(
            rows_bytes,
            bincode::config::standard(),
        ) else {
            continue;
        };
        let id = disk.packs.len();
        disk.packs.push(Pack::verified(dat, idx, dat_map));
        for r in rows {
            disk.map.insert(
                r.key,
                Loc {
                    pack: id,
                    off: r.off,
                    len: r.len,
                },
            );
        }
    }
    refused
}

/// A collision-free sibling temp path for `target`: unique per process,
/// per call and per moment, so concurrent writers never share a temp file.
pub fn unique_temp_path(target: &std::path::Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let mut name = target
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".{}.{}.{:x}.tmp", std::process::id(), n, nanos));
    target.with_file_name(name)
}

/// Windows can transiently refuse a rename or delete while another process
/// (a reader, a virus scanner) has the file open; retry with a growing pause
/// (about 2 s in all: 100 ms was not enough under a loaded parallel test
/// run).
fn retry_denied(mut op: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut attempt: u64 = 0;
    loop {
        match op() {
            Err(e) if attempt < 200 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis((1 + attempt / 4).min(10)));
            }
            result => return result,
        }
    }
}

/// Atomically write `data` to `path`: write a uniquely named temp file
/// (created with `create_new`, so an existing file or symlink at that name is
/// never followed), then rename over `path`. The temp file is removed on error.
pub fn atomic_write(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = unique_temp_path(path);
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(data)?;
        f.flush()?;
        drop(f);
        retry_denied(|| std::fs::rename(&tmp, path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Aggregate statistics about the cache, returned by
/// [`FunctionCache::stats`].
#[derive(Debug)]
pub struct CacheStats {
    /// Number of entries currently held in the in-memory tier.
    pub entries: u64,
}

/// Helper to compute a cache key
pub fn make_key(
    content_hash: u64,
    function_id: &str,
    params: &(impl serde::Serialize + std::fmt::Debug),
) -> CacheKey {
    let params_bytes = bincode::serde::encode_to_vec(params, bincode::config::standard())
        .unwrap_or_else(|e| {
            tracing::warn!("Failed to serialize cache params: {}", e);
            // Use debug representation as fallback to avoid hash collision
            format!("{:?}", params).into_bytes()
        });
    let params_hash = u64::from_be_bytes(
        blake3::hash(&params_bytes).as_bytes()[0..8]
            .try_into()
            .unwrap(),
    );

    CacheKey {
        content_hash,
        function_id: function_id.to_string(),
        params_hash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cache_set_get() {
        let dir = std::env::temp_dir().join("pledgepack_cache_test");
        let cache = FunctionCache::new(dir.clone(), false);

        let key = make_key(123, "test_fn", &"params");
        let entry = CacheEntry {
            code: "console.log('hello')".to_string(),
            source_map: None,
            deps: vec!["./foo".to_string()],
            created_at: 0,
            version: CACHE_FORMAT_VERSION,
        };

        cache.set(key.clone(), entry.clone());
        let result = cache.get(&key).unwrap();
        assert_eq!(result.code, entry.code);
    }
}

#[cfg(test)]
mod atomic_tests {
    use super::*;

    #[test]
    fn unique_temp_paths_never_collide() {
        let p = std::path::Path::new("/tmp/x/entry.bin");
        let a = unique_temp_path(p);
        let b = unique_temp_path(p);
        assert_ne!(a, b);
        assert_eq!(a.parent(), p.parent());
    }

    #[test]
    fn concurrent_atomic_writes_to_one_path_all_succeed() {
        let dir = tempfile_dir("atomic_concurrent");
        let target = dir.join("entry.bin");
        let handles: Vec<_> = (0..16u8)
            .map(|i| {
                let target = target.clone();
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        atomic_write(&target, &[i; 4096]).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let data = std::fs::read(&target).unwrap();
        assert_eq!(data.len(), 4096);
        assert!(data.iter().all(|b| *b == data[0]), "torn write");
        // no stray temp files
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tempfile_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pledgepack_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}

#[cfg(test)]
mod pack_tests {
    use super::*;

    fn entry(code: &str) -> CacheEntry {
        CacheEntry {
            code: code.to_string(),
            source_map: Some("{}".to_string()),
            deps: vec!["./a".to_string()],
            created_at: 1,
            version: CACHE_FORMAT_VERSION,
        }
    }

    fn dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("pledgepack_pack_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn idx_count(d: &std::path::Path) -> usize {
        std::fs::read_dir(d)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|x| x == "idx")
            })
            .count()
    }

    #[test]
    fn entries_survive_reopen_and_use_few_files() {
        let d = dir("reopen");
        {
            let c = FunctionCache::new(d.clone(), true);
            for i in 0..500u64 {
                c.set(make_key(i, "t", &"p"), entry(&format!("code{i}")));
            }
        } // drop flushes
        let files = std::fs::read_dir(&d).unwrap().count();
        assert_eq!(files, 2, "500 entries must land in one .dat + one .idx");
        let c = FunctionCache::new(d.clone(), true);
        for i in 0..500u64 {
            assert_eq!(
                c.get(&make_key(i, "t", &"p")).unwrap().code,
                format!("code{i}")
            );
        }
        assert!(c.get(&make_key(9999, "t", &"p")).is_none());
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn many_builds_compact_into_few_packs_without_losing_entries() {
        let d = dir("compact");
        let rounds = COMPACT_PACKS as u64 * 2 + 3;
        for round in 0..rounds {
            let c = FunctionCache::new(d.clone(), true);
            c.set(make_key(round, "t", &"p"), entry(&format!("r{round}")));
        }
        assert!(idx_count(&d) < COMPACT_PACKS, "expected compaction");
        let c = FunctionCache::new(d.clone(), true);
        for round in 0..rounds {
            assert_eq!(
                c.get(&make_key(round, "t", &"p")).unwrap().code,
                format!("r{round}")
            );
        }
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn pack_without_index_is_ignored() {
        let d = dir("torn");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("pack-1-1.dat"), b"garbage").unwrap();
        let c = FunctionCache::new(d.clone(), true);
        assert!(c.get(&make_key(1, "t", &"p")).is_none());
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn invalidate_drops_unflushed_entries_and_clear_empties_disk() {
        let d = dir("inval");
        let c = FunctionCache::new(d.clone(), true);
        c.set(make_key(1, "t", &"p"), entry("one"));
        c.set(make_key(2, "t", &"p"), entry("two"));
        c.invalidate_by_content(1);
        assert!(c.get(&make_key(1, "t", &"p")).is_none());
        c.flush();
        c.clear();
        assert!(c.get(&make_key(2, "t", &"p")).is_none());
        drop(c);
        let c = FunctionCache::new(d.clone(), true);
        assert!(c.get(&make_key(2, "t", &"p")).is_none());
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// ROADMAP goal 60 / SECURITY-100 #60: a pre-MAC pack (format 1) is
    /// refused loudly, an authenticated older pack is ignored and rebuilt,
    /// and the floor can be raised.
    #[test]
    fn cache_format_floor_refuses_pre_mac_packs() {
        let d = dir("floor");
        let c = FunctionCache::new(d.clone(), true);
        c.set(make_key(1, "t", &"p"), entry("current"));
        drop(c);
        // A current pack loads under the default floor.
        let c = FunctionCache::open(d.clone(), true, CACHE_FORMAT_FLOOR).unwrap();
        assert_eq!(c.get(&make_key(1, "t", &"p")).unwrap().code, "current");
        drop(c);

        // Format 2 (`PLGMAC01`) is authenticated but older: ignored, no error.
        std::fs::write(d.join("pack-0-2.dat"), b"x").unwrap();
        let mut v2 = PROTECTED_MAGIC.to_vec();
        v2.extend_from_slice(&[0u8; MAC_LEN]);
        std::fs::write(d.join("pack-0-2.idx"), &v2).unwrap();
        let c = FunctionCache::open(d.clone(), true, CACHE_FORMAT_FLOOR).unwrap();
        assert_eq!(c.get(&make_key(1, "t", &"p")).unwrap().code, "current");
        drop(c);
        // Raising the floor to 3 refuses the format-2 pack.
        let err = FunctionCache::open(d.clone(), true, 3)
            .err()
            .expect("refused");
        assert_eq!(err.packs, vec![("pack-0-2.idx".to_string(), 2)]);

        // Format 1 (no MAC at all) is below the built-in floor.
        let _ = std::fs::remove_file(d.join("pack-0-2.idx"));
        std::fs::write(d.join("pack-0-1.dat"), b"x").unwrap();
        std::fs::write(d.join("pack-0-1.idx"), b"legacy rows").unwrap();
        let err = FunctionCache::open(d.clone(), true, 0)
            .err()
            .expect("refused");
        assert_eq!(err.floor, CACHE_FORMAT_FLOOR);
        assert_eq!(err.packs, vec![("pack-0-1.idx".to_string(), 1)]);
        let msg = err.to_string();
        assert!(
            msg.contains("format 1") && msg.contains("pledge cache clear"),
            "{msg}"
        );
        // `new` keeps working, memory-only, and never reads the refused pack.
        let c = FunctionCache::new(d.clone(), true);
        assert!(c.get(&make_key(1, "t", &"p")).is_none());
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A rewritten format number fails the MAC: the version is authenticated.
    #[test]
    fn pack_format_version_is_covered_by_the_mac() {
        let d = dir("fmtmac");
        let c = FunctionCache::new(d.clone(), true);
        c.set(make_key(1, "t", &"p"), entry("x"));
        drop(c);
        let idx = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| p.extension().is_some_and(|x| x == "idx"))
            .unwrap();
        let mut raw = std::fs::read(&idx).unwrap();
        assert_eq!(&raw[..8], PACK_MAGIC);
        raw[8..12].copy_from_slice(&(CACHE_FORMAT_VERSION + 1).to_le_bytes());
        std::fs::write(&idx, &raw).unwrap();
        let c = FunctionCache::open(d.clone(), true, CACHE_FORMAT_FLOOR).unwrap();
        assert!(c.get(&make_key(1, "t", &"p")).is_none());
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BUGS-2026-12-17 pledgepack #9: the bytes served are the bytes that
    /// were authenticated. A `.dat` swapped after it was written or loaded
    /// is never read.
    #[test]
    fn swapped_pack_data_is_never_served() {
        let d = dir("swapdat");
        let k = make_key(1, "t", &"p");
        let find_dat = |d: &std::path::Path| {
            std::fs::read_dir(d)
                .unwrap()
                .filter_map(|e| e.ok().map(|e| e.path()))
                .find(|p| p.extension().is_some_and(|x| x == "dat"))
                .unwrap()
        };

        // Written by this process, mapped lazily: the swap is detected.
        let c = FunctionCache::new(d.clone(), true);
        c.set(k.clone(), entry("x"));
        c.flush();
        c.memory.clear();
        let dat = find_dat(&d);
        let mut evil = std::fs::read(&dat).unwrap();
        for b in evil.iter_mut() {
            *b ^= 0x5a;
        }
        std::fs::write(&dat, &evil).unwrap();
        assert!(c.get(&k).is_none(), "swapped .dat was served");
        drop(c);
        let _ = std::fs::remove_dir_all(&d);

        // Loaded from disk: the verified mapping is kept, so replacing the
        // file afterwards (when the OS allows it) changes nothing.
        let c = FunctionCache::new(d.clone(), true);
        c.set(k.clone(), entry("x"));
        drop(c);
        let c = FunctionCache::open(d.clone(), true, CACHE_FORMAT_FLOOR).unwrap();
        let dat = find_dat(&d);
        let tmp = d.join("evil.tmp");
        std::fs::write(&tmp, b"garbage").unwrap();
        let _ = std::fs::rename(&tmp, &dat);
        assert_eq!(c.get(&k).map(|e| e.code).as_deref(), Some("x"));
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// ROADMAP goal 59 / SECURITY-100 #55: rotating the key writes a new key
    /// and removes everything MAC'd under the old one.
    #[test]
    fn cache_rotate_key_writes_a_new_key_and_invalidates_packs() {
        if std::env::var(LOCAL_CACHE_KEY_ENV).is_ok() {
            return; // the environment owns the key
        }
        let d = dir("rotate");
        let c = FunctionCache::new(d.clone(), true);
        c.set(make_key(1, "t", &"p"), entry("x"));
        drop(c);
        std::fs::write(d.join("module_graph.bin"), b"g").unwrap();
        std::fs::write(d.join("osv-cache.json"), b"{}").unwrap();
        std::fs::write(d.join("unrelated.txt"), b"keep").unwrap();
        let old_key = local_integrity_key(&d);

        let report = rotate_local_integrity_key(&d).unwrap();
        let new_key = local_integrity_key(&d);
        assert_ne!(old_key, new_key, "a new key was written");
        assert_eq!(report.key_file, local_key_path(&d));
        let names: Vec<String> = report
            .invalidated
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n.ends_with(".idx")), "{names:?}");
        assert!(names.iter().any(|n| n.ends_with(".dat")), "{names:?}");
        assert!(names.contains(&"module_graph.bin".to_string()));
        assert!(names.contains(&"osv-cache.json".to_string()));
        assert!(d.join("unrelated.txt").exists());
        let c = FunctionCache::new(d.clone(), true);
        assert!(c.get(&make_key(1, "t", &"p")).is_none());
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// ROADMAP goal 59 / SECURITY-100 #56: cache and key directories are
    /// owner-only on unix, and the audit reports a group/world-open one.
    #[cfg(unix)]
    #[test]
    fn cache_dirs_are_owner_only_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("perms");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(audit_dir_permissions(&d).is_some());
        let c = FunctionCache::new(d.clone(), true);
        drop(c);
        let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(audit_dir_permissions(&d).is_none());
        if let Some(key) = local_key_path(&d) {
            let keys = key.parent().unwrap();
            let mode = std::fs::metadata(keys).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o077, 0, "~/.pledge/keys is owner-only");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

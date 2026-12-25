// Git-based cache invalidation
//
// Uses git tree hashes instead of file content hashes for faster
// cache invalidation on large repos. A single `git ls-files` + hash
// is much faster than reading every file to compute blake3 hashes.
//
// Strategy:
//   1. `git ls-files -s` gives file paths + blob hashes in one command
//   2. The git tree hash for a directory captures the entire state
//   3. If the tree hash hasn't changed, all files under it are unchanged
//   4. If it has changed, fall back to per-file blob hashes

use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::{debug, info, warn};

/// Git-based file state tracker
pub struct GitCacheInvalidator {
    /// Map of file path → git blob hash (from `git ls-files -s`)
    file_hashes: HashMap<PathBuf, String>,
    /// Git tree hash of the root directory (from `git write-tree`)
    root_tree_hash: Option<String>,
    /// Whether git is available in the repo
    available: bool,
}

impl GitCacheInvalidator {
    /// Create a new invalidator by reading git state from the given repo root
    pub fn new(repo_root: &Path) -> Self {
        let mut invalidator = Self {
            file_hashes: HashMap::new(),
            root_tree_hash: None,
            available: false,
        };

        match Self::read_git_state(repo_root) {
            Ok((mut file_hashes, tree_hash)) => {
                // Index blobs describe the worktree only for files without
                // unstaged edits; drop the others so they read as changed
                // (BUGS-2026-12-17 #10). If git cannot tell, trust none.
                match Self::unstaged_paths(repo_root) {
                    Some(paths) => {
                        for p in paths {
                            file_hashes.remove(&repo_root.join(p));
                        }
                    }
                    None => file_hashes.clear(),
                }
                invalidator.file_hashes = file_hashes;
                // `HEAD^{tree}` only describes the committed state. With
                // uncommitted edits to tracked files it would claim "nothing
                // changed" and let stale cached output be reused, so a dirty
                // worktree has no usable tree hash (=> "changed").
                invalidator.root_tree_hash = if Self::worktree_is_dirty(repo_root) {
                    None
                } else {
                    Some(tree_hash)
                };
                invalidator.available = true;
                info!(
                    "Git cache invalidator: {} tracked files, tree hash: {}",
                    invalidator.file_hashes.len(),
                    invalidator.root_tree_hash.as_deref().unwrap_or("?")
                );
            }
            // A project without git is normal (a new app has no repository
            // yet), and content hashes work as well: not worth a warning.
            Err(e) if e.to_string().contains("not a git repository") => {
                debug!("Not a git repository: using content hashes");
            }
            Err(e) => {
                warn!(
                    "Git cache invalidator unavailable ({}), falling back to content hashes",
                    e
                );
            }
        }

        invalidator
    }

    /// Check if git-based invalidation is available
    pub fn is_available(&self) -> bool {
        self.available
    }

    /// Get the root tree hash (captures entire repo state)
    pub fn root_tree_hash(&self) -> Option<&str> {
        self.root_tree_hash.as_deref()
    }

    /// Get the git blob hash for a specific file
    pub fn file_hash(&self, path: &Path) -> Option<&str> {
        self.file_hashes.get(path).map(|s| s.as_str())
    }

    /// Check if a file has changed by comparing git blob hashes
    pub fn has_file_changed(&self, path: &Path, previous_hash: Option<&str>) -> bool {
        match (self.file_hash(path), previous_hash) {
            (Some(current), Some(prev)) => current != prev,
            (Some(_), None) => true, // new file
            (None, Some(_)) => true, // file was removed
            (None, None) => true,    // unknown file
        }
    }

    /// Get all tracked file paths
    pub fn tracked_files(&self) -> Vec<&PathBuf> {
        self.file_hashes.keys().collect()
    }

    /// Compute a composite cache key from the root tree hash.
    /// If the tree hash is the same, the entire build can be cached.
    pub fn composite_cache_key(&self) -> Option<String> {
        self.root_tree_hash.clone()
    }

    /// True when the worktree may differ from `HEAD^{tree}`: tracked files
    /// differ from the index/HEAD, an untracked file exists, or a gitignored
    /// file exists outside the known dependency/output directories
    /// ([`IGNORED_NON_INPUT_DIRS`]). Generated sources and `.env` files are
    /// often gitignored yet are build inputs that `HEAD^{tree}` cannot see
    /// (BUGS-2026-12-17 #10). When git cannot tell us, the worktree is
    /// treated as dirty to stay on the safe side.
    fn worktree_is_dirty(repo_root: &Path) -> bool {
        // `normal` + `matching` report an untracked or ignored directory as
        // one entry (`?? gen/`, `!! node_modules/`) without reading what is
        // in it: `traditional` walks every node_modules (12 s against 0.2 s
        // in a monorepo).
        match Command::new("git")
            .args([
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=normal",
                "--ignored=matching",
            ])
            .current_dir(repo_root)
            .output()
        {
            Ok(out) if out.status.success() => porcelain_is_dirty(&out.stdout),
            _ => true,
        }
    }

    /// Tracked paths whose worktree content differs from the index
    /// (modified or deleted), relative to `repo_root`. `None` if git fails.
    fn unstaged_paths(repo_root: &Path) -> Option<Vec<String>> {
        let out = Command::new("git")
            .args(["ls-files", "-m", "-z"])
            .current_dir(repo_root)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(
            out.stdout
                .split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect(),
        )
    }

    /// Read git state: file blob hashes and root tree hash
    fn read_git_state(repo_root: &Path) -> Result<(HashMap<PathBuf, String>, String)> {
        // Get all tracked files with their blob hashes
        let output = ls_files_staged(repo_root)?;
        if !output.status.success() {
            anyhow::bail!(
                "git ls-files failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let file_hashes: HashMap<PathBuf, String> =
            parse_ls_files_staged(repo_root, &output.stdout).collect();

        // Get the root tree hash via `git write-tree`
        // This requires the index to be up-to-date. We use `git rev-parse HEAD^{tree}`
        // as a fallback which gets the tree hash of the current commit.
        let tree_hash = Self::get_tree_hash(repo_root)?;

        Ok((file_hashes, tree_hash))
    }

    /// Get the git tree hash for the current HEAD
    fn get_tree_hash(repo_root: &Path) -> Result<String> {
        // Try HEAD^{tree} first (committed state)
        let output = Command::new("git")
            .args(["rev-parse", "HEAD^{tree}"])
            .current_dir(repo_root)
            .output();

        match output {
            Ok(result) if result.status.success() => {
                let hash = String::from_utf8_lossy(&result.stdout).trim().to_string();
                if !hash.is_empty() {
                    return Ok(hash);
                }
            }
            _ => {}
        }

        // Fallback: try writing the current index as a tree
        // This captures staged but uncommitted changes too
        let output = Command::new("git")
            .args(["write-tree"])
            .current_dir(repo_root)
            .output();

        match output {
            Ok(result) if result.status.success() => {
                let hash = String::from_utf8_lossy(&result.stdout).trim().to_string();
                if !hash.is_empty() {
                    return Ok(hash);
                }
            }
            _ => {}
        }

        // Last resort: use a hash of all file blob hashes
        let mut all_hashes: Vec<(String, String)> = file_hashes_iter(repo_root)?
            .into_iter()
            .map(|(p, h)| (p.to_string_lossy().to_string(), h))
            .collect();
        all_hashes.sort_by(|a, b| a.0.cmp(&b.0));

        let combined: String = all_hashes
            .iter()
            .map(|(p, h)| format!("{}:{}", p, h))
            .collect::<Vec<_>>()
            .join("|");

        let hash = blake3::hash(combined.as_bytes());
        Ok(hash.to_hex().as_str().to_string())
    }

    /// Check if the repo state has changed since the last build
    /// by comparing tree hashes
    pub fn has_repo_changed(&self, previous_tree_hash: Option<&str>) -> bool {
        match (self.root_tree_hash(), previous_tree_hash) {
            (Some(current), Some(prev)) => current != prev,
            _ => true, // If we can't determine, assume changed
        }
    }
}

/// Gitignored directories that hold dependencies or build output, not
/// sources: an ignored entry under one of these does not make the worktree
/// dirty. Every other ignored file (generated code, `.env`) does.
const IGNORED_NON_INPUT_DIRS: &[&str] = &["node_modules", ".pledge", ".pledgepack", "dist"];

/// Does `git status --porcelain=v1 -z --ignored` output describe a worktree
/// that may differ from `HEAD^{tree}`?
fn porcelain_is_dirty(stdout: &[u8]) -> bool {
    for entry in stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let Some(path) = entry.get(3..) else {
            return true;
        };
        if !entry.starts_with(b"!! ") {
            // Tracked change or untracked file. (A rename's second path is
            // a separate NUL-terminated field; the first already decided.)
            return true;
        }
        let path = String::from_utf8_lossy(path);
        let non_input = path
            .split('/')
            .any(|seg| IGNORED_NON_INPUT_DIRS.contains(&seg));
        if !non_input {
            return true;
        }
    }
    false
}

/// `git ls-files -s -z`: NUL-separated, so paths come out verbatim. Without
/// `-z`, git C-quotes non-ASCII paths (`"src/caf\303\251.ts"`) and those
/// files never matched the cache.
fn ls_files_staged(repo_root: &Path) -> std::io::Result<std::process::Output> {
    Command::new("git")
        .args(["ls-files", "-s", "-z"])
        .current_dir(repo_root)
        .output()
}

/// Parse `ls-files -s -z` records: `<mode> <hash> <stage>\t<path>\0`.
fn parse_ls_files_staged<'a>(
    repo_root: &'a Path,
    stdout: &'a [u8],
) -> impl Iterator<Item = (PathBuf, String)> + 'a {
    stdout
        .split(|b| *b == 0)
        .filter(|r| !r.is_empty())
        .filter_map(move |record| {
            let record = String::from_utf8_lossy(record);
            let (meta, path) = record.split_once('\t')?;
            let blob_hash = meta.split_whitespace().nth(1)?.to_string();
            Some((repo_root.join(path), blob_hash))
        })
}

fn file_hashes_iter(repo_root: &Path) -> Result<Vec<(PathBuf, String)>> {
    let output = ls_files_staged(repo_root)?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    Ok(parse_ls_files_staged(repo_root, &output.stdout).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git available");
        assert!(st.status.success(), "git {:?} failed", args);
    }

    #[test]
    fn dirty_worktree_is_reported_as_changed() {
        let dir = std::env::temp_dir().join(format!("pledgepack_git_dirty_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.ts"), "export const a = 1;").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        let clean = GitCacheInvalidator::new(&dir);
        let clean_hash = clean.root_tree_hash().map(|s| s.to_string());
        assert!(clean_hash.is_some());
        assert!(!clean.has_repo_changed(clean_hash.as_deref()));

        // Uncommitted edit: HEAD^{tree} is unchanged, but the repo has changed.
        std::fs::write(dir.join("a.ts"), "export const a = 2;").unwrap();
        let dirty = GitCacheInvalidator::new(&dir);
        assert!(
            dirty.has_repo_changed(clean_hash.as_deref()),
            "uncommitted edits must invalidate the tree-hash fast path"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// BUGS-2026-12-17 pledgepack #10: untracked and gitignored inputs, and
    /// unstaged edits, are not "unchanged".
    #[test]
    fn untracked_ignored_and_unstaged_files_count_as_changed() {
        let dir =
            std::env::temp_dir().join(format!("pledgepack_git_untracked_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join(".gitignore"), "gen/\nnode_modules/\n").unwrap();
        std::fs::write(dir.join("a.ts"), "export const a = 1;").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        let clean = GitCacheInvalidator::new(&dir);
        let clean_hash = clean.root_tree_hash().map(|s| s.to_string());
        assert!(clean_hash.is_some());
        let a = dir.join("a.ts");
        let a_blob = clean.file_hash(&a).map(|s| s.to_string());
        assert!(a_blob.is_some());

        // Ignored dependency dirs do not count.
        std::fs::create_dir_all(dir.join("node_modules/x")).unwrap();
        std::fs::write(dir.join("node_modules/x/i.js"), "1").unwrap();
        let deps = GitCacheInvalidator::new(&dir);
        assert!(!deps.has_repo_changed(clean_hash.as_deref()));

        // An untracked source file.
        std::fs::write(dir.join("b.ts"), "export const b = 1;").unwrap();
        let untracked = GitCacheInvalidator::new(&dir);
        assert!(untracked.has_repo_changed(clean_hash.as_deref()));
        std::fs::remove_file(dir.join("b.ts")).unwrap();

        // A gitignored generated input.
        std::fs::create_dir_all(dir.join("gen")).unwrap();
        std::fs::write(dir.join("gen/routes.ts"), "export {}").unwrap();
        let ignored = GitCacheInvalidator::new(&dir);
        assert!(ignored.has_repo_changed(clean_hash.as_deref()));
        std::fs::remove_dir_all(dir.join("gen")).unwrap();

        // An unstaged edit: the index blob no longer describes the file.
        std::fs::write(&a, "export const a = 2;").unwrap();
        let edited = GitCacheInvalidator::new(&dir);
        assert_eq!(edited.file_hash(&a), None);
        assert!(edited.has_file_changed(&a, a_blob.as_deref()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn porcelain_parsing() {
        assert!(!porcelain_is_dirty(b""));
        assert!(!porcelain_is_dirty(b"!! node_modules/\0!! pkg/a/dist/\0"));
        assert!(porcelain_is_dirty(b"!! .env\0"));
        assert!(porcelain_is_dirty(b"?? new.ts\0"));
        assert!(porcelain_is_dirty(b" M a.ts\0"));
    }

    #[test]
    fn test_invalid_without_git() {
        // In a non-git directory, the invalidator should be unavailable
        let tmp = std::env::temp_dir().join("pledgepack_git_test_nonexistent");
        let invalidator = GitCacheInvalidator::new(&tmp);
        // May or may not be available depending on test environment
        // Just ensure it doesn't panic
        let _ = invalidator.is_available();
    }
}

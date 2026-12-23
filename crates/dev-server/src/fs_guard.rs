//! Filesystem access policy for the dev server's file-serving routes.
//!
//! Every route that reads a file named by the request (`/{*path}`, `/@fs/`,
//! `/@id/`, `/__pledge_public/`) goes through [`resolve_servable`], which
//!
//! 1. rejects Windows tricks lexically (alternate data streams `file::$DATA`,
//!    trailing dots/spaces, NUL bytes),
//! 2. canonicalizes the target (resolving symlinks, `..`, case differences and
//!    8.3 short names to the real on-disk path),
//! 3. requires the canonical path to sit inside an *allowed root* (the project
//!    root plus any roots listed in `PLEDGE_DEV_FS_ALLOW`, like Vite's
//!    `server.fs.allow`),
//! 4. applies a deny-list of secret-bearing names (`.env*`, dotfiles, private
//!    keys, credentials, the pledge config) to both the requested and the
//!    canonical path, so neither a symlink *to* a secret nor a secret reached
//!    through a differently-cased/short name is served, and
//! 5. only serves files with a module-like or static-asset extension.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// Environment variable listing extra allowed roots (OS path-list separated).
pub const FS_ALLOW_ENV: &str = "PLEDGE_DEV_FS_ALLOW";

/// Why a path was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denied {
    /// The file does not exist (or cannot be resolved).
    NotFound,
    /// The path is outside the allowed roots or names a protected file.
    Forbidden,
}

/// Extensions the dev server will serve: module-like sources and static assets.
const ALLOWED_EXTENSIONS: &[&str] = &[
    // modules / sources
    "js", "mjs", "cjs", "jsx", "ts", "tsx", "mts", "cts", "css", "scss", "sass", "less", "styl",
    "json", "vue", "svelte", "astro", "html", "htm", "md", "mdx", "wasm", "map", // assets
    "png", "jpg", "jpeg", "gif", "svg", "webp", "avif", "ico", "bmp", "woff", "woff2", "ttf",
    "otf", "eot", "mp4", "webm", "ogg", "mp3", "wav", "flac", "pdf", "txt", "xml", "csv",
];

/// File names (lowercased) that never get served.
const DENIED_NAMES: &[&str] = &[
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "secrets.json",
    "secret.json",
    "credentials.json",
    "credentials",
    "service-account.json",
    "serviceaccount.json",
    "auth.json",
    "htpasswd",
    "shadow",
    "passwd",
];

/// Extensions (lowercased) of private key / keystore material.
const DENIED_EXTENSIONS: &[&str] = &[
    "pem", "key", "p12", "pfx", "keystore", "jks", "asc", "gpg", "kdbx", "ppk", "crt", "cer",
];

/// Project manifests / lockfiles: never useful to a browser as plain files and
/// they leak the dependency tree. `package.json` may still be *imported as a
/// module* (`import pkg from './package.json'`); lockfiles never are.
const MANIFEST_NAMES: &[&str] = &["package.json"];
const LOCKFILE_NAMES: &[&str] = &[
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
];

fn file_name_lower(path: &Path) -> Option<String> {
    path.file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
}

/// True for `package.json`.
pub fn is_manifest(path: &Path) -> bool {
    file_name_lower(path).is_some_and(|n| MANIFEST_NAMES.contains(&n.as_str()))
}

/// True for package-manager lockfiles.
pub fn is_lockfile(path: &Path) -> bool {
    file_name_lower(path).is_some_and(|n| LOCKFILE_NAMES.contains(&n.as_str()))
}

/// Returns true if a single path component (a file or directory name) is
/// protected. `parent` is the previous component, used to allow pnpm's
/// `node_modules/.pnpm` store.
fn component_denied(name: &str, parent: Option<&str>) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with('.') {
        // node_modules/.pnpm holds real package files under pnpm layouts;
        // node_modules/.pledge-deps is our own dependency pre-bundle output.
        if (lower == ".pnpm" || lower == ".pledge-deps")
            && parent.is_some_and(|p| p.eq_ignore_ascii_case("node_modules"))
        {
            return false;
        }
        return true;
    }
    if DENIED_NAMES.contains(&lower.as_str()) {
        return true;
    }
    if lower.starts_with("pledge.config.") || lower.starts_with("pledgepack.config.") {
        return true;
    }
    if let Some(ext) = lower.rsplit_once('.').map(|(_, e)| e)
        && DENIED_EXTENSIONS.contains(&ext)
    {
        return true;
    }
    false
}

/// Lexical check of a (root-relative or absolute) path's components against
/// the deny-list. Case-insensitive on every platform.
pub fn path_is_denied(path: &Path) -> bool {
    let mut parent: Option<String> = None;
    let comps: Vec<_> = path.components().collect();
    for (i, comp) in comps.iter().enumerate() {
        if let Component::Normal(name) = comp {
            let name = name.to_string_lossy();
            // CONTRACT-V3 §2: pledgejs generates the client entries under
            // `.pledge/gen/`; that subtree (and only it) is servable. The
            // policy, diagnostics and build output in `.pledge/` stay denied.
            let gen_dir = name.eq_ignore_ascii_case(".pledge")
                && matches!(comps.get(i + 1), Some(Component::Normal(n)) if n.to_string_lossy().eq_ignore_ascii_case("gen"));
            if !gen_dir && component_denied(&name, parent.as_deref()) {
                return true;
            }
            parent = Some(name.into_owned());
        }
    }
    false
}

/// True if the file's extension is one the dev server is willing to serve.
pub fn extension_allowed(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|e| ALLOWED_EXTENSIONS.contains(&e.as_str()))
}

/// Windows-style path tricks that must never reach the filesystem, checked on
/// every platform so behaviour does not depend on the host OS. `raw` is the
/// request-derived portion (may include a drive prefix for `/@fs/C:/...`).
fn lexically_suspicious(raw: &str) -> bool {
    if raw.contains('\0') {
        return true;
    }
    // `//host/share`, `\\host\share`, `\\?\`, `\.` — UNC/device paths. Joining
    // them discards the project root, and on Windows canonicalizing them can
    // trigger an outbound SMB connection (NTLM hash leak) to an attacker host.
    if raw.starts_with("//") || raw.starts_with("\\\\") || raw.starts_with('\\') {
        return true;
    }
    // Strip a leading drive prefix ("C:") before looking for stream colons.
    let b = raw.as_bytes();
    let rest = if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        &raw[2..]
    } else {
        raw
    };
    if rest.contains(':') {
        return true; // NTFS alternate data stream (`.env::$DATA`) or device path
    }
    // Residual `%XX` escapes mean the string was double-encoded (the router
    // already percent-decoded once): `%252e%252e%252f` → `%2e%2e%2f` here →
    // `../` if anything downstream decoded again. Refuse rather than rely on
    // every downstream consumer never decoding.
    if raw
        .as_bytes()
        .windows(3)
        .any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit())
    {
        return true;
    }
    rest.split(['/', '\\']).any(|seg| {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
        // Trailing dot/space on any other segment is silently trimmed by
        // Windows, letting `.env.` reach `.env`.
        if seg.ends_with('.') || seg.ends_with(' ') {
            return true;
        }
        // Windows device names are special in *every* directory: `root/CON`
        // opens the console device, not a file. Compare the stem (the part
        // before the first `.` — `NUL.txt` is still NUL to Windows).
        let stem = seg.split('.').next().unwrap_or(seg).to_ascii_uppercase();
        matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        )
    })
}

/// The allowed roots: canonical project root plus `PLEDGE_DEV_FS_ALLOW` entries.
///
/// Every served file asks for these, so they are canonicalized once per
/// (root, `PLEDGE_DEV_FS_ALLOW` value) rather than on every request.
pub(crate) fn allowed_roots(root: &Path) -> Vec<PathBuf> {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::sync::{Mutex, OnceLock};
    type Key = (PathBuf, Option<OsString>);
    static CACHE: OnceLock<Mutex<HashMap<Key, Vec<PathBuf>>>> = OnceLock::new();
    let key = (root.to_path_buf(), std::env::var_os(FS_ALLOW_ENV));
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return hit;
    }
    let roots = compute_allowed_roots(root);
    // A root that does not exist yet is not cached, so it is retried.
    if !roots.is_empty()
        && let Ok(mut c) = cache.lock()
    {
        if c.len() >= 64 {
            c.clear();
        }
        c.insert(key, roots.clone());
    }
    roots
}

fn compute_allowed_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(r) = std::fs::canonicalize(root) {
        roots.push(r);
    }
    if let Some(extra) = std::env::var_os(FS_ALLOW_ENV) {
        for p in std::env::split_paths(&extra) {
            if let Ok(c) = std::fs::canonicalize(&p) {
                roots.push(c);
            }
        }
    }
    roots
}

/// Resolve `candidate` (an already-joined filesystem path derived from
/// `request_path`) to a canonical file path that is safe to serve.
///
/// `request_path` is the raw, request-derived string, used for the lexical
/// Windows-trick checks. `candidate` must exist and be a regular file.
pub fn resolve_servable(
    root: &Path,
    request_path: &str,
    candidate: &Path,
) -> Result<PathBuf, Denied> {
    resolve_servable_with(root, request_path, candidate, false)
}

/// [`resolve_servable`] for a request that is an ES module import
/// (`?import`, or a browser `Sec-Fetch-Dest: script` fetch): `package.json`
/// may be imported as a module. Lockfiles are still refused.
pub fn resolve_servable_module(
    root: &Path,
    request_path: &str,
    candidate: &Path,
) -> Result<PathBuf, Denied> {
    resolve_servable_with(root, request_path, candidate, true)
}

fn resolve_servable_with(
    root: &Path,
    request_path: &str,
    candidate: &Path,
    allow_manifest: bool,
) -> Result<PathBuf, Denied> {
    if lexically_suspicious(request_path) {
        return Err(Denied::Forbidden);
    }
    let canonical = std::fs::canonicalize(candidate).map_err(|_| Denied::NotFound)?;
    if !canonical.is_file() {
        return Err(Denied::NotFound);
    }
    let roots = allowed_roots(root);
    let Some(matched_root) = roots.iter().find(|r| canonical.starts_with(r)) else {
        return Err(Denied::Forbidden);
    };

    // Deny-list applies to the request as written (catches a secret-named
    // symlink) and to the resolved real path (catches a symlink, short name or
    // case variant that resolves to a secret).
    let rel_canonical = canonical
        .strip_prefix(matched_root)
        .unwrap_or(canonical.as_path());
    if path_is_denied(rel_canonical) {
        return Err(Denied::Forbidden);
    }
    let rel_request = candidate.strip_prefix(root).unwrap_or(candidate);
    if path_is_denied(rel_request) {
        return Err(Denied::Forbidden);
    }
    if !extension_allowed(&canonical) {
        return Err(Denied::Forbidden);
    }
    // Manifests/lockfiles, checked on both the requested and the real name.
    for p in [candidate, canonical.as_path()] {
        if is_lockfile(p) || (!allow_manifest && is_manifest(p)) {
            return Err(Denied::Forbidden);
        }
    }
    Ok(canonical)
}

/// The real path of a file that a served module imports. It may be of any
/// type and may lie outside the project (a workspace package), but secrets,
/// dotfiles and lockfiles stay refused.
pub fn resolve_imported(
    root: &Path,
    request_path: &str,
    candidate: &Path,
    is_imported: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if lexically_suspicious(request_path) {
        return None;
    }
    let canonical = std::fs::canonicalize(candidate).ok()?;
    if !canonical.is_file() || !is_imported(&canonical) {
        return None;
    }
    // Judge the part below the folder shared with the project: a dotted
    // folder above both (`~/.work/repo`) says nothing about the file.
    let root = std::fs::canonicalize(root).ok()?;
    let below = |p: &Path| -> PathBuf {
        let shared = p
            .components()
            .zip(root.components())
            .take_while(|(a, b)| a == b)
            .count();
        p.components().skip(shared).collect()
    };
    let refused = path_is_denied(&below(&canonical))
        || path_is_denied(Path::new(candidate.file_name()?))
        || is_lockfile(&canonical)
        || is_lockfile(candidate);
    (!refused).then_some(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_imported_file_is_servable_unless_it_is_a_secret() {
        let dir = std::env::temp_dir().join(format!("pledge-fsg-imp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = dir.join("app");
        std::fs::create_dir_all(&app).unwrap();
        for f in ["lib.ts", "data.yaml", ".env", "yarn.lock"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let get = |f: &str, yes: bool| resolve_imported(&app, f, &dir.join(f), |_| yes);
        assert!(get("lib.ts", true).is_some());
        assert!(get("data.yaml", true).is_some());
        assert!(get("lib.ts", false).is_none());
        assert!(get(".env", true).is_none());
        assert!(get("yarn.lock", true).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pledge_gen_is_servable_but_the_rest_of_dot_pledge_is_not() {
        assert!(!path_is_denied(Path::new(".pledge/gen/client/runtime.tsx")));
        assert!(!path_is_denied(Path::new(
            "/p/.pledge/gen/client/routes/a.tsx"
        )));
        assert!(path_is_denied(Path::new(".pledge/build-policy.json")));
        assert!(path_is_denied(Path::new(".pledge/client/runtime.abc.js")));
        assert!(path_is_denied(Path::new(".pledge/gen/.env")));
        assert!(path_is_denied(Path::new(".git/gen/x.js")));
    }

    #[test]
    fn denies_dotfiles_and_secrets() {
        for p in [
            ".env",
            ".ENV.local",
            "sub/.env.production",
            ".git/config",
            "certs/server.pem",
            "certs/SERVER.KEY",
            "id_rsa",
            "secrets.json",
            "pledge.config.ts",
            "a/.ssh/known_hosts",
        ] {
            assert!(path_is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    #[test]
    fn allows_normal_and_pnpm_paths() {
        for p in [
            "src/main.tsx",
            "node_modules/react/index.js",
            "node_modules/.pnpm/react@18.0.0/node_modules/react/index.js",
            "node_modules/.pledge-deps/react.js",
            "public/logo.svg",
        ] {
            assert!(!path_is_denied(Path::new(p)), "{p} should be allowed");
        }
        // .pnpm/.pledge-deps outside node_modules are plain dotdirs
        assert!(path_is_denied(Path::new("src/.pnpm/x.js")));
        assert!(path_is_denied(Path::new("src/.pledge-deps/x.js")));
    }

    #[test]
    fn manifests_and_lockfiles_are_denied_to_plain_fetches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        std::fs::create_dir_all(root.join("src")).unwrap();
        for name in [
            "package.json",
            "package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "npm-shrinkwrap.json",
        ] {
            std::fs::write(root.join(name), "{}").unwrap();
        }
        std::fs::write(root.join("src/data.json"), "{}").unwrap();

        // package.json: refused as a plain file, allowed as a module import.
        let pj = root.join("package.json");
        assert_eq!(
            resolve_servable(&root, "package.json", &pj),
            Err(Denied::Forbidden)
        );
        assert!(resolve_servable_module(&root, "package.json", &pj).is_ok());
        // Case variants resolve to the same file and are refused too.
        let upper = root.join("PACKAGE.JSON");
        if upper.exists() {
            assert_eq!(
                resolve_servable(&root, "PACKAGE.JSON", &upper),
                Err(Denied::Forbidden)
            );
        }
        // Lockfiles: never (either mode). Only the JSON ones pass the extension
        // allowlist, the YAML/.lock ones are refused by it as well.
        for name in [
            "package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "npm-shrinkwrap.json",
        ] {
            let p = root.join(name);
            assert_eq!(
                resolve_servable(&root, name, &p),
                Err(Denied::Forbidden),
                "{name}"
            );
            assert_eq!(
                resolve_servable_module(&root, name, &p),
                Err(Denied::Forbidden),
                "{name} (module)"
            );
        }
        // Ordinary JSON stays servable.
        assert!(resolve_servable(&root, "src/data.json", &root.join("src/data.json")).is_ok());
    }

    #[test]
    fn extension_allowlist() {
        assert!(extension_allowed(Path::new("a.tsx")));
        assert!(extension_allowed(Path::new("a.PNG")));
        assert!(!extension_allowed(Path::new("Cargo.toml")));
        assert!(!extension_allowed(Path::new("db.sqlite")));
        assert!(!extension_allowed(Path::new("noext")));
    }

    #[test]
    fn windows_tricks_are_suspicious() {
        assert!(lexically_suspicious(".env::$DATA"));
        assert!(lexically_suspicious("src/main.js:secret"));
        assert!(lexically_suspicious(".env."));
        assert!(lexically_suspicious("src/a.js "));
        assert!(lexically_suspicious("a\0.js"));
        // UNC / device paths must be rejected before canonicalization so a
        // request cannot trigger an outbound SMB lookup (NTLM leak).
        assert!(lexically_suspicious("//evil.example/share/a.js"));
        assert!(lexically_suspicious("\\\\evil.example\\share\\a.js"));
        assert!(lexically_suspicious("\\\\?\\C:\\proj\\a.js"));
        assert!(lexically_suspicious("\\Windows\\system.ini"));
        assert!(!lexically_suspicious("C:/proj/src/a.js"));
        assert!(!lexically_suspicious("src/../src/a.js"));
        assert!(!lexically_suspicious("src/a.js"));
    }

    /// SECURITY-100 goal 28: adversarial corpus — every bypass class must be
    /// refused at the lexical layer, on every platform.
    #[test]
    fn adversarial_corpus_refused() {
        for p in [
            // double percent-encoding (%252e → %2e → '.')
            "%252e%252e%252f.env",
            "..%252f..%252f.env",
            "%252e%252e/",
            // NUL bytes
            "a\0.js",
            ".env\0",
            // NTFS alternate data streams
            "file.txt:stream",
            ".env::$DATA",
            "dir/x.js:hidden",
            // Windows device names (special in every directory)
            "CON",
            "NUL",
            "con",
            "nul.txt",
            "PRN",
            "AUX",
            "COM1",
            "LPT9",
            "src/CON.js",
            // device/UNC paths
            "\\\\.\\pipe\\x",
            "\\\\?\\C:\\proj\\.env",
            "//evil.example/share/.env",
            "\\Windows\\system.ini",
            // trailing dots/spaces trimmed silently by Windows
            ".env.",
            ".env ",
            "src/.env./x.js",
            "a.js ",
        ] {
            assert!(lexically_suspicious(p), "{p:?} must be refused");
        }
        // Legitimate names that must keep working. A literal "%20" in a real
        // filename is refused too — the cost of the double-decode rule, and
        // consistent with the fail-closed posture.
        for p in ["src/a.js", "dir/file-v2.min.js", "one hundred.js"] {
            assert!(!lexically_suspicious(p), "{p:?} wrongly refused");
        }
    }

    #[test]
    fn resolve_rejects_secret_outside_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(".env"), "SECRET=1").unwrap();
        std::fs::write(root.join("src/a.js"), "1").unwrap();
        std::fs::write(tmp.path().join("outside.js"), "1").unwrap();

        let ok = root.join("src/a.js");
        assert!(resolve_servable(&root, "src/a.js", &ok).is_ok());
        assert_eq!(
            resolve_servable(&root, ".env", &root.join(".env")),
            Err(Denied::Forbidden)
        );
        assert_eq!(
            resolve_servable(&root, "../outside.js", &root.join("../outside.js")),
            Err(Denied::Forbidden)
        );
        assert_eq!(
            resolve_servable(&root, "src/missing.js", &root.join("src/missing.js")),
            Err(Denied::NotFound)
        );
        // symlink named like a module but pointing at a secret / outside file
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join(".env"), root.join("src/link.js")).unwrap();
            assert_eq!(
                resolve_servable(&root, "src/link.js", &root.join("src/link.js")),
                Err(Denied::Forbidden)
            );
            std::os::unix::fs::symlink(tmp.path().join("outside.js"), root.join("src/out.js"))
                .unwrap();
            assert_eq!(
                resolve_servable(&root, "src/out.js", &root.join("src/out.js")),
                Err(Denied::Forbidden)
            );
        }
    }
}

/// ROADMAP goal 95 / SECURITY-100 #95: Windows path tricks against the real
/// filesystem (runs on the `windows-latest` CI runner).
#[cfg(all(test, windows))]
mod windows_fs_tests {
    use super::*;

    fn project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.ts"), "export {};\n").unwrap();
        std::fs::write(root.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(dir.path().join("outside.ts"), "export {};\n").unwrap();
        (dir, root)
    }

    #[test]
    fn windows_path_tricks_are_refused_on_a_real_filesystem() {
        let (dir, root) = project();
        // Baseline: a normal module is servable.
        assert!(resolve_servable(&root, "/src/main.ts", &root.join("src/main.ts")).is_ok());

        // Real NTFS alternate data stream on a servable file.
        let ads = root.join("src/main.ts:hidden");
        std::fs::write(&ads, "secret stream").unwrap();
        for req in ["/src/main.ts:hidden", "/src/main.ts::$DATA", "/.env::$DATA"] {
            let cand = root.join(req.trim_start_matches('/'));
            assert!(resolve_servable(&root, req, &cand).is_err(), "{req}");
        }

        // Trailing dots/spaces: Win32 strips them, so `.env.` opens `.env`.
        for req in ["/.env.", "/.env ", "/.env. .", "/.ENV"] {
            let cand = root.join(req.trim_start_matches('/'));
            assert!(resolve_servable(&root, req, &cand).is_err(), "{req}");
        }

        // Verbatim `\\?\` path outside the root, and a DOS device path.
        let outside = dir.path().join("outside.ts");
        let verbatim = format!(r"\\?\{}", outside.display());
        assert!(resolve_servable(&root, &verbatim, Path::new(&verbatim)).is_err());
        assert!(resolve_servable(&root, "/CON", &root.join("CON")).is_err());
        assert!(resolve_servable(&root, "/aux.ts", &root.join("aux.ts")).is_err());

        // `..` and encoded backslash traversal out of the root.
        let cand = root.join(r"src\..\..\outside.ts");
        assert!(resolve_servable(&root, r"/src\..\..\outside.ts", &cand).is_err());
    }
}

#[cfg(test)]
mod lexer_props {
    use super::*;

    fn fixture() -> &'static (tempfile::TempDir, PathBuf) {
        static F: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
        F.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("proj");
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("src/a.ts"), "x").unwrap();
            std::fs::write(root.join(".env"), "SECRET=1").unwrap();
            std::fs::write(dir.path().join("outside.ts"), "x").unwrap();
            let root = root.canonicalize().unwrap();
            (dir, root)
        })
    }

    proptest::proptest! {
        /// Mirrors fuzz/fuzz_targets/fs_guard_path.rs: whatever the request
        /// path, the guard never panics, and anything it allows is a
        /// non-dot file inside the project root.
        #[test]
        fn fs_guard_only_allows_files_inside_the_root(
            req in "(/|\\\\|\\.|\\.\\.|src|a\\.ts|outside\\.ts|\\.env|%2e|%2f|%5c|\\?|:|C:|\\$DATA|~1| |\u{0}){0,12}"
        ) {
            let (_dir, root) = fixture();
            if let Some(p) = crate::fuzzing::resolve_request(root, &req) {
                proptest::prop_assert!(p.starts_with(root), "{req:?} -> {p:?}");
                let rel = p.strip_prefix(root).unwrap();
                proptest::prop_assert!(
                    !rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')),
                    "dot path served: {req:?} -> {p:?}"
                );
            }
        }
    }
}

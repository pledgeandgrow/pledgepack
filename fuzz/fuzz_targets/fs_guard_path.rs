//! ROADMAP goal 70 / SECURITY-100 #62: the dev server's request-path guard
//! (`fs_guard`). Contract: never panics, and an allowed path is always a
//! file inside the project root.
#![no_main]
use libfuzzer_sys::fuzz_target;
use std::path::PathBuf;
use std::sync::OnceLock;

fn root() -> &'static (tempfile::TempDir, PathBuf) {
    static R: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    R.get_or_init(|| {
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

fuzz_target!(|req: &str| {
    let (_dir, root) = root();
    if let Some(p) = pledgepack_dev_server::fuzzing::resolve_request(root, req) {
        assert!(p.starts_with(root), "{req:?} escaped to {p:?}");
    }
});

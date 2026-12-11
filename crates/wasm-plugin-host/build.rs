//! ROADMAP goal 6: the end-to-end tests in `tests/e2e.rs` need the guest
//! component built from `tests/test-plugin-guest/` (a separate workspace,
//! `wasm32-wasip2` / `wasm32-wasip1` targets). Building it from here would
//! nest a cargo invocation inside every `cargo test`, so instead this script
//! only *detects* the artifacts and sets cfgs:
//!
//! - `guest_wasip2` — `target/wasm32-wasip2/release/test_plugin_guest.wasm`
//! - `guest_wasip1` — `target/wasm32-wasip1/release/test_plugin_guest.wasm`
//!
//! Tests that need an artifact are `#[ignore]`d (with the build command in
//! the reason) when it is missing, so a clean checkout's `cargo test` is
//! green and reports them as ignored, never as silently passing. CI builds
//! both artifacts first (`.github/workflows/ci.yml`, job `test`), so there
//! every e2e test runs in the default `cargo test`.

use std::path::PathBuf;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(guest_wasip2)");
    println!("cargo::rustc-check-cfg=cfg(guest_wasip1)");
    let base = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("tests")
        .join("test-plugin-guest")
        .join("target");
    for (target, cfg) in [
        ("wasm32-wasip2", "guest_wasip2"),
        ("wasm32-wasip1", "guest_wasip1"),
    ] {
        let p = base
            .join(target)
            .join("release")
            .join("test_plugin_guest.wasm");
        println!("cargo::rerun-if-changed={}", p.display());
        if p.exists() {
            println!("cargo::rustc-cfg={cfg}");
        }
    }
}

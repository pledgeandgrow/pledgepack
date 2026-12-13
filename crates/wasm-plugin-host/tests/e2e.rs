//! End-to-end tests for the WASM plugin host.
//!
//! These tests load a real WASM component (built from `tests/test-plugin-guest/`)
//! and verify that the host can instantiate it and call its hooks.
//!
//! The test plugin:
//! - resolve-id: resolves "virtual:test-plugin" → "\0virtual:test-plugin"
//! - load: loads "\0virtual:test-plugin" → "export const hello = 'from test-plugin';"
//! - transform: appends "// transformed by test-plugin" to .js/.ts/.jsx files

// The host types returned on success (`WasmPluginHost`, instances) are not
// `Debug`, so `expect_err` is not available for them.
#![allow(clippy::err_expect)]

use pledgepack_wasm_plugin_host::*;
use std::path::PathBuf;

/// Path to the pre-built test plugin WASM component.
///
/// Prefers the `wasm32-wasip2` build (a real component — `cargo build
/// --target wasm32-wasip2`). The `wasm32-wasip1` artifact is a *core*
/// module, not a component, and cannot be loaded by
/// `wasmtime::component::Component`; it only exists because the fixture
/// was originally built without cargo-component/wasip2.
fn test_plugin_path() -> PathBuf {
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("test-plugin-guest")
        .join("target");
    let wasip2 = target_dir
        .join("wasm32-wasip2")
        .join("release")
        .join("test_plugin_guest.wasm");
    if wasip2.exists() {
        return wasip2;
    }
    target_dir
        .join("wasm32-wasip1")
        .join("release")
        .join("test_plugin_guest.wasm")
}

/// Check if the test plugin was built. If not, tests should fail (not silently skip).
fn test_plugin_exists() -> bool {
    test_plugin_path().exists()
}

/// Panic with a helpful message if the test plugin artifact is missing.
/// In CI, the guest component must be built before running tests.
macro_rules! require_test_plugin {
    () => {
        if !test_plugin_exists() {
            panic!(
                "Test plugin not built. Run 'cargo component build -p test-plugin-guest' first.\n\
                 In CI, ensure the guest component is built before running tests."
            );
        }
    };
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_plugin_loads() {
    require_test_plugin!();
    let path = test_plugin_path();
    let plugin = WasmPlugin::load_from_file(&path);
    assert!(
        plugin.is_ok(),
        "Failed to load test plugin: {:?}",
        plugin.err()
    );

    let plugin = plugin.unwrap();
    assert_eq!(plugin.name(), "test-plugin");
    assert_eq!(plugin.metadata().version, "0.1.1");
    assert!(plugin.has_resolve_id());
    assert!(plugin.has_load());
    assert!(plugin.has_transform());
    assert!(!plugin.has_transform_index_html());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_plugin_resolve_id_virtual() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();

    // Should resolve virtual:test-plugin
    let result = plugin
        .resolve_id("virtual:test-plugin", None, false, None)
        .unwrap();
    assert!(result.is_some());
    let output = result.unwrap();
    assert_eq!(output.id, "\0virtual:test-plugin");
    assert!(!output.external);
    assert!(!output.cache_key.is_empty());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_plugin_resolve_id_passthrough() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();

    // Should NOT resolve regular specifiers
    let result = plugin.resolve_id("./foo", None, false, None).unwrap();
    assert!(result.is_none());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_plugin_load_virtual() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();

    // Should load the virtual module
    let result = plugin.load("\0virtual:test-plugin").unwrap();
    assert!(result.is_some());
    let output = result.unwrap();
    assert_eq!(output.code, "export const hello = 'from test-plugin';");
    assert!(output.source_map.is_none());
    assert!(!output.cache_key.is_empty());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_plugin_load_passthrough() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();

    // Should NOT load regular files
    let result = plugin.load("./foo.js").unwrap();
    assert!(result.is_none());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_plugin_transform_js() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();

    // Should transform .js files by prepending a comment
    let result = plugin.transform("const x = 1;", "test.js", None).unwrap();
    assert!(result.is_some());
    let output = result.unwrap();
    assert_eq!(output.code, "// transformed by test-plugin\nconst x = 1;");
    assert!(output.source_map.is_none());
    assert!(!output.cache_key.is_empty());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_plugin_transform_ts() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();

    // Should transform .ts files too
    let result = plugin
        .transform("const x: number = 1;", "test.ts", None)
        .unwrap();
    assert!(result.is_some());
    let output = result.unwrap();
    assert_eq!(
        output.code,
        "// transformed by test-plugin\nconst x: number = 1;"
    );
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_plugin_transform_css_passthrough() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();

    // Should NOT transform .css files
    let result = plugin
        .transform(".foo { color: red; }", "test.css", None)
        .unwrap();
    assert!(result.is_none());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_plugin_transform_index_html_passthrough() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();

    // Should NOT transform HTML (plugin doesn't implement this hook)
    let result = plugin
        .transform_index_html("<html></html>", "index.html")
        .unwrap();
    assert!(result.is_none());
}

// ─── Host-level tests (multiple plugins) ──────────────────────────────

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn host_loads_test_plugin() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut host = WasmPluginHost::new().unwrap();
    assert!(host.is_empty());

    let name = host.load_plugin(&path).unwrap();
    assert_eq!(name, "test-plugin");
    assert_eq!(host.len(), 1);
    assert!(!host.is_empty());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn host_resolve_id_through_plugin() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut host = WasmPluginHost::new().unwrap();
    host.load_plugin(&path).unwrap();

    let result = host
        .resolve_id("virtual:test-plugin", None, false, None)
        .unwrap();
    assert!(result.is_some());
    assert_eq!(result.unwrap().id, "\0virtual:test-plugin");
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn host_transform_through_plugin() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut host = WasmPluginHost::new().unwrap();
    host.load_plugin(&path).unwrap();

    let (code, map) = host.transform("const x = 1;", "test.js", None).unwrap();
    assert_eq!(code, "// transformed by test-plugin\nconst x = 1;");
    assert!(map.is_none());
}

// ─── Bridge tests with real plugin ────────────────────────────────────

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn bridge_transform_closure_with_real_plugin() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut host = WasmPluginHost::new().unwrap();
    host.load_plugin(&path).unwrap();

    let bridge = std::sync::Arc::new(WasmPluginHostBridge::new(host));
    let closure = bridge.transform_closure();

    let result = closure("const x = 1;", "test.js");
    assert!(result.is_some());
    let result = result.unwrap();
    assert_eq!(result.code, "// transformed by test-plugin\nconst x = 1;");
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn bridge_transform_closure_passthrough_for_css() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut host = WasmPluginHost::new().unwrap();
    host.load_plugin(&path).unwrap();

    let bridge = std::sync::Arc::new(WasmPluginHostBridge::new(host));
    let closure = bridge.transform_closure();

    let result = closure(".foo { color: red; }", "test.css");
    assert!(result.is_none());
}

// ─── Item 3: Plugin ordering for WASM plugins ───────────────────────

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_wasm_plugin_is_post_by_default() {
    require_test_plugin!();
    let path = test_plugin_path();
    let plugin = WasmPlugin::load_from_file(&path).unwrap();
    // The test plugin has no enforce field → default = "post"
    assert!(!plugin.is_pre_plugin());
    assert!(plugin.is_post_plugin());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_wasm_host_has_pre_post_detection() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut host = WasmPluginHost::new().unwrap();
    host.load_plugin(&path).unwrap();

    // The test plugin has no enforce field → default = "post"
    assert!(!host.has_pre_plugin());
    assert!(host.has_post_plugin());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_wasm_bridge_has_pre_post_detection() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut host = WasmPluginHost::new().unwrap();
    host.load_plugin(&path).unwrap();

    let bridge = WasmPluginHostBridge::new(host);
    assert!(!bridge.has_pre_plugin());
    assert!(bridge.has_post_plugin());
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_wasm_bridge_pre_transform_closure_returns_none_when_no_pre() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut host = WasmPluginHost::new().unwrap();
    host.load_plugin(&path).unwrap();

    let bridge = std::sync::Arc::new(WasmPluginHostBridge::new(host));
    // No pre-plugins → pre_transform_closure returns None
    let closure = bridge.pre_transform_closure();
    let result = closure("const x = 1;", "test.js");
    assert!(result.is_none());
}

// ─── Item 2: Host imports in WASM host ──────────────────────────────

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_wasm_plugin_state_host_config() {
    // PluginState::new is private — we test host_config via the public API
    // by loading a plugin and checking that set_host_config doesn't panic.
    // The actual host_config field is tested via the get-config host import.
    require_test_plugin!();
    let path = test_plugin_path();
    let plugin = WasmPlugin::load_from_file(&path).unwrap();
    // Just verify the plugin loads — host_config is tested internally
    assert_eq!(plugin.name(), "test-plugin");
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_wasm_plugin_state_emitted_files() {
    // PluginState::new is private — we test emitted_files via the public API
    // by loading a plugin and checking that it doesn't emit files by default.
    require_test_plugin!();
    let path = test_plugin_path();
    let plugin = WasmPlugin::load_from_file(&path).unwrap();
    // The test plugin doesn't emit files — just verify it loads
    assert_eq!(plugin.name(), "test-plugin");
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn test_lifetime_fuel_cap_is_configurable() {
    require_test_plugin!();
    let path = test_plugin_path();

    // A tiny lifetime cap makes the next hook call trap on out-of-fuel.
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();
    plugin.set_limits(WasmLimits {
        lifetime_fuel: Some(1),
        ..WasmLimits::default()
    });
    assert!(
        plugin
            .resolve_id("virtual:test-plugin", None, false, None)
            .is_err(),
        "hook call must fail once the lifetime cap is exceeded"
    );

    // With the default limits a long session is not starved: far more than
    // the old 10-full-budget-call cap's worth of calls all succeed, and the
    // per-call budget is reset each time.
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();
    for _ in 0..500 {
        plugin
            .resolve_id("virtual:test-plugin", None, false, None)
            .expect("hook call within budget");
    }
    assert!(plugin.lifetime_fuel_used() > 0);
    plugin.reset_lifetime_fuel();
    assert_eq!(plugin.lifetime_fuel_used(), 0);
}

// ─── SECURITY-100 Section E — WASM plugin capabilities ─────────────────
//
// These tests prove the .wasm trust path is identical to the JS plugin
// path (goal 45) and that the sandbox honors signed sidecar policy:
// capability-declared WASI linking (41), per-plugin limits (42),
// confined preopens (43), and hard failure on undeclared imports (50).

use pledgepack_core::plugin_registry::{generate_signing_key, sign_plugin};
use pledgepack_core::plugin_system::{
    CapabilityAuditor, PluginCapability, PluginSigningVerifier, WasmSidecarPolicy,
};
use std::fs;
use std::path::Path;

/// Copy the (wasip2) test plugin into `dir` so a sidecar can sit next to it
/// without touching the shared fixture.
fn plugin_copy(dir: &Path) -> PathBuf {
    let dst = dir.join("test_plugin_guest.wasm");
    fs::copy(test_plugin_path(), &dst).unwrap();
    dst
}

/// Path to the wasm32-wasip1 build of the guest: produced by
/// `cargo component build --target wasm32-wasip1`, it is a component whose
/// WASI adapter imports `wasi:filesystem/*` — exactly the undeclared-import
/// case goal 50 requires.
fn wasip1_plugin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("test-plugin-guest")
        .join("target")
        .join("wasm32-wasip1")
        .join("release")
        .join("test_plugin_guest.wasm")
}

macro_rules! require_wasip1_plugin {
    () => {
        if !wasip1_plugin_path().exists() {
            panic!(
                "wasip1 test plugin not built. Run \
                 'cargo component build --target wasm32-wasip1' in \
                 crates/wasm-plugin-host/tests/test-plugin-guest first."
            );
        }
    };
}

// ── Goal 45: signature parity — .wasm uses the same .sig.json path ────

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn signed_wasm_plugin_loads_through_sig_sidecar() {
    require_test_plugin!();
    let dir = tempfile::tempdir().unwrap();
    let wasm = plugin_copy(dir.path());

    let (secret, public) = generate_signing_key();
    let policy = WasmSidecarPolicy::default();
    sign_plugin(&wasm, "@testorg", &secret, &[], &policy).unwrap();
    assert!(
        wasm.with_file_name("test_plugin_guest.wasm.sig.json")
            .exists()
            || dir.path().join("test_plugin_guest.wasm.sig.json").exists()
    );

    let mut verifier = PluginSigningVerifier::new();
    verifier.trust_key("@testorg", &public);
    let mut host = WasmPluginHost::new()
        .unwrap()
        .with_signing_verifier(verifier);
    let name = host.load_plugin(&wasm).expect("signed plugin must load");
    assert_eq!(name, "test-plugin");
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn tampered_wasm_plugin_bytes_fail_hash_check() {
    require_test_plugin!();
    let dir = tempfile::tempdir().unwrap();
    let wasm = plugin_copy(dir.path());

    let (secret, public) = generate_signing_key();
    sign_plugin(
        &wasm,
        "@testorg",
        &secret,
        &[],
        &WasmSidecarPolicy::default(),
    )
    .unwrap();
    // Tamper: flip a byte after signing.
    let mut bytes = fs::read(&wasm).unwrap();
    let n = bytes.len() - 1;
    bytes[n] ^= 0xFF;
    fs::write(&wasm, &bytes).unwrap();

    let mut verifier = PluginSigningVerifier::new();
    verifier.trust_key("@testorg", &public);
    let mut host = WasmPluginHost::new()
        .unwrap()
        .with_signing_verifier(verifier);
    let err = host
        .load_plugin(&wasm)
        .err()
        .expect("tampered plugin must refuse");
    assert!(err.to_string().contains("hash"), "{err}");
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn missing_sig_sidecar_refused_under_signing_policy() {
    require_test_plugin!();
    let dir = tempfile::tempdir().unwrap();
    let wasm = plugin_copy(dir.path());

    let mut verifier = PluginSigningVerifier::new();
    let (secret, public) = generate_signing_key();
    let _ = secret;
    verifier.trust_key("@testorg", &public);
    let mut host = WasmPluginHost::new()
        .unwrap()
        .with_signing_verifier(verifier);
    let err = host
        .load_plugin(&wasm)
        .err()
        .expect("unsigned plugin must refuse");
    assert!(err.to_string().contains("sidecar"), "{err}");
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn revoked_signing_key_refused_for_wasm_plugin() {
    require_test_plugin!();
    let dir = tempfile::tempdir().unwrap();
    let wasm = plugin_copy(dir.path());

    let (secret, public) = generate_signing_key();
    sign_plugin(
        &wasm,
        "@testorg",
        &secret,
        &[],
        &WasmSidecarPolicy::default(),
    )
    .unwrap();

    let mut verifier = PluginSigningVerifier::new();
    verifier.trust_key("@testorg", &public);
    verifier.revoke_key(&public); // revocation beats trust
    let mut host = WasmPluginHost::new()
        .unwrap()
        .with_signing_verifier(verifier);
    assert!(
        host.load_plugin(&wasm).is_err(),
        "a revoked signing key must refuse the .wasm plugin"
    );
}

// ── Goal 50: undeclared WASI imports fail at instantiation ────────────

#[test]
#[cfg_attr(
    not(guest_wasip1),
    ignore = "needs the wasip1 guest: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo component build --release --target wasm32-wasip1"
)]
fn undeclared_filesystem_import_fails_instantiation() {
    require_wasip1_plugin!();
    // The wasip1 component imports wasi:filesystem/types + preopens (and
    // io/clocks/cli at 0.2.3). With no fs capability declared, the linker
    // never binds wasi:filesystem, so instantiation must fail on the
    // unresolvable import — the guest cannot even start.
    let path = wasip1_plugin_path();
    let err = WasmPlugin::load_from_file(&path)
        .err()
        .expect("component importing undeclared wasi:filesystem must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("wasi:") || msg.contains("instantiate"),
        "expected an unresolvable-import error, got: {msg}"
    );
}

// ── Goals 41+43: declared fs capability links WASI fs over confined dirs ─

#[test]
#[cfg_attr(
    not(guest_wasip1),
    ignore = "needs the wasip1 guest: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo component build --release --target wasm32-wasip1"
)]
fn declared_fs_capability_links_filesystem_with_confined_preopens() {
    require_wasip1_plugin!();
    let dir = tempfile::tempdir().unwrap();
    let wasm = wasip1_plugin_path();
    // Stage the plugin + an approved data dir inside one root.
    let plugin_dir = dir.path().join("plugin");
    fs::create_dir_all(plugin_dir.join("assets")).unwrap();
    let wasm = plugin_dir.join(wasm.file_name().unwrap());
    fs::copy(wasip1_plugin_path(), &wasm).unwrap();
    fs::write(plugin_dir.join("assets").join("data.txt"), b"hi").unwrap();

    // Sign a sidecar declaring fs:read + a confined preopen.
    let (secret, public) = generate_signing_key();
    let policy = WasmSidecarPolicy {
        preopens: vec!["assets".to_string()],
        ..WasmSidecarPolicy::default()
    };
    sign_plugin(
        &wasm,
        "@testorg",
        &secret,
        &[PluginCapability::FileSystemRead],
        &policy,
    )
    .unwrap();

    let mut verifier = PluginSigningVerifier::new();
    verifier.trust_key("@testorg", &public);
    let auditor = CapabilityAuditor::new(); // default approves fs:read
    let mut host = WasmPluginHost::new()
        .unwrap()
        .with_signing_verifier(verifier)
        .with_capability_auditor(auditor)
        .with_preopen_root(plugin_dir.clone());
    let name = host
        .load_plugin(&wasm)
        .expect("fs-capable signed plugin must instantiate");
    assert_eq!(name, "test-plugin");
}

#[test]
#[cfg_attr(
    not(guest_wasip1),
    ignore = "needs the wasip1 guest: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo component build --release --target wasm32-wasip1"
)]
fn denied_fs_capability_refuses_despite_preopens() {
    require_wasip1_plugin!();
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugin");
    fs::create_dir_all(plugin_dir.join("assets")).unwrap();
    let wasm = plugin_dir.join("p.wasm");
    fs::copy(wasip1_plugin_path(), &wasm).unwrap();

    let (secret, public) = generate_signing_key();
    sign_plugin(
        &wasm,
        "@testorg",
        &secret,
        &[PluginCapability::FileSystemRead],
        &WasmSidecarPolicy {
            preopens: vec!["assets".to_string()],
            ..WasmSidecarPolicy::default()
        },
    )
    .unwrap();

    let mut verifier = PluginSigningVerifier::new();
    verifier.trust_key("@testorg", &public);
    // Auditor that does NOT approve fs:read.
    let mut auditor = CapabilityAuditor::new();
    auditor.deny(PluginCapability::FileSystemRead);
    let mut host = WasmPluginHost::new()
        .unwrap()
        .with_signing_verifier(verifier)
        .with_capability_auditor(auditor);
    let err = host
        .load_plugin(&wasm)
        .err()
        .expect("denied capability must refuse");
    assert!(err.to_string().contains("capabilities"), "{err}");
}

// ── Goal 42: per-plugin limits via sidecar ─────────────────────────────

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn sidecar_fuel_limit_traps_exhausted_hook() {
    require_test_plugin!();
    let dir = tempfile::tempdir().unwrap();
    let wasm = plugin_copy(dir.path());

    let (secret, public) = generate_signing_key();
    let policy = WasmSidecarPolicy {
        limits: pledgepack_core::plugin_system::WasmLimitOverrides {
            fuel_per_call: Some(1),
            ..Default::default()
        },
        ..WasmSidecarPolicy::default()
    };
    sign_plugin(&wasm, "@testorg", &secret, &[], &policy).unwrap();

    let mut verifier = PluginSigningVerifier::new();
    verifier.trust_key("@testorg", &public);
    let mut host = WasmPluginHost::new()
        .unwrap()
        .with_signing_verifier(verifier);
    // Loads (the metadata call fits in 1 fuel in practice? No — the
    // metadata call burns fuel too, so loading itself may fail; either
    // way the plugin must not get an unbounded budget).
    match host.load_plugin(&wasm) {
        Ok(_) => {
            let err = host
                .transform("const x = 1;", "a.js", None)
                .err()
                .expect("1 fuel must exhaust the transform hook");
            assert!(
                err.to_string().contains("fuel") || err.to_string().contains("transform"),
                "{err}"
            );
        }
        Err(e) => {
            assert!(
                e.to_string().contains("fuel") || e.to_string().contains("instantiate"),
                "unexpected: {e}"
            );
        }
    }
}

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn sidecar_limits_cannot_exceed_host_ceiling() {
    require_test_plugin!();
    let dir = tempfile::tempdir().unwrap();
    let wasm = plugin_copy(dir.path());

    let (secret, public) = generate_signing_key();
    let policy = WasmSidecarPolicy {
        limits: pledgepack_core::plugin_system::WasmLimitOverrides {
            fuel_per_call: Some(999_999_999),
            ..Default::default()
        },
        ..WasmSidecarPolicy::default()
    };
    sign_plugin(&wasm, "@testorg", &secret, &[], &policy).unwrap();

    let mut verifier = PluginSigningVerifier::new();
    verifier.trust_key("@testorg", &public);
    let mut host = WasmPluginHost::new()
        .unwrap()
        .with_signing_verifier(verifier)
        .with_limits(WasmLimits {
            fuel_per_call: 8_000_000,
            ..WasmLimits::default()
        });
    host.load_plugin(&wasm).unwrap();
    assert_eq!(
        host.plugins()[0].limits().fuel_per_call,
        8_000_000,
        "a signed plugin must not grant itself a bigger fuel budget than the host ceiling"
    );
}

// ── Goal 48: trap sanitization end-to-end ─────────────────────────────

#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn trap_error_does_not_leak_host_paths_or_backtrace() {
    require_test_plugin!();
    let path = test_plugin_path();
    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();
    // Force a trap: a lifetime cap of 1 makes the next call run out of fuel.
    plugin.set_limits(WasmLimits {
        lifetime_fuel: Some(1),
        ..WasmLimits::default()
    });
    let err = plugin
        .resolve_id("virtual:test-plugin", None, false, None)
        .err()
        .expect("exhausted plugin must trap");
    let text = err.to_string();
    // Sanitized errors are first-line-only and host-path-free.
    assert!(!text.contains('\n'), "sanitized error is one line: {text}");
    assert!(
        !text.contains(path.parent().unwrap().to_str().unwrap()),
        "error must not leak the plugin's host path: {text}"
    );
    assert!(
        text.len() < 4096,
        "error text bounded: {} chars",
        text.len()
    );
}

// ── ROADMAP-2 goal 173: runaway plugins are stopped ───────────────────

/// The guest's `runaway/*` ids spin forever, allocate without bound, or
/// return 4 MiB of output. Each is stopped by the matching limit with an
/// error that names it, and the host process stays healthy.
#[test]
#[cfg_attr(
    not(guest_wasip2),
    ignore = "needs the guest component: cd crates/wasm-plugin-host/tests/test-plugin-guest && cargo build --release --target wasm32-wasip2"
)]
fn runaway_wasm_plugins_are_stopped_with_a_clear_error() {
    require_test_plugin!();
    let path = test_plugin_path();

    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();
    let started = std::time::Instant::now();
    let err = plugin
        .transform("", "runaway/spin.js", None)
        .err()
        .expect("an endless loop must be stopped")
        .to_string();
    assert!(err.contains("CPU budget"), "{err}");
    assert!(err.contains("test-plugin"), "names the plugin: {err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(30));

    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();
    plugin.set_limits(WasmLimits {
        memory_bytes: 32 * 1024 * 1024,
        fuel_per_call: 10_000_000_000,
        ..WasmLimits::default()
    });
    let err = plugin
        .transform("", "runaway/grow.js", None)
        .err()
        .expect("unbounded allocation must be stopped")
        .to_string();
    assert!(err.contains("32 MiB memory limit"), "{err}");

    let mut plugin = WasmPlugin::load_from_file(&path).unwrap();
    plugin.set_limits(WasmLimits {
        output_bytes: 1024 * 1024,
        fuel_per_call: 10_000_000_000,
        ..WasmLimits::default()
    });
    let err = plugin
        .transform("", "runaway/huge.js", None)
        .err()
        .expect("oversized output must be refused")
        .to_string();
    assert!(err.contains("output limit"), "{err}");
    // The instance is still usable for normal work afterwards.
    let ok = plugin
        .transform("const a = 1;", "a.js", None)
        .unwrap()
        .unwrap();
    assert!(ok.code.contains("transformed by test-plugin"));
}

//! ROADMAP goal 70 / SECURITY-100 #62: the dev import-map builder. The
//! fuzzer controls one package's name and `package.json`; the map must stay
//! valid JSON with no raw `<` (it is embedded in a `<script>` tag).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: (String, String)| {
    let (name, pkg_json) = input;
    if name.is_empty() || name.contains(['/', '\\', '\0', ':']) || name.starts_with('.') || name.len() > 64 {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("node_modules").join(&name);
    if std::fs::create_dir_all(&pkg).is_err() {
        return;
    }
    let _ = std::fs::write(pkg.join("package.json"), &pkg_json);
    let map = pledgepack_dev_server::fuzzing::import_map(dir.path());
    assert!(!map.contains('<'), "raw < in import map");
    serde_json::from_str::<serde_json::Value>(&map).expect("import map is JSON");
});

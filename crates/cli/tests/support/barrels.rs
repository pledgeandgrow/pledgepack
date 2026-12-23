/// A directory link, as pnpm makes them: a junction on Windows (no
/// privilege needed), a symlink elsewhere.
fn link_dir(target: &Path, link: &Path) {
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    #[cfg(windows)]
    {
        let s = |p: &Path| {
            // `cmd` reads `/x` as a switch: backslashes only.
            let s = p.to_string_lossy().replace('/', "\\");
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
        };
        let o = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(s(link))
            .arg(s(target))
            .output()
            .unwrap();
        assert!(o.status.success(), "mklink /J: {o:?}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

/// What [`barrels`] says when nothing is missing.
const BARRELS: &str = "BARRELS named star nested ns dflt dfltonly ui cfg";

/// Files that pass on the exports of others, reached by names that only the
/// config, `tsconfig.json` or a link in `node_modules` explain. Returns the
/// code that reads something of each into `said`. The caller
/// writes the config, with the alias `"@": "./barrels"`.
fn barrels(dir: &Path) -> &'static str {
    let from_a = "export { A } from './A';\nexport { Unused } from './Unused';\n";
    let files = [
        ("barrels/named/index.ts", from_a),
        ("barrels/star/index.ts", "export * from './A';\n"),
        ("barrels/nested/index.ts", "export { A } from './in';\n"),
        ("barrels/nested/in/index.ts", from_a),
        ("barrels/ns/index.ts", from_a),
        ("barrels/dflt/index.ts", "export { default as A } from './A';\n"),
        ("barrels/dfltonly/index.ts", "export { default } from './A';\n"),
        ("barrels/cfg/index.ts", from_a),
        ("ui/index.ts", from_a),
        (
            "ui/package.json",
            r#"{"name":"ui","version":"1.0.0","type":"module","main":"index.ts"}"#,
        ),
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"baseUrl":".","paths":{"$b/*":["./barrels/*"]}}}"#,
        ),
    ];
    let put = |file: &str, body: &str| {
        let file = dir.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    };
    for (file, body) in files {
        put(file, body);
    }
    for at in [
        "barrels/named",
        "barrels/star",
        "barrels/nested/in",
        "barrels/ns",
        "barrels/cfg",
        "ui",
    ] {
        let name = match at {
            "barrels/nested/in" => "nested",
            at => at.trim_start_matches("barrels/"),
        };
        put(
            &format!("{at}/A.ts"),
            &format!("export class A {{ n() {{ return '{name}'; }} }}\n"),
        );
        put(&format!("{at}/Unused.ts"), "export const Unused = 1;\n");
    }
    for name in ["dflt", "dfltonly"] {
        put(
            &format!("barrels/{name}/A.ts"),
            &format!("export default class {{ n() {{ return '{name}'; }} }}\n"),
        );
    }
    link_dir(&dir.join("ui"), &dir.join("node_modules/ui"));
    "import { A as A1 } from '@/named';\nimport { A as A2 } from '@/star';\nimport { A as A3 } from '@/nested';\nimport * as ns from '@/ns';\nimport { A as A5 } from '@/dflt';\nimport A6 from '@/dfltonly';\nimport { A as A7 } from 'ui';\nimport { A as A8 } from '$b/cfg';\nconst said = 'BARRELS ' + [A1, A2, A3, ns.A, A5, A6, A7, A8].map((C) => new C().n()).join(' ');\n"
}

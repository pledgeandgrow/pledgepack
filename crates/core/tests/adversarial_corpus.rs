//! ROADMAP goal 94 / SECURITY-100 #94: the committed adversarial corpus
//! (`tests/fixtures/adversarial/names.txt`) runs through every escaping
//! surface that embeds names in generated code.

use oxc::allocator::Allocator;
use oxc::ast::ast::{Expression, Statement};
use oxc::parser::Parser;
use oxc::span::SourceType;

fn corpus() -> Vec<String> {
    include_str!("../../../tests/fixtures/adversarial/names.txt")
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with("# "))
        .map(|l| {
            l.replace("\\n", "\n")
                .replace("\\r", "\r")
                .replace("\\t", "\t")
                .replace("\\u2028", "\u{2028}")
                .replace("\\0", "\0")
        })
        .collect()
}

/// Parse `x = <lit>;` and return the string literal's value.
fn literal_value(lit: &str) -> String {
    let src = format!("x = {lit};");
    let alloc = Allocator::default();
    let ret = Parser::new(&alloc, &src, SourceType::mjs()).parse();
    assert!(ret.diagnostics.is_empty(), "{lit}: {:?}", ret.diagnostics);
    assert_eq!(ret.program.body.len(), 1, "{lit} split into statements");
    let Statement::ExpressionStatement(s) = &ret.program.body[0] else {
        panic!("{lit}: not an expression");
    };
    let Expression::AssignmentExpression(a) = &s.expression else {
        panic!("{lit}: not an assignment");
    };
    let Expression::StringLiteral(v) = &a.right else {
        panic!("{lit}: not a single string literal");
    };
    v.value.to_string()
}

#[test]
fn js_str_round_trips_every_hostile_name() {
    for name in corpus() {
        let lit = pledgepack_core::bundle::js_str_pub(&name);
        assert_eq!(literal_value(&lit), name, "value changed");
        let lower = lit.to_ascii_lowercase();
        assert!(
            !lower.contains("</script") && !lower.contains("<!--"),
            "{lit}"
        );
        assert!(!lit.contains('\n') && !lit.contains('\r'), "{lit}");
    }
}

#[test]
fn router_codegen_parses_with_hostile_route_files() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("page.tsx"), "export default () => null;\n").unwrap();
    let mut created = 0;
    for name in corpus() {
        // Only names this filesystem accepts as one directory component.
        if name.contains(['/', '\\', '\0']) || name.starts_with("..") {
            continue;
        }
        // Dynamic segments with non-identifier names are refused by the
        // scanner (`hostile_route_param_names_are_refused`).
        if name.starts_with('[') && !matches!(name.as_str(), "[...slug]" | "[[...optional]]") {
            continue;
        }
        let d = app.join(&name);
        if std::fs::create_dir_all(&d).is_ok()
            && std::fs::write(d.join("page.tsx"), "export default () => null;\n").is_ok()
        {
            created += 1;
        }
    }
    assert!(created >= 5, "too few hostile dirs created ({created})");
    let table = pledgepack_core::router::scan_app_dir(dir.path(), "app").unwrap();
    for code in [
        table.generate_router_module(),
        table.generate_router_module_build("./"),
    ] {
        let alloc = Allocator::default();
        let ret = Parser::new(&alloc, &code, SourceType::mjs()).parse();
        assert!(
            ret.diagnostics.is_empty(),
            "router code does not parse: {:?}\n{code}",
            ret.diagnostics
        );
        let lower = code.to_ascii_lowercase();
        assert!(!lower.contains("</script"), "raw </script in router code");
        // SECURITY-100 #79 / ROADMAP goal 78: route params never reach an
        // HTML sink in generated client code.
        for sink in [
            "innerhtml",
            "outerhtml",
            "insertadjacenthtml",
            "document.write",
        ] {
            assert!(!lower.contains(sink), "router code uses {sink}");
        }
    }
}

proptest::proptest! {
    /// ROADMAP goal 69 / SECURITY-100 #61: for arbitrary strings, `js_str`
    /// yields exactly one string literal with the same value and no
    /// `</script`, `<!--` or raw line break.
    #[test]
    fn js_str_never_breaks_out_of_a_literal(name in "\\PC{0,40}|[<>/\"'`\\\\\n\r\u{2028}!-]{0,20}") {
        let lit = pledgepack_core::bundle::js_str_pub(&name);
        proptest::prop_assert_eq!(literal_value(&lit), name);
        let lower = lit.to_ascii_lowercase();
        proptest::prop_assert!(!lower.contains("</script") && !lower.contains("<!--"));
        proptest::prop_assert!(!lit.contains('\n') && !lit.contains('\r'));
    }
}

/// ROADMAP goal 36: the `__pp` runtime never writes to an HTML/script sink
/// (chunks load through `import()`, which Trusted Types does not gate).
#[test]
fn runtime_prelude_uses_no_dom_sinks() {
    let rt = pledgepack_core::bundle::RUNTIME_PRELUDE.to_ascii_lowercase();
    for sink in [
        "innerhtml",
        "outerhtml",
        "insertadjacenthtml",
        "document.write",
        "createelement",
        ".src=",
        "eval(",
        "new function",
    ] {
        assert!(!rt.contains(sink), "runtime uses {sink}");
    }
}

/// ROADMAP goal 24: Vue/Svelte/Astro sources are rejected, not half-compiled.
#[test]
fn sfc_sources_are_rejected_as_unsupported() {
    use pledgepack_core::module::ModuleKind;
    let config = pledgepack_core::config::PledgeConfig::default();
    for (kind, file) in [
        (ModuleKind::Vue, "App.vue"),
        (ModuleKind::Svelte, "App.svelte"),
        (ModuleKind::Astro, "index.astro"),
    ] {
        let Err(err) =
            pledgepack_core::transform::transform("<template/>", kind, file, false, &config)
        else {
            panic!("{file} must be rejected");
        };
        assert!(err.to_string().contains("not supported"), "{err}");
    }
}

/// ROADMAP goal 71 / SECURITY-100 #63: pathological dynamic segments are
/// refused when the app directory is scanned, and the generated matcher
/// builds no regular expression from route names.
#[test]
fn hostile_route_param_names_are_refused() {
    let cases: &[(&[&str], &str)] = &[
        // No `/` in the name: it would split it into nested directories.
        (&["[a\";evil()]"], "must be an identifier"),
        (&["[a-b]"], "must be an identifier"),
        (&["[__proto__]"], "prototype key"),
        (&["[id]", "[id]"], "appears twice"),
        (&["[...rest]", "tail"], "must be the last segment"),
        (&["[...a]", "[...b]"], "must be the last segment"),
    ];
    for (dirs, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut d = dir.path().join("app");
        for part in *dirs {
            d = d.join(part);
        }
        if std::fs::create_dir_all(&d).is_err() {
            continue; // not a legal name on this filesystem
        }
        std::fs::write(d.join("page.tsx"), "export default () => null;\n").unwrap();
        let err = pledgepack_core::router::scan_app_dir(dir.path(), "app")
            .err()
            .unwrap_or_else(|| panic!("{dirs:?} was accepted"))
            .to_string();
        assert!(err.contains(expected), "{dirs:?}: {err}");
    }
    // Valid dynamic routes still scan, and the matcher has no RegExp.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().join("app/blog/[slug]/[...rest]");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("page.tsx"), "export default () => null;\n").unwrap();
    let table = pledgepack_core::router::scan_app_dir(dir.path(), "app").unwrap();
    let code = table.generate_router_module();
    assert!(code.contains("/blog/:slug/*rest"), "{code}");
    assert!(!code.contains("RegExp"), "{code}");
}

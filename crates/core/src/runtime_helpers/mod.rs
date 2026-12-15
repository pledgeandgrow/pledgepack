//! Helper functions the JS transform's syntax lowering calls (ROADMAP-2
//! goal 128).
//!
//! When `build.target` (or the project's browserslist) is older than the
//! syntax a module uses, the oxc transformer rewrites that syntax into
//! calls to small helper functions — `defineProperty` for class fields,
//! `asyncToGenerator` for `async` functions, `objectSpread2` for `{...o}`
//! and so on — imported from `@oxc-project/runtime/helpers/<name>`.
//! Projects do not install that package, so the bundle supplies the
//! helpers itself: the emitter registers every helper a chunk references
//! (and the helpers those depend on) as modules under the same specifier.
//!
//! Sources: `babel/` is a verbatim copy of the CommonJS helpers from
//! `@babel/runtime` 7.29.7 (MIT; licence in `babel/LICENSE`), whose names
//! and calling conventions oxc's helpers follow. `ts/` holds the three
//! TypeScript legacy-decorator helpers Babel does not have.

use std::collections::BTreeSet;

/// The specifier prefix the transformer imports helpers from.
pub const PREFIX: &str = "@oxc-project/runtime/helpers/";

macro_rules! helpers {
    ($dir:literal: $($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!($dir, "/", $name, ".js")))),*]
    };
}

const BABEL: &[(&str, &str)] = helpers!("babel":
    "OverloadYield",
    "assertClassBrand",
    "asyncGeneratorDelegate",
    "asyncIterator",
    "asyncToGenerator",
    "awaitAsyncGenerator",
    "checkInRHS",
    "checkPrivateRedeclaration",
    "classPrivateFieldGet2",
    "classPrivateFieldInitSpec",
    "classPrivateFieldLooseBase",
    "classPrivateFieldLooseKey",
    "classPrivateFieldSet2",
    "classPrivateMethodInitSpec",
    "defineProperty",
    "extends",
    "get",
    "getPrototypeOf",
    "objectDestructuringEmpty",
    "objectSpread2",
    "objectWithoutProperties",
    "objectWithoutPropertiesLoose",
    "readOnlyError",
    "set",
    "superPropBase",
    "superPropGet",
    "superPropSet",
    "taggedTemplateLiteral",
    "toPrimitive",
    "toPropertyKey",
    "toSetter",
    "typeof",
    "usingCtx",
    "wrapAsyncGenerator",
    "writeOnlyError",
);

const TS: &[(&str, &str)] = helpers!("ts": "decorate", "decorateParam", "decorateMetadata");

/// The helper name in a transformer import, e.g. `defineProperty` for
/// `@oxc-project/runtime/helpers/defineProperty` (a `.js` suffix is
/// accepted). `None` for any other specifier or an unknown helper.
pub fn helper_name(spec: &str) -> Option<&str> {
    let name = spec.strip_prefix(PREFIX)?;
    let name = name.strip_suffix(".js").unwrap_or(name);
    source(name).map(|_| name)
}

/// The embedded source of helper `name`.
fn source(name: &str) -> Option<&'static str> {
    TS.iter()
        .chain(BABEL.iter())
        .find(|(n, _)| *n == name)
        .map(|(_, s)| *s)
}

/// The helpers `src` requires (`require("./name.js")`).
fn deps(src: &str) -> impl Iterator<Item = &str> {
    src.split("require(\"./")
        .skip(1)
        .filter_map(|rest| rest.split_once(".js\")").map(|(n, _)| n))
}

/// `names` plus every helper they depend on, transitively.
pub fn closure<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'static str> {
    let mut out: BTreeSet<&'static str> = BTreeSet::new();
    let mut todo: Vec<String> = names.into_iter().map(str::to_string).collect();
    while let Some(n) = todo.pop() {
        let Some((name, src)) = TS.iter().chain(BABEL.iter()).find(|(k, _)| *k == n) else {
            continue;
        };
        if out.insert(name) {
            todo.extend(deps(src).map(str::to_string));
        }
    }
    out
}

/// The module key a helper is registered under.
pub fn module_key(name: &str) -> String {
    format!("{PREFIX}{name}")
}

/// Helper `name` as a CommonJS module body for `__pp.def`: its relative
/// `require("./x.js")` calls point at the other helpers' module keys.
pub fn module_body(name: &str) -> Option<String> {
    let src = source(name)?;
    Some(
        src.replace("require(\"./", &format!("require(\"{PREFIX}"))
            .replace(".js\")", "\")"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every helper the transformer can emit is embedded (oxc 0.141's
    /// `Helper` enum), and every helper's own dependencies are too.
    #[test]
    fn every_transformer_helper_and_its_dependencies_is_embedded() {
        const OXC_HELPERS: &[&str] = &[
            "awaitAsyncGenerator",
            "asyncGeneratorDelegate",
            "asyncIterator",
            "asyncToGenerator",
            "objectSpread2",
            "wrapAsyncGenerator",
            "extends",
            "objectDestructuringEmpty",
            "objectWithoutProperties",
            "toPropertyKey",
            "defineProperty",
            "classPrivateFieldInitSpec",
            "classPrivateMethodInitSpec",
            "classPrivateFieldGet2",
            "classPrivateFieldSet2",
            "assertClassBrand",
            "toSetter",
            "classPrivateFieldLooseKey",
            "classPrivateFieldLooseBase",
            "superPropGet",
            "superPropSet",
            "readOnlyError",
            "writeOnlyError",
            "checkInRHS",
            "decorate",
            "decorateParam",
            "decorateMetadata",
            "usingCtx",
            "taggedTemplateLiteral",
        ];
        for h in OXC_HELPERS {
            assert_eq!(
                helper_name(&module_key(h)),
                Some(*h),
                "helper {h} is not embedded"
            );
        }
        for (name, src) in TS.iter().chain(BABEL.iter()) {
            for d in deps(src) {
                assert!(
                    source(d).is_some(),
                    "{name} requires {d}, which is not embedded"
                );
            }
        }
    }

    #[test]
    fn closure_follows_dependencies_and_bodies_require_module_keys() {
        let c = closure(["defineProperty"]);
        assert!(c.contains("toPropertyKey") && c.contains("toPrimitive") && c.contains("typeof"));
        let body = module_body("defineProperty").unwrap();
        assert!(body.contains("require(\"@oxc-project/runtime/helpers/toPropertyKey\")"));
        assert!(!body.contains("require(\"./"));
        assert_eq!(helper_name("@oxc-project/runtime/helpers/nope"), None);
        assert_eq!(helper_name("lodash"), None);
    }
}

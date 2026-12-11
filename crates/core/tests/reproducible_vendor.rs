//! Regressions for real-app reproducibility and vendor size (ROADMAP goals
//! 38/64, CONTRACT §7): prebuilt CommonJS packages (React's
//! `cjs/*.production.js`) must be mangled in production, and ES module
//! exports must survive mangling.

use pledgepack_core::config::{BuildMode, Framework, PledgeConfig};
use pledgepack_core::module::ModuleKind;
use pledgepack_core::transform;

fn prod_config() -> PledgeConfig {
    PledgeConfig {
        framework: Framework::Pledge,
        mode: BuildMode::Production,
        ..Default::default()
    }
}

#[test]
fn production_mangles_top_level_names_of_commonjs_files() {
    let src = r#""use strict";
var REACT_ELEMENT_TYPE_LONG_NAME = Symbol.for("react.element");
function createElementWithAVeryLongName(type) {
  return { $$typeof: REACT_ELEMENT_TYPE_LONG_NAME, type: type };
}
exports.createElement = createElementWithAVeryLongName;
"#;
    let out = transform::transform(
        src,
        ModuleKind::JavaScript,
        "node_modules/react/cjs/react.production.js",
        true,
        &prod_config(),
    )
    .expect("transform");
    assert!(
        !out.code.contains("REACT_ELEMENT_TYPE_LONG_NAME")
            && !out.code.contains("createElementWithAVeryLongName"),
        "top-level names were not mangled:\n{}",
        out.code
    );
    assert!(out.code.contains("exports.createElement"), "{}", out.code);
}

#[test]
fn production_mangling_keeps_es_module_export_names() {
    let src = "export function formatPriceForDisplay(n) { return n.toFixed(2); }\n\
               const internalHelperWithLongName = 1;\n\
               export const TAX_RATE = internalHelperWithLongName;\n";
    let out = transform::transform(
        src,
        ModuleKind::JavaScript,
        "app/lib/price.js",
        true,
        &prod_config(),
    )
    .expect("transform");
    assert!(out.code.contains("formatPriceForDisplay"), "{}", out.code);
    assert!(out.code.contains("TAX_RATE"), "{}", out.code);
}

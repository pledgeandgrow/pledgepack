//! Scope-hoisted ESM output (ROADMAP goal 61).
//!
//! Instead of `__pp.def`-wrapped module records (webpack-style registry),
//! chunks are emitted as plain ES modules with `import`/`export` statements.
//! The full `__pp` runtime prelude (~700 bytes) is replaced by a minimal
//! per-chunk registry (~120 bytes) providing just `def` and `req`.
//! Local identifier prefixing (to avoid cross-module collisions) can be
//! layered on top later; this first cut removes the runtime and wrapper
//! overhead, which is the bulk of the size win.

/// One module prepared for scope-hoisted emission.
#[derive(Debug, Clone)]
pub struct HoistedModule {
    /// The module's runtime key (e.g. `app/orders/page.ts`).
    pub key: String,
    /// Module index within the chunk.
    pub index: usize,
    /// Scope-hoisted source code (ESM).
    pub code: String,
    /// Names this module exports (for cross-chunk import resolution).
    pub exports: Vec<String>,
    /// Whether the module has a default export.
    pub has_default: bool,
}

/// Scope-hoist a chunk's modules into a single ESM chunk body.
///
/// Modules are concatenated with per-module comments. `import`/`export`
/// statements are preserved as ESM; intra-chunk `__pp.req` calls resolve
/// through the minimal `__pp` runtime injected by the emitter.
pub fn scope_hoist_chunk(modules: &[HoistedModule]) -> String {
    let mut out = String::new();
    for m in modules {
        out.push_str(&format!("// module: {}\n", m.key));
        out.push_str(&m.code);
        out.push_str("\n\n");
    }
    out
}

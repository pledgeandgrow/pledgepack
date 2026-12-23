// Asset transforms: JSON, static assets, WASM, shaders

use super::TransformOutput;
use crate::config::PledgeConfig;
use anyhow::Result;
use std::path::Path;

/// Transform JSON into an ES module with named exports
/// Supports both default export and named exports for top-level keys
/// In production mode, JSON is minified (compact serialization)
pub(super) fn transform_json(source: &str, file: &str, root: &Path) -> Result<TransformOutput> {
    let source = source.trim_start_matches('\u{feff}');
    let value: serde_json::Value = serde_json::from_str(source).map_err(|e| {
        let line = source
            .split_inclusive('\n')
            .take(e.line().saturating_sub(1));
        let offset = line.map(str::len).sum::<usize>() + e.column().saturating_sub(1);
        let message = e.to_string();
        let message = message.split(" at line ").next().unwrap_or_default();
        crate::diagnostics::SourceDiagnostics(vec![crate::diagnostics::diagnostic_at(
            &crate::diagnostics::display_file(file, root),
            source,
            offset.min(source.len()),
            1,
            format!("Invalid JSON: {message}"),
            None,
        )])
    })?;

    // `"__proto__":` in an object literal sets the prototype; in JSON it is a
    // key like any other.
    let own_key = |json: String| json.replace("\"__proto__\":", "[\"__proto__\"]:");
    let mut code = String::new();

    if let serde_json::Value::Object(map) = &value {
        for (key, val) in map {
            // Only generate a named export if the key is a valid JS identifier.
            // Keys with hyphens (e.g. "my-key"), dots (e.g. "nested.key"), or
            // other special characters are NOT valid JS identifiers, so they
            // are skipped for named exports — but they remain fully accessible
            // via the default export below (which serializes the entire object).
            if key
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
                && !key.chars().next().map(|c| c.is_numeric()).unwrap_or(true)
                // `export const default = …` is a syntax error (ajv's
                // json-schema-draft-07.json has a `"default"` key).
                && !crate::is_reserved_js_word(key)
            {
                let val_str = own_key(serde_json::to_string(val).unwrap_or_else(|_| "null".into()));
                code.push_str(&format!("export const {} = {};\n", key, val_str));
            }
        }
    }

    // Never fall back to emitting the raw JSON source — it would inject
    // unverified text into the bundle on a serialization failure.
    let default_export = own_key(serde_json::to_string(&value).unwrap_or_else(|_| "null".into()));
    code.push_str(&format!("export default {};", default_export));

    Ok(TransformOutput {
        code,
        source_map: None,
        css_modules: None,
        is_css: false,
        extracted_css: None,
        is_worker: false,
        dynamic_imports: Vec::new(),
        content_hash: None,
    })
}

/// A JavaScript module and nothing else.
fn module(code: String) -> TransformOutput {
    TransformOutput {
        code,
        source_map: None,
        css_modules: None,
        is_css: false,
        extracted_css: None,
        is_worker: false,
        dynamic_imports: Vec::new(),
        content_hash: None,
    }
}

/// Transform static asset imports into URL strings
/// import logo from './logo.png' → export default "/src/logo.png"
/// With ?inline query → base64 data URI
/// In production, assets smaller than assets_inline_limit are automatically inlined as base64
/// When image optimization is enabled, raster images are processed: resized, converted to WebP/JPEG, with srcset and blur placeholder
pub(super) fn transform_asset(
    file_path: &str,
    source: &[u8],
    is_production: bool,
    config: &PledgeConfig,
) -> Result<TransformOutput> {
    let parts = crate::module::split_query(Path::new(file_path));
    let (clean_path, query) = match &parts {
        Some((file, query)) => (file.to_str().unwrap_or(file_path), query.as_str()),
        None => (file_path, ""),
    };
    if query == "raw" {
        let text = String::from_utf8_lossy(source).replace("\r\n", "\n");
        return Ok(module(format!(
            "export default {};",
            serde_json::to_string(&text)?
        )));
    }
    let is_inline = query == "inline"
        || (!matches!(query, "url" | "no-inline")
            && is_production
            && source.len() < config.build.assets_inline_limit);

    // SVG assets get dedicated handling regardless of image optimization
    // settings: SVGO-style optimization in production, `?sprite` imports in
    // all modes, and the proper image/svg+xml content type when inlined.
    if crate::svg::is_svg(std::path::Path::new(clean_path)) {
        let svg_source = std::str::from_utf8(source).unwrap_or("");
        let optimize = is_production && config.image.enabled;
        let optimized = if optimize {
            crate::svg::optimize_svg(svg_source, &crate::svg::SvgOptions::default())
        } else {
            svg_source.to_string()
        };

        if query == "sprite" {
            let sprite_id = std::path::Path::new(clean_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("icon");
            let sprite_entry = crate::svg::SvgSpriteEntry {
                id: sprite_id.to_string(),
                svg: optimized.clone(),
            };
            let sprite = crate::svg::generate_sprite(&[sprite_entry]);
            let url = format!("/{}", crate::normalize_path_str(clean_path));
            let code = format!(
                r#"export default "{}";
export const sprite = `{}`;"#,
                url, sprite
            );
            return Ok(TransformOutput {
                code,
                source_map: None,
                css_modules: None,
                is_css: false,
                extracted_css: None,
                is_worker: false,
                dynamic_imports: Vec::new(),
                content_hash: None,
            });
        }

        if is_inline {
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD.encode(optimized.as_bytes());
            let code = format!("export default \"data:image/svg+xml;base64,{}\";", b64);
            return Ok(TransformOutput {
                code,
                source_map: None,
                css_modules: None,
                is_css: false,
                extracted_css: None,
                is_worker: false,
                dynamic_imports: Vec::new(),
                content_hash: None,
            });
        }

        let url = format!("/{}", crate::normalize_path_str(clean_path));
        let code = format!("export default {};", serde_json::to_string(&url)?);
        return Ok(TransformOutput {
            code,
            source_map: None,
            css_modules: None,
            is_css: false,
            extracted_css: None,
            is_worker: false,
            dynamic_imports: Vec::new(),
            content_hash: None,
        });
    }

    // Without the `images` feature an enabled `image` config is refused at
    // load (`PledgeConfig::validate_raw`), so images are plain assets.
    #[cfg(feature = "images")]
    if is_production
        && config.image.enabled
        && !is_inline
        && crate::image_pipeline::is_raster_image(source)
    {
        use crate::image_pipeline::{
            ImageFormat, ImageOptions, generate_image_module, process_image,
        };

        let mut formats = Vec::new();
        if config.image.webp {
            formats.push(ImageFormat::WebP);
        }
        if config.image.avif {
            formats.push(ImageFormat::AVIF);
        }
        formats.push(ImageFormat::JPEG);

        let opts = ImageOptions {
            formats,
            widths: if !config.image.responsive_widths.is_empty() {
                config.image.responsive_widths.clone()
            } else {
                vec![640, 750, 828, 1080, 1200, 1920, 2048]
            },
            quality: config.image.quality as u8,
            blur_placeholder: true,
            progressive: true,
            strip_metadata: true,
        };

        match process_image(source, clean_path, &opts) {
            Ok(processed) => {
                let code = generate_image_module(&processed);
                return Ok(TransformOutput {
                    code,
                    source_map: None,
                    css_modules: None,
                    is_css: false,
                    extracted_css: None,
                    is_worker: false,
                    dynamic_imports: Vec::new(),
                    content_hash: None,
                });
            }
            Err(e) => {
                tracing::warn!("Image optimization failed for {}: {}", clean_path, e);
            }
        }
    }

    if query == "url" {
        let url = format!("/{}", crate::normalize_path_str(clean_path));
        return Ok(module(format!(
            "export default {};",
            serde_json::to_string(&url)?
        )));
    }

    if crate::asset_pipeline::is_audio_file(clean_path) {
        let code = crate::asset_pipeline::transform_audio_asset(clean_path, is_inline, source);
        return Ok(TransformOutput {
            code,
            source_map: None,
            css_modules: None,
            is_css: false,
            extracted_css: None,
            is_worker: false,
            dynamic_imports: Vec::new(),
            content_hash: None,
        });
    }
    if crate::asset_pipeline::is_video_file(clean_path) {
        let code = crate::asset_pipeline::transform_video_asset(clean_path, is_inline, source);
        return Ok(TransformOutput {
            code,
            source_map: None,
            css_modules: None,
            is_css: false,
            extracted_css: None,
            is_worker: false,
            dynamic_imports: Vec::new(),
            content_hash: None,
        });
    }
    if clean_path.ends_with(".pdf") {
        let code = crate::asset_pipeline::transform_pdf_asset(clean_path, is_inline, source);
        return Ok(TransformOutput {
            code,
            source_map: None,
            css_modules: None,
            is_css: false,
            extracted_css: None,
            is_worker: false,
            dynamic_imports: Vec::new(),
            content_hash: None,
        });
    }

    if is_inline {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(source);
        let mime = crate::mime::guess(clean_path);
        let data_uri = format!("data:{};base64,{}", mime, b64);
        let code = format!("export default \"{}\";", data_uri);
        Ok(TransformOutput {
            code,
            source_map: None,
            css_modules: None,
            is_css: false,
            extracted_css: None,
            is_worker: false,
            dynamic_imports: Vec::new(),
            content_hash: None,
        })
    } else {
        let url = format!("/{}", crate::normalize_path_str(clean_path));
        let code = format!("export default {};", serde_json::to_string(&url)?);
        Ok(TransformOutput {
            code,
            source_map: None,
            css_modules: None,
            is_css: false,
            extracted_css: None,
            is_worker: false,
            dynamic_imports: Vec::new(),
            content_hash: None,
        })
    }
}

/// Transform WASM imports into async instantiation
/// import wasm from './module.wasm' → export default async function() { ... }
/// Supports SIMD auto-detection (#55): generates runtime feature detection
/// that uses WebAssembly.validate() to check for SIMD support, then loads
/// the appropriate WASM module variant.
pub(super) fn transform_wasm(file_path: &str, config: &PledgeConfig) -> Result<TransformOutput> {
    let url = format!("/{}", crate::normalize_path_str(file_path));
    let simd_mode = &config.build.wasm_simd;

    let code = match simd_mode.as_str() {
        "always" => {
            format!(
                r#"export default async function() {{
  const {{ instance }} = await WebAssembly.instantiateStreaming(
    fetch("{}", {{ headers: {{ "Content-Type": "application/wasm" }} }}),
    {{}}
  );
  return instance.exports;
}}"#,
                url
            )
        }
        "never" => crate::performance::generate_wasm_streaming_code(&url, true),
        // BUGS-2026-12-17 pledgepack #25: nothing builds a SIMD variant, so
        // `auto` only switches URLs when a `<name>.simd.wasm` sits next to
        // the module; otherwise SIMD browsers fetched a 404.
        _ if !simd_variant_path(file_path).is_file() => {
            crate::performance::generate_wasm_streaming_code(&url, true)
        }
        _ => {
            let simd_url = format!("{}.simd.wasm", url.trim_end_matches(".wasm"));
            format!(
                r#"// WASM SIMD auto-detection (#55) + streaming compilation (#74)
const _simdTest = new Uint8Array([0,97,115,109,1,0,0,0,1,5,1,96,0,1,123,3,2,1,0,10,12,1,10,0,65,0,253,15,253,15,11]);
const _hasSimd = (() => {{
  try {{ return WebAssembly.validate(_simdTest); }} catch {{ return false; }}
}})();
export default async function() {{
  const url = _hasSimd ? "{}" : "{}";
  if (typeof WebAssembly.instantiateStreaming === 'function') {{
    const {{ instance }} = await WebAssembly.instantiateStreaming(
      fetch(url, {{ headers: {{ "Content-Type": "application/wasm" }} }}),
      {{}}
    );
    return instance.exports;
  }}
  const response = await fetch(url);
  const bytes = new Uint8Array(await response.arrayBuffer());
  const {{ instance }} = await WebAssembly.instantiate(bytes, {{}});
  return instance.exports;
}}"#,
                simd_url, url
            )
        }
    };

    Ok(TransformOutput {
        code,
        source_map: None,
        css_modules: None,
        is_css: false,
        extracted_css: None,
        is_worker: false,
        dynamic_imports: Vec::new(),
        content_hash: None,
    })
}

/// The on-disk SIMD variant `auto` mode may load: `x.wasm` → `x.simd.wasm`.
fn simd_variant_path(file_path: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(file_path);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    p.with_file_name(format!("{stem}.simd.wasm"))
}

/// #63: Transform GLSL/WGSL shader files into ES module string exports
/// Supports .glsl, .vert, .frag, .comp (GLSL) and .wgsl (WebGPU Shading Language)
/// Exports the shader source as a default string, plus named exports for each
/// #pragma shader-stage section if present.
pub(super) fn transform_shader(source: &str, file_path: &str) -> Result<TransformOutput> {
    let ext = Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("glsl");

    let shader_type = match ext {
        "vert" => "vertex",
        "frag" => "fragment",
        "comp" => "compute",
        "wgsl" => "wgsl",
        _ => "glsl",
    };

    let escaped = source
        .replace('\\', "\\\\")
        .replace('`', "\\`")
        .replace("${", "\\${");

    let code = format!(
        r#"const shader = `{}`;
const shaderType = "{}";
const shaderSource = `{}`;
export {{ shader, shaderType, shaderSource }};
export default shader;"#,
        escaped, shader_type, escaped
    );

    Ok(TransformOutput {
        code,
        source_map: None,
        css_modules: None,
        is_css: false,
        extracted_css: None,
        is_worker: false,
        dynamic_imports: Vec::new(),
        content_hash: None,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn wasm_auto_simd_only_references_existing_variant() {
        let tmp = tempfile::tempdir().unwrap();
        let wasm = tmp.path().join("m.wasm");
        std::fs::write(&wasm, b"\0asm").unwrap();
        let path = wasm.to_str().unwrap();
        let config = crate::config::PledgeConfig::default();
        assert_eq!(config.build.wasm_simd, "auto");

        let code = super::transform_wasm(path, &config).unwrap().code;
        assert!(!code.contains(".simd.wasm"), "{code}");
        assert!(code.contains("m.wasm"), "{code}");

        std::fs::write(tmp.path().join("m.simd.wasm"), b"\0asm").unwrap();
        let code = super::transform_wasm(path, &config).unwrap().code;
        assert!(code.contains("m.simd.wasm"), "{code}");
    }

    #[test]
    fn json_keys_that_are_reserved_words_are_not_named_exports() {
        // ROADMAP-2 goal 155: ajv's json-schema-draft-07.json has a
        // `"default"` key; `export const default = true;` is a syntax error
        // and left the module unlowered (`Unexpected token 'export'`).
        let out = super::transform_json(
            r#"{"$id":"x","default":true,"if":1,"title":"t"}"#,
            "a.json",
            std::path::Path::new(""),
        )
        .unwrap()
        .code;
        assert!(out.contains("export const $id = \"x\";"), "{out}");
        assert!(out.contains("export const title = \"t\";"), "{out}");
        assert!(!out.contains("export const default"), "{out}");
        assert!(!out.contains("export const if"), "{out}");
        assert!(
            out.contains(r#"export default {"$id":"x","default":true,"if":1,"title":"t"};"#),
            "{out}"
        );
    }
}

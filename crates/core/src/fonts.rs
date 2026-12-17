// Font optimization — auto-subsetting, font-display:swap, preload hints.
//
// Features:
//   - Automatic font subsetting (Latin, Latin Extended, Cyrillic, etc.)
//   - font-display: swap injection
//   - Preload hints for critical fonts
//   - WOFF2 optimization
//   - @font-face generation

use anyhow::Result;
use std::path::Path;

/// Font format
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontFormat {
    WOFF2,
    WOFF,
    TTF,
    OTF,
    EOT,
}

impl FontFormat {
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_lowercase().as_str() {
            "woff2" => Some(Self::WOFF2),
            "woff" => Some(Self::WOFF),
            "ttf" => Some(Self::TTF),
            "otf" => Some(Self::OTF),
            "eot" => Some(Self::EOT),
            _ => None,
        }
    }

    pub fn extension(&self) -> &'static str {
        match self {
            Self::WOFF2 => "woff2",
            Self::WOFF => "woff",
            Self::TTF => "ttf",
            Self::OTF => "otf",
            Self::EOT => "eot",
        }
    }

    /// The `format()` keyword of an `@font-face` `src` (BUGS-2026-12-17
    /// pledgepack #39: the MIME type was used, which browsers reject).
    pub fn css_format(&self) -> &'static str {
        match self {
            Self::WOFF2 => "woff2",
            Self::WOFF => "woff",
            Self::TTF => "truetype",
            Self::OTF => "opentype",
            Self::EOT => "embedded-opentype",
        }
    }

    pub fn mime_type(&self) -> &'static str {
        match self {
            Self::WOFF2 => "font/woff2",
            Self::WOFF => "font/woff",
            Self::TTF => "font/ttf",
            Self::OTF => "font/otf",
            Self::EOT => "application/vnd.ms-fontobject",
        }
    }
}

/// Font subset
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontSubset {
    Latin,
    LatinExtended,
    Cyrillic,
    Greek,
    Vietnamese,
    Full,
}

impl FontSubset {
    pub fn unicode_range(&self) -> &'static str {
        match self {
            Self::Latin => {
                "U+0000-00FF, U+0131, U+0152-0153, U+02BB-02BC, U+02C6, U+02DA, U+02DC, U+2000-206F, U+2074, U+20AC, U+2122, U+2191, U+2193, U+2212, U+2215, U+FEFF, U+FFFD"
            }
            Self::LatinExtended => "U+0100-024F, U+0259, U+1E00-1EFF",
            Self::Cyrillic => "U+0400-045F, U+0490-0491, U+04B0-04B1, U+2116",
            Self::Greek => "U+0370-03FF",
            Self::Vietnamese => {
                "U+0102-0103, U+0110-0111, U+0128-0129, U+0168-0169, U+01A0-01A1, U+01AF-01B0, U+1EA0-1EF9, U+20AB"
            }
            Self::Full => "U+0000-FFFF",
        }
    }
}

/// Font face declaration
#[derive(Debug, Clone)]
pub struct FontFace {
    pub family: String,
    pub weight: Option<u32>,
    pub style: Option<String>,
    pub src: Vec<FontSrc>,
    pub display: FontDisplay,
    pub subset: Option<FontSubset>,
    pub preload: bool,
}

/// Font source
#[derive(Debug, Clone)]
pub struct FontSrc {
    pub url: String,
    pub format: FontFormat,
}

/// font-display strategy
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontDisplay {
    Auto,
    Block,
    #[default]
    Swap,
    Fallback,
    Optional,
}

impl FontDisplay {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Block => "block",
            Self::Swap => "swap",
            Self::Fallback => "fallback",
            Self::Optional => "optional",
        }
    }
}

/// Generate @font-face CSS
pub fn generate_font_face(face: &FontFace) -> String {
    let mut css = String::from("@font-face {\n");

    css.push_str(&format!("  font-family: '{}';\n", face.family));

    if let Some(weight) = face.weight {
        css.push_str(&format!("  font-weight: {};\n", weight));
    }

    if let Some(ref style) = face.style {
        css.push_str(&format!("  font-style: {};\n", style));
    }

    // Source URLs
    let src_entries: Vec<String> = face
        .src
        .iter()
        .map(|s| format!("url('{}') format('{}')", s.url, s.format.css_format()))
        .collect();
    css.push_str(&format!("  src: {};\n", src_entries.join(", ")));

    // font-display
    css.push_str(&format!("  font-display: {};\n", face.display.as_str()));

    // Unicode range for subset
    if let Some(subset) = face.subset {
        css.push_str(&format!("  unicode-range: {};\n", subset.unicode_range()));
    }

    css.push('}');
    css
}

/// Generate preload link tag for a font
pub fn generate_preload_tag(url: &str, format: FontFormat) -> String {
    format!(
        r#"<link rel="preload" href="{}" as="font" type="{}" crossorigin />"#,
        url,
        format.mime_type()
    )
}

/// Optimize font CSS — inject font-display: swap if missing
pub fn optimize_font_css(css: &str) -> String {
    let mut result = css.to_string();

    // Check if @font-face blocks are missing font-display
    // Simple heuristic: add font-display: swap after font-family if not present
    let mut modified = String::new();
    let mut in_font_face = false;
    let mut has_display = false;

    for line in result.lines() {
        let trimmed = line.trim();

        if trimmed.starts_with("@font-face") {
            in_font_face = true;
            has_display = false;
        }

        if in_font_face && trimmed.contains("font-display") {
            has_display = true;
        }

        if in_font_face && trimmed == "}" {
            if !has_display {
                modified.push_str("  font-display: swap;\n");
            }
            in_font_face = false;
        }

        modified.push_str(line);
        modified.push('\n');
    }

    result = modified;
    result
}

/// Check if a file is a font file
pub fn is_font(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .and_then(FontFormat::from_extension)
        .is_some()
}

/// Get font format from file path
pub fn get_font_format(path: &Path) -> Option<FontFormat> {
    path.extension()
        .and_then(|e| e.to_str())
        .and_then(FontFormat::from_extension)
}

/// Font subsetting configuration
#[derive(Debug, Clone)]
pub struct FontSubsetConfig {
    /// Which subsets to generate
    pub subsets: Vec<FontSubset>,
    /// Font family name; empty = derived from each font file's name
    pub family: String,
    /// Font weight
    pub weight: Option<u32>,
    /// Font style
    pub style: Option<String>,
    /// Whether to preload critical subsets
    pub preload: bool,
    /// Font display strategy
    pub display: FontDisplay,
}

impl Default for FontSubsetConfig {
    fn default() -> Self {
        Self {
            subsets: vec![FontSubset::Latin, FontSubset::LatinExtended],
            family: String::new(),
            weight: Some(400),
            style: Some("normal".to_string()),
            preload: true,
            display: FontDisplay::Swap,
        }
    }
}

/// Family name for a font file when none is configured: the file stem
/// without a trailing weight/style word (`Roboto-Bold.woff2` → `Roboto`,
/// `open_sans.ttf` → `open sans`).
pub fn family_from_path(path: &Path) -> String {
    const SUFFIXES: &[&str] = &[
        "thin",
        "extralight",
        "light",
        "regular",
        "normal",
        "medium",
        "semibold",
        "bold",
        "extrabold",
        "black",
        "italic",
        "bolditalic",
        "variable",
        "vf",
    ];
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("font");
    let mut parts: Vec<&str> = stem
        .split(['-', '_', ' '])
        .filter(|p| !p.is_empty())
        .collect();
    while parts.len() > 1
        && parts
            .last()
            .is_some_and(|p| SUFFIXES.contains(&p.to_ascii_lowercase().as_str()))
    {
        parts.pop();
    }
    parts.join(" ")
}

/// Result of font subsetting
#[derive(Debug, Clone)]
pub struct SubsettedFont {
    /// The subset this font covers
    pub subset: FontSubset,
    /// @font-face CSS declaration
    pub css: String,
    /// Preload link tag (if preload is enabled)
    pub preload_tag: Option<String>,
    /// Font file path for this subset
    pub path: String,
}

/// Generate subsetted font declarations for a font file
/// Creates separate @font-face declarations with unicode-range for each subset
///
/// No glyph subsetting happens: every declaration points at the same file
/// (`assets/<name>`), which the browser downloads once. Use
/// [`emit_fonts`] to also write that file.
pub fn generate_subsets(font_path: &str, config: &FontSubsetConfig) -> Vec<SubsettedFont> {
    let name = Path::new(font_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("font.woff2");
    subsets_for(font_path, &format!("assets/{name}"), config)
}

/// The declarations of one font file served at `served` (relative to the
/// output root; the CSS refers to it relative to a stylesheet there).
fn subsets_for(font_path: &str, served: &str, config: &FontSubsetConfig) -> Vec<SubsettedFont> {
    let format = get_font_format(Path::new(font_path)).unwrap_or(FontFormat::WOFF2);
    let family = if config.family.is_empty() {
        family_from_path(Path::new(font_path))
    } else {
        config.family.clone()
    };

    let mut results = Vec::new();

    for subset in &config.subsets {
        // Every subset declaration points at the one emitted file; the
        // unicode-range lets the browser skip it for text it doesn't need.
        let subset_path = served.to_string();

        // Generate @font-face CSS. The URL is relative: the stylesheet sits
        // at the output root, so `assets/…` resolves under any `base`.
        let face = FontFace {
            family: family.clone(),
            weight: config.weight,
            style: config.style.clone(),
            src: vec![FontSrc {
                url: subset_path.clone(),
                format,
            }],
            display: config.display,
            subset: Some(*subset),
            preload: config.preload,
        };

        let css = generate_font_face(&face);
        let preload_tag = if config.preload && *subset == FontSubset::Latin {
            Some(generate_preload_tag(&format!("/{}", subset_path), format))
        } else {
            None
        };

        results.push(SubsettedFont {
            subset: *subset,
            css,
            preload_tag,
            path: subset_path,
        });
    }

    results
}

/// Generate combined CSS for all subsetted fonts
pub fn generate_subset_css(subsets: &[SubsettedFont]) -> String {
    subsets
        .iter()
        .map(|s| s.css.clone())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Generate all preload tags for subsetted fonts
pub fn generate_subset_preload_tags(subsets: &[SubsettedFont]) -> Vec<String> {
    subsets
        .iter()
        .filter_map(|s| s.preload_tag.clone())
        .collect()
}

/// Copy every font file in `font_dir` to `<out_dir>/assets/<stem>.<hash>.<ext>`
/// and return the `@font-face` declarations that point at the copies
/// (BUGS-2026-12-17 pledgepack #39: the CSS used to name files that were
/// never written). Files are taken in name order.
pub fn emit_fonts(
    font_dir: &Path,
    out_dir: &Path,
    config: &FontSubsetConfig,
) -> Result<Vec<SubsettedFont>> {
    let mut all = Vec::new();
    if !font_dir.is_dir() {
        return Ok(all);
    }
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(font_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && is_font(p))
        .collect();
    files.sort();
    if files.is_empty() {
        return Ok(all);
    }
    let assets = out_dir.join("assets");
    std::fs::create_dir_all(&assets)?;
    for path in files {
        let bytes = std::fs::read(&path)?;
        let hash = blake3::hash(&bytes).to_hex();
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("font");
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("woff2");
        let name = format!("{stem}.{}.{ext}", &hash[..8]);
        std::fs::write(assets.join(&name), &bytes)?;
        let path_str = crate::normalize_path(&path);
        all.extend(subsets_for(&path_str, &format!("assets/{name}"), config));
    }
    Ok(all)
}

/// Optimize fonts in a project — scan for font files and generate subsetted CSS
pub fn optimize_fonts(font_dir: &Path, config: &FontSubsetConfig) -> Result<Vec<SubsettedFont>> {
    let mut all_subsets = Vec::new();

    if !font_dir.exists() {
        return Ok(all_subsets);
    }

    // Scan for font files
    for entry in std::fs::read_dir(font_dir)? {
        let entry = entry?;
        let path = entry.path();

        if is_font(&path) {
            let path_str = crate::normalize_path(&path);
            let subsets = generate_subsets(&path_str, config);
            all_subsets.extend(subsets);
        }
    }

    Ok(all_subsets)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BUGS-2026-12-17 pledgepack #39: `format()` keywords, files that are
    /// really written, and a family taken from the file.
    #[test]
    fn emitted_font_faces_point_at_written_files() {
        let dir = tempfile::tempdir().unwrap();
        let fonts = dir.path().join("fonts");
        let out = dir.path().join("dist");
        std::fs::create_dir_all(&fonts).unwrap();
        std::fs::write(fonts.join("Roboto-Bold.woff2"), b"wOF2fake").unwrap();
        std::fs::write(fonts.join("Mono.ttf"), b"ttf").unwrap();
        std::fs::write(fonts.join("readme.txt"), b"x").unwrap();
        let faces = emit_fonts(&fonts, &out, &FontSubsetConfig::default()).unwrap();
        assert_eq!(faces.len(), 4, "two files x two default subsets");
        for f in &faces {
            assert!(out.join(&f.path).is_file(), "{} not written", f.path);
            assert!(f.css.contains(&format!("url('{}')", f.path)), "{}", f.css);
        }
        let css = generate_subset_css(&faces);
        assert!(
            css.contains("format('woff2')") && css.contains("format('truetype')"),
            "{css}"
        );
        assert!(!css.contains("font/woff2"), "{css}");
        assert!(
            css.contains("font-family: 'Roboto'") && css.contains("font-family: 'Mono'"),
            "{css}"
        );
        assert!(!css.contains("Inter"), "{css}");
    }

    #[test]
    fn test_font_format_from_extension() {
        assert_eq!(FontFormat::from_extension("woff2"), Some(FontFormat::WOFF2));
        assert_eq!(FontFormat::from_extension("ttf"), Some(FontFormat::TTF));
        assert_eq!(FontFormat::from_extension("xyz"), None);
    }

    #[test]
    fn test_generate_font_face() {
        let face = FontFace {
            family: "Inter".to_string(),
            weight: Some(400),
            style: Some("normal".to_string()),
            src: vec![FontSrc {
                url: "/fonts/inter.woff2".to_string(),
                format: FontFormat::WOFF2,
            }],
            display: FontDisplay::Swap,
            subset: Some(FontSubset::Latin),
            preload: true,
        };

        let css = generate_font_face(&face);
        assert!(css.contains("font-family: 'Inter'"));
        assert!(css.contains("font-weight: 400"));
        assert!(css.contains("font-display: swap"));
        assert!(css.contains("unicode-range"));
    }

    #[test]
    fn test_generate_preload_tag() {
        let tag = generate_preload_tag("/fonts/inter.woff2", FontFormat::WOFF2);
        assert!(tag.contains("rel=\"preload\""));
        assert!(tag.contains("as=\"font\""));
        assert!(tag.contains("font/woff2"));
        assert!(tag.contains("crossorigin"));
    }

    #[test]
    fn test_optimize_font_css_adds_display() {
        let css = "@font-face {\n  font-family: 'Test';\n  src: url('test.woff2');\n}";
        let optimized = optimize_font_css(css);
        assert!(optimized.contains("font-display: swap"));
    }

    #[test]
    fn test_generate_subsets() {
        let config = FontSubsetConfig {
            subsets: vec![FontSubset::Latin, FontSubset::Cyrillic],
            family: "Inter".to_string(),
            weight: Some(400),
            style: Some("normal".to_string()),
            preload: true,
            display: FontDisplay::Swap,
        };

        let subsets = generate_subsets("fonts/inter.woff2", &config);
        assert_eq!(subsets.len(), 2);

        // Latin subset
        assert!(subsets[0].css.contains("font-family: 'Inter'"));
        assert!(subsets[0].css.contains("unicode-range"));
        assert!(subsets[0].css.contains("U+0000-00FF"));
        assert!(subsets[0].preload_tag.is_some());

        // Cyrillic subset
        assert!(subsets[1].css.contains("U+0400-045F"));
        assert!(subsets[1].preload_tag.is_none()); // Only Latin is preloaded
    }

    #[test]
    fn test_generate_subset_css() {
        let config = FontSubsetConfig::default();
        let subsets = generate_subsets("fonts/inter.woff2", &config);
        let css = generate_subset_css(&subsets);
        assert!(css.contains("@font-face"));
        assert!(css.contains("font-display: swap"));
    }

    #[test]
    fn test_generate_subset_preload_tags() {
        let config = FontSubsetConfig {
            subsets: vec![FontSubset::Latin, FontSubset::LatinExtended],
            preload: true,
            ..Default::default()
        };
        let subsets = generate_subsets("fonts/inter.woff2", &config);
        let tags = generate_subset_preload_tags(&subsets);
        // Only Latin subset gets preload tag
        assert_eq!(tags.len(), 1);
        assert!(tags[0].contains("rel=\"preload\""));
        assert!(tags[0].contains("as=\"font\""));
    }
}

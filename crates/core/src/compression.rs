// Compression output — generate .gz and .br compressed files
//
// During production builds, generates pre-compressed versions of all output files:
//   - .gz files using gzip compression
//   - .br files using Brotli compression
//
// These can be served directly by web servers with proper Content-Encoding headers,
// avoiding on-the-fly compression overhead.

use anyhow::Result;
use dashmap::DashMap;
use rayon::prelude::*;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tracing::info;

/// Compress all files in a directory using gzip (.gz) and/or Brotli (.br)
pub fn compress_directory(dir: &Path, gzip: bool, brotli: bool) -> Result<CompressionStats> {
    let mut stats = CompressionStats::default();

    let mut files_to_compress = Vec::new();

    // Collect all files that should be compressed
    collect_files(dir, &mut files_to_compress)?;

    // One task per copy (Brotli first, it takes longest), counted in order.
    let copy = |file: &PathBuf, wanted: bool, ext: &str, make: fn(&Path, &str) -> Result<usize>| {
        let made = wanted.then(|| make(file, &format!("{}.{ext}", file.to_string_lossy())))?;
        made.map_err(|e| {
            tracing::warn!("Failed to make {}.{ext}: {}", crate::display_path(file), e);
        })
        .ok()
    };
    let sizes: Vec<(u64, Option<usize>, Option<usize>)> = files_to_compress
        .par_iter()
        .with_max_len(1)
        .map(|file| {
            let bytes = std::fs::metadata(file)?.len();
            let (br, gz) = rayon::join(
                || copy(file, brotli, "br", compress_brotli),
                || copy(file, gzip, "gz", compress_gzip),
            );
            Ok((bytes, gz, br))
        })
        .collect::<std::io::Result<_>>()?;
    for (bytes, gz, br) in sizes {
        if gz.is_some() || (!gzip && br.is_some()) {
            stats.files_compressed += 1;
            stats.original_bytes += bytes as usize;
        }
        stats.gzipped_bytes += gz.unwrap_or(0);
        stats.brotli_bytes += br.unwrap_or(0);
    }

    info!(
        "Compressed {} files: {} → {} (gzip), {} (brotli)",
        stats.files_compressed,
        format_bytes(stats.original_bytes),
        format_bytes(stats.gzipped_bytes),
        format_bytes(stats.brotli_bytes),
    );

    Ok(stats)
}

/// Compression statistics
#[derive(Debug, Default)]
pub struct CompressionStats {
    pub files_compressed: usize,
    pub original_bytes: usize,
    pub gzipped_bytes: usize,
    pub brotli_bytes: usize,
}

impl CompressionStats {
    /// Gzip compression ratio (0.0 - 1.0)
    pub fn gzip_ratio(&self) -> f64 {
        if self.original_bytes == 0 {
            return 0.0;
        }
        self.gzipped_bytes as f64 / self.original_bytes as f64
    }

    /// Brotli compression ratio (0.0 - 1.0)
    pub fn brotli_ratio(&self) -> f64 {
        if self.original_bytes == 0 {
            return 0.0;
        }
        self.brotli_bytes as f64 / self.original_bytes as f64
    }

    /// Format compression stats as a comfy-table for CLI output
    pub fn format_stats_table(&self) -> String {
        let mut table = comfy_table::Table::new();
        table
            .load_preset(comfy_table::presets::UTF8_FULL)
            .apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS)
            .set_content_arrangement(comfy_table::ContentArrangement::Dynamic)
            .set_header(vec!["Metric", "Value"])
            .add_row(vec!["Files Compressed", &self.files_compressed.to_string()])
            .add_row(vec!["Original Size", &format_bytes(self.original_bytes)])
            .add_row(vec!["Gzip Size", &format_bytes(self.gzipped_bytes)])
            .add_row(vec![
                "Gzip Ratio",
                &format!("{:.1}%", self.gzip_ratio() * 100.0),
            ])
            .add_row(vec!["Brotli Size", &format_bytes(self.brotli_bytes)])
            .add_row(vec![
                "Brotli Ratio",
                &format!("{:.1}%", self.brotli_ratio() * 100.0),
            ]);
        table.to_string()
    }
}

/// Collect files that should be compressed (JS, CSS, HTML, JSON, SVG)
fn collect_files(dir: &Path, files: &mut Vec<std::path::PathBuf>) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            collect_files(&path, files)?;
        } else if path.is_file() {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if matches!(ext, "js" | "mjs" | "css" | "html" | "json" | "svg" | "wasm") {
                // Skip already-compressed files
                if !path.to_string_lossy().ends_with(".gz")
                    && !path.to_string_lossy().ends_with(".br")
                {
                    files.push(path);
                }
            }
        }
    }

    Ok(())
}

/// Write the gzip copy of `input`: reproducible, like [`gzip_bytes`].
fn compress_gzip(input: &Path, output: &str) -> Result<usize> {
    write_copy(output, gzip_bytes(&std::fs::read(input)?))
}

/// Write the Brotli copy of `input`.
fn compress_brotli(input: &Path, output: &str) -> Result<usize> {
    write_copy(output, brotli_bytes(&std::fs::read(input)?))
}

fn write_copy(output: &str, compressed: Vec<u8>) -> Result<usize> {
    std::fs::write(output, &compressed)?;
    Ok(compressed.len())
}

/// Format bytes as a human-readable string
fn format_bytes(bytes: usize) -> String {
    crate::format_size(bytes)
}

/// Gzip `data` at level 9 with a zero mtime and no file name, so the
/// output is reproducible (CONTRACT-V3 §4 `.gz` siblings and sizes).
pub fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    use flate2::{Compression, GzBuilder};
    let mut enc = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::best());
    let _ = enc.write_all(data);
    enc.finish().unwrap_or_default()
}

/// Brotli `data` at quality 11, window 22 (CONTRACT-V3 §4 `.br` siblings
/// and sizes).
pub fn brotli_bytes(data: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut out = Vec::new();
    let mut reader = brotli::CompressorReader::new(data, 4096, 11, 22);
    let _ = reader.read_to_end(&mut out);
    out
}

/// Makes the `.gz` and `.br` copies of a build's files, each content once.
///
/// Brotli at full strength takes longer than the rest of a small build, and
/// most of what a page loads (React, the framework) is the same in the next
/// build. So the copies are kept in the build's cache, signed with the key of
/// this machine like everything else there: a changed file is made again.
#[derive(Default)]
pub struct Compressor {
    /// `<cache>/compressed` and the key its files are signed with.
    kept: Option<(PathBuf, [u8; 32])>,
    made: DashMap<blake3::Hash, Arc<Copies>>,
}

/// The compressed copies of one content.
#[derive(Default)]
pub struct Copies {
    gzip: OnceLock<Vec<u8>>,
    brotli: OnceLock<Vec<u8>>,
}

impl Copies {
    pub fn gzip(&self) -> &[u8] {
        self.gzip.get().map_or(&[], Vec::as_slice)
    }
    pub fn brotli(&self) -> &[u8] {
        self.brotli.get().map_or(&[], Vec::as_slice)
    }
}

impl Compressor {
    /// Smaller contents take no time to compress and are not kept.
    const KEEP_FROM_BYTES: usize = 4096;
    /// Kept files; the oldest go first.
    const KEEP_FILES: usize = 512;

    /// Keeps the copies under `cache_dir` between builds.
    pub fn with_cache(cache_dir: &Path) -> Self {
        let dir = cache_dir.join("compressed");
        let kept = std::fs::create_dir_all(&dir)
            .is_ok()
            .then(|| (dir, pledgepack_cache::local_integrity_key(cache_dir)));
        Self {
            kept,
            made: DashMap::new(),
        }
    }

    /// The copies of every one of `contents`, in order, made on all cores.
    pub fn copies(&self, contents: &[&[u8]]) -> Vec<Arc<Copies>> {
        let copies: Vec<(blake3::Hash, Arc<Copies>)> = contents
            .iter()
            .map(|data| {
                let hash = blake3::hash(data);
                (hash, self.made.entry(hash).or_default().clone())
            })
            .collect();
        // Longest first, one task per copy: a task never waits for another
        // that waits for it.
        let mut tasks: Vec<(usize, bool)> = (0..contents.len())
            .flat_map(|i| [(i, true), (i, false)])
            .collect();
        tasks.sort_by_key(|(i, brotli)| std::cmp::Reverse((*brotli, contents[*i].len())));
        tasks
            .into_par_iter()
            .with_max_len(1)
            .for_each(|(i, brotli)| {
                let (hash, out) = &copies[i];
                if brotli {
                    out.brotli
                        .get_or_init(|| self.kept_or(hash, "br", contents[i], brotli_bytes));
                } else {
                    out.gzip
                        .get_or_init(|| self.kept_or(hash, "gz", contents[i], gzip_bytes));
                }
            });
        copies.into_iter().map(|(_, c)| c).collect()
    }

    fn kept_or(
        &self,
        hash: &blake3::Hash,
        kind: &str,
        data: &[u8],
        make: fn(&[u8]) -> Vec<u8>,
    ) -> Vec<u8> {
        let Some((dir, key)) = self
            .kept
            .as_ref()
            .filter(|_| data.len() >= Self::KEEP_FROM_BYTES)
        else {
            return make(data);
        };
        let file = dir.join(format!("{}.{kind}", hash.to_hex()));
        // Signed with the content: a file put under another name is refused.
        let about = format!("{} {kind} {}\n", env!("CARGO_PKG_VERSION"), hash.to_hex());
        if let Some(copy) = std::fs::read(&file).ok().and_then(|bytes| {
            let payload = pledgepack_cache::verify_blob(key, &bytes)?;
            payload.strip_prefix(about.as_bytes()).map(<[u8]>::to_vec)
        }) {
            return copy;
        }
        let copy = make(data);
        let payload = [about.as_bytes(), &copy].concat();
        let _ =
            pledgepack_cache::atomic_write(&file, &pledgepack_cache::protect_blob(key, &payload));
        copy
    }

    /// Removes the oldest kept files when there are too many.
    pub fn trim(&self) {
        let Some((dir, _)) = &self.kept else { return };
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        if files.len() > Self::KEEP_FILES {
            files.sort();
            for (_, old) in &files[..files.len() - Self::KEEP_FILES] {
                let _ = std::fs::remove_file(old);
            }
        }
    }
}

#[cfg(test)]
mod bytes_tests {
    use super::*;

    #[test]
    fn kept_copies_are_the_same_and_a_changed_one_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let big = b"export const x = 1;\n".repeat(500);
        let other = b"export const y = 2;\n".repeat(500);
        let make = |data: &[u8]| {
            let c = Compressor::with_cache(dir.path()).copies(&[data, b"small", data]);
            assert!(Arc::ptr_eq(&c[0], &c[2]), "one content is made once");
            assert_eq!(c[1].brotli(), brotli_bytes(b"small"));
            (c[0].gzip().to_vec(), c[0].brotli().to_vec())
        };
        let want = |data: &[u8]| (gzip_bytes(data), brotli_bytes(data));
        assert_eq!(make(&big), want(&big));
        assert_eq!(make(&big), want(&big));
        assert_eq!(make(&other), want(&other));

        let kept = dir.path().join("compressed");
        let name = |data: &[u8]| kept.join(format!("{}.br", blake3::hash(data).to_hex()));
        assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 4);
        // Changed, and a good copy of something else under this name.
        let good = std::fs::read(name(&big)).unwrap();
        let mut bad = good.clone();
        *bad.last_mut().unwrap() ^= 1;
        std::fs::write(name(&big), bad).unwrap();
        assert_eq!(make(&big), want(&big));
        std::fs::write(name(&big), std::fs::read(name(&other)).unwrap()).unwrap();
        assert_eq!(make(&big), want(&big));
        assert_eq!(std::fs::read(name(&big)).unwrap(), good, "written again");
    }

    #[test]
    fn a_folder_is_compressed_like_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = b"body { color: red }\n".repeat(100);
        std::fs::write(dir.path().join("a.css"), &data).unwrap();
        std::fs::write(dir.path().join("photo.png"), &data).unwrap();
        let stats = compress_directory(dir.path(), true, true).unwrap();
        assert_eq!(
            (stats.files_compressed, stats.original_bytes),
            (1, data.len())
        );
        assert_eq!(
            std::fs::read(dir.path().join("a.css.gz")).unwrap(),
            gzip_bytes(&data)
        );
        assert_eq!(
            std::fs::read(dir.path().join("a.css.br")).unwrap(),
            brotli_bytes(&data)
        );
        assert!(!dir.path().join("photo.png.br").exists());
    }

    #[test]
    fn gzip_and_brotli_bytes_round_trip_and_are_deterministic() {
        let data = b"export const x = 1;\n".repeat(200);
        let g = gzip_bytes(&data);
        assert_eq!(g, gzip_bytes(&data));
        let mut d = flate2::read::GzDecoder::new(&g[..]);
        let mut back = Vec::new();
        std::io::Read::read_to_end(&mut d, &mut back).unwrap();
        assert_eq!(back, data);
        let b = brotli_bytes(&data);
        assert_eq!(b, brotli_bytes(&data));
        let mut back = Vec::new();
        std::io::Read::read_to_end(&mut brotli::Decompressor::new(&b[..], 4096), &mut back)
            .unwrap();
        assert_eq!(back, data);
        assert!(b.len() < data.len() / 10 && g.len() < data.len() / 10);
    }
}

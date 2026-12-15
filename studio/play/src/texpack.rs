//! Dolphin-format texture packs.
//!
//! Replacement PNGs live in `textures/<GAME ID>/` next to the executable (any
//! sub-folder), named like Dolphin's:
//!   `tex1_<w>x<h>[_m]_<texture hash>[_<palette hash>|_$]_<format>.png`
//! with XXH64 hashes of the texel data (and of the palette range the texture
//! uses), so packs made for Dolphin work unchanged. A replacement may be any
//! size; it is sampled with the game's normalized texture coordinates.
//!
//! `--dump-textures` (or `dump_textures = yes` in game.ini) writes every
//! texture the game uses to `textures/<GAME ID>/dump/` under the same names.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use xxhash_rust::xxh64::xxh64;

struct Pack {
    /// File stem (lowercase) -> path.
    files: HashMap<String, PathBuf>,
    dump: Option<PathBuf>,
}

fn pack() -> &'static Pack {
    static P: OnceLock<Pack> = OnceLock::new();
    P.get_or_init(|| {
        let id = crate::disc::game_id().unwrap_or_else(|| "GAME".into());
        let dir = crate::settings::exe_dir().unwrap_or_default().join("textures").join(&id);
        let mut files = HashMap::new();
        scan(&dir, &mut files);
        if !files.is_empty() {
            log::info!("[textures] {} replacement textures in {}", files.len(), dir.display());
        }
        let dump = crate::settings::get().dump_textures.then(|| dir.join("dump"));
        if let Some(d) = &dump {
            let _ = std::fs::create_dir_all(d);
            log::info!("[textures] dumping to {}", d.display());
        }
        Pack { files, dump }
    })
}

fn scan(dir: &std::path::Path, out: &mut HashMap<String, PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n != "dump") {
                scan(&p, out);
            }
        } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("png")) {
            if let Some(stem) = p.file_stem() {
                out.insert(stem.to_string_lossy().to_ascii_lowercase(), p);
            }
        }
    }
}

/// Is anything to do (replacements present or dumping on)?
pub fn active() -> bool {
    let p = pack();
    !p.files.is_empty() || p.dump.is_some()
}

/// Bytes per 32-byte block row... encoded size of the base level (GX tiling).
fn encoded_size(w: u32, h: u32, fmt: u32) -> usize {
    let (bw, bh, bytes) = match fmt {
        0 | 8 | 14 => (8, 8, 32), // I4, C4, CMPR
        1 | 2 | 9 => (8, 4, 32),  // I8, IA4, C8
        6 => (4, 4, 64),          // RGBA8
        _ => (4, 4, 32),          // IA8, RGB565, RGB5A3, C14X2
    };
    (w.div_ceil(bw) * h.div_ceil(bh)) as usize * bytes
}

/// Dolphin's names for a texture: (exact, palette-wildcard).
pub fn names(w: u32, h: u32, fmt: u32, mipmaps: bool, data: &[u8], tlut: &[u8]) -> (String, Option<String>) {
    let size = encoded_size(w, h, fmt).min(data.len());
    let data = &data[..size];
    let tex = xxh64(data, 0);
    let m = if mipmaps { "_m" } else { "" };
    let base = format!("tex1_{w}x{h}{m}_{tex:016x}");
    // Palette formats: hash the palette entries the texels actually use.
    let range = match fmt {
        8 => data.iter().flat_map(|b| [b >> 4, b & 15]).map(|i| i as usize).fold(None, minmax),
        9 => data.iter().map(|&b| b as usize).fold(None, minmax),
        10 => data
            .chunks_exact(2)
            .map(|c| (u16::from_be_bytes([c[0], c[1]]) & 0x3FFF) as usize)
            .fold(None, minmax),
        _ => return (format!("{base}_{fmt}"), None),
    };
    let (lo, hi) = range.unwrap_or((0, 0));
    let pal = &tlut[(lo * 2).min(tlut.len())..((hi + 1) * 2).min(tlut.len())];
    let t = xxh64(pal, 0);
    (format!("{base}_{t:016x}_{fmt}"), Some(format!("{base}_$_{fmt}")))
}

fn minmax(acc: Option<(usize, usize)>, v: usize) -> Option<(usize, usize)> {
    Some(acc.map_or((v, v), |(a, b)| (a.min(v), b.max(v))))
}

/// A replacement for this texture: (width, height, RGBA8).
pub fn replacement(exact: &str, wildcard: Option<&str>) -> Option<(u32, u32, Vec<u8>)> {
    let p = pack();
    let path = p
        .files
        .get(exact)
        .or_else(|| wildcard.and_then(|w| p.files.get(w)))?;
    load_png(path)
}

fn load_png(path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let mut dec = png::Decoder::new(std::fs::File::open(path).ok()?);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = dec.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).ok()?;
    let px = (info.width * info.height) as usize;
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..px * 4].to_vec(),
        png::ColorType::Rgb => buf[..px * 3].chunks_exact(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf[..px * 2].chunks_exact(2).flat_map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        png::ColorType::Grayscale => buf[..px].iter().flat_map(|&g| [g, g, g, 255]).collect(),
        _ => return None,
    };
    Some((info.width, info.height, rgba))
}

/// Save a decoded texture under its Dolphin name (once).
pub fn dump(name: &str, w: u32, h: u32, rgba: &[u8]) {
    let Some(dir) = &pack().dump else { return };
    let path = dir.join(format!("{name}.png"));
    if path.exists() {
        return;
    }
    let Ok(f) = std::fs::File::create(&path) else { return };
    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    if let Ok(mut wr) = enc.write_header() {
        let _ = wr.write_image_data(rgba);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dolphin_style_names() {
        let data = vec![0u8; 32 * 4];
        let (n, w) = names(8, 8, 4, false, &data, &[]);
        assert!(n.starts_with("tex1_8x8_") && n.ends_with("_4"));
        assert!(w.is_none());
        let c8 = vec![3u8; 32];
        let (n, w) = names(8, 4, 9, true, &c8, &[0u8; 512]);
        assert!(n.starts_with("tex1_8x4_m_") && n.ends_with("_9"));
        assert!(w.unwrap().ends_with("_$_9"));
    }
}

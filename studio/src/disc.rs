//! GameCube disc images (GCM / .iso): header info and full extraction into the
//! layout decomp-toolkit and Dolphin use (sys/ + files/). Compressed formats
//! (RVZ, WIA, GCZ, CISO, WBFS, NFS, TGC, and NKit 2 in CISO/WBFS) are rebuilt
//! into a plain ISO with the nod library, built in, then extracted the same
//! way. NKit .iso files are GCM files with a normal file table and read as
//! is. Neither Dolphin nor decomp-toolkit is needed.

use crate::jobs::Ctx;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const GCM_MAGIC: u32 = 0xC233_9F3D;

/// Extensions treated as disc images.
pub const DISC_EXTS: &[&str] = &[
    "iso", "gcm", "rvz", "wia", "gcz", "ciso", "wbfs", "nfs", "tgc",
];

/// Rebuild any disc image nod reads (RVZ, WIA, GCZ, CISO, WBFS, NFS, TGC,
/// NKit) into a plain GameCube ISO at `dst`.
pub fn to_iso(ctx: &Ctx, src: &Path, dst: &Path) -> Result<DiscInfo, String> {
    let mut d = nod::Disc::new(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let size = d.disc_size();
    let meta = d.meta();
    ctx.log(format!(
        "{}: {:?} ({:?}) -> ISO ({} MiB)",
        file_name(src),
        meta.format,
        meta.compression,
        size >> 20
    ));
    let tmp = dst.with_extension("iso.part");
    let mut out = std::io::BufWriter::with_capacity(1 << 20, File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?);
    let mut buf = vec![0u8; 4 << 20];
    let mut done = 0u64;
    while done < size {
        let n = (size - done).min(buf.len() as u64) as usize;
        d.read_exact(&mut buf[..n]).map_err(|e| format!("{}: read at {done:#x}: {e}", src.display()))?;
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        ctx.progress(done as f32 / size.max(1) as f32, "Rebuilding the disc as ISO");
    }
    out.flush().map_err(|e| e.to_string())?;
    drop(out);
    let info = read_info(&tmp).ok_or("the rebuilt disc has no GameCube header (a Wii disc?)")?;
    let _ = fs::remove_file(dst);
    fs::rename(&tmp, dst).map_err(|e| e.to_string())?;
    ctx.clear_progress();
    Ok(info)
}

/// Extract any disc image (ISO, GCM, NKit, RVZ, WIA, GCZ, CISO, WBFS, NFS,
/// TGC) into `out` (sys/ + files/), with no outside tool.
pub fn extract_any(ctx: &Ctx, src: &Path, out: &Path, files: bool) -> Result<DiscInfo, String> {
    if is_gcm(src) {
        return extract_gcm(ctx, src, out, files);
    }
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let iso = out.join(format!("_extract-{}.iso", std::process::id()));
    let r = to_iso(ctx, src, &iso).and_then(|_| extract_gcm(ctx, &iso, out, files));
    let _ = fs::remove_file(&iso);
    let _ = fs::remove_file(iso.with_extension("iso.part"));
    r
}

/// Archives a disc image often comes packed in.
pub const ARCHIVE_EXTS: &[&str] = &["7z", "zip"];

/// Unpack the (largest) disc image from a .7z/.zip into `dir`; returns its path.
pub fn unpack_disc(ctx: &Ctx, root: &Path, archive: &Path, dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let is_disc = |name: &str| DISC_EXTS.contains(&ext(Path::new(name)).as_str());
    let mut out: Option<(PathBuf, u64)> = None;
    if ext(archive) == "zip" {
        let f = File::open(archive).map_err(|e| e.to_string())?;
        let mut z = zip::ZipArchive::new(f).map_err(|e| format!("{}: {e}", archive.display()))?;
        for i in 0..z.len() {
            let mut e = z.by_index(i).map_err(|e| e.to_string())?;
            let Some(rel) = e.enclosed_name() else {
                continue;
            };
            if e.is_dir() || !is_disc(&rel.to_string_lossy()) {
                continue;
            }
            let dst = dir.join(rel.file_name().unwrap_or_default());
            ctx.progress(0.0, format!("Unpacking {}", file_name(&dst)));
            let mut o = File::create(&dst).map_err(|e| e.to_string())?;
            let n = std::io::copy(&mut e, &mut o).map_err(|e| e.to_string())?;
            if out.as_ref().is_none_or(|(_, s)| n > *s) {
                out = Some((dst, n));
            }
        }
    } else {
        // .7z: 7-Zip's own decoder (fast, handles every 7z variant).
        let seven = crate::tools::find(root, "7zip")
            .ok_or("Unpacking .7z needs 7-Zip. Get it on the Dependencies page.")?;
        let mut cmd = std::process::Command::new(seven);
        cmd.arg("e")
            .arg("-y")
            .arg("-bsp1")
            .arg(format!("-o{}", dir.display()))
            .arg(archive);
        for e in DISC_EXTS {
            cmd.arg(format!("*.{e}"));
        }
        cmd.arg("-r");
        ctx.progress(0.0, format!("Unpacking {}", file_name(archive)));
        ctx.run(&mut cmd)?;
        for e in fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
            let n = e.metadata().map(|m| m.len()).unwrap_or(0);
            if is_disc(&e.file_name().to_string_lossy()) && out.as_ref().is_none_or(|(_, s)| n > *s)
            {
                out = Some((e.path(), n));
            }
        }
    }
    let (p, _) = out.ok_or("no disc image (.iso, .rvz, ...) inside the archive")?;
    ctx.log(format!("Unpacked {}", file_name(&p)));
    Ok(p)
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiscInfo {
    /// Six-character game ID, e.g. GUNE5D.
    pub id: String,
    pub title: String,
    pub revision: u8,
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Parse a disc header (the first 0x440 bytes, boot.bin).
pub fn parse_header(h: &[u8]) -> Option<DiscInfo> {
    if h.len() < 0x440 || be32(h, 0x1C) != GCM_MAGIC {
        return None;
    }
    let id: String = h[..6].iter().map(|&b| b as char).collect();
    if !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let raw = &h[0x20..0x400];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    // Titles are Shift-JIS/Latin-1; keep the printable ASCII.
    let title: String = raw[..end]
        .iter()
        .map(|&b| {
            if (0x20..0x7F).contains(&b) {
                b as char
            } else {
                ' '
            }
        })
        .collect::<String>()
        .trim()
        .to_string();
    Some(DiscInfo {
        id,
        title,
        revision: h[7],
    })
}

/// Info for an uncompressed GCM/ISO image, None for anything else.
pub fn read_info(path: &Path) -> Option<DiscInfo> {
    let mut h = vec![0u8; 0x440];
    File::open(path).ok()?.read_exact(&mut h).ok()?;
    parse_header(&h)
}

/// True for formats we can read directly (plain GCM).
pub fn is_gcm(path: &Path) -> bool {
    read_info(path).is_some()
}

/// Size of a DOL from its header (end of the furthest section).
pub fn dol_size(hdr: &[u8]) -> u32 {
    (0..18)
        .map(|i| be32(hdr, i * 4).saturating_add(be32(hdr, 0x90 + i * 4)))
        .max()
        .unwrap_or(0)
}

/// One file in the disc's file system table.
#[derive(Debug, PartialEq)]
pub struct FstFile {
    pub path: String,
    pub offset: u32,
    pub len: u32,
}

/// Flatten an FST into file paths.
pub fn parse_fst(fst: &[u8]) -> Vec<FstFile> {
    if fst.len() < 12 {
        return Vec::new();
    }
    let count = be32(fst, 8) as usize;
    let strings = count * 12;
    if strings > fst.len() {
        return Vec::new();
    }
    let name = |off: usize| -> String {
        let s = &fst[(strings + off).min(fst.len())..];
        let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
        String::from_utf8_lossy(&s[..end]).replace(['\\', ':'], "_")
    };
    let mut out = Vec::new();
    // Stack of (index where this directory ends, its path).
    let mut dirs: Vec<(usize, String)> = vec![(count, String::new())];
    for i in 1..count {
        while dirs.len() > 1 && i >= dirs.last().unwrap().0 {
            dirs.pop();
        }
        let e = i * 12;
        let is_dir = fst[e] == 1;
        let n = name((be32(fst, e) & 0x00FF_FFFF) as usize);
        let parent = &dirs.last().unwrap().1;
        let path = if parent.is_empty() {
            n
        } else {
            format!("{parent}/{n}")
        };
        if is_dir {
            dirs.push((be32(fst, e + 8) as usize, path));
        } else {
            out.push(FstFile {
                path,
                offset: be32(fst, e + 4),
                len: be32(fst, e + 8),
            });
        }
    }
    out
}

fn read_at(f: &mut File, off: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut b = vec![0u8; len];
    f.seek(SeekFrom::Start(off))?;
    f.read_exact(&mut b)?;
    Ok(b)
}

fn copy_range(src: &mut File, off: u64, len: u64, dst: &Path) -> std::io::Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    src.seek(SeekFrom::Start(off))?;
    let mut out = File::create(dst)?;
    std::io::copy(&mut src.take(len), &mut out)?;
    out.flush()
}

/// Extract a GCM image: sys/{boot.bin,bi2.bin,apploader.img,main.dol,fst.bin} and,
/// if `files`, the whole file system into files/.
pub fn extract_gcm(ctx: &Ctx, iso: &Path, out: &Path, files: bool) -> Result<DiscInfo, String> {
    let err = |e: std::io::Error| format!("{}: {e}", iso.display());
    let mut f = File::open(iso).map_err(err)?;
    let h = read_at(&mut f, 0, 0x440).map_err(err)?;
    let info = parse_header(&h).ok_or("not a GameCube disc image")?;
    let sys = out.join("sys");
    fs::create_dir_all(&sys).map_err(|e| e.to_string())?;
    fs::write(sys.join("boot.bin"), &h).map_err(|e| e.to_string())?;
    copy_range(&mut f, 0x440, 0x2000, &sys.join("bi2.bin")).map_err(err)?;
    let app = read_at(&mut f, 0x2440, 0x20).map_err(err)?;
    let app_len = 0x20 + be32(&app, 0x14) as u64 + be32(&app, 0x18) as u64;
    copy_range(&mut f, 0x2440, app_len, &sys.join("apploader.img")).map_err(err)?;
    let dol_off = be32(&h, 0x420) as u64;
    let dol_hdr = read_at(&mut f, dol_off, 0x100).map_err(err)?;
    copy_range(
        &mut f,
        dol_off,
        dol_size(&dol_hdr) as u64,
        &sys.join("main.dol"),
    )
    .map_err(err)?;
    let (fst_off, fst_len) = (be32(&h, 0x424) as u64, be32(&h, 0x428) as usize);
    let fst = read_at(&mut f, fst_off, fst_len).map_err(err)?;
    fs::write(sys.join("fst.bin"), &fst).map_err(|e| e.to_string())?;
    ctx.log(format!(
        "Extracted sys/ (main.dol {} bytes)",
        dol_size(&dol_hdr)
    ));
    if files {
        let list = parse_fst(&fst);
        let total: u64 = list.iter().map(|e| e.len as u64).sum::<u64>().max(1);
        let mut done = 0u64;
        for e in &list {
            ctx.check()?;
            ctx.progress(done as f32 / total as f32, format!("files/{}", e.path));
            copy_range(
                &mut f,
                e.offset as u64,
                e.len as u64,
                &out.join("files").join(&e.path),
            )
            .map_err(err)?;
            done += e.len as u64;
        }
        ctx.log(format!(
            "Extracted {} files ({} MB) to files/",
            list.len(),
            total >> 20
        ));
    }
    Ok(info)
}

/// Build a GCM disc image from an extracted game folder (sys\boot.bin,
/// bi2.bin, apploader.img, main.dol, fst.bin + files\). The FST keeps its
/// layout; only file offsets are reassigned. This is what lets a loose .dol
/// with its files run on the native runtime, which reads everything from a disc.
pub fn build_gcm(ctx: &Ctx, game_dir: &Path, iso: &Path) -> Result<(), String> {
    let sys = game_dir.join("sys");
    let read = |n: &str| fs::read(sys.join(n)).map_err(|e| format!("sys/{n}: {e}"));
    let mut boot = read("boot.bin")?;
    let bi2 = read("bi2.bin")?;
    let app = read("apploader.img")?;
    let dol = read("main.dol")?;
    let mut fst = read("fst.bin")?;
    if boot.len() < 0x440 || bi2.len() < 0x2000 {
        return Err("sys/boot.bin or bi2.bin is too short".into());
    }
    let align = |v: u64, a: u64| (v + a - 1) & !(a - 1);
    let dol_off = align(0x2440 + app.len() as u64, 0x100);
    let fst_off = align(dol_off + dol.len() as u64, 0x100);
    let mut next = align(fst_off + fst.len() as u64, 0x8000);
    // Files in FST order: entry index and path.
    let list = parse_fst(&fst);
    let count = if fst.len() >= 12 { be32(&fst, 8) as usize } else { 0 };
    let indices: Vec<usize> = (1..count).filter(|&i| fst[i * 12] != 1).collect();
    if indices.len() != list.len() {
        return Err("fst.bin could not be read".into());
    }
    let mut places = Vec::with_capacity(list.len());
    for (i, e) in indices.iter().zip(&list) {
        let src = game_dir.join("files").join(&e.path);
        let len = fs::metadata(&src).map_err(|err| format!("files/{}: {err}", e.path))?.len();
        if next + len > u32::MAX as u64 {
            return Err("the game's files don't fit in a disc image".into());
        }
        let o = i * 12;
        fst[o + 4..o + 8].copy_from_slice(&(next as u32).to_be_bytes());
        fst[o + 8..o + 12].copy_from_slice(&(len as u32).to_be_bytes());
        places.push((src, next));
        next = align(next + len, 32);
    }
    let fst_max = be32(&boot, 0x42C).max(fst.len() as u32);
    boot[0x420..0x424].copy_from_slice(&(dol_off as u32).to_be_bytes());
    boot[0x424..0x428].copy_from_slice(&(fst_off as u32).to_be_bytes());
    boot[0x428..0x42C].copy_from_slice(&(fst.len() as u32).to_be_bytes());
    boot[0x42C..0x430].copy_from_slice(&fst_max.to_be_bytes());

    let err = |e: std::io::Error| format!("{}: {e}", iso.display());
    if let Some(p) = iso.parent() {
        fs::create_dir_all(p).map_err(err)?;
    }
    let tmp = iso.with_extension("iso.part");
    let mut out = std::io::BufWriter::new(File::create(&tmp).map_err(err)?);
    let at = |out: &mut std::io::BufWriter<File>, off: u64, data: &[u8]| -> std::io::Result<()> {
        out.seek(SeekFrom::Start(off))?;
        out.write_all(data)
    };
    at(&mut out, 0, &boot[..0x440]).map_err(err)?;
    at(&mut out, 0x440, &bi2[..0x2000]).map_err(err)?;
    at(&mut out, 0x2440, &app).map_err(err)?;
    at(&mut out, dol_off, &dol).map_err(err)?;
    at(&mut out, fst_off, &fst).map_err(err)?;
    let total = next.max(1);
    for (n, (src, off)) in places.iter().enumerate() {
        if n % 64 == 0 {
            ctx.check()?;
            ctx.progress(*off as f32 / total as f32, "Building the disc image");
        }
        out.seek(SeekFrom::Start(*off)).map_err(err)?;
        let mut f = File::open(src).map_err(|e| format!("{}: {e}", src.display()))?;
        std::io::copy(&mut f, &mut out).map_err(err)?;
    }
    out.flush().map_err(err)?;
    // Pad (with zeros) to the end of the last aligned file.
    let file = out.into_inner().map_err(|e| e.to_string())?;
    if file.metadata().map_err(err)?.len() < next {
        file.set_len(next).map_err(err)?;
    }
    drop(file);
    fs::rename(&tmp, iso).map_err(err)?;
    ctx.clear_progress();
    ctx.log(format!("Disc image built: {} ({} files, {} MB)", iso.display(), list.len(), next >> 20));
    Ok(())
}

/// Copy a (large) file with progress.
pub fn copy_with_progress(ctx: &Ctx, src: &Path, dst: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("copy {} -> {}: {e}", src.display(), dst.display());
    let total = fs::metadata(src).map_err(err)?.len().max(1);
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).map_err(err)?;
    }
    let tmp = dst.with_extension("part");
    let mut i = File::open(src).map_err(err)?;
    let mut o = File::create(&tmp).map_err(err)?;
    let mut buf = vec![0u8; 4 << 20];
    let mut done = 0u64;
    loop {
        ctx.check()?;
        let n = i.read(&mut buf).map_err(err)?;
        if n == 0 {
            break;
        }
        o.write_all(&buf[..n]).map_err(err)?;
        done += n as u64;
        ctx.progress(
            done as f32 / total as f32,
            format!("Copying {}", file_name(dst)),
        );
    }
    drop(o);
    fs::rename(&tmp, dst).map_err(err)
}

pub fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Lower-case extension.
pub fn ext(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Disc images under `dir` (a few levels deep; skips build/output folders).
pub fn find_discs(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_lowercase();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if depth > 0 && !crate::library::skip_dir(&name) {
                find_discs(&p, depth - 1, out);
            }
        } else if (DISC_EXTS.contains(&ext(&p).as_str())
            || ARCHIVE_EXTS.contains(&ext(&p).as_str()))
            && fs::metadata(&p).map(|m| m.len() > 1 << 20).unwrap_or(false)
        {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(id: &str, title: &str) -> Vec<u8> {
        let mut h = vec![0u8; 0x440];
        h[..6].copy_from_slice(id.as_bytes());
        h[7] = 1;
        h[0x1C..0x20].copy_from_slice(&GCM_MAGIC.to_be_bytes());
        h[0x20..0x20 + title.len()].copy_from_slice(title.as_bytes());
        h
    }

    #[test]
    fn header_parses() {
        let i = parse_header(&header("GUNE5D", "Gauntlet Dark Legacy")).unwrap();
        assert_eq!(
            i,
            DiscInfo {
                id: "GUNE5D".into(),
                title: "Gauntlet Dark Legacy".into(),
                revision: 1
            }
        );
        let mut bad = header("GUNE5D", "x");
        bad[0x1C] = 0;
        assert!(parse_header(&bad).is_none());
    }

    #[test]
    fn fst_flattens_directories() {
        // root(3 entries after it) : dir "a" containing "x.bin", then file "y.bin".
        let names = b"a\0x.bin\0y.bin\0";
        let mut fst = Vec::new();
        let entry = |dir: bool, name: u32, a: u32, b: u32| {
            let mut e = ((dir as u32) << 24 | name).to_be_bytes().to_vec();
            e.extend(a.to_be_bytes());
            e.extend(b.to_be_bytes());
            e
        };
        fst.extend(entry(true, 0, 0, 4));
        fst.extend(entry(true, 0, 0, 3)); // "a", ends before index 3
        fst.extend(entry(false, 2, 0x1000, 16)); // a/x.bin
        fst.extend(entry(false, 8, 0x2000, 32)); // y.bin
        fst.extend(names);
        let files = parse_fst(&fst);
        assert_eq!(
            files,
            vec![
                FstFile {
                    path: "a/x.bin".into(),
                    offset: 0x1000,
                    len: 16
                },
                FstFile {
                    path: "y.bin".into(),
                    offset: 0x2000,
                    len: 32
                },
            ]
        );
    }

    #[test]
    fn rebuilt_disc_extracts_to_the_same_files() {
        let t = std::env::temp_dir().join(format!("gcm-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        let src = t.join("game");
        fs::create_dir_all(src.join("sys")).unwrap();
        fs::create_dir_all(src.join("files/a")).unwrap();
        fs::write(src.join("sys/boot.bin"), header("GTSE01", "Test")).unwrap();
        fs::write(src.join("sys/bi2.bin"), vec![7u8; 0x2000]).unwrap();
        let mut app = vec![0u8; 0x20 + 0x40];
        app[0x14..0x18].copy_from_slice(&0x40u32.to_be_bytes());
        fs::write(src.join("sys/apploader.img"), &app).unwrap();
        let mut dol = vec![0u8; 0x120];
        dol[0..4].copy_from_slice(&0x100u32.to_be_bytes());
        dol[0x90..0x94].copy_from_slice(&0x20u32.to_be_bytes());
        dol[0x100..].fill(0xAB);
        fs::write(src.join("sys/main.dol"), &dol).unwrap();
        // Same FST shape as fst_flattens_directories, offsets are rewritten.
        let names = b"a\0x.bin\0y.bin\0";
        let mut fst = Vec::new();
        for (dir, name, a, b) in [(true, 0u32, 0u32, 4u32), (true, 0, 0, 3), (false, 2, 0, 0), (false, 8, 0, 0)] {
            fst.extend(((dir as u32) << 24 | name).to_be_bytes());
            fst.extend(a.to_be_bytes());
            fst.extend(b.to_be_bytes());
        }
        fst.extend(names);
        fs::write(src.join("sys/fst.bin"), &fst).unwrap();
        fs::write(src.join("files/a/x.bin"), b"hello").unwrap();
        fs::write(src.join("files/y.bin"), vec![1u8; 32]).unwrap();

        let ctx = Ctx::default();
        let iso = t.join("out/game.iso");
        build_gcm(&ctx, &src, &iso).unwrap();
        let back = t.join("back");
        let info = extract_gcm(&ctx, &iso, &back, true).unwrap();
        assert_eq!(info.id, "GTSE01");
        assert_eq!(fs::read(back.join("sys/main.dol")).unwrap(), dol);
        assert_eq!(fs::read(back.join("files/a/x.bin")).unwrap(), b"hello");
        assert_eq!(fs::read(back.join("files/y.bin")).unwrap(), vec![1u8; 32]);
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn dol_size_is_furthest_section_end() {
        let mut h = vec![0u8; 0x100];
        h[0..4].copy_from_slice(&0x100u32.to_be_bytes());
        h[0x90..0x94].copy_from_slice(&0x2000u32.to_be_bytes());
        h[0x1C..0x20].copy_from_slice(&0x3000u32.to_be_bytes());
        h[0xAC..0xB0].copy_from_slice(&0x500u32.to_be_bytes());
        assert_eq!(dol_size(&h), 0x3500);
    }
}

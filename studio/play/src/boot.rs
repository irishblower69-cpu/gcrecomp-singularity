//! Booting another program on the disc.
//!
//! Some discs hold more than one executable: Nintendo's multi-game .tgc format
//! (bonus and demo discs: a menu boots a game stored in a .tgc file) or loose
//! .dol files. GCRecomp Studio recompiles each of them into the game crate
//! (`recompiled::PROGRAMS`). When the running program boots another one, this
//! module starts a fresh copy of the game process with that program active:
//! a clean slate, as on the console, where the boot is a hot reset.
//!
//! What carries over: the argument area the menu packs below 0x81300000 and
//! low memory, saved to a file and restored before the new program starts.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;

const TGC_MAGIC: u32 = 0xAE0F_38A2;
/// Regions kept across a boot: low memory and the menu's argument area.
const KEEP: &[(u32, u32)] = &[(0x8000_0000, 0x100), (0x8000_30C0, 0x40), (0x812F_0000, 0x1_0000)];

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Every file of the disc's file system: (path, disc offset, length).
fn disc_files() -> Vec<(String, u32, u32)> {
    let Some(h) = crate::disc::read_raw(0x420, 0x10) else { return Vec::new() };
    let Some(fst) = crate::disc::read_raw(be32(&h, 4) as u64, be32(&h, 8) as usize) else {
        return Vec::new();
    };
    fst_files(&fst)
}

fn fst_files(fst: &[u8]) -> Vec<(String, u32, u32)> {
    if fst.len() < 12 {
        return Vec::new();
    }
    let n = be32(fst, 8) as usize;
    let strings = n * 12;
    let name = |i: usize| -> String {
        let off = strings + (be32(fst, i * 12) & 0x00FF_FFFF) as usize;
        let end = fst[off.min(fst.len())..].iter().position(|&b| b == 0).map_or(fst.len(), |p| off + p);
        String::from_utf8_lossy(&fst[off.min(end)..end]).to_string()
    };
    let mut out = Vec::new();
    // (index where this directory ends, path prefix)
    let mut dirs: Vec<(usize, String)> = vec![(n, String::new())];
    let mut i = 1;
    while i < n && (i + 1) * 12 <= fst.len() {
        while dirs.len() > 1 && i >= dirs.last().unwrap().0 {
            dirs.pop();
        }
        let prefix = dirs.last().unwrap().1.clone();
        let e = i * 12;
        if fst[e] != 0 {
            dirs.push((be32(fst, e + 8) as usize, format!("{prefix}{}/", name(i))));
        } else {
            out.push((format!("{prefix}{}", name(i)), be32(fst, e + 4), be32(fst, e + 8)));
        }
        i += 1;
    }
    out
}

/// GCRECOMP_BOOT=<program name>: make that program the active one (before
/// its image is loaded). Returns its name.
pub fn select_from_env() -> Option<String> {
    let want = std::env::var("GCRECOMP_BOOT").ok()?;
    match recompiled::PROGRAMS.iter().position(|p| p.name.eq_ignore_ascii_case(&want)) {
        Some(i) => {
            recompiled::set_active(i);
            log::info!("[boot] running {want} (program {i} of {})", recompiled::PROGRAMS.len());
            Some(want)
        }
        None => {
            log::error!("[boot] {want} isn't in this build; running main.dol");
            None
        }
    }
}

/// After the disc is mounted: set up the booted program's view of the disc
/// and restore what the previous program left for it.
pub fn prepare(mem: &mut MemoryManager, name: &str) {
    if let Ok(path) = std::env::var("GCRECOMP_BOOT_RAM") {
        if let Ok(data) = std::fs::read(&path) {
            let mut p = 0;
            for &(addr, len) in KEEP {
                if p + len as usize <= data.len() {
                    let _ = mem.write_bytes(addr, &data[p..p + len as usize]);
                }
                p += len as usize;
            }
            let _ = std::fs::remove_file(&path);
        }
    }
    let Some((_, start, _)) = disc_files().into_iter().find(|f| f.0.eq_ignore_ascii_case(name)) else {
        return;
    };
    if name.to_ascii_lowercase().ends_with(".tgc") {
        tgc_layout(mem, start);
    }
}

/// A .tgc file is a small disc image: its own file system with offsets that
/// are relative to its file area. Place its FST at the top of memory with
/// every file offset moved to where the data really is on this disc (what
/// the TGC library does before it boots the program).
fn tgc_layout(mem: &mut MemoryManager, start: u32) {
    let Some(h) = crate::disc::read_raw(start as u64, 0x40) else { return };
    if be32(&h, 0) != TGC_MAGIC {
        return;
    }
    let (fst_off, fst_size, fst_max) = (be32(&h, 0x10), be32(&h, 0x14), be32(&h, 0x18));
    let shift = start.wrapping_add(be32(&h, 0x24)).wrapping_sub(be32(&h, 0x34));
    let Some(mut fst) = crate::disc::read_raw((start + fst_off) as u64, fst_size as usize) else {
        return;
    };
    let n = be32(&fst, 8) as usize;
    for i in 1..n {
        let e = i * 12;
        if e + 12 > fst.len() {
            break;
        }
        if fst[e] == 0 {
            let off = be32(&fst, e + 4).wrapping_add(shift);
            fst[e + 4..e + 8].copy_from_slice(&off.to_be_bytes());
        }
    }
    let addr = (0x8180_0000 - fst_max.max(fst_size)) & !0x1F;
    let _ = mem.write_bytes(addr, &fst);
    let _ = mem.write_u32(0x8000_0034, addr);
    let _ = mem.write_u32(0x8000_0038, addr);
    let _ = mem.write_u32(0x8000_003C, fst_max);
    let _ = mem.write_u32(0x8000_00F4, 0);
    log::info!(
        "[boot] TGC at disc 0x{start:08X}: {} files, file offsets +0x{shift:X}, FST at 0x{addr:08X}",
        n.saturating_sub(1)
    );
}

/// Start `name` in a fresh game process and end this one.
fn reboot_into(mem: &MemoryManager, name: &str) -> ! {
    let mut keep = Vec::new();
    for &(addr, len) in KEEP {
        keep.extend(mem.read_bytes(addr, len as usize).unwrap_or_else(|_| vec![0; len as usize]));
    }
    let ram = std::env::temp_dir().join(format!("gcrecomp-boot-{}.bin", std::process::id()));
    let _ = std::fs::write(&ram, keep);
    let exe = std::env::current_exe().expect("own path");
    log::info!("[boot] booting {name}: restarting the game with it");
    let r = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env("GCRECOMP_BOOT", name)
        .env("GCRECOMP_BOOT_RAM", &ram)
        .env("GCRECOMP_ISO", crate::disc::path().unwrap_or_default())
        .spawn();
    if let Err(e) = r {
        log::error!("[boot] can't start {name}: {e}");
    }
    std::process::exit(0);
}

/// __TgcExec(DVDFileInfo* tgc, ...): the TGC library boots the program in an
/// open .tgc file. Run its recompiled version instead.
fn tgc_exec(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let start = mem.read_u32(ctx.gpr[3] + 0x30).unwrap_or(0);
    let Some((name, _, _)) = disc_files().into_iter().find(|f| f.1 == start) else {
        log::error!("[boot] __TgcExec: no file at disc 0x{start:08X}");
        return false;
    };
    if !recompiled::PROGRAMS.iter().any(|p| p.name.eq_ignore_ascii_case(&name)) {
        log::error!("[boot] {name} wasn't recompiled into this build (recompile the game in GCRecomp Studio)");
        return false;
    }
    // The real code packs arguments first; let it, then take over at the jump.
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).replace(name);
    false
}

static PENDING: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The TGC library's final jump into its loader (`Run(0x81300000)`): boot the
/// pending program.
fn run_loader(_ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    match pending {
        Some(name) => reboot_into(mem, &name),
        None => false,
    }
}

/// PrepareExec: the console-side shutdown before a boot (stop audio, run the
/// SDK reset callbacks, reset the drive). The new program gets a fresh process,
/// so there is nothing to shut down; the reset callbacks would wait forever on
/// hardware handshakes that aren't emulated.
fn prepare_exec(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

pub fn install(h: &mut std::collections::HashMap<&'static str, gcrecomp_core::runtime::hle::HookFn>) {
    h.insert("__TgcExec", tgc_exec);
    h.insert("PrepareExec", prepare_exec);
    h.insert("ICFlashInvalidate", run_loader);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_nested_fst() {
        // root(3 entries: root, dir "d" ending at 3, file "f" in d)
        let mut fst = vec![0u8; 3 * 12];
        fst[0] = 1;
        fst[8..12].copy_from_slice(&3u32.to_be_bytes());
        fst[12] = 1;
        fst[12..16].copy_from_slice(&(0x0100_0000u32).to_be_bytes()); // dir, name at 0
        fst[20..24].copy_from_slice(&3u32.to_be_bytes());
        fst[24..28].copy_from_slice(&2u32.to_be_bytes()); // file, name at 2
        fst[28..32].copy_from_slice(&0x1000u32.to_be_bytes());
        fst[32..36].copy_from_slice(&0x20u32.to_be_bytes());
        fst.extend_from_slice(b"d\0f\0");
        assert_eq!(fst_files(&fst), vec![("d/f".to_string(), 0x1000, 0x20)]);
    }
}

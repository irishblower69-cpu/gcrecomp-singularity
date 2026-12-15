//! Memory card in slot A (a 251-block card), backed by host files; slot B is
//! empty.
//!
//! The SDK's CARD API is replaced, synchronous and asynchronous forms alike
//! (CARDMount[Async], CARDCreate[Async], CARDRead[Async], ...). Card files are
//! stored as Dolphin-compatible `.gci` files (0x40-byte directory entry +
//! data), one per card file, so saves move freely between this port and
//! Dolphin. Async calls complete at once; their callbacks run at the next
//! interrupt point, and CARDGetResultCode reports the result.
//!
//! Save folder: `GCRECOMP_SAVE_DIR`, else `saves/<GAME ID>/card_a` next to the
//! executable, created at startup.

use gcrecomp_core::runtime::context::CpuContext;
use gcrecomp_core::runtime::memory::MemoryManager;
use gcrecomp_core::runtime::ppc::{r32, r8, w16, w32, w8};
use std::path::PathBuf;
use std::sync::Mutex;

// CARD result codes (SDK card.h).
const READY: i32 = 0;
const NOCARD: i32 = -3;
const NOFILE: i32 = -4;
const EXIST: i32 = -7;
const INSSPACE: i32 = -9;
const LIMIT: i32 = -11;
const NAMETOOLONG: i32 = -12;

const SECTOR: u32 = 8192;
/// A "Memory Card 251": 256 blocks of which 5 are system blocks.
const USER_BLOCKS: u32 = 251;
const MEM_SIZE_MBIT: u32 = 16;
const MAX_FILES: usize = 127;

struct CardFile {
    name: [u8; 32],
    game: [u8; 4],
    maker: [u8; 2],
    banner_format: u8,
    time: u32,
    icon_addr: u32,
    icon_format: u16,
    icon_speed: u16,
    permission: u8,
    copy_times: u8,
    comment_addr: u32,
    data: Vec<u8>,
    /// File name in the save folder.
    disk: String,
}

impl CardFile {
    fn name_str(&self) -> String {
        let n = self.name.iter().position(|&b| b == 0).unwrap_or(32);
        String::from_utf8_lossy(&self.name[..n]).into_owned()
    }

    fn blocks(&self) -> u32 {
        (self.data.len() as u32).div_ceil(SECTOR)
    }

    /// The 0x40-byte GameCube directory entry, as stored at the start of a .gci.
    fn dir_entry(&self, first_block: u16) -> [u8; 0x40] {
        let mut d = [0u8; 0x40];
        d[0..4].copy_from_slice(&self.game);
        d[4..6].copy_from_slice(&self.maker);
        d[6] = 0xFF;
        d[7] = self.banner_format;
        d[8..0x28].copy_from_slice(&self.name);
        d[0x28..0x2C].copy_from_slice(&self.time.to_be_bytes());
        d[0x2C..0x30].copy_from_slice(&self.icon_addr.to_be_bytes());
        d[0x30..0x32].copy_from_slice(&self.icon_format.to_be_bytes());
        d[0x32..0x34].copy_from_slice(&self.icon_speed.to_be_bytes());
        d[0x34] = self.permission;
        d[0x35] = self.copy_times;
        d[0x36..0x38].copy_from_slice(&first_block.to_be_bytes());
        d[0x38..0x3A].copy_from_slice(&(self.blocks() as u16).to_be_bytes());
        d[0x3A..0x3C].copy_from_slice(&[0xFF, 0xFF]);
        d[0x3C..0x40].copy_from_slice(&self.comment_addr.to_be_bytes());
        d
    }

    fn from_gci(bytes: &[u8], disk: String) -> Option<Self> {
        if bytes.len() < 0x40 {
            return None;
        }
        let be32 = |o: usize| u32::from_be_bytes(bytes[o..o + 4].try_into().unwrap());
        let be16 = |o: usize| u16::from_be_bytes(bytes[o..o + 2].try_into().unwrap());
        let blocks = be16(0x38) as usize;
        let len = (blocks * SECTOR as usize).min(bytes.len() - 0x40);
        Some(Self {
            game: bytes[0..4].try_into().unwrap(),
            maker: bytes[4..6].try_into().unwrap(),
            banner_format: bytes[7],
            name: bytes[8..0x28].try_into().unwrap(),
            time: be32(0x28),
            icon_addr: be32(0x2C),
            icon_format: be16(0x30),
            icon_speed: be16(0x32),
            permission: bytes[0x34],
            copy_times: bytes[0x35],
            comment_addr: be32(0x3C),
            data: bytes[0x40..0x40 + len].to_vec(),
            disk,
        })
    }
}

struct Card {
    /// Save folder of .gci files; None = in memory only.
    dir: Option<PathBuf>,
    /// A whole-card image (Dolphin .raw) used instead of the folder, if present.
    raw: Option<PathBuf>,
    files: Vec<Option<CardFile>>,
    /// Running total for CARDGetXferredBytes (progress bars).
    xferred: u32,
}

/// Dolphin-style memory card image for this game: `saves/<ID>/card_a.raw`
/// (or `GCRECOMP_CARD_RAW`).
fn raw_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("GCRECOMP_CARD_RAW") {
        return Some(PathBuf::from(p));
    }
    let p = save_dir().parent()?.join("card_a.raw");
    p.is_file().then_some(p)
}

impl Card {
    fn open() -> Self {
        let dir = save_dir();
        let _ = std::fs::create_dir_all(&dir);
        let raw = raw_path();
        let images: Vec<(String, Vec<u8>)> = match &raw {
            Some(r) => crate::rawcard::read_files(&std::fs::read(r).unwrap_or_default())
                .into_iter()
                .enumerate()
                .map(|(i, g)| (format!("raw{i}"), g))
                .collect(),
            None => export(),
        };
        let dir = Some(dir);
        let mut files: Vec<Option<CardFile>> = (0..MAX_FILES).map(|_| None).collect();
        let mut slot = 0;
        for (disk, bytes) in images.into_iter().take(MAX_FILES) {
            if let Some(f) = CardFile::from_gci(&bytes, disk) {
                log::info!("[card] loaded {} ({} blocks)", f.name_str(), f.blocks());
                files[slot] = Some(f);
                slot += 1;
            }
        }
        match (&raw, &dir) {
            (Some(r), _) => log::info!("[card] slot A: {slot} file(s) in card image {}", r.display()),
            (None, Some(d)) => log::info!("[card] slot A: {} file(s) in {}", slot, d.display()),
            (None, None) => log::info!("[card] slot A: {slot} file(s) (not saved)"),
        }
        Self {
            dir,
            raw,
            files,
            xferred: 0,
        }
    }

    /// Rewrite the whole card image (raw mode).
    fn write_raw(&self, path: &PathBuf) {
        let old = std::fs::read(path).ok();
        let size = old.as_deref().map_or(MEM_SIZE_MBIT as u16, crate::rawcard::size_mbit);
        let files: Vec<Option<Vec<u8>>> = self
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| {
                f.as_ref().map(|f| {
                    let mut g = f.dir_entry(5 + i as u16).to_vec();
                    g.extend_from_slice(&f.data);
                    g
                })
            })
            .collect();
        let img = crate::rawcard::write_image(old.as_deref(), size, &files);
        if let Err(e) = std::fs::write(path, img) {
            log::warn!("[card] writing {}: {e}", path.display());
        }
    }

    fn used_blocks(&self) -> u32 {
        self.files.iter().flatten().map(|f| f.blocks()).sum()
    }

    fn find(&self, name: &[u8; 32], game: [u8; 4], maker: [u8; 2]) -> Option<usize> {
        self.files.iter().position(|f| {
            f.as_ref()
                .is_some_and(|f| names_equal(&f.name, name) && f.game == game && f.maker == maker)
        })
    }

    fn persist(&self, no: usize) {
        if let Some(r) = &self.raw {
            return self.write_raw(r);
        }
        if let Some(f) = &self.files[no] {
            let mut out = f.dir_entry(5 + no as u16).to_vec();
            out.extend_from_slice(&f.data);
            let Some(dir) = &self.dir else { return };
            if let Err(e) = std::fs::write(dir.join(&f.disk), out) {
                log::warn!("[card] writing {}: {e}", f.disk);
            }
        }
    }

    fn remove(&mut self, no: usize) {
        if let Some(f) = self.files[no].take() {
            if let Some(r) = &self.raw {
                self.write_raw(&r.clone());
            } else if let Some(dir) = &self.dir {
                let _ = std::fs::remove_file(dir.join(&f.disk));
            }
            log::info!("[card] deleted {}", f.name_str());
        }
    }

    /// Unique save-folder name for a card file, Dolphin-style `MAKER-GAME-name.gci`.
    fn disk_name(&self, f: &CardFile) -> String {
        let clean: String = f
            .name_str()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || "-_.~ ".contains(c) { c } else { '_' })
            .collect();
        let base = format!(
            "{}-{}-{}",
            String::from_utf8_lossy(&f.maker),
            String::from_utf8_lossy(&f.game),
            clean
        );
        let mut name = format!("{base}.gci");
        let mut n = 1;
        while self.files.iter().flatten().any(|o| o.disk == name) {
            n += 1;
            name = format!("{base}_{n}.gci");
        }
        name
    }
}

/// Save folder: `GCRECOMP_SAVE_DIR`, else `saves/<GAME ID>/card_a` next to
/// the executable.
pub fn save_dir() -> PathBuf {
    std::env::var_os("GCRECOMP_SAVE_DIR").map(PathBuf::from).unwrap_or_else(|| {
        let id = crate::disc::game_id().unwrap_or_else(|| "GAME".into());
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("saves")))
            .unwrap_or_else(|| PathBuf::from("saves"))
            .join(id)
            .join("card_a")
    })
}

/// Create the save folder (with a short note) before the game starts, and
/// load the card, so the first save never fails on a missing folder.
pub fn prepare() {
    let dir = save_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        log::error!("[card] can't create save folder {}: {e}", dir.display());
        return;
    }
    if let Some(parent) = dir.parent() {
        let note = parent.join("README.txt");
        if !note.exists() {
            let _ = std::fs::write(
                note,
                "Memory card saves for this game.\r\n\r\n\
                 card_a\\*.gci   one file per save, in Dolphin's GCI format: copy them to\r\n\
                 \x20              Dolphin's GC\\<region>\\Card A folder (GCI folder mode), or\r\n\
                 \x20              copy .gci files exported from Dolphin here.\r\n",
            );
        }
    }
    with_card(|_| ());
}

/// The card's .gci files as (file name, bytes), in slot order (name order).
pub fn export() -> Vec<(String, Vec<u8>)> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(save_dir())
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.sort();
    entries
        .into_iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("gci"))
        .filter_map(|p| {
            let name = p.file_name()?.to_string_lossy().into_owned();
            Some((name, std::fs::read(&p).ok()?))
        })
        .collect()
}

fn names_equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    for i in 0..32 {
        if a[i] != b[i] {
            return false;
        }
        if a[i] == 0 {
            return true;
        }
    }
    true
}

static CARD: Mutex<Option<Card>> = Mutex::new(None);

fn with_card<T>(f: impl FnOnce(&mut Card) -> T) -> T {
    let mut g = CARD.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Card::open))
}

fn read_name(mem: &MemoryManager, a: u32) -> ([u8; 32], usize) {
    let mut n = [0u8; 32];
    let mut len = 0;
    while len < 64 {
        let b = r8(mem, a + len as u32) as u8;
        if b == 0 {
            break;
        }
        if len < 32 {
            n[len] = b;
        }
        len += 1;
    }
    (n, len)
}

fn copy_out(mem: &mut MemoryManager, a: u32, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        w8(mem, a + i as u32, b as u32);
    }
}

/// The current disc's game code and maker code (disc header in low RAM).
fn disc_id(mem: &MemoryManager) -> ([u8; 4], [u8; 2]) {
    let g = r32(mem, 0x8000_0000).to_be_bytes();
    let m = (r32(mem, 0x8000_0004) >> 16) as u16;
    (g, m.to_be_bytes())
}

/// CARD time: seconds since 2000-01-01.
fn card_time() -> u32 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    unix.saturating_sub(946_684_800) as u32
}

fn ret(ctx: &mut CpuContext, v: i32) -> bool {
    ctx.gpr[3] = v as u32;
    true
}

fn chan_ok(ctx: &CpuContext) -> bool {
    ctx.gpr[3] == 0
}

/// Write `CARDFileInfo` {chan, fileNo, offset, length, iBlock}.
fn write_info(mem: &mut MemoryManager, info: u32, chan: u32, no: usize, len: u32) {
    w32(mem, info, chan);
    w32(mem, info + 4, no as u32);
    w32(mem, info + 8, 0);
    w32(mem, info + 12, len);
    w16(mem, info + 16, 5 + no as u32);
}

// --- SDK CARD API -------------------------------------------------------

fn card_init(_ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    with_card(|_| ());
    true
}

/// CARDProbe(chan): card present in slot A.
fn card_probe(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    let present = chan_ok(ctx);
    ret(ctx, present as i32)
}

/// CARDProbeEx(chan, *memSize, *sectorSize)
fn card_probe_ex(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    if ctx.gpr[4] != 0 {
        w32(mem, ctx.gpr[4], MEM_SIZE_MBIT);
    }
    if ctx.gpr[5] != 0 {
        w32(mem, ctx.gpr[5], SECTOR);
    }
    ret(ctx, READY)
}

/// CARDMount / CARDCheck / CARDUnmount: always fine for slot A.
fn card_ready(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    let r = if chan_ok(ctx) { READY } else { NOCARD };
    if r == READY {
        with_card(|_| ());
    }
    ret(ctx, r)
}

/// CARDFormat(chan): erase everything.
fn card_format(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    with_card(|c| (0..MAX_FILES).for_each(|i| c.remove(i)));
    ret(ctx, READY)
}

/// CARDGetSectorSize(chan, *size)
fn card_get_sector_size(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    w32(mem, ctx.gpr[4], SECTOR);
    ret(ctx, READY)
}

fn free_blocks(card: &Card) -> (u32, u32) {
    let bytes = USER_BLOCKS.saturating_sub(card.used_blocks()) * SECTOR;
    let files = card.files.iter().filter(|f| f.is_none()).count() as u32;
    (bytes, files)
}

/// CARDFreeBlocks(chan, *byteNotUsed, *filesNotUsed)
fn card_free_blocks(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    log::debug!(target: "game::card", "[card] card_free_blocks r3={:#x} r4={:#x}", ctx.gpr[3], ctx.gpr[4]);
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let (bytes, files) = with_card(|c| free_blocks(c));
    if ctx.gpr[4] != 0 {
        w32(mem, ctx.gpr[4], bytes);
    }
    if ctx.gpr[5] != 0 {
        w32(mem, ctx.gpr[5], files);
    }
    ret(ctx, READY)
}

/// CARDGetSerialNo(chan, u64* serial): a fixed serial for this card.
fn card_get_serial_no(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    w32(mem, ctx.gpr[4], 0x4743_5243); // "GCRC"
    w32(mem, ctx.gpr[4] + 4, 0x0000_0001);
    ret(ctx, READY)
}

fn card_get_xferred_bytes(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    let x = with_card(|c| c.xferred);
    ret(ctx, x as i32)
}

/// CARDGetStatus(chan, fileNo, CARDStat*), including the icon/banner offsets
/// the SDK derives from the formats.
fn card_get_status(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (no, st) = (ctx.gpr[4] as usize, ctx.gpr[5]);
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let r = with_card(|c| {
        let Some(f) = c.files.get(no).and_then(|f| f.as_ref()) else {
            return NOFILE;
        };
        copy_out(mem, st, &f.name);
        w32(mem, st + 0x20, f.data.len() as u32);
        w32(mem, st + 0x24, f.time);
        copy_out(mem, st + 0x28, &f.game);
        copy_out(mem, st + 0x2C, &f.maker);
        let (mut banner, mut icon_fmt, mut speed, mut off) =
            (f.banner_format, f.icon_format, f.icon_speed, f.icon_addr);
        if off == 0xFFFF_FFFF {
            (banner, icon_fmt, speed, off) = (0, 0, 0, 0);
        }
        w8(mem, st + 0x2E, banner as u32);
        w8(mem, st + 0x2F, 0);
        w32(mem, st + 0x30, f.icon_addr);
        w16(mem, st + 0x34, icon_fmt as u32);
        w16(mem, st + 0x36, speed as u32);
        w32(mem, st + 0x38, f.comment_addr);
        update_icon_offsets(mem, st, banner, icon_fmt, off);
        READY
    });
    ret(ctx, r)
}

/// __CARDUpdateIconOffsets: fill the stat's banner/icon/data offsets from the
/// formats, starting at the icon address (C8 = 1, RGB5A3 = 2).
fn update_icon_offsets(mem: &mut MemoryManager, st: u32, banner: u8, icon_fmt: u16, mut off: u32) {
    let none = 0xFFFF_FFFFu32;
    match banner & 3 {
        1 => {
            w32(mem, st + 0x3C, off);
            off += 96 * 32;
            w32(mem, st + 0x40, off);
            off += 2 * 256;
        }
        2 => {
            w32(mem, st + 0x3C, off);
            off += 2 * 96 * 32;
            w32(mem, st + 0x40, none);
        }
        _ => {
            w32(mem, st + 0x3C, none);
            w32(mem, st + 0x40, none);
        }
    }
    let mut tlut = false;
    for i in 0..8u32 {
        let a = st + 0x44 + i * 4;
        match (icon_fmt >> (2 * i)) & 3 {
            1 => {
                w32(mem, a, off);
                off += 32 * 32;
                tlut = true;
            }
            2 => {
                w32(mem, a, off);
                off += 2 * 32 * 32;
            }
            _ => w32(mem, a, none),
        }
    }
    if tlut {
        w32(mem, st + 0x64, off);
        off += 2 * 256;
    } else {
        w32(mem, st + 0x64, none);
    }
    w32(mem, st + 0x68, off);
}

/// CARDSetStatus(chan, fileNo, CARDStat*)
fn card_set_status(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    log::debug!(target: "game::card", "[card] card_set_status r3={:#x} r4={:#x}", ctx.gpr[3], ctx.gpr[4]);
    let (no, st) = (ctx.gpr[4] as usize, ctx.gpr[5]);
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let r = with_card(|c| {
        let Some(f) = c.files.get_mut(no).and_then(|f| f.as_mut()) else {
            return NOFILE;
        };
        f.banner_format = r8(mem, st + 0x2E) as u8;
        f.icon_addr = r32(mem, st + 0x30);
        f.icon_format = (r32(mem, st + 0x34) >> 16) as u16;
        f.icon_speed = r32(mem, st + 0x34) as u16;
        f.comment_addr = r32(mem, st + 0x38);
        f.time = card_time();
        // Like the SDK, hand the derived offsets back in the caller's stat.
        let (mut banner, mut icon_fmt, mut off) = (f.banner_format, f.icon_format, f.icon_addr);
        if off == 0xFFFF_FFFF {
            (banner, icon_fmt, off) = (0, 0, 0);
        }
        w32(mem, st + 0x24, f.time);
        update_icon_offsets(mem, st, banner, icon_fmt, off);
        c.persist(no);
        READY
    });
    ret(ctx, r)
}

/// CARDCreate(chan, name, size, CARDFileInfo*)
fn card_create(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (name_a, size, info) = (ctx.gpr[4], ctx.gpr[5], ctx.gpr[6]);
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let (name, len) = read_name(mem, name_a);
    if len >= 32 {
        return ret(ctx, NAMETOOLONG);
    }
    let (game, maker) = disc_id(mem);
    let r = with_card(|c| {
        if c.find(&name, game, maker).is_some() {
            return EXIST;
        }
        let blocks = size.div_ceil(SECTOR);
        let Some(no) = c.files.iter().position(|f| f.is_none()) else {
            return INSSPACE;
        };
        if c.used_blocks() + blocks > USER_BLOCKS {
            return INSSPACE;
        }
        let mut f = CardFile {
            name,
            game,
            maker,
            banner_format: 0,
            time: card_time(),
            icon_addr: 0xFFFF_FFFF,
            icon_format: 0,
            icon_speed: 0,
            permission: 0x04, // CARD_ATTR_PUBLIC
            copy_times: 0,
            comment_addr: 0xFFFF_FFFF,
            data: vec![0; (blocks * SECTOR) as usize],
            disk: String::new(),
        };
        f.disk = c.disk_name(&f);
        log::info!("[card] created {} ({blocks} blocks)", f.name_str());
        c.files[no] = Some(f);
        c.persist(no);
        write_info(mem, info, 0, no, blocks * SECTOR);
        READY
    });
    ret(ctx, r)
}

/// CARDOpen(chan, name, CARDFileInfo*)
fn card_open(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    log::debug!(target: "game::card", "[card] card_open r3={:#x} r4={:#x}", ctx.gpr[3], ctx.gpr[4]);
    let (name_a, info) = (ctx.gpr[4], ctx.gpr[5]);
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let (name, _) = read_name(mem, name_a);
    let (game, maker) = disc_id(mem);
    let r = with_card(|c| match c.find(&name, game, maker) {
        Some(no) => {
            let len = c.files[no].as_ref().unwrap().data.len() as u32;
            write_info(mem, info, 0, no, len);
            READY
        }
        None => NOFILE,
    });
    ret(ctx, r)
}

/// CARDFastOpen(chan, fileNo, CARDFileInfo*)
fn card_fast_open(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let (no, info) = (ctx.gpr[4] as usize, ctx.gpr[5]);
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let r = with_card(|c| match c.files.get(no).and_then(|f| f.as_ref()) {
        Some(f) => {
            write_info(mem, info, 0, no, f.data.len() as u32);
            READY
        }
        None => NOFILE,
    });
    ret(ctx, r)
}

/// CARDClose(CARDFileInfo*)
fn card_close(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    log::debug!(target: "game::card", "[card] card_close r3={:#x} r4={:#x}", ctx.gpr[3], ctx.gpr[4]);
    w32(mem, ctx.gpr[3], 0xFFFF_FFFF);
    ret(ctx, READY)
}

/// CARDRead(CARDFileInfo*, buf, len, offset) / CARDWrite(...)
fn card_rw(ctx: &mut CpuContext, mem: &mut MemoryManager, write: bool) -> bool {
    log::debug!(target: "game::card", "[card] card_rw r3={:#x} r4={:#x}", ctx.gpr[3], ctx.gpr[4]);
    let (info, buf, len, off) = (ctx.gpr[3], ctx.gpr[4], ctx.gpr[5], ctx.gpr[6]);
    let no = r32(mem, info + 4) as usize;
    let r = with_card(|c| {
        let Some(f) = c.files.get_mut(no).and_then(|f| f.as_mut()) else {
            return NOFILE;
        };
        let (off, len) = (off as usize, len as usize);
        if off + len > f.data.len() {
            return LIMIT;
        }
        if write {
            for i in 0..len {
                f.data[off + i] = r8(mem, buf + i as u32) as u8;
            }
            f.time = card_time();
            c.persist(no);
        } else {
            copy_out(mem, buf, &f.data[off..off + len]);
        }
        c.xferred = c.xferred.wrapping_add(len as u32);
        READY
    });
    ret(ctx, r)
}

fn card_read(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    card_rw(ctx, mem, false)
}

fn card_write(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    card_rw(ctx, mem, true)
}

/// CARDRename(chan, old, new)
fn card_rename(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    log::debug!(target: "game::card", "[card] card_rename r3={:#x} r4={:#x}", ctx.gpr[3], ctx.gpr[4]);
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let (old, _) = read_name(mem, ctx.gpr[4]);
    let (new, len) = read_name(mem, ctx.gpr[5]);
    if len >= 32 {
        return ret(ctx, NAMETOOLONG);
    }
    let (game, maker) = disc_id(mem);
    let r = with_card(|c| {
        let Some(no) = c.find(&old, game, maker) else {
            return NOFILE;
        };
        if c.find(&new, game, maker).is_some() {
            return EXIST;
        }
        let old_disk = c.files[no].as_ref().unwrap().disk.clone();
        let mut f = c.files[no].take().unwrap();
        f.name = new;
        f.disk = c.disk_name(&f);
        if let Some(dir) = &c.dir {
            let _ = std::fs::remove_file(dir.join(&old_disk));
        }
        c.files[no] = Some(f);
        c.persist(no);
        READY
    });
    ret(ctx, r)
}

/// CARDFastDelete(chan, fileNo)
fn card_fast_delete(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    log::debug!(target: "game::card", "[card] card_fast_delete r3={:#x} r4={:#x}", ctx.gpr[3], ctx.gpr[4]);
    let no = ctx.gpr[4] as usize;
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let r = with_card(|c| {
        if c.files.get(no).is_some_and(|f| f.is_some()) {
            c.remove(no);
            READY
        } else {
            NOFILE
        }
    });
    ret(ctx, r)
}

/// CARDDelete(chan, name)
fn card_delete(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let (name, _) = read_name(mem, ctx.gpr[4]);
    let (game, maker) = disc_id(mem);
    let r = with_card(|c| match c.find(&name, game, maker) {
        Some(no) => {
            c.remove(no);
            READY
        }
        None => NOFILE,
    });
    ret(ctx, r)
}


// --- Result codes, async forms, misc ------------------------------------------

/// Last result per channel, for CARDGetResultCode.
static RESULT: [std::sync::atomic::AtomicI32; 2] =
    [std::sync::atomic::AtomicI32::new(NOCARD), std::sync::atomic::AtomicI32::new(NOCARD)];

fn set_result(chan: u32, r: i32) {
    if let Some(s) = RESULT.get(chan as usize) {
        s.store(r, std::sync::atomic::Ordering::Relaxed);
    }
}

/// CARDGetResultCode(chan)
fn card_get_result_code(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    let r = RESULT
        .get(ctx.gpr[3] as usize)
        .map_or(NOCARD, |s| s.load(std::sync::atomic::Ordering::Relaxed));
    ret(ctx, r)
}

/// Run the synchronous form, then complete like the SDK's async form: an
/// error is returned at once with no callback; success returns READY and the
/// callback(chan, result) follows at the next interrupt point.
fn run_async(
    ctx: &mut CpuContext,
    mem: &mut MemoryManager,
    sync: fn(&mut CpuContext, &mut MemoryManager) -> bool,
    chan: u32,
    cb: u32,
) -> bool {
    sync(ctx, mem);
    let r = ctx.gpr[3] as i32;
    set_result(chan, r);
    if r == READY && cb != 0 {
        crate::irq::raise(crate::irq::Pending {
            callback: cb,
            r3: chan,
            r4: READY as u32,
            before: None,
        });
    }
    true
}

macro_rules! async_form {
    ($name:ident, $sync:ident, chan = $chan:expr, cb = $cb:literal) => {
        fn $name(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
            let cb = ctx.gpr[$cb];
            #[allow(clippy::redundant_closure_call)]
            let chan = ($chan)(&*ctx, &*mem);
            run_async(ctx, mem, $sync, chan, cb)
        }
    };
}

fn chan_r3(ctx: &CpuContext, _mem: &MemoryManager) -> u32 {
    ctx.gpr[3]
}

fn chan_of_info(ctx: &CpuContext, mem: &MemoryManager) -> u32 {
    r32(mem, ctx.gpr[3])
}

/// Sync forms that record their result for CARDGetResultCode.
fn with_result(
    ctx: &mut CpuContext,
    mem: &mut MemoryManager,
    sync: fn(&mut CpuContext, &mut MemoryManager) -> bool,
    chan: u32,
) -> bool {
    sync(ctx, mem);
    set_result(chan, ctx.gpr[3] as i32);
    true
}

fn card_mount(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    let chan = ctx.gpr[3];
    with_result(ctx, mem, card_ready, chan)
}

/// CARDCheckEx(chan, s32* xferBytes)
fn card_check_ex(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if ctx.gpr[4] != 0 {
        w32(mem, ctx.gpr[4], 0);
    }
    let chan = ctx.gpr[3];
    with_result(ctx, mem, card_ready, chan)
}

async_form!(card_mount_async, card_ready, chan = chan_r3, cb = 6);
async_form!(card_check_async, card_ready, chan = chan_r3, cb = 4);
async_form!(card_check_ex_async, card_check_ex, chan = chan_r3, cb = 5);
async_form!(card_format_async, card_format, chan = chan_r3, cb = 4);
async_form!(card_create_async, card_create, chan = chan_r3, cb = 7);
async_form!(card_read_async, card_read, chan = chan_of_info, cb = 7);
async_form!(card_write_async, card_write, chan = chan_of_info, cb = 7);
async_form!(card_delete_async, card_delete, chan = chan_r3, cb = 5);
async_form!(card_fast_delete_async, card_fast_delete, chan = chan_r3, cb = 5);
async_form!(card_set_status_async, card_set_status, chan = chan_r3, cb = 6);
async_form!(card_rename_async, card_rename, chan = chan_r3, cb = 6);

/// CARDGetEncoding(chan, u16* encode): ANSI.
fn card_get_encoding(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    w16(mem, ctx.gpr[4], 0);
    ret(ctx, READY)
}

/// CARDGetMemSize(chan, u16* size): megabits.
fn card_get_mem_size(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    w16(mem, ctx.gpr[4], MEM_SIZE_MBIT);
    ret(ctx, READY)
}

/// CARDGetAttributes(chan, fileNo, u8* attr)
fn card_get_attributes(ctx: &mut CpuContext, mem: &mut MemoryManager) -> bool {
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let (no, out) = (ctx.gpr[4] as usize, ctx.gpr[5]);
    let r = with_card(|c| match c.files.get(no).and_then(|f| f.as_ref()) {
        Some(f) => {
            w8(mem, out, f.permission as u32);
            READY
        }
        None => NOFILE,
    });
    ret(ctx, r)
}

/// CARDSetAttributes(chan, fileNo, u8 attr)
fn card_set_attributes(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    if !chan_ok(ctx) {
        return ret(ctx, NOCARD);
    }
    let (no, attr) = (ctx.gpr[4] as usize, ctx.gpr[5] as u8);
    let r = with_card(|c| match c.files.get_mut(no).and_then(|f| f.as_mut()) {
        Some(f) => {
            f.permission = attr;
            c.persist(no);
            READY
        }
        None => NOFILE,
    });
    ret(ctx, r)
}

/// CARDSetFastMode / CARDGetFastMode: fast mode on (returns the old/current mode).
fn card_fast_mode(ctx: &mut CpuContext, _mem: &mut MemoryManager) -> bool {
    ret(ctx, 1)
}

pub fn install(h: &mut std::collections::HashMap<&'static str, gcrecomp_core::runtime::hle::HookFn>) {
    if std::env::var("GCRECOMP_NO_CARD").is_ok() {
        return;
    }
    h.insert("CARDInit", card_init);
    h.insert("CARDProbe", card_probe);
    h.insert("CARDProbeEx", card_probe_ex);
    h.insert("CARDMount", card_mount);
    h.insert("CARDMountAsync", card_mount_async);
    h.insert("CARDCheck", card_mount);
    h.insert("CARDCheckAsync", card_check_async);
    h.insert("CARDCheckEx", card_check_ex);
    h.insert("CARDCheckExAsync", card_check_ex_async);
    h.insert("CARDUnmount", card_ready);
    h.insert("CARDFormat", card_format);
    h.insert("CARDFormatAsync", card_format_async);
    h.insert("CARDGetResultCode", card_get_result_code);
    h.insert("CARDGetSectorSize", card_get_sector_size);
    h.insert("CARDGetEncoding", card_get_encoding);
    h.insert("CARDGetMemSize", card_get_mem_size);
    h.insert("CARDFreeBlocks", card_free_blocks);
    h.insert("CARDGetSerialNo", card_get_serial_no);
    h.insert("CARDGetXferredBytes", card_get_xferred_bytes);
    h.insert("CARDGetStatus", card_get_status);
    h.insert("CARDSetStatus", card_set_status);
    h.insert("CARDSetStatusAsync", card_set_status_async);
    h.insert("CARDGetAttributes", card_get_attributes);
    h.insert("CARDSetAttributes", card_set_attributes);
    h.insert("CARDCreate", card_create);
    h.insert("CARDCreateAsync", card_create_async);
    h.insert("CARDOpen", card_open);
    h.insert("CARDFastOpen", card_fast_open);
    h.insert("CARDClose", card_close);
    h.insert("CARDRead", card_read);
    h.insert("CARDReadAsync", card_read_async);
    h.insert("CARDWrite", card_write);
    h.insert("CARDWriteAsync", card_write_async);
    h.insert("CARDRename", card_rename);
    h.insert("CARDRenameAsync", card_rename_async);
    h.insert("CARDFastDelete", card_fast_delete);
    h.insert("CARDFastDeleteAsync", card_fast_delete_async);
    h.insert("CARDDelete", card_delete);
    h.insert("CARDDeleteAsync", card_delete_async);
    h.insert("CARDSetFastMode", card_fast_mode);
    h.insert("CARDGetFastMode", card_fast_mode);
}

//! Whole memory-card images (Dolphin's `MemoryCardA.USA.raw`): the GameCube
//! card file system — header (block 0), directory (blocks 1-2, two copies),
//! block allocation table (blocks 3-4, two copies), file data from block 5.
//!
//! Files are exchanged as GCI images (0x40-byte directory entry + data), the
//! same form the `.gci` folder uses, so the card layer doesn't care which
//! storage is behind it.

const BLOCK: usize = 0x2000;
const DIR_ENTRIES: usize = 127;
const FIRST_USER_BLOCK: u16 = 5;

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}

/// The card checksum pair over big-endian 16-bit words.
fn checksums(data: &[u8]) -> (u16, u16) {
    let (mut c, mut i) = (0u16, 0u16);
    for w in data.chunks_exact(2) {
        let w = u16::from_be_bytes([w[0], w[1]]);
        c = c.wrapping_add(w);
        i = i.wrapping_add(w ^ 0xFFFF);
    }
    (if c == 0xFFFF { 0 } else { c }, if i == 0xFFFF { 0 } else { i })
}

fn dir_valid(b: &[u8]) -> bool {
    checksums(&b[..0x1FFC]) == (be16(b, 0x1FFC), be16(b, 0x1FFE))
}

fn bat_valid(b: &[u8]) -> bool {
    checksums(&b[4..BLOCK]) == (be16(b, 0), be16(b, 2))
}

/// Of two copies, the valid one with the newer update counter.
fn current<'a>(a: &'a [u8], b: &'a [u8], valid: fn(&[u8]) -> bool, counter: usize) -> &'a [u8] {
    match (valid(a), valid(b)) {
        (true, true) => {
            if (be16(b, counter) as i16).wrapping_sub(be16(a, counter) as i16) > 0 {
                b
            } else {
                a
            }
        }
        (false, true) => b,
        _ => a,
    }
}

/// Size of a card image in megabits from its header (falls back to file size).
pub fn size_mbit(img: &[u8]) -> u16 {
    let s = if img.len() >= BLOCK { be16(img, 0x22) } else { 0 };
    if s == 0 {
        ((img.len() / (BLOCK * 16)).max(4)) as u16
    } else {
        s
    }
}

/// Every file on the card as a GCI image (entry + data).
pub fn read_files(img: &[u8]) -> Vec<Vec<u8>> {
    if img.len() < 5 * BLOCK {
        return Vec::new();
    }
    let dir = current(&img[BLOCK..2 * BLOCK], &img[2 * BLOCK..3 * BLOCK], dir_valid, 0x1FFA);
    let bat = current(&img[3 * BLOCK..4 * BLOCK], &img[4 * BLOCK..5 * BLOCK], bat_valid, 4);
    let blocks = img.len() / BLOCK;
    let mut out = Vec::new();
    for i in 0..DIR_ENTRIES {
        let e = &dir[i * 0x40..(i + 1) * 0x40];
        if e[0] == 0xFF && e[1] == 0xFF && e[2] == 0xFF && e[3] == 0xFF {
            continue;
        }
        let count = be16(e, 0x38) as usize;
        let mut b = be16(e, 0x36);
        let mut gci = e.to_vec();
        for _ in 0..count {
            let bi = b as usize;
            if bi < FIRST_USER_BLOCK as usize || bi >= blocks {
                break;
            }
            gci.extend_from_slice(&img[bi * BLOCK..(bi + 1) * BLOCK]);
            // BAT map: entry for block n at 0x0A + 2 * (n - 5).
            b = be16(bat, 0x0A + 2 * (bi - FIRST_USER_BLOCK as usize));
        }
        out.push(gci);
    }
    out
}

/// A freshly formatted card header.
fn new_header(size_mbit: u16) -> Vec<u8> {
    let mut h = vec![0xFFu8; BLOCK];
    h[..0x26].fill(0);
    h[..12].copy_from_slice(b"GCRECOMP0001");
    let t = (super_time() as u64).to_be_bytes();
    h[0x0C..0x14].copy_from_slice(&t);
    put16(&mut h, 0x22, size_mbit);
    put16(&mut h, 0x24, 0); // ANSI
    let (c, i) = checksums(&h[..0x1FC]);
    put16(&mut h, 0x1FC, c);
    put16(&mut h, 0x1FE, i);
    h
}

fn super_time() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        .saturating_sub(946_684_800)
        * 40_500_000
}

/// Build a card image holding `files` (GCI images, in directory order),
/// keeping `old`'s header (serial, format time) and bumping update counters.
/// `files[i]` goes in directory entry i (None = empty entry).
pub fn write_image(old: Option<&[u8]>, size_mbit: u16, files: &[Option<Vec<u8>>]) -> Vec<u8> {
    let blocks = size_mbit as usize * 16;
    let mut img = vec![0u8; blocks * BLOCK];
    match old.filter(|o| o.len() >= BLOCK) {
        Some(o) => img[..BLOCK].copy_from_slice(&o[..BLOCK]),
        None => img[..BLOCK].copy_from_slice(&new_header(size_mbit)),
    }
    let (dir_n, bat_n) = old
        .filter(|o| o.len() >= 5 * BLOCK)
        .map(|o| {
            let d = current(&o[BLOCK..2 * BLOCK], &o[2 * BLOCK..3 * BLOCK], dir_valid, 0x1FFA);
            let b = current(&o[3 * BLOCK..4 * BLOCK], &o[4 * BLOCK..5 * BLOCK], bat_valid, 4);
            (be16(d, 0x1FFA), be16(b, 4))
        })
        .unwrap_or((0, 0));
    let mut dir = vec![0xFFu8; BLOCK];
    let mut bat = vec![0u8; BLOCK];
    let mut next = FIRST_USER_BLOCK as usize;
    for (i, f) in files.iter().take(DIR_ENTRIES).enumerate() {
        let Some(f) = f else { continue };
        if f.len() < 0x40 {
            continue;
        }
        let data = &f[0x40..];
        let n = data.len().div_ceil(BLOCK);
        if next + n > blocks {
            log::warn!("[card] raw image full; a file was not written");
            continue;
        }
        let mut e = f[..0x40].to_vec();
        put16(&mut e, 0x36, next as u16);
        put16(&mut e, 0x38, n as u16);
        dir[i * 0x40..(i + 1) * 0x40].copy_from_slice(&e);
        for k in 0..n {
            let b = next + k;
            let src = &data[k * BLOCK..((k + 1) * BLOCK).min(data.len())];
            img[b * BLOCK..b * BLOCK + src.len()].copy_from_slice(src);
            let link = if k + 1 == n { 0xFFFF } else { (b + 1) as u16 };
            put16(&mut bat, 0x0A + 2 * (b - FIRST_USER_BLOCK as usize), link);
        }
        next += n;
    }
    put16(&mut dir, 0x1FFA, dir_n.wrapping_add(1));
    let (c, i) = checksums(&dir[..0x1FFC]);
    put16(&mut dir, 0x1FFC, c);
    put16(&mut dir, 0x1FFE, i);
    put16(&mut bat, 4, bat_n.wrapping_add(1));
    put16(&mut bat, 6, (blocks - next) as u16); // free blocks
    put16(&mut bat, 8, (next.max(FIRST_USER_BLOCK as usize + 1) - 1) as u16); // last allocated
    let (c, i) = checksums(&bat[4..]);
    put16(&mut bat, 0, c);
    put16(&mut bat, 2, i);
    for copy in 0..2 {
        img[(1 + copy) * BLOCK..(2 + copy) * BLOCK].copy_from_slice(&dir);
        img[(3 + copy) * BLOCK..(4 + copy) * BLOCK].copy_from_slice(&bat);
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut gci = vec![0u8; 0x40];
        gci[..4].copy_from_slice(b"GALE");
        gci[4..6].copy_from_slice(b"01");
        gci[8..12].copy_from_slice(b"save");
        gci.extend((0..2 * BLOCK).map(|i| i as u8));
        let img = write_image(None, 16, &[Some(gci.clone())]);
        assert_eq!(img.len(), 16 * 16 * BLOCK);
        let files = read_files(&img);
        assert_eq!(files.len(), 1);
        assert_eq!(&files[0][0x40..], &gci[0x40..]);
        assert_eq!(be16(&files[0], 0x36), 5);
        // Rewrite keeps the header and bumps the counters.
        let img2 = write_image(Some(&img), 16, &files.into_iter().map(Some).collect::<Vec<_>>());
        assert_eq!(&img2[..BLOCK], &img[..BLOCK]);
        assert_eq!(read_files(&img2).len(), 1);
    }
}

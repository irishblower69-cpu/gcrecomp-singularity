//! Disc images. Plain ISO/GCM files are read directly; every other format
//! nod understands (RVZ, WIA, GCZ, CISO, WBFS, NFS, TGC) goes through nod,
//! which presents the decompressed disc as one seekable stream.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

pub enum DiscImage {
    Plain(File),
    Nod(Box<nod::Disc>),
}

/// File extensions the player accepts as disc images.
pub const EXTENSIONS: &[&str] = &["iso", "gcm", "rvz", "wia", "gcz", "ciso", "wbfs", "nfs", "tgc"];

impl DiscImage {
    pub fn open(path: &str) -> Result<Self, String> {
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "iso" || ext == "gcm" {
            return File::open(path).map(DiscImage::Plain).map_err(|e| e.to_string());
        }
        nod::Disc::new(path)
            .map(|d| DiscImage::Nod(Box::new(d)))
            .map_err(|e| e.to_string())
    }

    /// `len` bytes at disc offset `offset`.
    pub fn read(&mut self, offset: u64, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        match self {
            DiscImage::Plain(f) => {
                f.seek(SeekFrom::Start(offset)).ok()?;
                f.read_exact(&mut buf).ok()?;
            }
            DiscImage::Nod(d) => {
                d.seek(SeekFrom::Start(offset)).ok()?;
                d.read_exact(&mut buf).ok()?;
            }
        }
        Some(buf)
    }
}

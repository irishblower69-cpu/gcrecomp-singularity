//! REL modules: code the game loads from the disc at run time with `OSLink`.
//!
//! A REL is relocatable: its branches and address halves are filled in by
//! `OSLink` when the game loads it, at an address only known then. To
//! recompile one ahead of time:
//! 1. it gets a fixed recompile-time ("static") address, and its relocations
//!    are applied there, so its code decodes as it will run (calls into
//!    main.dol get their real targets);
//! 2. its functions are found from that code and its relocations (call
//!    targets, code pointers, tail calls), as decomp-toolkit does for RELs;
//! 3. code generation takes from the relocations what is only known at run
//!    time: an address half pointing into the module is read from the
//!    instruction the game's `OSLink` patched (see `runtime::rel`), and so is
//!    a branch into another module.
//!
//! The format follows the Dolphin SDK's `OSModule.h` / `OSLink.c` (header
//! versions 1-3, relocation types R_PPC_* and R_DOLPHIN_*).

use crate::recompiler::analysis::FunctionMetadata;
use crate::recompiler::codegen::{CodeGenerator, RelCode};
use crate::recompiler::decoder::{DecodedInstruction, Instruction};
use crate::recompiler::parser::DolFile;
use crate::recompiler::pipeline::RecompilationPipeline;
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const R_PPC_NONE: u8 = 0;
pub const R_PPC_ADDR32: u8 = 1;
pub const R_PPC_ADDR24: u8 = 2;
pub const R_PPC_ADDR16: u8 = 3;
pub const R_PPC_ADDR16_LO: u8 = 4;
pub const R_PPC_ADDR16_HI: u8 = 5;
pub const R_PPC_ADDR16_HA: u8 = 6;
pub const R_PPC_ADDR14: u8 = 7;
pub const R_PPC_ADDR14_BRTAKEN: u8 = 8;
pub const R_PPC_ADDR14_BRNTAKEN: u8 = 9;
pub const R_PPC_REL24: u8 = 10;
pub const R_PPC_REL14: u8 = 11;
pub const R_PPC_REL14_BRTAKEN: u8 = 12;
pub const R_PPC_REL14_BRNTAKEN: u8 = 13;
pub const R_DOLPHIN_NOP: u8 = 201;
pub const R_DOLPHIN_SECTION: u8 = 202;
pub const R_DOLPHIN_END: u8 = 203;
pub const R_DOLPHIN_MRKREF: u8 = 204;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Section {
    /// File offset (0 for bss).
    pub offset: u32,
    pub size: u32,
    pub exec: bool,
}

impl Section {
    pub fn is_bss(&self) -> bool {
        self.offset == 0 && self.size != 0
    }
}

/// One relocation, as `OSLink` applies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reloc {
    /// Section of this module that is patched, and where in it.
    pub section: u8,
    pub offset: u32,
    pub kind: u8,
    /// Module the value refers to (0 = main.dol: `addend` is an address).
    pub module: u32,
    /// Section of that module.
    pub target_section: u8,
    pub addend: u32,
}

#[derive(Debug, Clone)]
pub struct RelFile {
    pub name: String,
    pub data: Vec<u8>,
    pub id: u32,
    pub version: u32,
    pub sections: Vec<Section>,
    pub bss_size: u32,
    pub imp_size: u32,
    pub fix_size: u32,
    pub bss_align: u32,
    /// (section, offset) of prolog / epilog / unresolved.
    pub prolog: Option<(u8, u32)>,
    pub epilog: Option<(u8, u32)>,
    pub unresolved: Option<(u8, u32)>,
    pub relocs: Vec<Reloc>,
}

fn be32(d: &[u8], o: usize) -> Result<u32> {
    let b = d.get(o..o + 4).context("REL is truncated")?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

impl RelFile {
    pub fn parse(name: &str, data: Vec<u8>) -> Result<Self> {
        let d = &data;
        let id = be32(d, 0)?;
        let nsec = be32(d, 0x0C)?;
        let si = be32(d, 0x10)? as usize;
        let version = be32(d, 0x1C)?;
        if !(1..=3).contains(&version) || nsec == 0 || nsec > 256 {
            bail!("{name}: not a REL (version {version}, {nsec} sections)");
        }
        let mut sections = Vec::new();
        for i in 0..nsec as usize {
            let o = be32(d, si + i * 8)?;
            let size = be32(d, si + i * 8 + 4)?;
            let offset = o & !1;
            if offset != 0 && offset as usize + size as usize > d.len() {
                bail!("{name}: section {i} runs past the end of the file");
            }
            sections.push(Section { offset, size, exec: o & 1 != 0 });
        }
        let entry = |sec_at: usize, off_at: usize| -> Result<Option<(u8, u32)>> {
            let s = d[sec_at];
            Ok((s != 0).then_some((s, be32(d, off_at)?)))
        };
        if d.len() < 0x40 {
            bail!("{name}: REL header is truncated");
        }
        let mut rel = RelFile {
            name: name.to_string(),
            id,
            version,
            bss_size: be32(d, 0x20)?,
            imp_size: be32(d, 0x2C)?,
            fix_size: if version >= 3 { be32(d, 0x48)? } else { 0 },
            bss_align: if version >= 2 { be32(d, 0x44)?.max(1) } else { 1 },
            prolog: entry(0x30, 0x34)?,
            epilog: entry(0x31, 0x38)?,
            unresolved: entry(0x32, 0x3C)?,
            sections,
            relocs: Vec::new(),
            data: Vec::new(),
        };
        let imp = be32(d, 0x28)? as usize;
        for j in 0..rel.imp_size as usize / 8 {
            let module = be32(d, imp + j * 8)?;
            let mut p = be32(d, imp + j * 8 + 4)? as usize;
            let (mut sec, mut off) = (0u8, 0u32);
            loop {
                let b = d.get(p..p + 8).context("relocation table runs past the end")?;
                let (delta, kind, s) = (u16::from_be_bytes([b[0], b[1]]) as u32, b[2], b[3]);
                let addend = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                p += 8;
                off = off.wrapping_add(delta);
                match kind {
                    R_DOLPHIN_END => break,
                    R_DOLPHIN_SECTION => {
                        sec = s;
                        off = 0;
                    }
                    R_DOLPHIN_NOP | R_DOLPHIN_MRKREF | R_PPC_NONE => {}
                    _ => rel.relocs.push(Reloc {
                        section: sec,
                        offset: off,
                        kind,
                        module,
                        target_section: s,
                        addend,
                    }),
                }
            }
        }
        rel.data = data;
        Ok(rel)
    }

    /// Bytes from the header to the end of the last loaded section.
    pub fn image_size(&self) -> u32 {
        self.sections
            .iter()
            .filter(|s| s.offset != 0)
            .map(|s| s.offset + s.size)
            .max()
            .unwrap_or(0x40)
    }
}

/// A module at its static address, relocated there.
pub struct Placed<'a> {
    pub rel: &'a RelFile,
    pub base: u32,
    /// Static address of each section (bss after the image).
    pub sec_addr: Vec<u32>,
    /// The image (header + sections) with the relocations applied.
    pub image: Vec<u8>,
    /// Bytes this module takes in the static address space.
    pub footprint: u32,
    pub code: RelCode,
    /// Code addresses that relocations point at from data (function pointers,
    /// jump tables) and from address halves.
    pub data_ptrs: BTreeSet<u32>,
    pub half_ptrs: BTreeSet<u32>,
    pub warnings: Vec<String>,
}

impl<'a> Placed<'a> {
    pub fn new(rel: &'a RelFile, base: u32) -> Self {
        let size = rel.image_size();
        let mut image = rel.data[..size as usize].to_vec();
        let mut bss = (base + size + 31) & !31;
        let mut sec_addr = Vec::new();
        for s in &rel.sections {
            if s.is_bss() {
                let a = rel.bss_align.max(1);
                bss = (bss + a - 1) / a * a;
                sec_addr.push(bss);
                bss += s.size;
            } else if s.offset != 0 {
                sec_addr.push(base + s.offset);
            } else {
                sec_addr.push(0);
            }
        }
        let footprint = bss.max(base + size) - base;
        let mut code = RelCode {
            static_base: base,
            ..Default::default()
        };
        let mut data_ptrs = BTreeSet::new();
        let mut half_ptrs = BTreeSet::new();
        let mut warnings = Vec::new();
        let exec_at = |a: u32| {
            rel.sections
                .iter()
                .zip(&sec_addr)
                .any(|(s, &sa)| s.exec && s.offset != 0 && a >= sa && a < sa + s.size)
        };
        for r in &rel.relocs {
            let Some(sec) = rel.sections.get(r.section as usize) else {
                warnings.push(format!("relocation in missing section {}", r.section));
                continue;
            };
            if sec.offset == 0 {
                continue; // bss: nothing to patch
            }
            let file = sec.offset + r.offset;
            let p = base + file;
            let own = r.module == rel.id;
            let value = if r.module == 0 {
                Some(r.addend)
            } else if own {
                sec_addr.get(r.target_section as usize).map(|&s| s.wrapping_add(r.addend))
            } else {
                None // another REL: only known at run time
            };
            let fo = file as usize;
            let word = |img: &[u8]| {
                img.get(fo & !3..(fo & !3) + 4)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            };
            let put32 = |img: &mut Vec<u8>, at: usize, v: u32| {
                if let Some(b) = img.get_mut(at..at + 4) {
                    b.copy_from_slice(&v.to_be_bytes());
                }
            };
            let put16 = |img: &mut Vec<u8>, v: u32| {
                if let Some(b) = img.get_mut(fo..fo + 2) {
                    b.copy_from_slice(&(v as u16).to_be_bytes());
                }
            };
            match r.kind {
                R_PPC_ADDR32 => {
                    if let Some(v) = value {
                        put32(&mut image, fo, v);
                        if own && exec_at(v) {
                            data_ptrs.insert(v);
                        }
                    }
                }
                R_PPC_ADDR16 | R_PPC_ADDR16_LO | R_PPC_ADDR16_HI | R_PPC_ADDR16_HA => {
                    if let Some(v) = value {
                        put16(
                            &mut image,
                            match r.kind {
                                R_PPC_ADDR16_HI => v >> 16,
                                R_PPC_ADDR16_HA => (v >> 16) + ((v >> 15) & 1),
                                _ => v,
                            },
                        );
                        if own && r.kind != R_PPC_ADDR16_HI && r.kind != R_PPC_ADDR16_HA && exec_at(v) {
                            half_ptrs.insert(v);
                        }
                    }
                    // An address half inside the module's code that depends on
                    // where the module is: read what OSLink wrote at run time.
                    if sec.exec && r.module != 0 {
                        code.imm.insert(p & !3, file);
                    }
                }
                R_PPC_ADDR24 | R_PPC_ADDR14 | R_PPC_ADDR14_BRTAKEN | R_PPC_ADDR14_BRNTAKEN
                | R_PPC_REL24 | R_PPC_REL14 | R_PPC_REL14_BRTAKEN | R_PPC_REL14_BRNTAKEN => {
                    let Some(w) = word(&image) else { continue };
                    let wide = matches!(r.kind, R_PPC_ADDR24 | R_PPC_REL24);
                    let mask = if wide { 0x03FF_FFFC } else { 0xFFFC };
                    let relative = r.kind >= R_PPC_REL24;
                    match value {
                        Some(v) if own => {
                            let field = if relative { v.wrapping_sub(p) } else { v };
                            put32(&mut image, fo & !3, (w & !mask) | (field & mask));
                        }
                        Some(v) => {
                            // Into main.dol: too far for the field at the static
                            // address, so code generation takes the target.
                            code.branch_abs.insert(p & !3, v);
                            let _ = w;
                        }
                        None => {
                            code.branch_rt.insert(p & !3, file & !3);
                        }
                    }
                }
                k => warnings.push(format!("unknown relocation type {k} at 0x{p:08X}")),
            }
        }
        Placed {
            rel,
            base,
            sec_addr,
            image,
            footprint,
            code,
            data_ptrs,
            half_ptrs,
            warnings,
        }
    }

    fn word(&self, a: u32) -> Option<u32> {
        let o = a.checked_sub(self.base)? as usize;
        let b = self.image.get(o..o + 4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Static address ranges of the executable sections.
    pub fn exec_ranges(&self) -> Vec<(u32, u32)> {
        self.rel
            .sections
            .iter()
            .zip(&self.sec_addr)
            .filter(|(s, _)| s.exec && s.offset != 0 && s.size >= 4)
            .map(|(s, &a)| (a, a + (s.size & !3)))
            .collect()
    }

    pub fn instructions(&self) -> Vec<DecodedInstruction> {
        let mut out = Vec::new();
        for (start, end) in self.exec_ranges() {
            let mut a = start;
            while a < end {
                if let Some(w) = self.word(a) {
                    if let Ok(d) = Instruction::decode(w, a) {
                        out.push(d);
                    }
                }
                a += 4;
            }
        }
        out
    }

    fn entry_addr(&self, e: Option<(u8, u32)>) -> Option<u32> {
        let (s, off) = e?;
        let a = self.sec_addr.get(s as usize)?.wrapping_add(off);
        (*self.sec_addr.get(s as usize)? != 0).then_some(a)
    }

    /// Function boundaries: `(start, end, name)`, sorted. Entries that code
    /// falls into from the instruction before (CodeWarrior's `_savegpr_NN`
    /// style) run to the end of the function they sit in.
    pub fn functions(&self, stem: &str) -> Vec<(u32, u32, String)> {
        let ranges = self.exec_ranges();
        let in_exec = |a: u32| a & 3 == 0 && ranges.iter().any(|&(s, e)| a >= s && a < e);
        let range_of = |a: u32| ranges.iter().copied().find(|&(s, e)| a >= s && a < e);
        let w = |a: u32| self.word(a).unwrap_or(0);
        let is_reloc_branch =
            |a: u32| self.code.branch_abs.contains_key(&a) || self.code.branch_rt.contains_key(&a);
        // Does code end right before `a` (so a function can start at `a`)?
        let after_end = |a: u32| {
            if ranges.iter().any(|&(s, _)| s == a) {
                return true;
            }
            let p = w(a.wrapping_sub(4));
            p == 0x4E80_0020 // blr
                || p == 0x4E80_0420 // bctr
                || p == 0x4C00_0064 // rfi
                || p == 0
                || (p >> 26 == 18 && p & 1 == 0) // b
        };
        let looks_like_prologue = |a: u32| {
            let x = w(a);
            x >> 16 == 0x9421 || x == 0x7C08_02A6
        };

        let mut names: HashMap<u32, String> = HashMap::new();
        let mut hard: BTreeSet<u32> = ranges.iter().map(|r| r.0).collect();
        for (e, n) in [(self.rel.prolog, "prolog"), (self.rel.epilog, "epilog"), (self.rel.unresolved, "unresolved")] {
            if let Some(a) = self.entry_addr(e).filter(|&a| in_exec(a)) {
                hard.insert(a);
                names.insert(a, format!("{stem}_{n}"));
            }
        }
        // Calls (bl) and address halves of code: function starts.
        let mut called: BTreeSet<u32> = BTreeSet::new();
        for &(s, e) in &ranges {
            let mut a = s;
            while a < e {
                let x = w(a);
                if x >> 26 == 18 && x & 1 == 1 && !is_reloc_branch(a) {
                    let disp = ((x & 0x03FF_FFFC) as i32) << 6 >> 6;
                    let t = if (x >> 1) & 1 != 0 { disp as u32 } else { a.wrapping_add(disp as u32) };
                    if in_exec(t) {
                        called.insert(t);
                    }
                }
                a += 4;
            }
        }
        called.extend(self.half_ptrs.iter().copied().filter(|&a| in_exec(a)));
        let mut soft: BTreeSet<u32> = BTreeSet::new();
        for &t in &called {
            if after_end(t) {
                hard.insert(t);
            } else {
                soft.insert(t);
            }
        }
        // Pointers in data: function pointers (vtables, callbacks) start
        // functions; the rest are jump-table labels inside one.
        for &t in &self.data_ptrs {
            if !in_exec(t) || hard.contains(&t) {
                continue;
            }
            let p = w(t.wrapping_sub(4));
            let clean_end = p == 0x4E80_0020 || p == 0 || ranges.iter().any(|&(s, _)| s == t);
            if clean_end || (after_end(t) && looks_like_prologue(t)) {
                hard.insert(t);
            }
        }
        // Tail calls (b / bc out of the function): their targets are entries
        // too. Repeat until nothing changes.
        loop {
            let starts: Vec<u32> = hard.iter().copied().collect();
            let end_of = |a: u32| {
                let i = starts.partition_point(|&s| s <= a);
                let next = starts.get(i).copied().unwrap_or(u32::MAX);
                next.min(range_of(a).map_or(u32::MAX, |r| r.1))
            };
            let start_of = |a: u32| starts[starts.partition_point(|&s| s <= a).saturating_sub(1)];
            let mut added = false;
            for &(s, e) in &ranges {
                let mut a = s;
                while a < e {
                    let x = w(a);
                    let op = x >> 26;
                    if (op == 18 || op == 16) && x & 1 == 0 && (x >> 1) & 1 == 0 && !is_reloc_branch(a) {
                        let disp = if op == 18 {
                            ((x & 0x03FF_FFFC) as i32) << 6 >> 6
                        } else {
                            ((x & 0xFFFC) as i32) << 16 >> 16
                        };
                        let t = a.wrapping_add(disp as u32);
                        if in_exec(t) && (t < start_of(a) || t >= end_of(a)) && !hard.contains(&t) {
                            if after_end(t) {
                                hard.insert(t);
                                soft.remove(&t);
                                added = true;
                            } else {
                                soft.insert(t);
                            }
                        }
                    }
                    a += 4;
                }
            }
            if !added {
                break;
            }
        }
        let starts: Vec<u32> = hard.iter().copied().collect();
        let end_of = |a: u32| {
            let i = starts.partition_point(|&s| s <= a);
            let next = starts.get(i).copied().unwrap_or(u32::MAX);
            next.min(range_of(a).map_or(u32::MAX, |r| r.1))
        };
        let mut out: Vec<(u32, u32, String)> = Vec::new();
        for &s in &starts {
            let e = end_of(s);
            if e > s && e != u32::MAX {
                out.push((s, e, names.get(&s).cloned().unwrap_or_else(|| format!("{stem}_fn"))));
            }
        }
        for &s in soft.iter().filter(|s| !hard.contains(s)) {
            let e = end_of(s);
            if e > s && e != u32::MAX {
                out.push((s, e, format!("{stem}_entry")));
            }
        }
        out.sort();
        out
    }
}

/// Rust-safe lower-case name for a module file.
pub fn stem(file: &str) -> String {
    let base = Path::new(file)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut s: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect();
    if s.is_empty() || s.as_bytes()[0].is_ascii_digit() {
        s.insert_str(0, "rel_");
    }
    s
}

/// Addresses of the C runtime's `setjmp` in main.dol (by its code).
pub fn setjmp_addrs(dol: &DolFile) -> Vec<u32> {
    use crate::runtime::jmp::{kind, Kind};
    let mut out = Vec::new();
    for s in &dol.text_sections {
        let words: Vec<u32> = s
            .data
            .chunks_exact(4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        for i in 0..words.len() {
            if let Some(Kind::SetJmp) = kind(&words[i..(i + 5).min(words.len())]) {
                out.push(s.address + i as u32 * 4);
            }
        }
    }
    out
}

/// One recompiled module: its Rust source and table entry.
pub struct Generated {
    pub stem: String,
    pub file: String,
    pub base: u32,
    pub code: String,
    pub functions: usize,
    pub warnings: Vec<String>,
}

/// Generate the Rust module for `rel` placed at `base`.
pub fn generate(rel: &RelFile, base: u32, setjmps: &[u32]) -> Result<(Generated, u32)> {
    let placed = Placed::new(rel, base);
    let stem = stem(&rel.name);
    let funcs = placed.functions(&stem);
    let insts = placed.instructions();
    let by_addr: BTreeMap<u32, &DecodedInstruction> = insts.iter().map(|i| (i.address, i)).collect();
    let mut jump_targets = placed.data_ptrs.clone();
    jump_targets.extend(placed.half_ptrs.iter().copied());
    let mut cg = CodeGenerator::new()
        .with_jump_targets(jump_targets)
        .with_rel(placed.code.clone());

    let mut code = String::new();
    code.push_str(&format!(
        "//! Recompiled REL module {} (recompile-time address 0x{base:08X}).\n\
         //! Generated by GCRecomp: it runs wherever the game loads the module.\n\
         #![allow(warnings, clippy::all, clippy::pedantic, clippy::nursery)]\n\n\
         use gcrecomp_core::runtime::context::CpuContext;\n\
         use gcrecomp_core::runtime::memory::MemoryManager;\n\
         use gcrecomp_core::runtime::ppc::*;\n\
         use anyhow::Result;\n\n",
        rel.name
    ));
    let mut names: HashMap<u32, String> = HashMap::new();
    let mut emitted: Vec<(u32, String)> = Vec::new();
    let mut seen = HashSet::new();
    for (start, end, name) in &funcs {
        if !seen.insert(*start) {
            continue;
        }
        let fi: Vec<DecodedInstruction> =
            by_addr.range(*start..*end).map(|(_, i)| (*i).clone()).collect();
        if fi.is_empty() {
            continue;
        }
        let meta = FunctionMetadata {
            address: *start,
            name: name.clone(),
            size: end - start,
            calling_convention: "default".into(),
            parameters: vec![],
            return_type: None,
            local_variables: vec![],
            basic_blocks: vec![],
        };
        let f = cg.generate_function(&meta, &fi)?;
        let ident = format!("{}_{:08X}", cg.sanitize_identifier(name), start);
        code.push_str(&f);
        code.push('\n');
        names.insert(*start, ident.clone());
        emitted.push((*start, ident));
    }
    // setjmp is called through a shim so longjmp can land in REL functions.
    let mut sj_names = HashSet::new();
    for &a in setjmps {
        let n = format!("__setjmp_{a:08X}");
        code.push_str(&format!(
            "pub fn {n}(ctx: &mut CpuContext, memory: &mut MemoryManager) -> Result<Option<u32>> {{\n    \
             gcrecomp_core::runtime::rel::call(0x{a:08X}u32, ctx, memory)\n}}\n\n"
        ));
        names.insert(a, n.clone());
        sj_names.insert(n);
    }
    code = RecompilationPipeline::link_direct_calls(&code, &names);
    code = RecompilationPipeline::add_longjmp_unwinding(&code, &sj_names);

    code.push_str(
        "/// Any address: this module's functions, else another module's or the main program's.\n\
         fn call_function_by_address(address: u32, ctx: &mut CpuContext, memory: &mut MemoryManager) -> Result<Option<u32>> {\n    \
         match local(address, ctx, memory) {\n        Some(r) => r,\n        \
         None => gcrecomp_core::runtime::rel::call(address, ctx, memory),\n    }\n}\n\n",
    );
    code.push_str(
        "/// This module's functions, by recompile-time address.\n\
         pub fn local(address: u32, ctx: &mut CpuContext, memory: &mut MemoryManager) -> Option<Result<Option<u32>>> {\n    \
         Some(match address {\n",
    );
    for (a, n) in &emitted {
        code.push_str(&format!("        0x{a:08X}u32 => {n}(ctx, memory),\n"));
    }
    code.push_str("        _ => return None,\n    })\n}\n\n");
    let sizes: Vec<String> = rel.sections.iter().map(|s| s.size.to_string()).collect();
    code.push_str(&format!(
        "pub const MODULE: gcrecomp_core::runtime::rel::Module = gcrecomp_core::runtime::rel::Module {{\n    \
         name: {:?},\n    static_base: 0x{base:08X},\n    image_size: {},\n    num_sections: {},\n    \
         bss_size: {},\n    imp_size: {},\n    fix_size: {},\n    section_sizes: &[{}],\n    call: local,\n}};\n\n",
        rel.name,
        rel.image_size(),
        rel.sections.len(),
        rel.bss_size,
        rel.imp_size,
        rel.fix_size,
        sizes.join(", ")
    ));
    code.push_str("/// (address, name) of every recompiled function of this module.\npub static SYMBOLS: &[(u32, &str)] = &[\n");
    for (start, _, name) in &funcs {
        code.push_str(&format!("    (0x{start:08X}, {name:?}),\n"));
    }
    code.push_str("];\n");
    crate::recompiler::validator::CodeValidator::validate_rust_code(&code)
        .with_context(|| format!("generated code for {}", rel.name))?;
    let mut warnings = placed.warnings.clone();
    let missing = placed.code.imm.keys().filter(|a| {
        by_addr.get(a).is_some_and(|i| crate::recompiler::codegen::ppc::translate_imm(i.raw, "0").is_none())
    }).count();
    if missing > 0 {
        warnings.push(format!("{missing} relocated instructions kept their recompile-time value"));
    }
    Ok((
        Generated {
            stem,
            file: rel.name.clone(),
            base,
            code,
            functions: emitted.len(),
            warnings,
        },
        placed.footprint,
    ))
}

/// Recompile every REL in `rels` into `out_dir`: one `<stem>.rs` per module
/// and `modules.txt` (`stem<TAB>file<TAB>static base<TAB>functions`).
/// Modules are placed one after another from `runtime::rel::STATIC_START`.
pub fn recompile_all(dol: &DolFile, rels: &[PathBuf], out_dir: &Path) -> Result<Vec<Generated>> {
    std::fs::create_dir_all(out_dir)?;
    for e in std::fs::read_dir(out_dir)?.flatten() {
        if e.path().extension().is_some_and(|x| x == "rs") {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let setjmps = setjmp_addrs(dol);
    let mut sorted = rels.to_vec();
    sorted.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    let mut base = crate::runtime::rel::STATIC_START;
    let mut out = Vec::new();
    let mut index = String::new();
    let mut stems = HashSet::new();
    // The runtime tells loaded modules apart by section count, bss size and
    // section sizes: say so if two modules look the same.
    let mut sigs: HashMap<(usize, u32, Vec<u32>), String> = HashMap::new();
    for (i, path) in sorted.iter().enumerate() {
        let file = path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        let rel = match std::fs::read(path).map_err(anyhow::Error::from).and_then(|d| RelFile::parse(&file, d)) {
            Ok(r) => r,
            Err(e) => {
                log::warn!("REL {}: skipped ({e:#})", path.display());
                continue;
            }
        };
        let sig = (rel.sections.len(), rel.bss_size, rel.sections.iter().map(|s| s.size).collect());
        if let Some(other) = sigs.insert(sig, file.clone()) {
            log::warn!("REL {file} and {other} have the same section sizes: the runtime may mix them up");
        }
        let (mut g, footprint) = generate(&rel, base, &setjmps)?;
        while !stems.insert(g.stem.clone()) {
            g.stem.push('_');
        }
        log::info!(
            "REL {}/{}: {} at 0x{base:08X}: {} functions{}",
            i + 1,
            sorted.len(),
            file,
            g.functions,
            if g.warnings.is_empty() { String::new() } else { format!(" ({})", g.warnings.join("; ")) }
        );
        std::fs::write(out_dir.join(format!("{}.rs", g.stem)), &g.code)?;
        index.push_str(&format!("{}\t{}\t0x{base:08X}\t{}\n", g.stem, file, g.functions));
        base = (base + footprint + 0xFFFF) & !0xFFFF;
        out.push(g);
    }
    std::fs::write(out_dir.join("modules.txt"), index)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny REL: header + section table, .text (exec) and .data, bss, and a
    /// relocation table importing from itself (id 5) and from main.dol.
    fn sample() -> Vec<u8> {
        let mut d = vec![0u8; 0x200];
        let w = |d: &mut Vec<u8>, o: usize, v: u32| d[o..o + 4].copy_from_slice(&v.to_be_bytes());
        w(&mut d, 0x00, 5); // id
        w(&mut d, 0x0C, 4); // sections
        w(&mut d, 0x10, 0x4C); // section table
        w(&mut d, 0x1C, 3); // version
        w(&mut d, 0x20, 0x20); // bss size
        w(&mut d, 0x44, 8); // bss align
        w(&mut d, 0x48, 0x100); // fix size
        d[0x30] = 1; // prolog in section 1
        w(&mut d, 0x34, 0);
        // sections: 0 null, 1 .text @0x80 (exec) 0x20, 2 .data @0xA0 0x10, 3 bss 0x20
        w(&mut d, 0x4C + 8, 0x80 | 1);
        w(&mut d, 0x4C + 12, 0x20);
        w(&mut d, 0x4C + 16, 0xA0);
        w(&mut d, 0x4C + 20, 0x10);
        w(&mut d, 0x4C + 24, 0);
        w(&mut d, 0x4C + 28, 0x20);
        // .text: lis r3,0 ; addi r3,r3,0 ; bl 0 (-> main.dol) ; blr ; (fn2) li r3,1 ; blr
        for (i, v) in [0x3C60_0000u32, 0x3863_0000, 0x4800_0001, 0x4E80_0020, 0x3860_0001, 0x4E80_0020]
            .iter()
            .enumerate()
        {
            w(&mut d, 0x80 + i * 4, *v);
        }
        // imp table at 0x100: (5, 0x110), (0, 0x150)
        w(&mut d, 0x28, 0x100);
        w(&mut d, 0x2C, 16);
        w(&mut d, 0x100, 5);
        w(&mut d, 0x104, 0x110);
        w(&mut d, 0x108, 0);
        w(&mut d, 0x10C, 0x150);
        let e = |d: &mut Vec<u8>, o: usize, off: u16, t: u8, s: u8, a: u32| {
            d[o..o + 2].copy_from_slice(&off.to_be_bytes());
            d[o + 2] = t;
            d[o + 3] = s;
            d[o + 4..o + 8].copy_from_slice(&a.to_be_bytes());
        };
        // self: section 1; @ha / @l of .data+4 ; .data[0] = &fn2 ; end
        e(&mut d, 0x110, 0, R_DOLPHIN_SECTION, 1, 0);
        e(&mut d, 0x118, 2, R_PPC_ADDR16_HA, 2, 4);
        e(&mut d, 0x120, 4, R_PPC_ADDR16_LO, 2, 4);
        e(&mut d, 0x128, 0, R_DOLPHIN_SECTION, 2, 0);
        e(&mut d, 0x130, 0, R_PPC_ADDR32, 1, 0x10);
        e(&mut d, 0x138, 0, R_DOLPHIN_END, 0, 0);
        // main.dol: section 1, bl at +8 -> 0x80001234 ; end
        e(&mut d, 0x150, 0, R_DOLPHIN_SECTION, 1, 0);
        e(&mut d, 0x158, 8, R_PPC_REL24, 0, 0x8000_1234);
        e(&mut d, 0x160, 0, R_DOLPHIN_END, 0, 0);
        d
    }

    #[test]
    fn parses_and_relocates_a_rel() {
        let rel = RelFile::parse("t.rel", sample()).unwrap();
        assert_eq!(rel.sections.len(), 4);
        assert!(rel.sections[1].exec && rel.sections[3].is_bss());
        assert_eq!(rel.relocs.len(), 4);
        assert_eq!(rel.relocs[1].offset, 6, "offsets accumulate within a section");
        let p = Placed::new(&rel, 0x9000_0000);
        // .data+4 = 0x900000A4: lis gets 0x9000, addi 0x00A4
        assert_eq!(p.word(0x9000_0080), Some(0x3C60_9000));
        assert_eq!(p.word(0x9000_0084), Some(0x3863_00A4));
        assert_eq!(p.word(0x9000_00A0), Some(0x9000_0090), "function pointer to fn2");
        assert_eq!(p.code.imm.get(&0x9000_0080), Some(&0x82));
        assert_eq!(p.code.imm.get(&0x9000_0084), Some(&0x86));
        assert_eq!(p.code.branch_abs.get(&0x9000_0088), Some(&0x8000_1234));
        let f = p.functions("t");
        let starts: Vec<u32> = f.iter().map(|x| x.0).collect();
        assert_eq!(starts, vec![0x9000_0080, 0x9000_0090]);
        assert_eq!(f[0].2, "t_prolog");
    }

    #[test]
    fn generated_code_reads_relocated_halves_at_run_time() {
        let rel = RelFile::parse("t.rel", sample()).unwrap();
        let (g, _) = generate(&rel, 0x9000_0000, &[]).unwrap();
        assert!(g.code.contains("let __rb = gcrecomp_core::runtime::rel::base(memory, 0x90000000u32);"));
        assert!(g.code.contains("r16(memory, __rb.wrapping_add(0x82u32))"));
        assert!(g.code.contains("call_function_by_address(0x80001234u32"), "bl into main.dol");
        assert!(g.code.contains("0x90000090u32 => t_fn_90000090(ctx, memory)"));
        assert!(g.code.contains("pub const MODULE"));
    }
}

// GCRecomp Studio: everything decomp-toolkit's symbols.txt knows, applied
// before auto-analysis so Ghidra's analysis starts from the right answer.
//  * r13 / r2 point at the small-data areas (from the startup code / symbols).
//  * Functions get their exact boundaries (disassembled only inside them, so
//    analysis can't run past the end into the next function or into data).
//  * Data gets its type: strings, floats, doubles, words, jump tables.
//  * Read-only sections (.rodata, .sdata2, .ctors, .dtors, extab) are marked
//    read-only, so the decompiler shows their constants as values.
//  * SDK functions that never return (OSPanic, exit, ...) are marked so, so
//    the code after a call to them isn't taken as part of the caller.
//  * Symbol files found on disk (disc linker maps, Dolphin maps), gathered by
//    the studio into one list, add names and functions on top: a linker
//    map's names win (prio:1); others only replace generated names.
// Args: <symbols.txt> <r13|-> <r2|-> [disk symbols|-]
// @category GCRecomp

import ghidra.app.cmd.disassemble.DisassembleCommand;
import ghidra.app.cmd.function.CreateFunctionCmd;
import ghidra.app.script.GhidraScript;
import ghidra.program.model.address.Address;
import ghidra.program.model.address.AddressSet;
import ghidra.program.model.data.*;
import ghidra.program.model.lang.Register;
import ghidra.program.model.listing.Function;
import ghidra.program.model.mem.Memory;
import ghidra.program.model.mem.MemoryBlock;
import ghidra.program.model.symbol.SourceType;
import java.math.BigInteger;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.*;

public class ApplySymbols extends GhidraScript {
    static final Set<String> NO_RETURN = new HashSet<>(Arrays.asList(
        "OSPanic", "OSFatal", "__OSPanic", "exit", "abort", "_ExitProcess", "PPCHalt",
        "__assert", "__assertion_failed", "__abort", "OSResetSystem", "__OSDoHotReset",
        "__throw_bad_alloc", "__terminate", "terminate", "__end_critical_region_fatal"));
    static final Set<String> READ_ONLY = new HashSet<>(Arrays.asList(
        ".rodata", ".sdata2", ".ctors", ".dtors", "extab", "extabindex", "extab_", "extabindex_"));

    static class Sym {
        String name, section, data;
        long addr, size;
        boolean function;
    }

    @Override
    public void run() throws Exception {
        String[] args = getScriptArgs();
        for (int i = 1; i <= 2 && i < args.length; i++) {
            if (args[i].startsWith("0x")) {
                setReg(i == 1 ? "r13" : "r2", Long.parseLong(args[i].substring(2), 16));
            }
        }
        setQuantizers();
        boolean disk = args.length > 3 && !args[3].equals("-") && Files.isRegularFile(Paths.get(args[3]));
        if (args.length < 1 || !Files.isRegularFile(Paths.get(args[0]))) {
            println("No symbols.txt; Ghidra will find functions on its own.");
            if (disk) applyDiskSymbols(Paths.get(args[3]));
            return;
        }
        Path path = Paths.get(args[0]);
        List<Sym> syms = new ArrayList<>();
        for (String line : Files.readAllLines(path, StandardCharsets.UTF_8)) {
            Sym s = parse(line);
            if (s != null) {
                syms.add(s);
            }
        }
        for (Sym s : syms) {
            if (s.name.equals("_SDA_BASE_")) setReg("r13", s.addr);
            if (s.name.equals("_SDA2_BASE_")) setReg("r2", s.addr);
        }
        int split = splitFlat(syms);
        if (split > 0) println("Split the flat image into " + split + " sections");
        int ro = markReadOnly(syms);
        int funcs = 0, data = 0, labels = 0, noret = 0, failed = 0;
        Memory mem = currentProgram.getMemory();
        for (Sym s : syms) {
            Address a = toAddr(s.addr);
            if (!mem.contains(a)) continue;
            try {
                createLabel(a, s.name, true, SourceType.IMPORTED);
            } catch (Exception e) {
                // Names Ghidra doesn't accept keep Ghidra's own name.
            }
            if (s.function) {
                if (makeFunction(s, a)) {
                    funcs++;
                } else {
                    if (failed < 10) println("  couldn't make function " + s.name + " at " + a);
                    failed++;
                }
                Function f = getFunctionAt(a);
                if (f != null && NO_RETURN.contains(s.name)) {
                    f.setNoReturn(true);
                    noret++;
                }
            } else if (s.size > 0 && makeData(s, a)) {
                data++;
            } else {
                labels++;
            }
        }
        if (disk) applyDiskSymbols(Paths.get(args[3]));
        int inl = inlineSaveRestore(syms);
        println("Save/restore register helpers made inline: " + inl);
        println(String.format("Applied %d functions (%d failed), %d typed data, %d labels, %d no-return, %d read-only ranges from %s",
            funcs, failed, data, labels, noret, ro, path));
    }

    static boolean generic(String n) {
        return n.startsWith("fn_") || n.startsWith("FUN_") || n.startsWith("lbl_") || n.startsWith("func_")
            || n.startsWith("sub_") || n.startsWith("zz_") || n.startsWith("LAB_");
    }

    private void applyDiskSymbols(Path p) throws Exception {
        int renamed = 0, created = 0, kept = 0;
        for (String line : Files.readAllLines(p, StandardCharsets.UTF_8)) {
            Sym s = parse(line);
            if (s == null) continue;
            boolean prio = line.contains("prio:1");
            Address a = toAddr(s.addr);
            if (!currentProgram.getMemory().contains(a)) continue;
            MemoryBlock b = currentProgram.getMemory().getBlock(a);
            Function f = getFunctionAt(a);
            try {
                if (f != null) {
                    if (prio || generic(f.getName())) {
                        if (!f.getName().equals(s.name)) {
                            f.setName(s.name, SourceType.IMPORTED);
                            renamed++;
                        }
                        if (prio && s.size >= 4) {
                            f.setBody(new AddressSet(a, a.add(s.size - 1)));
                        }
                    } else {
                        kept++;
                    }
                } else if (b != null && b.isExecute() && getFunctionContaining(a) == null) {
                    s.function = true;
                    if (makeFunction(s, a)) created++;
                }
            } catch (Exception e) {
                // A body overlapping another function, or a name Ghidra refuses.
            }
        }
        println(String.format("Disk symbols (%s): %d renamed, %d new functions, %d kept their symbols.txt name",
            p.getFileName(), renamed, created, kept));
    }

    /// `name = .section:0xADDR; // type:function size:0x40 scope:global data:float`
    private Sym parse(String line) {
        int eq = line.indexOf(" = ");
        int colon = line.indexOf(":0x", Math.max(eq, 0));
        int end = line.indexOf(';', Math.max(colon, 0));
        if (eq < 0 || colon < 0 || end < 0) return null;
        Sym s = new Sym();
        s.name = line.substring(0, eq).trim();
        s.section = line.substring(eq + 3, colon).trim();
        try {
            s.addr = Long.parseLong(line.substring(colon + 3, end).trim(), 16);
        } catch (NumberFormatException e) {
            return null;
        }
        String rest = line.substring(end + 1);
        s.function = rest.contains("type:function");
        for (String w : rest.split("\\s+")) {
            try {
                if (w.startsWith("size:0x")) s.size = Long.parseLong(w.substring(7), 16);
            } catch (NumberFormatException e) {
                // ignore
            }
            if (w.startsWith("data:")) s.data = w.substring(5);
        }
        return s;
    }

    /// Disassemble only the function's own bytes and give it exactly that body.
    private boolean makeFunction(Sym s, Address a) {
        try {
            if (s.size >= 4) {
                AddressSet body = new AddressSet(a, a.add(s.size - 1));
                clearListing(body);
                DisassembleCommand dis = new DisassembleCommand(body, body, true);
                dis.applyTo(currentProgram, monitor);
                Function old = getFunctionAt(a);
                if (old != null) {
                    old.setBody(body);
                    return true;
                }
                CreateFunctionCmd cmd = new CreateFunctionCmd(s.name, a, body, SourceType.IMPORTED);
                if (cmd.applyTo(currentProgram, monitor)) return true;
            }
            if (getFunctionAt(a) == null) {
                disassemble(a);
                createFunction(a, s.name);
            }
            return getFunctionAt(a) != null;
        } catch (Exception e) {
            return false;
        }
    }

    /// Type data from decomp-toolkit's hints.
    private boolean makeData(Sym s, Address a) {
        DataType t = null;
        long n = s.size;
        String d = s.data == null ? "" : s.data;
        // Switch tables: pointers into the function, so Ghidra recovers the switch.
        if (s.name.startsWith("jumptable_")) t = array(PointerDataType.dataType, n / 4);
        if (t == null) {
            switch (d) {
                case "string": t = n > 0 ? new StringDataType() : null; break;
                case "wstring": t = new UnicodeDataType(); break;
                case "float": t = array(FloatDataType.dataType, n / 4); break;
                case "double": t = array(DoubleDataType.dataType, n / 8); break;
                case "4byte": t = array(DWordDataType.dataType, n / 4); break;
                case "2byte": t = array(WordDataType.dataType, n / 2); break;
                case "byte": t = array(ByteDataType.dataType, n); break;
                default: return false;
            }
        }
        if (t == null) return false;
        try {
            clearListing(a, a.add(Math.max(n, 1) - 1));
            if (t instanceof StringDataType) {
                createAsciiString(a, (int) n);
            } else {
                createData(a, t);
            }
            return true;
        } catch (Exception e) {
            return false;
        }
    }

    private DataType array(DataType t, long count) {
        if (count <= 0) return null;
        if (count == 1) return t;
        return new ArrayDataType(t, (int) count, t.getLength());
    }

    /// CodeWarrior saves and restores callee-saved registers through ladders
    /// (__save_gpr with entries _savegpr_14 ... _savegpr_31, the same for
    /// restore and the FPRs). Left alone, Ghidra splits each ladder into tiny
    /// functions and every caller shows its registers as unaff_rN. Each entry
    /// becomes an inline function instead, so the decompiler folds the saves
    /// into the caller like the prologue / epilogue they are.
    private int inlineSaveRestore(List<Sym> syms) {
        java.util.regex.Pattern entry = java.util.regex.Pattern.compile("_(save|rest)(gpr|fpr)_(\\d+)");
        TreeMap<Long, String> entries = new TreeMap<>();
        for (Sym s : syms) {
            if (entry.matcher(s.name).matches()) entries.put(s.addr, s.name);
        }
        if (entries.isEmpty()) return 0;
        // Remove the ladder functions (and pieces analysis made of them).
        Set<Function> parents = new HashSet<>();
        for (long a : entries.keySet()) {
            Function f = getFunctionContaining(toAddr(a));
            if (f != null) parents.add(f);
        }
        Map<Long, Long> ends = new HashMap<>();
        for (Function f : parents) {
            long lo = f.getEntryPoint().getOffset(), hi = f.getBody().getMaxAddress().getOffset();
            for (long a : entries.subMap(lo, true, hi, true).keySet()) ends.put(a, hi);
            removeFunction(f);
        }
        int n = 0;
        Long[] keys = entries.keySet().toArray(new Long[0]);
        for (int i = 0; i < keys.length; i++) {
            long a = keys[i];
            Long parentEnd = ends.get(a);
            // One entry runs to the next entry; the last one to the ladder's end (blr).
            long end = i + 1 < keys.length && (parentEnd == null || keys[i + 1] <= parentEnd)
                ? keys[i + 1] - 1 : (parentEnd != null ? parentEnd : a + 3);
            try {
                AddressSet body = new AddressSet(toAddr(a), toAddr(end));
                disassemble(toAddr(a));
                CreateFunctionCmd cmd = new CreateFunctionCmd(entries.get(a), toAddr(a), body, SourceType.IMPORTED);
                cmd.applyTo(currentProgram, monitor);
                Function f = getFunctionAt(toAddr(a));
                if (f != null) {
                    f.setInline(true);
                    n++;
                }
            } catch (Exception e) {
                // keep going
            }
        }
        return n;
    }

    /// Without the GameCube Loader the DOL is one flat block: split it into its
    /// sections (from the symbols in each), code executable and data not, so
    /// analysis doesn't disassemble data and data isn't searched as code.
    private int splitFlat(List<Sym> syms) {
        Memory mem = currentProgram.getMemory();
        MemoryBlock[] blocks = mem.getBlocks();
        if (blocks.length != 1) return 0;
        TreeMap<Long, String> starts = new TreeMap<>();
        Map<String, Long> lo = new HashMap<>();
        for (Sym s : syms) {
            if (s.section.isEmpty() || s.section.equals("ABS")) continue;
            lo.merge(s.section, s.addr, Math::min);
        }
        for (Map.Entry<String, Long> e : lo.entrySet()) starts.put(e.getValue(), e.getKey());
        int n = 0;
        try {
            for (Map.Entry<Long, String> e : starts.entrySet()) {
                Address a = toAddr(e.getKey());
                MemoryBlock b = mem.getBlock(a);
                if (b == null) continue;
                if (b.getStart().compareTo(a) < 0) {
                    mem.split(b, a);
                }
            }
            for (MemoryBlock b : mem.getBlocks()) {
                Map.Entry<Long, String> e = starts.floorEntry(b.getStart().getOffset());
                String sec = e == null ? "header" : e.getValue();
                boolean code = sec.equals(".init") || sec.startsWith(".text");
                b.setName(sec);
                b.setExecute(code);
                b.setWrite(!code && !READ_ONLY.contains(sec));
                n++;
            }
        } catch (Exception ex) {
            println("Couldn't split the image: " + ex.getMessage());
        }
        return n;
    }

    /// Read-only sections, from the section of every symbol in them.
    private int markReadOnly(List<Sym> syms) {
        Map<String, long[]> ranges = new HashMap<>();
        for (Sym s : syms) {
            long[] r = ranges.computeIfAbsent(s.section, k -> new long[] {Long.MAX_VALUE, 0});
            r[0] = Math.min(r[0], s.addr);
            r[1] = Math.max(r[1], s.addr + Math.max(s.size, 1));
        }
        // A read-only range must not contain anything from a writable section.
        Memory mem = currentProgram.getMemory();
        int n = 0;
        for (Map.Entry<String, long[]> e : ranges.entrySet()) {
            if (!READ_ONLY.contains(e.getKey())) continue;
            long lo = e.getValue()[0], hi = e.getValue()[1];
            boolean clash = false;
            for (Sym s : syms) {
                if (!READ_ONLY.contains(s.section) && s.addr >= lo && s.addr < hi) {
                    clash = true;
                    break;
                }
            }
            if (clash) continue;
            try {
                Address a = toAddr(lo);
                MemoryBlock b = mem.getBlock(a);
                if (b == null || b.isExecute() || !b.isWrite()) continue;
                if (b.getStart().compareTo(a) < 0) {
                    mem.split(b, a);
                    b = mem.getBlock(a);
                }
                Address end = toAddr(hi);
                if (b.getEnd().compareTo(end) >= 0 && mem.contains(end)) {
                    mem.split(b, end);
                    b = mem.getBlock(a);
                }
                b.setWrite(false);
                b.setName(b.getName() + "_" + e.getKey().replace(".", ""));
                n++;
            } catch (Exception ex) {
                println("Couldn't mark " + e.getKey() + " read-only: " + ex.getMessage());
            }
        }
        return n;
    }

    /// Paired-single loads/stores scale by a GQR. CodeWarrior code assumes
    /// GQR0 = 0 (plain floats); the others are set once by the game's init
    /// (li/lis/ori rX, value; mtspr GQRn, rX). Unknown, every psq_l becomes
    /// unaff_GQR0 with scaling branches; known, it reads as a float load.
    private void setQuantizers() {
        Map<Integer, Set<Long>> seen = new HashMap<>();
        Memory mem = currentProgram.getMemory();
        for (MemoryBlock b : mem.getBlocks()) {
            if (!b.isInitialized() || b.getStart().getOffset() < 0x80003000L) continue;
            long lo = b.getStart().getOffset(), hi = b.getEnd().getOffset();
            for (long a = lo + 16; a + 3 <= hi; a += 4) {
                int w = word(a);
                if ((w >>> 26) != 31 || ((w >>> 1) & 0x3FF) != 467) continue;
                int spr = ((w >>> 16) & 31) | (((w >>> 11) & 31) << 5);
                if (spr < 912 || spr > 919) continue;
                int rs = (w >>> 21) & 31;
                Long v = constantIn(a, rs);
                seen.computeIfAbsent(spr - 912, k -> new HashSet<>()).add(v == null ? -1L : v);
            }
        }
        StringBuilder log = new StringBuilder();
        for (int q = 0; q < 8; q++) {
            // Writes whose value can't be known here (thread context restores)
            // and the OS's reset to 0 at boot don't count: the value the game
            // sets is the one its code runs with. GQR0 is always 0: the
            // compiler's own float loads/stores rely on it.
            Set<Long> vals = new HashSet<>(seen.getOrDefault(q, Collections.emptySet()));
            vals.remove(-1L);
            vals.remove(0L);
            Long v = null;
            if (q == 0) v = 0L;
            else if (vals.size() == 1) v = vals.iterator().next();
            if (v == null) continue;
            Register reg = currentProgram.getRegister("GQR" + q);
            if (reg == null) return; // stock PowerPC: no paired singles
            try {
                currentProgram.getProgramContext().setValue(reg, currentProgram.getMinAddress(),
                    currentProgram.getMaxAddress(), BigInteger.valueOf(v));
                log.append(String.format(" GQR%d=0x%X", q, v));
            } catch (Exception e) {
                // keep going
            }
        }
        if (log.length() > 0) println("Quantization registers:" + log);
    }

    /// The constant register rs holds at address at, from the few
    /// instructions before it (li / lis / ori / addi on rs).
    private Long constantIn(long at, int rs) {
        Long v = null;
        for (long a = at - 16; a < at; a += 4) {
            int w = word(a);
            int op = w >>> 26, rd = (w >>> 21) & 31, ra = (w >>> 16) & 31;
            long imm = w & 0xFFFF;
            if (op == 14 && rd == rs && ra == 0) v = (long) (short) imm & 0xFFFFFFFFL;   // li
            else if (op == 15 && rd == rs && ra == 0) v = (imm << 16) & 0xFFFFFFFFL;     // lis
            else if (op == 24 && ra == rs && rd == rs && v != null) v = v | imm;        // ori (rS=rA)
            else if (op == 25 && ra == rs && rd == rs && v != null) v = (v | (imm << 16)) & 0xFFFFFFFFL; // oris
            else if (op == 14 && rd == rs && ra == rs && v != null) v = (v + (short) imm) & 0xFFFFFFFFL;
            else if (rd == rs && op != 24 && op != 36 && op != 38 && op != 44) v = null; // rs overwritten
        }
        return v;
    }

    private int word(long a) {
        try {
            return currentProgram.getMemory().getInt(toAddr(a));
        } catch (Exception e) {
            return 0;
        }
    }

    private void setReg(String r, long v) throws Exception {
        Register reg = currentProgram.getRegister(r);
        currentProgram.getProgramContext().setValue(reg, currentProgram.getMinAddress(),
            currentProgram.getMaxAddress(), BigInteger.valueOf(v));
        println("Set " + r + " = 0x" + Long.toHexString(v));
    }
}

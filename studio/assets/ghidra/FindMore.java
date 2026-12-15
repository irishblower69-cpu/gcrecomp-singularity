// GCRecomp Studio: find the functions analysis missed, after auto-analysis.
//  * Code no function covers: every run of real instructions in the code
//    sections outside a function becomes one (after a blr, padding or a
//    function's end).
//  * Functions only reached through pointers: vtables, callback and state
//    tables in the data sections point at code that nothing calls directly.
// New functions are analysed, then listed in symbols.txt format in
// <out>/new_functions.txt (addresses symbols.txt has no symbol for).
// Args: <out dir> [symbols.txt]
// @category GCRecomp

import ghidra.app.script.GhidraScript;
import ghidra.program.model.address.Address;
import ghidra.program.model.listing.Function;
import ghidra.program.model.listing.Instruction;
import ghidra.program.model.mem.Memory;
import ghidra.program.model.mem.MemoryBlock;
import java.io.File;
import java.io.PrintWriter;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.util.*;

public class FindMore extends GhidraScript {
    @Override
    public void run() throws Exception {
        String[] args = getScriptArgs();
        File out = new File(args.length > 0 ? args[0] : ".");
        out.mkdirs();
        Set<Long> known = new HashSet<>();
        if (args.length > 1 && Files.isRegularFile(Paths.get(args[1]))) {
            for (String l : Files.readAllLines(Paths.get(args[1]), StandardCharsets.UTF_8)) {
                int x = l.indexOf(":0x"), e = l.indexOf(';');
                // Any named address (functions and labels such as _savegpr_20).
                if (x > 0 && e > x) {
                    try {
                        known.add(Long.parseLong(l.substring(x + 3, e).trim(), 16));
                    } catch (NumberFormatException ex) {
                        // ignore
                    }
                }
            }
        }
        int before = currentProgram.getFunctionManager().getFunctionCount();
        int fromPointers = pointers();
        analyzeChanges(currentProgram);
        int fromGaps = 0;
        for (int pass = 0; pass < 3; pass++) {
            int n = gaps();
            fromGaps += n;
            analyzeChanges(currentProgram);
            if (n == 0) break;
        }
        int after = currentProgram.getFunctionManager().getFunctionCount();
        // New functions, in symbols.txt form.
        int listed = 0;
        try (PrintWriter w = new PrintWriter(new File(out, "new_functions.txt"), "UTF-8")) {
            w.println("// Functions Ghidra found that symbols.txt doesn't have (symbols.txt format).");
            for (Function f : currentProgram.getFunctionManager().getFunctions(true)) {
                long a = f.getEntryPoint().getOffset();
                MemoryBlock b = currentProgram.getMemory().getBlock(f.getEntryPoint());
                if (known.contains(a) || b == null || !b.isExecute()) continue;
                long size = f.getBody().getMaxAddress().getOffset() - a + 1;
                w.println(String.format("fn_%08X = .text:0x%08X; // type:function size:0x%X scope:global", a, a, size));
                listed++;
            }
        }
        println(String.format("FindMore: %d -> %d functions (+%d from pointer tables, +%d from uncovered code); %d not in symbols.txt -> %s",
            before, after, fromPointers, fromGaps, listed, new File(out, "new_functions.txt")));
    }

    private boolean executable(Address a) {
        MemoryBlock b = currentProgram.getMemory().getBlock(a);
        return b != null && b.isExecute() && b.isInitialized();
    }

    private int word(Address a) {
        try {
            return currentProgram.getMemory().getInt(a);
        } catch (Exception e) {
            return 0;
        }
    }

    /// A plausible function start: right after a return / branch, padding or
    /// the end of another function, and its first instruction decodes.
    private boolean startLike(Address a) {
        if ((a.getOffset() & 3) != 0 || !executable(a)) return false;
        if (getFunctionContaining(a) != null) return false;
        int w = word(a);
        if (w == 0) return false;
        // The word before must end the code before it (blr, bctr, rfi, b) or be
        // padding. Following a call or other instruction, this is the rest of
        // the function before it, not a new one.
        int p = word(a.subtract(4));
        boolean terminator = p == 0x4E800020 || p == 0x4E800420 || p == 0x4C000064
            || (p >>> 26) == 18 && (p & 1) == 0;
        return terminator || p == 0 || p == 0x60000000;
    }

    private boolean make(Address a) {
        try {
            if (getInstructionAt(a) == null) {
                if (!disassemble(a)) return false;
            }
            Instruction i = getInstructionAt(a);
            if (i == null) return false;
            return createFunction(a, null) != null;
        } catch (Exception e) {
            return false;
        }
    }

    /// Words in the data sections that point at a function start in the code.
    private int pointers() {
        Memory mem = currentProgram.getMemory();
        Set<Long> seen = new HashSet<>();
        int n = 0;
        for (MemoryBlock b : mem.getBlocks()) {
            // The game's own data sections (not OS globals / hardware registers).
            if (b.isExecute() || !b.isInitialized() || b.getStart().getOffset() < 0x80003000L
                || b.getStart().getOffset() >= 0x81800000L) continue;
            Address a = b.getStart();
            while (a.compareTo(b.getEnd().subtract(3)) <= 0 && !monitor.isCancelled()) {
                long v = word(a) & 0xFFFFFFFFL;
                if (v >= 0x80000000L && v < 0x81800000L && seen.add(v)) {
                    Address t = toAddr(v);
                    if (startLike(t) && make(t)) n++;
                }
                a = a.add(4);
            }
        }
        return n;
    }

    /// Code outside every function.
    private int gaps() {
        int n = 0;
        for (MemoryBlock b : currentProgram.getMemory().getBlocks()) {
            // Only the DOL's own code sections (GameCube Loader); a flat image
            // mixes code and data in one block.
            if (!b.isExecute() || !b.isInitialized() || !(b.getName().contains(".text") || b.getName().contains(".init"))) continue;
            Address a = b.getStart();
            while (a.compareTo(b.getEnd().subtract(3)) <= 0 && !monitor.isCancelled()) {
                Function f = getFunctionContaining(a);
                if (f != null) {
                    Address next = f.getBody().getMaxAddress().add(1);
                    a = next.compareTo(a) > 0 ? next : a.add(4);
                    continue;
                }
                int w = word(a);
                if (w != 0 && w != 0x60000000 && startLike(a) && make(a)) {
                    n++;
                    Function g = getFunctionAt(a);
                    a = g != null ? g.getBody().getMaxAddress().add(1) : a.add(4);
                    continue;
                }
                a = a.add(4);
            }
        }
        return n;
    }
}

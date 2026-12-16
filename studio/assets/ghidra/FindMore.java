// GCRecomp Studio: find the functions analysis missed, after auto-analysis.
//  * Code no function covers: every run of real instructions in the code
//    sections outside a function becomes one (after a blr, padding or a
//    function's end).
//  * Functions only reached through pointers: vtables, callback and state
//    tables in the data sections point at code that nothing calls directly.
// New functions are analysed, then listed in symbols.txt format in
// <out>/new_functions.txt (addresses symbols.txt has no symbol for).
// Then it derives what the odd functions are:
//  * Branch stubs ("b X" alone): thunks when X is code; export entries
//    (data, not code) when X is data -> <out>/export_table.txt.
//  * Return values the calling convention can't see: 64-bit results in
//    r3:r4 and float results in f1, from how callers use those registers,
//    plus the runtime's 64-bit helpers -> <out>/derived_signatures.txt.
// Args: <out dir> [symbols.txt]
// @category GCRecomp

import ghidra.app.decompiler.DecompInterface;
import ghidra.app.decompiler.DecompileResults;
import ghidra.app.script.GhidraScript;
import ghidra.program.model.pcode.HighFunctionDBUtil;
import ghidra.program.model.address.Address;
import ghidra.program.model.data.*;
import ghidra.program.model.lang.Register;
import ghidra.program.model.listing.Function;
import ghidra.program.model.listing.Instruction;
import ghidra.program.model.listing.Parameter;
import ghidra.program.model.listing.ParameterImpl;
import ghidra.program.model.listing.ReturnParameterImpl;
import ghidra.program.model.listing.VariableStorage;
import ghidra.program.model.listing.CodeUnit;
import ghidra.program.model.mem.Memory;
import ghidra.program.model.mem.MemoryBlock;
import ghidra.program.model.symbol.RefType;
import ghidra.program.model.symbol.SourceType;
import ghidra.program.model.symbol.Symbol;
import java.io.File;
import java.io.PrintWriter;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.util.*;

public class FindMore extends GhidraScript {
    /// Function ranges from symbols.txt: start -> end.
    private final TreeMap<Long, Long> knownRanges = new TreeMap<>();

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
                        long a = Long.parseLong(l.substring(x + 3, e).trim(), 16);
                        known.add(a);
                        int s = l.indexOf("size:0x");
                        if (l.contains("type:function") && s > 0) {
                            String sz = l.substring(s + 7).split("\\s")[0];
                            knownRanges.put(a, a + Long.parseLong(sz, 16));
                        }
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
        // What the remaining odd functions really are.
        int[] stubs = exportStubs(out);
        int helpers = knownSignatures();
        int[] returns = deriveReturns(out);
        println(String.format("Derived: %d branch stubs made thunks, %d stubs that point at data made export entries (%s); "
            + "%d runtime helper signatures; %d functions return 64 bits (r3:r4), %d return a float (f1) (%s)",
            stubs[0], stubs[1], new File(out, "export_table.txt").getName(), helpers, returns[0], returns[1],
            new File(out, "derived_signatures.txt").getName()));
        int after = currentProgram.getFunctionManager().getFunctionCount();
        // New functions, in symbols.txt form.
        int listed = 0;
        try (PrintWriter w = new PrintWriter(new File(out, "new_functions.txt"), "UTF-8")) {
            w.println("// Functions Ghidra found that symbols.txt doesn't have (symbols.txt format).");
            for (Function f : currentProgram.getFunctionManager().getFunctions(true)) {
                long a = f.getEntryPoint().getOffset();
                MemoryBlock b = currentProgram.getMemory().getBlock(f.getEntryPoint());
                if (known.contains(a) || b == null || !b.isExecute()) continue;
                // Inside a function symbols.txt already has (one Ghidra couldn't
                // build, such as Reset's cache code): part of it, not a new one.
                Map.Entry<Long, Long> in = knownRanges.floorEntry(a);
                if (in != null && a < in.getValue()) continue;
                long size = f.getBody().getMaxAddress().getOffset() - a + 1;
                w.println(String.format("fn_%08X = .text:0x%08X; // type:function size:0x%X scope:global", a, a, size));
                listed++;
            }
        }
        println(String.format("FindMore: %d -> %d functions (+%d from pointer tables, +%d from uncovered code); %d not in symbols.txt -> %s",
            before, after, fromPointers, fromGaps, listed, new File(out, "new_functions.txt")));
    }

    /// The target of an unconditional relative branch without link (`b X`), or null.
    private Address branchTarget(Address a) {
        int w = word(a);
        if ((w >>> 26) != 18 || (w & 3) != 0) return null;
        int disp = (w & 0x03FFFFFC) << 6 >> 6;
        try {
            return a.addNoWrap(disp);
        } catch (Exception e) {
            return null;
        }
    }

    /// One-instruction functions that are only `b X`.
    ///  * X is code: a thunk (callers then show X itself, not a copy of X's
    ///    body with the registers it saves/restores as unaff_).
    ///  * X is data: not code at all. Linkers put tables of such branches at the
    ///    end of .text (an export table: each entry encodes the address of an
    ///    exported function or variable). Disassembling them as code gives "bad
    ///    instruction"; they become 4-byte data entries that reference X.
    /// Every entry is listed in export_table.txt.
    private int[] exportStubs(File out) throws Exception {
        List<Function> stubs = new ArrayList<>();
        for (Function f : currentProgram.getFunctionManager().getFunctions(true)) {
            if (f.getBody().getNumAddresses() == 4 && branchTarget(f.getEntryPoint()) != null) stubs.add(f);
        }
        // Runs of stubs next to each other are a table.
        Set<Long> inTable = new HashSet<>();
        for (int i = 0; i < stubs.size(); ) {
            int j = i;
            while (j + 1 < stubs.size()
                && stubs.get(j + 1).getEntryPoint().getOffset() == stubs.get(j).getEntryPoint().getOffset() + 4) j++;
            if (j - i + 1 >= 16) {
                for (int k = i; k <= j; k++) inTable.add(stubs.get(k).getEntryPoint().getOffset());
            }
            i = j + 1;
        }
        int thunks = 0, data = 0;
        try (PrintWriter w = new PrintWriter(new File(out, "export_table.txt"), "UTF-8")) {
            w.println("// One-instruction branch stubs (b X). table = part of a run of 16+ stubs (an export table at the end of .text).");
            w.println("// stub,target,target_name,kind,in_table");
            for (Function f : stubs) {
                Address a = f.getEntryPoint();
                Address t = branchTarget(a);
                boolean table = inTable.contains(a.getOffset());
                String name = f.getName();
                if (executable(t)) {
                    Function tf = getFunctionAt(t);
                    if (tf == null && make(t)) tf = getFunctionAt(t);
                    if (tf == null || tf.equals(f)) continue;
                    try {
                        f.setThunkedFunction(tf);
                        thunks++;
                    } catch (Exception e) {
                        continue;
                    }
                    w.println(String.format("%08X,%08X,%s,function,%s", a.getOffset(), t.getOffset(), tf.getName(), table));
                } else {
                    Symbol ts = getSymbolAt(t);
                    String tname = ts != null ? ts.getName() : String.format("DAT_%08X", t.getOffset());
                    MemoryBlock tb = currentProgram.getMemory().getBlock(t);
                    String kind = tb == null ? "unmapped" : tb.isInitialized() ? "data" : "bss";
                    try {
                        removeFunction(f);
                        clearListing(a, a.add(3));
                        createDWord(a);
                        createLabel(a, name, true);
                        currentProgram.getReferenceManager().addMemoryReference(a, t, RefType.DATA, SourceType.ANALYSIS, 0);
                        setPlateComment(a, String.format("%s entry: \"b %s\" encodes the address of %s (%s, %s); it is not code",
                            table ? "Export table" : "Branch stub", tname, tname, kind, tb == null ? "?" : tb.getName()));
                        data++;
                    } catch (Exception e) {
                        printerr("Couldn't turn " + name + " into an export entry: " + e.getMessage());
                        continue;
                    }
                    w.println(String.format("%08X,%08X,%s,%s,%s", a.getOffset(), t.getOffset(), tname, kind, table));
                }
            }
        }
        return new int[] {thunks, data};
    }

    private Register reg(String n) {
        return currentProgram.getRegister(n);
    }

    private VariableStorage storage(String... regs) throws Exception {
        Register[] r = new Register[regs.length];
        for (int i = 0; i < regs.length; i++) r[i] = reg(regs[i]);
        return new VariableStorage(currentProgram, r);
    }

    /// Exact signatures of the CodeWarrior runtime's 64-bit helpers and the OS
    /// time functions. The EABI passes a 64-bit value in a register pair
    /// starting at an odd register (r3:r4, r5:r6, ...), which the calling
    /// convention can't express by itself; without this, callers show the
    /// halves as separate ints and the result's low half as extraout_r4.
    private int knownSignatures() {
        DataType ll = LongLongDataType.dataType, ull = UnsignedLongLongDataType.dataType;
        DataType i = IntegerDataType.dataType, ptr = PointerDataType.dataType;
        Object[][] sigs = {
            {"__div2i", ll, "a", ll, "r3,r4", "b", ll, "r5,r6"},
            {"__div2u", ull, "a", ull, "r3,r4", "b", ull, "r5,r6"},
            {"__mod2i", ll, "a", ll, "r3,r4", "b", ll, "r5,r6"},
            {"__mod2u", ull, "a", ull, "r3,r4", "b", ull, "r5,r6"},
            {"__shl2i", ll, "a", ll, "r3,r4", "n", i, "r5"},
            {"__shr2i", ll, "a", ll, "r3,r4", "n", i, "r5"},
            {"__shr2u", ull, "a", ull, "r3,r4", "n", i, "r5"},
            {"OSGetTime", ll},
            {"OSGetSystemTime", ll},
            {"__OSGetSystemTime", ll},
            {"OSTicksToCalendarTime", VoidDataType.dataType, "ticks", ll, "r3,r4", "td", ptr, "r5"},
            {"OSCalendarTimeToTicks", ll, "td", ptr, "r3"},
            {"OSSetAlarm", VoidDataType.dataType, "alarm", ptr, "r3", "tick", ll, "r5,r6", "handler", ptr, "r7"},
            {"OSSetPeriodicAlarm", VoidDataType.dataType, "alarm", ptr, "r3", "start", ll, "r5,r6", "period", ll, "r7,r8", "handler", ptr, "r9"},
        };
        int n = 0;
        for (Object[] s : sigs) {
            for (Function f : getGlobalFunctions((String) s[0])) {
                try {
                    DataType ret = (DataType) s[1];
                    ReturnParameterImpl rv = ret.getLength() == 8
                        ? new ReturnParameterImpl(ret, storage("r3", "r4"), currentProgram)
                        : new ReturnParameterImpl(ret, currentProgram);
                    List<Parameter> ps = new ArrayList<>();
                    for (int k = 2; k + 2 < s.length; k += 3) {
                        ps.add(new ParameterImpl((String) s[k], (DataType) s[k + 1], storage(((String) s[k + 2]).split(",")),
                            currentProgram, SourceType.ANALYSIS));
                    }
                    f.updateFunction(null, rv, ps, Function.FunctionUpdateType.CUSTOM_STORAGE, true, SourceType.ANALYSIS);
                    n++;
                } catch (Exception e) {
                    printerr("Couldn't set the signature of " + s[0] + ": " + e.getMessage());
                }
            }
        }
        return n;
    }

    private static boolean reads(Instruction ins, Register r) {
        for (Object o : ins.getInputObjects()) if (r.equals(o)) return true;
        return false;
    }

    private static boolean writes(Instruction ins, Register r) {
        for (Object o : ins.getResultObjects()) if (r.equals(o)) return true;
        return false;
    }

    private boolean bodyWrites(Function f, Register r) {
        for (Instruction ins : currentProgram.getListing().getInstructions(f.getBody(), true)) {
            if (writes(ins, r)) return true;
            // A tail call returns whatever the callee returned.
            if (ins.getFlowType().isJump() && !ins.getFlowType().isConditional()
                && ins.getFlows().length > 0 && getFunctionAt(ins.getFlows()[0]) != null) return true;
        }
        return false;
    }

    /// Return values the calling convention can't see: after "bl F" the caller
    /// reads r4 (the low half of a 64-bit result in r3:r4) or f1 (a float
    /// result) before writing it. The compiler never keeps a volatile register
    /// across a call, so such a read is F's result: F gets an 8-byte or float
    /// return type, and its callers show one value instead of extraout_r4 /
    /// extraout_f1.
    private int[] deriveReturns(File out) throws Exception {
        Register r4 = reg("r4"), f1 = reg("f1");
        Map<Function, int[]> votes = new HashMap<>(); // {r4 reads, f1 reads, single-precision uses}
        for (Instruction ins : currentProgram.getListing().getInstructions(true)) {
            if (monitor.isCancelled()) break;
            if (!ins.getFlowType().isCall() || ins.getFlowType().isComputed() || ins.getFlows().length == 0) continue;
            Function callee = getFunctionAt(ins.getFlows()[0]);
            if (callee == null) continue;
            if (callee.isThunk()) callee = callee.getThunkedFunction(true);
            boolean w4 = false, wf = false;
            Instruction n = ins.getNext();
            Address expect = ins.getFallThrough();
            for (int k = 0; k < 16 && n != null && expect != null && n.getAddress().equals(expect); k++) {
                int[] v = votes.computeIfAbsent(callee, x -> new int[3]);
                if (!w4 && reads(n, r4)) {
                    v[0]++;
                    w4 = true;
                }
                if (!wf && reads(n, f1)) {
                    v[1]++;
                    String m = n.getMnemonicString().toLowerCase();
                    if (m.endsWith("s") || m.startsWith("frsp") || m.startsWith("stfs") || m.startsWith("ps_")) v[2]++;
                    wf = true;
                }
                if (writes(n, r4)) w4 = true;
                if (writes(n, f1)) wf = true;
                if (w4 && wf) break;
                if (n.getFlowType().isCall() || n.getFlowType().isJump() || n.getFlowType().isTerminal()) break;
                expect = n.getFallThrough();
                n = n.getNext();
            }
        }
        int wide = 0, flt = 0;
        DecompInterface dec = new DecompInterface();
        dec.openProgram(currentProgram);
        try (PrintWriter w = new PrintWriter(new File(out, "derived_signatures.txt"), "UTF-8")) {
            w.println("// Return types derived from how callers use registers after calling (address,name,return,evidence).");
            for (Map.Entry<Function, int[]> e : votes.entrySet()) {
                Function f = e.getKey();
                int[] v = e.getValue();
                DataType cur = f.getReturnType();
                try {
                    // Inline helpers (_savegpr_NN, ...) leave r4/f1 alone: callers keep their own.
                    if (f.isInline()) continue;
                    if (v[0] > 0 && cur.getLength() < 8 && f.getSignatureSource() != SourceType.USER_DEFINED
                        && bodyWrites(f, r4)) {
                        keepParameters(dec, f);
                        f.setReturnType(LongLongDataType.dataType, SourceType.ANALYSIS);
                        w.println(String.format("%08X,%s,longlong (r3:r4),%d callers read r4 after the call",
                            f.getEntryPoint().getOffset(), f.getName(), v[0]));
                        wide++;
                    } else if (v[1] > 0 && !(cur instanceof AbstractFloatDataType) && cur.getLength() <= 4
                        && !(v[0] > 0) && f.getSignatureSource() != SourceType.USER_DEFINED && bodyWrites(f, f1)) {
                        int kind = floatKind(f, f1);
                        DataType t = kind > 0 || kind == 0 && v[2] * 2 >= v[1] ? FloatDataType.dataType : DoubleDataType.dataType;
                        keepParameters(dec, f);
                        f.setReturnType(t, SourceType.ANALYSIS);
                        w.println(String.format("%08X,%s,%s (f1),%d callers read f1 after the call",
                            f.getEntryPoint().getOffset(), f.getName(), t.getName(), v[1]));
                        flt++;
                    }
                } catch (Exception ex) {
                    printerr("Couldn't set the return type of " + f.getName() + ": " + ex.getMessage());
                }
            }
        } finally {
            dec.dispose();
        }
        return new int[] {wide, flt};
    }

    /// Setting a return type locks the whole signature. Commit the parameters
    /// the decompiler finds first, or they'd be lost and show up as in_rN.
    private void keepParameters(DecompInterface dec, Function f) throws Exception {
        if (f.getSignatureSource() != SourceType.DEFAULT) return;
        DecompileResults r = dec.decompileFunction(f, 60, monitor);
        if (r != null && r.decompileCompleted() && r.getHighFunction() != null) {
            HighFunctionDBUtil.commitParamsToDatabase(r.getHighFunction(), true,
                HighFunctionDBUtil.ReturnCommitOption.NO_COMMIT, SourceType.ANALYSIS);
        }
    }

    /// Whether a function computes f1 in single (1) or double (-1) precision; 0 if unclear.
    private int floatKind(Function f, Register f1) {
        int single = 0, dbl = 0;
        for (Instruction ins : currentProgram.getListing().getInstructions(f.getBody(), true)) {
            if (!writes(ins, f1)) continue;
            String m = ins.getMnemonicString().toLowerCase();
            if (m.startsWith("fmr") || m.startsWith("fneg") || m.startsWith("fabs") || m.startsWith("fnabs")) continue;
            if (m.endsWith("s") || m.endsWith("s.") || m.startsWith("frsp") || m.startsWith("lfs") || m.startsWith("psq_l") || m.startsWith("ps_")) single++;
            else dbl++;
        }
        return single > 0 && dbl == 0 ? 1 : dbl > 0 && single == 0 ? -1 : 0;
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

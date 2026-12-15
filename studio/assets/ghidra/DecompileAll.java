// GCRecomp Studio: decompile every function to C pseudocode.
// Writes <out>/all_functions.c, <out>/functions/<ADDR>_<name>.c, functions.csv
// and quality.txt.
//  * Thunks (a single "b X") are written as one line naming X.
//  * CodeWarrior's register save/restore helpers (_savegpr_NN, ...) are
//    inlined into their callers; their own entry says so instead of showing
//    the caller's registers as unaff_.
//  * What Ghidra can't resolve by itself (unaff_, extraout_, in_) is
//    explained in a "Derived:" comment above the function: whose register
//    value it is and why.
// @category GCRecomp

import ghidra.app.decompiler.DecompInterface;
import ghidra.app.decompiler.DecompileOptions;
import ghidra.app.decompiler.DecompileResults;
import ghidra.app.script.GhidraScript;
import ghidra.program.model.listing.Function;
import ghidra.program.model.listing.FunctionIterator;
import java.io.File;
import java.io.FileWriter;
import java.io.PrintWriter;
import java.util.*;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

public class DecompileAll extends GhidraScript {
    private static final Pattern LADDER = Pattern.compile("_(save|rest)(gpr|fpr)_(\\d+)");
    private static final Pattern UNAFF = Pattern.compile("\\bunaff_([A-Za-z]+\\d*)\\b");
    private static final Pattern EXTRAOUT = Pattern.compile("\\bextraout_([A-Za-z]+\\d*)\\b");
    private static final Pattern IN_REG = Pattern.compile("\\bin_(r\\d+|f\\d+|GQR\\d+|cr\\d+)\\b");

    @Override
    public void run() throws Exception {
        String[] args = getScriptArgs();
        File out = new File(args.length > 0 ? args[0] : "decompiled");
        File dir = new File(out, "functions");
        dir.mkdirs();
        DecompInterface d = new DecompInterface();
        DecompileOptions opts = new DecompileOptions();
        opts.grabFromProgram(currentProgram);
        d.setOptions(opts);
        d.toggleCCode(true);
        d.toggleSyntaxTree(true);
        d.setSimplificationStyle("decompile");
        d.openProgram(currentProgram);
        // Quality counts (quality.txt): what makes decompiled code wrong or hard to read.
        String[] marks = {"halt_baddata", "Bad instruction", "unaff_", "in_r", "extraout_",
            "UNRECOVERED_JUMPTABLE", "Removing unreachable block", "DAT_", "FUN_", "LAB_"};
        long[] hits = new long[marks.length];
        long[] funcsWith = new long[marks.length];
        int total = currentProgram.getFunctionManager().getFunctionCount();
        int n = 0, ok = 0, thunks = 0, helpers = 0, context = 0, unaffOpen = 0, extraOpen = 0;
        try (PrintWriter all = new PrintWriter(new FileWriter(new File(out, "all_functions.c")));
             PrintWriter idx = new PrintWriter(new FileWriter(new File(out, "functions.csv")))) {
            all.println("// Decompiled by Ghidra through GCRecomp Studio.");
            all.println("// This is pseudocode for reading and reverse engineering; it does not compile as is.");
            idx.println("address,name,size,file");
            FunctionIterator it = currentProgram.getFunctionManager().getFunctions(true);
            while (it.hasNext() && !monitor.isCancelled()) {
                Function f = it.next();
                n++;
                String c;
                Matcher lad = LADDER.matcher(f.getName());
                if (f.isThunk() && f.getThunkedFunction(false) != null) {
                    Function t = f.getThunkedFunction(false);
                    c = String.format("// Thunk: a single branch to %s (%08X). Calls to %s run %s.\n",
                        t.getName(), t.getEntryPoint().getOffset(), f.getName(), t.getName());
                    thunks++;
                    ok++;
                } else if (lad.find()) {
                    int r = Integer.parseInt(lad.group(3));
                    boolean save = lad.group(1).equals("save");
                    String kind = lad.group(2).equals("gpr") ? "r" : "f";
                    c = String.format("// CodeWarrior register %s helper: %s %s%d..%s31 %s the caller's stack frame.\n"
                        + "// Not a function of its own: it is inlined into its callers, whose C shows no unaff_ for it.\n",
                        save ? "save" : "restore", save ? "stores" : "loads", kind, r, kind, save ? "into" : "from");
                    helpers++;
                    ok++;
                } else {
                    DecompileResults res = d.decompileFunction(f, 60, monitor);
                    if (res != null && res.decompileCompleted() && res.getDecompiledFunction() != null) {
                        c = res.getDecompiledFunction().getC();
                        ok++;
                        for (int k = 0; k < marks.length; k++) {
                            int cnt = 0, at = 0;
                            while ((at = c.indexOf(marks[k], at)) >= 0) {
                                cnt++;
                                at += marks[k].length();
                            }
                            hits[k] += cnt;
                            if (cnt > 0) funcsWith[k]++;
                        }
                        String derived = derive(c);
                        if (derived.startsWith("CONTEXT")) {
                            context++;
                            derived = derived.substring(7);
                        } else if (c.contains("unaff_")) {
                            unaffOpen++;
                        }
                        if (c.contains("extraout_")) extraOpen++;
                        c = derived + c;
                    } else {
                        c = "// " + f.getName() + ": decompile failed: "
                            + (res == null ? "" : res.getErrorMessage()) + "\n";
                    }
                }
                String addr = String.format("%08X", f.getEntryPoint().getOffset());
                String file = addr + "_" + f.getName().replaceAll("[^A-Za-z0-9_.-]", "_") + ".c";
                if (file.length() > 120) {
                    file = file.substring(0, 118) + ".c";
                }
                all.println("// " + addr + " " + f.getName());
                all.println(c);
                try (PrintWriter w = new PrintWriter(new FileWriter(new File(dir, file)))) {
                    w.println("// " + addr + " " + f.getName());
                    w.print(c);
                }
                idx.println(addr + "," + f.getName() + "," + f.getBody().getNumAddresses() + "," + file);
                if (n % 250 == 0) {
                    println("Decompiled " + n + " / " + total);
                }
            }
        }
        d.dispose();
        try (PrintWriter q = new PrintWriter(new FileWriter(new File(out, "quality.txt")))) {
            q.println("functions " + n);
            q.println("decompiled " + ok);
            q.println("failed " + (n - ok));
            for (int k = 0; k < marks.length; k++) {
                q.println(marks[k] + " " + hits[k] + " in " + funcsWith[k] + " functions");
            }
            q.println("thunks " + thunks + " (one line each, see export_table.txt)");
            q.println("register helpers " + helpers + " (inlined into callers)");
            q.println("unaff_ in register-context code " + context + " functions (expected: they save/restore the caller's registers)");
            q.println("unaff_ elsewhere " + unaffOpen + " functions (explained in each function's Derived comment)");
            q.println("extraout_ " + extraOpen + " functions (explained in each function's Derived comment)");
        }
        println("Decompiled " + ok + " of " + n + " functions to " + out);
    }

    /// A "Derived:" comment explaining the values Ghidra couldn't trace.
    /// Starts with CONTEXT when the function handles a whole register context.
    private static String derive(String c) {
        Set<String> unaff = new TreeSet<>(), extra = new TreeSet<>(), in = new TreeSet<>();
        Matcher m = UNAFF.matcher(c);
        while (m.find()) unaff.add(m.group(1));
        m = EXTRAOUT.matcher(c);
        while (m.find()) extra.add(m.group(1).replaceAll("_\\d+$", ""));
        m = IN_REG.matcher(c);
        while (m.find()) in.add(m.group(1));
        if (unaff.isEmpty() && extra.isEmpty() && in.isEmpty()) return "";
        long gprs = unaff.stream().filter(s -> s.matches("r\\d+")).count();
        StringBuilder b = new StringBuilder("// Derived:\n");
        boolean context = gprs >= 8;
        if (context) {
            b.append("//   Register-context code: it reads ").append(gprs)
                .append(" of the caller's callee-saved registers (").append(String.join(", ", unaff))
                .append(") as data, to save, restore or switch a whole register context.\n");
            b.append("//   unaff_rN here is exactly the caller's rN at entry.\n");
        } else if (!unaff.isEmpty()) {
            for (String r : unaff) {
                if (r.matches("r\\d+")) {
                    b.append("//   unaff_").append(r).append(": not set on every path to where it is read. On such a path it is the caller's ")
                        .append(r).append("\n")
                        .append("//     (callee-saved), unchanged. Often that path can't happen (the condition that sets it and the one\n")
                        .append("//     that reads it are linked); if it can, the original code reads an unset variable there too.\n");
                } else if (r.startsWith("GQR")) {
                    b.append("//   unaff_").append(r).append(": paired-single quantization register as the caller left it (set at boot by OSInit/game setup).\n");
                } else {
                    b.append("//   unaff_").append(r).append(": the caller's ").append(r).append(" at entry.\n");
                }
            }
        }
        for (String r : extra) {
            if (r.equals("var")) {
                b.append("//   extraout_var: the other half of a value a callee returned in a register pair.\n");
            } else {
                b.append("//   extraout_").append(r).append(": a value a callee left in ").append(r)
                    .append(" (an extra or wider result than its signature says).\n");
            }
        }
        for (String r : in) {
            b.append("//   in_").append(r).append(": ").append(r)
                .append(r.equals("r11") ? " as set up by the caller (CodeWarrior passes the frame for _savegpr/_restgpr and varargs in r11).\n"
                    : r.matches("f\\d+") ? " as the caller left it (a callee-saved float register this function reads before setting).\n"
                    : " as the caller left it at entry.\n");
        }
        return (context ? "CONTEXT" : "") + b;
    }
}

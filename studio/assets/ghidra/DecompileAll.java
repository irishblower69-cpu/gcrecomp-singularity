// GCRecomp Studio: decompile every function to C pseudocode.
// Writes <out>/all_functions.c, <out>/functions/<ADDR>_<name>.c and functions.csv.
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

public class DecompileAll extends GhidraScript {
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
        int n = 0, ok = 0;
        try (PrintWriter all = new PrintWriter(new FileWriter(new File(out, "all_functions.c")));
             PrintWriter idx = new PrintWriter(new FileWriter(new File(out, "functions.csv")))) {
            all.println("// Decompiled by Ghidra through GCRecomp Studio.");
            all.println("// This is pseudocode for reading and reverse engineering; it does not compile as is.");
            idx.println("address,name,size,file");
            FunctionIterator it = currentProgram.getFunctionManager().getFunctions(true);
            while (it.hasNext() && !monitor.isCancelled()) {
                Function f = it.next();
                n++;
                DecompileResults r = d.decompileFunction(f, 60, monitor);
                String c;
                if (r != null && r.decompileCompleted() && r.getDecompiledFunction() != null) {
                    c = r.getDecompiledFunction().getC();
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
                } else {
                    c = "// " + f.getName() + ": decompile failed: "
                        + (r == null ? "" : r.getErrorMessage()) + "\n";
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
        }
        println("Decompiled " + ok + " of " + n + " functions to " + out);
    }
}

// GCRecomp Studio: decompile every function to C pseudocode.
// Writes <out>/all_functions.c, <out>/functions/<ADDR>_<name>.c and functions.csv.
// @category GCRecomp

import ghidra.app.decompiler.DecompInterface;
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
        d.openProgram(currentProgram);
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
        println("Decompiled " + ok + " of " + n + " functions to " + out);
    }
}

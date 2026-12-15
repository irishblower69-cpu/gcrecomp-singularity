// GCRecomp Studio: name functions and data from a decomp-toolkit symbols.txt
// before auto-analysis, and point r13/r2 at the small-data areas.
// @category GCRecomp

import ghidra.app.script.GhidraScript;
import ghidra.program.model.address.Address;
import ghidra.program.model.lang.Register;
import ghidra.program.model.symbol.SourceType;
import java.math.BigInteger;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;

public class ApplySymbols extends GhidraScript {
    @Override
    public void run() throws Exception {
        String[] args = getScriptArgs();
        // args[1], args[2]: r13 / r2 values from the startup code ("-" = unknown).
        for (int i = 1; i <= 2 && i < args.length; i++) {
            if (args[i].startsWith("0x")) {
                setReg(i == 1 ? "r13" : "r2", Long.parseLong(args[i].substring(2), 16));
            }
        }
        if (args.length < 1 || !Files.isRegularFile(Paths.get(args[0]))) {
            println("No symbols file; Ghidra will find functions on its own.");
            return;
        }
        Path path = Paths.get(args[0]);
        int funcs = 0, labels = 0;
        for (String line : Files.readAllLines(path, StandardCharsets.UTF_8)) {
            int eq = line.indexOf(" = ");
            int x = line.indexOf(":0x", Math.max(eq, 0));
            int end = line.indexOf(';', Math.max(x, 0));
            if (eq < 0 || x < 0 || end < 0) {
                continue;
            }
            String name = line.substring(0, eq).trim();
            long a;
            try {
                a = Long.parseLong(line.substring(x + 3, end).trim(), 16);
            } catch (NumberFormatException e) {
                continue;
            }
            if (name.equals("_SDA_BASE_")) {
                setReg("r13", a);
            } else if (name.equals("_SDA2_BASE_")) {
                setReg("r2", a);
            }
            Address addr = toAddr(a);
            if (!currentProgram.getMemory().contains(addr)) {
                continue;
            }
            try {
                createLabel(addr, name, true, SourceType.IMPORTED);
                if (line.contains("type:function")) {
                    if (getFunctionAt(addr) == null) {
                        disassemble(addr);
                        createFunction(addr, name);
                    }
                    funcs++;
                } else {
                    labels++;
                }
            } catch (Exception e) {
                // Names Ghidra doesn't accept are skipped.
            }
        }
        println("Applied " + funcs + " functions and " + labels + " labels from " + path);
    }

    private void setReg(String r, long v) throws Exception {
        Register reg = currentProgram.getRegister(r);
        currentProgram.getProgramContext().setValue(reg, currentProgram.getMinAddress(),
            currentProgram.getMaxAddress(), BigInteger.valueOf(v));
        println("Set " + r + " = 0x" + Long.toHexString(v));
    }
}

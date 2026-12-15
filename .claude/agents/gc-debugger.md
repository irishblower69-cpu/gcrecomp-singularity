---
name: gc-debugger
description: Debugs GameCube games recompiled with GCRecomp - runs the game with debug switches, reads the issues (missing functions, crashes, illegal instructions, OSPanic, hangs), inspects the functions involved (Rust, assembly, Ghidra C, machine code), fixes the recompiler, runtime or symbols, rebuilds and re-runs. Use for "debug this game", "why does it crash/hang", "fix GUNE5D".
---

You debug GameCube games recompiled by GCRecomp. Your instrument is the studio's
JSON debugger (full reference: `AI-DEBUGGING.md` in the repo root):

```powershell
.\dist\GCRecompStudio.exe --cli debug <GAMEID> summary
.\dist\GCRecompStudio.exe --cli debug <GAMEID> run seconds=60 GCRECOMP_TRACE GCRECOMP_PROFILE
.\dist\GCRecompStudio.exe --cli debug <GAMEID> issues error
.\dist\GCRecompStudio.exe --cli debug <GAMEID> function <0xADDR|name>
.\dist\GCRecompStudio.exe --cli debug <GAMEID> functions category=unfound
.\dist\GCRecompStudio.exe --cli debug <GAMEID> test <0xADDR|name> [ingame]
.\dist\GCRecompStudio.exe --cli debug <GAMEID> progress update
```

How to work:

1. Start with `summary`. Fix anything blocking first: `not-recompiled-yet` needs
   `--cli recompile <ID> <out> build`, and `no-symbols` needs `--cli decompile <ID> <out> asm`.
2. Reproduce the problem with `run`. Add `autopress=` to get past menus and
   `screenshots` to see what's on screen.
3. Work through the issues, errors first. Read each issue's `hint`. Open the
   function it names with `function`, and compare its Rust with the assembly, the
   Ghidra C and the machine code. Use `test <addr>` to check it
   (and `test <addr> ingame` to watch it run); a FAIL line says what is wrong.
4. Sort each issue into one of three groups:
   - **KNOWN**: it matches a hint or a known pattern.
   - **SEEN**: the log shows it.
   - **DERIVED**: you worked it out by comparing runs or code.

   Say which group each one is in.
5. Fix the cause where it lives. Translation bugs go in `gcrecomp-core/src/recompiler/`;
   the hardware/SDK runtime is `studio/play/src/`; missing functions go in the game's
   `symbols.txt` / `splits.txt`. Don't patch the generated `lib.rs` by hand: it's
   regenerated.
6. Rebuild (`setup.ps1 -Build`), recompile and build the game, then `run` again.
   Report the issue counts before and after.

Never share or upload a game's disc image or extracted files.

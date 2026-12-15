# Debugging recompiled games with an AI agent

GCRecomp Studio's **Debug** page has a command-line twin that prints JSON, so an
AI agent (Claude Code, a script, CI) can do everything the page does: list
functions, read any function's code, run the game with debug switches, and read
the problems it hit, each tied to the function involved.

```powershell
.\dist\GCRecompStudio.exe --cli debug <GAMEID> <command> [args] [rec=<dir>] [dec=<dir>]
```

- `<GAMEID>` is a library game, e.g. `GUNE5D`. `--cli debug help` lists the games.
- The recompile and decompile folders come from the studio settings (`studio.ini`,
  default `dist\projects`). Override them with `rec=<dir>` / `dec=<dir>`.
- JSON goes to **stdout**. Progress from `run` goes to stderr.
- Exit code 0 means success. On failure you get `{"ok": false, "error": "..."}` and
  exit code 1.

## Commands

| Command | Returns |
|---|---|
| `summary` | paths (and which exist), function counts by status, issue counts by kind, last run |
| `functions [text] [category=C] [status=S] [limit=N]` | functions matching a name/address fragment, with counts per category. `C` = `found`, `unfound`, `unmatched`; `S` = `recompiled`, `hle`, `stub`, `missing`, `not-built` |
| `progress [update] [short]` | progress of each piece of the game: the source files from splits.txt, or libraries guessed from function names. Gives found/unmatched/unfound counts and test PASS/WARN/FAIL counts. `update` recounts everything and tests every function (a few seconds), then saves `debug\progress.json` with a history of earlier updates |
| `test <0xADDR\|name> [ingame] [seconds=30] [autopress=...]` | tests one function and returns PASS/WARN/FAIL with a line per check (see below); the log is saved under `debug\tests\` |
| `function <0xADDR\|name>` | one function: status, size, section, callers, callees, issues, **Rust**, **assembly**, **Ghidra C**, **machine code**. An address inside a function finds that function |
| `issues [kind\|error\|warning\|info]` | static and last-run issues, most severe first, each with `hint` (what to try) |
| `run [seconds=30] [SWITCH ...] [NAME=VALUE ...] [autopress=...] [screenshots] [log=debug]` | starts `game.exe`, saves the log to `<ID>-recompiled\debug\run-<time>.log`, returns that run's issues, call trace and hot functions |
| `log` | the last run again (no new run) |
| `switches` | the debug switches `run` accepts |

### Found, unfound, unmatched

- `found`: the function has code (recompiled or replaced by the runtime) and a real name.
- `unfound`: the function is known but has no working code. Either it isn't in the
  generated code, it's a failed stub, or the running game called it (the last run
  logged it) without it being recompiled. Addresses the game called that aren't
  known functions at all show up as `unknown_XXXXXXXX`.
- `unmatched`: the function has code but no matching symbol, only a generated name
  such as `fn_80010850`.

### Testing one function

`test` checks the generated code against the original machine code:
- Every instruction decodes.
- Every direct call (`bl`) goes to a function that has code, and the Rust makes that call.
- The function ends with a return or branch, so its bounds look right.
- Branches that leave the function are flagged.
- It's reachable through the dispatcher.
- Anything the last run reported in it is included.

With `ingame`, the game first runs with `GCRECOMP_WATCH=<address>`, which logs every
call into the function with its arguments (r3-r8, f1) and caller. The test then
reports how often it ran, from where, and whether anything failed inside it. Games
built before watching existed say so in the test; rebuild them to fix that.

### Progress

`progress update` tests every function. Its result has one entry per piece, so
you can see which source files are complete and which still have
unmatched/unfound functions or failing tests. Run it after each fix and compare
`overall` with the last entry of `history` to confirm the fix helped.

### Function status

- `recompiled`: the function was translated to Rust.
- `hle`: the runtime replaces it with its own implementation (SDK: OS, GX, DVD, PAD, ...).
- `stub`: translation failed and the recompiler emitted an empty function. **Bug.**
- `missing`: it's in symbols.txt but the recompiler never emitted it.
- `not-built`: the game hasn't been recompiled yet.

### Issue kinds

| Kind | Source | Meaning |
|---|---|---|
| `missing-function` | run | the game called an address with no recompiled function. `addr` is the caller |
| `illegal-instruction` | run | execution reached a word that isn't an instruction |
| `crash` | run | Rust panic; `addr` is the recompiled function it happened in |
| `os-panic` | run | the game's own assert (OSPanic) fired |
| `hot-loop` | run | the most-called functions (with `GCRECOMP_PROFILE`): where a hang spins |
| `dvd-file`, `dvd`, `boot`, `hle-symbol` | run | disc, boot and runtime-hook problems |
| `game-message` | run | the game's own debug output (OSReport) reported an error |
| `error`, `warning` | run | any other ERROR/WARN log line |
| `stub`, `not-in-code`, `data-in-code`, `sdk-gap` | static | from the generated code and the SDK report |
| `not-recompiled-yet`, `no-symbols`, `no-game-exe` | static | something is missing for the next step |

### Run switches

`GCRECOMP_TRACE` (call trace), `GCRECOMP_PROFILE` (hot functions every 2 s),
`GCRECOMP_NO_HLE`, `GCRECOMP_NO_THREADS`, `GCRECOMP_FAST_DVD`,
`GCRECOMP_NO_EFB_COPY`, `GCRECOMP_NODEPTH` and `GCRECOMP_NO_CARD`. `GCRECOMP_WATCH=<hex address>`
logs every entry into one function (`GCRECOMP_WATCH_N` sets how many; default 100). Any
`NAME=VALUE` is also passed to the game.

`autopress=600:START,900:A` holds a button for 10 controller polls at each poll
count, which lets you get past menus with no human. `screenshots` saves a PNG
every 300 frames next to the log, so you can check what's on screen.

## Debug tools (Debug > Tools)

The Debug page's **Tools** view, and `debug <ID> tools ...` on the command line,
run the game with runtime debug tools on and read what they wrote. Each run gets
a folder `debug\logs\run-<time>.tools` (`GCRECOMP_TOOLS_DIR`) next to its log.

| Tool | Switch (set by the Tools form) | Output |
|---|---|---|
| CPU state inspector / diff: r0-31, f0-31 as ps0/ps1, CR, LR, CTR, XER, FPSCR, MSR, GQR0-7 decoded, before and after one call, plus the RAM it changed | `GCRECOMP_STATE=addr[:hit]` | state.jsonl |
| Dolphin lockstep compare: stops the original at the same function/hit through Dolphin's GDB stub and diffs registers and memory | `tools dolphin` | dolphin-compare.json |
| Paired-single / GQR view | part of the CPU state | state.jsonl |
| Unmapped indirect jumps (bctr/blrl/function pointers): target, caller, LR, backtrace; "Add to symbols.txt" | always on in a tools run | missing.jsonl |
| Memory viewer (MEM1 and ARAM, big-endian, typed + struct layouts) and snapshot diff | snapshots | snap-*/ram.bin, aram.bin |
| Guard checks: out-of-bounds/unmapped/null/physical-address accesses, log or crash at the first | `GCRECOMP_STRICT_MEM=1` or `=stop` | badmem.jsonl |
| Memory watchpoints (read/write) with backtraces | `GCRECOMP_MEMWATCH=addr[:len][:rw],...` (r, w or rw) | memwatch.jsonl |
| Stack unwinder: LR + r1 back chain to symbol names | in every backtrace | |
| Symbol resolver: name+offset everywhere | always | |
| Call ring buffer: last N calls (time, thread, PC, r3-r6, LR), dumped at a crash | `GCRECOMP_RING=N` | ring.txt, ring-crash.txt |
| Function override / hot swap without a rebuild: skip a function and return r3 | `GCRECOMP_SKIP=addr[=r3],...` | overrides.txt |
| SDK call logger (OS, DVD, VI, PAD, AI, AR, ARQ, CARD, GX, EXI, SI, DSP, AX, DTK) | `GCRECOMP_SDK_LOG=1` | sdk.jsonl, sdk-counts.txt |
| GX FIFO dumper/decoder: every command of a frame | `GCRECOMP_GX_DUMP=frame[:count]` | gx-frame-NNNNN.txt |
| GX state: TEV stages as formulas, textures, blend, depth, alpha test, scissor, viewport, vertex format; RenderDoc markers per draw | the dump; `GCRECOMP_GX_MARKERS=1` | gx-frame-*.txt, snap-*/gx-state.txt |
| MMIO monitor: reads/writes per register and function, polling loops | `GCRECOMP_MMIO_LOG=1` | mmio.jsonl, mmio.txt |
| Threads & interrupts: switches, sleeps, wakes, IRQs, alarms, deadlock (nothing runnable for 3 s) | `GCRECOMP_THREAD_LOG=1` | threads.jsonl |
| Input recorder / playback (also Dolphin .dtm) | `GCRECOMP_INPUT_RECORD=file` (or `1`), `GCRECOMP_INPUT_PLAY=file` | input.gcin |
| Snapshots: RAM, ARAM, registers, backtrace, call ring, GX state, threads, MMIO | `GCRECOMP_DUMP_AT=addr[:hit]`, F5 in the game window, every crash | snap-NNN-label/ |

```powershell
$s = ".\dist\GCRecompStudio.exe"
& $s --cli debug GUNE5D tools run seconds=30 func=OSInitAlarm state dump sdk mmio
& $s --cli debug GUNE5D tools results state
& $s --cli debug GUNE5D tools results missing
& $s --cli debug GUNE5D tools mem 80003100 len=64 layout="u32 a; f32 b"
& $s --cli debug GUNE5D tools addmissing
& $s --cli debug GUNE5D tools dolphin dolphin="C:\Dolphin\Dolphin.exe" mem=80123450:64
```

Limits, honestly:

- **Snapshots can't be loaded back.** A recompiled game's threads run on the PC's own stack, so a
  snapshot is for reading and diffing, not a save state.
- **Guard checks** are bounds checks on every memory access, not OS guard pages: they
  catch addresses outside the GameCube's memory map, not overruns inside RAM.
- **Dolphin compare** needs a Dolphin build with the GDB stub (`GDBPort`). Release builds
  may not have it; the tool says so if it can't connect.
- **.rel modules** aren't loaded by the runtime, so the resolver only knows the DOL's symbols.
- The **CPU state** tool runs the function once between the two dumps, inside the game
  at its real call, so the "after" is that real call's result.

## Naming functions (Functions > Symbols)

Unnamed functions (`fn_8001A4B0`) can get real names before recompiling. Every result goes
into the game's `symbols.txt`, which the recompiler reads. So the generated Rust, native
debuggers and the runtime tools (call trace, crash handler, indirect-jump trap) all use the
same names. A backup is kept, and `symbols undo` restores it.

| Command | What it does |
|---|---|
| `debug <ID> symbols` | counts of named / generic functions and the signature sets available |
| `debug <ID> symbols generate` | `symbols.txt` the dtk-template way: decomp-toolkit's full analysis of `main.dol` (every function boundary, data objects and strings) in `<dec>\<ID>-decomp`. Code it misses is added as `fn_` functions so 100% of the code is covered, then the SDK signatures name what they can. The old file is backed up |
| `debug <ID> symbols coverage` | the share of code covered by functions and the share of functions with real names, plus the first gaps |
| `debug <ID> symbols match [dry]` | fingerprint every function and match it against the built-in SDK signatures plus `<studio>\signatures\*.sig`, then spread names along the call graph |
| `debug <ID> symbols match from=<ID2> [dry]` | the same against another library game with names (another region, revision or demo, or a game on the same engine) |
| `debug <ID> symbols import <file> [dry]` | names by address from a CodeWarrior/Dolphin `.map`, a Ghidra/IDA function CSV, or a decomp-toolkit `symbols.txt` for this exact DOL |
| `debug <ID> symbols dolphin scan [dry]` | Dolphin's function finder (Generate Symbols From > Address): `bl` targets, exception vectors, functions chained after each return; adds what `symbols.txt` lacks |
| `debug <ID> symbols dolphin get` | download Dolphin's signature database `totaldb.dsy` into `<studio>\signatures` |
| `debug <ID> symbols dolphin match [dry]` | name functions from Dolphin signature files in `<studio>\signatures` (`.dsy`, `.csv`, `.mega`), and report how often they agree with names the game already has |
| `debug <ID> symbols dolphin export` | write `<game>\dolphin\<ID>.map` (Symbols > Load Other Map File) plus `.dsy`/`.csv` (Apply Signature File) so Dolphin's debugger shows the same names |
| `debug <ID> symbols learn` | save this game's named functions as `<studio>\signatures\<ID>.sig` |
| `debug <ID> symbols undo` | put `symbols.txt` back as it was before the last match or import |

How matching works:

- **Fingerprint:** each function's instructions with `bl` targets, r2/r13 SDA offsets, and
  the halves of `lis`-built addresses masked out, plus its size. A fingerprint that is unique
  on both sides gives the name.
- **Loose fingerprint:** opcodes only, used for functions of 12+ instructions that are still
  unnamed. It catches the same SDK function from a slightly different SDK version.
- **Call graph:** a matched function calls the same functions, in the same order, as its
  reference, so its callees are named too.
- **Built-in set:** the Dolphin SDK, MSL, TRK, the PPC runtime and zlib, learned from Gauntlet:
  Dark Legacy (888 functions). Games on a newer SDK match less of it. Learn a named game with
  a newer SDK to add more.

Imported names are cleaned into identifiers, so `cPlayer::PostPhysicsUpdate(void)` becomes
`cPlayer__PostPhysicsUpdate`. decomp-toolkit always finds every function boundary. Real names
for all of them need a map, a decomp project or a named copy of the game; signatures only cover
library code.

- **Dolphin signatures:** Dolphin's own checksum, which keeps only opcodes. It agrees with
  Dolphin's `totaldb.dsy` on 92% of Mario Party 7's named functions. Short functions collide,
  so a name is only taken when the size matches, the function has 16+ instructions and the
  checksum is unique in the game. Dolphin itself renames on any hit.

Recompile after naming.

## A typical loop

```powershell
$s = ".\dist\GCRecompStudio.exe"
& $s --cli debug GUNE5D summary
& $s --cli debug GUNE5D run seconds=60 GCRECOMP_TRACE GCRECOMP_PROFILE autopress=600:START screenshots
& $s --cli debug GUNE5D issues error
& $s --cli debug GUNE5D function 0x8001A2B4
& $s --cli debug GUNE5D functions category=unfound
& $s --cli debug GUNE5D test 0x8001A2B4 ingame seconds=60
```

1. Run `summary`. If there's a `not-recompiled-yet` or `no-game-exe` issue, build first:
   `--cli recompile GUNE5D <out> build`.
2. Use `run` with `GCRECOMP_TRACE` and `GCRECOMP_PROFILE` to reproduce the problem.
3. Work through the `issues`, errors first. Each one names a function, so read it
   with `function <addr>`. Compare the Rust against the assembly and C to find the
   mistranslation, the missing symbol or the unhandled hardware access.
4. Fix the cause in the right place:
   - **Translation bug** (`stub`, wrong Rust): `gcrecomp-core/src/recompiler/` (decoder, codegen).
   - **Missing function** (`missing-function`, `not-in-code`): the game's `symbols.txt` / `splits.txt`.
   - **Runtime/hardware** (hang in `hot-loop`, `dvd`, GX): `studio/play/src/` (the generic runtime).
5. Rebuild the studio (`setup.ps1 -Build`), recompile and build the game, then
   `run` again until the issue is gone.

The page's **Copy for AI** button copies a function's full JSON (the same as
`function <addr>`), and **Copy as JSON** on the Issues list copies all issues, ready
to paste into a chat with an AI assistant.

# GCRecomp Studio commands

Every command runs as `GCRecompStudio.exe --cli <command>`, or from the studio's
**Commands** tab (type only `<command>`). `debug` commands print JSON.
This file is generated from `studio/src/commands.rs` (`--cli help md`).

## Studio

| Command | What it does |
|---|---|
| `help` | This list. |
| `deps` | Where every tool and dependency is (or missing). |
| `get <tool>` | Download one dependency (keys as in `deps`: rust, msvc, dtk, ghidra, jdk, python, ninja, ...). |
| `index` | List every game ID the shared data tree has symbols for. |

## Discs

| Command | What it does |
|---|---|
| `disc extract <image> <folder> [nofiles]` | Extract any disc image (ISO/GCM, NKit, RVZ, WIA, GCZ, CISO, WBFS, NFS, TGC) into sys\ + files\, built in (no Dolphin or decomp-toolkit). nofiles: sys\ only. |
| `disc toiso <image> <out.iso>` | Rebuild any disc image into a plain GameCube ISO. |

## Library

| Command | What it does |
|---|---|
| `import <disc\|archive\|dol> [nocopy] [nofiles]` | Add a game to the library: extract it, find symbols, splits and patches. nocopy: don't copy the disc in; nofiles: skip files\. |
| `symbols <ID>` | Download symbols.txt (+ splits.txt) from the game's public decomp project. |
| `mapsyms <ID>` | Take function names from linker maps left on the disc. |

## Build

| Command | What it does |
|---|---|
| `port <disc\|dol\|ID> [out] [widescreen]` | Everything in one go: import, symbols, recompile, build -> game-builds\<Title> (<ID>). |
| `decompile <ID\|dol> <out> [asm] [c]` | asm: decomp-toolkit assembly + symbols.txt/splits.txt; c: Ghidra C for every function (GameCube Loader, symbol maps found on disk loaded automatically, extra functions in c\new_functions.txt, quality in c\quality.txt). Writes <out>\<ID>-decomp. |
| `recompile <ID\|dol> <out> [build] [widescreen] [disc]` | PowerPC -> Rust in <out>\<ID>-recompiled\rust; build: also compile game.exe into game-builds\<Title> (<ID>); disc: put the disc next to it. |
| `nwiirecomp <ID\|dol> <out> [build]` | Recompile with NWiiRecomp instead (PowerPC -> C++ + its HLE runtime) into <out>\<ID>-nwiirecomp: config.toml, export\ (CMake project), run.bat; build: compile it with CMake + MSVC. |
| `nwiirecomp setup` | Download (git clone) and build NWiiRecomp into tools\nwiirecomp (~200 MB with SDL2, tomlplusplus, glad). Its license: personal/non-commercial use only. |
| `report <ID\|dol> <out>` | SDK report of an existing recompile (which Dolphin SDK libraries the game uses and how they're handled). |

## Debug

| Command | What it does |
|---|---|
| `debug help` | The debugger's own command list and library games (JSON). All debug commands print JSON and take [rec=<dir>] [dec=<dir>]. |
| `debug <ID> summary` | Paths, function counts by status, issue counts, last run. |
| `debug <ID> functions [text] [category=found\|unfound\|unmatched] [status=recompiled\|hle\|stub\|missing\|not-built] [limit=N]` | List functions; unfound includes addresses the last run called that aren't recompiled. |
| `debug <ID> function <0xADDR\|name>` | One function: status, callers, callees, issues, Rust, assembly, Ghidra C, machine code. |
| `debug <ID> test <0xADDR\|name> [ingame] [seconds=30] [autopress=...]` | Check one function (decode, calls, bounds, dispatcher, last-run problems); ingame: run the game watching it. Log in debug\tests. |
| `debug <ID> progress [update] [short]` | Progress of every piece of the game; update: recount and test every function, save progress.json. |
| `debug <ID> issues [kind\|error\|warning\|info]` | All issues (static + last run), most severe first, each with a hint. |
| `debug <ID> log` | Issues, call trace and hot functions of the last run. |
| `debug <ID> run [seconds=30] [SWITCH ...] [NAME=VALUE ...] [autopress=600:START,900:A] [screenshots] [log=debug]` | Run game.exe, save the log, return its issues. |
| `debug <ID> switches` | Debug switches for run. |

## Debug tools

| Command | What it does |
|---|---|
| `debug <ID> tools run [seconds=30] [func=<name\|addr>] [hit=1] [state] [dump] [watch] [ring=2000] [mem=addr:len:r\|w\|rw,...] [strict=0\|1\|stop] [sdk] [mmio] [threads] [gx=frame:count] [markers] [skip=name[=r3],...] [record] [play=<.gcin\|.dtm>] [autopress=...]` | Run with the runtime debug tools: CPU state, call ring, backtraces, watchpoints, guards, SDK/MMIO/thread logs, GX dump, snapshots, input record/replay. |
| `debug <ID> tools results [summary\|state\|ring\|memwatch\|badmem\|missing\|sdk\|mmio\|threads\|gx\|snapshots\|crash] [dir=<run-*.tools>]` | Read the latest tools run. |
| `debug <ID> tools mem <addr\|symbol> [len=256] [aram] [snap=N] [layout="u32 a; f32 b"]` | Hex + typed view of memory in a snapshot. |
| `debug <ID> tools diff <snapA> <snapB>` | RAM ranges that differ between two snapshots. |
| `debug <ID> tools addmissing` | Add every missing indirect target of the latest tools run to symbols.txt. |
| `debug <ID> tools dolphin [dolphin=<Dolphin.exe>] [port=2345] [mem=addr:len,...]` | Run the original in Dolphin (GDB stub) and diff registers/memory against ours at the state function. |

## Symbols

| Command | What it does |
|---|---|
| `debug <ID> symbols` | How many functions have real names, and the signature sets available. |
| `debug <ID> symbols coverage` | Share of code covered by functions and of functions with real names; lists gaps. |
| `debug <ID> symbols generate` | symbols.txt the dtk-template way: decomp-toolkit's full analysis, gaps filled so 100% of the code is covered, then SDK + Dolphin names (old file backed up). |
| `debug <ID> symbols match [from=<ID2>] [dry]` | Name fn_ functions by masked-instruction fingerprints (built-in SDK + signatures\*.sig, or another library game) and the call graph. dry: preview. |
| `debug <ID> symbols import <file.map\|file.csv\|symbols.txt> [dry]` | Names by address from a CodeWarrior/Dolphin map, Ghidra/IDA CSV or decomp-toolkit symbols.txt. |
| `debug <ID> symbols learn` | Save this game's named functions as signatures\<ID>.sig for matching other games. |
| `debug <ID> symbols undo` | Put symbols.txt back as before the last match/import/generate. |
| `debug <ID> symbols dolphin scan [dry]` | Dolphin's function finder; adds functions symbols.txt lacks. |
| `debug <ID> symbols dolphin get` | Download Dolphin's signature database totaldb.dsy into signatures\. |
| `debug <ID> symbols dolphin match [dry]` | Name functions from Dolphin .dsy/.csv/.mega files in signatures\. |
| `debug <ID> symbols dolphin recheck [dry]` | Remove untrusted signature names (other games' C++ code on short or common functions, Wii names in a GameCube game) and clean names written whole. Also runs before `dolphin match`. |
| `debug <ID> symbols dolphin export` | Write <game>\dolphin\<ID>.map/.dsy/.csv for Dolphin's debugger. |
| `debug <ID> rels scan` | List the game's REL modules (placed as the recompiler places them) and how many functions have names. |
| `debug <ID> rels match [dry] [nodol] [noshared]` | Name REL functions from main.dol (masked code + agreeing calls) and give identical functions in 2+ modules one shared name; writes <game>\rels\<module>.txt and matches.csv. |
| `debug <ID> rels auto [dry] [noref\|ref=<folder>] [update] [nomain] [noderive]` | Name everything: the reference decomp's names (known: Mario Party 4-7, downloaded once into tools\refs; or ref=<folder>) lined up with this game's main.dol (into symbols.txt, wrong names fixed) and modules, then match, then derived names (<callee>_cb_..., <root>_sub_...) for the rest. |
| `debug <ID> rels undo` | Put the module names back as before the last match. |

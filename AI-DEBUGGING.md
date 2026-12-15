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
| `functions [text] [status=S] [limit=N]` | functions matching a name/address fragment; `S` = `recompiled`, `hle`, `stub`, `missing`, `not-built` |
| `function <0xADDR\|name>` | one function: status, size, section, callers, callees, issues, **Rust**, **assembly**, **Ghidra C**, **machine code**. An address inside a function finds that function |
| `issues [kind\|error\|warning\|info]` | static and last-run issues, most severe first, each with `hint` (what to try) |
| `run [seconds=30] [SWITCH ...] [NAME=VALUE ...] [autopress=...] [screenshots] [log=debug]` | starts `game.exe`, saves the log to `<ID>-recompiled\debug\run-<time>.log`, returns that run's issues, call trace and hot functions |
| `log` | the last run again (no new run) |
| `switches` | the debug switches `run` accepts |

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
`GCRECOMP_NO_EFB_COPY`, `GCRECOMP_NODEPTH` and `GCRECOMP_NO_CARD`. Any
`NAME=VALUE` is also passed to the game.

`autopress=600:START,900:A` holds a button for 10 controller polls at each poll
count, which lets you get past menus with no human. `screenshots` saves a PNG
every 300 frames next to the log, so you can check what's on screen.

## A typical loop

```powershell
$s = ".\dist\GCRecompStudio.exe"
& $s --cli debug GUNE5D summary
& $s --cli debug GUNE5D run seconds=60 GCRECOMP_TRACE GCRECOMP_PROFILE autopress=600:START screenshots
& $s --cli debug GUNE5D issues error
& $s --cli debug GUNE5D function 0x8001A2B4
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

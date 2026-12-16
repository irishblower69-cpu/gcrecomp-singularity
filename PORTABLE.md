# GCRecomp Singularity: portable setup

This repo holds the whole GCRecomp toolchain (recompiler, runtime, GX/AX, Studio GUI,
launcher) in one folder. Nothing in it depends on where it sits or on whose PC it is.

## Quick start (any Windows 10/11 PC)

1. Copy or clone this folder anywhere, e.g. `git clone https://github.com/irishblower69-cpu/gcrecomp-singularity`.
2. Open `dist\` and run `Start-GCRecompStudio.bat` (or `GCRecompStudio.exe`).
3. In the studio, open **Dependencies** and click **Download all missing**. dtk, 7-Zip,
   Rust, the JDK, Ghidra, the Ghidra GameCube Loader, Python, ninja, objdiff and Git all
   go into `dist\tools\` next to the exe, on whatever PC it runs on. They need no admin
   rights and install nothing system-wide. Tools the PC already has (on PATH or in their
   usual place) are used as they are. `DEPENDENCIES.txt` is written next to the exe on
   first launch.
4. To build native `.exe` games you also need **Visual Studio Build Tools (C++)**. It
   needs admin rights, so the Dependencies page downloads and opens Microsoft's
   installer. Click Yes in that installer, then press Re-check.
5. Import your own GameCube disc image (ISO/GCM/RVZ/...) in **Library**.
6. **Functions** lists every function as found, unfound (no working code, or called
   by the game without being recompiled) or unmatched (code without a symbol
   name). You can search them, and **Test function** checks one against the
   original machine code. **Test in game** runs the game watching that function.
   Each test shows its log in the tab and saves it to a file.
   Its **Progress** view shows a bar for the whole game and one for each piece
   (each source file, from the decompile's splits.txt). **Update progress**
   recounts everything, tests every function, and shows what changed since the
   last update. Click a piece to list its functions.
7. **Debug** shows every function's status (recompiled / runtime-replaced / stub /
   missing), its Rust, assembly, Ghidra C and machine code, callers and callees,
   and the problems found in the generated code. **Run & log** starts game.exe with
   debug switches and sorts its log into issues that point at functions. AI agents
   get the same data as JSON: see [AI-DEBUGGING.md](AI-DEBUGGING.md); a ready-made
   Claude Code agent is in `.claude/agents/gc-debugger.md`.

The studio keeps everything beside its exe: `library\`, `projects\`, `tools\`,
`studio.ini`. To keep the data somewhere else, set `GCSTUDIO_HOME` to that folder.

`setup.ps1` checks the prerequisites and opens the studio. `setup.ps1 -Build` rebuilds
every exe in `dist\` from source:

```powershell
powershell -ExecutionPolicy Bypass -File .\setup.ps1 -Build
```

Every built game goes in `game-builds\<Title> (<ID>)\` beside the studio: one folder per
game with everything it needs to run (`game.exe`, `Launcher.exe`, `game.ini`, `input.ini`,
DLLs, the disc image, `saves\`, `textures\`). Copy that folder anywhere to play. The
generated Rust and debug logs stay in `projects\<ID>-recompiled\`.

Disc images in any format (ISO/GCM, NKit, RVZ, WIA, GCZ, CISO, WBFS, NFS, TGC) are read by
the studio itself, with no Dolphin or decomp-toolkit needed:
`GCRecompStudio.exe --cli disc extract <image> <folder>` or `--cli disc toiso <image> <out.iso>`.

## Layout

| Path | What |
|---|---|
| `dist\` | Portable studio: prebuilt exes and `SDL2.dll`. No game files: `library\`, `projects\` and `game-builds\` are created on first use and never committed |
| `gcrecomp-core`, `-runtime`, `-gx`, `-ax`, `-lua`, `-cli`, `-ui`, `-web` | Recompiler and runtime crates |
| `game\` | Native game host (renderer, audio, input, netplay) |
| `recompiled\` | Generated game code. Only a placeholder is committed. Run **Recompile** to regenerate it |
| `studio\` | GCRecompStudio GUI (its own Cargo workspace) |
| `launcher\` | Game launcher |
| `GameCubeRecompiled\SDL2.*` | SDL2 import library and DLL, embedded into the studio build |

## Not included (on purpose)

- **Game data**: disc images, extracted `files\`/`sys\`, `orig\` and the generated
  `recompiled\src\lib.rs` + `game_image.bin` all come from the copyrighted game.
  Dump your own disc and import it.
- **Downloaded tools** (`dist\tools\`): the studio downloads them again.
- **Build output** (`target\`): it is rebuilt with cargo.

## Game disc lookup (`game.exe`)

The game looks for its disc in this order: the launcher's setting, then the
`GCRECOMP_ISO` environment variable, then any `.iso`/`.gcm` next to `game.exe`,
then `game.iso` in the working folder.

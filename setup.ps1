<#
  GCRecomp portable setup.
  Run from the repo folder on any Windows PC:   powershell -ExecutionPolicy Bypass -File .\setup.ps1
  -Build   rebuild GCRecompStudio.exe / GauntletLauncher.exe from source into .\dist
  Without -Build it just checks prerequisites and opens the prebuilt studio in .\dist.
  Everything the studio needs (dtk, Ghidra, JDK, ninja, objdiff) it downloads itself
  into .\dist\tools on first use (Dependencies page -> "Download all missing").
#>
param([switch]$Build, [switch]$NoLaunch)
$ErrorActionPreference = 'Stop'
$Root = $PSScriptRoot
$Dist = Join-Path $Root 'dist'

function Test-Cmd($n) { [bool](Get-Command $n -ErrorAction SilentlyContinue) }

Write-Host "GCRecomp repo: $Root"
if (Test-Cmd cargo) { Write-Host "Rust:  $(cargo --version)" } else { Write-Host "Rust:  not found (needed only to build .exe games/rebuild the studio) -> https://rustup.rs" -ForegroundColor Yellow }
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if ((Test-Path $vswhere) -and (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath)) {
    Write-Host "MSVC:  found"
} else { Write-Host "MSVC:  Visual Studio 2022 Build Tools (C++) not found -> https://visualstudio.microsoft.com/visual-cpp-build-tools/" -ForegroundColor Yellow }

if ($Build) {
    if (-not (Test-Cmd cargo)) { throw "Install Rust first (https://rustup.rs)" }
    Push-Location (Join-Path $Root 'studio');   cargo build --release; Pop-Location
    Copy-Item (Join-Path $Root 'target\release\GCRecompStudio.exe') $Dist -Force
    Push-Location (Join-Path $Root 'launcher'); cargo build --release; Pop-Location
    Copy-Item (Join-Path $Root 'target\release\GameLauncher.exe') (Join-Path $Dist 'GauntletLauncher.exe') -Force
    Push-Location $Root; cargo build --release -p gcrecomp-cli; Pop-Location
    Get-ChildItem (Join-Path $Root 'target\release') -Filter 'gcrecomp.exe' | Copy-Item -Destination $Dist -Force
    Write-Host "Built into $Dist" -ForegroundColor Green
}

if (-not $NoLaunch) { Start-Process (Join-Path $Dist 'GCRecompStudio.exe') -WorkingDirectory $Dist }

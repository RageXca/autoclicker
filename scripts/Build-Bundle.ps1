[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$repoRoot = Split-Path -Parent $PSScriptRoot
$distRoot = Join-Path $repoRoot 'dist'
$bundleName = 'autoclicker-windows-x64'
$bundleDir = Join-Path $distRoot $bundleName
$zipPath = Join-Path $distRoot ($bundleName + '.zip')
$exePath = Join-Path $repoRoot 'target\release\autoclicker.exe'
$runnerPath = Join-Path $bundleDir 'Run Autoclicker.cmd'
$bundleReadmePath = Join-Path $bundleDir 'README.txt'
$vsDevCmd = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat'
$cargoInProfile = Get-Command cargo.exe -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty Source
$cargoFallback = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'

if (-not $cargoInProfile -and -not (Test-Path $cargoFallback)) {
    throw 'cargo.exe was not found. Install Rust first.'
}

if (-not (Test-Path $vsDevCmd)) {
    throw 'VsDevCmd.bat was not found. Install Visual Studio Build Tools 2022 with the C++ workload.'
}

New-Item -ItemType Directory -Path $distRoot -Force | Out-Null

if (Test-Path $bundleDir) {
    Remove-Item $bundleDir -Recurse -Force
}

if (Test-Path $zipPath) {
    Remove-Item $zipPath -Force
}

New-Item -ItemType Directory -Path $bundleDir | Out-Null

$cargoPrefix = if ($cargoInProfile) { '' } else { "set PATH=$env:USERPROFILE\.cargo\bin;%PATH% && " }
$buildCommand = @(
    "`"$vsDevCmd`" -arch=x64 -host_arch=x64 >nul"
    $cargoPrefix + 'set RUSTFLAGS=-C target-feature=+crt-static'
    "cd /d `"$repoRoot`""
    'cargo build --release'
) -join ' && '

cmd /d /c $buildCommand

if ($LASTEXITCODE -ne 0) {
    throw "Bundle build failed with exit code $LASTEXITCODE."
}

Copy-Item $exePath -Destination $bundleDir

$runnerContent = @'
@echo off
start "" "%~dp0autoclicker.exe"
'@
Set-Content -Path $runnerPath -Value $runnerContent -Encoding ASCII

$bundleReadme = @'
Autoclicker bundle
==================

Files:
- autoclicker.exe
- Run Autoclicker.cmd

How to use:
1. Double-click "Run Autoclicker.cmd" or run "autoclicker.exe".
2. Use the GUI to enable mouse clicking, keyboard key repeat, or both together.
3. Configure fixed or random interval timing if needed.
4. Set mouse clicks per interval and choose current cursor, fixed position, or random area targeting if you want mouse actions.
5. Use the cursor capture buttons if you want to copy the current mouse location into the fixed-position fields, or use the current cursor as the first corner and your next click as the random-area destination.
6. Press the configured hotkey once to start the configured actions.
7. Press the same hotkey again to stop.
8. Close the window when you are done.

Notes:
- This bundle is built for 64-bit Windows.
- The executable is built with a static C runtime to avoid requiring the Visual C++ redistributable on most machines.
- Windows system DLLs such as user32.dll are still required, which is normal on Windows.
'@
Set-Content -Path $bundleReadmePath -Value $bundleReadme -Encoding ASCII

Compress-Archive -Path (Join-Path $bundleDir '*') -DestinationPath $zipPath -Force

Write-Host "Bundle folder: $bundleDir"
Write-Host "Bundle archive: $zipPath"

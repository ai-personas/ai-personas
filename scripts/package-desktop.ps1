# Package a completed native Windows build. No downloads, signing, or publishing.
[CmdletBinding()]
param(
    [string]$BuildDir = "",
    [string]$OutputDir = ""
)

$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$checkout = (Resolve-Path (Join-Path $scriptDir "..")).Path

if ([string]::IsNullOrWhiteSpace($BuildDir)) {
    $BuildDir = Join-Path $checkout "target\release"
}
if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = Join-Path $checkout "target\desktop-bundle"
}

$binaries = @(
    "personas-desktop.exe",
    "ai-personas.exe",
    "personas-auth.exe",
    "personas-provider.exe",
)

foreach ($name in $binaries) {
    $path = Join-Path $BuildDir $name
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        Write-Error "Missing executable: $path`nBuild with cargo build --locked --release --features desktop --bins first."
        exit 1
    }
}

if (Test-Path -LiteralPath $OutputDir) {
    Write-Error "Destination already exists: $OutputDir`nChoose a new output folder."
    exit 1
}

New-Item -ItemType Directory -Path $OutputDir | Out-Null
$OutputDir = (Resolve-Path $OutputDir).Path

$binDir = Join-Path $OutputDir "bin"
$fontLicensesOut = Join-Path $OutputDir "licenses\fonts"
New-Item -ItemType Directory -Path $binDir, $fontLicensesOut -Force | Out-Null

foreach ($name in $binaries) {
    Copy-Item -LiteralPath (Join-Path $BuildDir $name) -Destination (Join-Path $binDir $name)
}

$printerSrc = Join-Path $BuildDir "document-printer"
if (Test-Path -LiteralPath $printerSrc -PathType Container) {
    Copy-Item -LiteralPath $printerSrc -Destination (Join-Path $binDir "document-printer") -Recurse
}

# Omit scripts/personas_studio.py on Windows: it invokes the POSIX `personas` shell wrapper.
# Native Windows CLI usage is provided directly by bin\ai-personas.exe.
Copy-Item -LiteralPath (Join-Path $checkout "LICENSE") -Destination (Join-Path $OutputDir "LICENSE")

foreach ($licenseFile in @("InstrumentSerif-OFL.txt", "Inter-OFL.txt", "JetBrainsMono-OFL.txt", "DejaVu-LICENSE.txt", "README.txt")) {
    Copy-Item -LiteralPath (Join-Path $checkout "src\desktop\fonts\$licenseFile") -Destination $fontLicensesOut
}

$launcher = @'
@echo off
setlocal
start "" "%~dp0bin\personas-desktop.exe" %*
'@
[System.IO.File]::WriteAllText(
    (Join-Path $OutputDir "Personas.cmd"),
    ($launcher -replace "`r?`n", "`r`n"),
    [System.Text.UTF8Encoding]::new($false)
)

$readme = @'
# Persona Studio (Windows)

Run `Personas.cmd` (or `bin\personas-desktop.exe`) to launch Persona Studio.
The bundle includes the three runtime helper executables (`ai-personas.exe`, `personas-auth.exe`, `personas-provider.exe`).

For CLI usage, run `bin\ai-personas.exe --help` or `bin\ai-personas.exe neural --help`.

[Desktop guide](https://github.com/ai-personas/ai-personas-runtime/blob/main/docs/desktop.md)
'@
[System.IO.File]::WriteAllText(
    (Join-Path $OutputDir "README.md"),
    ($readme -replace "`r?`n", "`r`n"),
    [System.Text.UTF8Encoding]::new($false)
)

Write-Output "Desktop bundle: $OutputDir"

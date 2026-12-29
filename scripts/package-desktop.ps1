# Package a completed native Windows build. No downloads, signing, or publishing.
[CmdletBinding()]
param(
    [string]$BuildDir = "",
    [string]$OutputDir = ""
)

$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$checkout = (Resolve-Path -LiteralPath (Join-Path $scriptDir "..")).Path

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
    "personas-provider.exe"
)

foreach ($name in $binaries) {
    $path = Join-Path $BuildDir $name
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Missing executable: $path`nBuild with cargo build --locked --release --features desktop --bins first."
    }
}

if (Test-Path -LiteralPath $OutputDir) {
    throw "Destination already exists: $OutputDir`nChoose a new output folder."
}

New-Item -ItemType Directory -Path $OutputDir | Out-Null
$OutputDir = (Resolve-Path -LiteralPath $OutputDir).Path

$binDir = Join-Path $OutputDir "bin"
$scriptsOut = Join-Path $binDir "scripts"
$extOut = Join-Path $binDir "extensions\gemini-acp-bridge"
$fontLicensesOut = Join-Path $OutputDir "licenses\fonts"
New-Item -ItemType Directory -Path $binDir, $scriptsOut, $extOut, $fontLicensesOut -Force | Out-Null

foreach ($name in $binaries) {
    Copy-Item -LiteralPath (Join-Path $BuildDir $name) -Destination (Join-Path $binDir $name)
}

$printerSrc = Join-Path $BuildDir "document-printer"
if (Test-Path -LiteralPath $printerSrc -PathType Container) {
    $hasPython = (Test-Path -LiteralPath (Join-Path $printerSrc "python.exe") -PathType Leaf) -or
        (Test-Path -LiteralPath (Join-Path $printerSrc "bin\python.exe") -PathType Leaf) -or
        (Test-Path -LiteralPath (Join-Path $printerSrc "bin\python3.exe") -PathType Leaf)
    if (-not $hasPython) {
        throw "Document printer is incomplete: $printerSrc"
    }
    Copy-Item -LiteralPath $printerSrc -Destination (Join-Path $binDir "document-printer") -Recurse
}

# Bundle the Browser ACP bridge script and Chrome MV3 extension (excluding tests).
# Omit scripts/personas_studio.py on Windows: it invokes the POSIX `personas` shell wrapper.
# Native Windows CLI usage is provided directly by bin\ai-personas.exe.
$bridgeScriptSrc = Join-Path $checkout "scripts\browser_acp_bridge.py"
if (-not (Test-Path -LiteralPath $bridgeScriptSrc -PathType Leaf)) {
    throw "Missing Browser ACP bridge script: $bridgeScriptSrc"
}
Copy-Item -LiteralPath $bridgeScriptSrc -Destination (Join-Path $scriptsOut "browser_acp_bridge.py")

$extSrc = Join-Path $checkout "extensions\gemini-acp-bridge"
if (-not (Test-Path -LiteralPath (Join-Path $extSrc "manifest.json") -PathType Leaf)) {
    throw "Missing Chrome extension manifest: $(Join-Path $extSrc 'manifest.json')"
}
foreach ($item in (Get-ChildItem -LiteralPath $extSrc)) {
    if ($item.Name -eq "bridge.test.mjs" -or $item.Name -like "*.test.mjs" -or $item.Name -like "*.test.js" -or $item.Name -eq "node_modules" -or $item.Name -eq ".DS_Store") {
        continue
    }
    Copy-Item -LiteralPath $item.FullName -Destination (Join-Path $extOut $item.Name) -Recurse
}

Copy-Item -LiteralPath (Join-Path $checkout "LICENSE") -Destination (Join-Path $OutputDir "LICENSE")
Copy-Item -LiteralPath (Join-Path $checkout "NOTICE") -Destination (Join-Path $OutputDir "NOTICE")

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
The bundle includes the three runtime helper executables (`ai-personas.exe`, `personas-auth.exe`, `personas-provider.exe`),
the Browser ACP Chrome MV3 extension (`bin\extensions\gemini-acp-bridge\`), and the CDP bridge script (`bin\scripts\browser_acp_bridge.py`).

For CLI usage, run `bin\ai-personas.exe --help` or `bin\ai-personas.exe neural --help`.

- [AI Personas](https://github.com/ai-personas/ai-personas)
- [AI Personas Design](https://github.com/ai-personas/ai-personas-design)
'@
[System.IO.File]::WriteAllText(
    (Join-Path $OutputDir "README.md"),
    ($readme -replace "`r?`n", "`r`n"),
    [System.Text.UTF8Encoding]::new($false)
)

Write-Output "Desktop bundle: $OutputDir"

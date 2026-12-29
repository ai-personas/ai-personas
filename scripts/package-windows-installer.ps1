# Compile a native single-file Windows installer (.exe) from a completed Windows
# desktop bundle using Inno Setup 6 (ISCC.exe).
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$BundleDir,
    [Parameter(Mandatory = $true)]
    [string]$OutputExe,
    [string]$Version = ""
)

$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$checkout = (Resolve-Path -LiteralPath (Join-Path $scriptDir "..")).Path
$issPath = Join-Path $checkout "packaging\windows\personas.iss"

function Format-IsccDirArg([string]$PathValue) {
    $trimmed = $PathValue.TrimEnd('\', '/')
    if ($trimmed -match '^[A-Za-z]:$') {
        return "$trimmed\."
    }
    return $trimmed
}

$resolvedBundle = Format-IsccDirArg ((Resolve-Path -LiteralPath $BundleDir).Path)
if (-not (Test-Path -LiteralPath (Join-Path $resolvedBundle "bin\personas-desktop.exe") -PathType Leaf)) {
    throw "Missing bin\personas-desktop.exe in bundle: $resolvedBundle"
}
if (-not (Test-Path -LiteralPath (Join-Path $resolvedBundle "bin\scripts\browser_acp_bridge.py") -PathType Leaf)) {
    throw "Missing bin\scripts\browser_acp_bridge.py in bundle: $resolvedBundle"
}
if (-not (Test-Path -LiteralPath (Join-Path $resolvedBundle "bin\extensions\gemini-acp-bridge\manifest.json") -PathType Leaf)) {
    throw "Missing bin\extensions\gemini-acp-bridge\manifest.json in bundle: $resolvedBundle"
}
if (Test-Path -LiteralPath (Join-Path $resolvedBundle "bin\extensions\gemini-acp-bridge\bridge.test.mjs")) {
    throw "Test file bridge.test.mjs must not be shipped in bundle: $resolvedBundle"
}
if (-not (Test-Path -LiteralPath (Join-Path $resolvedBundle "NOTICE") -PathType Leaf)) {
    throw "Missing NOTICE in bundle: $resolvedBundle"
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    $cargoToml = Get-Content -LiteralPath (Join-Path $checkout "Cargo.toml")
    foreach ($line in $cargoToml) {
        if ($line -match '^version\s*=\s*"([^"]+)"') {
            $Version = $Matches[1]
            break
        }
    }
    if ([string]::IsNullOrWhiteSpace($Version)) {
        $Version = "0.4.0"
    }
}

$iscc = $null
$cmd = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
if ($cmd) {
    $iscc = $cmd.Source
} else {
    foreach ($candidate in @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles}\Inno Setup 6\ISCC.exe",
        "${env:LOCALAPPDATA}\Programs\Inno Setup 6\ISCC.exe"
    )) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            $iscc = $candidate
            break
        }
    }
}

if (-not $iscc) {
    throw "Inno Setup 6 (ISCC.exe) was not found. Install Inno Setup 6 or run choco install innosetup."
}

$outFull = [System.IO.Path]::GetFullPath($OutputExe)
$outDir = Format-IsccDirArg (Split-Path -Parent $outFull)
$outBase = [System.IO.Path]::GetFileNameWithoutExtension($outFull)
New-Item -ItemType Directory -Path $outDir -Force | Out-Null

& $iscc `
    "/Qp" `
    "/DMyAppVersion=$Version" `
    "/DSourceDir=$resolvedBundle" `
    "/DOutputDir=$outDir" `
    "/DOutputBaseFilename=$outBase" `
    $issPath

if ($LASTEXITCODE -ne 0) {
    throw "ISCC.exe failed with exit code $LASTEXITCODE"
}

if (-not (Test-Path -LiteralPath $outFull -PathType Leaf)) {
    throw "Expected installer was not produced: $outFull"
}

Write-Output "Windows installer: $outFull"

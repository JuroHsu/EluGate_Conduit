<#
.SYNOPSIS
    Build EluGate Conduit Windows installers (NSIS .exe and MSI).

.DESCRIPTION
    Checks the toolchain, installs npm dependencies, optionally runs the test
    suite, builds the Tauri bundles, and copies the installers to .\installers\.

    Run from any directory:
        powershell -ExecutionPolicy Bypass -File .\build-windows.ps1

.PARAMETER Bundles
    Comma-separated Tauri bundle targets. Default: nsis,msi

.PARAMETER SkipInstall
    Skip "npm ci" (use the existing node_modules).

.PARAMETER SkipTests
    Skip "npm test" and the Rust unit tests.

.PARAMETER OutputDir
    Where to copy the finished installers. Default: .\installers

.EXAMPLE
    .\build-windows.ps1
.EXAMPLE
    .\build-windows.ps1 -Bundles nsis -SkipTests
#>
[CmdletBinding()]
param(
    [string]$Bundles = "nsis,msi",
    [switch]$SkipInstall,
    [switch]$SkipTests,
    [string]$OutputDir = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$Root = $PSScriptRoot
if (-not $OutputDir) { $OutputDir = Join-Path $Root "installers" }
Set-Location $Root

function Write-Step([string]$Message) {
    Write-Host ""
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Fail([string]$Message) {
    Write-Host ""
    Write-Host "ERROR: $Message" -ForegroundColor Red
    exit 1
}

# Run a native command and stop on a non-zero exit code.
function Invoke-Native([string]$Exe, [string[]]$Arguments) {
    Write-Host "> $Exe $($Arguments -join ' ')" -ForegroundColor DarkGray
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) {
        Fail "'$Exe $($Arguments -join ' ')' failed with exit code $LASTEXITCODE."
    }
}

function Assert-Command([string]$Name, [string]$Hint) {
    if (-not (Get-Command $Name -ErrorAction SilentlyContinue)) {
        Fail "$Name was not found. $Hint"
    }
}

if ($env:OS -ne "Windows_NT") {
    Fail "This script builds Windows installers and must run on Windows. Use ./build-macos.sh on macOS."
}

# Call npm.cmd directly: the npm.ps1 shim lets PowerShell swallow the "--" separators.
$Npm = "npm.cmd"

Write-Step "Checking toolchain"
Assert-Command "node"  "Install Node.js 22 LTS or newer: https://nodejs.org/"
Assert-Command "npm.cmd" "npm ships with Node.js: https://nodejs.org/"
Assert-Command "cargo" "Install Rust (stable, MSVC) with rustup: https://rustup.rs/"

$nodeMajor = [int]((& node --version).TrimStart("v").Split(".")[0])
if ($nodeMajor -lt 18) {
    Fail "Node.js $(& node --version) is too old. Install Node.js 22 LTS or newer."
}
Write-Host "node  $(& node --version)"
Write-Host "npm   $(& $Npm --version)"
Write-Host "cargo $(& cargo --version)"

if (Get-Command "rustup" -ErrorAction SilentlyContinue) {
    Invoke-Native "rustup" @("target", "add", "x86_64-pc-windows-msvc")
}

# The MSVC linker comes from "Visual Studio Build Tools" (Desktop development with C++).
$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
if (Test-Path $vswhere) {
    $vc = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vc) {
        Write-Warning "MSVC C++ build tools were not detected. Install 'Desktop development with C++' from Visual Studio Build Tools if the Rust build fails."
    }
} else {
    Write-Warning "Visual Studio Installer was not found. Rust needs the MSVC C++ build tools: https://visualstudio.microsoft.com/visual-cpp-build-tools/"
}

if (-not $SkipInstall) {
    Write-Step "Installing npm dependencies (npm ci)"
    Invoke-Native $Npm @("ci")
}

if (-not $SkipTests) {
    Write-Step "Running tests"
    Invoke-Native $Npm @("test")
    Invoke-Native "cargo" @("test", "--locked", "--manifest-path", "src-tauri/Cargo.toml", "--lib")
}

$buildStart = (Get-Date).AddSeconds(-5)
Write-Step "Building installers ($Bundles)"
# "tauri build" runs "npm run build" (tsc + vite) before compiling Rust.
Invoke-Native $Npm @("run", "tauri", "build", "--", "--bundles", $Bundles, "--", "--locked")

Write-Step "Collecting installers"
$bundleDir = Join-Path $Root "src-tauri\target\release\bundle"
$files = @(Get-ChildItem -Path $bundleDir -Recurse -File -Include "*.exe", "*.msi" -ErrorAction SilentlyContinue |
    Where-Object { $_.LastWriteTime -ge $buildStart })
if ($files.Count -eq 0) {
    Fail "No installers found under $bundleDir."
}

New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
foreach ($file in $files) {
    $dest = Join-Path $OutputDir $file.Name
    Copy-Item -LiteralPath $file.FullName -Destination $dest -Force
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $dest).Hash.ToLower()
    Write-Host ("{0}  {1}" -f $hash, $file.Name)
}

Write-Host ""
Write-Host "Done. Installers are in: $OutputDir" -ForegroundColor Green
Write-Host "Note: the installers are not code-signed, so Windows SmartScreen may warn on first run."

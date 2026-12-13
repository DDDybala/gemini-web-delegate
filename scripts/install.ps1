<#
.SYNOPSIS
One-click installer for GemLatch + Antigravity Gemini Web Delegate (PowerShell 5.1 compatible).

.DESCRIPTION
Builds bin\gemlatch.exe (unless -SkipBuild), installs the Antigravity plugin,
seeds allowlist.toml, and runs `gemlatch setup-agent --agent antigravity`
to configure MCP and delegation rules.
#>
[CmdletBinding()]
param(
    [int]$Port = 18020,
    [int]$CdpPort = 9222,
    [string]$Mention = "agy",
    [string]$WebModel = "Neon,Hydrogen",
    [string]$Thinking = "high",
    [switch]$SkipBuild,
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$BinDir = Join-Path $RepoRoot "bin"
$BinExe = Join-Path $BinDir "gemlatch.exe"
$ReleaseExe = Join-Path $RepoRoot "target\release\gemlatch.exe"

Write-Host "==> [1/4] Preparing GemLatch binary..." -ForegroundColor Cyan
if (-not (Test-Path $BinDir)) {
    New-Item -ItemType Directory -Path $BinDir -Force | Out-Null
}

$NeedBuild = $false
if (-not $SkipBuild) {
    if ($Force -or (-not (Test-Path $BinExe))) {
        $NeedBuild = $true
    }
}

if ($NeedBuild) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "cargo not found in PATH. Install Rust 1.96+ (https://rustup.rs) or place a prebuilt gemlatch.exe in bin\ and re-run with -SkipBuild."
    }
    Write-Host "Running cargo build --release ..."
    Push-Location $RepoRoot
    try {
        & cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
    if (-not (Test-Path $ReleaseExe)) {
        throw "Expected release binary not found at $ReleaseExe"
    }
    Copy-Item -Path $ReleaseExe -Destination $BinExe -Force
    Write-Host "Copied $ReleaseExe -> $BinExe"
} else {
    if (-not (Test-Path $BinExe)) {
        if (Test-Path $ReleaseExe) {
            Copy-Item -Path $ReleaseExe -Destination $BinExe -Force
            Write-Host "Copied existing $ReleaseExe -> $BinExe"
        } else {
            throw "Binary not found at $BinExe (and -SkipBuild was specified). Run without -SkipBuild to compile."
        }
    } else {
        Write-Host "Using existing binary: $BinExe"
    }
}

Write-Host "==> [2/4] Installing Antigravity plugin..." -ForegroundColor Cyan
$SrcPlugin = Join-Path $RepoRoot "plugin\gemini-web-delegate"
$PluginsRoot = Join-Path $env:USERPROFILE ".gemini\config\plugins"
$DstPlugin = Join-Path $PluginsRoot "gemini-web-delegate"
if (-not (Test-Path $SrcPlugin)) {
    throw "Plugin source directory not found: $SrcPlugin"
}
if (-not (Test-Path $PluginsRoot)) {
    New-Item -ItemType Directory -Path $PluginsRoot -Force | Out-Null
}
if (Test-Path $DstPlugin) {
    Remove-Item -Path $DstPlugin -Recurse -Force
}
Copy-Item -Path $SrcPlugin -Destination $DstPlugin -Recurse -Force
Write-Host "Installed plugin -> $DstPlugin"

Write-Host "==> [3/4] Seeding allowlist.toml..." -ForegroundColor Cyan
$ConfDir = Join-Path $env:USERPROFILE ".config\gemini-long-tx-proxy"
$SrcAllowlist = Join-Path $RepoRoot "config\allowlist.toml"
$DstAllowlist = Join-Path $ConfDir "allowlist.toml"
if (-not (Test-Path $ConfDir)) {
    New-Item -ItemType Directory -Path $ConfDir -Force | Out-Null
}
if ((-not (Test-Path $DstAllowlist)) -or $Force) {
    Copy-Item -Path $SrcAllowlist -Destination $DstAllowlist -Force
    Write-Host "Copied $SrcAllowlist -> $DstAllowlist"
} else {
    Write-Host "Preserved existing allowlist: $DstAllowlist (use -Force to overwrite)"
}

Write-Host "==> [4/4] Configuring Antigravity MCP & delegation rules..." -ForegroundColor Cyan
Push-Location $RepoRoot
try {
    & $BinExe setup-agent `
        --agent antigravity `
        --port $Port `
        --cdp-port $CdpPort `
        --mention $Mention `
        --web-model $WebModel `
        --thinking $Thinking `
        --sync-rules
    if ($LASTEXITCODE -ne 0) {
        throw "gemlatch setup-agent failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
}

Write-Host ""
Write-Host "Installation complete!" -ForegroundColor Green
Write-Host "Next steps:" -ForegroundColor Yellow
Write-Host "  1. Configure Tailscale Funnel + OAuth and get owner_code:"
Write-Host "     .\scripts\init-oauth-funnel.ps1 -Port $Port"
Write-Host "  2. In Gemini Web (https://gemini.google.com, English US UI -> Preferences -> Developer Mode),"
Write-Host "     add Custom MCP App: URL = https://<your-ts-host>/mcp, Protocol = Streamable HTTP, Name = $Mention"
Write-Host "  3. Bootstrap gateway + Chrome CDP and run health check:"
Write-Host "     .\bin\gemlatch.exe ensure-ready --port $Port --cdp-port $CdpPort --format text"
Write-Host "     .\bin\gemlatch.exe doctor --port $Port --cdp-port $CdpPort"
Write-Host "  4. (Optional) Register background daemon on login:"
Write-Host "     .\bin\gemlatch.exe daemon install --port $Port --cdp-port $CdpPort"
Write-Host "  5. Open a NEW conversation in Antigravity and start with @agy or @Gemini."

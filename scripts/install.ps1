<#
.SYNOPSIS
Beginner-friendly one-step installer for GemLatch + Antigravity/Claude/Cursor/Codex (PowerShell 5.1 compatible).

.DESCRIPTION
Guides new-PC setup without requiring Rust:
  1. Pre-flight check for Chrome, Tailscale, and optional Cargo.
  2. Auto-downloads the latest prebuilt Windows binary from GitHub Releases with SHA256 verification
     (falls back to `cargo build --release` only when -FromSource is set or download is unavailable).
  3. Installs the Antigravity plugin and seeds allowlist.toml.
  4. Runs `gemlatch setup-agent` to configure MCP and delegation rules.
  5. Automatically initializes Tailscale Funnel + OAuth (unless -SkipFunnel).
  6. Bootstraps gateway/CDP (`ensure-ready`), optionally installs auto-start daemon, and runs `doctor`.
#>
[CmdletBinding()]
param(
    [int]$Port = 18020,
    [int]$CdpPort = 9222,
    [string]$Mention = "agy",
    [string]$UiMode = "",
    [string]$WebModel = "Neon,Hydrogen",
    [string]$Thinking = "high",
    [ValidateSet("antigravity", "claude", "cursor", "codex", "all")]
    [string]$Agent = "antigravity",
    [string]$ReleaseRepo = "DicSeek/gemlatch",
    [string]$ReleaseTag = "latest",
    [switch]$FromSource,
    [switch]$SkipBuild,
    [switch]$SkipFunnel,
    [switch]$InstallDaemon,
    [switch]$NonInteractive,
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Ensure TLS 1.2 for GitHub Releases on Windows PowerShell 5.1
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # Ignore on newer .NET runtimes
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$BinDir = Join-Path $RepoRoot "bin"
$BinExe = Join-Path $BinDir "gemlatch.exe"
$ReleaseExe = Join-Path $RepoRoot "target\release\gemlatch.exe"

function Find-ChromePath {
    $candidates = @(
        (Join-Path $env:ProgramFiles "Google\Chrome\Application\chrome.exe"),
        (Join-Path ${env:ProgramFiles(x86)} "Google\Chrome\Application\chrome.exe"),
        (Join-Path $env:LOCALAPPDATA "Google\Chrome\Application\chrome.exe")
    )
    foreach ($p in $candidates) {
        if ($p -and (Test-Path $p)) { return $p }
    }
    $cmd = Get-Command chrome.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

function Try-DownloadPrebuiltBinary {
    param(
        [string]$Repo,
        [string]$Tag,
        [string]$DestExe
    )

    $apiUrl = if ($Tag -eq "latest") {
        "https://api.github.com/repos/$Repo/releases/latest"
    } else {
        "https://api.github.com/repos/$Repo/releases/tags/$Tag"
    }
    $headers = @{ "User-Agent" = "gemlatch-installer" }

    Write-Host "Checking prebuilt Windows binary from GitHub Releases ($Repo@$Tag)..." -ForegroundColor Gray
    $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers -TimeoutSec 20
    $zipAsset = $release.assets | Where-Object { $_.name -match "windows-x86_64\.zip$" } | Select-Object -First 1
    if (-not $zipAsset) {
        throw "No windows-x86_64.zip asset found in release $($release.tag_name)."
    }
    $sumsAsset = $release.assets | Where-Object { $_.name -eq "SHA256SUMS.txt" } | Select-Object -First 1

    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("gemlatch-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
    try {
        $zipPath = Join-Path $tmpDir $zipAsset.name
        Write-Host "Downloading $($zipAsset.name) ..."
        Invoke-WebRequest -Uri $zipAsset.browser_download_url -Headers $headers -OutFile $zipPath -UseBasicParsing -TimeoutSec 120

        if ($sumsAsset) {
            $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"
            Invoke-WebRequest -Uri $sumsAsset.browser_download_url -Headers $headers -OutFile $sumsPath -UseBasicParsing -TimeoutSec 30
            $expectedLine = Get-Content -Path $sumsPath | Where-Object { $_ -match ([regex]::Escape($zipAsset.name) + "$") } | Select-Object -First 1
            if ($expectedLine) {
                $expectedHash = ($expectedLine -split "\s+")[0].Trim().ToLowerInvariant()
                $actualHash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($actualHash -ne $expectedHash) {
                    throw "SHA256 mismatch for $($zipAsset.name) (expected $expectedHash, got $actualHash)."
                }
                Write-Host "SHA256 verified: $($zipAsset.name)" -ForegroundColor Green
            }
        }

        $extractDir = Join-Path $tmpDir "extract"
        Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
        $foundExe = Get-ChildItem -Path $extractDir -Filter "gemlatch.exe" -Recurse -File | Select-Object -First 1
        if (-not $foundExe) {
            throw "gemlatch.exe not found inside $($zipAsset.name)."
        }
        Copy-Item -Path $foundExe.FullName -Destination $DestExe -Force
        Write-Host "Installed prebuilt binary ($($release.tag_name)) -> $DestExe" -ForegroundColor Green
        return $true
    } finally {
        Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host ""
Write-Host "=== GemLatch Guided Installer (Windows) ===" -ForegroundColor Cyan
Write-Host "==> [1/6] Checking local environment..." -ForegroundColor Cyan

$ChromePath = Find-ChromePath
$HasTailscale = [bool](Get-Command tailscale -ErrorAction SilentlyContinue)
$HasCargo = [bool](Get-Command cargo -ErrorAction SilentlyContinue)

if ($ChromePath) {
    Write-Host "  [OK]   Chrome    : $ChromePath" -ForegroundColor Green
} else {
    Write-Host "  [WARN] Chrome    : not detected (needed for delegate/CDP mode; install Google Chrome 136+)" -ForegroundColor Yellow
}

if ($HasTailscale) {
    Write-Host "  [OK]   Tailscale : found in PATH" -ForegroundColor Green
} else {
    Write-Host "  [WARN] Tailscale : not found (recommended for HTTPS Funnel; install via: winget install Tailscale.Tailscale)" -ForegroundColor Yellow
}

if ($HasCargo) {
    Write-Host "  [OK]   Cargo     : found (optional; only needed for -FromSource)" -ForegroundColor Gray
} else {
    Write-Host "  [INFO] Cargo     : not installed (OK - will use prebuilt release binary)" -ForegroundColor Gray
}

Write-Host "==> [2/6] Preparing GemLatch binary..." -ForegroundColor Cyan
if (-not (Test-Path $BinDir)) {
    New-Item -ItemType Directory -Path $BinDir -Force | Out-Null
}

$NeedBinary = $Force -or (-not (Test-Path $BinExe))
if ($SkipBuild -and (-not (Test-Path $BinExe)) -and (Test-Path $ReleaseExe)) {
    Copy-Item -Path $ReleaseExe -Destination $BinExe -Force
    Write-Host "Copied existing $ReleaseExe -> $BinExe"
    $NeedBinary = $false
}

if ($NeedBinary) {
    if ($SkipBuild) {
        throw "Binary not found at $BinExe (and -SkipBuild was specified). Remove -SkipBuild to download or build."
    }

    $Acquired = $false
    if ((-not $Force) -and (-not $FromSource) -and (Test-Path $ReleaseExe)) {
        Copy-Item -Path $ReleaseExe -Destination $BinExe -Force
        Write-Host "Copied existing $ReleaseExe -> $BinExe"
        $Acquired = $true
    }

    if ((-not $Acquired) -and (-not $FromSource)) {
        try {
            $Acquired = Try-DownloadPrebuiltBinary -Repo $ReleaseRepo -Tag $ReleaseTag -DestExe $BinExe
        } catch {
            Write-Host "Prebuilt download unavailable: $($_.Exception.Message)" -ForegroundColor Yellow
            Write-Host "Falling back to local cargo build..." -ForegroundColor Yellow
        }
    }

    if (-not $Acquired) {
        if (-not $HasCargo) {
            throw "Could not download prebuilt binary and 'cargo' is not installed. Either download gemlatch-*-windows-x86_64.zip from https://github.com/$ReleaseRepo/releases/latest into bin\, or install Rust 1.96+ (https://rustup.rs) and re-run."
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
    }
} else {
    Write-Host "Using existing binary: $BinExe"
}

Write-Host "==> [3/6] Installing Antigravity plugin..." -ForegroundColor Cyan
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

Write-Host "==> [4/6] Seeding allowlist.toml & configuring $Agent MCP/rules..." -ForegroundColor Cyan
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

Push-Location $RepoRoot
try {
    $setupArgs = @(
        "setup-agent",
        "--agent", $Agent,
        "--port", $Port,
        "--cdp-port", $CdpPort,
        "--mention", $Mention,
        "--web-model", $WebModel,
        "--thinking", $Thinking,
        "--sync-rules"
    )
    if ($UiMode -and $UiMode.Trim()) {
        $setupArgs += @("--ui-mode", $UiMode.Trim())
    }
    & $BinExe @setupArgs
    if ($LASTEXITCODE -ne 0) {
        throw "gemlatch setup-agent failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
}

Write-Host "==> [5/6] Configuring Tailscale Funnel & OAuth..." -ForegroundColor Cyan
$FunnelReady = $false
if ($SkipFunnel) {
    Write-Host "Skipped Tailscale Funnel + OAuth (-SkipFunnel)." -ForegroundColor Gray
} elseif (-not $HasTailscale) {
    Write-Host "Tailscale not found; skipping Funnel + OAuth for now." -ForegroundColor Yellow
    Write-Host "  Install Tailscale: winget install Tailscale.Tailscale" -ForegroundColor Yellow
    Write-Host "  Then run: .\scripts\init-oauth-funnel.ps1 -Port $Port -Mention $Mention" -ForegroundColor Yellow
} else {
    $InitScript = Join-Path $PSScriptRoot "init-oauth-funnel.ps1"
    try {
        & $InitScript -Port $Port -Mention $Mention
        $FunnelReady = $true
    } catch {
        Write-Host "Tailscale Funnel / OAuth step did not finish: $($_.Exception.Message)" -ForegroundColor Yellow
        Write-Host "You can re-run it anytime after signing in to Tailscale:" -ForegroundColor Yellow
        Write-Host "  .\scripts\init-oauth-funnel.ps1 -Port $Port -Mention $Mention" -ForegroundColor Yellow
    }
}

Write-Host "==> [6/6] Starting services & running health check..." -ForegroundColor Cyan
$ShouldInstallDaemon = $InstallDaemon.IsPresent
if ((-not $ShouldInstallDaemon) -and (-not $NonInteractive)) {
    try {
        $ans = Read-Host "Register background auto-start on Windows login (daemon install)? [y/N]"
        if ($ans -match "^[Yy]") {
            $ShouldInstallDaemon = $true
        }
    } catch {
        # Non-interactive stdin; skip prompt
    }
}

if ($ShouldInstallDaemon) {
    & $BinExe daemon install --port $Port --cdp-port $CdpPort
}

if ($ChromePath) {
    try {
        & $BinExe ensure-ready --port $Port --cdp-port $CdpPort --format text
    } catch {
        Write-Host "ensure-ready reported an issue: $($_.Exception.Message)" -ForegroundColor Yellow
    }
    & $BinExe doctor --port $Port --cdp-port $CdpPort
    if ($LASTEXITCODE -ne 0) {
        Write-Host "Note: doctor reported items needing attention (for example, signing in to Gemini in the opened Chrome window)." -ForegroundColor Yellow
    }
} else {
    Write-Host "Skipping ensure-ready/doctor because Chrome was not detected yet." -ForegroundColor Yellow
}

Write-Host ""
Write-Host "============================================================" -ForegroundColor Green
Write-Host "  GemLatch installation complete!" -ForegroundColor Green
Write-Host "============================================================" -ForegroundColor Green
Write-Host "Remaining manual steps (first time only):" -ForegroundColor Yellow
if (-not $FunnelReady) {
    Write-Host "  1. Install & sign in to Tailscale, then run:"
    Write-Host "     .\scripts\init-oauth-funnel.ps1 -Port $Port -Mention $Mention"
    Write-Host "  2. In Gemini Web (https://gemini.google.com, English US UI -> Preferences -> </> Developer Mode),"
    Write-Host "     add Custom MCP App (Name = $Mention, Protocol = Streamable HTTP) and authorize with Owner Code."
} else {
    Write-Host "  1. In Gemini Web (https://gemini.google.com, English US UI -> Preferences -> </> Developer Mode),"
    Write-Host "     add Custom MCP App with the URL & Owner Code shown above (Name = $Mention, Protocol = Streamable HTTP)."
}
Write-Host "  2. Sign in to Google in the opened debug Chrome window (if not already signed in)."
Write-Host "  3. Open a NEW conversation in $Agent and start with @$Mention or @Gemini."

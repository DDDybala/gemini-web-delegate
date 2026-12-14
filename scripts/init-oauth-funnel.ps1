<#
.SYNOPSIS
Configure Tailscale Funnel and initialize GemLatch OAuth credentials (PowerShell 5.1 compatible).

.DESCRIPTION
Checks `tailscale funnel status`, enables `tailscale funnel --bg <Port>` if needed,
extracts the public HTTPS hostname, performs a one-time `--oauth-dir` startup to
generate `master_bearer`, `owner_code`, and `cookie_secret`, and prints Gemini Web
Developer Mode registration instructions.
#>
[CmdletBinding()]
param(
    [int]$Port = 18020,
    [string]$PublicHost = "",
    [string]$OAuthDir = "",
    [string]$Mention = "agy",
    [switch]$KeepRunning
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($OAuthDir)) {
    $OAuthDir = Join-Path $env:USERPROFILE ".config\gemini-long-tx-proxy"
}

function Parse-FunnelStatus {
    param(
        [string]$Text,
        [int]$TargetPort
    )
    $FoundHost = ""
    $FunnelOn = $false
    $PortMatched = $false
    $PortToken = ":$TargetPort"

    if (-not [string]::IsNullOrEmpty($Text)) {
        if ($Text -match "Funnel on") {
            $FunnelOn = $true
        }
        foreach ($line in ($Text -split "`r?`n")) {
            if ([string]::IsNullOrEmpty($FoundHost)) {
                $m = [regex]::Match($line, "https://([^/:\s]+)")
                if ($m.Success) {
                    $FoundHost = $m.Groups[1].Value
                }
            }
            $idx = $line.IndexOf($PortToken)
            if ($idx -ge 0) {
                $afterIdx = $idx + $PortToken.Length
                if (($afterIdx -ge $line.Length) -or ($line[$afterIdx] -notmatch "[0-9]")) {
                    $PortMatched = $true
                }
            }
        }
    }

    return [pscustomobject]@{
        Host        = $FoundHost
        FunnelOn    = $FunnelOn
        PortMatched = $PortMatched
    }
}

Write-Host "==> [1/3] Checking Tailscale Funnel on port $Port..." -ForegroundColor Cyan
if (-not (Get-Command tailscale -ErrorAction SilentlyContinue)) {
    throw "tailscale CLI not found in PATH. Install Tailscale (https://tailscale.com/download) and sign in first."
}

$StatusText = (& tailscale funnel status 2>&1 | Out-String)
$Status = Parse-FunnelStatus -Text $StatusText -TargetPort $Port

if ((-not $Status.FunnelOn) -or (-not $Status.PortMatched)) {
    Write-Host "Enabling Tailscale Funnel: tailscale funnel --bg $Port ..."
    & tailscale funnel --bg $Port
    if ($LASTEXITCODE -ne 0) {
        throw "tailscale funnel --bg $Port failed (exit code $LASTEXITCODE). Ensure Tailscale Funnel is enabled in your tailnet ACLs."
    }
    Start-Sleep -Seconds 1
    $StatusText = (& tailscale funnel status 2>&1 | Out-String)
    $Status = Parse-FunnelStatus -Text $StatusText -TargetPort $Port
}

if ([string]::IsNullOrWhiteSpace($PublicHost)) {
    $PublicHost = $Status.Host
}
if ([string]::IsNullOrWhiteSpace($PublicHost)) {
    throw "Could not extract public HTTPS host from 'tailscale funnel status'. Pass -PublicHost <your-node.ts.net> explicitly."
}
Write-Host "Tailscale Funnel host: https://$PublicHost -> 127.0.0.1:$Port"

Write-Host "==> [2/3] Initializing OAuth credentials in $OAuthDir..." -ForegroundColor Cyan
if (-not (Test-Path $OAuthDir)) {
    New-Item -ItemType Directory -Path $OAuthDir -Force | Out-Null
}

$AllowlistPath = Join-Path $OAuthDir "allowlist.toml"
$RepoAllowlist = Join-Path $RepoRoot "config\allowlist.toml"
if ((-not (Test-Path $AllowlistPath)) -and (Test-Path $RepoAllowlist)) {
    Copy-Item -Path $RepoAllowlist -Destination $AllowlistPath -Force
}

$RequiredSecrets = @("master_bearer", "owner_code", "cookie_secret")
$AllPresent = $true
foreach ($name in $RequiredSecrets) {
    if (-not (Test-Path (Join-Path $OAuthDir $name))) {
        $AllPresent = $false
    }
}

$BinExe = Join-Path $RepoRoot "bin\gemlatch.exe"
if (-not (Test-Path $BinExe)) {
    $FallbackExe = Join-Path $RepoRoot "target\release\gemlatch.exe"
    if (Test-Path $FallbackExe) {
        $BinExe = $FallbackExe
    } else {
        throw "gemlatch.exe not found at $BinExe. Run .\scripts\install.ps1 first."
    }
}

if (-not $AllPresent) {
    $KeyFile = Join-Path $OAuthDir "secret.key"
    $ArgsList = @(
        "--root", $RepoRoot,
        "--allowlist", $AllowlistPath,
        "--key-file", $KeyFile,
        "--host", "127.0.0.1",
        "--port", "$Port",
        "--enable-delegate",
        "--enable-async-jobs",
        "--oauth-dir", $OAuthDir,
        "--public-host", $PublicHost
    )

    Write-Host "Starting one-time gemlatch OAuth bootstrap on 127.0.0.1:$Port ..."
    $Proc = Start-Process -FilePath $BinExe -ArgumentList $ArgsList -WorkingDirectory $RepoRoot -WindowStyle Hidden -PassThru
    try {
        $Deadline = (Get-Date).AddSeconds(12)
        $Ready = $false
        while ((Get-Date) -lt $Deadline) {
            Start-Sleep -Milliseconds 300
            if ($Proc.HasExited) {
                throw "gemlatch exited early during OAuth bootstrap (exit code $($Proc.ExitCode)). Check whether port $Port is already in use."
            }
            $SecretsReady = $true
            foreach ($name in $RequiredSecrets) {
                if (-not (Test-Path (Join-Path $OAuthDir $name))) {
                    $SecretsReady = $false
                }
            }
            if ($SecretsReady) {
                try {
                    $Resp = Invoke-WebRequest -Uri "http://127.0.0.1:$Port/healthz" -UseBasicParsing -TimeoutSec 2
                    if ($Resp.StatusCode -eq 200) {
                        $Ready = $true
                        break
                    }
                } catch {
                    # Keep waiting until /healthz responds
                }
            }
        }
        if (-not $Ready) {
            throw "Timed out waiting for OAuth initialization and /healthz on 127.0.0.1:$Port."
        }
        Write-Host "OAuth credentials generated in $OAuthDir"
    } finally {
        if ((-not $KeepRunning) -and ($null -ne $Proc) -and (-not $Proc.HasExited)) {
            Stop-Process -Id $Proc.Id -Force -ErrorAction SilentlyContinue
        }
    }
} else {
    Write-Host "Existing OAuth credentials found in $OAuthDir (reusing)."
}

Write-Host "==> [3/3] Gemini Web Developer Mode registration details" -ForegroundColor Cyan
$OwnerCodePath = Join-Path $OAuthDir "owner_code"
$OwnerCode = (Get-Content -Path $OwnerCodePath -Raw).Trim()

$CopiedNote = ""
if (Get-Command Set-Clipboard -ErrorAction SilentlyContinue) {
    try {
        Set-Clipboard -Value $OwnerCode
        $CopiedNote = " (copied to clipboard)"
    } catch {
        # Clipboard unavailable in headless sessions; ignore
    }
}

Write-Host ""
Write-Host "============================================================" -ForegroundColor Green
Write-Host "  MCP Endpoint URL : https://$PublicHost/mcp"
Write-Host "  Protocol         : Streamable HTTP"
Write-Host "  Auth             : OAuth (enter owner_code on authorize page)"
Write-Host "  Owner Code       : $OwnerCode$CopiedNote" -ForegroundColor Yellow
Write-Host "============================================================" -ForegroundColor Green
Write-Host ""
Write-Host "Steps in Gemini Web (https://gemini.google.com):"
Write-Host "  1. Set Google Account language to English (United States) and enable Gemini Apps Activity."
Write-Host "  2. Open Preferences -> </> Developer Mode -> Add Custom MCP App."
Write-Host "  3. Enter Name = $Mention (matching --mention), URL = https://$PublicHost/mcp, Protocol = Streamable HTTP."
Write-Host "  4. Start the gateway before clicking Save/Authorize:"
Write-Host "     .\bin\gemlatch.exe ensure-ready --port $Port --public-host $PublicHost --format text"
Write-Host "  5. When redirected to https://$PublicHost/oauth/authorize, paste the Owner Code above and approve."
Write-Host "  6. Verify end-to-end readiness:"
Write-Host "     .\bin\gemlatch.exe doctor --port $Port --public-host $PublicHost"

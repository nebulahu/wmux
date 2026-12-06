<#
.SYNOPSIS
    Installs or upgrades wmux on Windows (portable, zero admin/UAC required).
.DESCRIPTION
    Downloads the official wmux Windows x64 zip from GitHub Releases, strictly verifies its
    SHA-256 checksum (fail-closed unless -AllowUnverified is explicitly passed), extracts
    wmux.exe and wmuxd.exe into $InstallDir, adds $InstallDir to per-user PATH (`wmux setup-path`),
    and optionally registers the Explorer context menu.
.EXAMPLE
    irm https://raw.githubusercontent.com/nebulahu/wmux/main/scripts/install.ps1 | iex
.EXAMPLE
    .\scripts\install.ps1 -Version "0.7.0" -RegisterContextMenu
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "wmux"),
    [string]$Repo = "nebulahu/wmux",
    [switch]$NoPath,
    [switch]$RegisterContextMenu,
    [switch]$AllowUnverified
)

$ErrorActionPreference = "Stop"
if ($PSVersionTable.PSVersion.Major -lt 6) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
}

if (-not [Environment]::Is64BitOperatingSystem) {
    throw "wmux requires 64-bit Windows (x64)."
}

if ($Repo -notmatch '^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$') {
    throw "Invalid GitHub repository identifier '$Repo'."
}

$headers = @{
    "User-Agent" = "wmux-installer"
    "Accept"     = "application/vnd.github+json"
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    Write-Host "[1/5] Querying latest wmux release from github.com/$Repo..." -ForegroundColor Cyan
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers
    $tagRaw = [string]$release.tag_name
    if ([string]::IsNullOrWhiteSpace($tagRaw)) {
        throw "Could not resolve latest release tag from GitHub API."
    }
    $Version = $tagRaw.TrimStart('v', 'V')
} else {
    $Version = $Version.TrimStart('v', 'V')
}

if ($Version -notmatch '^\d+\.\d+\.\d+([.-][0-9A-Za-z.]+)*$') {
    throw "Invalid semantic version '$Version'."
}

$tag = "v$Version"
$assetName = "wmux-$tag-windows-x64.zip"
$baseUrl = "https://github.com/$Repo/releases/download/$tag"
$zipUrl = "$baseUrl/$assetName"
$shaUrl = "$zipUrl.sha256"

$tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("wmux-install-" + [Guid]::NewGuid().ToString("N"))
$zipPath = Join-Path $tempRoot $assetName
$extractDir = Join-Path $tempRoot "extract"

New-Item -ItemType Directory -Force -Path $tempRoot | Out-Null

try {
    Write-Host "[2/5] Downloading $assetName..." -ForegroundColor Cyan
    Invoke-WebRequest -Uri $zipUrl -OutFile $zipPath -UseBasicParsing -Headers $headers

    # Strictly verify SHA-256 sidecar checksum (fail-closed unless -AllowUnverified is specified)
    $shaPath = Join-Path $tempRoot "$assetName.sha256"
    $shaDownloaded = $false
    try {
        Invoke-WebRequest -Uri $shaUrl -OutFile $shaPath -UseBasicParsing -Headers $headers
        $shaDownloaded = $true
    } catch {
        if ($AllowUnverified) {
            Write-Warning "Could not download $assetName.sha256; proceeding only because -AllowUnverified was passed."
        } else {
            throw "Failed to download required SHA-256 checksum ($shaUrl). Re-run with -AllowUnverified only if installing an older release without a .sha256 sidecar. Error: $($_.Exception.Message)"
        }
    }

    if ($shaDownloaded) {
        $rawLine = (Get-Content -Path $shaPath -Raw).Trim()
        if ($rawLine -notmatch '^([0-9a-fA-F]{64})(?:\s+\*?(.+))?$') {
            throw "Downloaded checksum file '$assetName.sha256' is malformed (expected 64-char SHA-256 hex)."
        }
        $expected = $Matches[1].ToLowerInvariant()
        $actual = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $expected) {
            throw "SHA-256 verification FAILED! Expected $expected, got $actual."
        }
        Write-Host "  SHA-256 verified: $actual" -ForegroundColor Green
    }

    Write-Host "[3/5] Extracting binaries to $InstallDir..." -ForegroundColor Cyan
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force

    $srcWmux = Join-Path $extractDir "wmux.exe"
    $srcWmuxd = Join-Path $extractDir "wmuxd.exe"
    if (-not (Test-Path $srcWmux) -or -not (Test-Path $srcWmuxd)) {
        throw "Downloaded archive is missing wmux.exe or wmuxd.exe."
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $resolvedInstallDir = (Resolve-Path -Path $InstallDir).Path.TrimEnd('\')

    # Guard against overwriting a running wmux GUI from the same install directory (prevents mismatched binaries)
    $runningGui = @(
        Get-Process -Name "wmux" -ErrorAction SilentlyContinue |
            Where-Object {
                try {
                    $_.Path -and ((Split-Path -Parent $_.Path).TrimEnd('\') -ieq $resolvedInstallDir)
                } catch { $false }
            }
    )
    if ($runningGui.Count -gt 0) {
        throw "wmux.exe is currently running from '$resolvedInstallDir'. Please close wmux first and re-run this installer to upgrade cleanly."
    }

    # Stop running wmuxd cleanly if upgrading an existing installation, and wait for it to exit
    $existingWmux = Join-Path $resolvedInstallDir "wmux.exe"
    if (Test-Path $existingWmux) {
        try {
            & $existingWmux daemon stop 2>$null | Out-Null
        } catch {
            # Ignore when no daemon is running
        }
        $global:LASTEXITCODE = 0
        for ($i = 0; $i -lt 30; $i++) {
            $runningDaemon = @(
                Get-Process -Name "wmuxd" -ErrorAction SilentlyContinue |
                    Where-Object {
                        try {
                            $_.Path -and ((Split-Path -Parent $_.Path).TrimEnd('\') -ieq $resolvedInstallDir)
                        } catch { $false }
                    }
            )
            if ($runningDaemon.Count -eq 0) { break }
            Start-Sleep -Milliseconds 100
        }
    }

    Copy-Item -Path $srcWmux -Destination (Join-Path $resolvedInstallDir "wmux.exe") -Force
    Copy-Item -Path $srcWmuxd -Destination (Join-Path $resolvedInstallDir "wmuxd.exe") -Force

    $installedExe = Join-Path $resolvedInstallDir "wmux.exe"

    if (-not $NoPath) {
        Write-Host "[4/5] Configuring per-user PATH via wmux setup-path..." -ForegroundColor Cyan
        & $installedExe setup-path
        if ($LASTEXITCODE -ne 0) {
            throw "wmux setup-path failed with exit code $LASTEXITCODE"
        }
    } else {
        Write-Host "[4/5] Skipping PATH configuration (-NoPath)." -ForegroundColor Yellow
    }

    if ($RegisterContextMenu) {
        Write-Host "[5/5] Registering Windows Explorer context menu..." -ForegroundColor Cyan
        & $installedExe context-menu install
        if ($LASTEXITCODE -ne 0) {
            throw "wmux context-menu install failed with exit code $LASTEXITCODE"
        }
    } else {
        Write-Host "[5/5] Skipping Explorer context menu (pass -RegisterContextMenu to enable)." -ForegroundColor DarkGray
    }

    Write-Host ""
    Write-Host "wmux $tag installed successfully to $resolvedInstallDir" -ForegroundColor Green
    if (-not $NoPath) {
        Write-Host "Open a new terminal and run 'wmux' to launch." -ForegroundColor Green
    }
} finally {
    if (Test-Path $tempRoot) {
        Remove-Item -Recurse -Force $tempRoot -ErrorAction SilentlyContinue
    }
}

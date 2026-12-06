param(
    [string]$Version = "0.7.0"
)

$ErrorActionPreference = "Stop"
$Version = $Version.TrimStart('v', 'V')
if ($Version -notmatch '^\d+\.\d+\.\d+([.-][0-9A-Za-z.]+)*$') {
    throw "Invalid semantic version '$Version'"
}
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:LOCALAPPDATA\Microsoft\WinGet\Links;C:\Program Files\CMake\bin;$env:PATH"

$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

Write-Host "[1/4] Building release binaries (static CRT)..." -ForegroundColor Cyan
cargo build --release --workspace
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$wmuxExe = Join-Path $repoRoot "target\release\wmux.exe"
$wmuxdExe = Join-Path $repoRoot "target\release\wmuxd.exe"

if (-not (Test-Path $wmuxExe) -or -not (Test-Path $wmuxdExe)) {
    throw "Expected release binaries not found in target\release"
}

Write-Host "[2/4] Verifying native DLL dependencies (zero external runtime DLLs)..." -ForegroundColor Cyan
$vsWhere = "C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe"
$dumpbin = $null
if (Test-Path $vsWhere) {
    $vsPath = & $vsWhere -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1
    if ($vsPath) {
        $dumpbin = Get-ChildItem -Path (Join-Path $vsPath "VC\Tools\MSVC") -Recurse -Filter "dumpbin.exe" -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -match 'Hostx64\\x64' } |
            Select-Object -First 1
    }
}

$allowedSystemDlls = @(
    "advapi32.dll",
    "bcrypt.dll",
    "bcryptprimitives.dll",
    "combase.dll",
    "comctl32.dll",
    "crypt32.dll",
    "d3d11.dll",
    "dcomp.dll",
    "dwmapi.dll",
    "dwrite.dll",
    "dxgi.dll",
    "gdi32.dll",
    "icuuc.dll",
    "imm32.dll",
    "kernel32.dll",
    "ntdll.dll",
    "ole32.dll",
    "oleaut32.dll",
    "shell32.dll",
    "shlwapi.dll",
    "user32.dll",
    "uxtheme.dll",
    "winhttp.dll",
    "ws2_32.dll"
)

if (-not $dumpbin) {
    throw "dumpbin.exe not found; cannot verify zero external runtime DLL dependency gate."
}

foreach ($bin in @($wmuxExe, $wmuxdExe)) {
    Write-Host "  Dependencies of $(Split-Path -Leaf $bin):"
    $rawOut = & $dumpbin.FullName /dependents $bin
    if ($LASTEXITCODE -ne 0) {
        throw "dumpbin.exe failed for $(Split-Path -Leaf $bin) with exit code $LASTEXITCODE"
    }
    $deps = @(
        $rawOut |
            Select-String '^\s+([A-Za-z0-9._-]+\.dll)\s*$' |
            ForEach-Object { $_.Matches[0].Groups[1].Value }
    )
    if ($deps.Count -eq 0) {
        throw "dumpbin.exe returned zero DLL entries for $(Split-Path -Leaf $bin); refusing to pass empty dependency check."
    }
    $unexpected = @()
    foreach ($dll in $deps) {
        Write-Host "    $dll"
        $lower = $dll.ToLowerInvariant()
        $isNonCrtApiSet = ($lower.StartsWith("api-ms-win-") -or $lower.StartsWith("ext-ms-win-")) -and (-not $lower.StartsWith("api-ms-win-crt-"))
        if (-not $isNonCrtApiSet -and ($allowedSystemDlls -notcontains $lower)) {
            $unexpected += $dll
        }
    }
    if ($unexpected.Count -gt 0) {
        throw "Zero-external-DLL check FAILED for $(Split-Path -Leaf $bin): unexpected DLL(s): $($unexpected -join ', ')"
    }
}

Write-Host "[3/4] Staging portable package..." -ForegroundColor Cyan
$distDir = Join-Path $repoRoot "dist"
$stageDir = Join-Path $distDir "wmux-v$Version-windows-x64"
$zipPath = Join-Path $distDir "wmux-v$Version-windows-x64.zip"
$shaPath = "$zipPath.sha256"

if (Test-Path $stageDir) { Remove-Item -Recurse -Force $stageDir }
if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
if (Test-Path $shaPath) { Remove-Item -Force $shaPath }
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

Copy-Item $wmuxExe $stageDir
Copy-Item $wmuxdExe $stageDir

Write-Host "[4/4] Creating zip archive and SHA-256 checksum..." -ForegroundColor Cyan
Compress-Archive -Path "$stageDir\*" -DestinationPath $zipPath
$hashHex = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$zipLeaf = Split-Path -Leaf $zipPath
"$hashHex  $zipLeaf" | Set-Content -Path $shaPath -Encoding ASCII

$wmuxSizeMB = [Math]::Round((Get-Item $wmuxExe).Length / 1MB, 2)
$wmuxdSizeMB = [Math]::Round((Get-Item $wmuxdExe).Length / 1MB, 2)
$zipSizeMB = [Math]::Round((Get-Item $zipPath).Length / 1MB, 2)
Write-Host "Done! wmux.exe=${wmuxSizeMB}MB, wmuxd.exe=${wmuxdSizeMB}MB, archive=$zipPath (${zipSizeMB}MB), sha256=$hashHex" -ForegroundColor Green

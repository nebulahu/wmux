param(
    [string]$Version = "0.1.0"
)

$ErrorActionPreference = "Stop"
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

Write-Host "[2/4] Verifying native DLL dependencies..." -ForegroundColor Cyan
$vsPath = & "C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe" -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1
$dumpbin = Get-ChildItem -Path (Join-Path $vsPath "VC\Tools\MSVC") -Recurse -Filter "dumpbin.exe" -ErrorAction SilentlyContinue | Where-Object { $_.FullName -match 'Hostx64\\x64' } | Select-Object -First 1

if ($dumpbin) {
    foreach ($bin in @($wmuxExe, $wmuxdExe)) {
        Write-Host "  Dependencies of $(Split-Path -Leaf $bin):"
        $deps = & $dumpbin.FullName /dependents $bin | Select-String '\.dll$'
        $deps | ForEach-Object { Write-Host "    $($_.Line.Trim())" }
        $nonSystem = $deps | Where-Object { $_.Line -match 'VCRUNTIME|MSVCP' }
        if ($nonSystem) {
            Write-Warning "Found non-static VC++ runtime dependency: $nonSystem"
        }
    }
} else {
    Write-Warning "dumpbin.exe not found; skipping DLL dependency check."
}

Write-Host "[3/4] Staging portable package..." -ForegroundColor Cyan
$distDir = Join-Path $repoRoot "dist"
$stageDir = Join-Path $distDir "wmux-v$Version-windows-x64"
$zipPath = Join-Path $distDir "wmux-v$Version-windows-x64.zip"

if (Test-Path $stageDir) { Remove-Item -Recurse -Force $stageDir }
if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

Copy-Item $wmuxExe $stageDir
Copy-Item $wmuxdExe $stageDir
Copy-Item (Join-Path $repoRoot "README.md") $stageDir
Copy-Item (Join-Path $repoRoot "docs\PRD.md") $stageDir

Write-Host "[4/4] Creating zip archive..." -ForegroundColor Cyan
Compress-Archive -Path "$stageDir\*" -DestinationPath $zipPath

$wmuxSizeMB = [Math]::Round((Get-Item $wmuxExe).Length / 1MB, 2)
$wmuxdSizeMB = [Math]::Round((Get-Item $wmuxdExe).Length / 1MB, 2)
$zipSizeMB = [Math]::Round((Get-Item $zipPath).Length / 1MB, 2)
Write-Host "Done! wmux.exe=${wmuxSizeMB}MB, wmuxd.exe=${wmuxdSizeMB}MB, archive=$zipPath (${zipSizeMB}MB)" -ForegroundColor Green

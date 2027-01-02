# Builds Starry in release mode and refreshes dist\Starry.
# Usage:  powershell -ExecutionPolicy Bypass -File .\build.ps1
param(
    [string]$FfmpegBin = $(if ($env:FFMPEG_BIN) { $env:FFMPEG_BIN } else { "C:\Users\starb\Tools\ffmpeg\ffmpeg-9.1-essentials_build\bin" })
)

# PowerShell 5.1 turns cargo's stderr progress into error records; judge by exit code instead.
$ErrorActionPreference = "Continue"
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $root

# Rust toolchain + linker live outside the default PATH on this machine; keep any existing entries too.
$prefix = @("C:\Users\starb\Tools\mingw64\bin", (Join-Path $env:USERPROFILE ".cargo\bin"))
$env:Path = (($prefix + $env:Path) -join ";")

cargo build --release
if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed ($LASTEXITCODE)" }

$dist = Join-Path $root "dist\Starry"
New-Item -ItemType Directory -Force -Path $dist | Out-Null
Copy-Item (Join-Path $root "target\release\Starry.exe") (Join-Path $dist "Starry.exe") -Force

$release = Join-Path $root "target\release"
$lic = Join-Path (Split-Path -Parent $FfmpegBin) "LICENSE"
# Slim package: only ffmpeg.exe ships beside Starry.exe. It handles both capture
# encoding and built-in clip playback decoding, and the selftest verifies streams with it.
foreach ($stale in @("ffprobe.exe", "ffplay.exe", "Starry-Setup.zip")) {
    foreach ($dir in @($dist, $release, (Join-Path $root "dist"))) {
        $p = Join-Path $dir $stale
        if (Test-Path $p) { Remove-Item $p -Force }
    }
}
$src = Join-Path $FfmpegBin "ffmpeg.exe"
if (-not (Test-Path $src)) { throw "Missing $src (set FFMPEG_BIN or -FfmpegBin to an FFmpeg bin folder)" }
# Also drop it beside the cargo binary so running target\release\Starry.exe works outside dist.
Copy-Item $src (Join-Path $dist "ffmpeg.exe") -Force
Copy-Item $src (Join-Path $release "ffmpeg.exe") -Force
if (Test-Path $lic) {
    Copy-Item $lic (Join-Path $dist "FFMPEG-LICENSE.txt") -Force
    Copy-Item $lic (Join-Path $release "FFMPEG-LICENSE.txt") -Force
}

# Zip the folder so it can be handed over as one file (clean first-run state; no user config inside).
$zip = Join-Path $root "dist\Starry-Star-Edition-Setup.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path (Join-Path $dist "*") -DestinationPath $zip -CompressionLevel Optimal
Write-Host "Zipped $zip ($([math]::Round((Get-Item $zip).Length / 1MB, 1)) MB)"

Write-Host "Built $dist"
Get-ChildItem $dist | Select-Object Name, @{n='MB';e={[math]::Round($_.Length/1MB,1)}} | Format-Table -AutoSize

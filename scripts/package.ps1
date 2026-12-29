# Builds LostByte and puts it in dist\LostByte (bundles FFmpeg by default; pass -Slim to omit FFmpeg):
#   dist\lostbyte-standalone.exe                    (single lightweight executable)
#   dist\THIRD-PARTY-NOTICES.txt                    (licenses of what is built into it: publish both)
#   dist\LostByte\lostbyte.exe
#   dist\LostByte\qpdf\qpdf.exe + its DLLs          (found by the app in its "qpdf" subfolder)
#   dist\LostByte\ffmpeg\ffmpeg.exe, ffprobe.exe    (bundled by default; omitted with -Slim)
#   dist\LostByte\licenses\...                      (LostByte, font, qpdf, and FFmpeg licenses)
# Usage: powershell -ExecutionPolicy Bypass -File scripts\package.ps1 [-Zip] [-SkipBuild] [-Slim]
#        [-FfmpegDir <folder with ffmpeg.exe>] [-QpdfDir <folder with qpdf.exe>]
param(
    [string]$FfmpegDir,
    [string]$QpdfDir,
    [switch]$Zip,
    [switch]$SkipBuild,
    [switch]$Slim
)
$ErrorActionPreference = 'Stop'
$bundleFfmpeg = -not $Slim
$root = Split-Path -Parent $PSScriptRoot
$out = Join-Path $root ($(if ($Slim) { 'dist\LostByte-slim' } else { 'dist\LostByte' }))

function Find-ToolDir([string]$given, [string]$exe, [string[]]$fallbacks) {
    if ($given) { return $given }
    $env:Path = [Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' + [Environment]::GetEnvironmentVariable('Path', 'User')
    $cmd = Get-Command $exe -ErrorAction SilentlyContinue
    if ($cmd) {
        $item = Get-Item $cmd.Source
        if ($item.Target) { return Split-Path -Parent ([string]$item.Target) }
        return Split-Path -Parent $cmd.Source
    }
    foreach ($f in $fallbacks) { if (Test-Path (Join-Path $f $exe)) { return $f } }
    throw "$exe not found. Install it (winget install Gyan.FFmpeg / QPDF.QPDF) or pass its folder."
}

$qpDir = Find-ToolDir $QpdfDir 'qpdf.exe' @((Join-Path $env:ProgramFiles 'qpdf\bin'))
if (-not (Test-Path "$qpDir\qpdf.exe")) { throw "Missing $qpDir\qpdf.exe" }

if ($bundleFfmpeg) {
    $ffDir = Find-ToolDir $FfmpegDir 'ffmpeg.exe' @()
    foreach ($need in @("$ffDir\ffmpeg.exe", "$ffDir\ffprobe.exe")) {
        if (-not (Test-Path $need)) { throw "Missing $need" }
    }
    $encoders = & "$ffDir\ffmpeg.exe" -hide_banner -encoders 2>$null | Out-String
    $filters = & "$ffDir\ffmpeg.exe" -hide_banner -filters 2>$null | Out-String
    foreach ($n in 'libsvtav1', 'libopus') { if ($encoders -notmatch "\b$n\b") { throw "This FFmpeg lacks $n" } }
    if ($filters -notmatch '\blibvmaf\b') { Write-Warning 'This FFmpeg lacks libvmaf: the quality check will be off.' }
}

if (-not $SkipBuild) {
    Push-Location $root
    try {
        cargo build -p lostbyte-app --release
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    } finally { Pop-Location }
}

if (Test-Path $out) { Remove-Item -Recurse -Force $out }
$null = New-Item -ItemType Directory -Force "$out\qpdf", "$out\licenses"
if ($bundleFfmpeg) { $null = New-Item -ItemType Directory -Force "$out\ffmpeg" }

Copy-Item (Join-Path $root 'target\release\lostbyte.exe') $out
Copy-Item (Join-Path $root 'target\release\lostbyte.exe') (Join-Path $root 'dist\lostbyte-standalone.exe') -Force
if (Test-Path (Join-Path $root 'README.md')) { Copy-Item (Join-Path $root 'README.md') "$out\README.md" }
if ($bundleFfmpeg) { Copy-Item "$ffDir\ffmpeg.exe", "$ffDir\ffprobe.exe" "$out\ffmpeg" }
Copy-Item "$qpDir\qpdf.exe" "$out\qpdf"
Get-ChildItem $qpDir -Filter '*.dll' | Copy-Item -Destination "$out\qpdf"

Copy-Item (Join-Path $root 'LICENSE') "$out\licenses\LostByte-LICENSE.txt"
if ($bundleFfmpeg) {
    $ffHome = Split-Path -Parent $ffDir
    if (Test-Path "$ffHome\LICENSE") { Copy-Item "$ffHome\LICENSE" "$out\licenses\FFmpeg-LICENSE.txt" }
    if (Test-Path "$ffHome\README.txt") { Copy-Item "$ffHome\README.txt" "$out\licenses\FFmpeg-build-README.txt" }
}
$qpLicense = Join-Path (Split-Path -Parent $qpDir) 'share\doc\qpdf\manual-html\_sources\license.rst.txt'
if (Test-Path $qpLicense) { Copy-Item $qpLicense "$out\licenses\qpdf-LICENSE.txt" }
Copy-Item (Join-Path $PSScriptRoot 'licenses\Apache-2.0.txt') "$out\licenses\Apache-2.0.txt"
Copy-Item (Join-Path $root 'crates\lostbyte-app\ui\fonts\OFL-*.txt') "$out\licenses"
& (Join-Path $PSScriptRoot 'third-party.ps1') -Out "$out\licenses\THIRD-PARTY-NOTICES.txt"
Copy-Item "$out\licenses\THIRD-PARTY-NOTICES.txt" (Join-Path $root 'dist\THIRD-PARTY-NOTICES.txt') -Force

$qpVersion = (& "$qpDir\qpdf.exe" --version 2>$null | Select-Object -First 1)
if ($bundleFfmpeg) {
    $ffVersion = (& "$ffDir\ffmpeg.exe" -hide_banner -version 2>$null | Select-Object -First 1)
    $ffConfig = (& "$ffDir\ffmpeg.exe" -hide_banner -buildconf 2>$null | Out-String)
    $ffSection = @"
FFmpeg ($ffVersion)
  License: GPL (this build includes GPL parts), see FFmpeg-LICENSE.txt.
  Source: https://ffmpeg.org/download.html#releases (same version as above),
  and the build's libraries and their versions in FFmpeg-build-README.txt.
  Build configuration:
$ffConfig
"@
} else {
    $ffSection = "FFmpeg is not bundled in this slim package; LostByte uses ffmpeg.exe/ffprobe.exe from PATH or an 'ffmpeg\' subfolder next to lostbyte.exe.`n"
}
$sources = @"
LostByte is free software under the GNU GPL version 3 or later (LostByte-LICENSE.txt).
Its source code is published with every release.
The libraries and fonts built into lostbyte.exe: THIRD-PARTY-NOTICES.txt.

Bundled programs, run as separate executables:

$ffSection
qpdf ($qpVersion)
  License: Apache License 2.0, see qpdf-LICENSE.txt and Apache-2.0.txt.
  Source: https://github.com/qpdf/qpdf/releases
"@
[IO.File]::WriteAllText("$out\licenses\SOURCES.txt", $sources.Replace("`r`n", "`n"))

$mb = [math]::Round(((Get-ChildItem $out -Recurse -File | Measure-Object Length -Sum).Sum / 1MB), 1)
Write-Output "Packaged $out ($mb MB)"

if ($Zip) {
    $zipName = if ($Slim) { 'dist\LostByte-slim.zip' } else { 'dist\LostByte.zip' }
    $zipPath = Join-Path $root $zipName
    $zipOk = $false
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        Start-Sleep -Milliseconds (1000 * $attempt)
        try {
            if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
            Compress-Archive -Path $out -DestinationPath $zipPath -ErrorAction Stop
            $zipOk = $true
            break
        } catch {
            if ($attempt -eq 3) { throw }
            Write-Warning "Compress-Archive attempt $attempt failed (likely transient file lock); retrying..."
        }
    }
    if ($zipOk) { Write-Output "Zipped $zipPath" }
}

# Writes the licenses of everything that is built into lostbyte.exe to one text file: a list of the
# libraries, then every license text once, with the libraries it came with. package.ps1 runs it, so
# that the list always fits the build.
# Usage: powershell -ExecutionPolicy Bypass -File scripts\third-party.ps1 -Out <file>
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'
[Console]::OutputEncoding = [Text.Encoding]::UTF8

Push-Location $root
try {
    $used = @{}
    cargo tree --locked -p lostbyte-app -e normal --target $target --prefix none -f '{p}' | ForEach-Object {
        if ($_ -match '^(\S+) v(\S+)') { $used["$($matches[1]) $($matches[2])"] = $true }
    }
    if ($LASTEXITCODE -ne 0) { throw 'cargo tree failed' }
    $meta = cargo metadata --locked --format-version 1 --filter-platform $target | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
} finally { Pop-Location }
$packages = @($meta.packages | Where-Object { $_.source -and $used["$($_.name) $($_.version)"] } | Sort-Object name, version)
if ($packages.Count -lt 100) { throw "Only $($packages.Count) libraries found: the list is not complete" }

# Text of a license -> who came with it. The same text with other line breaks counts once.
$texts = [ordered]@{}
function Add-Text([string]$who, [string]$text) {
    $text = $text.Replace("`r`n", "`n").Trim()
    $key = $text -replace '\s+', ' '
    if (-not $texts.Contains($key)) { $texts[$key] = @{ text = $text; who = New-Object Collections.ArrayList } }
    if ($texts[$key].who -notcontains $who) { $null = $texts[$key].who.Add($who) }
}
$isLicense = '^(licen[sc]e|copying|copyright|unlicense|notice)([-_.].*)?$'
$list = foreach ($p in $packages) {
    $who = "$($p.name) $($p.version)"
    $dir = Split-Path -Parent $p.manifest_path
    $files = @(Get-ChildItem $dir -File | Where-Object { $_.Name -match $isLicense })
    # C libraries come with their own, a few folders down (mozjpeg, libdeflate).
    $files += @(Get-ChildItem $dir -Directory | Where-Object { $_.Name -in 'vendor', 'libdeflate', 'LICENSES', 'licenses' } |
        ForEach-Object { Get-ChildItem $_.FullName -File -Recurse -Depth 1 } |
        Where-Object { $_.Name -match $isLicense -or $_.Directory.Name -match '^licenses$' -or $_.Name -eq 'README.ijg' })
    foreach ($f in $files) { Add-Text $who ([IO.File]::ReadAllText($f.FullName)) }
    $line = "$who`n  License: $($p.license)`n"
    if ($p.repository) { $line += "  Source: $($p.repository)`n" }
    if (-not $files) {
        $line += "  By: $(if ($p.authors) { $p.authors -join ', ' } else { "the $($p.name) authors" }) (its package holds no license text; the general one is below)`n"
    }
    $line
}
Get-ChildItem (Join-Path $root 'crates\lostbyte-app\ui\fonts\OFL-*.txt') | ForEach-Object {
    Add-Text "the font $($_.BaseName.Substring(4))" ([IO.File]::ReadAllText($_.FullName))
}
Add-Text 'every library under Apache-2.0' ([IO.File]::ReadAllText((Join-Path $PSScriptRoot 'licenses\Apache-2.0.txt')))
Add-Text 'every library under MIT that has no text of its own' ([IO.File]::ReadAllText((Join-Path $PSScriptRoot 'licenses\MIT.txt')))

$rule = '=' * 80
$parts = @(
    'LostByte is free software under the GNU General Public License, version 3 or later.'
    'Its source code: https://github.com/yousifmk16/LostByte'
    'It is built with the libraries and fonts below. Slint is used under the GNU GPL, version 3.'
    'This software is based in part on the work of the Independent JPEG Group.'
    ''
    $rule
    "LIBRARIES ($($packages.Count))"
    $rule
    ''
) + $list + @($rule, 'FONTS', $rule, '', 'Figtree, Geist, IBM Plex Sans, Inter, Manrope, Mona Sans: SIL Open Font License 1.1', '')
foreach ($t in $texts.Values) { $parts += @($rule, "LICENSE TEXT OF: $($t.who -join ', ')", $rule, '', $t.text, '') }
[IO.File]::WriteAllText($Out, (($parts -join "`n") -replace "`n", "`r`n"))
Write-Output "Wrote $Out ($($packages.Count) libraries, $($texts.Count) license texts)"

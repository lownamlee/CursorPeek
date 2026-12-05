[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$AssetsDirectory,
    [Parameter(Mandatory = $true)][ValidatePattern('^[0-9a-f]{40}$')][string]$SourceRevision,
    [Parameter(Mandatory = $true)][ValidatePattern('^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$')][string]$Version
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression
$utf8Strict = [System.Text.UTF8Encoding]::new($false, $true)

function Read-BoundedJson {
    param([string]$Path)
    $file = Get-Item -LiteralPath $Path
    if ($file.PSIsContainer -or $file.Length -gt 1048576) {
        throw 'Qualification JSON must be a file no larger than 1 MiB.'
    }
    return ($utf8Strict.GetString([System.IO.File]::ReadAllBytes($file.FullName)) | ConvertFrom-Json)
}

function Assert-Properties {
    param($Object, [string[]]$Names)
    if ($null -eq $Object -or $Object -isnot [PSCustomObject]) {
        throw 'Qualification schema requires a JSON object.'
    }
    $actual = @($Object.PSObject.Properties.Name)
    if ($actual.Count -ne $Names.Count) { throw 'Qualification schema has unexpected or missing fields.' }
    foreach ($name in $Names) {
        if ($actual -cnotcontains $name) { throw "Qualification schema is missing '$name'." }
    }
}

function Assert-Integer {
    param($Value, [long]$Minimum, [long]$Maximum)
    if (($Value -isnot [int] -and $Value -isnot [long]) -or
        $Value -lt $Minimum -or $Value -gt $Maximum) {
        throw 'Qualification contains an invalid integer metric.'
    }
}

function Get-StreamHash {
    param([System.IO.Stream]$Stream)
    $algorithm = [System.Security.Cryptography.SHA256]::Create()
    try { return [System.BitConverter]::ToString($algorithm.ComputeHash($Stream)).Replace('-', '').ToLowerInvariant() }
    finally { $algorithm.Dispose() }
}

function Get-FileHashText {
    param([string]$Path)
    $stream = [System.IO.File]::OpenRead($Path)
    try { return Get-StreamHash $stream }
    finally { $stream.Dispose() }
}

$root = (Resolve-Path -LiteralPath $AssetsDirectory).Path
$receiptName = "CursorPeek-$Version.qualification.json"
$receipt = Read-BoundedJson (Join-Path $root $receiptName)
Assert-Properties $receipt @(
    'schema_version', 'gate_result', 'source_revision', 'executable_sha256', 'resolver_executable_sha256', 'report_sha256',
    'resolver_rows', 'positive_coverage_percent', 'wrong_paths', 'runner_failures',
    'resolver_p95_us', 'window_failures', 'missing_resolver_coverage', 'missing_window_coverage', 'evidence'
)
Assert-Integer $receipt.schema_version 1 1
if ($receipt.gate_result -isnot [string] -or $receipt.gate_result -cne 'PASS' -or
    $receipt.source_revision -isnot [string] -or $receipt.source_revision -cne $SourceRevision) {
    throw 'Qualification must PASS for the exact tagged source revision.'
}
foreach ($hash in @($receipt.executable_sha256, $receipt.resolver_executable_sha256, $receipt.report_sha256)) {
    if ($hash -isnot [string] -or $hash -cnotmatch '^[0-9a-f]{64}$') {
        throw 'Qualification contains an invalid SHA-256 hash.'
    }
}
Assert-Integer $receipt.resolver_rows 2000 ([long]::MaxValue)
Assert-Integer $receipt.wrong_paths 0 0
Assert-Integer $receipt.runner_failures 0 0
Assert-Integer $receipt.window_failures 0 0
Assert-Integer $receipt.resolver_p95_us 0 50000
$coverage = $receipt.positive_coverage_percent
if (($coverage -isnot [double] -and $coverage -isnot [int] -and $coverage -isnot [long] -and
    $coverage -isnot [decimal]) -or $coverage -lt 99.9 -or $coverage -gt 100) {
    throw 'Qualification positive coverage is below the release threshold.'
}
foreach ($missing in @('missing_resolver_coverage', 'missing_window_coverage')) {
    if ($receipt.$missing -isnot [array] -or $receipt.$missing.Count -ne 0) {
        throw 'Qualification OS, DPI, topology, or interaction coverage is incomplete.'
    }
}
if ($receipt.evidence -isnot [array] -or $receipt.evidence.Count -lt 3 -or $receipt.evidence.Count -gt 4096) {
    throw 'Qualification evidence must be a bounded nonempty array.'
}
$counts = @{ resolver = 0; window = 0; scenario = 0 }
$names = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
foreach ($entry in $receipt.evidence) {
    Assert-Properties $entry @('kind', 'name', 'sha256')
    if ($entry.kind -isnot [string] -or @('resolver', 'window', 'scenario') -cnotcontains $entry.kind -or
        $entry.name -isnot [string] -or $entry.name.Length -gt 255 -or
        [string]::IsNullOrWhiteSpace($entry.name) -or $entry.name -match '[/\\:\x00-\x1f]' -or
        $entry.sha256 -isnot [string] -or $entry.sha256 -cnotmatch '^[0-9a-f]{64}$' -or
        -not $names.Add("$($entry.kind):$($entry.name)")) {
        throw 'Qualification evidence has invalid, duplicate, or unsafe file identities.'
    }
    $counts[$entry.kind]++
}
if ($counts.resolver -lt 1 -or $counts.window -ne 1 -or $counts.scenario -ne 1) {
    throw 'Qualification evidence requires resolver sessions, one window session, and one scenario matrix.'
}

# Verify the canonical release set. The receipt is supplemental evidence; it does not replace or
# rewrite the already-attested SHA256SUMS.txt for the four prepared release assets.
$artifactNames = @(
    "CursorPeek-$Version-windows-x64-portable.zip",
    "CursorPeek-$Version-windows-x64-setup.exe",
    "CursorPeek-$Version.cdx.json"
)
$expectedNames = @($artifactNames + @('SHA256SUMS.txt', $receiptName))
$files = @(Get-ChildItem -LiteralPath $root -Force)
if ($files.Count -ne $expectedNames.Count) { throw 'Qualified draft must contain exactly the canonical assets and receipt.' }
foreach ($file in $files) {
    if ($file.PSIsContainer -or ($file.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0 -or
        $expectedNames -cnotcontains $file.Name) { throw 'Qualified draft contains an unexpected asset.' }
}
$checksumLines = @([System.IO.File]::ReadAllLines((Join-Path $root 'SHA256SUMS.txt'), $utf8Strict))
if ($checksumLines.Count -ne $artifactNames.Count) { throw 'Release checksum manifest must contain exactly three artifacts.' }
$seen = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
foreach ($line in $checksumLines) {
    if ($line -cnotmatch '^([0-9a-f]{64})  ([^/\\\r\n]+)$') { throw 'Invalid release checksum manifest.' }
    $hash = $Matches[1]
    $name = $Matches[2]
    if ($artifactNames -cnotcontains $name -or -not $seen.Add($name) -or
        (Get-FileHashText (Join-Path $root $name)) -cne $hash) { throw 'Draft release artifact differs from its prepared checksum.' }
}

$packageStream = [System.IO.File]::OpenRead((Join-Path $root $artifactNames[0]))
$archive = [System.IO.Compression.ZipArchive]::new($packageStream, [System.IO.Compression.ZipArchiveMode]::Read)
try {
    $exeEntries = @($archive.Entries | Where-Object FullName -CEQ "CursorPeek-$Version/CursorPeek.exe")
    $metadataEntries = @($archive.Entries | Where-Object FullName -CEQ "CursorPeek-$Version/RELEASE-METADATA.json")
    if ($exeEntries.Count -ne 1 -or $metadataEntries.Count -ne 1 -or
        $exeEntries[0].Length -lt 1 -or $exeEntries[0].Length -gt 268435456 -or $metadataEntries[0].Length -gt 1048576) {
        throw 'Portable candidate must contain one bounded executable and release metadata.'
    }
    $stream = $exeEntries[0].Open()
    try { $exeHash = Get-StreamHash $stream }
    finally { $stream.Dispose() }
    $stream = $metadataEntries[0].Open()
    $reader = [System.IO.StreamReader]::new($stream, $utf8Strict)
    try { $metadata = $reader.ReadToEnd() | ConvertFrom-Json }
    finally { $reader.Dispose(); $stream.Dispose() }
    if ($metadata.source_revision -cne $SourceRevision -or $metadata.source_dirty -isnot [bool] -or
        $metadata.source_dirty -or $metadata.version -cne $Version -or
        $metadata.executable.sha256.ToLowerInvariant() -cne $exeHash -or
        $exeHash -cne $receipt.executable_sha256) {
        throw 'Qualification does not match the exact clean portable executable being published.'
    }
}
finally { $archive.Dispose(); $packageStream.Dispose() }
Write-Host "Release qualification matches source $SourceRevision and executable $exeHash."

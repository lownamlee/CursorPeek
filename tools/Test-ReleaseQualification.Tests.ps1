# Standalone regression checks; all generated data is synthetic and is never release evidence.
[CmdletBinding()]
param()
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression
$repo = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$tempBase = [System.IO.Path]::GetFullPath([System.IO.Path]::GetTempPath())
$testRoot = Join-Path $tempBase ('cursorpeek-qualification-tests-' + [guid]::NewGuid().ToString('N'))
[System.IO.Directory]::CreateDirectory($testRoot) | Out-Null
$utf8 = [System.Text.UTF8Encoding]::new($false)
$revision = 'a' * 40
$version = '9.8.7'
$receiptPath = Join-Path $testRoot "CursorPeek-$version.qualification.json"
$gate = Join-Path $PSScriptRoot 'Test-WindowsQualification.ps1'
$validator = Join-Path $PSScriptRoot 'Test-ReleaseQualification.ps1'
$checks = 0

function Assert-Rejected {
    param([scriptblock]$Operation)
    $rejected = $false
    try { & $Operation | Out-Null }
    catch { $rejected = $true }
    if (-not $rejected) { throw 'An invalid qualification was accepted.' }
    $script:checks++
}

function Write-Json {
    param($Document, [string]$Path)
    [System.IO.File]::WriteAllText($Path, (($Document | ConvertTo-Json -Depth 8) + "`n"), $utf8)
}

function Get-FixtureHash {
    param([string]$Path)
    $stream = [System.IO.File]::OpenRead($Path)
    $algorithm = [System.Security.Cryptography.SHA256]::Create()
    try {
        return [System.BitConverter]::ToString($algorithm.ComputeHash($stream)).Replace('-', '').ToLowerInvariant()
    }
    finally { $algorithm.Dispose(); $stream.Dispose() }
}

try {
    $scenarios = @(Import-Csv -LiteralPath (Join-Path $repo 'corpus/scenarios.tsv') -Delimiter "`t")
    $dpiValues = @('100', '125', '150', '175', '200')
    $resolverHeader = [System.IO.File]::ReadAllLines((Join-Path $repo 'qualification/schema-example.resolver.tsv'))[0]
    foreach ($os in @('windows10', 'windows11')) {
        $lines = [System.Collections.Generic.List[string]]::new()
        $lines.Add($resolverHeader)
        for ($index = 0; $index -lt 1000; $index++) {
            $scenario = $scenarios[$index % $scenarios.Count]
            $layout = if ($scenario.layout -ceq 'all') { 'details' } else { $scenario.layout }
            $path = "C:\synthetic_not_evidence\file_$index.txt"
            if ($scenario.expectation -ceq 'resolve') {
                $expected = $path; $status = 'resolved'; $actual = $path
                $reason = 'shell.resolved'; $verdict = 'correct_positive'
            }
            else {
                $expected = ''; $status = 'unsupported'; $actual = ''
                $reason = 'uia.unsupported_location'; $verdict = 'correct_fail_closed'
            }
            $lines.Add((@(($index + 1), $os, 'synthetic_not_evidence', $dpiValues[$index % 5],
                $layout, $scenario.scenario, $index, ($index + 10000), $scenario.expectation,
                $expected, $status, $actual, '10', $reason, '0', '0', $verdict) -join "`t"))
        }
        [System.IO.File]::WriteAllLines((Join-Path $testRoot "$os.results.tsv"), $lines, $utf8)
    }
    $lines = [System.Collections.Generic.List[string]]::new()
    $lines.Add([System.IO.File]::ReadAllLines((Join-Path $repo 'qualification/schema-example.window.tsv'))[0])
    $caseId = 1
    $windowScenarios = @('center', 'work_area_top_left', 'work_area_top_right', 'work_area_bottom_left',
        'work_area_bottom_right', 'negative_origin_monitor', 'mixed_dpi_transition', 'explorer_restart')
    $interactions = @('timeout', 'move', 'wheel', 'left_click', 'right_click')
    foreach ($os in @('windows10', 'windows11')) {
        for ($index = 0; $index -lt $windowScenarios.Count; $index++) {
            $interaction = $interactions[$index % 5]
            $click = if ($interaction -in @('left_click', 'right_click')) { 'yes' } else { 'n/a' }
            $lines.Add((@($caseId, $os, 'synthetic_not_evidence', $dpiValues[$index % 5], 'details',
                $windowScenarios[$index], $interaction, 'yes', 'yes', $click, 'yes', 'yes', 'yes',
                '10', 'Synthetic parser regression only; not evidence.') -join "`t"))
            $caseId++
        }
    }
    $window = Join-Path $testRoot 'window.tsv'
    [System.IO.File]::WriteAllLines($window, $lines, $utf8)
    $exe = Join-Path $testRoot 'synthetic.exe'
    [System.IO.File]::WriteAllBytes($exe, [byte[]]@(1, 2, 3, 4))
    $gateArgs = @{
        ResolverResultsDirectory = $testRoot; WindowEvidence = $window
        Report = (Join-Path $testRoot 'report.md'); Executable = $exe
        ResolverExecutable = $exe; SourceRevision = $revision; Receipt = $receiptPath
    }
    & $gate @gateArgs | Out-Null
    $receiptText = [System.IO.File]::ReadAllText($receiptPath)
    $receipt = $receiptText | ConvertFrom-Json
    if ($receipt.source_revision -cne $revision -or $receipt.resolver_rows -ne 2000 -or
        $receipt.evidence.Count -ne 4) { throw 'The gate did not bind its recomputed metrics and evidence.' }
    Assert-Rejected { & $gate @gateArgs }
    $invalid = $gateArgs.Clone()
    $invalid.Receipt = Join-Path $testRoot 'schema-only.json'
    $invalid.ValidateOnly = $true
    Assert-Rejected { & $gate @invalid }
    $invalid = $gateArgs.Clone()
    $invalid.Remove('ResolverResultsDirectory')
    $invalid.ResolverResults = Join-Path $repo 'qualification/schema-example.resolver.tsv'
    $invalid.WindowEvidence = Join-Path $repo 'qualification/schema-example.window.tsv'
    $invalid.Report = Join-Path $testRoot 'failed-report.md'
    $invalid.Receipt = Join-Path $testRoot 'failed-receipt.json'
    Assert-Rejected { & $gate @invalid }
    if (Test-Path -LiteralPath $invalid.Receipt) { throw 'A failed full gate issued a receipt.' }

    $assets = Join-Path $testRoot 'assets'
    [System.IO.Directory]::CreateDirectory($assets) | Out-Null
    $package = Join-Path $assets "CursorPeek-$version-windows-x64-portable.zip"
    $stream = [System.IO.File]::Create($package)
    $archive = [System.IO.Compression.ZipArchive]::new($stream, [System.IO.Compression.ZipArchiveMode]::Create)
    try {
        $entry = $archive.CreateEntry("CursorPeek-$version/CursorPeek.exe")
        $target = $entry.Open()
        try { $target.Write([byte[]]@(1, 2, 3, 4), 0, 4) }
        finally { $target.Dispose() }
        $metadata = @{
            version = $version; source_revision = $revision; source_dirty = $false
            executable = @{ sha256 = $receipt.executable_sha256 }
        } | ConvertTo-Json -Depth 4
        $entry = $archive.CreateEntry("CursorPeek-$version/RELEASE-METADATA.json")
        $target = $entry.Open()
        $bytes = $utf8.GetBytes($metadata)
        try { $target.Write($bytes, 0, $bytes.Length) }
        finally { $target.Dispose() }
    }
    finally { $archive.Dispose(); $stream.Dispose() }
    [System.IO.File]::WriteAllText((Join-Path $assets "CursorPeek-$version-windows-x64-setup.exe"), 'synthetic installer', $utf8)
    [System.IO.File]::WriteAllText((Join-Path $assets "CursorPeek-$version.cdx.json"), '{}', $utf8)
    $checksums = @(
        Get-ChildItem -LiteralPath $assets -File | ForEach-Object {
            (Get-FixtureHash $_.FullName) + '  ' + $_.Name
        }
    )
    [System.IO.File]::WriteAllLines((Join-Path $assets 'SHA256SUMS.txt'), $checksums, $utf8)
    $assetReceipt = Join-Path $assets ([System.IO.Path]::GetFileName($receiptPath))
    [System.IO.File]::WriteAllText($assetReceipt, $receiptText, $utf8)
    & $validator -AssetsDirectory $assets -SourceRevision $revision -Version $version | Out-Null
    $checks++
    Assert-Rejected { & $validator -AssetsDirectory $assets -SourceRevision ('b' * 40) -Version $version }
    foreach ($mutation in @(
        { param($r) $r.gate_result = 'FAIL' },
        { param($r) $r.executable_sha256 = 'b' * 64 },
        { param($r) $r.resolver_rows = 1999 },
        { param($r) $r.resolver_rows = '2000' },
        { param($r) $r.positive_coverage_percent = 99.8 },
        { param($r) $r.resolver_p95_us = 50001 },
        { param($r) $r.wrong_paths = 1 },
        { param($r) $r.missing_window_coverage = @('windows11') },
        { param($r) $r.evidence = @() },
        { param($r) $r.evidence[0].name = '..\private.tsv' },
        { param($r) $r.evidence[1].name = $r.evidence[0].name },
        { param($r) $r | Add-Member -NotePropertyName unexpected -NotePropertyValue 'field' }
    )) {
        $modified = $receiptText | ConvertFrom-Json
        & $mutation $modified
        Write-Json $modified $assetReceipt
        Assert-Rejected { & $validator -AssetsDirectory $assets -SourceRevision $revision -Version $version }
    }
    [System.IO.File]::WriteAllText($assetReceipt, $receiptText, $utf8)
    $updateStream = [System.IO.File]::Open($package, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite)
    $updateArchive = [System.IO.Compression.ZipArchive]::new($updateStream, [System.IO.Compression.ZipArchiveMode]::Update)
    try {
        $updateArchive.GetEntry("CursorPeek-$version/RELEASE-METADATA.json").Delete()
        $entry = $updateArchive.CreateEntry("CursorPeek-$version/RELEASE-METADATA.json")
        $target = $entry.Open()
        $bytes = $utf8.GetBytes((@{
            version = $version; source_revision = $revision; source_dirty = $true
            executable = @{ sha256 = $receipt.executable_sha256 }
        } | ConvertTo-Json -Depth 4))
        try { $target.Write($bytes, 0, $bytes.Length) }
        finally { $target.Dispose() }
    }
    finally { $updateArchive.Dispose(); $updateStream.Dispose() }
    $checksums = @($checksums | ForEach-Object {
        if ($_ -like '*-portable.zip') {
            (Get-FixtureHash $package) + '  ' + [System.IO.Path]::GetFileName($package)
        } else { $_ }
    })
    [System.IO.File]::WriteAllLines((Join-Path $assets 'SHA256SUMS.txt'), $checksums, $utf8)
    Assert-Rejected { & $validator -AssetsDirectory $assets -SourceRevision $revision -Version $version }
    [System.IO.File]::AppendAllText($package, 'changed')
    Assert-Rejected { & $validator -AssetsDirectory $assets -SourceRevision $revision -Version $version }

    # Mock only the GitHub transport, exercising the real remote-tag parser and annotated peel.
    $mockState = [PSCustomObject]@{
        Objects = [System.Collections.Queue]::new()
        Endpoints = [System.Collections.Generic.List[string]]::new()
        ExitCode = 0
    }
    $transport = {
        $mockState.Endpoints.Add(($args -join ' '))
        $global:LASTEXITCODE = $mockState.ExitCode
        if ($mockState.ExitCode -ne 0) { return '' }
        return ($mockState.Objects.Dequeue() | ConvertTo-Json -Depth 4)
    }.GetNewClosure()
    Set-Item -Path Function:gh -Value $transport
    $tagResolver = Join-Path $PSScriptRoot 'Get-ReleaseTagRevision.ps1'
    $mockState.Objects.Enqueue(@{ object = @{ type = 'commit'; sha = $revision } })
    if ((& $tagResolver -Repository 'example/CursorPeek' -Tag 'v9.8.7') -cne $revision) {
        throw 'A lightweight remote release tag did not resolve.'
    }
    $checks++
    $mockState.Objects.Enqueue(@{ object = @{ type = 'tag'; sha = ('c' * 40) } })
    $mockState.Objects.Enqueue(@{ object = @{ type = 'commit'; sha = $revision } })
    if ((& $tagResolver -Repository 'example/CursorPeek' -Tag 'v9.8.7') -cne $revision -or
        $mockState.Endpoints[2] -cne ('api --method GET repos/example/CursorPeek/git/tags/' + ('c' * 40))) {
        throw 'An annotated remote tag was not peeled through the tag-object API.'
    }
    $checks++
    foreach ($invalidObject in @(
        @{ object = @{ type = 'tree'; sha = $revision } },
        @{ object = @{ type = 'commit'; sha = 'invalid' } }
    )) {
        $mockState.Objects.Enqueue($invalidObject)
        Assert-Rejected { & $tagResolver -Repository 'example/CursorPeek' -Tag 'v9.8.7' }
    }
    for ($index = 0; $index -lt 8; $index++) {
        $mockState.Objects.Enqueue(@{ object = @{ type = 'tag'; sha = ('c' * 40) } })
    }
    Assert-Rejected { & $tagResolver -Repository 'example/CursorPeek' -Tag 'v9.8.7' }
    $mockState.ExitCode = 1
    Assert-Rejected { & $tagResolver -Repository 'example/CursorPeek' -Tag 'v9.8.7' }
    $global:LASTEXITCODE = 0
    Write-Host "Passed $checks qualification receipt regression checks (synthetic fixtures only)."
}
finally {
    $resolved = [System.IO.Path]::GetFullPath($testRoot)
    if (-not $resolved.StartsWith($tempBase, [System.StringComparison]::OrdinalIgnoreCase) -or
        [System.IO.Path]::GetFileName($resolved) -notmatch '^cursorpeek-qualification-tests-[0-9a-f]{32}$') {
        throw 'Refusing cleanup outside the qualification test temporary directory.'
    }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}

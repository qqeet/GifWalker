#Requires -Version 7.0
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$repoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$manifestPath = Join-Path $repoRoot 'Cargo.toml'
$lockPath = Join-Path $repoRoot 'Cargo.lock'
$distDir = Join-Path $repoRoot 'dist'
$zipName = 'GifWalker-Windows-x64.zip'
$shaName = "$zipName.sha256"
$zipPath = Join-Path $distDir $zipName
$shaPath = Join-Path $distDir $shaName
$selfTestReportPath = Join-Path $distDir 'self-test-report.txt'
$expectedRootFiles = @('GifWalker.exe', 'LICENSE', 'README.txt', 'THIRD-PARTY-NOTICES.txt')

function Assert-NonEmptyFile {
    param(
        [Parameter(Mandatory)]
        [string]$Path,
        [Parameter(Mandatory)]
        [string]$Label
    )

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Required $Label file not found: $Path"
    }
    $item = Get-Item -LiteralPath $Path
    if ($item.Length -le 0) {
        throw "Required $Label file is empty: $Path"
    }
}

function Add-RemapPair {
    param(
        [Parameter(Mandatory)]
        [AllowEmptyCollection()]
        [System.Collections.Generic.List[string]]$FlagList,
        [AllowEmptyString()]
        [string]$SourcePath,
        [Parameter(Mandatory)]
        [string]$Alias
    )

    if ([string]::IsNullOrWhiteSpace($SourcePath)) {
        return
    }

    $full = [System.IO.Path]::GetFullPath($SourcePath).TrimEnd('\', '/')
    if ([string]::IsNullOrWhiteSpace($full)) {
        return
    }

    $FlagList.Add("--remap-path-prefix=$full=$Alias")
    $slash = $full -replace '\\', '/'
    if ($slash -ne $full) {
        $FlagList.Add("--remap-path-prefix=$slash=$Alias")
    }
}

function Assert-NoForbiddenPaths {
    param(
        [Parameter(Mandatory)]
        [byte[]]$Bytes,
        [Parameter(Mandatory)]
        [string]$ArtifactLabel,
        [Parameter(Mandatory)]
        [string[]]$ForbiddenLiterals
    )

    $views = [System.Collections.Generic.List[string]]::new()
    $views.Add([System.Text.Encoding]::Latin1.GetString($Bytes))

    $evenLen = $Bytes.Length - ($Bytes.Length % 2)
    if ($evenLen -gt 0) {
        $views.Add([System.Text.Encoding]::Unicode.GetString($Bytes, 0, $evenLen))
    }
    if ($Bytes.Length -ge 3) {
        $oddLen = ($Bytes.Length - 1) - (($Bytes.Length - 1) % 2)
        if ($oddLen -gt 0) {
            $views.Add([System.Text.Encoding]::Unicode.GetString($Bytes, 1, $oddLen))
        }
    }

    foreach ($literal in $ForbiddenLiterals) {
        if ([string]::IsNullOrWhiteSpace($literal)) {
            continue
        }
        foreach ($view in $views) {
            if ($view.IndexOf($literal, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                throw "Forbidden local path detected in $ArtifactLabel."
            }
        }
    }

    $regexChecks = @(
        @{ Name = 'Windows user profile path'; Pattern = '[A-Za-z]:[\\/]Users[\\/]' }
        @{ Name = 'Cargo cache path'; Pattern = '\.cargo[\\/](?:registry|git)[\\/]' }
        @{ Name = 'Rustup toolchain path'; Pattern = '\.rustup[\\/]toolchains[\\/]' }
        @{ Name = 'Absolute PDB path'; Pattern = '[A-Za-z]:[\\/][^\x00\r\n"''<>|]{1,260}\.pdb' }
    )

    foreach ($check in $regexChecks) {
        foreach ($view in $views) {
            if ([regex]::IsMatch($view, $check.Pattern, [System.Text.RegularExpressions.RegexOptions]::IgnoreCase)) {
                throw "Forbidden path pattern ($($check.Name)) detected in $ArtifactLabel."
            }
        }
    }
}

Assert-NonEmptyFile -Path $manifestPath -Label 'Cargo manifest'
Assert-NonEmptyFile -Path $lockPath -Label 'Cargo lockfile'
Assert-NonEmptyFile -Path (Join-Path $repoRoot 'README.txt') -Label 'release doc (README.txt)'
Assert-NonEmptyFile -Path (Join-Path $repoRoot 'LICENSE') -Label 'release doc (LICENSE)'
Assert-NonEmptyFile -Path (Join-Path $repoRoot 'THIRD-PARTY-NOTICES.txt') -Label 'release doc (THIRD-PARTY-NOTICES.txt)'

$rustcInfo = (& rustc -vV)
if ($LASTEXITCODE -ne 0) {
    throw "rustc -vV failed with exit code $LASTEXITCODE"
}
if (-not ($rustcInfo -match '^host:\s+x86_64-pc-windows-msvc$')) {
    throw "Expected x86_64-pc-windows-msvc host toolchain. Actual rustc -vV:`n$($rustcInfo -join "`n")"
}

$metadataJson = (& cargo metadata --manifest-path $manifestPath --no-deps --format-version 1 --locked)
if ($LASTEXITCODE -ne 0) {
    throw "cargo metadata failed with exit code $LASTEXITCODE"
}
$metadata = ($metadataJson -join "`n") | ConvertFrom-Json
$pkg = $metadata.packages | Where-Object { $_.name -eq 'gifwalker' } | Select-Object -First 1
if ($null -eq $pkg) {
    throw "Cargo.toml must define package 'gifwalker'."
}
if ($pkg.version -notmatch '^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$') {
    throw "Cargo.toml package version '$($pkg.version)' is not valid SemVer."
}
$binTarget = $pkg.targets | Where-Object { ($_.kind -contains 'bin') -and ($_.name -eq 'GifWalker') } | Select-Object -First 1
if ($null -eq $binTarget) {
    throw "Cargo.toml must define binary target 'GifWalker'."
}

$targetDir = [System.IO.Path]::GetFullPath([string]$metadata.target_directory)
$exePath = Join-Path $targetDir 'release\GifWalker.exe'

$userProfile = if ($env:USERPROFILE) { [System.IO.Path]::GetFullPath($env:USERPROFILE) } else { '' }
$cargoHome = if ($env:CARGO_HOME) {
    [System.IO.Path]::GetFullPath($env:CARGO_HOME)
} elseif ($userProfile) {
    [System.IO.Path]::GetFullPath((Join-Path $userProfile '.cargo'))
} else {
    ''
}
$rustupHome = if ($env:RUSTUP_HOME) {
    [System.IO.Path]::GetFullPath($env:RUSTUP_HOME)
} elseif ($userProfile) {
    [System.IO.Path]::GetFullPath((Join-Path $userProfile '.rustup'))
} else {
    ''
}

$rustFlags = [System.Collections.Generic.List[string]]::new()
Add-RemapPair -FlagList $rustFlags -SourcePath $userProfile -Alias '/user'
Add-RemapPair -FlagList $rustFlags -SourcePath $cargoHome -Alias '/cargo'
Add-RemapPair -FlagList $rustFlags -SourcePath $rustupHome -Alias '/rustup'
if (-not $targetDir.StartsWith($repoRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
    Add-RemapPair -FlagList $rustFlags -SourcePath $targetDir -Alias '/target'
}
Add-RemapPair -FlagList $rustFlags -SourcePath $repoRoot -Alias '/src'
$rustFlags.Add('-Cdebuginfo=0')
$rustFlags.Add('-Cstrip=debuginfo')
$rustFlags.Add('-Clink-arg=/PDBALTPATH:%_PDB%')

$encodedRustFlags = $rustFlags -join ([string][char]0x1f)

$prevEncoded = $env:CARGO_ENCODED_RUSTFLAGS
$prevRustFlags = $env:RUSTFLAGS
$prevIncremental = $env:CARGO_INCREMENTAL
try {
    [System.Environment]::SetEnvironmentVariable('CARGO_ENCODED_RUSTFLAGS', $encodedRustFlags, 'Process')
    [System.Environment]::SetEnvironmentVariable('CARGO_INCREMENTAL', '0', 'Process')
    [System.Environment]::SetEnvironmentVariable('RUSTFLAGS', $null, 'Process')

    Write-Host "Building locked release for gifwalker $($pkg.version) (x86_64-pc-windows-msvc)..."
    & cargo build --release --locked --manifest-path $manifestPath
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release --locked failed with exit code $LASTEXITCODE"
    }
}
finally {
    [System.Environment]::SetEnvironmentVariable('CARGO_ENCODED_RUSTFLAGS', $prevEncoded, 'Process')
    [System.Environment]::SetEnvironmentVariable('RUSTFLAGS', $prevRustFlags, 'Process')
    [System.Environment]::SetEnvironmentVariable('CARGO_INCREMENTAL', $prevIncremental, 'Process')
}

Assert-NonEmptyFile -Path $exePath -Label 'built executable (GifWalker.exe)'
$exeBytes = [System.IO.File]::ReadAllBytes($exePath)
if ($exeBytes.Length -lt 2 -or $exeBytes[0] -ne 0x4D -or $exeBytes[1] -ne 0x5A) {
    throw "Built binary is not a valid Windows PE executable: $exePath"
}

$forbiddenLiterals = [System.Collections.Generic.List[string]]::new()
foreach ($rawPath in @($repoRoot, $targetDir, $userProfile, $cargoHome, $rustupHome)) {
    if (-not [string]::IsNullOrWhiteSpace($rawPath)) {
        $norm = [System.IO.Path]::GetFullPath($rawPath).TrimEnd('\', '/')
        $forbiddenLiterals.Add($norm)
        $slash = $norm -replace '\\', '/'
        if ($slash -ne $norm) {
            $forbiddenLiterals.Add($slash)
        }
    }
}

Write-Host 'Scanning PE binary and release docs for forbidden local paths...'
Assert-NoForbiddenPaths -Bytes $exeBytes -ArtifactLabel 'GifWalker.exe' -ForbiddenLiterals $forbiddenLiterals.ToArray()
foreach ($docName in @('README.txt', 'LICENSE', 'THIRD-PARTY-NOTICES.txt')) {
    $docBytes = [System.IO.File]::ReadAllBytes((Join-Path $repoRoot $docName))
    Assert-NoForbiddenPaths -Bytes $docBytes -ArtifactLabel $docName -ForbiddenLiterals $forbiddenLiterals.ToArray()
}

New-Item -ItemType Directory -Path $distDir -Force | Out-Null
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
[System.IO.File]::WriteAllText($selfTestReportPath, '', $utf8NoBom)

Write-Host 'Running isolated CLI self-test...'
$psi = [System.Diagnostics.ProcessStartInfo]::new()
$psi.FileName = $exePath
$psi.WorkingDirectory = $distDir
$psi.UseShellExecute = $false
$psi.ArgumentList.Add('--self-test')
$psi.ArgumentList.Add($selfTestReportPath)

$proc = [System.Diagnostics.Process]::Start($psi)
if ($null -eq $proc) {
    throw "Failed to start self-test process: $exePath"
}
try {
    if (-not $proc.WaitForExit(180000)) {
        try { $proc.Kill($true) } catch {}
        throw 'Isolated CLI self-test timed out after 180 seconds.'
    }
    $exitCode = $proc.ExitCode
}
finally {
    $proc.Dispose()
}

$reportText = if (Test-Path -LiteralPath $selfTestReportPath -PathType Leaf) {
    [System.IO.File]::ReadAllText($selfTestReportPath, [System.Text.Encoding]::UTF8)
} else {
    ''
}
if ($exitCode -ne 0) {
    if (-not [string]::IsNullOrWhiteSpace($reportText)) {
        Write-Host $reportText
    }
    throw "Isolated CLI self-test failed with exit code $exitCode."
}
if ([string]::IsNullOrWhiteSpace($reportText)) {
    throw "Self-test report was not written or is empty: $selfTestReportPath"
}
if ($reportText -notmatch 'OVERALL:\s*PASS' -or $reportText -match 'OVERALL:\s*FAIL' -or $reportText -match '(?m)^\[FAIL\]') {
    Write-Host $reportText
    throw "Self-test report did not verify OVERALL: PASS: $selfTestReportPath"
}
$reportBytes = [System.IO.File]::ReadAllBytes($selfTestReportPath)
Assert-NoForbiddenPaths -Bytes $reportBytes -ArtifactLabel 'dist/self-test-report.txt' -ForbiddenLiterals $forbiddenLiterals.ToArray()

Write-Host "Packaging $zipName..."
$bundleFiles = [ordered]@{
    'GifWalker.exe'           = $exePath
    'LICENSE'                 = (Join-Path $repoRoot 'LICENSE')
    'README.txt'              = (Join-Path $repoRoot 'README.txt')
    'THIRD-PARTY-NOTICES.txt' = (Join-Path $repoRoot 'THIRD-PARTY-NOTICES.txt')
}

$fs = [System.IO.FileStream]::new(
    $zipPath,
    [System.IO.FileMode]::Create,
    [System.IO.FileAccess]::Write,
    [System.IO.FileShare]::None
)
try {
    $archive = [System.IO.Compression.ZipArchive]::new($fs, [System.IO.Compression.ZipArchiveMode]::Create, $false)
    try {
        foreach ($entryName in $bundleFiles.Keys) {
            [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $archive,
                $bundleFiles[$entryName],
                $entryName,
                [System.IO.Compression.CompressionLevel]::Optimal
            )
        }
    }
    finally {
        $archive.Dispose()
    }
}
finally {
    $fs.Dispose()
}

$readZip = [System.IO.Compression.ZipFile]::OpenRead($zipPath)
try {
    $actualEntries = @($readZip.Entries | ForEach-Object { $_.FullName } | Sort-Object)
    if ($actualEntries.Count -ne $expectedRootFiles.Count) {
        throw "Release ZIP must contain exactly $($expectedRootFiles.Count) root files, found $($actualEntries.Count)."
    }
    for ($i = 0; $i -lt $expectedRootFiles.Count; $i++) {
        if ($actualEntries[$i] -cne $expectedRootFiles[$i]) {
            throw "Release ZIP entry mismatch: expected '$($expectedRootFiles[$i])', got '$($actualEntries[$i])'."
        }
    }
    foreach ($entry in $readZip.Entries) {
        if ($entry.FullName.Contains('/') -or $entry.FullName.Contains('\')) {
            throw "Release ZIP entry must be at archive root: $($entry.FullName)"
        }
        if ($entry.Length -le 0) {
            throw "Release ZIP entry is empty: $($entry.FullName)"
        }
    }
}
finally {
    $readZip.Dispose()
}

$zipBytes = [System.IO.File]::ReadAllBytes($zipPath)
Assert-NoForbiddenPaths -Bytes $zipBytes -ArtifactLabel $zipName -ForbiddenLiterals $forbiddenLiterals.ToArray()

$sha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipPath).Hash.ToLowerInvariant()
$shaContent = "$sha256  $zipName`n"
[System.IO.File]::WriteAllText($shaPath, $shaContent, $utf8NoBom)

$writtenSha = ([System.IO.File]::ReadAllText($shaPath, [System.Text.Encoding]::UTF8)).TrimEnd("`r", "`n")
if ($writtenSha -cne "$sha256  $zipName") {
    throw "Checksum file verification failed: $shaPath"
}

Write-Host "Package ready: dist/$zipName ($($zipBytes.Length) bytes)"
Write-Host "SHA-256: $sha256  $zipName"
Write-Host "Self-test report: dist/self-test-report.txt (OVERALL: PASS)"

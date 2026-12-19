# Run from the workspace root with PowerShell 7.
param(
    [Parameter(Mandatory)] [string] $Tag,
    [ValidateSet('Check', 'Package', 'Verify')] [string] $Mode = 'Check',
    [string] $Directory = 'target/dist'
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path $PSScriptRoot -Parent
$driveRoot = Split-Path -Qualifier $repoRoot
$driveForgeHome = Join-Path "$driveRoot\" '.forge'
$driveForgeBin = Join-Path $driveForgeHome 'bin'
if (!$env:FORGE_HOME -and (Test-Path -LiteralPath (Join-Path $driveForgeBin 'forge.exe') -PathType Leaf)) {
    $env:FORGE_HOME = $driveForgeHome
    $env:PATH = "$driveForgeBin;$env:PATH"
} elseif (!(Get-Command forge.exe -CommandType Application -ErrorAction SilentlyContinue)) {
    $forgeHome = if ($env:FORGE_HOME) { $env:FORGE_HOME } else { Join-Path $HOME '.forge' }
    $forgeBin = Join-Path $forgeHome 'bin'
    if (Test-Path -LiteralPath (Join-Path $forgeBin 'forge.exe') -PathType Leaf) {
        $env:PATH = "$forgeBin;$env:PATH"
    }
}
if (!$env:FORGE_EXPERIMENTAL_WINDOWS) { $env:FORGE_EXPERIMENTAL_WINDOWS = '1' }
$metadata = forge metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or !$metadata.packages) { throw 'Cannot read workspace versions' }
foreach ($package in $metadata.packages) {
    if ($Tag -cne "v$($package.version)") {
        throw "$Tag does not match $($package.name) v$($package.version)"
    }
}
if (!(Get-Content -LiteralPath "release-notes/$Tag.md" -Raw).Trim()) {
    throw "Empty release notes for $Tag"
}
if ($Mode -eq 'Check') { return }

$name = "loopcast-$Tag-windows-x64.7z"
$archive = Join-Path $Directory $name
if ($Mode -eq 'Package') {
    if (!(Get-Command 7z -ErrorAction SilentlyContinue)) {
        throw '7z is required to package release archives'
    }
    $files = 'target/release/loopcast.exe', 'target/release/loopcast-cli.exe',
        'README.md', 'LICENSE-MIT', 'LICENSE-APACHE'
    # Resolve to absolute paths so 7z strips directory prefixes and creates a flat archive.
    $resolved = $files | ForEach-Object { (Resolve-Path -LiteralPath $_).Path }
    New-Item -ItemType Directory -Force -Path $Directory | Out-Null
    Remove-Item -LiteralPath $archive -Force -ErrorAction SilentlyContinue
    & 7z a -t7z -m0=lzma2 -mx=9 -mfb=64 -md=32m -ms=on -- $archive @resolved
    if ($LASTEXITCODE -ne 0) { throw "7z failed to create $archive" }
    $hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $name" | Set-Content -LiteralPath "$archive.sha256" -Encoding ascii
}

$actual = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
if ((Get-Content -LiteralPath "$archive.sha256" -Raw).TrimEnd() -cne "$actual  $name") {
    throw "Invalid SHA-256 for $name"
}
Write-Host "$actual  $name"
if ($Mode -eq 'Package') {
    $unpacked = [System.IO.Directory]::CreateTempSubdirectory('loopcast-').FullName
    try {
        & 7z x -y "-o$unpacked" -- $archive
        if ($LASTEXITCODE -ne 0) { throw "7z failed to extract $archive" }
        $entries = @(Get-ChildItem -LiteralPath $unpacked -Force)
        if ($entries.Count -ne $files.Count -or ($entries | Where-Object { $_.PSIsContainer })) {
            throw 'Archive layout is not flat or entry count differs'
        }
        foreach ($file in $files) {
            $copy = Join-Path $unpacked (Split-Path $file -Leaf)
            if ((Get-FileHash -LiteralPath $copy).Hash -ne (Get-FileHash -LiteralPath $file).Hash) {
                throw "Archive content differs from $file"
            }
        }
        $version = & "$unpacked/loopcast-cli.exe" --version
        if ($LASTEXITCODE -ne 0 -or $version -cne "loopcast-cli $($Tag.Substring(1))") {
            throw "Unexpected CLI version: $version"
        }
    } finally {
        Remove-Item -LiteralPath $unpacked -Recurse
    }
}

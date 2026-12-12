# Run from the workspace root with PowerShell 7.
param(
    [Parameter(Mandatory)] [string] $Tag,
    [ValidateSet('Check', 'Package', 'Verify')] [string] $Mode = 'Check',
    [string] $Directory = 'target/dist'
)

$ErrorActionPreference = 'Stop'
$metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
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

$name = "loopcast-$Tag-windows-x64.zip"
$archive = Join-Path $Directory $name
if ($Mode -eq 'Package') {
    $license = @(Get-ChildItem target/release/build -Filter LICENSE.md -File -Recurse |
        Where-Object { $_.Directory.Name -eq 'win-x64-release' })
    if ($license.Count -ne 1) { throw 'Expected exactly one WebRTC prebuilt license' }
    $files = 'target/release/loopcast.exe', 'target/release/loopcast-cli.exe',
        'README.md', 'LICENSE-MIT', 'LICENSE-APACHE', $license[0].FullName
    New-Item -ItemType Directory -Force -Path $Directory | Out-Null
    Compress-Archive -LiteralPath $files -DestinationPath $archive -Force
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
        Expand-Archive -LiteralPath $archive -DestinationPath $unpacked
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

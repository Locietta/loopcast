#requires -Version 7.4
<#
.SYNOPSIS
运行与 Windows CI 相同的检查，或通过固定开发槽位启动程序。
.EXAMPLE
pwsh -NoProfile -File scripts/dev.ps1 cli relay-check
.EXAMPLE
pwsh -NoProfile -File scripts/dev.ps1 net-test core hardware_codec_roundtrip
#>
param(
    [ValidateSet('format', 'format-check', 'lint', 'build', 'test', 'verify', 'run', 'cli', 'example', 'net-test', 'staged')]
    [string] $Task = 'verify'
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-Location (Split-Path $PSScriptRoot -Parent)

# Some shells inherit the Scoop rustup proxy on PATH without its paired homes.
$cargoHome = Split-Path (Split-Path (Get-Command cargo.exe -CommandType Application).Source)
$rustupHome = Join-Path (Split-Path $cargoHome) '.rustup'
if ((Split-Path $cargoHome -Leaf) -eq '.cargo' -and (Test-Path "$rustupHome/settings.toml")) {
    if (!$env:CARGO_HOME) { $env:CARGO_HOME = $cargoHome }
    if (!$env:RUSTUP_HOME) { $env:RUSTUP_HOME = $rustupHome }
}

function Test-StagedFormat {
    git diff --cached --check
    # A staged file can differ from the working tree. stdin also prevents
    # rustfmt from traversing unstaged child modules.
    $files = git -c core.quotePath=false diff --cached --name-only --diff-filter=ACMR -- '*.rs'
    foreach ($file in $files) {
        $diff = git show --no-textconv ":$file" | rustfmt --edition 2024 --check --config skip_children=true
        # Some rustfmt versions report stdin diffs with a successful exit.
        if ($diff) {
            $diff | Write-Host
            throw "Staged $file needs rustfmt. Format and re-stage the intended changes."
        }
    }
}

$tasks = if ($Task -eq 'verify') { 'format-check', 'lint', 'build', 'test' } else { $Task }
foreach ($step in $tasks) {
    Write-Host "loopcast / $step"
    switch ($step) {
        'format'       { cargo fmt --all }
        'format-check' { cargo fmt --all --check }
        'lint'         { cargo clippy --locked --workspace --all-targets -- -D warnings }
        'build'        { cargo build --locked --workspace --all-targets }
        'test'         { cargo test --locked --workspace }
        'staged'       { Test-StagedFormat }
        { $_ -in 'run','cli','example','net-test' } {
            & "$PSScriptRoot/dev-build.ps1" -Task $step -Options $args
        }
    }
}

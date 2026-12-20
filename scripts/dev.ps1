#requires -Version 7.4
<#
.SYNOPSIS
运行与 Windows CI 相同的检查（使用 Forge 编译器后端），或通过固定开发槽位启动程序。
.EXAMPLE
pwsh -NoProfile -File scripts/dev.ps1 cli relay-check
.EXAMPLE
pwsh -NoProfile -File scripts/dev.ps1 net-test core hardware_codec_roundtrip
#>
param(
    [ValidateSet('format', 'format-check', 'lint', 'build', 'test', 'proofs', 'verify', 'run', 'cli', 'example', 'net-test', 'staged')]
    [string] $Task = 'verify'
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repoRoot = Split-Path $PSScriptRoot -Parent
Set-Location $repoRoot

# Some shells inherit the Scoop rustup proxy on PATH without its paired homes.
$rustupCmd = Get-Command rustup.exe -CommandType Application -ErrorAction SilentlyContinue
if ($rustupCmd) {
    $cargoHome = Split-Path (Split-Path $rustupCmd.Source)
    $rustupHome = Join-Path (Split-Path $cargoHome) '.rustup'
    if ((Split-Path $cargoHome -Leaf) -eq '.cargo' -and (Test-Path "$rustupHome/settings.toml")) {
        if (!$env:CARGO_HOME) { $env:CARGO_HOME = $cargoHome }
        if (!$env:RUSTUP_HOME) { $env:RUSTUP_HOME = $rustupHome }
    }
}

# Locally, prefer a Forge install/store at the project's drive root (e.g. E:\.forge)
# so caches stay off C: and are shared across projects/worktrees on the same volume.
$driveRoot = Split-Path -Qualifier $repoRoot
$driveForgeHome = Join-Path "$driveRoot\" '.forge'
$driveForgeBin = Join-Path $driveForgeHome 'bin'
if (!$env:FORGE_HOME) {
    if (!$env:CI -and (Test-Path -LiteralPath (Join-Path $driveForgeBin 'forge.exe') -PathType Leaf)) {
        $env:FORGE_HOME = $driveForgeHome
        $env:PATH = "$driveForgeBin;$env:PATH"
    } elseif (Get-Command forge.exe -CommandType Application -ErrorAction SilentlyContinue) {
        if (!$env:CI -and !$env:FORGE_STORE -and $driveRoot -ine 'C:') {
            $env:FORGE_STORE = Join-Path $driveForgeHome 'store'
        }
    } elseif (Test-Path -LiteralPath (Join-Path $HOME '.forge\bin\forge.exe') -PathType Leaf) {
        $env:PATH = "$(Join-Path $HOME '.forge\bin');$env:PATH"
        if (!$env:CI -and !$env:FORGE_STORE -and $driveRoot -ine 'C:') {
            $env:FORGE_STORE = Join-Path $driveForgeHome 'store'
        }
    } else {
        throw "forge.exe not found. Install Forge via: `$env:FORGE_HOME='$driveForgeHome'; irm https://raw.githubusercontent.com/0xtlt/forge/main/install.ps1 | iex"
    }
} elseif (!(Get-Command forge.exe -CommandType Application -ErrorAction SilentlyContinue)) {
    $forgeBin = Join-Path $env:FORGE_HOME 'bin'
    if (Test-Path -LiteralPath (Join-Path $forgeBin 'forge.exe') -PathType Leaf) {
        $env:PATH = "$forgeBin;$env:PATH"
    }
}
if (!$env:FORGE_EXPERIMENTAL_WINDOWS) { $env:FORGE_EXPERIMENTAL_WINDOWS = '1' }
if (!$env:FORGE_NO_LLVM_FALLBACK) { $env:FORGE_NO_LLVM_FALLBACK = '1' }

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
        'format'       { forge fmt --all }
        'format-check' { forge fmt --all --check }
        'lint'         { forge clippy --locked --workspace --all-targets -- -D warnings }
        'build'        { forge build --locked --workspace --all-targets }
        'test'         { forge test --locked --workspace }
        'proofs'       {
            Push-Location (Join-Path $repoRoot 'proofs')
            try { lake build } finally { Pop-Location }
        }
        'staged'       { Test-StagedFormat }
        { $_ -in 'run','cli','example','net-test' } {
            & "$PSScriptRoot/dev-build.ps1" -Task $step -Options $args
        }
    }
}

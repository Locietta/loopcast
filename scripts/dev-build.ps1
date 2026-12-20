# Build without executing Cargo's hash-named test programs. Select only the
# target requested by the developer, including when the build is already fresh.
param([string]$Task, [string[]]$Options)

. "$PSScriptRoot/dev-slots.ps1"
$test = $Task -eq 'net-test'
if ($test) {
    if ($Options.Count -ne 2 -or $Options[0] -notin 'core','app' -or $Options[1] -notmatch '^[a-zA-Z0-9_:]+$') {
        throw 'Usage: scripts/dev.ps1 net-test <core|app> <test-name>'
    }
    $build = @('test','--no-run')
    if ($Options[0] -eq 'app') {
        $target = 'loopcast'
        $build += '-p','loopcast','--bin','loopcast'
    } else {
        $target = 'loopcast_core'
        $build += '-p','loopcast-core','--lib'
    }
    $runArgs = @($Options[1], '--ignored', '--test-threads=1', '--nocapture')
} else {
    $build = @('build')
    $runArgs = $Options
    if ($Task -eq 'example') {
        $target = $Options[0]
        $package = if ($target -eq 'local_relay') { 'loopcast-relay' } else { 'loopcast' }
        $crate = if ($target -eq 'local_relay') { 'relay' } else { 'app' }
        $examples = (Get-ChildItem -LiteralPath "$PSScriptRoot/../crates/$crate/examples" -Filter *.rs -File).BaseName
        if ($target -notin $examples) { throw "Specify a Loopcast example: $($examples -join ', ')" }
        $build += '-p',$package,'--example',$target
        $runArgs = @($Options | Select-Object -Skip 1)
        if ($target -eq 'dialogs') { $env:LOOPCAST_DEV_PROFILE = 'dialogs' }
    } else {
        $target = if ($Task -eq 'cli') { 'loopcast-cli' } else { 'loopcast' }
        $build += '-p',$target,'--bin',$target
    }
}
$artifacts = @(forge @build --locked --message-format=json-render-diagnostics |
    ForEach-Object { ConvertFrom-Json -InputObject $_ -AsHashtable } |
    Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq $target -and
        $_.executable -and $_.profile.test -eq $test })
if ($LASTEXITCODE -ne 0 -or $artifacts.Count -ne 1) { throw "Expected one executable for $target" }
Invoke-LoopcastDevBinary -Artifact $artifacts[0].executable -Arguments $runArgs -TestBinary:$test

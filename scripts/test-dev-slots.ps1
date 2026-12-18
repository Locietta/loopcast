#requires -Version 7.4
# Run on an idle development machine without requiring a relay, microphone or desktop.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
. "$PSScriptRoot/dev-slots.ps1"

$locks = @()
try {
    foreach ($slot in Get-LoopcastDevSlots) {
        # Keep previous slots reserved to reproduce concurrent worktrees.
        $output = @(pwsh -NoProfile -File "$PSScriptRoot/dev.ps1" cli --version)
        $output | Write-Host
        if (!($output -match "Loopcast dev slot $($slot.Number) ->") -or
            !($output -match '^loopcast-cli [0-9]') -or (Test-Path -LiteralPath $slot.Path)) {
            throw 'Unexpected slot or test result. Check whether other agents are testing.'
        }
        $locks += [IO.File]::Open("$($slot.Path).lock", 'OpenOrCreate', 'ReadWrite', 'None')
    }
    try {
        Invoke-LoopcastDevBinary -Artifact 'must-not-copy' -Arguments @()
        throw 'Expected the busy runner to reject a fourth invocation'
    } catch {
        if ($_.Exception.Message -notlike 'All three Loopcast*') { throw }
        Write-Host 'Busy-slot check passed'
    }
} finally {
    foreach ($lock in $locks) { $lock.Dispose() }
}
# Prove another command can reuse a slot after its initial owner exits.
pwsh -NoProfile -File "$PSScriptRoot/dev.ps1" cli relay-check --help

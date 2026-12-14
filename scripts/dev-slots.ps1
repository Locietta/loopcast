# Shared by pwsh 7 (builds) and Windows PowerShell 5.1 (NetSecurity).
function Get-LoopcastDevSlots {
    $root = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'loopcast-dev'
    foreach ($slot in 1..3) {
        [pscustomobject]@{
            Number = $slot
            Path = Join-Path $root "slot-$slot\loopcast-dev.exe"
        }
    }
}

function Invoke-LoopcastDevBinary([string]$Artifact, [string[]]$Arguments, [switch]$TestBinary) {
    # Hold an exclusive file handle across the copy and the entire child lifetime.
    # All worktrees of this user share the slots, but keep separate build caches.
    foreach ($slot in Get-LoopcastDevSlots) {
        $exe = $slot.Path
        $dir = [IO.Directory]::CreateDirectory((Split-Path $exe))
        try {
            $lock = [IO.File]::Open("$exe.lock", 'OpenOrCreate', 'ReadWrite', 'None')
        } catch [IO.IOException] {
            if (($_.Exception.HResult -band 0xffff) -ne 32) { throw }
            continue
        }
        try {
            if (!$env:LOOPCAST_DEV_PROFILE) { $env:LOOPCAST_DEV_PROFILE = "workspace-$($slot.Number)" }
            if ($env:LOOPCAST_DEV_PROFILE -notmatch '^[A-Za-z0-9_-]+$') { throw 'Invalid debug profile' }
            Write-Host "Loopcast dev slot $($slot.Number) -> $exe"
            # Copy into a new file before replacing the previous build. Never
            # modify a previous executable in place or use a hard link to Cargo.
            $tmp = Join-Path $dir.FullName ([IO.Path]::GetRandomFileName())
            try {
                [IO.File]::Copy($Artifact, $tmp)
                [IO.File]::Move($tmp, $exe, $true)
            } finally {
                [IO.File]::Delete($tmp)
            }
            try {
                if ($TestBinary) {
                    # Resolve one test only. A broad filter could launch unrelated
                    # microphone, fullscreen or tone tests on the user's desktop.
                    $name = [regex]::Escape($Arguments[0])
                    $found = @(& $exe --list --ignored $Arguments[0] |
                        Where-Object { $_ -cmatch "(^|::)${name}: test$" })
                    if ($found.Count -ne 1) { throw "Expected one ignored test named '$($Arguments[0])'" }
                    $Arguments[0] = $found[0] -replace ': test$', ''
                    $Arguments += '--exact'
                }
                & $exe @Arguments | Out-Host
                if ($LASTEXITCODE -ne 0) { throw "Loopcast exited with code $LASTEXITCODE" }
            } finally {
                [IO.File]::Delete($exe)
            }
            return
        } finally {
            $lock.Dispose()
        }
    }
    throw 'All three Loopcast dev slots are busy. Retry after one finishes.'
}

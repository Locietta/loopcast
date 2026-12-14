#requires -Version 5.1
# Windows PowerShell ships NetSecurity. Run this separately from building or
# testing so no Cargo command, test or application ever needs elevation.
param(
    [ValidateSet('Preview','Install','Remove')]
    [string]$Action = 'Preview',
    [switch]$Prune
)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/dev-slots.ps1"
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$prefix = "Loopcast.Dev.$($identity.User.Value)"
$group = 'Loopcast development (EasyTier)'
$slots = @(Get-LoopcastDevSlots)
if ($Action -ne 'Preview' -and !([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Use an elevated Windows PowerShell session for Install or Remove.'
}
$ours = @(Get-NetFirewallRule -PolicyStore PersistentStore -Name "$prefix.*" -ErrorAction SilentlyContinue |
    Where-Object { $_.Group -eq $group })
if ($Action -eq 'Remove') {
    if ($ours.Count) { $ours | Remove-NetFirewallRule }
    Write-Host "Removed $($ours.Count) Loopcast development rules."
    return
}

$addresses = @(Get-NetIPAddress -AddressFamily IPv4 -AddressState Preferred |
    Where-Object { $_.InterfaceAlias -like '*EasyTier*' -and $_.IPAddress -notlike '169.254.*' })
if ($addresses.Count -ne 1) { throw 'Expected one active EasyTier IPv4 address.' }
$ip = $addresses[0]
$bits = $ip.PrefixLength
if ($bits -lt 16 -or $bits -gt 30 -or $ip.InterfaceAlias -match '[*?\[\]]') {
    throw 'Expected an unambiguous EasyTier adapter with a /16 to /30 subnet.'
}
$bytes = ([ipaddress]$ip.IPAddress).GetAddressBytes()
for ($i = 0; $i -lt 4; $i++) {
    $bytes[$i] = $bytes[$i] -band (255 -shl [Math]::Min(8, [Math]::Max(0, 8 * ($i + 1) - $bits)))
}
$subnet = "$($bytes -join '.')/$bits"
$scope = @{
    Direction = 'Inbound'
    Action = 'Allow'
    InterfaceAlias = $ip.InterfaceAlias
    LocalAddress = $ip.IPAddress
    RemoteAddress = $subnet
    Profile = 'Any'
    EdgeTraversalPolicy = 'Block'
}
Write-Host "Only $($ip.InterfaceAlias) on $($ip.IPAddress) from $subnet, inbound TCP and UDP."
foreach ($slot in $slots) { Write-Host $slot.Path }

function Get-ObsoleteLoopcastRules {
    # Only Windows-generated inbound allows for retired test binaries or
    # deleted worktrees of this particular checkout. Never touch block rules.
    $root = [regex]::Escape((Split-Path $PSScriptRoot -Parent))
    $hashPath = "^$root\\target\\(debug|release)\\build\\loopcast(-core)?\\([a-f0-9]{16})\\out\\loopcast(_core)?-\3\.exe$"
    $treePath = "^$root\\\.worktrees\\[^\\]+\\"
    $running = @(Get-Process -Name 'loopcast-*','loopcast_core-*' -ErrorAction SilentlyContinue |
        Select-Object -ExpandProperty Path -ErrorAction SilentlyContinue)
    Get-NetFirewallRule -PolicyStore PersistentStore -Name '*loopcast*' -ErrorAction SilentlyContinue |
        Where-Object { $_.Action -eq 'Allow' -and $_.Direction -eq 'Inbound' -and !$_.Group } |
        ForEach-Object {
            if ($_.Name -match '^(TCP|UDP) Query User\{[0-9a-f-]+\}(.+\.exe)$') {
                $path = $Matches[2]
                if (($path -match $hashPath -or ($path -match $treePath -and !(Test-Path -LiteralPath $path))) -and
                    $path -notin $running -and ($_.DisplayName -eq [IO.Path]::GetFileNameWithoutExtension($path))) {
                    $_
                }
            }
        }
}
$obsolete = @()
if ($Prune) {
    $obsolete = @(Get-ObsoleteLoopcastRules)
    Write-Host "Retired automatic allow rules: $($obsolete.Count)"
    $obsolete | Select-Object -ExpandProperty DisplayName -Unique | ForEach-Object { Write-Host "  $_" }
}
Write-Host "Existing development rules: $($ours.Count)"
if ($Action -eq 'Preview') { return }

# Install a complete replacement before retiring any previous generation.
$generation = [guid]::NewGuid().ToString('N')
try {
    foreach ($slot in $slots) {
        foreach ($protocol in 'TCP','UDP') {
            $name = "$prefix.$generation.$($slot.Number).$protocol"
            New-NetFirewallRule @scope -Name $name -Group $group -Protocol $protocol -Program $slot.Path `
                -DisplayName "Loopcast dev $($slot.Number) $protocol (EasyTier)" -PolicyStore PersistentStore | Out-Null
        }
    }
    $created = @(Get-NetFirewallRule -PolicyStore ActiveStore -Name "$prefix.$generation.*" |
        Where-Object { $_.Enabled -eq 'True' -and $_.Action -eq 'Allow' -and $_.Direction -eq 'Inbound' })
    if ($created.Count -ne 2 * $slots.Count) { throw 'Incomplete Loopcast development rules' }
} catch {
    Get-NetFirewallRule -PolicyStore PersistentStore -Name "$prefix.$generation.*" -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    throw
}
if ($ours.Count) { $ours | Remove-NetFirewallRule }
if ($obsolete.Count) {
    # Double-check the application association before removing each old rule.
    foreach ($rule in $obsolete) {
        $program = ($rule | Get-NetFirewallApplicationFilter).Program
        if ($program -and $rule.Name.EndsWith("}$program", [StringComparison]::OrdinalIgnoreCase)) {
            $rule | Remove-NetFirewallRule
        }
    }
}
Write-Host "Installed $($created.Count) Loopcast development rules."

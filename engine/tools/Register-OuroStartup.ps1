# Register one native Windows daemon. Task Scheduler starts the executable, not this script.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Account,
    [Parameter(Mandatory)][string]$Executable,
    [Parameter(Mandatory)][string]$Bundle,
    [Parameter(Mandatory)][string]$CredentialFile
)
$ErrorActionPreference = 'Stop'

function LocalItem([string]$Path, [bool]$Directory) {
    # Task Scheduler expands environment variables and $(...) action parameters itself.
    if ($Path -notmatch '^[A-Za-z]:\\' -or $Path -match '%|\$\(' -or
        [IO.DriveInfo]::new([IO.Path]::GetPathRoot($Path)).DriveType -ne 'Fixed') {
        throw 'Use an absolute path on a fixed local drive, without substitutions.'
    }
    $item = Get-Item -LiteralPath $Path
    if ($item.PSIsContainer -ne $Directory) {
        throw "Expected a bundle directory and two files. Check $Path."
    }
    return $item
}

$exe = LocalItem $Executable $false
$root = LocalItem $Bundle $true
$bundlePath = $root.FullName.TrimEnd('\')
$credential = LocalItem $CredentialFile $false
if ($exe.Name -ne 'ouro-v2.exe' -or $root.Name -notmatch '^[\w .-]+\.ouro$' -or
    !(Test-Path -LiteralPath (Join-Path $root.FullName 'agent.json') -PathType Leaf)) {
    throw 'Use ouro-v2.exe and a .ouro directory containing agent.json. Use letters, numbers, spaces, dots, underscores or hyphens in its name.'
}
if (!$credential.Length -or $credential.FullName.StartsWith($bundlePath + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Point -CredentialFile at a nonempty private file outside the bundle.'
}
if ($Account -match '[\\/@*?\[\]]' -or !(Get-LocalUser -Name $Account).Enabled) {
    throw 'Use the name of an existing, enabled local account, without a domain.'
}

$name = "Ouro-v2-$($root.Name)"
if (Get-ScheduledTask -TaskPath '\' | Where-Object TaskName -eq $name) {
    throw "$name already exists. Inspect it with Get-ScheduledTask -TaskName '$name' before replacing it."
}
$principal = New-ScheduledTaskPrincipal -UserId "$env:COMPUTERNAME\$Account" -LogonType S4U -RunLevel Limited
$action = New-ScheduledTaskAction -Execute $exe.FullName -WorkingDirectory $exe.DirectoryName `
    -Argument ('up --foreground --bundle "{0}" --credential-file "{1}"' -f $bundlePath, $credential.FullName)
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable
Register-ScheduledTask -TaskName $name -TaskPath '\' -Principal $principal -Action $action `
    -Trigger (New-ScheduledTaskTrigger -AtStartup) -Settings $settings
Write-Host "Registered $name for boot, not started. To try it now: Start-ScheduledTask -TaskName '$name'"

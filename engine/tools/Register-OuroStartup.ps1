#Requires -RunAsAdministrator
# Register one native Windows daemon. Task Scheduler starts the executable, not this script.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Account,
    # Windows takes a startup task for another account only with its password, which Task Scheduler keeps.
    [Parameter(Mandatory)][securestring]$Password,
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

function Assert-Private([string]$Path) {
    # Everyone, Authenticated Users and Users: a new folder on C: lets them in.
    $anyone = 'S-1-1-0', 'S-1-5-11', 'S-1-5-32-545'
    $rules = (Get-Acl -LiteralPath $Path).GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
    if ($rules | Where-Object { $_.AccessControlType -eq 'Allow' -and $anyone -contains $_.IdentityReference.Value }) {
        throw "Any account on this machine can open $Path. Limit it to $Account, Administrators and SYSTEM first."
    }
}

function Grant-BatchLogon([string]$Sid) {
    $policy = Join-Path ([IO.Path]::GetTempPath()) "ouro-batch-logon-$([guid]::NewGuid())"
    try {
        & secedit /export /areas USER_RIGHTS /cfg "$policy.inf" /quiet
        if ($LASTEXITCODE) { throw 'Could not read who may log on as a batch job.' }
        # Applying the right replaces its whole list, so everyone who has it now stays on it.
        $holders = @(Get-Content -LiteralPath "$policy.inf" | Where-Object { $_ -match '^SeBatchLogonRight\s*=\s*(\S.*)$' } |
            ForEach-Object { $Matches[1].Trim() }) + "*$Sid"
        Set-Content -LiteralPath "$policy.inf" -Encoding Unicode -Value @(
            '[Unicode]', 'Unicode=yes', '[Version]', 'signature="$CHICAGO$"', 'Revision=1',
            '[Privilege Rights]', "SeBatchLogonRight = $($holders -join ',')")
        & secedit /configure /db "$policy.sdb" /cfg "$policy.inf" /areas USER_RIGHTS /quiet
        if ($LASTEXITCODE) { throw "Could not let $Account log on as a batch job." }
    } finally {
        Remove-Item -Path "$policy.*" -Force -ErrorAction SilentlyContinue
    }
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
if ($Account -match '[\\/@*?\[\]]' -or !($user = Get-LocalUser -Name $Account).Enabled) {
    throw 'Use the name of an existing, enabled local account, without a domain.'
}
if ($user.PasswordExpires) {
    throw "The password of $Account expires, and the daemon would stop starting then. Run: Set-LocalUser -Name '$Account' -PasswordNeverExpires `$true"
}
Assert-Private $bundlePath
Assert-Private $credential.FullName

$name = "Ouro-v2-$($root.Name)"
if (Get-ScheduledTask -TaskPath '\' | Where-Object TaskName -eq $name) {
    throw "$name already exists. Inspect it with Get-ScheduledTask -TaskName '$name' before replacing it."
}
# Without this right Windows still takes the task, and then never runs it.
Grant-BatchLogon $user.SID.Value
$action = New-ScheduledTaskAction -Execute $exe.FullName -WorkingDirectory $exe.DirectoryName `
    -Argument ('up --foreground --bundle "{0}" --credential-file "{1}"' -f $bundlePath, $credential.FullName)
# Priority 4 is normal. The default, 7, would run the daemon and all it starts below everything else.
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -Priority 4 `
    -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable
Register-ScheduledTask -TaskName $name -TaskPath '\' -Action $action -Settings $settings `
    -Trigger (New-ScheduledTaskTrigger -AtStartup) -RunLevel Limited -User "$env:COMPUTERNAME\$Account" `
    -Password ([Net.NetworkCredential]::new('', $Password).Password) -ErrorAction Stop
Write-Host "Registered $name for boot, not started, and let $Account log on as a batch job. To try it now: Start-ScheduledTask -TaskName '$name'"

param([string]$BinDir, [string]$Root, [int]$WaitSeconds)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or !$Root -or !$BinDir) {
    throw 'Run windows_startup.py on a disposable GitHub Windows runner.'
}

$register = Join-Path $PSScriptRoot '..\Register-OuroStartup.ps1'
$exe = Join-Path $BinDir 'ouro-v2.exe'
$bundle = Join-Path $Root 'keeper.ouro'
# Use a disposable standard account to check registration, without changing machine policy.
$account = 'OuroKeeper'
$password = ConvertTo-SecureString "Aa1!$([guid]::NewGuid())" -AsPlainText -Force
$accountSid = (New-LocalUser -Name $account -Password $password).SID.Value
function Get-BatchLogon {
    $policy = Join-Path $Root 'rights.inf'
    & secedit /export /areas USER_RIGHTS /cfg $policy /quiet
    if ($LASTEXITCODE) { throw 'Could not read the batch logon right.' }
    $line = Get-Content -LiteralPath $policy | Where-Object { $_ -match '^SeBatchLogonRight\s*=' }
    return @(($line -replace '^.*=\s*', '') -split ',' | Sort-Object)
}
$options = @{
    Account = $account
    Password = $password
    Executable = $exe
    Bundle = "$bundle\"
    CredentialFile = Join-Path $Root 'provider.json'
}
function Assert-Refusal([hashtable]$Override, [string]$Expected) {
    $params = $options.Clone()
    foreach ($key in $Override.Keys) { $params[$key] = $Override[$key] }
    try {
        & $register @params
        throw "Expected registration to fail: $Expected"
    } catch {
        if (!$_.Exception.Message.StartsWith($Expected)) { throw }
        Write-Host "Refused: $($_.Exception.Message)"
    }
}
Assert-Refusal @{ Bundle = 'relative.ouro' } 'Use an absolute path'
Assert-Refusal @{ CredentialFile = Join-Path $bundle 'agent.json' } 'Point -CredentialFile'
Assert-Refusal @{ Account = 'domain\Keeper' } 'Use the name of an existing'
Assert-Refusal @{ Executable = $options.CredentialFile } 'Use ouro-v2.exe'
Assert-Refusal @{ CredentialFile = $bundle } 'Expected a bundle directory'

& $exe up --check --bundle $bundle --credential-file $options.CredentialFile --json | Out-Null
if ($LASTEXITCODE) { throw 'Preflight failed for the synthetic provider file.' }
Assert-Refusal @{} "The password of $account expires"
Set-LocalUser -Name $account -PasswordNeverExpires $true
$runnerSid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
& icacls $Root /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' "*${runnerSid}:(OI)(CI)F" "*${accountSid}:(OI)(CI)M" /Q | Out-Null
if ($LASTEXITCODE) { throw 'Could not give the test account its folder.' }
& icacls "$Root\*" /reset /T /Q | Out-Null
if ($LASTEXITCODE) { throw 'Could not give the test account the files in its folder.' }
$before = Get-BatchLogon
$task = & $register @options
$daemon = $null
$sense = $null
$descriptor = Join-Path $bundle 'state\daemon.json'
function Start-Daemon([int]$Old) {
    Start-ScheduledTask -InputObject $task
    $deadline = [DateTime]::UtcNow.AddSeconds($WaitSeconds)
    while ($true) {
        # A record can be read while the daemon is still writing it.
        $record = try { Get-Content -LiteralPath $descriptor -Raw | ConvertFrom-Json } catch { $null }
        if ($record.pid -and $record.pid -ne $Old) {
            if ($record.addr -notmatch '^127\.0\.0\.1:\d+$') { throw 'Expected loopback control.' }
            $health = Invoke-RestMethod -Uri "http://$($record.addr)/v1/health" -NoProxy `
                -Headers @{ Authorization = "Bearer $($record.token)" } -TimeoutSec $WaitSeconds
            if (!$health.ok -or $health.pid -ne $record.pid -or $health.agent -ne 'keeper') {
                throw 'The loopback health response is not from the scheduled daemon.'
            }
            $status = & $exe status --bundle $bundle --json | ConvertFrom-Json
            if ($LASTEXITCODE) { throw 'Could not check the scheduled daemon.' }
            if ($status.data.daemon_running -and $status.data.ready) {
                Write-Host "Health and status confirmed ready PID $($record.pid)."
                return $record
            }
        }
        if ([DateTime]::UtcNow -ge $deadline) {
            $result = (Get-ScheduledTaskInfo -InputObject $task).LastTaskResult
            throw ('No new daemon record. Task result: 0x{0:X}' -f $result)
        }
        Start-Sleep -Milliseconds 250
    }
}
function Stop-Daemon {
    $daemon.Kill()
    if (!$daemon.WaitForExit($WaitSeconds * 1000)) { throw 'The killed daemon did not exit.' }
    if (!(Test-Path -LiteralPath $descriptor) -or !(Get-ChildItem -LiteralPath (Join-Path $bundle 'state') -Filter 'sense.sock' -Force)) {
        throw 'Expected a killed daemon to leave its record and socket.'
    }
    $deadline = [DateTime]::UtcNow.AddSeconds($WaitSeconds)
    while ((Get-ScheduledTask -TaskName $task.TaskName -TaskPath '\').State -eq 'Running') {
        if ([DateTime]::UtcNow -ge $deadline) { throw 'The task still runs after its daemon died.' }
        Start-Sleep -Milliseconds 250
    }
}
function Assert-CopiedRecordKept([string]$Copy) {
    $refusal = & $exe down --bundle $Copy --json | ConvertFrom-Json
    if (!$LASTEXITCODE -or $refusal.error.code -ne 'sense_socket_unconfirmed' -or
        !(Test-Path -LiteralPath "$Copy\state\daemon.json") -or
        !(Get-ChildItem -LiteralPath (Join-Path $bundle 'state') -Filter 'sense.sock' -Force)) {
        throw 'Expected down to keep the copied record and the original socket.'
    }
}
try {
    if (Compare-Object $before (Get-BatchLogon)) { throw 'Registration changed batch logon rights.' }
    [xml]$xml = Export-ScheduledTask -TaskName $task.TaskName -TaskPath '\'
    $definition = $xml.Task
    $settings = $definition.Settings
    if ($definition.Triggers.FirstChild.LocalName -ne 'BootTrigger' -or $definition.Triggers.BootTrigger.Enabled -eq 'false' -or
        $definition.Triggers.ChildNodes.Count -ne 1 -or $definition.Principals.Principal.LogonType -ne 'Password' -or
        $definition.Principals.Principal.UserId -ne $accountSid -or
        $definition.Principals.Principal.RunLevel -eq 'HighestAvailable' -or
        $settings.ExecutionTimeLimit -ne 'PT0S' -or $settings.MultipleInstancesPolicy -ne 'IgnoreNew' -or
        $settings.DisallowStartIfOnBatteries -ne 'false' -or $settings.StopIfGoingOnBatteries -ne 'false' -or
        $definition.Actions.ChildNodes.Count -ne 1 -or $definition.Actions.Exec.Command -ne $exe -or
        $definition.Actions.Exec.Arguments -match '--trust') {
        throw 'The registered task does not match the limited, noninteractive boot contract.'
    }
    Assert-Refusal @{} "$($task.TaskName) already exists."
    Write-Host 'Registered the boot trigger for the standard account without changing batch logon rights.'

    # The runner already has batch logon. Exercise the registered action in Session 0
    # under that identity rather than granting any right to the new account.
    Disable-ScheduledTask -InputObject $task | Out-Null
    $principal = New-ScheduledTaskPrincipal -UserId "$env:COMPUTERNAME\$env:USERNAME" -LogonType S4U -RunLevel Limited
    $task = Register-ScheduledTask -TaskName 'Ouro-startup-demand' -Principal $principal `
        -Action $task.Actions -Settings $task.Settings -Trigger $task.Triggers

    $desc = Start-Daemon 0
    $process = Get-Process -Id $desc.pid
    $instance = Get-CimInstance Win32_Process -Filter "ProcessId = $($desc.pid)"
    $owner = Invoke-CimMethod -InputObject $instance -MethodName GetOwnerSid
    if ($process.Path -ne $exe -or $process.SessionId -ne 0 -or
        $owner.Sid -ne $runnerSid -or $process.PriorityClass -ne 'Normal' -or
        !$instance.CommandLine.Contains($bundle)) {
        throw 'Expected the runner account and the release executable for this bundle in Session 0, at normal priority.'
    }
    $daemon = $process
    $api = @{ Headers = @{ Authorization = "Bearer $($desc.token)" }; NoProxy = $true; TimeoutSec = $WaitSeconds }
    $url = "http://$($desc.addr)/v1"
    Write-Host "Demand start, runner account, Session 0: healthy daemon PID $($daemon.Id)."
    $turn = Invoke-RestMethod @api -Uri "$url/conversations/cli/messages" -Method Post `
        -ContentType 'application/json' -Body '{"message":"Check unattended startup","trust":"friend"}'
    if ($turn.text -ne 'Boot check received.') { throw 'No reply from the synthetic provider.' }

    $sense = Start-Process -FilePath (Join-Path $BinDir 'sense-ahp.exe') -PassThru -NoNewWindow `
        -ArgumentList ('--sense-socket "{0}\state\sense.sock" --token-file "{0}\state\sense-tokens\ahp.token" --listen 127.0.0.1:0' -f $bundle)
    Write-Host "Synthetic provider replied. Waiting for loopback sense PID $($sense.Id)."
    $deadline = [DateTime]::UtcNow.AddSeconds($WaitSeconds)
    do {
        if ($sense.HasExited -or [DateTime]::UtcNow -ge $deadline) { throw 'sense-ahp did not connect.' }
        Start-Sleep -Milliseconds 250
        $connected = (Invoke-RestMethod @api -Uri "$url/senses").senses | Where-Object { $_.id -eq 'ahp' -and $_.connected }
    } until ($connected)
    Write-Host 'The daemon saw sense-ahp connect.'
    $sense.Kill()
    if (!$sense.WaitForExit($WaitSeconds * 1000)) { throw 'The test sense did not stop.' }

    $copy = Join-Path $Root 'copy\keeper.ouro'
    New-Item -ItemType Directory -Path "$copy\state" -Force | Out-Null
    Copy-Item -LiteralPath "$bundle\agent.json", "$bundle\psyche" -Destination $copy -Recurse
    Copy-Item -LiteralPath $descriptor -Destination "$copy\state"
    Assert-CopiedRecordKept $copy
    if ($daemon.HasExited -or !(Invoke-RestMethod @api -Uri "$url/health").ok) {
        throw 'The copied record stopped the original daemon.'
    }
    Write-Host 'A copied record could not stop the live daemon.'

    # Another process can have both the old PID and control port. Neither belongs to the daemon.
    Stop-Daemon
    $other = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    $other.Start()
    try {
        $left = Get-Content -LiteralPath $descriptor -Raw | ConvertFrom-Json
        $left.pid = $PID
        $left.addr = $other.LocalEndpoint.ToString()
        [IO.File]::WriteAllText($descriptor, ($left | ConvertTo-Json -Depth 10))
        Copy-Item -LiteralPath $descriptor -Destination "$copy\state" -Force
        Assert-CopiedRecordKept $copy
        if ($other.Pending()) { throw 'A refused down contacted the unrelated listener.' }
        Write-Host 'A copied record could not remove another bundle''s socket or contact its old port.'
        $desc = Start-Daemon $PID
        $daemon = Get-Process -Id $desc.pid
        if ($other.Pending()) { throw 'A request went to the unrelated listener.' }
    } finally {
        $other.Stop()
    }
    Write-Host "Started again after a kill, with its old process ID and port in use: PID $($daemon.Id)."

    # Clearing up after a crash must leave the next start free too.
    Stop-Daemon
    & $exe down --bundle $bundle --json | Out-Null
    if ($LASTEXITCODE) { throw 'ouro-v2 down failed after a kill.' }
    $desc = Start-Daemon 0
    $daemon = Get-Process -Id $desc.pid
    Write-Host "Started again after a kill and ouro-v2 down: PID $($daemon.Id)."
} finally {
    try {
        if ($sense -and !$sense.HasExited) {
            $sense.Kill()
            if (!$sense.WaitForExit($WaitSeconds * 1000)) { throw 'cleanup_pending: sense exit unconfirmed.' }
        }
    } finally {
        try {
            if ($daemon -and !$daemon.HasExited) {
                & $exe down --bundle $bundle --json | Out-Null
                if ($LASTEXITCODE -or !$daemon.WaitForExit($WaitSeconds * 1000)) {
                    throw 'cleanup_pending: daemon exit unconfirmed.'
                }
            }
        } finally {
            Disable-ScheduledTask -InputObject $task | Out-Null
            $remaining = Get-CimInstance Win32_Process -Filter "Name = 'ouro-v2.exe'" |
                Where-Object { $_.ExecutablePath -eq $exe -and $_.CommandLine.Contains($bundle) }
            if ($remaining -or (Get-ScheduledTask -TaskName $task.TaskName -TaskPath '\').State -ne 'Disabled') {
                throw "cleanup_pending: check fixture task or PID $($remaining.ProcessId) before disposal."
            }
        }
    }
    Write-Host 'Fixture task disabled; no active instance.'
}

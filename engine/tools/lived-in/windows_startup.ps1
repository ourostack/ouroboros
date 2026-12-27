param([string]$BinDir, [string]$Root, [int]$WaitSeconds)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or !$Root -or !$BinDir) {
    throw 'Run windows_startup.py on a disposable GitHub Windows runner.'
}

$register = Join-Path $PSScriptRoot '..\Register-OuroStartup.ps1'
$exe = Join-Path $BinDir 'ouro-v2.exe'
$bundle = Join-Path $Root 'keeper.ouro'
# The guide's case: a new standard account, with only the access the guide asks for.
$account = 'OuroKeeper'
$password = ConvertTo-SecureString "Aa1!$([guid]::NewGuid())" -AsPlainText -Force
$accountSid = (New-LocalUser -Name $account -Password $password).SID.Value
Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $account
& icacls $BinDir /grant "*${accountSid}:(OI)(CI)RX" /T /Q | Out-Null
if ($LASTEXITCODE) { throw 'Could not give the test account the release binaries.' }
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
& icacls $Root /grant '*S-1-5-32-545:(OI)(CI)RX' /T /Q | Out-Null
Assert-Refusal @{} 'Any account on this machine can open'
# As the guide has it.
& icacls $Root /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' "*${accountSid}:(OI)(CI)M" /remove:g '*S-1-5-32-545' /Q | Out-Null
if ($LASTEXITCODE) { throw 'Could not give the test account its folder.' }
& icacls "$Root\*" /reset /T /Q | Out-Null
if ($LASTEXITCODE) { throw 'Could not give the test account the files in its folder.' }
$before = Get-BatchLogon
$task = & $register @options
$added = Compare-Object $before (Get-BatchLogon)
if (@($added).Count -ne 1 -or $added.SideIndicator -ne '=>' -or $added.InputObject -notin "*$accountSid", $account) {
    throw "Expected only the test account to gain batch logon. Changed: $($added | Out-String)"
}
$daemon = $null
$sense = $null
$descriptor = Join-Path $bundle 'state\daemon.json'
function Start-Daemon([int]$Old) {
    Start-ScheduledTask -InputObject $task
    $deadline = [DateTime]::UtcNow.AddSeconds($WaitSeconds)
    while ($true) {
        # A record can be read while the daemon is still writing it.
        $record = try { Get-Content -LiteralPath $descriptor -Raw | ConvertFrom-Json } catch { $null }
        if ($record.pid -and $record.pid -ne $Old) { return $record }
        if ([DateTime]::UtcNow -ge $deadline) {
            $result = (Get-ScheduledTaskInfo -InputObject $task).LastTaskResult
            # A task keeps no output, so the same command says here why it stopped.
            $said = Join-Path $Root 'said.txt'
            $again = Start-Process -FilePath $exe -ArgumentList $task.Actions[0].Arguments -PassThru -NoNewWindow `
                -RedirectStandardError $said -RedirectStandardOutput "$said.out"
            if (!$again.WaitForExit(30000)) { $again.Kill(); $again.WaitForExit() }
            Get-Content -LiteralPath $said, "$said.out" | Write-Host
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
try {
    [xml]$xml = Export-ScheduledTask -TaskName $task.TaskName -TaskPath '\'
    $definition = $xml.Task
    $settings = $definition.Settings
    if ($definition.Triggers.FirstChild.LocalName -ne 'BootTrigger' -or $definition.Triggers.BootTrigger.Enabled -eq 'false' -or
        $definition.Triggers.ChildNodes.Count -ne 1 -or $definition.Principals.Principal.LogonType -ne 'Password' -or
        $definition.Principals.Principal.RunLevel -eq 'HighestAvailable' -or
        $settings.ExecutionTimeLimit -ne 'PT0S' -or $settings.MultipleInstancesPolicy -ne 'IgnoreNew' -or
        $settings.DisallowStartIfOnBatteries -ne 'false' -or $settings.StopIfGoingOnBatteries -ne 'false' -or
        $definition.Actions.ChildNodes.Count -ne 1 -or $definition.Actions.Exec.Command -ne $exe -or
        $definition.Actions.Exec.Arguments -match '--trust') {
        throw 'The registered task does not match the limited, noninteractive boot contract.'
    }
    Assert-Refusal @{} "$($task.TaskName) already exists."

    $desc = Start-Daemon 0
    $process = Get-Process -Id $desc.pid
    $instance = Get-CimInstance Win32_Process -Filter "ProcessId = $($desc.pid)"
    $owner = Invoke-CimMethod -InputObject $instance -MethodName GetOwnerSid
    if ($process.Path -ne $exe -or $process.SessionId -ne 0 -or
        $owner.Sid -ne $accountSid -or $process.PriorityClass -ne 'Normal' -or
        !$instance.CommandLine.Contains($bundle) -or $desc.addr -notmatch '^127\.0\.0\.1:\d+$') {
        throw 'Expected the test account and the release executable for this bundle in Session 0, at normal priority.'
    }
    $daemon = $process
    $api = @{ Headers = @{ Authorization = "Bearer $($desc.token)" }; TimeoutSec = $WaitSeconds }
    $url = "http://$($desc.addr)/v1"
    $health = Invoke-RestMethod @api -Uri "$url/health"
    if (!$health.ok -or $health.pid -ne $daemon.Id -or $health.agent -ne 'keeper') {
        throw 'The loopback health response is not from the scheduled daemon.'
    }
    Write-Host "Boot trigger, standard account, Session 0: healthy daemon PID $($daemon.Id)."
    $status = & $exe status --bundle $bundle --json | ConvertFrom-Json
    if ($LASTEXITCODE -or !$status.data.daemon_running -or !$status.data.ready) {
        throw 'ouro-v2 status did not see a ready daemon.'
    }
    Write-Host 'ouro-v2 status confirmed data.daemon_running and data.ready.'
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

    # A power loss leaves the daemon's record and socket, and after the next boot another process often has its ID.
    Stop-Daemon
    $other = Start-Process -FilePath 'ping.exe' -ArgumentList '-n 3600 127.0.0.1' -PassThru -WindowStyle Hidden
    try {
        $left = Get-Content -LiteralPath $descriptor -Raw | ConvertFrom-Json
        $left.pid = $other.Id
        # From before this boot: the daemon's account can't see when another account's process started.
        $boot = [DateTimeOffset](Get-CimInstance Win32_OperatingSystem).LastBootUpTime
        $left.started_at_ms = $boot.AddHours(-1).ToUnixTimeMilliseconds()
        [IO.File]::WriteAllText($descriptor, ($left | ConvertTo-Json))
        $desc = Start-Daemon $other.Id
        $daemon = Get-Process -Id $desc.pid
    } finally {
        $other.Kill()
    }
    Write-Host "Started again after a kill, with its old process ID in use: PID $($daemon.Id)."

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

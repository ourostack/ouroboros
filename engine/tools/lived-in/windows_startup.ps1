param([string]$BinDir, [string]$Root, [int]$WaitSeconds)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or !$Root -or !$BinDir) {
    throw 'Run windows_startup.py on a disposable GitHub Windows runner.'
}

$register = Join-Path $PSScriptRoot '..\Register-OuroStartup.ps1'
$exe = Join-Path $BinDir 'ouro-v2.exe'
$bundle = Join-Path $Root 'keeper.ouro'
$options = @{
    Account = $env:USERNAME
    Executable = $exe
    Bundle = $bundle
    CredentialFile = Join-Path $Root 'provider.json'
}
try {
    & $register @options -ErrorAction Stop -Bundle 'relative.ouro'
    throw 'A relative path was accepted.'
} catch {
    if (!$_.Exception.Message.StartsWith('Use an absolute path')) { throw }
}
$task = & $register @options
$daemon = $null
$sense = $null
try {
    [xml]$xml = Export-ScheduledTask -TaskName $task.TaskName -TaskPath '\'
    $definition = $xml.Task
    $settings = $definition.Settings
    if ($definition.Triggers.FirstChild.LocalName -ne 'BootTrigger' -or $definition.Triggers.BootTrigger.Enabled -eq 'false' -or
        $definition.Triggers.ChildNodes.Count -ne 1 -or $definition.Principals.Principal.LogonType -ne 'S4U' -or
        $definition.Principals.Principal.RunLevel -eq 'HighestAvailable' -or
        $settings.ExecutionTimeLimit -ne 'PT0S' -or $settings.MultipleInstancesPolicy -ne 'IgnoreNew' -or
        $settings.DisallowStartIfOnBatteries -ne 'false' -or $settings.StopIfGoingOnBatteries -ne 'false' -or
        $definition.Actions.ChildNodes.Count -ne 1 -or $definition.Actions.Exec.Command -ne $exe -or
        $definition.Actions.Exec.Arguments -match '--trust') {
        throw 'The registered task does not match the limited, noninteractive boot contract.'
    }
    try {
        & $register @options
        throw 'Duplicate registration succeeded.'
    } catch {
        if (!$_.Exception.Message.StartsWith("$($task.TaskName) already exists.")) { throw }
    }

    Start-ScheduledTask -InputObject $task
    $descriptor = Join-Path $bundle 'state\daemon.json'
    $deadline = [DateTime]::UtcNow.AddSeconds($WaitSeconds)
    while (!(Test-Path -LiteralPath $descriptor)) {
        if ([DateTime]::UtcNow -ge $deadline) {
            throw ('No daemon descriptor. Task result: 0x{0:X}' -f (Get-ScheduledTaskInfo -InputObject $task).LastTaskResult)
        }
        Start-Sleep -Milliseconds 250
    }
    $desc = Get-Content -LiteralPath $descriptor -Raw | ConvertFrom-Json
    $process = Get-Process -Id $desc.pid
    $instance = Get-CimInstance Win32_Process -Filter "ProcessId = $($desc.pid)"
    $owner = Invoke-CimMethod -InputObject $instance -MethodName GetOwnerSid
    if ($process.Path -ne $exe -or $process.SessionId -ne 0 -or
        $owner.Sid -ne [Security.Principal.WindowsIdentity]::GetCurrent().User.Value -or
        !$instance.CommandLine.Contains($bundle) -or $desc.addr -notmatch '^127\.0\.0\.1:\d+$') {
        throw 'Expected the runner account and the release executable for this bundle in Session 0.'
    }
    $daemon = $process
    $api = @{ Headers = @{ Authorization = "Bearer $($desc.token)" }; NoProxy = $true; TimeoutSec = $WaitSeconds }
    $url = "http://$($desc.addr)/v1"
    $health = Invoke-RestMethod @api -Uri "$url/health"
    if (!$health.ok -or $health.pid -ne $daemon.Id -or $health.agent -ne 'keeper') {
        throw 'The loopback health response is not from the scheduled daemon.'
    }
    Write-Host "Boot trigger, limited S4U, Session 0: healthy daemon PID $($daemon.Id)."
    $status = & $exe status --bundle $bundle --json | ConvertFrom-Json
    if ($LASTEXITCODE -or !$status.data.daemon_running -or !$status.data.ready) {
        throw 'ouro-v2 status did not see a ready daemon.'
    }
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

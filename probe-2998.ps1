$pw = "Aa1!$([guid]::NewGuid())"
$sec = ConvertTo-SecureString $pw -AsPlainText -Force
foreach ($n in 'Right','NoRight','AdmSelf') { New-LocalUser -Name $n -Password $sec -PasswordNeverExpires | Out-Null; Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $n }
Add-LocalGroupMember -SID 'S-1-5-32-544' -Member AdmSelf
$d = 'C:\probe'; New-Item -ItemType Directory $d | Out-Null
icacls $d /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
secedit /export /areas USER_RIGHTS /cfg "$d\r.inf" /quiet
$line = (Get-Content "$d\r.inf" | ? { $_ -match '^SeBatchLogonRight' }) -replace '^.*=\s*',''
Set-Content "$d\g.inf" -Encoding Unicode -Value '[Unicode]','Unicode=yes','[Version]','signature="$CHICAGO$"','Revision=1','[Privilege Rights]',"SeBatchLogonRight = $line,*$((Get-LocalUser Right).SID.Value)"
secedit /configure /db "$d\g.sdb" /cfg "$d\g.inf" /areas USER_RIGHTS /quiet; Write-Host "configure exit $LASTEXITCODE"
Set-Content "$d\run.ps1" '$t=$args[0]; "$(whoami) session $((Get-Process -Id $PID).SessionId) priority $((Get-Process -Id $PID).PriorityClass) $((whoami /groups | Select-String "Mandatory Label") -replace "\s+"," ")" | Set-Content "C:\probe\$t.ran.txt"; Start-Sleep 20'
function Act($t) { New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NoProfile -ExecutionPolicy Bypass -File C:\probe\run.ps1 $t" }
function Wait-Run($t) {
  Start-ScheduledTask -TaskName $t
  foreach ($i in 1..60) { if (Test-Path "$d\$t.ran.txt") { break }; Start-Sleep 1 }
  Write-Host ("[$t] after ${i}s result 0x{0:X} state $((Get-ScheduledTask $t).State): {1}" -f (Get-ScheduledTaskInfo $t).LastTaskResult, (Get-Content "$d\$t.ran.txt" -ErrorAction SilentlyContinue)) }
$boot = New-ScheduledTaskTrigger -AtStartup
$set = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -Priority 4 -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable
foreach ($u in 'Right','NoRight') {
  try { Register-ScheduledTask -TaskName "pw-$u" -Action (Act "pw-$u") -Trigger $boot -Settings $set -User "$env:COMPUTERNAME\$u" -Password $pw -RunLevel Limited -ErrorAction Stop | Out-Null; Write-Host "pw-$u logon type $((Get-ScheduledTask "pw-$u").Principal.LogonType)"; Wait-Run "pw-$u" } catch { Write-Host "pw-${u}: $($_.FullyQualifiedErrorId)" } }
Write-Host '--- S4U by the admin, now that Right has logged on once'
try { Register-ScheduledTask -TaskName 's4u-Right' -Action (Act 's4u-Right') -Trigger $boot -Settings $set -Principal (New-ScheduledTaskPrincipal -UserId "$env:COMPUTERNAME\Right" -LogonType S4U -RunLevel Limited) -ErrorAction Stop | Out-Null; Wait-Run 's4u-Right' } catch { Write-Host "s4u-Right: $($_.FullyQualifiedErrorId)" }
Write-Host '--- S4U for itself'
Set-Content "$d\self.ps1" 'param($t) try { Register-ScheduledTask -TaskName $t -Action (New-ScheduledTaskAction -Execute powershell.exe -Argument "-NoProfile -ExecutionPolicy Bypass -File C:\probe\run.ps1 $t") -Trigger (New-ScheduledTaskTrigger -AtStartup) -Principal (New-ScheduledTaskPrincipal -UserId "$env:COMPUTERNAME\$env:USERNAME" -LogonType S4U -RunLevel Limited) -ErrorAction Stop | Out-Null; "ok" | Set-Content "C:\probe\$t.reg.txt" } catch { $_.FullyQualifiedErrorId | Set-Content "C:\probe\$t.reg.txt" }'
foreach ($c in @('Right','Limited'),@('AdmSelf','Highest')) { $u,$lvl=$c; $t="self-$u"
  Register-ScheduledTask -TaskName "do-$u" -Action (New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NoProfile -ExecutionPolicy Bypass -File C:\probe\self.ps1 $t") -User "$env:COMPUTERNAME\$u" -Password $pw -RunLevel $lvl | Out-Null
  Start-ScheduledTask "do-$u"; foreach ($i in 1..60) { if (Test-Path "$d\$t.reg.txt") { break }; Start-Sleep 1 }
  Write-Host "[$t] $(Get-Content "$d\$t.reg.txt" -ErrorAction SilentlyContinue)"; if (Get-ScheduledTask $t -ErrorAction SilentlyContinue) { Wait-Run $t } }
Write-Host '--- wrong password'
try { Register-ScheduledTask -TaskName 'pw-wrong' -Action (Act x) -Trigger $boot -User "$env:COMPUTERNAME\Right" -Password 'nope' -ErrorAction Stop | Out-Null; 'accepted' } catch { Write-Host "$($_.FullyQualifiedErrorId) | $($_.Exception.Message)" }
exit 0

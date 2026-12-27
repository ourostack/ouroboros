$pw = "Aa1!$([guid]::NewGuid())"
$sec = ConvertTo-SecureString $pw -AsPlainText -Force
foreach ($n in 'StdNo','StdYes','StdPw','AdmNew','StdSelf') { New-LocalUser -Name $n -Password $sec | Out-Null; Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $n }
Add-LocalGroupMember -SID 'S-1-5-32-544' -Member AdmNew
$d = 'C:\probe'; New-Item -ItemType Directory $d | Out-Null
icacls $d /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
function Rights($t) { secedit /export /areas USER_RIGHTS /cfg "$d\r.inf" /quiet; Write-Host "$t $(Select-String -Path "$d\r.inf" -Pattern '^Se(Batch|DenyBatch)LogonRight' | % Line)" }
function Grant([string[]]$names) {
  $line = (Get-Content "$d\r.inf" | ? { $_ -match '^SeBatchLogonRight' }) -replace '^.*=\s*',''
  $all = @($line) + ($names | % { '*' + (Get-LocalUser $_).SID.Value })
  Set-Content "$d\g.inf" -Encoding Unicode -Value '[Unicode]','Unicode=yes','[Version]','signature="$CHICAGO$"','Revision=1','[Privilege Rights]',"SeBatchLogonRight = $($all -join ',')"
  secedit /configure /db "$d\g.sdb" /cfg "$d\g.inf" /areas USER_RIGHTS /quiet; Write-Host "configure exit $LASTEXITCODE" }
Rights 'before:'; Grant @('StdYes','StdSelf'); Rights 'after:'
foreach ($n in 'StdNo','StdYes','StdPw','AdmNew','StdSelf') { Write-Host "$n = $((Get-LocalUser $n).SID.Value)" }
$body = @'
param($User,$Tag,$Logon,$Pw)
$o = "C:\probe\$Tag.txt"
$a = New-ScheduledTaskAction -Execute 'C:\Windows\System32\cmd.exe' -Argument "/c whoami /all > C:\probe\$Tag.ran.txt"
$t = New-ScheduledTaskTrigger -AtStartup
try {
  if ($Logon -eq 'Password') { Register-ScheduledTask -TaskName $Tag -Action $a -Trigger $t -User "$env:COMPUTERNAME\$User" -Password $Pw -ErrorAction Stop | Out-Null }
  else { Register-ScheduledTask -TaskName $Tag -Action $a -Trigger $t -Principal (New-ScheduledTaskPrincipal -UserId "$env:COMPUTERNAME\$User" -LogonType S4U -RunLevel Limited) -ErrorAction Stop | Out-Null }
  "REGISTERED by $(whoami)" | Set-Content $o
} catch { "REFUSED by $(whoami): $($_.FullyQualifiedErrorId) $($_.Exception.Message)" | Set-Content $o }
'@
Set-Content "$d\reg.ps1" $body
function Show($tag) {
  Write-Host "[$tag] $(Get-Content "$d\$tag.txt" -ErrorAction SilentlyContinue)"
  if (Get-ScheduledTask -TaskName $tag -ErrorAction SilentlyContinue) {
    Start-ScheduledTask -TaskName $tag; Start-Sleep 6
    Write-Host ("    result 0x{0:X}, ran: {1}" -f (Get-ScheduledTaskInfo -TaskName $tag).LastTaskResult, (Test-Path "$d\$tag.ran.txt")) } }
foreach ($c in @('StdNo','S4U'),@('StdYes','S4U'),@('AdmNew','S4U'),@('StdNo','Password'),@('StdPw','Password')) { $tag="admin-$($c[0])-$($c[1])"; & "$d\reg.ps1" $c[0] $tag $c[1] $pw; Show $tag }
# The same registrations by SYSTEM.
foreach ($u in 'StdNo','StdYes') {
  $tag = "system-$u-S4U"
  Register-ScheduledTask -TaskName "sys-$u" -User 'NT AUTHORITY\SYSTEM' -RunLevel Highest -Action (New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NoProfile -ExecutionPolicy Bypass -File C:\probe\reg.ps1 $u $tag S4U") | Out-Null
  Start-ScheduledTask "sys-$u"; Start-Sleep 20; Show $tag }
# schtasks' own no-password form.
schtasks /create /tn schtasks-np /tr "cmd.exe /c whoami > C:\probe\schtasks-np.ran.txt" /sc onstart /ru "$env:COMPUTERNAME\StdYes" /np 2>&1 | Write-Host
# A task that first takes a password, then moves to S4U.
try { Set-ScheduledTask -TaskName 'admin-StdPw-Password' -Principal (New-ScheduledTaskPrincipal -UserId "$env:COMPUTERNAME\StdPw" -LogonType S4U -RunLevel Limited) -ErrorAction Stop | Out-Null; Write-Host 'password to S4U: accepted' } catch { Write-Host "password to S4U: $($_.FullyQualifiedErrorId)" }
Rights 'end:'
exit 0

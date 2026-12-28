$ErrorActionPreference = 'Stop'
$P = "$env:GITHUB_WORKSPACE\proof"; $Out = "$env:GITHUB_WORKSPACE\shots"; New-Item -ItemType Directory -Force $Out | Out-Null
function Run { & $args[0] @($args[1..($args.Count-1)]); if ($LASTEXITCODE) { throw "$args failed: $LASTEXITCODE" } }
Run python "$P\seed.py" seed
Run "$env:GITHUB_WORKSPACE\engine\target\debug\ouro-v2.exe" migrate-arc --bundle "$env:USERPROFILE\AgentBundles\companion.ouro" --export --json
Run python "$P\seed.py" summary
Run "$env:GITHUB_WORKSPACE\engine\target\debug\ouro-v2.exe" up --bundle "$env:USERPROFILE\AgentBundles\companion.ouro" --synthetic --json
Run python "$P\seed.py" check
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing
Add-Type 'using System; using System.Runtime.InteropServices; public static class W { [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h); [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n); }'
function Shot($name) {
  $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
  $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
  $g = [System.Drawing.Graphics]::FromImage($bmp); $g.CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
  $bmp.Save("$Out\$name.png"); $g.Dispose(); $bmp.Dispose()
}
$app = Start-Process "$env:GITHUB_WORKSPACE\app\OuroCompanion.WinUI.exe" -PassThru
Start-Sleep 25; $app.Refresh(); if ($app.HasExited) { throw "app exited $($app.ExitCode)" }
[W]::ShowWindow($app.MainWindowHandle, 3) | Out-Null; [W]::SetForegroundWindow($app.MainWindowHandle) | Out-Null; Start-Sleep 2
Shot 'win-0-launch'
$win = [System.Windows.Automation.AutomationElement]::FromHandle($app.MainWindowHandle)
function All { $win.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) }
function Dump($name) { $t = All | Where-Object { $_.Current.Name -and -not $_.Current.IsOffscreen } | ForEach-Object { "$($_.Current.ControlType.ProgrammaticName) $($_.Current.Name)" }; $t | Tee-Object "$Out\$name.txt" | Out-Host; $t -join "`n" }
function Press($label) {
  foreach ($e in (All | Where-Object { $_.Current.Name -like "$label*" })) {
    foreach ($pat in [System.Windows.Automation.SelectionItemPattern]::Pattern, [System.Windows.Automation.InvokePattern]::Pattern, [System.Windows.Automation.TogglePattern]::Pattern) {
      $o = $null
      if ($e.TryGetCurrentPattern($pat, [ref]$o)) {
        if ($o -is [System.Windows.Automation.SelectionItemPattern]) { $o.Select() } elseif ($o -is [System.Windows.Automation.InvokePattern]) { $o.Invoke() } else { $o.Toggle() }
        Start-Sleep 3; return
      }
    }
  }
  Dump 'win-stuck' | Out-Null; Shot 'win-stuck'; throw "no $label to press"
}
Press 'Continuity'; Press 'Cares & episodes'
Shot 'win-1-page'; $t = Dump 'win-1-page'
if ($t -notmatch 'harbour' -or $t -match 'own_beat_every|OLD CARE') { throw 'wrong page' }
foreach ($s in 'empty', 'unreadable') {
  Run python "$P\seed.py" $s; Run python "$P\seed.py" check
  [W]::SetForegroundWindow($app.MainWindowHandle) | Out-Null; [System.Windows.Forms.SendKeys]::SendWait('{F5}'); Start-Sleep 5
  Shot "win-2-$s"; $t = Dump "win-2-$s"
  $want = if ($s -eq 'empty') { 'written anything here yet' } else { 'read this page' }
  if ($t -notmatch $want) { throw "no note for $s" }
}

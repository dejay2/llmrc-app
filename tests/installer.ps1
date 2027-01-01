# Installs llmrc as a person would, uses it, updates it and removes it, for the
# real user of a throwaway computer. Never run this on your own.
#   pwsh tests/installer.ps1 <llmrc-setup.exe> <folder for pictures>
param([Parameter(Mandatory)] $Setup, [Parameter(Mandatory)] $Pictures)
$ErrorActionPreference = 'Stop'
$app = "$env:LOCALAPPDATA\Programs\llmrc"
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$menu = "$env:APPDATA\Microsoft\Windows\Start Menu\Programs\llmrc.lnk"
New-Item -ItemType Directory -Force $Pictures | Out-Null

function Check($what, [scriptblock] $is) {
  $end = (Get-Date).AddSeconds(25)
  while (-not (& $is)) {
    if ((Get-Date) -gt $end) { throw "not so: $what" }
    Start-Sleep -Milliseconds 300
  }
  Write-Host "ok: $what"
}
function Running($with) {
  @(Get-CimInstance Win32_Process -Filter "Name='llmrc.exe'" | Where-Object { $_.ExecutablePath -eq "$app\llmrc.exe" -and $_.CommandLine -like "*$with*" })
}
function Install($tasks = 'desktop,path') {
  $p = Start-Process $Setup -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/TASKS=`"$tasks`"", "/LOG=$Pictures\install.log" -PassThru
  if (-not $p.WaitForExit(90000)) { throw 'the installer hangs' }
  if ($p.ExitCode) { Get-Content "$Pictures\install.log" -Tail 40; throw "the installer failed: $($p.ExitCode)" }
}
function Picture($name) {
  Add-Type -AssemblyName System.Windows.Forms, System.Drawing
  $b = [Windows.Forms.Screen]::PrimaryScreen.Bounds
  $p = [Drawing.Bitmap]::new($b.Width, $b.Height)
  [Drawing.Graphics]::FromImage($p).CopyFromScreen(0, 0, 0, 0, $b.Size)
  $p.Save("$Pictures\$name.png")
}
# What the page in the window does when a button is clicked.
function Click($ask) {
  $start = [Diagnostics.ProcessStartInfo]::new("$app\llmrc.exe", 'window --no-open')
  $start.RedirectStandardOutput = $true
  $w = [Diagnostics.Process]::Start($start)
  $at, $token = ($w.StandardOutput.ReadLine() -replace '^llmrc window: http://') -split '/#'
  $ws = [Net.WebSockets.ClientWebSocket]::new()
  $ws.Options.SetRequestHeader('Origin', "http://$at")
  $limit = [Threading.CancellationTokenSource]::new(40000).Token
  $ws.ConnectAsync("ws://$at/ws", $limit).Wait()
  foreach ($text in $token, $ask) {
    $ws.SendAsync([ArraySegment[byte]]::new([Text.Encoding]::UTF8.GetBytes($text)), 'Text', $true, $limit).Wait()
  }
  $buf = [byte[]]::new(65536)
  do {
    $n = $ws.ReceiveAsync([ArraySegment[byte]]::new($buf), $limit).Result.Count
    $said = [Text.Encoding]::UTF8.GetString($buf, 0, $n) | ConvertFrom-Json
  } until ($said.id -eq 1)
  $ws.Dispose()
  if ($said.error) { throw "$($said.error.code): $($said.error.msg)" }
  $said.ok
}

$before = (Get-Item HKCU:\Environment).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
Install
Check 'the programs are there' { (Test-Path "$app\llmrc.exe") -and (Test-Path "$app\llmrc-window.exe") }
Check 'it is in the Start menu' { Test-Path $menu }
Check 'terminals find it' { (Get-ItemProperty HKCU:\Environment).Path -like "*$app*" }
Check 'nothing is shared yet' { -not (Running 'host') -and -not (Get-ItemProperty $run).llmrc }

Start-Process $menu
Check 'the window opens' { (Running 'window --alone') -and (Get-CimInstance Win32_Process -Filter "Name='msedge.exe'" | Where-Object CommandLine -like '*--app=http://127.0.0.1*') }
Start-Sleep 6 # for the page to draw
Picture 'window'

Click '{"id":1,"do":"share"}' | Out-Null
Check 'it is shared, and will be at the next login' { (Running 'host --service') -and (Get-ItemProperty $run).llmrc }
$code = (Click '{"id":1,"do":"code"}').code
if ($code -notlike 'llmrc-*') { throw "no code: $code" }
Start-Sleep 4
Picture 'shared'

$old = (Running 'host --service').ProcessId
Install
Check 'the update shares it again' { (Running 'host --service') -and (Running 'host --service').ProcessId -ne $old }
Check 'the update closed the old window' { -not (Running 'window --alone') }

Click '{"id":1,"do":"stop_sharing"}' | Out-Null
Check 'sharing stops' { -not (Running 'host') -and -not (Get-ItemProperty $run).llmrc }
Install ''
Check 'without that task, terminals no longer find it' { (Get-ItemProperty HKCU:\Environment).Path -notlike "*$app*" }
Check 'the update does not share what was not shared' { -not (Running 'host') }

# One that runs but cannot close llmrc stops the update; one that cannot even be
# started must not, or nobody could repair it.
Copy-Item "$env:SystemRoot\System32\where.exe" "$app\llmrc.exe" -Force
$refused = $false
try { Install } catch { $refused = $true }
if (-not $refused) { throw 'the update went on although llmrc did not close' }
Write-Host 'ok: the update waits for llmrc to close'
[IO.File]::WriteAllBytes("$app\llmrc.exe", [byte[]]@())
Install
Check 'a damaged program is repaired' { (& "$app\llmrc.exe" --version) -like 'llmrc *' }
# Somebody else adds a folder behind ours, which must survive.
$path = (Get-Item HKCU:\Environment).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
Set-ItemProperty HKCU:\Environment Path "$path;C:\after" -Type ExpandString
Click '{"id":1,"do":"share"}' | Out-Null
Check 'it is shared again' { Running 'host --service' }
$p = Start-Process "$app\unins000.exe" -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -PassThru
if (-not $p.WaitForExit(90000)) { throw 'removing hangs' }
Check 'nothing runs any more' { -not (Running '') }
Check 'the programs are gone' { -not (Test-Path $app) }
Check 'nothing starts at login' { -not (Get-ItemProperty $run).llmrc }
Check 'it is not in the Start menu' { -not (Test-Path $menu) }
$after = (Get-Item HKCU:\Environment).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
$want = @($before.TrimEnd(';'), 'C:\after' | Where-Object { $_ }) -join ';'
if ($after -ne $want) { throw "Path should be '$want' and is '$after'" }
Check 'its keys are kept' { Test-Path "$env:LOCALAPPDATA\llmrc\host.key" }
Write-Host 'ok: everything'

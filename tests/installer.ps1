# Installs llmrc as a person would, uses it, updates it and removes it, for the
# real user of a throwaway computer. Never run this on your own.
#   pwsh tests/installer.ps1 <llmrc-setup.exe> <folder for pictures> <folder>
# That last folder has, from .github/workflows/ci.yml, llmrc.exe of the same version,
# newer.exe, a sealed installer of version 99.0.0, and broken.exe, a sealed program
# that fails.
param([Parameter(Mandatory)] $Setup, [Parameter(Mandatory)] $Pictures, [Parameter(Mandatory)] $Updates)
$ErrorActionPreference = 'Stop'
$app = "$env:LOCALAPPDATA\Programs\llmrc"
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$menu = "$env:APPDATA\Microsoft\Windows\Start Menu\Programs\llmrc.lnk"
New-Item -ItemType Directory -Force $Pictures | Out-Null

function Check($what, [scriptblock] $is, $seconds = 25) {
  $end = (Get-Date).AddSeconds($seconds)
  while (-not (& $is)) {
    if ((Get-Date) -gt $end) { throw "not so: $what" }
    Start-Sleep -Milliseconds 300
  }
  Write-Host "ok: $what"
}
function Running($with) {
  @(Get-CimInstance Win32_Process -Filter "Name='llmrc.exe'" | Where-Object { $_.ExecutablePath -eq "$app\llmrc.exe" -and $_.CommandLine -like "*$with*" })
}
# The pages in windows of our own, rather than in a browser.
function Shown { @(Get-CimInstance Win32_Process -Filter "Name='msedgewebview2.exe'" | Where-Object { $_.CommandLine -like '*--webview-exe-name=llmrc-window.exe*' -and $_.CommandLine -like '*--type=renderer*' }) }
function Install($tasks = 'desktop,path,skill') {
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
function Open-Page {
  $start = [Diagnostics.ProcessStartInfo]::new("$app\llmrc.exe", 'window --no-open')
  $start.RedirectStandardOutput = $true
  $w = [Diagnostics.Process]::Start($start)
  $at, $token = ($w.StandardOutput.ReadLine() -replace '^llmrc window: http://') -split '/#'
  $ws = [Net.WebSockets.ClientWebSocket]::new()
  $ws.Options.SetRequestHeader('Origin', "http://$at")
  $page = @{ ws = $ws; limit = [Threading.CancellationTokenSource]::new(180000).Token }
  $ws.ConnectAsync("ws://$at/ws", $page.limit).Wait()
  Send $page $token
  $page
}
function Send($page, $text) {
  $page.ws.SendAsync([ArraySegment[byte]]::new([Text.Encoding]::UTF8.GetBytes($text)), 'Text', $true, $page.limit).Wait()
}
# The next thing the page hears, or nothing if llmrc has ended.
function Hear($page) {
  $buf = [byte[]]::new(65536)
  $all = [IO.MemoryStream]::new()
  try {
    do {
      # Not `.Result`: PowerShell hides an error from a property, and this never ends.
      $r = $page.ws.ReceiveAsync([ArraySegment[byte]]::new($buf), $page.limit).GetAwaiter().GetResult()
      $all.Write($buf, 0, $r.Count)
    } until ($r.EndOfMessage)
  } catch {
    if ($page.limit.IsCancellationRequested) { throw 'the page waits for ever' }
    return
  }
  if ($r.MessageType -ne 'Close') { [Text.Encoding]::UTF8.GetString($all.ToArray()) | ConvertFrom-Json }
}
function Click($ask) {
  $page = Open-Page
  Send $page $ask
  do {
    $said = Hear $page
    if (-not $said) { throw 'llmrc ended instead of answering' }
  } until ($said.id -eq 1)
  $page.ws.Dispose()
  if ($said.error) { throw "$($said.error.code): $($said.error.msg)" }
  $said.ok
}
# Waits for the Update button and presses it. Gives what went wrong, or nothing
# once llmrc has ended to be replaced. $shown is what the page then knows.
function Press-Update($version) {
  $page = Open-Page
  do {
    $said = Hear $page
    if (-not $said) { throw 'llmrc ended before anything was pressed' }
    if ($said.update) { $script:shown = $said.update }
  } until ($said.update.newer -eq $version -and -not $said.update.doing)
  Send $page "{""id"":1,""do"":""update"",""version"":""$version""}"
  Write-Host "pressed: Update to $version"
  do {
    $said = Hear $page
    if ($said.update) { $script:shown = $said.update }
  } while ($said -and $said.id -ne 1)
  # That answer may come before the last news.
  if ($said) { while ($shown.doing) { $script:shown = ($update = (Hear $page).update) ? $update : $shown } }
  $page.ws.Dispose()
  if ($said -and -not $said.error) { throw 'the update ended, and llmrc is still there' }
  if ($said) { "$($said.error.code): $($said.error.msg)" }
}
# What starts at login, if llmrc does. Windows makes that list for the first entry.
function AtLogin { (Get-ItemProperty $run -ErrorAction Ignore).llmrc }
# The copy of llmrc that runs the installer. Others have an updater.exe too.
function Updater { Get-Process updater -ErrorAction Ignore | Where-Object Path -eq "$mine\updates\updater.exe" }
# Lets the update end before it asks llmrc for its version: Windows cannot replace
# a program that runs, so asking all the time can stop the installer.
function Updated($what) {
  Check "$what has begun" { (Updater) -or (Version) -eq '99.0.0' } 30
  Updater | Wait-Process -Timeout 120
  if ((Version) -ne '99.0.0') { throw "not so: $what. $(Get-Content "$mine\update.json" -Raw)" }
  Write-Host "ok: $what has worked"
}
function Version { try { (& "$app\llmrc.exe" --version) -replace '^llmrc ' } catch { } }
function Programs { (Get-FileHash "$app\llmrc.exe", "$app\llmrc-window.exe").Hash -join ' ' }

$skill = "$env:USERPROFILE\.claude\skills\llmrc\SKILL.md"
$before = (Get-Item HKCU:\Environment).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
Install
Check 'the programs are there' { (Test-Path "$app\llmrc.exe") -and (Test-Path "$app\llmrc-window.exe") }
Check 'it is in the Start menu' { Test-Path $menu }
Check 'terminals find it' { (Get-ItemProperty HKCU:\Environment).Path -like "*$app*" }
Check 'nothing is shared yet' { -not (Running 'host') -and -not (AtLogin) }
Check 'Claude Code finds the guide' { (Get-Content $skill -TotalCount 2)[1] -eq 'name: llmrc' }

Start-Process $menu
Check 'the window opens' { (Running 'window --app') -and (Shown) } 60
Start-Sleep 6 # for the page to draw
Picture 'window'
$app1 = (Get-Process llmrc-window).Id
Start-Process $menu
Start-Sleep 3
if ((Get-Process llmrc-window).Id -ne $app1) { throw 'opening it again started a second one' }
# As with the X in its corner.
(Get-Process llmrc-window).CloseMainWindow() | Out-Null
Check 'closing the window leaves the icon' { -not (Shown) -and (Get-Process llmrc-window).Id -eq $app1 -and (Running 'window --app') }
Start-Process $menu
Check 'the window comes back from the icon' { (Shown) -and (Get-Process llmrc-window).Id -eq $app1 } 60

Click '{"id":1,"do":"share"}' | Out-Null
Check 'it is shared, and will be at the next login' { (Running 'host --service') -and (AtLogin) }
Check 'the icon starts at login, and sharing ends with it' { (AtLogin) -like '*llmrc-window.exe" --tray' -and (Running 'host --service --tied') }
Stop-Process -Name llmrc-window -Force
Check 'nobody is shared without the icon' { -not (Running '') }
Start-Process "$app\llmrc-window.exe" -ArgumentList '--tray'
Check 'as at login, it is shared without a window' { (Running 'host --service') -and -not (Shown) }
Start-Process $menu
Check 'and the window opens when asked' { Shown } 60
$code = (Click '{"id":1,"do":"code"}').code
if ($code -notlike 'llmrc-*') { throw "no code: $code" }
Start-Sleep 4
Picture 'shared'

$old = (Running 'host --service').ProcessId
Install
Check 'the update shares it again' { (Running 'host --service') -and (Running 'host --service').ProcessId -ne $old }
Check 'the update closed the old window' { -not (Shown) -and (Running 'window --app') }

# ---- updates ----
# Another computer of the same person, here on the same one. It has the newer version.
$mine = "$env:LOCALAPPDATA\llmrc"
$theirs = "$env:TEMP\llmrc-other"
function Other {
  $env:LLMRC_HOME = $theirs
  try { & "$Updates\llmrc.exe" @args 2>&1 | Out-String } finally { $env:LLMRC_HOME = $null }
}
$first = Version
$env:LLMRC_HOME = $theirs
$host2 = Start-Process "$Updates\llmrc.exe" -ArgumentList 'host', '--service' -WindowStyle Hidden -PassThru
$env:LLMRC_HOME = $null
Check 'the other computer is shared' { Test-Path "$theirs\port.json" }
$code = [regex]::Match((Other pair), 'llmrc-[a-z2-7]{50,}').Value
$other = (Click "{""id"":1,""do"":""add"",""code"":""$code"",""mine"":true}").name
$keys = (Get-FileHash "$mine\host.key", "$mine\device.key").Hash -join ' '
$old = Programs

# One with a single wrong byte, as from a bad or broken computer.
Other update offer "$Updates\newer.exe" | Write-Host
$bad = [IO.File]::ReadAllBytes("$Updates\newer.exe")
$bad[[int]($bad.Length / 2)] = $bad[[int]($bad.Length / 2)] -bxor 1
[IO.File]::WriteAllBytes("$theirs\updates\llmrc-setup.exe", $bad)
$why = Press-Update '99.0.0'
if ($why -notlike 'NOT_GENUINE*') { throw "a changed update was not refused: $why" }
Check 'a changed update changes nothing' { (Programs) -eq $old -and (Running 'host --service') -and -not (Test-Path "$mine\updates\llmrc-setup.exe") }
if ($shown.newer -or $shown.knows -contains $other -or $shown.bad -notcontains $other) { throw "the window still believes it: $($shown | ConvertTo-Json -Depth 5)" }
$said = & "$app\llmrc.exe" update 2>&1 | Out-String
if ($LASTEXITCODE -ne 1 -or $said -notlike '*error: NOT_GENUINE*' -or $said -like '*Up to date*') { throw "llmrc update ended with $LASTEXITCODE and said: $said" }
Write-Host 'ok: a changed update is never a success'
# A lower one that is genuine is offered then, but not installed in its place.
Copy-Item "$Updates\broken.exe" "$mine\updates\llmrc-setup.exe"
$why = Press-Update '99.0.0'
if ($why -notlike 'NOT_GENUINE*' -or $why -notlike '*still update to 98.0.0' -or $shown.newer -ne '98.0.0') { throw "the next best is not offered: $why $($shown | ConvertTo-Json -Depth 5)" }
Check 'the next best is offered and not installed' { (Programs) -eq $old -and (Get-FileHash "$mine\updates\llmrc-setup.exe").Hash -eq (Get-FileHash "$Updates\broken.exe").Hash }
Remove-Item "$mine\updates\llmrc-setup.exe"

# One that is genuine, but does not work.
Remove-Item "$theirs\updates" -Recurse
Other update offer "$Updates\broken.exe" | Write-Host
$why = Press-Update '98.0.0'
if ($why -notlike 'UPDATE_FAILED*code*') { throw "nothing was said about a broken update: $why" }
Check 'a broken update changes nothing' { (Programs) -eq $old -and (Running 'host --service') }

# One that fails halfway, when the first programs were replaced already.
Other update offer "$Updates\newer.exe" | Write-Host
Remove-Item "$app\licences\wintun.txt"
New-Item -ItemType Directory "$app\licences\wintun.txt\in the way" -Force | Out-Null
$why = Press-Update '99.0.0'
Check 'after a failure halfway the old version is back' { (Programs) -eq $old } 120
Check 'and shared again' { Running 'host --service' } 60
Check 'and its window opens' { Shown } 60
$page = Open-Page
do { $said = Hear $page } until ($said.update)
$page.ws.Dispose()
if (-not $said.update.last.error) { throw "the window does not say that it failed: $($said | ConvertTo-Json -Depth 5)" }
Write-Host "ok: it says: $($said.update.last.error)"
Start-Sleep 6
Picture 'failed'
Remove-Item "$app\licences\wintun.txt" -Recurse

# And now it works. By now it is on this computer already, so first forget it.
Check 'nothing installs any more' { -not (Updater) }

# Not if that would cut off whoever asked for it from elsewhere.
Click '{"id":1,"do":"stop_sharing"}' | Out-Null
$byHand = Start-Process "$app\llmrc.exe" -ArgumentList 'host' -WindowStyle Hidden -PassThru
Check 'it is shared by hand' { Running 'host' }
Start-Sleep 3
$why = Press-Update '99.0.0'
if ($why -notlike 'SHARED_BY_HAND*') { throw "it would be cut off: $why" }
$said = & "$app\llmrc.exe" update 2>&1 | Out-String
if ($LASTEXITCODE -ne 1 -or $said -notlike '*error: SHARED_BY_HAND*') { throw "llmrc update ended with $LASTEXITCODE and said: $said" }
Check 'a computer shared by hand is not cut off' { (Programs) -eq $old -and -not $byHand.HasExited }
Stop-Process $byHand
$byHand.WaitForExit()
Click '{"id":1,"do":"share"}' | Out-Null
Check 'it is shared as before that' { (Running 'host --service') -and (AtLogin) }

Remove-Item "$mine\updates\llmrc-setup.exe"
$why = Press-Update '99.0.0'
if ($why) { throw "the update failed: $why" }
Updated 'the update'
Check 'it is shared as before' { (Running 'host --service') -and (AtLogin) } 60
Check 'the window comes back' { (Running 'window --app') -and (Shown) } 60
Check 'its keys are the same' { ((Get-FileHash "$mine\host.key", "$mine\device.key").Hash -join ' ') -eq $keys }
Check 'it still knows the other computer' { (& "$app\llmrc.exe" exec $other hostname) -eq (hostname) }
Check 'terminals still find it' { (Get-ItemProperty HKCU:\Environment).Path -like "*$app*" }
$page = Open-Page
do { $said = Hear $page } until ($said.update)
$page.ws.Dispose()
if ($said.update.last.version -ne '99.0.0' -or $said.update.last.error) { throw 'the window does not say that it worked' }
Start-Sleep 6
Picture 'updated'

# Started from another computer, which looks after what it runs here: that ends
# with llmrc, and the update must not. The installer kept a copy of itself.
Install
Check 'the old version is back by hand' { (Version) -eq $first -and (Running 'host --service') }
Check 'this computer has the update for others' { (Get-FileHash "$mine\updates\llmrc-setup.exe").Hash -eq (Get-FileHash "$Updates\newer.exe").Hash }
& "$app\llmrc.exe" allow $other | Write-Host
$me = ([regex]::Match((Other), 'your other computers:\s+(\S+)')).Groups[1].Value
Other exec $me --patience 0 "& '$app\llmrc.exe' update" | Write-Host
Updated 'an update started from elsewhere'
Check 'and this computer is shared again' { Running 'host --service' } 60
Check 'the other computer gets back in' { (Other exec $me hostname).Trim() -eq (hostname) } 60
Check 'the update has ended' { -not (Updater) } 60
Stop-Process $host2
Install

Click '{"id":1,"do":"stop_sharing"}' | Out-Null
Check 'sharing stops' { -not (Running 'host') -and -not (AtLogin) }
Install ''
Check 'without that task, the guide for Claude Code is gone' { -not (Test-Path $skill) }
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
# With administrator rights, which this has, Windows asks nothing.
$helper = "$env:ProgramFiles\llmrc-lockscreen"
Click '{"id":1,"do":"lockscreen","on":true}' | Out-Null
Check 'it also works while locked' { (Get-ScheduledTask llmrc-lockscreen).State -eq 'Running' -and (Test-Path "$helper\llmrc.exe") }
Install
Check 'an update leaves that on' { (Get-ScheduledTask llmrc-lockscreen).State -eq 'Running' }
$p = Start-Process "$app\unins000.exe" -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -PassThru
if (-not $p.WaitForExit(90000)) { throw 'removing hangs' }
Check 'nothing runs any more' { -not (Running '') }
Check 'the programs are gone' { -not (Test-Path $app) }
Check 'the lock screen helper is gone' { -not (Test-Path $helper) -and -not (Get-ScheduledTask llmrc-lockscreen -ErrorAction SilentlyContinue) }
Check 'nothing starts at login' { -not (AtLogin) }
Check 'its window is gone with all it kept' { -not (Get-Process llmrc-window -ErrorAction Ignore) -and -not (Test-Path "$mine\webview") -and -not (Test-Path $skill) }
Check 'it is not in the Start menu' { -not (Test-Path $menu) }
$after = (Get-Item HKCU:\Environment).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
$want = @($before.TrimEnd(';'), 'C:\after' | Where-Object { $_ }) -join ';'
if ($after -ne $want) { throw "Path should be '$want' and is '$after'" }
Check 'no update is left behind' { -not (Test-Path "$mine\updates") }
Check 'its keys are kept' { Test-Path "$env:LOCALAPPDATA\llmrc\host.key" }
Write-Host 'ok: everything'

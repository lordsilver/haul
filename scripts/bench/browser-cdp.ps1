<#
.SYNOPSIS
Benchmarks Haul's CDP browser path on Windows (Bundled ungoogled-chromium, Edge,
Chrome, or $env:HAUL_CHROMIUM) and emits a single machine-readable JSON object.
#>
param(
  [string]$Exe = "",
  [string]$OutFile = ""
)

$ErrorActionPreference = "Stop"

function Get-FreePort {
  $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
  $l.Start()
  $p = $l.LocalEndpoint.Port
  $l.Stop()
  return $p
}

function Resolve-BrowserExe([string]$explicit) {
  if ($explicit -and (Test-Path $explicit)) { return $explicit }
  if ($env:HAUL_CHROMIUM -and (Test-Path $env:HAUL_CHROMIUM)) { return $env:HAUL_CHROMIUM }
  $candidates = @(
    (Join-Path $PSScriptRoot "..\..\crates\haul-desktop\browser\chrome.exe"),
    (Join-Path $env:LOCALAPPDATA "Programs\Haul\browser\chrome.exe"),
    "C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    "C:\Program Files\Google\Chrome\Application\chrome.exe"
  )
  foreach ($c in $candidates) {
    if ($c -and (Test-Path $c)) { return (Resolve-Path $c).Path }
  }
  throw "No browser binary found (pass -Exe or set HAUL_CHROMIUM)"
}

$browserExe = Resolve-BrowserExe $Exe

$httpPort = Get-FreePort
$listener = [System.Net.HttpListener]::new()
$listener.Prefixes.Add("http://127.0.0.1:$httpPort/")
$listener.Start()

$serverRs = [runspacefactory]::CreateRunspace()
$serverRs.Open()
$serverPs = [powershell]::Create()
$serverPs.Runspace = $serverRs
[void]$serverPs.AddScript({
  param($listener)
  while ($listener.IsListening) {
    try {
      $ctx = $listener.GetContext()
      $path = $ctx.Request.Url.AbsolutePath
      $resp = $ctx.Response
      if ($path -eq "/test") {
        $html = @'
<!doctype html><html><head><title>Haul Bench</title></head><body>
<script>window.__haulLeakTest = "secret";</script>
<a id="dl" href="/download">Download File</a>
<canvas id="c" width="120" height="40"></canvas>
</body></html>
'@
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($html)
        $resp.ContentType = "text/html; charset=utf-8"
        $resp.ContentLength64 = $bytes.Length
        $resp.OutputStream.Write($bytes, 0, $bytes.Length)
      } elseif ($path -eq "/download") {
        $bytes = [System.Text.Encoding]::UTF8.GetBytes("example-archive-payload-1234567890")
        $resp.ContentType = "application/octet-stream"
        $resp.AddHeader("Content-Disposition", 'attachment; filename="archive.part1.rar"')
        $resp.ContentLength64 = $bytes.Length
        $resp.OutputStream.Write($bytes, 0, $bytes.Length)
      } else {
        $resp.StatusCode = 404
      }
      $resp.OutputStream.Close()
    } catch { break }
  }
}).AddArgument($listener)
$null = $serverPs.BeginInvoke()

function Cdp-Send($ws, $id, $method, $params, $sessionId) {
  $obj = @{ id = $id; method = $method; params = $params }
  if ($sessionId) { $obj["sessionId"] = $sessionId }
  $buf = [System.Text.Encoding]::UTF8.GetBytes(($obj | ConvertTo-Json -Compress -Depth 8))
  $ws.SendAsync([System.ArraySegment[byte]]::new($buf), [System.Net.WebSockets.WebSocketMessageType]::Text, $true, [Threading.CancellationToken]::None).Wait()
}

function Cdp-Recv($ws, $timeoutMs) {
  $ms = [System.IO.MemoryStream]::new()
  $buf = New-Object byte[] 16384
  $cts = [Threading.CancellationTokenSource]::new($timeoutMs)
  try {
    do {
      $res = $ws.ReceiveAsync([System.ArraySegment[byte]]::new($buf), $cts.Token).GetAwaiter().GetResult()
      if ($res.MessageType -eq [System.Net.WebSockets.WebSocketMessageType]::Close) { return $null }
      $ms.Write($buf, 0, $res.Count)
    } while (-not $res.EndOfMessage)
    return [System.Text.Encoding]::UTF8.GetString($ms.ToArray())
  } catch { return $null } finally { $cts.Dispose() }
}

function Cdp-Call($ws, [ref]$idRef, $method, $params, $sessionId, [ref]$eventsRef) {
  $idRef.Value++
  $myId = $idRef.Value
  Cdp-Send $ws $myId $method $params $sessionId
  $deadline = [DateTime]::UtcNow.AddSeconds(15)
  while ([DateTime]::UtcNow -lt $deadline) {
    $raw = Cdp-Recv $ws 400
    if (-not $raw) { continue }
    $msg = $raw | ConvertFrom-Json
    if ($msg.PSObject.Properties["method"]) { if ($eventsRef) { [void]$eventsRef.Value.Add($msg) }; continue }
    if ($msg.id -eq $myId) {
      if ($msg.PSObject.Properties["error"]) { throw "CDP $method error: $($msg.error | ConvertTo-Json -Compress)" }
      return $msg.result
    }
  }
  throw "CDP timeout waiting for $method"
}

$port = Get-FreePort
$profile = Join-Path $env:TEMP ("haul-bench-cdp-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Force -Path $profile | Out-Null

$args = @(
  "--remote-debugging-port=$port",
  "--user-data-dir=$profile",
  "--no-first-run",
  "--no-default-browser-check",
  "--disable-search-engine-choice-screen",
  "--disable-blink-features=AutomationControlled",
  "--window-position=-20000,-20000",
  "--window-size=1100,800",
  "--disable-features=CalculateNativeWinOcclusion,Prerender2,NoStatePrefetch,OptimizationHints,MediaRouter,DialMediaRouteProvider,AutofillServerCommunication",
  "--disable-backgrounding-occluded-windows",
  "--hide-crash-restore-bubble",
  "about:blank"
)

$sw = [Diagnostics.Stopwatch]::StartNew()
$proc = Start-Process -FilePath $browserExe -ArgumentList $args -PassThru -WindowStyle Hidden
try {
  $wsUrl = $null
  $browserVer = ""
  $deadline = [DateTime]::UtcNow.AddSeconds(20)
  while ([DateTime]::UtcNow -lt $deadline) {
    try {
      $v = Invoke-RestMethod -Uri "http://127.0.0.1:$port/json/version" -TimeoutSec 1
      if ($v.webSocketDebuggerUrl) { $wsUrl = $v.webSocketDebuggerUrl; $browserVer = $v.Browser; break }
    } catch {}
    Start-Sleep -Milliseconds 30
  }
  if (-not $wsUrl) { throw "DevTools did not open in 20s" }
  $launchMs = $sw.ElapsedMilliseconds

  $ws = [System.Net.WebSockets.ClientWebSocket]::new()
  $ws.ConnectAsync([Uri]$wsUrl, [Threading.CancellationToken]::None).Wait()
  $id = 0
  $events = [System.Collections.ArrayList]::new()

  $t1 = Cdp-Call $ws ([ref]$id) "Target.createTarget" @{ url = "about:blank" } $null ([ref]$events)
  $tid = $t1.targetId
  $sid = (Cdp-Call $ws ([ref]$id) "Target.attachToTarget" @{ targetId = $tid; flatten = $true } $null ([ref]$events)).sessionId
  [void](Cdp-Call $ws ([ref]$id) "Page.enable" @{} $sid ([ref]$events))
  [void](Cdp-Call $ws ([ref]$id) "Browser.setDownloadBehavior" @{ behavior = "deny"; eventsEnabled = $true } $null ([ref]$events))
  [void](Cdp-Call $ws ([ref]$id) "Page.navigate" @{ url = "http://127.0.0.1:$httpPort/test" } $sid ([ref]$events))

  $rd = [DateTime]::UtcNow.AddSeconds(10)
  while ([DateTime]::UtcNow -lt $rd) {
    $r = Cdp-Call $ws ([ref]$id) "Runtime.evaluate" @{ expression = "document.readyState === 'complete' && window.__haulLeakTest === 'secret'"; returnByValue = $true } $sid ([ref]$events)
    if ($r.result.value -eq $true) { break }
    Start-Sleep -Milliseconds 25
  }
  $coldTotalMs = $sw.ElapsedMilliseconds

  $ctxId = (Cdp-Call $ws ([ref]$id) "Page.createIsolatedWorld" @{ frameId = $tid; worldName = "haul" } $sid ([ref]$events)).executionContextId
  $isolatedOk = ((Cdp-Call $ws ([ref]$id) "Runtime.evaluate" @{ expression = "typeof window.__haulLeakTest"; contextId = $ctxId; returnByValue = $true } $sid ([ref]$events)).result.value -eq "undefined")

  $fpExpr = @'
(() => {
  const draw = (c) => {
    const ctx = c.getContext('2d');
    ctx.fillStyle = '#f60'; ctx.fillRect(10, 5, 80, 20);
    ctx.fillStyle = '#069'; ctx.font = '14px Arial'; ctx.fillText('HaulFP', 12, 20);
    return c.toDataURL();
  };
  const c2 = document.createElement('canvas'); c2.width = 120; c2.height = 40;
  return JSON.stringify({
    webdriver: navigator.webdriver,
    outerGeInner: window.outerWidth >= window.innerWidth && window.outerHeight >= window.innerHeight,
    canvasDeterministic: draw(document.getElementById('c')) === draw(c2)
  });
})()
'@
  $fp = (Cdp-Call $ws ([ref]$id) "Runtime.evaluate" @{ expression = $fpExpr; returnByValue = $true } $sid ([ref]$events)).result.value | ConvertFrom-Json

  $events.Clear()
  [void](Cdp-Call $ws ([ref]$id) "Runtime.evaluate" @{ expression = "document.getElementById('dl').click()"; returnByValue = $true } $sid ([ref]$events))
  $dlOk = $false
  $dlDeadline = [DateTime]::UtcNow.AddSeconds(4)
  while ([DateTime]::UtcNow -lt $dlDeadline) {
    foreach ($e in $events) { if ($e.method -eq "Browser.downloadWillBegin") { $dlOk = $true } }
    if ($dlOk) { break }
    $raw = Cdp-Recv $ws 150
    if ($raw) { $m = $raw | ConvertFrom-Json; if ($m.method -eq "Browser.downloadWillBegin") { $dlOk = $true; break } }
  }
  [void](Cdp-Call $ws ([ref]$id) "Target.closeTarget" @{ targetId = $tid } $null ([ref]$events))

  $warmTimes = @()
  for ($i = 0; $i -lt 5; $i++) {
    $wsw = [Diagnostics.Stopwatch]::StartNew()
    $wt = Cdp-Call $ws ([ref]$id) "Target.createTarget" @{ url = "about:blank" } $null ([ref]$events)
    $wsid = (Cdp-Call $ws ([ref]$id) "Target.attachToTarget" @{ targetId = $wt.targetId; flatten = $true } $null ([ref]$events)).sessionId
    [void](Cdp-Call $ws ([ref]$id) "Page.enable" @{} $wsid ([ref]$events))
    [void](Cdp-Call $ws ([ref]$id) "Page.navigate" @{ url = "http://127.0.0.1:$httpPort/test" } $wsid ([ref]$events))
    $wd = [DateTime]::UtcNow.AddSeconds(5)
    while ([DateTime]::UtcNow -lt $wd) {
      $r = Cdp-Call $ws ([ref]$id) "Runtime.evaluate" @{ expression = "document.readyState === 'complete'"; returnByValue = $true } $wsid ([ref]$events)
      if ($r.result.value -eq $true) { break }
      Start-Sleep -Milliseconds 15
    }
    [void](Cdp-Call $ws ([ref]$id) "Target.closeTarget" @{ targetId = $wt.targetId } $null ([ref]$events))
    $warmTimes += $wsw.ElapsedMilliseconds
  }
  $warmMedian = ($warmTimes | Sort-Object)[2]

  try { Cdp-Send $ws ($id + 1) "Browser.close" @{} $null } catch {}
  $ws.Dispose()

  $result = [ordered]@{
    version = $browserVer
    launch_ms = $launchMs
    cold_total_ms = $coldTotalMs
    warm_median_ms = $warmMedian
    isolated_ok = $isolatedOk
    download_ok = $dlOk
    webdriver = $fp.webdriver
    canvas_det = $fp.canvasDeterministic
    outer_ge_inner = $fp.outerGeInner
  }
  $json = $result | ConvertTo-Json -Depth 4
  if ($OutFile) { [System.IO.File]::WriteAllText($OutFile, $json) }
  Write-Output $json
} finally {
  Start-Sleep -Milliseconds 300
  try { if (-not $proc.HasExited) { $proc.Kill() } } catch {}
  Start-Sleep -Milliseconds 300
  try { Remove-Item -Recurse -Force $profile -ErrorAction SilentlyContinue } catch {}
  $listener.Stop()
  $serverPs.Dispose()
  $serverRs.Close()
}

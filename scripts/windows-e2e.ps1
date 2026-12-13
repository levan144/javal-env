# End-to-end check of the hosts helper on a real Windows machine.
#
# Needs an elevated session (GitHub's Windows runners are). It installs the
# JavalEnvHelper service through the same path users take (`jve helper
# install`), checks that site names reach the hosts file and resolve, sends
# the helper a forbidden name directly, then uninstalls and checks that the
# hosts file is back to its original lines.
#
# Usage: scripts/windows-e2e.ps1 [-Bin target\release]

param([string]$Bin = "target\release")

$ErrorActionPreference = "Stop"
$jve = (Resolve-Path (Join-Path $Bin "jve.exe")).Path
$hosts = Join-Path $env:SystemRoot "System32\drivers\etc\hosts"
$home_ = Join-Path $env:RUNNER_TEMP "javal-env-e2e"
if (-not $env:RUNNER_TEMP) { $home_ = Join-Path $env:TEMP "javal-env-e2e" }
Remove-Item -Recurse -Force $home_ -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force (Join-Path $home_ "www\shop") | Out-Null
Set-Content (Join-Path $home_ "www\shop\index.html") "shop ok"
$env:JAVAL_ENV_HOME = $home_

function Step($name) { Write-Host "`n=== $name" -ForegroundColor Cyan }
function Fail($msg) { Write-Host "FAIL: $msg" -ForegroundColor Red; exit 1 }
function Jve {
    $out = & $jve @args 2>&1 | Out-String
    Write-Host $out.TrimEnd()
    if ($LASTEXITCODE -ne 0) { Fail "jve $args exited $LASTEXITCODE" }
    return $out
}
function Lines($path) {
    Get-Content $path | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne "" }
}
function Resolves($name) {
    Clear-DnsClientCache
    try {
        $a = [System.Net.Dns]::GetHostAddresses($name) | ForEach-Object { $_.ToString() }
        return ($a -contains "127.0.0.1")
    } catch { return $false }
}

$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$original = @(Lines $hosts)
# An unmanaged line that must survive every write.
Add-Content $hosts "`r`n10.9.8.7 keep-me.example"
$before = @(Lines $hosts)

try {
    Step "status before install"
    $s = Jve helper status
    if ($s -notmatch "not running") { Fail "helper should not be running yet" }

    Step "add a site before the helper exists (warns, does not fail)"
    $s = Jve site add shop (Join-Path $home_ "www\shop")
    if ($s -notmatch "will not resolve") { Fail "expected a 'will not resolve' warning" }

    Step "install through the daemon (PowerShell RunAs path)"
    Jve helper install | Out-Null
    $svc = Get-CimInstance Win32_Service -Filter "Name='JavalEnvHelper'"
    if (-not $svc) { Fail "service not registered" }
    Write-Host "service: $($svc.State), $($svc.StartMode), $($svc.StartName), $($svc.PathName)"
    if ($svc.State -ne "Running") { Fail "service not running" }
    if ($svc.StartName -ne "LocalSystem") { Fail "service account is $($svc.StartName)" }
    if ($svc.PathName -notlike "*$env:ProgramFiles\Javal\Env\helper\javal-env-helper.exe*") {
        Fail "unexpected service path $($svc.PathName)"
    }

    Step "install synced the existing site"
    $text = Get-Content $hosts -Raw
    Write-Host $text
    if ($text -notmatch "# BEGIN javal-env $sid") { Fail "no block for $sid" }
    if ($text -notmatch "127\.0\.0\.1\s+shop\.test") { Fail "shop.test missing" }
    if ($text -notmatch "::1\s+shop\.test") { Fail "shop.test (::1) missing" }
    if (-not (Resolves "shop.test")) { Fail "shop.test does not resolve to 127.0.0.1" }
    $s = Jve helper status
    if ($s -notmatch "running" -or $s -notmatch "shop\.test") { Fail "status does not show shop.test" }

    Step "add and remove more sites"
    Jve site add blog (Join-Path $home_ "www\shop") | Out-Null
    if (-not (Resolves "blog.test")) { Fail "blog.test does not resolve" }
    Jve site rm shop | Out-Null
    $text = Get-Content $hosts -Raw
    if ($text -match "shop\.test") { Fail "shop.test still in hosts after removal" }
    if ($text -notmatch "blog\.test") { Fail "blog.test lost" }

    Step "helper refuses names outside .test/.localhost and other users' blocks"
    $pipe = New-Object System.IO.Pipes.NamedPipeClientStream(".", "javal-env-helper", [System.IO.Pipes.PipeDirection]::InOut)
    $pipe.Connect(5000)
    $w = New-Object System.IO.StreamWriter($pipe); $w.AutoFlush = $true
    $r = New-Object System.IO.StreamReader($pipe)
    $w.WriteLine('{"jsonrpc":"2.0","id":1,"method":"helper.set_hosts","params":{"names":["evil.com"]}}')
    $reply = $r.ReadLine()
    Write-Host "reply: $reply"
    if ($reply -notmatch '"error"') { Fail "helper accepted evil.com" }
    $w.WriteLine('{"jsonrpc":"2.0","id":2,"method":"helper.set_hosts","params":{"names":["x.test\n10.0.0.1 bank.example"]}}')
    $reply = $r.ReadLine()
    Write-Host "reply: $reply"
    if ($reply -notmatch '"error"') { Fail "helper accepted an injected line" }
    $pipe.Dispose()
    $text = Get-Content $hosts -Raw
    if ($text -match "evil\.com|bank\.example") { Fail "forbidden name written" }

    Step "unmanaged lines survived"
    foreach ($l in $before) {
        if (-not ((Lines $hosts) -contains $l)) { Fail "lost unmanaged line: $l" }
    }

    Step "service restart keeps working"
    Restart-Service JavalEnvHelper
    Jve site add shop (Join-Path $home_ "www\shop") | Out-Null
    if (-not (Resolves "shop.test")) { Fail "shop.test does not resolve after service restart" }

    Step "uninstall"
    Jve helper uninstall | Out-Null
    if (Get-CimInstance Win32_Service -Filter "Name='JavalEnvHelper'") { Fail "service still registered" }
    $after = @(Lines $hosts)
    if (Compare-Object $before $after) {
        Compare-Object $before $after | Format-Table | Out-String | Write-Host
        Fail "hosts file differs from before install"
    }
    $s = Jve helper status
    if ($s -notmatch "not running") { Fail "status should say not running after uninstall" }

    Write-Host "`nALL WINDOWS HELPER CHECKS PASSED" -ForegroundColor Green
}
finally {
    & $jve daemon stop 2>&1 | Out-Null
    Stop-Service JavalEnvHelper -ErrorAction SilentlyContinue
    & sc.exe delete JavalEnvHelper 2>&1 | Out-Null
    Set-Content $hosts ($original -join "`r`n")
}

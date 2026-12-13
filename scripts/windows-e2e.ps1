# End-to-end check of the hosts helper on a real Windows machine.
#
# Needs an elevated session (GitHub's Windows runners are). It installs the
# JavalEnvHelper service through the same path users take (`jve helper
# install`), checks that site names reach the hosts file and resolve, runs a
# second daemon as a standard (non-admin) user, re-installs while the service
# runs, sends the helper forbidden requests directly, then uninstalls and
# checks that the hosts file is back to its original lines.
#
# Usage: scripts/windows-e2e.ps1 [-Bin target\release]

param([string]$Bin = "target\release")

$ErrorActionPreference = "Stop"
$bin = (Resolve-Path $Bin).Path
$jve = Join-Path $bin "jve.exe"
$hosts = Join-Path $env:SystemRoot "System32\drivers\etc\hosts"
$root = "C:\javal-env-e2e"
$home_ = Join-Path $root "admin"
Remove-Item -Recurse -Force $root -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force (Join-Path $home_ "www") | Out-Null
Set-Content (Join-Path $home_ "www\index.html") "ok"
$env:JAVAL_ENV_HOME = $home_
$helperDir = Join-Path $env:ProgramFiles "Javal\Env\helper"

function Step($name) { Write-Host "`n=== $name" -ForegroundColor Cyan }
function Fail($msg) { Write-Host "FAIL: $msg" -ForegroundColor Red; exit 1 }

# Run jve with a time limit, output to files (never hangs the script).
function Jve {
    $out = Join-Path $root "out.txt"
    $err = Join-Path $root "err.txt"
    $p = Start-Process -FilePath $jve -ArgumentList $args -NoNewWindow -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError $err
    $null = $p.Handle # keeps ExitCode readable after exit
    if (-not $p.WaitForExit(120000)) { $p.Kill(); Fail "jve $args timed out" }
    $text = ((Get-Content $out -Raw) + (Get-Content $err -Raw))
    Write-Host "> jve $args"
    Write-Host $text
    if ($p.ExitCode -ne 0) { Fail "jve $args exited $($p.ExitCode)" }
    return $text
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
function HostsText { Get-Content $hosts -Raw }

$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$original = @(Lines $hosts)
# An unmanaged line that must survive every write.
Add-Content $hosts "`r`n10.9.8.7 keep-me.example"
$before = @(Lines $hosts)
$user = "jvetest"

try {
    Step "a captured 'jve' call returns even though it starts the daemon"
    # The daemon must not inherit the caller's output pipe.
    $job = Start-Job -ScriptBlock {
        param($jve, $h)
        $env:JAVAL_ENV_HOME = $h
        & $jve helper status 2>&1 | Out-String
    } -ArgumentList $jve, $home_
    if (-not (Wait-Job $job -Timeout 60)) { Fail "captured jve call hung (daemon kept the pipe)" }
    $s = Receive-Job $job
    Write-Host $s
    if ($s -notmatch "not running") { Fail "helper should not be running yet" }

    Step "add a site before the helper exists (warns, does not fail)"
    $s = Jve site add shop (Join-Path $home_ "www")
    if ($s -notmatch "will not resolve") { Fail "expected a 'will not resolve' warning" }

    Step "install through the daemon (ShellExecuteEx runas)"
    Jve helper install | Out-Null
    $svc = Get-CimInstance Win32_Service -Filter "Name='JavalEnvHelper'"
    if (-not $svc) { Fail "service not registered" }
    Write-Host "service: $($svc.State), $($svc.StartMode), $($svc.StartName), $($svc.PathName)"
    if ($svc.State -ne "Running") { Fail "service not running" }
    if ($svc.StartName -ne "LocalSystem") { Fail "service account is $($svc.StartName)" }
    if ($svc.PathName -notlike "*$helperDir\javal-env-helper.exe*") {
        Fail "unexpected service path $($svc.PathName)"
    }

    Step "install synced the existing site"
    $text = HostsText
    Write-Host $text
    if ($text -notmatch "# BEGIN javal-env $sid") { Fail "no block for $sid" }
    if ($text -notmatch "127\.0\.0\.1\s+shop\.test") { Fail "shop.test missing" }
    if ($text -match "::1\s+shop\.test") { Fail "shop.test must not map to ::1 (servers listen on 127.0.0.1)" }
    if (-not (Resolves "shop.test")) { Fail "shop.test does not resolve to 127.0.0.1" }
    $s = Jve helper status
    if ($s -notmatch "running" -or $s -notmatch "shop\.test") { Fail "status does not show shop.test" }

    Step "re-install while the service runs (upgrade)"
    Jve helper install | Out-Null
    $svc = Get-CimInstance Win32_Service -Filter "Name='JavalEnvHelper'"
    if ($svc.State -ne "Running") { Fail "service not running after re-install" }
    $left = Get-ChildItem $helperDir | ForEach-Object { $_.Name }
    Write-Host "helper folder: $left"
    if ($left -contains "javal-env-helper.new.exe") { Fail "staged exe left behind" }
    if (-not (Resolves "shop.test")) { Fail "shop.test lost after re-install" }

    Step "add and remove more sites"
    Jve site add blog (Join-Path $home_ "www") | Out-Null
    if (-not (Resolves "blog.test")) { Fail "blog.test does not resolve" }
    Jve site rm shop | Out-Null
    $text = HostsText
    if ($text -match "shop\.test") { Fail "shop.test still in hosts after removal" }
    if ($text -notmatch "blog\.test") { Fail "blog.test lost" }

    Step "a read-only hosts file is still updated and stays read-only"
    Set-ItemProperty $hosts -Name IsReadOnly -Value $true
    Jve site add shop (Join-Path $home_ "www") | Out-Null
    if (-not (Resolves "shop.test")) { Fail "shop.test not added to a read-only hosts file" }
    if (-not (Get-Item $hosts).IsReadOnly) { Fail "hosts file lost its read-only flag" }
    Set-ItemProperty $hosts -Name IsReadOnly -Value $false

    Step "a standard (non-admin) user gets their own block"
    $pw = "Jv!" + [guid]::NewGuid().ToString("N").Substring(0, 20) + "aA1"
    # /Y: net asks for confirmation when a password is longer than 14 characters.
    net user $user $pw /add /Y | Out-Null
    if ($LASTEXITCODE -ne 0) { Fail "could not create the test user" }
    $usid = (New-Object System.Security.Principal.NTAccount($user)).Translate(
        [System.Security.Principal.SecurityIdentifier]).Value
    $ubin = Join-Path $root "bin"
    $uhome = Join-Path $root "user"
    New-Item -ItemType Directory -Force $ubin, (Join-Path $uhome "www") | Out-Null
    Copy-Item (Join-Path $bin "jve.exe"), (Join-Path $bin "javal-envd.exe") $ubin
    icacls $uhome /grant "${user}:(OI)(CI)F" | Out-Null
    icacls $ubin /grant "${user}:(OI)(CI)RX" | Out-Null
    $log = Join-Path $uhome "run.log"
    Set-Content (Join-Path $ubin "run.cmd") @"
@echo off
set JAVAL_ENV_HOME=$uhome
"$ubin\jve.exe" site add mine "$uhome\www" > "$log" 2>&1
"$ubin\jve.exe" helper status >> "$log" 2>&1
"$ubin\jve.exe" daemon stop >> "$log" 2>&1
"@
    $cred = New-Object System.Management.Automation.PSCredential(
        "$env:COMPUTERNAME\$user", (ConvertTo-SecureString $pw -AsPlainText -Force))
    $p = Start-Process cmd.exe -ArgumentList "/c `"$ubin\run.cmd`"" -Credential $cred `
        -LoadUserProfile -WorkingDirectory $ubin -WindowStyle Hidden -PassThru
    $null = $p.Handle
    if (-not $p.WaitForExit(120000)) { $p.Kill(); Fail "standard user run timed out" }
    Write-Host (Get-Content $log -Raw)
    $text = HostsText
    Write-Host $text
    if ($text -notmatch "# BEGIN javal-env $usid") { Fail "no block for the standard user $usid" }
    if ($text -notmatch "127\.0\.0\.1\s+mine\.test") { Fail "mine.test missing" }
    if ((Get-Content $log -Raw) -match "will not resolve") { Fail "standard user could not reach the helper" }
    $s = Jve helper status
    if ($s -match "mine\.test") { Fail "admin status shows the other user's name" }
    if ($s -notmatch "blog\.test") { Fail "admin block damaged by the other user" }

    Step "helper drops anonymous clients (it cannot tell whose block they would change)"
    # .NET's default impersonation level is None, which opens the pipe anonymously.
    $anon = New-Object System.IO.Pipes.NamedPipeClientStream(".", "javal-env-helper",
        [System.IO.Pipes.PipeDirection]::InOut)
    $anon.Connect(5000)
    $dropped = $false
    try {
        $aw = New-Object System.IO.StreamWriter($anon); $aw.AutoFlush = $true
        $aw.WriteLine('{"jsonrpc":"2.0","id":1,"method":"helper.set_hosts","params":{"names":["anon.test"]}}')
        $ar = New-Object System.IO.StreamReader($anon)
        if ($null -eq $ar.ReadLine()) { $dropped = $true }
    } catch { $dropped = $true }
    $anon.Dispose()
    if (-not $dropped) { Fail "helper answered an anonymous client" }
    if ((HostsText) -match "anon\.test") { Fail "anonymous client changed the hosts file" }

    Step "helper refuses names outside .test/.localhost and injected lines"
    # Identification level, like the daemon, so the helper can read the caller's SID.
    $pipe = New-Object System.IO.Pipes.NamedPipeClientStream(".", "javal-env-helper",
        [System.IO.Pipes.PipeDirection]::InOut, [System.IO.Pipes.PipeOptions]::None,
        [System.Security.Principal.TokenImpersonationLevel]::Identification)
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
    if ((HostsText) -match "evil\.com|bank\.example") { Fail "forbidden name written" }

    Step "connect-and-close storm does not wedge the helper"
    for ($i = 0; $i -lt 200; $i++) {
        $c = New-Object System.IO.Pipes.NamedPipeClientStream(".", "javal-env-helper",
            [System.IO.Pipes.PipeDirection]::InOut)
        try { $c.Connect(1000) } catch {}
        $c.Dispose()
    }
    $s = Jve helper sync
    if ($s -notmatch "running") { Fail "helper unreachable after the storm" }
    $cpu = (Get-Process -Id $svc.ProcessId -ErrorAction SilentlyContinue).CPU
    Write-Host "helper CPU seconds: $cpu"

    Step "unmanaged lines survived"
    foreach ($l in $before) {
        if (-not ((Lines $hosts) -contains $l)) { Fail "lost unmanaged line: $l" }
    }

    Step "uninstall"
    Jve helper uninstall | Out-Null
    if (Get-CimInstance Win32_Service -Filter "Name='JavalEnvHelper'") { Fail "service still registered" }
    if (Test-Path $helperDir) { Fail "$helperDir still exists" }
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
    net user $user /delete 2>&1 | Out-Null
    Set-ItemProperty $hosts -Name IsReadOnly -Value $false -ErrorAction SilentlyContinue
    Set-Content $hosts ($original -join "`r`n")
}

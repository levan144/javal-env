# End-to-end check with the real servers on a Windows machine: installs
# Nginx, Apache, PHP and MariaDB from their own download sites through a
# version list signed on the spot, then serves PHP pages that talk to the
# database, over HTTP and HTTPS, and changes the user's own rules.
#
# The list is scripts/windows-servers.json, in the format of the official
# one. Archives are kept in -Archives, so that CI asks the download sites only
# when the list changes. Nginx still comes from its site every time, to test
# a real download.
#
# Usage: scripts/windows-servers.ps1 [-Bin target\release] [-Archives folder]

param(
    [string]$Bin = "target\release",
    [string]$Archives = (Join-Path $HOME "javal-env-archives")
)

$ErrorActionPreference = "Stop"
$jve = Join-Path (Resolve-Path $Bin).Path "jve.exe"
# A space, as in many real user names.
$root = "C:\javal env servers"
Remove-Item -Recurse -Force $root -ErrorAction SilentlyContinue
$www = Join-Path $root "www"
New-Item -ItemType Directory -Force $www, "$root\registry", "$root\tmp", $Archives | Out-Null

function Step($name) { Write-Host "`n=== $name" -ForegroundColor Cyan }

# Run jve with a time limit and output to files, because a daemon that it
# starts must not keep a pipe of this script open. Returns exit code and text.
function Try-Jve {
    $quoted = $args | ForEach-Object { if ("$_" -match '\s') { "`"$_`"" } else { "$_" } }
    $p = Start-Process -FilePath $jve -ArgumentList $quoted -NoNewWindow -PassThru `
        -RedirectStandardOutput "$root\tmp\out.txt" -RedirectStandardError "$root\tmp\err.txt"
    $null = $p.Handle # keeps ExitCode readable after exit
    if (-not $p.WaitForExit(300000)) { $p.Kill(); throw "jve $args timed out" }
    $out = [string](Get-Content "$root\tmp\out.txt" -Raw)
    $err = [string](Get-Content "$root\tmp\err.txt" -Raw)
    Write-Host "> jve $args"
    Write-Host ($out + $err)
    return @{ Code = $p.ExitCode; Out = $out; Err = $err }
}
function Jve {
    $r = Try-Jve @args
    if ($r.Code -ne 0) { throw "jve $args exited $($r.Code)" }
    return $r.Out
}
function Get-Page($url, $name) {
    $scheme, $port = if ($url -like "https:*") { "https", 443 } else { "http", 80 }
    $ca = "$root\data\tls\ca.crt"
    $text = curl.exe --silent --show-error --include --max-time 20 --ssl-no-revoke --noproxy "*" `
        --cacert $ca --resolve "${name}:${port}:127.0.0.1" "${scheme}://${name}/" | Out-String
    if ($LASTEXITCODE -ne 0) { throw "$url did not answer: curl exited $LASTEXITCODE" }
    return $text
}
function Expect($text, $part) {
    if (-not $text.Contains($part)) { throw "expected ``$part`` in:`n$text" }
}
function Set-Rules($site, $text) {
    Set-Content "$root\tmp\rules.conf" $text
    return Try-Jve site config $site --from "$root\tmp\rules.conf"
}
function Process-Id($service) {
    $list = Jve services --json | ConvertFrom-Json
    return ($list.services | Where-Object name -eq $service).pid
}

$env:JAVAL_ENV_HOME = $root
$env:JAVAL_ENV_REGISTRY = "file:///" + ("$root\registry\" -replace '\\', '/' -replace ' ', '%20')

try {
    Step "Get the archives"
    $index = Get-Content (Join-Path $PSScriptRoot "windows-servers.json") -Raw | ConvertFrom-Json
    $wrong = @()
    foreach ($tool in $index.tools.PSObject.Properties) {
        $entry = $tool.Value.versions[0].platforms."windows-x86_64"
        $name = Split-Path $entry.url -Leaf
        $file = Join-Path $Archives $name
        if (-not (Test-Path $file)) {
            curl.exe --silent --show-error --fail --location --retry 3 --output "$file.part" $entry.url
            if ($LASTEXITCODE -ne 0) { throw "downloading $($entry.url): curl exited $LASTEXITCODE" }
            Move-Item "$file.part" $file
        }
        $size = (Get-Item $file).Length
        $sha = (Get-FileHash $file -Algorithm SHA256).Hash.ToLower()
        Write-Host "$name size $size sha256 $sha"
        if ($size -ne $entry.size -or $sha -ne $entry.sha256) {
            $wrong += $name
            Remove-Item $file
        } elseif ($tool.Name -ne "nginx") {
            Copy-Item $file "$root\registry"
            $entry.url = $name
        }
    }
    if ($wrong) { throw "size or sha256 differ from windows-servers.json: $($wrong -join ', ')" }

    Step "Sign the version list"
    $index | ConvertTo-Json -Depth 10 | Set-Content "$root\registry\index.json"
    $env:JAVAL_ENV_TRUSTED_KEYS = (Jve registry keygen --out "$root\tmp\key.hex").Trim()
    Jve registry sign "$root\registry\index.json" --key "$root\tmp\key.hex" | Out-Null

    Step "Install"
    Jve enable apache | Out-Null
    foreach ($tool in "nginx", "php", "mariadb", "apache") { Jve install $tool | Out-Null }

    Step "Two sites with PHP, one per web server"
    # Pages say which server and PHP they ran on, and ask the database.
    Set-Content "$www\index.php" @'
<?php
$password = file_get_contents(__DIR__ . '/../tmp/password.txt');
$db = new mysqli('127.0.0.1', 'root', $password, '', 3307);
echo 'php=', PHP_VERSION, ' memory=', ini_get('memory_limit'), ' soap=', (int) extension_loaded('soap'), ' https=', $_SERVER['HTTPS'] ?? 'off',
     ' server=', $_SERVER['SERVER_SOFTWARE'],
     ' db=', $db->query('SELECT VERSION() v')->fetch_object()->v;
'@
    Jve site add shop $www --php 8.4 | Out-Null
    Jve site add old $www --php 8.4 --server apache | Out-Null

    Step "Rules are tested while the servers are stopped"
    foreach ($site in "shop", "old") {
        $r = Set-Rules $site "no_such_directive on;"
        if ($r.Code -eq 0) { throw "$site took rules that its server cannot read" }
        Expect $r.Err "nothing was changed"
        Expect $r.Err "no_such_directive"
    }

    Step "Start"
    foreach ($s in "mariadb", "nginx", "apache") { Jve start $s | Out-Null }
    $db = Jve db mariadb --json | ConvertFrom-Json
    Set-Content -NoNewline -Path "$root\tmp\password.txt" -Value $db.password

    Step "Pages over HTTP and HTTPS"
    foreach ($site in "shop.test", "old.test") {
        $page = Get-Page "http://$site" $site
        Expect $page "php=8.4"
        Expect $page "https=off"
        Expect $page "db=11.8"
        Expect (Get-Page "https://$site" $site) "https=on"
    }

    Step "PHP limits and extensions"
    Expect (Get-Page "http://shop.test" "shop.test") "memory=512M soap=0"
    Jve php 8.4 --memory 640 --on soap | Out-Null
    foreach ($site in "shop.test", "old.test") {
        Expect (Get-Page "http://$site" $site) "memory=640M soap=1"
    }
    $cli = & "$root\data\shims\php.exe" -r "echo ini_get('memory_limit'), (int) extension_loaded('mbstring');"
    Expect "$cli" "640M1"

    Step "Database import and export"
    $sql = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);`nINSERT INTO t VALUES (1, 'one'), (2, 'two');`n"
    Set-Content -NoNewline -Path "$root\tmp\in.sql" -Value $sql
    Expect (Jve db mariadb import shop "$root\tmp\in.sql") "1 table"
    Jve db mariadb export shop "$root\tmp\out.sql.gz" | Out-Null
    Expect (Jve db mariadb import copy "$root\tmp\out.sql.gz") "1 table"
    Jve db mariadb export copy "$root\tmp\copy.sql" | Out-Null
    Expect (Get-Content "$root\tmp\copy.sql" -Raw) "'two'"
    # A client command in a dump must not run a program.
    Set-Content -NoNewline -Path "$root\tmp\bad.sql" -Value "\! echo x > `"$root\tmp\ran.txt`"`n"
    $r = Try-Jve db mariadb import copy "$root\tmp\bad.sql"
    if ($r.Code -eq 0 -or (Test-Path "$root\tmp\ran.txt")) { throw "a dump ran a program" }

    Step "Rules change without a restart"
    $good = @{
        shop = 'add_header X-Rule yes always;', 'nginx'
        old  = 'Header always set X-Rule yes', 'apache'
    }
    foreach ($site in "shop", "old") {
        $rules, $server = $good[$site]
        $before = Process-Id $server
        $r = Set-Rules $site $rules
        if ($r.Code -ne 0) { throw "$server refused good rules" }
        $page = ""
        foreach ($try in 1..20) {
            $page = Get-Page "http://$site.test" "$site.test"
            if ($page -match "(?i)x-rule: yes") { break }
            Start-Sleep -Milliseconds 250
        }
        if ($page -notmatch "(?i)x-rule: yes") { throw "$server does not use the new rules:`n$page" }
        $r = Set-Rules $site "no_such_directive on;"
        if ($r.Code -eq 0) { throw "$server took bad rules" }
        $page = Get-Page "http://$site.test" "$site.test"
        if ($page -notmatch "(?i)x-rule: yes") { throw "bad rules changed ${server}:`n$page" }
        if ((Process-Id $server) -ne $before) { throw "$server restarted" }
    }

    Step "Stop everything"
    foreach ($s in "apache", "nginx", "mariadb") { Jve stop $s | Out-Null }
    Jve daemon stop | Out-Null
    Start-Sleep 2
    $left = Get-Process | Where-Object { $_.Path -like "$root\*" }
    if ($left) { throw "still running: $($left.Name -join ', ')" }
    Write-Host "`nAll checks passed" -ForegroundColor Green
} catch {
    Write-Host "FAIL: $_" -ForegroundColor Red
    Write-Host $_.ScriptStackTrace
    Get-ChildItem "$root\data\logs\*.log" -ErrorAction SilentlyContinue | ForEach-Object {
        Write-Host "--- $($_.Name)"
        Get-Content $_ -Tail 30
    }
    Try-Jve daemon stop | Out-Null
    exit 1
}

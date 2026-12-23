# End-to-end check with the real programs on a Windows machine: installs
# Nginx, Apache, PHP, MariaDB, Node.js and Composer from their own download
# sites through a version list signed on the spot, then serves PHP pages that
# talk to the database, over HTTP and HTTPS, changes the user's own rules,
# installs packages with npm and Composer, and starts the other services.
#
# The list is registry/index.json, the source of the official one. One version
# of each program is tried here before it is published. Archives are kept in
# -Archives, so that CI asks the download sites only when the list changes.
# Nginx still comes from its site every time, to test a real download.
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
# A page of a site added a moment ago: the web server is still reloading.
function Expect-Soon($site, $part) {
    foreach ($try in 1..20) {
        $page = try { Get-Page "http://$site" $site } catch { "$_" }
        if ($page.Contains($part)) { return }
        Start-Sleep -Milliseconds 500
    }
    throw "expected ``$part`` in:`n$page"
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

function Expect-Nothing-Left {
    $left = Get-Process | Where-Object { $_.Path -like "$root\*" }
    if ($left) { throw "still running: $($left.Name -join ', ')" }
}

$env:JAVAL_ENV_HOME = $root
$env:JAVAL_ENV_REGISTRY = "file:///" + ("$root\registry\" -replace '\\', '/' -replace ' ', '%20')

# The versions to try; the newest of what is not named here.
$lines = @{ php = "8.4."; mariadb = "11.8."; node = "24." }

try {
    Step "Get the archives"
    $index = Get-Content (Join-Path $PSScriptRoot "..\registry\index.json") -Raw | ConvertFrom-Json
    $wrong = @()
    foreach ($tool in $index.tools.PSObject.Properties) {
        $line = $lines[$tool.Name]
        $version = @($tool.Value.versions | Where-Object { "$($_.version)." -like "$line*" })[0]
        if (-not $version) { throw "registry/index.json has no $($tool.Name) $line" }
        $entry = @($version.platforms.PSObject.Properties)[0].Value
        $name = Split-Path $entry.url -Leaf
        $file = Join-Path $Archives $name
        if (-not (Test-Path $file)) {
            foreach ($url in @($entry.url) + @($entry.mirrors | Where-Object { $_ })) {
                curl.exe --silent --show-error --fail --location --retry 5 --retry-all-errors --output "$file.part" $url
                if ($LASTEXITCODE -eq 0) { break }
            }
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
    if ($wrong) { throw "size or sha256 differ from registry/index.json: $($wrong -join ', ')" }

    Step "Sign the version list"
    $plugins = @{}
    foreach ($name in "node", "composer", "mailpit", "garnet", "elasticsearch") {
        $zip = "$name-plugin.zip"
        $folder = Join-Path $PSScriptRoot "..\plugins\$name"
        $entry = Jve plugin pack $folder --out "$root\registry\$zip" --url $zip | ConvertFrom-Json
        $plugins["ge.javal.env.$name"] = @{ versions = @($entry) }
    }
    $index | Add-Member plugins $plugins
    $index | ConvertTo-Json -Depth 10 | Set-Content "$root\registry\index.json"
    $env:JAVAL_ENV_TRUSTED_KEYS = (Jve registry keygen --out "$root\tmp\key.hex").Trim()
    Jve registry sign "$root\registry\index.json" --key "$root\tmp\key.hex" | Out-Null

    Step "Install"
    Jve enable apache | Out-Null
    foreach ($tool in "nginx", "apache") { Jve install $tool | Out-Null }
    Jve install php 8.4 | Out-Null
    Jve install mariadb 11.8 | Out-Null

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

    Step "Node.js and Composer from plugins"
    foreach ($tool in "node", "composer") {
        Jve plugin install "ge.javal.env.$tool" | Out-Null
    }
    Jve install node 24 | Out-Null
    Jve install composer | Out-Null
    $path = $env:Path
    $env:Path = "$root\data\shims;$path"
    New-Item -ItemType Directory "$root\my app" | Out-Null
    Push-Location "$root\my app"
    try {
        foreach ($command in "node", "npm", "npx", "composer") {
            if ((Get-Command $command).Source -notlike "$root\*") { throw "$command is another program" }
        }
        Expect "$(node -v)" "v24."
        # A .cmd file would take & and % apart.
        Set-Content package.json '{ "name": "app", "scripts": { "which": "node -p process.execPath" } }'
        npm pkg set "description=a & b %OS%"
        Expect (Get-Content package.json -Raw) "a & b %OS%"
        Expect "$(npm run which)" "$root\data\versions\node"
        npm install is-odd --no-audit --no-fund | Out-Null
        if (-not (Test-Path "node_modules\is-odd")) { throw "npm installed nothing" }
        # Asks packagist.org, so PHP needs openssl and zip.
        composer require psr/log --no-interaction --no-progress
        if ($LASTEXITCODE -ne 0) { throw "composer exited $LASTEXITCODE" }
        if (-not (Test-Path "vendor\psr\log")) { throw "composer installed nothing" }
    } finally {
        Pop-Location
        $env:Path = $path
    }

    Step "New projects from templates"
    # Made by Composer in a minute or two, with a database file of its own.
    Jve site new fresh --from laravel --php 8.4 "$root\sites\fresh" | Out-Null
    Expect-Soon "fresh.test" "HTTP/1.1 200"
    Jve site new blog --from wordpress "$root\sites\blog" | Out-Null
    # Redirects to its installer, which it only does with a working database.
    Expect-Soon "blog.test" "wp-admin/install.php"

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

    Step "Xdebug, a separate download"
    Jve php 8.4 --on xdebug | Out-Null
    $cli = & "$root\data\shims\php.exe" -r "echo 'xdebug=', phpversion('xdebug');"
    Expect "$cli" "xdebug=3."
    Expect (Get-Page "http://shop.test" "shop.test") "php=8.4"

    Step "phpMyAdmin"
    Jve enable phpmyadmin | Out-Null
    Jve install phpmyadmin | Out-Null
    Expect-Soon "phpmyadmin.test" "pma_username"

    Step "Services from plugins"
    foreach ($tool in "mailpit", "garnet", "elasticsearch") {
        Jve plugin install "ge.javal.env.$tool" | Out-Null
        Jve install $tool | Out-Null
        Expect (Jve start $tool) "running"
    }
    Expect (Invoke-RestMethod "http://127.0.0.1:8025/api/v1/info" | ConvertTo-Json) "Version"
    # It runs for up to a minute before it answers.
    foreach ($try in 1..60) {
        $answer = try { Invoke-RestMethod "http://127.0.0.1:9200" | ConvertTo-Json } catch { "$_" }
        if ($answer.Contains("cluster_name")) { break }
        Start-Sleep 1
    }
    Expect $answer "cluster_name"
    $client = [System.Net.Sockets.TcpClient]::new("127.0.0.1", 6379)
    $stream = $client.GetStream()
    $stream.ReadTimeout = 10000
    $ping = [Text.Encoding]::ASCII.GetBytes("*1`r`n`$4`r`nPING`r`n")
    $stream.Write($ping, 0, $ping.Length)
    $answer = [byte[]]::new(64)
    Expect ([Text.Encoding]::ASCII.GetString($answer, 0, $stream.Read($answer, 0, 64))) "+PONG"
    $client.Close()

    Step "Stop everything"
    foreach ($s in "elasticsearch", "garnet", "mailpit") { Jve stop $s | Out-Null }
    foreach ($s in "apache", "nginx", "mariadb") { Jve stop $s | Out-Null }
    Jve daemon stop | Out-Null
    Start-Sleep 2
    Expect-Nothing-Left

    Step "PostgreSQL"
    # It refuses an elevated administrator, which this machine's user is. So
    # the daemon runs as most people run it, without those rights.
    runas /trustlevel:0x20000 "$((Resolve-Path $Bin).Path)\javal-envd.exe"
    foreach ($try in 1..40) {
        if ((Try-Jve daemon status).Code -eq 0) { break }
        Start-Sleep -Milliseconds 500
    }
    Jve enable postgresql | Out-Null
    Jve install postgresql | Out-Null
    Jve start postgresql | Out-Null
    Jve db postgresql create shop | Out-Null
    Expect (Jve db postgresql list) "shop"
    Jve stop postgresql | Out-Null
    Jve daemon stop | Out-Null
    Start-Sleep 2
    Expect-Nothing-Left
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

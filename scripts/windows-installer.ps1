# End-to-end check of the installer on a throwaway Windows machine: installs,
# updates over a running service, silently, by clicking and from inside the app,
# uninstalls with and without the data.
#
# Usage: scripts/windows-installer.ps1 -Installer path\to\setup.exe

param([Parameter(Mandatory)][string]$Installer)

$ErrorActionPreference = "Stop"
$Installer = (Resolve-Path $Installer).Path
$app = "$env:LOCALAPPDATA\Javal Env"
$data = "$env:LOCALAPPDATA\Javal\Env"
$run = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"

function Step($name) { Write-Host "`n=== $name" -ForegroundColor Cyan }
function Check($what, $ok) {
    if (-not $ok) { throw "failed: $what" }
    Write-Host "ok: $what"
}
function Raw-Path {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment")
    return $key.GetValue("Path", "", "DoNotExpandEnvironmentNames")
}
function Starts-With-Windows { $null -ne (Get-ItemProperty $run).'Javal Env' }
function Install {
    $p = Start-Process $Installer /S -PassThru
    if (-not $p.WaitForExit(120000)) { throw "the installer did not finish" }
    Check "the installer succeeded" ($p.ExitCode -eq 0)
}
# The uninstaller goes on in a copy of itself, so wait for what it does last:
# it takes the start with Windows away after the folder.
function Uninstall {
    Start-Process "$app\uninstall.exe" (@("/S") + $args)
    foreach ($try in 1..120) {
        if (-not (Test-Path $app) -and -not (Starts-With-Windows)) { return }
        Start-Sleep 1
    }
    throw "still there: $(Get-ChildItem $app -Name -ErrorAction SilentlyContinue); starts with Windows: $(Starts-With-Windows)"
}
function Jve {
    & "$app\jve.exe" @args | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "jve $args exited $LASTEXITCODE" }
}
function Process-Id($service) {
    $list = & "$app\jve.exe" services --json | ConvertFrom-Json
    return ($list.services | Where-Object name -eq $service).pid
}

# One with a variable in it, which must stay as it is.
[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true).SetValue(
    "Path", "%USERPROFILE%\my tools;$(Raw-Path)", "ExpandString")
$before = Raw-Path

try {
    Step "Install"
    Install
    Get-ChildItem $app | Format-Table Name, Length | Out-Host
    foreach ($name in "javal-env-app", "javal-envd", "javal-env", "jve", "javal-env-shim", "javal-env-helper") {
        Check "$name.exe is there" (Test-Path "$app\$name.exe")
    }
    Check "jve is a second name of javal-env" (@(fsutil hardlink list "$app\jve.exe").Count -eq 2)
    Check "the commands come first on PATH" ((Raw-Path) -eq "$data\shims;$app;$before")
    Check "it does not start with Windows" (-not (Starts-With-Windows))
    Jve --version

    Step "Start with Windows"
    Jve settings --start-with-windows on
    Check "the entry" ((Get-ItemProperty $run).'Javal Env' -eq "`"$app\javal-env-app.exe`" --tray")
    Jve settings --start-with-windows off
    Check "no entry" (-not (Starts-With-Windows))
    Jve settings --start-with-windows on

    Step "Update while it runs"
    $tray = Start-Process "$app\javal-env-app.exe" --tray -PassThru
    # As an editor keeps it.
    $info = [Diagnostics.ProcessStartInfo]::new("$app\jve.exe", "mcp")
    $info.RedirectStandardInput = $true
    $info.UseShellExecute = $false
    $mcp = [Diagnostics.Process]::Start($info)
    Start-Sleep 5
    Check "the app runs" (-not $tray.HasExited)
    # Its page would run in a web view of its own.
    Check "it opened no window" (-not (Get-CimInstance Win32_Process -Filter "Name='msedgewebview2.exe' AND ParentProcessId=$($tray.Id)"))
    Check "the MCP server runs" (-not $mcp.HasExited)
    Install
    Check "the MCP server still runs" (-not $mcp.HasExited)
    Check "PATH has them once" ((Raw-Path) -eq "$data\shims;$app;$before")
    Check "it still starts with Windows" (Starts-With-Windows)
    Jve daemon start

    Step "Update by clicking"
    Add-Type -Namespace JavalEnv -Name Window -MemberDefinition @"
[DllImport("user32.dll")] public static extern IntPtr GetDlgItem(IntPtr window, int id);
[DllImport("user32.dll")] public static extern bool IsWindowEnabled(IntPtr window);
[DllImport("user32.dll")] public static extern bool PostMessage(IntPtr window, uint message, IntPtr w, IntPtr l);
"@
    $entry = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Javal Env"
    $version = (Get-ItemProperty $entry).DisplayVersion
    Set-ItemProperty $entry DisplayVersion "0.0.1"
    $setup = Start-Process $Installer -PassThru
    # 1 is the button that goes on.
    function Can-Go-On {
        $setup.Refresh()
        $window = $setup.MainWindowHandle
        $window -ne 0 -and [JavalEnv.Window]::IsWindowEnabled([JavalEnv.Window]::GetDlgItem($window, 1))
    }
    foreach ($try in 1..30) { Start-Sleep 1; if (Can-Go-On) { break } }
    Check "it opened its window" (Can-Go-On)
    [JavalEnv.Window]::PostMessage($setup.MainWindowHandle, 0x111, 1, 0) | Out-Null
    # One click is enough: a question in between would wait here.
    foreach ($try in 1..120) {
        Start-Sleep 1
        if ((Get-ItemProperty $entry).DisplayVersion -eq $version -and (Can-Go-On)) { break }
    }
    Check "it updated without a question" ((Get-ItemProperty $entry).DisplayVersion -eq $version)
    Check "it finished" (Can-Go-On)
    Stop-Process $setup
    Check "PATH has them once" ((Raw-Path) -eq "$data\shims;$app;$before")
    Check "it still starts with Windows" (Starts-With-Windows)
    Jve daemon start

    Step "Update from inside"
    # A list of our own says that this installer is a newer version.
    $list = Join-Path $env:TEMP "javal-env-list"
    New-Item -ItemType Directory -Force $list | Out-Null
    Copy-Item $Installer "$list\setup.exe"
    $now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    $reviewed = Get-Content (Join-Path $PSScriptRoot "..\registry\index.json") -Raw | ConvertFrom-Json
    @{
        schema = 1; serial = $now; expires = $now + 86400
        tools = @{ nginx = $reviewed.tools.nginx }
        app = @{
            version = "999.0"; url = "https://env.javal.ge"
            platforms = @{ "windows-x86_64" = @{
                url = "setup.exe"; format = "file"; size = (Get-Item $Installer).Length
                sha256 = (Get-FileHash $Installer -Algorithm SHA256).Hash.ToLower()
            } }
        }
    } | ConvertTo-Json -Depth 20 | Set-Content "$list\index.json"
    $public = & "$app\jve.exe" registry keygen --out "$list\key.hex"
    Jve registry sign "$list\index.json" --key "$list\key.hex"
    New-Item -ItemType Directory -Force "$env:APPDATA\Javal\Env" | Out-Null
    Add-Content "$env:APPDATA\Javal\Env\config.toml" @"

[registry]
url = "file:///$($list -replace '\\', '/')/"
trusted_keys = ["$public"]
"@
    Jve install nginx
    Jve start nginx
    $nginx = Process-Id nginx
    Check "Nginx runs" $nginx
    $tray = Start-Process "$app\javal-env-app.exe" --tray -PassThru
    Start-Sleep 5
    Jve update --install
    foreach ($try in 1..120) {
        Start-Sleep 1
        $opened = Get-Process javal-env-app -ErrorAction SilentlyContinue | Where-Object Id -ne $tray.Id
        # Asked only now, because `jve` would start the service itself.
        if ($opened) { break }
    }
    Check "the old app was closed" $tray.HasExited
    Check "the new app was opened" $opened
    foreach ($try in 1..60) {
        $again = Process-Id nginx
        if ($again -and $again -ne $nginx) { break }
        Start-Sleep 1
    }
    Check "Nginx was started again" ($again -and $again -ne $nginx)
    Check "PATH has them once" ((Raw-Path) -eq "$data\shims;$app;$before")
    Jve stop nginx

    Step "Update by uninstalling first"
    Jve helper install
    # What an installer of an older version runs when the user picks that.
    $p = Start-Process "$app\uninstall.exe" "/S _?=$app" -PassThru
    if (-not $p.WaitForExit(120000)) { throw "the uninstaller did not finish" }
    Check "the app is gone" (-not (Test-Path "$app\javal-env-app.exe"))
    Install
    Check "PATH still has them" ((Raw-Path) -eq "$data\shims;$app;$before")
    Check "the hosts helper stays" (Get-Service JavalEnvHelper -ErrorAction SilentlyContinue)
    Check "it still starts with Windows" (Starts-With-Windows)
    Jve daemon start
    $mcp.Kill()
    $mcp.WaitForExit()

    Step "Uninstall, keeping the data"
    Uninstall
    Check "PATH is as before" ((Raw-Path) -eq $before)
    Check "it does not start with Windows" (-not (Starts-With-Windows))
    Check "the hosts helper is gone" (-not (Get-Service JavalEnvHelper -ErrorAction SilentlyContinue))
    Check "nothing runs" (-not (Get-Process javal-env* -ErrorAction SilentlyContinue))
    Check "the data stays" (Test-Path "$data\shims")

    Step "Uninstall with the data"
    Install
    # As `npm link` makes them.
    $project = Join-Path $env:TEMP "linked project"
    New-Item -ItemType Directory -Force $project | Out-Null
    Set-Content "$project\app.js" "mine"
    New-Item -ItemType Junction "$data\linked" -Target $project | Out-Null
    Uninstall /DELETEAPPDATA
    Check "the data is gone" (-not (Test-Path "$env:LOCALAPPDATA\Javal"))
    Check "the settings are gone" (-not (Test-Path "$env:APPDATA\Javal"))
    Check "the linked project stays" (Test-Path "$project\app.js")
    Write-Host "`nAll checks passed" -ForegroundColor Green
} catch {
    Write-Host "FAIL: $_" -ForegroundColor Red
    Write-Host $_.ScriptStackTrace
    Get-Process javal-env*, jve* -ErrorAction SilentlyContinue | Format-Table Name, Id, Path | Out-Host
    exit 1
}

# End-to-end check of the installer on a throwaway Windows machine: installs,
# updates over a running service in both ways the installer offers, uninstalls
# with and without the data.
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

    Step "Update by uninstalling first"
    Jve helper install
    # What the installer runs when the user picks that.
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

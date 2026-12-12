<#
.SYNOPSIS
  Smoke test for ext4-winfsp-tray.exe: its self-test, the HKCU logon entry toggle
  (--autostart-on/-off), and a real GUI start (window exists and stays
  hidden, a second launch exits at once via the single-instance mutex).

.DESCRIPTION
  No disk or elevation needed.  Note the tray is a GUI-subsystem program, so
  `& exe --selftest` would not wait for it; every run here goes through
  Start-Process -Wait, which does.
#>
param(
    [string]$Bin = (Join-Path $PSScriptRoot '..\target\release')
)
$ErrorActionPreference = 'Stop'
$tray = Join-Path $Bin 'ext4-winfsp-tray.exe'
if (-not (Test-Path $tray)) { throw "missing $tray (run cargo build --release -p ext4-winfsp-tray)" }
$tray = (Resolve-Path $tray).Path
$script:failures = 0

function Assert($cond, $msg) {
    if ($cond) { Write-Host "ok: $msg" } else { Write-Host "FAILED: $msg" -ForegroundColor Red; $script:failures++ }
}
function Run-Tray($argList) {
    $p = Start-Process $tray -ArgumentList $argList -Wait -PassThru
    return $p.ExitCode
}

Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class TrayWindow {
  [DllImport("user32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
  public static extern IntPtr FindWindowW(string cls, string title);
  [DllImport("user32.dll")]
  public static extern bool IsWindowVisible(IntPtr h);
}
"@

$trayProc = $null
try {
    # ---- self-test -----------------------------------------------------------
    $code = Run-Tray '--selftest'
    Assert ($code -eq 0) "--selftest exits 0"
    $result = Join-Path $env:LOCALAPPDATA 'ext4-winfsp\tray-selftest.txt'
    if (-not $env:LOCALAPPDATA) { $result = Join-Path $env:TEMP 'ext4-winfsp-tray-selftest.txt' }
    Assert ((Test-Path $result) -and ((Get-Content $result -Raw) -match '(?m)^OK$')) "self-test report ends OK ($result)"

    # ---- logon autostart toggle ---------------------------------------------
    $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
    $code = Run-Tray '--autostart-on'
    Assert ($code -eq 0) '--autostart-on exits 0'
    $value = (Get-ItemProperty $runKey -ErrorAction SilentlyContinue).'ext4-winfsp-tray'
    Assert ($value -match [regex]::Escape($tray)) "Run entry points at the tray ($value)"
    $code = Run-Tray '--autostart-off'
    Assert ($code -eq 0) '--autostart-off exits 0'
    Assert (-not (Get-ItemProperty $runKey -ErrorAction SilentlyContinue).'ext4-winfsp-tray') 'Run entry removed'

    # ---- a real start ---------------------------------------------------------
    $trayProc = Start-Process $tray -PassThru
    $hwnd = [IntPtr]::Zero
    foreach ($i in 1..50) {
        $hwnd = [TrayWindow]::FindWindowW('ext4-winfspTrayWindow', 'ext4-winfsp tray')
        if ($hwnd -ne [IntPtr]::Zero) { break }
        Start-Sleep -Milliseconds 100
    }
    Assert ($hwnd -ne [IntPtr]::Zero) 'tray window exists'
    if ($hwnd -ne [IntPtr]::Zero) {
        Assert (-not [TrayWindow]::IsWindowVisible($hwnd)) 'tray window is hidden (icon only)'
    }
    Assert (-not $trayProc.HasExited) 'tray stays running'

    $second = Start-Process $tray -PassThru
    Assert ($second.WaitForExit(5000)) 'second instance exits instead of opening another window'
} finally {
    if ($trayProc -and -not $trayProc.HasExited) { Stop-Process -Id $trayProc.Id -Force }
    # Never leave a logon entry pointing at a throwaway build behind.
    $null = Run-Tray '--autostart-off'
}
if ($script:failures -gt 0) { Write-Host "$script:failures check(s) FAILED" -ForegroundColor Red; exit 1 }
Write-Host 'tray test passed'
exit 0

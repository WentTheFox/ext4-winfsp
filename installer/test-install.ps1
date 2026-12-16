<#
.SYNOPSIS
  Silent install -> verify -> silent uninstall -> verify.  Needs an elevated
  shell (CI runners are).  Does not need a spare ext4 disk: the broker path is
  exercised by asking it for the system disk, which it must refuse.
#>
param(
    [Parameter(Mandatory)][string]$Setup
)
$ErrorActionPreference = 'Stop'
$dir = Join-Path $env:ProgramFiles 'ext4-winfsp'
$log = Join-Path $env:RUNNER_TEMP 'ext4-winfsp-install.log'
if (-not $env:RUNNER_TEMP) { $log = Join-Path $env:TEMP 'ext4-winfsp-install.log' }

function Assert($cond, $msg) { if (-not $cond) { throw "FAILED: $msg" } else { Write-Host "ok: $msg" } }

# Inno's uninstaller hands over to a temporary copy of itself (_unin*.tmp),
# which deletes the files and only then does its last steps (PATH, registry).
# The process we started has exited by then, so wait for the copy as well.
function Wait-UninstallDone($Seconds) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Process -Name '_unin*', 'unins*' -ErrorAction SilentlyContinue) -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 500
    }
}

# Run a program and wait for *it* (not its descendants, which is what
# Start-Process -Wait does) with a time limit; on a hang, say what is running.
function Invoke-Timed($File, $Arguments, $Seconds, $Label) {
    $proc = Start-Process $File -ArgumentList $Arguments -PassThru
    if (-not $proc.WaitForExit($Seconds * 1000)) {
        Write-Host "--- $Label did not finish in $Seconds s; processes:"
        Get-CimInstance Win32_Process |
            Where-Object { $_.Name -match 'unins|_iu|_unin|setup|msiexec|ext4-winfsp|sc\.exe' } |
            ForEach-Object { Write-Host ("  {0} {1} {2}" -f $_.ProcessId, $_.Name, $_.CommandLine) }
        foreach ($f in $log, "$log.uninstall") {
            if (Test-Path $f) { Write-Host "--- tail of $f"; Get-Content $f -Tail 40 }
        }
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
        throw "FAILED: $Label hung"
    }
    return $proc.ExitCode
}

Write-Host '--- install'
$code = Invoke-Timed $Setup @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/LOG=$log") 300 'install'
if ($code -ne 0) { Get-Content $log -Tail 40; throw "installer exit code $code" }

Assert (Test-Path "$dir\ext4-winfsp.exe") 'ext4-winfsp.exe installed'
Assert (Test-Path "$dir\ext4-winfsp-broker.exe") 'ext4-winfsp-broker.exe installed'
Assert (Test-Path "$dir\ext4-winfsp-tray.exe") 'ext4-winfsp-tray.exe installed'
Assert (Test-Path "$dir\winfsp-x64.dll") 'winfsp-x64.dll installed next to ext4-winfsp.exe (PATH has no WinFsp bin)'
Assert (Test-Path "$dir\ext4-winfsp.ico") 'tray icon installed'
# The tray is a GUI program: Start-Process -Wait is what actually waits.
$traySelf = Start-Process "$dir\ext4-winfsp-tray.exe" -ArgumentList '--selftest' -Wait -PassThru
Assert ($traySelf.ExitCode -eq 0) 'installed tray passes its self-test'
Assert (Test-Path "$dir\LICENSE") 'LICENSE installed'
Assert (Test-Path "$dir\NOTICE.txt") 'NOTICE installed'
Assert (Test-Path 'HKLM:\SOFTWARE\WOW6432Node\WinFsp') 'WinFsp present'
$winfsp = Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\WinFsp' -ErrorAction SilentlyContinue
Assert ($winfsp.MountUseMountmgrFromFSD -eq 1) 'WinFsp mounts drive letters through the Mount Manager'

$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
Assert ($machinePath -split ';' -contains $dir) 'install dir is on the machine PATH'

$svc = Get-Service ext4-winfsp-broker -ErrorAction SilentlyContinue
Assert ($null -ne $svc) 'broker service registered'
$svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
Assert ((Get-Service ext4-winfsp-broker).Status -eq 'Running') 'broker service running'

$v = & "$dir\ext4-winfsp.exe" --version
Assert ($LASTEXITCODE -eq 0 -and $v -match 'ext4-winfsp') "ext4-winfsp runs ($v)"

# The broker must answer and must refuse the disk holding Windows.
$sysDisk = (Get-Partition -DriveLetter $env:SystemDrive[0]).DiskNumber
$out = & "$dir\ext4-winfsp.exe" info --disk $sysDisk --partition 1 --broker 2>&1 | Out-String
Assert ($out -match 'system volume') "broker refuses the system disk ($($out.Trim()))"

Write-Host '--- uninstall'
$unins = Get-ChildItem "$dir\unins*.exe" | Select-Object -First 1
Assert ($null -ne $unins) 'uninstaller present'
$code = Invoke-Timed $unins.FullName @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/LOG=$log.uninstall") 180 'uninstall'
Assert ($code -eq 0) 'uninstaller exit code 0'
Wait-UninstallDone 120

Assert (-not (Test-Path "$dir\ext4-winfsp.exe")) 'ext4-winfsp.exe removed'
Assert (-not (Test-Path "$dir\ext4-winfsp-tray.exe")) 'ext4-winfsp-tray.exe removed'
Assert ($null -eq (Get-Service ext4-winfsp-broker -ErrorAction SilentlyContinue)) 'broker service removed'
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
Assert (-not ($machinePath -split ';' -contains $dir)) 'install dir removed from PATH'
Assert (Test-Path 'HKLM:\SOFTWARE\WOW6432Node\WinFsp') 'WinFsp left in place (other software may use it)'

# Second cycle: a silent uninstall that opts in to removing WinFsp as well.
Write-Host '--- reinstall, then uninstall with /REMOVEWINFSP'
$code = Invoke-Timed $Setup @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/LOG=$log") 300 'reinstall'
Assert ($code -eq 0) 'reinstall over an existing WinFsp succeeds'
Assert (Test-Path "$dir\ext4-winfsp.exe") 'ext4-winfsp.exe reinstalled'
$unins = Get-ChildItem "$dir\unins*.exe" | Select-Object -First 1
$code = Invoke-Timed $unins.FullName @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/REMOVEWINFSP', "/LOG=$log.uninstall") 300 'uninstall with /REMOVEWINFSP'
Assert ($code -eq 0) 'uninstaller with /REMOVEWINFSP exit code 0'
Wait-UninstallDone 180
Assert (-not (Test-Path "$dir\ext4-winfsp.exe")) 'ext4-winfsp.exe removed (second cycle)'
Assert (-not (Test-Path 'HKLM:\SOFTWARE\WOW6432Node\WinFsp')) 'WinFsp removed on request'
Write-Host 'installer test passed'
# The script reached its end, so every Assert passed; do not let the exit code of
# an earlier native command (the broker refusal check exits non-zero on purpose)
# become the exit code of the whole script.
exit 0

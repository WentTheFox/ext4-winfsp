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
$dir = Join-Path $env:ProgramFiles 'ext4win'
$log = Join-Path $env:RUNNER_TEMP 'ext4win-install.log'
if (-not $env:RUNNER_TEMP) { $log = Join-Path $env:TEMP 'ext4win-install.log' }

function Assert($cond, $msg) { if (-not $cond) { throw "FAILED: $msg" } else { Write-Host "ok: $msg" } }

Write-Host '--- install'
$p = Start-Process $Setup -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/LOG=$log" -Wait -PassThru
if ($p.ExitCode -ne 0) { Get-Content $log -Tail 40; throw "installer exit code $($p.ExitCode)" }

Assert (Test-Path "$dir\ext4win.exe") 'ext4win.exe installed'
Assert (Test-Path "$dir\ext4win-broker.exe") 'ext4win-broker.exe installed'
Assert (Test-Path "$dir\LICENSE") 'LICENSE installed'
Assert (Test-Path "$dir\NOTICE.txt") 'NOTICE installed'
Assert (Test-Path 'HKLM:\SOFTWARE\WOW6432Node\WinFsp') 'WinFsp present'

$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
Assert ($machinePath -split ';' -contains $dir) 'install dir is on the machine PATH'

$svc = Get-Service ext4win-broker -ErrorAction SilentlyContinue
Assert ($null -ne $svc) 'broker service registered'
$svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
Assert ((Get-Service ext4win-broker).Status -eq 'Running') 'broker service running'

$v = & "$dir\ext4win.exe" --version
Assert ($LASTEXITCODE -eq 0 -and $v -match 'ext4win') "ext4win runs ($v)"

# The broker must answer and must refuse the disk holding Windows.
$sysDisk = (Get-Partition -DriveLetter $env:SystemDrive[0]).DiskNumber
$out = & "$dir\ext4win.exe" info --disk $sysDisk --partition 1 --broker 2>&1 | Out-String
Assert ($out -match 'system volume') "broker refuses the system disk ($($out.Trim()))"

Write-Host '--- uninstall'
$unins = Get-ChildItem "$dir\unins*.exe" | Select-Object -First 1
Assert ($null -ne $unins) 'uninstaller present'
$p = Start-Process $unins.FullName -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait -PassThru
Assert ($p.ExitCode -eq 0) 'uninstaller exit code 0'
# The uninstaller re-launches itself from a temp copy; give it a moment to finish.
$deadline = (Get-Date).AddSeconds(60)
while ((Test-Path "$dir\ext4win.exe") -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 500 }

Assert (-not (Test-Path "$dir\ext4win.exe")) 'ext4win.exe removed'
Assert ($null -eq (Get-Service ext4win-broker -ErrorAction SilentlyContinue)) 'broker service removed'
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
Assert (-not ($machinePath -split ';' -contains $dir)) 'install dir removed from PATH'
Assert (Test-Path 'HKLM:\SOFTWARE\WOW6432Node\WinFsp') 'WinFsp left in place (other software may use it)'

# Second cycle: a silent uninstall that opts in to removing WinFsp as well.
Write-Host '--- reinstall, then uninstall with /REMOVEWINFSP'
$p = Start-Process $Setup -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/LOG=$log" -Wait -PassThru
Assert ($p.ExitCode -eq 0) 'reinstall over an existing WinFsp succeeds'
Assert (Test-Path "$dir\ext4win.exe") 'ext4win.exe reinstalled'
$unins = Get-ChildItem "$dir\unins*.exe" | Select-Object -First 1
$p = Start-Process $unins.FullName -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/REMOVEWINFSP' -Wait -PassThru
Assert ($p.ExitCode -eq 0) 'uninstaller with /REMOVEWINFSP exit code 0'
$deadline = (Get-Date).AddSeconds(120)
while (((Test-Path "$dir\ext4win.exe") -or (Test-Path 'HKLM:\SOFTWARE\WOW6432Node\WinFsp')) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 500 }
Assert (-not (Test-Path "$dir\ext4win.exe")) 'ext4win.exe removed (second cycle)'
Assert (-not (Test-Path 'HKLM:\SOFTWARE\WOW6432Node\WinFsp')) 'WinFsp removed on request'
Write-Host 'installer test passed'

<#
.SYNOPSIS
  End-to-end test of ext4-winfsp-broker against a real (virtual) Windows disk.

.DESCRIPTION
  Needs an elevated PowerShell and WinFsp.  Creates a 400 MB VHD with two
  partitions -- an ext4 filesystem (tests/images/bench.img.gz) and a RAW one --
  starts the broker in the foreground, and checks what it grants and refuses:

    * read-only access to the ext4 partition works, and a mount can read it
    * the RAW partition is refused (not an ext filesystem)
    * the system disk is refused
    * read/write is refused until the volume's UUID is trusted, then works,
      and a file written through the mount reads back
    * a granted handle is confined to its partition (no reads past its end,
      no writes through a read-only handle)
    * the decisions appear in the Application event log

  Nothing on a real disk is touched: only the VHD.
#>
param(
    [string]$Bin = (Join-Path $PSScriptRoot '..\target\release'),
    [string]$Image = (Join-Path $PSScriptRoot '..\tests\images\bench.img.gz')
)
$ErrorActionPreference = 'Stop'
$Bin = (Resolve-Path $Bin).Path
$Image = (Resolve-Path $Image).Path
$ext4Winfsp = Join-Path $Bin 'ext4-winfsp.exe'
$broker = Join-Path $Bin 'ext4-winfsp-broker.exe'
$work = Join-Path $env:TEMP "ext4-winfsp-broker-test-$PID"
$vhd = Join-Path $work 'disk.vhd'
$script:failures = 0

function Assert($cond, $msg) {
    if ($cond) { Write-Host "ok: $msg" } else { Write-Host "FAILED: $msg" -ForegroundColor Red; $script:failures++ }
}
function Invoke-DiskPart($text) {
    $f = Join-Path $work 'dp.txt'
    Set-Content $f $text
    $out = & diskpart.exe /s $f 2>&1
    if ($LASTEXITCODE -ne 0) { throw "diskpart failed:`n$out" }
    $out
}
# Run a command and return @{code; text}, never throwing on a non-zero exit.
function Run($exe, $argList) {
    $psi = New-Object Diagnostics.ProcessStartInfo $exe
    $psi.Arguments = (@($argList) | ForEach-Object { '"' + ($_ -replace '"', '\"') + '"' }) -join ' '
    $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true; $psi.UseShellExecute = $false
    $p = [Diagnostics.Process]::Start($psi)
    $out = $p.StandardOutput.ReadToEndAsync(); $err = $p.StandardError.ReadToEndAsync()
    if (-not $p.WaitForExit(60000)) { $p.Kill(); return @{ code = -1; text = 'timed out' } }
    @{ code = $p.ExitCode; text = ($out.Result + $err.Result) }
}
# Speak the broker protocol directly, returning the whole reply (LIST is
# multi-line; the broker hangs up after it, so ReadToEnd terminates).
function AskAll($line) {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream '.', 'ext4-winfsp-broker', 'InOut'
    $pipe.Connect(5000)
    $bytes = [Text.Encoding]::ASCII.GetBytes("$line`n")
    $pipe.Write($bytes, 0, $bytes.Length); $pipe.Flush()
    $sr = New-Object IO.StreamReader $pipe
    $reply = $sr.ReadToEnd()
    $pipe.Dispose()
    $reply
}
function Ask($line) {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream '.', 'ext4-winfsp-broker', 'InOut'
    $pipe.Connect(5000)
    $bytes = [Text.Encoding]::ASCII.GetBytes("$line`n")
    $pipe.Write($bytes, 0, $bytes.Length); $pipe.Flush()
    $sr = New-Object IO.StreamReader $pipe
    $reply = $null
    try { $reply = $sr.ReadLine() } catch { }
    $pipe.Dispose()
    $reply
}

New-Item -ItemType Directory -Force $work | Out-Null
$brokerProc = $null
try {
    # ---- a virtual disk with an ext4 partition and a RAW one ----------------
    Write-Host '--- creating the virtual disk'
    Invoke-DiskPart "create vdisk file=`"$vhd`" maximum=400 type=fixed`nselect vdisk file=`"$vhd`"`nattach vdisk`nconvert gpt`ncreate partition primary size=260`ncreate partition primary size=100" | Out-Null
    $disk = (Get-DiskImage -ImagePath $vhd | Get-Disk)
    $n = $disk.Number
    Write-Host "virtual disk is disk $n"
    # Keep Windows from assigning letters or offering to format the partitions.
    Get-Partition -DiskNumber $n | ForEach-Object {
        foreach ($ap in $_.AccessPaths) { if ($ap -match '^[A-Z]:\\$') { Remove-PartitionAccessPath -DiskNumber $n -PartitionNumber $_.PartitionNumber -AccessPath $ap -ErrorAction SilentlyContinue } }
    }
    # The disk also gets a reserved partition; pick ours by size.
    $all = @(Get-Partition -DiskNumber $n)
    $big = @($all | Where-Object { $_.Size -ge 250MB -and $_.Size -le 270MB })
    $small = @($all | Where-Object { $_.Size -ge 90MB -and $_.Size -le 110MB })
    Assert ($big.Count -eq 1 -and $small.Count -eq 1) ("the virtual disk has the 260 MB and 100 MB partitions (found: " + (($all | ForEach-Object { "$($_.PartitionNumber)=$([int]($_.Size/1MB))MB" }) -join ', ') + ')')
    $p1 = $big[0].PartitionNumber; $p2 = $small[0].PartitionNumber

    # ---- put the ext4 image into partition 1 --------------------------------
    Write-Host '--- writing the ext4 image into partition 1'
    Add-Type @"
using System; using System.Runtime.InteropServices; using Microsoft.Win32.SafeHandles;
public static class RawDev {
  [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
  public static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sa, uint disp, uint flags, IntPtr tmpl);
  [DllImport("kernel32.dll", SetLastError=true)]
  public static extern bool WriteFile(SafeFileHandle h, byte[] buf, uint n, out uint written, IntPtr ov);
}
"@
    $dev = "\\?\GLOBALROOT\Device\Harddisk$n\Partition$p1"
    $h = [RawDev]::CreateFileW($dev, 0x40000000, 3, [IntPtr]::Zero, 3, 0, [IntPtr]::Zero)
    if ($h.IsInvalid) { throw "cannot open $dev for writing: error $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }
    $gz = New-Object IO.Compression.GZipStream ([IO.File]::OpenRead($Image)), ([IO.Compression.CompressionMode]::Decompress)
    $chunk = New-Object byte[] 1MB
    while (($got = $gz.Read($chunk, 0, $chunk.Length)) -gt 0) {
        while ($got -lt $chunk.Length -and ($more = $gz.Read($chunk, $got, $chunk.Length - $got)) -gt 0) { $got += $more }
        $len = [uint32]([Math]::Ceiling($got / 512) * 512)   # sector multiple
        $written = [uint32]0
        if (-not [RawDev]::WriteFile($h, $chunk, $len, [ref]$written, [IntPtr]::Zero)) {
            throw "write to $dev failed: error $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
        }
    }
    $gz.Dispose(); $h.Dispose()

    # ---- the broker ---------------------------------------------------------
    $env:ProgramData = Join-Path $work 'ProgramData'   # keep the trust list out of the real one
    New-Item -ItemType Directory -Force $env:ProgramData | Out-Null
    $brokerProc = Start-Process $broker -PassThru -WindowStyle Hidden
    foreach ($i in 1..50) { if (Test-Path '\\.\pipe\ext4-winfsp-broker') { break }; Start-Sleep -Milliseconds 100 }
    Assert (Test-Path '\\.\pipe\ext4-winfsp-broker') 'the broker is listening'

    Write-Host '--- refusals'
    $r = Ask "OPEN $n $p2 ro"
    Assert ($r -match '^ERR .*ext2/3/4') "the RAW partition is refused ($r)"
    $r = Ask "OPEN $n $p2 rw"
    Assert ($r -match '^ERR') 'the RAW partition is refused for read/write too'
    $sysDisk = (Get-Partition -DriveLetter ($env:SystemDrive[0])).DiskNumber
    $r = Ask "OPEN $sysDisk 1 ro"
    Assert ($r -match '^ERR .*system volume') "the system disk is refused ($r)"
    foreach ($bad in 'OPEN', 'OPEN x 1 ro', "OPEN $n 1 rwx", 'HELLO', "OPEN $n 1 ro; dir") {
        Assert ((Ask $bad) -match '^ERR') "malformed request refused: $bad"
    }
    $r = Ask "OPEN $n $p1 rw"
    Assert ($r -match '^ERR .*not enabled.*trust') "read/write is refused before the volume is trusted ($r)"

    Write-Host '--- LIST (what the tray scans)'
    $r = Ask "OPEN $n $p1 ro"
    Assert ($r -match '^OK ') "read-only grant used to learn the UUID ($r)"
    $null = $r -match '^OK (\d+) (\d+) ([0-9a-f-]{36})(?: ([0-9a-f-]+))?$'
    $uuid = $Matches[3]
    $r = AskAll 'LIST'
    Assert ($r -match '(?m)^OK\r?$') 'LIST starts with OK'
    Assert ($r -match "(?m)^VOL $n $p1 \d+ $uuid [0-9a-f-]+ 0(\s|\r?$)") "LIST includes the ext partition, untrusted ($r)"
    Assert ($r -notmatch "(?m)^VOL $n $p2 ") 'LIST excludes the RAW partition'
    Assert ($r -notmatch "(?m)^VOL $sysDisk ") 'LIST excludes the system disk'

    Write-Host '--- read-only grant, and what the handle can do'
    $r = Ask "OPEN $n $p1 ro"
    Assert ($r -match '^OK (\d+) (\d+) ([0-9a-f-]{36})(?: ([0-9a-f-]+))?$') "read-only is granted ($r)"
    $null = $r -match '^OK (\d+) (\d+) ([0-9a-f-]{36})(?: ([0-9a-f-]+))?$'
    $handleValue = [int64]$Matches[1]; $length = [int64]$Matches[2]; $uuid = $Matches[3]
    Assert ($length -ge 260MB - 2MB -and $length -le 260MB) "the reply carries the partition length ($length bytes)"
    # Fourth token: the presented label as hex (ext label, else GPT name).
    Assert ($Matches[4] -match '^[0-9a-f]+$') "the reply carries the presented label ($($Matches[4]))"
    $sh = New-Object Microsoft.Win32.SafeHandles.SafeFileHandle ([IntPtr]$handleValue), $true
    $fs = New-Object IO.FileStream $sh, 'Read', 4096, $false
    # Raw device handles take sector-aligned offsets and sizes.
    $buf = New-Object byte[] 4096
    $fs.Seek(0, 'Begin') | Out-Null
    Assert ($fs.Read($buf, 0, 4096) -eq 4096) 'the handle reads the start of the partition'
    Assert ($buf[1024 + 0x38] -eq 0x53 -and $buf[1024 + 0x39] -eq 0xEF) 'the first block holds an ext superblock'
    $fs.Seek($length - 4096, 'Begin') | Out-Null
    Assert ($fs.Read($buf, 0, 4096) -eq 4096) 'it can read the last block of the partition'
    $past = $false
    try { $fs.Seek($length, 'Begin') | Out-Null; $past = ($fs.Read($buf, 0, 4096) -gt 0) } catch { $past = $false }
    Assert (-not $past) 'it cannot read past the end of the partition'
    $past = $false
    try { $fs.Seek($length + 1MB, 'Begin') | Out-Null; $past = ($fs.Read($buf, 0, 4096) -gt 0) } catch { $past = $false }
    Assert (-not $past) 'nor a megabyte beyond it'
    $fs.Dispose()

    # A read-only handle cannot write.
    $r = Ask "OPEN $n $p1 ro"; $null = $r -match '^OK (\d+)'
    $sh = New-Object Microsoft.Win32.SafeHandles.SafeFileHandle ([IntPtr][int64]$Matches[1]), $true
    $wrote = $true
    try { $w = New-Object IO.FileStream $sh, 'Write', 4096, $false; $w.Write((New-Object byte[] 4096), 0, 4096); $w.Flush(); $w.Dispose() } catch { $wrote = $false }
    Assert (-not $wrote) 'a read-only handle cannot write'

    Write-Host '--- a mount through the broker'
    $info = Run $ext4Winfsp @('info', '--disk', $n, '--partition', $p1, '--broker')
    Assert ($info.code -eq 0 -and $info.text -match 'block size:\s+4096') 'ext4-winfsp info reads the volume through the broker'

    Write-Host '--- read/write needs trust'
    $t = Run $broker @('trust', $uuid)
    Assert ($t.code -eq 0) "trust $uuid"
    $list = Run $broker @('trusted')
    Assert ($list.text -match $uuid) 'the volume is listed as trusted'
    $acl = (Get-Acl (Join-Path $env:ProgramData 'ext4-winfsp\rw-allowed.txt')).Access | Where-Object { $_.FileSystemRights -match 'Write|Modify|FullControl' } | ForEach-Object { $_.IdentityReference.Value }
    Assert (-not ($acl | Where-Object { $_ -match 'Users|Everyone|Authenticated' })) "only administrators can change the trust list ($($acl -join ', '))"
    $r = Ask "OPEN $n $p1 rw"
    Assert ($r -match '^OK ') "read/write is granted once trusted ($r)"
    $r = AskAll 'LIST'
    Assert ($r -match "(?m)^VOL $n $p1 \d+ $uuid [0-9a-f-]+ 1(\s|\r?$)") "LIST marks the volume trusted ($r)"

    Write-Host '--- a read/write mount: write a file, unmount, read it back'
    $mp = Start-Process $ext4Winfsp -ArgumentList 'mount', '--disk', $n, '--partition', $p1, '--broker', 'T:', '-vv' -PassThru -WindowStyle Hidden -RedirectStandardError (Join-Path $work 'rw-mount.err')
    foreach ($i in 1..30) { if (Test-Path 'T:\') { break }; Start-Sleep -Milliseconds 500 }
    Assert (Test-Path 'T:\') 'the trusted volume mounts read/write through the broker'
    $payload = 'written through the broker ' + [guid]::NewGuid()
    Set-Content -Path 'T:\hello.txt' -Value $payload
    Assert ((Get-Content 'T:\hello.txt' -Raw).Trim() -eq $payload) 'the file reads back inside the same mount'
    $null = Run $ext4Winfsp @('unmount', $mp.Id)
    [void]$mp.WaitForExit(30000)
    Assert $mp.HasExited 'the mount stops cleanly'
    Write-Host ('rw mount log (warnings and errors): ' + ((Get-Content (Join-Path $work 'rw-mount.err') -ErrorAction SilentlyContinue | Where-Object { $_ -match 'WARN|ERROR' }) -join ' || '))
    $verdict = Run $ext4Winfsp @('info', '--disk', $n, '--partition', $p1, '--broker')
    Write-Host ('after the read/write mount: ' + (($verdict.text -split "`n" | Where-Object { $_ -match 'verdict|state|recover|journal|features|errors' }) -join ' | '))
    $null = Run $broker @('untrust', $uuid)
    Assert ((Ask "OPEN $n $p1 rw") -match '^ERR') 'read/write is refused again after untrust'
    Start-Sleep -Seconds 2
    $errFile = Join-Path $work 'remount.err'
    $mp = Start-Process $ext4Winfsp -ArgumentList 'mount', '--disk', $n, '--partition', $p1, '--broker', 'T:', '--ro', '-vv' -PassThru -WindowStyle Hidden -RedirectStandardError $errFile
    foreach ($i in 1..40) { if (Test-Path 'T:\') { break }; Start-Sleep -Milliseconds 500 }
    Assert (Test-Path 'T:\') 'the volume mounts again read-only'
    if (-not (Test-Path 'T:\')) { Write-Host "remount output: $(Get-Content $errFile -Raw)" }
    else { Write-Host ('remounted; root holds: ' + ((Get-ChildItem 'T:\' -Force | ForEach-Object Name) -join ', ')) }
    $back = if (Test-Path 'T:\hello.txt') { (Get-Content 'T:\hello.txt' -Raw).Trim() } else { '' }
    Assert ($back -eq $payload) 'the file written earlier reads back after a remount'
    $denied = $false
    try { Set-Content -Path 'T:\denied.txt' -Value 'x' -ErrorAction Stop } catch { $denied = $true }
    Assert $denied 'a write to a read-only mount fails'
    $null = Run $ext4Winfsp @('unmount', $mp.Id)
    [void]$mp.WaitForExit(30000)

    Write-Host '--- the event log'
    Start-Sleep -Milliseconds 500
    $events = @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = 'ext4-winfsp-broker' } -MaxEvents 50 -ErrorAction SilentlyContinue)
    Assert ($events.Count -gt 0) "the broker logs to the Application event log ($($events.Count) events)"
    Assert (($events | Where-Object { $_.Message -match 'refused' }).Count -gt 0) 'refusals are logged'
    Assert (($events | Where-Object { $_.Message -match 'granted' }).Count -gt 0) 'grants are logged'
}
finally {
    if ($brokerProc -and -not $brokerProc.HasExited) { Stop-Process -Id $brokerProc.Id -Force }
    Get-Process ext4-winfsp -ErrorAction SilentlyContinue | Stop-Process -Force
    if (Test-Path $vhd) {
        try { Dismount-DiskImage -ImagePath $vhd -ErrorAction Stop | Out-Null } catch { Write-Host "could not detach the virtual disk: $_" }
    }
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
if ($script:failures -gt 0) { Write-Host "$script:failures check(s) FAILED" -ForegroundColor Red; exit 1 }
Write-Host 'broker test passed'
exit 0

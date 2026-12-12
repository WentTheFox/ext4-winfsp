<#
.SYNOPSIS
  End-to-end test of symlinks and awkward names through a real mount.

.DESCRIPTION
  Mounts a copy of tests/images/bench.img.gz read/write on a free drive letter
  and, from the Windows side, creates links and files whose names Windows
  treats specially, then checks they behave as they should:

    * relative file links and directory links open and list
    * a chain of links (link -> link -> folder) is a folder, and lists
    * a link through a link in the middle of its path works
    * an absolute link in the volume is placed by the volume's own /etc/fstab
      (a bind mount decides where /mnt/x really is)
    * names Windows reserves (CON, NUL.txt, COM1, a trailing dot or space,
      * ? : " < > | and a backslash look-alike) are created, listed, and
      read back byte for byte, and the real device is not opened instead

  Needs symlink rights (an administrator, or Developer Mode) and WinFsp.
  Only a temporary copy of the image is touched.
#>
param(
    [string]$Bin = (Join-Path $PSScriptRoot '..\target\release'),
    [string]$Image = (Join-Path $PSScriptRoot '..\tests\images\bench.img.gz')
)
$ErrorActionPreference = 'Stop'
$Bin = (Resolve-Path $Bin).Path
$Image = (Resolve-Path $Image).Path
$ext4Winfsp = Join-Path $Bin 'ext4-winfsp.exe'
$work = Join-Path $env:TEMP "ext4-winfsp-links-test-$PID"
$img = Join-Path $work 'links.img'
$script:failures = 0
$bs = [string][char]92

function Assert($cond, $msg) {
    if ($cond) { Write-Host "ok: $msg" } else { Write-Host "FAILED: $msg" -ForegroundColor Red; $script:failures++ }
}
# The name of a file as Windows sees it, made of the private-use code point
# that stands for an illegal character: U+F000 plus the character's code.
function Esc($ch) { [string][char](0xF000 + [int][char]$ch) }
function Long($drive, $rel) { "\\?\$drive$bs$rel" }
# mklink keeps a relative target as written (New-Item resolves it against the
# current directory and fails).
function New-Link($path, $target, [switch]$Dir) {
    $flag = if ($Dir) { '/D' } else { '' }
    $o = cmd.exe /c "mklink $flag `"$path`" `"$target`" 2>&1"
    if ($LASTEXITCODE -ne 0) { throw "mklink failed for ${path}: $o" }
}
function Read-Text($path) {
    try { [IO.File]::ReadAllText($path) } catch { $null }
}

New-Item -ItemType Directory -Force $work | Out-Null
$letter = $null
foreach ($c in 'R', 'S', 'T', 'U', 'V', 'W') {
    if (-not (Test-Path "${c}:$bs")) { $letter = $c; break }
}
if (-not $letter) { throw 'no free drive letter' }
$d = "${letter}:"
$mp = $null
try {
    # Unpack the image.
    $in = [IO.File]::OpenRead($Image)
    $gz = New-Object IO.Compression.GZipStream($in, [IO.Compression.CompressionMode]::Decompress)
    $out = [IO.File]::Create($img)
    $gz.CopyTo($out); $out.Dispose(); $gz.Dispose(); $in.Dispose()

    $mp = Start-Process $ext4Winfsp -ArgumentList 'mount', $img, $d, '-vv' -PassThru -WindowStyle Hidden -RedirectStandardError (Join-Path $work 'mount.err')
    foreach ($i in 1..100) { if (Test-Path "$d$bs") { break }; Start-Sleep -Milliseconds 100 }
    Assert (Test-Path "$d$bs") "the image mounts on $d"
    if (-not (Test-Path "$d$bs")) { Write-Host (Get-Content (Join-Path $work 'mount.err') -Raw); throw 'mount failed' }

    $root = "$d$bs"
    Write-Host '--- relative links and link chains'
    New-Item -ItemType Directory "$d${bs}real${bs}sub" | Out-Null
    [IO.File]::WriteAllText("$d${bs}real${bs}sub${bs}hello.txt", 'hello through links')
    New-Item -ItemType Directory "$d${bs}links" | Out-Null
    # links/file -> ../real/sub/hello.txt
    New-Link "$d${bs}links${bs}file" "..${bs}real${bs}sub${bs}hello.txt"
    # links/dir -> ../real/sub
    New-Link "$d${bs}links${bs}dir" "..${bs}real${bs}sub" -Dir
    # links/chain1 -> chain2 -> dir -> ../real/sub
    New-Link "$d${bs}links${bs}chain2" 'dir' -Dir
    New-Link "$d${bs}links${bs}chain1" 'chain2' -Dir
    # A link in the middle of a path: links/viadir/ is the real folder.
    New-Link "$d${bs}links${bs}viachain" "chain1${bs}hello.txt"

    Assert ((Read-Text "$d${bs}links${bs}file") -eq 'hello through links') 'a relative file link opens'
    Assert ((Get-Item "$d${bs}links${bs}dir").PSIsContainer) 'a directory link is a folder'
    Assert ((Get-ChildItem "$d${bs}links${bs}dir" | ForEach-Object Name) -contains 'hello.txt') 'a directory link lists the folder it points at'
    Assert ((Get-Item "$d${bs}links${bs}chain1").PSIsContainer) 'a link to a link to a folder is a folder'
    Assert ((Get-ChildItem "$d${bs}links${bs}chain1" | ForEach-Object Name) -contains 'hello.txt') 'a chain of links lists the folder at its end'
    Assert ((Read-Text "$d${bs}links${bs}chain1${bs}hello.txt") -eq 'hello through links') 'a file opens through a chain of links'
    Assert ((Read-Text "$d${bs}links${bs}viachain") -eq 'hello through links') 'a file link whose path crosses a chain opens'

    Write-Host '--- loops do not hang'
    New-Link "$d${bs}links${bs}loopa" 'loopb'
    New-Link "$d${bs}links${bs}loopb" 'loopa'
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $item = Get-ChildItem "$d${bs}links" | Where-Object Name -eq 'loopa'
    Assert ($item -and -not $item.PSIsContainer -and $sw.Elapsed.TotalSeconds -lt 10) 'a loop of links lists as a file without hanging'

    Write-Host '--- absolute links placed by /etc/fstab'
    New-Item -ItemType Directory "$d${bs}etc" | Out-Null
    New-Item -ItemType Directory "$d${bs}srv${bs}data" -Force | Out-Null
    [IO.File]::WriteAllText("$d${bs}srv${bs}data${bs}where.txt", 'bind source')
    New-Item -ItemType Directory "$d${bs}mnt${bs}x" -Force | Out-Null
    [IO.File]::WriteAllText("$d${bs}mnt${bs}x${bs}where.txt", 'under the mount point')
    [IO.File]::WriteAllText("$d${bs}etc${bs}fstab", "/srv/data /mnt/x none bind 0 0`n")
    [IO.File]::WriteAllText("$d${bs}plain.txt", 'plain')
    # Absolute links are made on a throwaway mount of the same image below,
    # because the fstab is read when a volume is mounted.
    New-Link "$d${bs}abs-bind" "$d${bs}mnt${bs}x${bs}where.txt"
    New-Link "$d${bs}abs-plain" "$d${bs}plain.txt"

    Write-Host '--- awkward names, created from Windows'
    $names = [ordered]@{
        'CON'          = 'con'
        'NUL.txt'      = 'nul dot txt'
        'COM1'         = 'com1'
        'aux.log'      = 'aux log'
        ('a' + (Esc '*') + 'b')   = 'star'
        ('q' + (Esc '?'))         = 'question'
        ('c' + (Esc ':') + 'd')   = 'colon'
        ('lt' + (Esc '<') + 'gt' + (Esc '>')) = 'angles'
        ('pipe' + (Esc '|'))      = 'pipe'
        ('quote' + (Esc '"'))     = 'quote'
        ('back' + (Esc '\') + 'slash') = 'backslash'
        ('trail' + (Esc '.'))     = 'trailing dot'
        ('space' + (Esc ' '))     = 'trailing space'
    }
    $made = 0
    foreach ($n in $names.Keys) {
        try { [IO.File]::WriteAllText((Long $d $n), $names[$n]); $made++ } catch { Write-Host "could not create '$n': $_" }
    }
    Assert ($made -eq $names.Count) "all $($names.Count) awkward names can be created"
    $listed = [IO.Directory]::GetFileSystemEntries("\\?\$d$bs") | ForEach-Object { [IO.Path]::GetFileName($_) }
    # A Windows name that is a device name is listed with its first letter
    # escaped, so the real file opens on ordinary paths; the plain name still
    # reaches it through a \?\ path.
    function Shown($n) {
        if ($n -match '^(?i)(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(\.|$)') { (Esc $n[0]) + $n.Substring(1) } else { $n }
    }
    foreach ($n in $names.Keys) {
        Assert ($listed -contains (Shown $n)) ("listed: " + (($n.ToCharArray() | ForEach-Object { '{0:X}' -f [int]$_ }) -join ' '))
        Assert ((Read-Text (Long $d $n)) -eq $names[$n]) ("reads back: " + (($n.ToCharArray() | ForEach-Object { '{0:X}' -f [int]$_ }) -join ' '))
    }
    Assert (-not (Test-Path "\\?\$d${bs}NUL")) 'the real device NUL is not mistaken for a file on the volume'

    Write-Host '--- a letter-like folder name and look-alike names stay apart'
    [IO.Directory]::CreateDirectory((Long $d 'C')) | Out-Null
    [IO.File]::WriteAllText((Long $d "C${bs}f.txt"), 'in C')
    [IO.File]::WriteAllText((Long $d ('x' + [char]0x13A)), 'look-alike of colon')
    [IO.File]::WriteAllText((Long $d ('x' + (Esc ':'))), 'real colon')
    Assert ((Read-Text (Long $d "C${bs}f.txt")) -eq 'in C') 'a folder named like a drive letter holds its files'
    Assert ((Read-Text (Long $d ('x' + [char]0x13A))) -eq 'look-alike of colon') 'a character that merely shares a low byte with a colon is its own name'
    Assert ((Read-Text (Long $d ('x' + (Esc ':')))) -eq 'real colon') 'the escaped colon is a different name'

    $null = & $ext4Winfsp unmount $mp.Id
    $mp.WaitForExit(15000) | Out-Null
    Assert $mp.HasExited 'the mount stops cleanly'
    $mp = $null

    Write-Host '--- the fstab decides where an absolute link goes (after a remount)'
    $mp = Start-Process $ext4Winfsp -ArgumentList 'mount', $img, $d, '--ro', '-vv' -PassThru -WindowStyle Hidden -RedirectStandardError (Join-Path $work 'mount2.err')
    foreach ($i in 1..100) { if (Test-Path "$d$bs") { break }; Start-Sleep -Milliseconds 100 }
    Assert ((Read-Text "$d${bs}abs-plain") -eq 'plain') 'an absolute link to a plain path opens'
    Assert ((Read-Text "$d${bs}abs-bind") -eq 'bind source') 'an absolute link under a bind mount opens the bind source'
    $null = & $ext4Winfsp unmount $mp.Id
    $mp.WaitForExit(15000) | Out-Null
    $mp = $null
}
finally {
    if ($mp -and -not $mp.HasExited) { Stop-Process -Id $mp.Id -Force }
    Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
}
if ($script:failures) { Write-Host "$script:failures check(s) failed" -ForegroundColor Red; exit 1 }
Write-Host 'all link and name checks passed'

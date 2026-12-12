<#
.SYNOPSIS
  Build dist\ext4-winfsp-setup-<version>.exe.

.DESCRIPTION
  Expects `cargo build --release` to have been run, and Inno Setup 6 (ISCC.exe)
  to be installed.  Downloads the WinFsp MSI pinned in installer\winfsp.json and
  refuses to continue if its SHA-256 does not match.
#>
param(
    [string]$Version = ''
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent

if (-not $Version) {
    $Version = (Select-String -Path "$root\Cargo.toml" -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
}

$pin = Get-Content "$PSScriptRoot\winfsp.json" -Raw | ConvertFrom-Json
$payload = Join-Path $PSScriptRoot 'payload'
New-Item -ItemType Directory -Force $payload | Out-Null
$msi = Join-Path $payload $pin.asset
if (-not (Test-Path $msi)) {
    gh release download $pin.tag --repo winfsp/winfsp --pattern $pin.asset --dir $payload
    if ($LASTEXITCODE -ne 0) { throw "could not download $($pin.asset)" }
}
$hash = (Get-FileHash $msi -Algorithm SHA256).Hash.ToLower()
if ($hash -ne $pin.sha256) { throw "WinFsp MSI hash mismatch: got $hash, expected $($pin.sha256)" }

foreach ($f in 'ext4-winfsp.exe', 'ext4-winfsp-broker.exe', 'ext4-winfsp-tray.exe', 'winfsp-x64.dll') {
    if (-not (Test-Path "$root\target\release\$f")) { throw "missing target\release\$f (run cargo build --release)" }
}

$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) { $iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" }
if (-not (Test-Path $iscc)) { throw 'Inno Setup 6 (ISCC.exe) not found' }

& $iscc "/DAppVersion=$Version" "/DWinFspMsi=payload\$($pin.asset)" "$PSScriptRoot\ext4-winfsp.iss"
if ($LASTEXITCODE -ne 0) { throw 'ISCC failed' }

$setup = Get-ChildItem "$root\dist\ext4-winfsp-setup-$Version.exe"
$sum = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLower()
"$sum *$($setup.Name)" | Set-Content "$($setup.FullName).sha256" -Encoding ascii
Write-Host "built $($setup.FullName)"
Write-Host "sha256 $sum"

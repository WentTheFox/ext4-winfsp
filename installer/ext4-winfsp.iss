; Inno Setup script for ext4-winfsp.  Build with installer\build.ps1, which
; downloads and verifies the pinned WinFsp MSI and passes the version in.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef WinFspMsi
  #define WinFspMsi "winfsp.msi"
#endif

#define ServiceName "ext4-winfsp-broker"

[Setup]
AppId={{959398E5-109A-4EB2-8B12-0156EAA73FAB}
AppName=ext4-winfsp
AppVersion={#AppVersion}
AppPublisher=WentTheFox
AppPublisherURL=https://github.com/WentTheFox/ext4-winfsp
AppSupportURL=https://github.com/WentTheFox/ext4-winfsp/issues
DefaultDirName={autopf}\ext4-winfsp
DefaultGroupName=ext4-winfsp
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
LicenseFile=..\LICENSE
OutputDir=..\dist
OutputBaseFilename=ext4-winfsp-setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=yes
UninstallDisplayIcon={app}\ext4-winfsp.exe
CloseApplications=no

[Files]
Source: "..\target\release\ext4-winfsp.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\ext4-winfsp-broker.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\ext4-winfsp-tray.exe"; DestDir: "{app}"; Flags: ignoreversion
; ext4-winfsp delay-loads this and WinFsp's bin dir is not on PATH, so the DLL
; must sit next to ext4-winfsp.exe or no mount can start.
Source: "..\target\release\winfsp-x64.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\crates\ext4-winfsp-tray\ext4-winfsp.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\NOTICE"; DestDir: "{app}"; DestName: "NOTICE.txt"; Flags: ignoreversion
Source: "{#WinFspMsi}"; DestDir: "{tmp}"; DestName: "winfsp.msi"; Flags: deleteafterinstall; Check: NeedsWinFsp

[Icons]
; The tray is a per-user app: start it from here once, then tick its own
; "Start tray at logon" menu item.  The installer must not launch it (it runs
; elevated, and a mount must belong to the interactive user's session).
Name: "{group}\ext4-winfsp tray"; Filename: "{app}\ext4-winfsp-tray.exe"; IconFilename: "{app}\ext4-winfsp.ico"; Comment: "Mount ext4 volumes from the system tray and restore them at logon"

[Registry]
; Put ext4-winfsp on the machine PATH so "ext4-winfsp mount ..." works from any terminal.
Root: HKLM; Subkey: "SYSTEM\CurrentControlSet\Control\Session Manager\Environment";   ValueType: expandsz; ValueName: "Path"; ValueData: "{olddata};{app}";   Check: NeedsAddPath(ExpandConstant('{app}'))

[Code]
function WinFspInstalled(): Boolean;
var
  dir: String;
begin
  Result := RegQueryStringValue(HKLM32, 'SOFTWARE\WinFsp', 'InstallDir', dir)
            and FileExists(dir + 'bin\winfsp-x64.dll');
end;

function NeedsWinFsp(): Boolean;
begin
  Result := not WinFspInstalled();
end;

function NeedsAddPath(Param: string): Boolean;
var
  orig: string;
begin
  if not RegQueryStringValue(HKLM, 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment', 'Path', orig) then
  begin
    Result := True;
    exit;
  end;
  Result := Pos(';' + Lowercase(Param) + ';', ';' + Lowercase(orig) + ';') = 0;
end;

procedure RemoveFromPath(Param: string);
var
  orig, wanted: string;
  p: Integer;
begin
  if not RegQueryStringValue(HKLM, 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment', 'Path', orig) then
    exit;
  wanted := ';' + Lowercase(Param);
  orig := ';' + orig;
  p := Pos(wanted, Lowercase(orig));
  if p = 0 then exit;
  Delete(orig, p, Length(wanted));
  Delete(orig, 1, 1);
  RegWriteExpandStringValue(HKLM, 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment', 'Path', orig);
end;

function Sc(Params: String): Integer;
var
  code: Integer;
begin
  if not Exec(ExpandConstant('{sys}\sc.exe'), Params, '', SW_HIDE, ewWaitUntilTerminated, code) then
    code := -1;
  Result := code;
end;

procedure StopAndRemoveService();
begin
  Sc('stop {#ServiceName}');
  Sleep(1000);
  Sc('delete {#ServiceName}');
end;

procedure KillTray();
var
  code: Integer;
begin
  // The tray holds its own exe open, like the broker service does.  Killing
  // it leaves any mounts it started running (they are separate processes);
  // the next tray start rediscovers them.
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM ext4-winfsp-tray.exe /F', '', SW_HIDE, ewWaitUntilTerminated, code);
end;

procedure RemoveLegacyPreRename();
var
  code: Integer;
begin
  // Installs from before the ext4win -> ext4-winfsp rename: the old
  // uninstaller normally removes these during an upgrade, but clean up
  // defensively in case the service or tray process was left behind.
  Sc('stop ext4win-broker');
  Sc('delete ext4win-broker');
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM ext4win-tray.exe /F', '', SW_HIDE, ewWaitUntilTerminated, code);
  // A silent in-place upgrade reuses the previous install directory and
  // does not remove files the new version no longer installs, so delete
  // the old-named binaries explicitly.
  DeleteFile(ExpandConstant('{app}\ext4win.exe'));
  DeleteFile(ExpandConstant('{app}\ext4win-broker.exe'));
  DeleteFile(ExpandConstant('{app}\ext4win-tray.exe'));
  DeleteFile(ExpandConstant('{app}\ext4win.ico'));
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  code: Integer;
begin
  if CurStep = ssInstall then
  begin
    // Upgrades: the old broker holds its exe open.
    StopAndRemoveService();
    KillTray();
    RemoveLegacyPreRename();
  end;
  if CurStep = ssPostInstall then
  begin
    if NeedsWinFsp() then
    begin
      WizardForm.StatusLabel.Caption := 'Installing WinFsp...';
      if not Exec('msiexec.exe', '/i "' + ExpandConstant('{tmp}\winfsp.msi') + '" /qn /norestart', '', SW_HIDE, ewWaitUntilTerminated, code)
         or ((code <> 0) and (code <> 3010)) then
        RaiseException('WinFsp could not be installed (msiexec exit code ' + IntToStr(code) + ').');
    end;
    // Let WinFsp's kernel driver talk to the Mount Manager itself, so an
    // unprivileged mount process can mount as \\.\X: and have the drive be a
    // real volume (mountvol, Win32_Volume, fsutil).  WinFsp reads this from
    // its 32-bit-view key on 64-bit Windows.
    RegWriteDWordValue(HKLM32, 'SOFTWARE\WinFsp', 'MountUseMountmgrFromFSD', 1);
    // Automatic start: normal users cannot start a service themselves.
    if Sc('create {#ServiceName} binPath= "\"' + ExpandConstant('{app}\ext4-winfsp-broker.exe') + '\" --service" start= auto DisplayName= "ext4-winfsp broker"') <> 0 then
      RaiseException('Could not register the ext4-winfsp-broker service.');
    Sc('description {#ServiceName} "Opens raw disks for ext4-winfsp so that mounting needs no administrator rights"');
    Sc('start {#ServiceName}');
  end;
end;

// Product code of the installed WinFsp, or '' if none.
function WinFspProductCode(): String;
var
  keys: TArrayOfString;
  i: Integer;
  name, base: String;
begin
  Result := '';
  base := 'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall';
  if not RegGetSubkeyNames(HKLM32, base, keys) then exit;
  for i := 0 to GetArrayLength(keys) - 1 do
    if (Copy(keys[i], 1, 1) = '{')
       and RegQueryStringValue(HKLM32, base + '\' + keys[i], 'DisplayName', name)
       and (Pos('WinFsp', name) = 1) then
    begin
      Result := keys[i];
      exit;
    end;
end;

function UninstallSwitch(Name: String): Boolean;
var
  i: Integer;
begin
  Result := False;
  for i := 1 to ParamCount do
    if CompareText(ParamStr(i), Name) = 0 then
      Result := True;
end;

function WantRemoveWinFsp(): Boolean;
begin
  if WinFspProductCode() = '' then
  begin
    Result := False;
    exit;
  end;
  // Silent uninstalls opt in with /REMOVEWINFSP; interactive ones are asked,
  // defaulting to No because other programs may depend on WinFsp.
  if UninstallSwitch('/REMOVEWINFSP') then
    Result := True
  else
    // SuppressibleMsgBox, not MsgBox: plain MsgBox ignores /SUPPRESSMSGBOXES
    // and would wait forever, invisibly, in a /VERYSILENT uninstall.
    Result := SuppressibleMsgBox('Also uninstall WinFsp?' + #13#10#13#10 +
      'WinFsp is the driver framework ext4-winfsp runs on. Other programs ' +
      '(for example SSHFS-Win or Cryptomator) may also use it, so it is ' +
      'normally safe to leave installed.',
      mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES;
end;

var
  RemoveWinFsp: Boolean;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  code: Integer;
  guid: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    RemoveWinFsp := WantRemoveWinFsp();
    StopAndRemoveService();
    KillTray();
  end;
  if CurUninstallStep = usPostUninstall then
  begin
    RemoveFromPath(ExpandConstant('{app}'));
    // Best effort: drop the tray's logon entry for the user running the
    // uninstaller (other users' entries, if any, are theirs to toggle off
    // from the tray before uninstalling, or they point at a missing exe).
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'ext4-winfsp-tray');
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'ext4win-tray');
    // Do not leave our WinFsp setting behind: it also keeps the WinFsp
    // registry key alive and breaks /REMOVEWINFSP cleanup.
    RegDeleteValue(HKLM32, 'SOFTWARE\WinFsp', 'MountUseMountmgrFromFSD');
    // ext4-winfsp is gone first, so WinFsp has no client of ours left to break.
    if RemoveWinFsp then
    begin
      guid := WinFspProductCode();
      if guid <> '' then
        Exec('msiexec.exe', '/x ' + guid + ' /qn /norestart', '', SW_HIDE, ewWaitUntilTerminated, code);
    end;
  end;
end;

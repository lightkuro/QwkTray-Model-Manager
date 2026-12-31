; One installer for QwkTray and QwkChat. Built by installer\build.ps1, which passes the folders in.
; Installs for this user only: QwkTray keeps its settings and logs beside itself, so it needs a folder it can write to.

#ifndef TrayDir
  #error Run installer\build.ps1
#endif

[Setup]
AppId={{6F1C2B7E-9A43-4E51-8D0C-2B5E7A91C3D4}
AppName=QwkTray
AppVersion={#Version}
AppPublisher=Lightkuro
AppPublisherURL=https://github.com/lightkuro/QwkTray-Model-Manager
DefaultDirName={localappdata}\Programs\QwkTray
PrivilegesRequired=lowest
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutDir}
OutputBaseFilename=QwkSetup
SetupIconFile={#TrayDir}\assets\app.ico
UninstallDisplayIcon={app}\QwkTray.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern dynamic
; ask to close a running QwkTray before replacing or removing it (left out of test builds)
#ifndef Test
AppMutex=Local\QwkTray
#endif

[Types]
Name: "full"; Description: "QwkTray and QwkChat"
Name: "custom"; Description: "Choose"; Flags: iscustom

[Components]
Name: "tray"; Description: "QwkTray (runs and shares your models)"; Types: full custom; Flags: fixed
Name: "chat"; Description: "QwkChat (chat window for those models)"; Types: full

[Files]
Source: "{#TrayDir}\target\public\release\QwkTray.exe"; DestDir: "{app}"; Components: tray; Flags: ignoreversion
Source: "{#TrayDir}\target\public\release\QwkTemp.exe"; DestDir: "{app}"; Components: tray; Flags: ignoreversion
Source: "{#TrayDir}\LICENSE"; DestDir: "{app}"; Components: tray
Source: "{#TrayDir}\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; Components: tray
; the same pages the gateway gives out, as files
Source: "{#TrayDir}\docs\*.md"; DestDir: "{app}\docs"; Components: tray; Flags: ignoreversion
Source: "{#ChatDir}\target\public\release\QwkChat.exe"; DestDir: "{app}"; Components: chat; Flags: ignoreversion
Source: "{#ChatDir}\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; DestName: "THIRD-PARTY-NOTICES-QwkChat.txt"; Components: chat

[Icons]
Name: "{autoprograms}\QwkTray"; Filename: "{app}\QwkTray.exe"; Components: tray
Name: "{autoprograms}\QwkChat"; Filename: "{app}\QwkChat.exe"; Components: chat

[Run]
Filename: "{app}\QwkTray.exe"; Description: "Start QwkTray"; Flags: nowait postinstall skipifsilent
; an update runs silently: start the new one
Filename: "{app}\QwkTray.exe"; Flags: nowait skipifnotsilent

[Code]
// QwkTray's own "start at sign-in" entry goes too, but only when it points into this folder.
procedure CurUninstallStepChanged(Step: TUninstallStep);
var
  Command: String;
  Code: Integer;
begin
  // the CPU temperature helper, if it was set up: it's in Program Files, so Windows asks for approval
  if (Step = usUninstall) and FileExists(ExpandConstant('{commonpf64}\QwkTray\CPU temperature\QwkTemp.exe')) then
    ShellExec('runas', ExpandConstant('{app}\QwkTemp.exe'), '--remove', '', SW_HIDE, ewWaitUntilTerminated, Code);
  if Step <> usPostUninstall then
    exit;
  if RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'QwkTray', Command) then
    if Pos(Lowercase(ExpandConstant('{app}\')), Lowercase(Command)) > 0 then
    begin
      RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'QwkTray');
      RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run', 'QwkTray');
    end;
end;

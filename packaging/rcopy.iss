; RCopy Windows installer (Inno Setup 6)
; Version is injected by CI: ISCC /DAppVersion=x.y.z

#ifndef AppVersion
#define AppVersion "0.0.0"
#endif

[Setup]
AppId={{7E1A2C64-5B7D-4A0E-9C3F-2A8D51F0C001}
AppName=RCopy
AppVersion={#AppVersion}
AppPublisher=WEP-56
AppPublisherURL=https://github.com/WEP-56/Rcopy
DefaultDirName={autopf}\RCopy
DisableProgramGroupPage=yes
; Per-user install: no admin required, {autopf} resolves to %LOCALAPPDATA%\Programs
PrivilegesRequired=lowest
OutputDir=Output
OutputBaseFilename=RCopy-v{#AppVersion}-setup
Compression=lzma2
SolidCompression=yes
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\RCopy.exe
CloseApplications=yes

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "autostart"; Description: "Start RCopy automatically at login"; Flags: unchecked

[Files]
Source: "..\target\release\rcopy.exe"; DestDir: "{app}"; DestName: "RCopy.exe"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\RCopy"; Filename: "{app}\RCopy.exe"
Name: "{autodesktop}\RCopy"; Filename: "{app}\RCopy.exe"; Tasks: desktopicon

[Registry]
; Same Run value the app itself manages from its settings page
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "RCopy"; ValueData: """{app}\RCopy.exe"" --silent"; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\RCopy.exe"; Description: "{cm:LaunchProgram,RCopy}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{cmd}"; Parameters: "/C taskkill /IM RCopy.exe /F"; Flags: runhidden; RunOnceId: "KillRCopy"

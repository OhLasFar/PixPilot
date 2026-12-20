; PixPilot per-user installer. Built by the release workflow:
;   ISCC.exe /DAppVersion=0.1.0 /DSourceExe=target\release\PixPilot.exe
;            /DOutputDir=dist packaging\windows\pixpilot.iss
; No admin rights: installs to %LOCALAPPDATA%\Programs\PixPilot. User data
; (%LOCALAPPDATA%\PixPilot) is never touched by install, update or
; uninstall.
;
; App shutdown is handled by Inno's native CloseApplications (Restart
; Manager). PixPilot never auto-starts on silent installs: the only [Run]
; entry is the "Launch now" checkbox on the finish page, flagged
; skipifsilent.

#ifndef AppVersion
  #define AppVersion "0.0.0-dev"
#endif
#ifndef SourceExe
  #define SourceExe "..\..\target\release\PixPilot.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif
#ifndef LicensesHtml
  #define LicensesHtml "..\..\dist\THIRD_PARTY_LICENSES.html"
#endif

[Setup]
AppId={{4B2D9C71-6E53-4A1F-9D2C-8F7A5E31B0D6}
AppName=PixPilot
AppVersion={#AppVersion}
AppVerName=PixPilot {#AppVersion}
AppPublisher=LasFar
AppPublisherURL=https://github.com/OhLasFar/PixPilot
AppSupportURL=https://github.com/OhLasFar/PixPilot/issues
AppUpdatesURL=https://github.com/OhLasFar/PixPilot/releases
DefaultDirName={localappdata}\Programs\PixPilot
DisableDirPage=auto
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19045
OutputDir={#OutputDir}
OutputBaseFilename=PixPilot-setup-v{#AppVersion}
SetupIconFile=..\..\packaging\windows\pixpilot.ico
UninstallDisplayIcon={app}\PixPilot.exe
UninstallDisplayName=PixPilot
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
LicenseFile=..\..\LICENSE
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "fr"; MessagesFile: "compiler:Languages\French.isl"

[CustomMessages]
en.TaskDesktop=Desktop shortcut
fr.TaskDesktop=Raccourci sur le bureau
en.LaunchNow=Start PixPilot now
fr.LaunchNow=Lancer PixPilot maintenant

[Tasks]
Name: "desktop"; Description: "{cm:TaskDesktop}"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\THIRD_PARTY_NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\src\web\fonts\OFL.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#LicensesHtml}"; DestDir: "{app}"; DestName: "THIRD_PARTY_LICENSES.html"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{userprograms}\PixPilot"; Filename: "{app}\PixPilot.exe"
Name: "{userdesktop}\PixPilot"; Filename: "{app}\PixPilot.exe"; Tasks: desktop

[Run]
; Interactive installs only: a silent install (/SILENT, /VERYSILENT) never
; launches PixPilot on its own.
Filename: "{app}\PixPilot.exe"; Description: "{cm:LaunchNow}"; Flags: nowait postinstall skipifsilent

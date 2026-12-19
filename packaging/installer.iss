; VI:MP's Windows installer (Inno Setup 6.3+ / 7). The release workflow builds it from the release folder:
;   iscc /DVersion=0.3.0 /DNumVersion=0.3.0.0 /DSrc=dist\VI-MP-v0.3.0-windows-x64 /DOutDir=dist packaging\installer.iss
; -> dist\VI-MP-Setup-v0.3.0-windows-x64.exe
;
; - Setup asks: only for me (no admin, %LOCALAPPDATA%\Programs\VI-MP, the default) or for everyone (admin,
;   Program Files). vimp.exe updates itself in that folder (cli/src/update.rs), so for everyone the folder is
;   made writable by the PC's users ([Dirs]). Settings > Apps follows the version for a per-user install (link.rs).
; - Start menu and desktop shortcuts, an uninstaller, and vimp:// links (cli/src/link.rs; vimp.exe also
;   registers them on every start, so zip copies get them too).
; - server\ (the example server) is only put in when missing and is kept on uninstall: it is the player's.
; - The AppId below must never change: Windows knows the installed copy by it (and so does link.rs).

#ifndef Version
  #error Pass /DVersion=X.Y.Z
#endif
#ifndef NumVersion
  #define NumVersion "0.0.0.0"
#endif
#ifndef Src
  #error Pass /DSrc=<the release folder, with vimp.exe>
#endif
#ifndef OutDir
  #define OutDir "."
#endif

[Setup]
AppId={{0767E210-0E9A-4B74-94F6-4F7BA823E0AA}
AppName=VI:MP
AppVersion={#Version}
AppVerName=VI:MP {#Version}
AppPublisher=VI:MP
AppPublisherURL=https://vimp.app
AppSupportURL=https://discord.gg/PAAVfqVw6M
AppUpdatesURL=https://vimp.app/download
VersionInfoVersion={#NumVersion}
VersionInfoProductName=VI:MP
VersionInfoDescription=VI:MP installer
DefaultDirName={autopf}\VI-MP
DefaultGroupName=VI-MP
DisableProgramGroupPage=yes
DisableDirPage=auto
DisableReadyPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#OutDir}
OutputBaseFilename=VI-MP-Setup-v{#Version}-windows-x64
SetupIconFile=..\cli\vimp.ico
UninstallDisplayIcon={app}\vimp.exe
UninstallDisplayName=VI:MP
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
; The window holds this mutex (cli/src/link.rs): Setup asks to close VI:MP before it replaces files.
AppMutex=ViMP-window
CloseApplications=yes
RestartApplications=no
ChangesAssociations=yes
UsedUserAreasWarning=no

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "es"; MessagesFile: "compiler:Languages\Spanish.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Dirs]
; For everyone (Program Files): the updater, run by any user, must be able to replace vimp.exe and the rest.
Name: "{app}"; Permissions: users-modify; Check: IsAdminInstallMode

[Files]
Source: "{#Src}\*"; DestDir: "{app}"; Excludes: "\server\*"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#Src}\server\*"; DestDir: "{app}\server"; Flags: onlyifdoesntexist uninsneveruninstall recursesubdirs createallsubdirs

[Registry]
Root: HKA; Subkey: "Software\Classes\vimp"; ValueType: string; ValueName: ""; ValueData: "URL:VI:MP"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\vimp"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKA; Subkey: "Software\Classes\vimp\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\vimp.exe"",0"
Root: HKA; Subkey: "Software\Classes\vimp\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\vimp.exe"" ""%1"""

[Icons]
Name: "{autoprograms}\VI-MP"; Filename: "{app}\vimp.exe"; Comment: "VI:MP: GTA VI multiplayer"
Name: "{autodesktop}\VI-MP"; Filename: "{app}\vimp.exe"; Comment: "VI:MP: GTA VI multiplayer"; Tasks: desktopicon

[Run]
Filename: "{app}\vimp.exe"; Description: "{cm:LaunchProgram,VI:MP}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; What updates put in after this installer (newer files, the old ones they moved aside); never server\.
Type: files; Name: "{app}\*.exe"
Type: files; Name: "{app}\*.dll"
Type: files; Name: "{app}\*.asi"
Type: files; Name: "{app}\*.old*"
Type: files; Name: "{app}\client.sha256"
Type: filesandordirs; Name: "{app}\loader"
Type: filesandordirs; Name: "{app}\licenses"
Type: dirifempty; Name: "{app}"

; Inno Setup script for the Oxide Reader Windows installer.
; Build: ISCC /DVersion=0.1.0 /DSourceDir=<folder with oxide-reader.exe and DLLs> packaging\windows\oxide-reader.iss

#ifndef Version
  #define Version "0.1.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\..\target\release"
#endif

[Setup]
AppId={{6B0F3C2E-6E4B-4C55-9A57-0C8E2D1F7A21}
AppName=Oxide Reader
AppVersion={#Version}
AppPublisher=Elberto22
AppPublisherURL=https://github.com/Elberto22/oxide-reader
AppSupportURL=https://github.com/Elberto22/oxide-reader/issues
DefaultDirName={autopf}\Oxide Reader
DefaultGroupName=Oxide Reader
DisableProgramGroupPage=yes
; Installs for the current user without admin rights; users can still choose all users.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
LicenseFile=..\..\LICENSE
SetupIconFile=..\..\assets\icon.ico
UninstallDisplayIcon={app}\icon.ico
OutputDir=..\..\dist
OutputBaseFilename=OxideReader-{#Version}-windows-x64-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "assoc"; Description: "Open comic files (.cbz, .cbr, .cb7) with Oxide Reader"; GroupDescription: "File types:"

[Files]
Source: "{#SourceDir}\oxide-reader.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\assets\icon.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Oxide Reader"; Filename: "{app}\oxide-reader.exe"; IconFilename: "{app}\icon.ico"
Name: "{autodesktop}\Oxide Reader"; Filename: "{app}\oxide-reader.exe"; IconFilename: "{app}\icon.ico"; Tasks: desktopicon

[Registry]
; "Open with" support for comic archives (per-user or machine, matching the install mode).
Root: HKA; Subkey: "Software\Classes\OxideReader.Comic"; ValueType: string; ValueData: "Comic book archive"; Flags: uninsdeletekey; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\OxideReader.Comic\DefaultIcon"; ValueType: string; ValueData: "{app}\icon.ico"; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\OxideReader.Comic\shell\open\command"; ValueType: string; ValueData: """{app}\oxide-reader.exe"" ""%1"""; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\.cbz\OpenWithProgids"; ValueType: string; ValueName: "OxideReader.Comic"; ValueData: ""; Flags: uninsdeletevalue; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\.cbr\OpenWithProgids"; ValueType: string; ValueName: "OxideReader.Comic"; ValueData: ""; Flags: uninsdeletevalue; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\.cb7\OpenWithProgids"; ValueType: string; ValueName: "OxideReader.Comic"; ValueData: ""; Flags: uninsdeletevalue; Tasks: assoc

[Run]
Filename: "{app}\oxide-reader.exe"; Description: "{cm:LaunchProgram,Oxide Reader}"; Flags: nowait postinstall skipifsilent

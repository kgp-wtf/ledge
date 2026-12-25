; Makes Ledge-Setup.exe with Inno Setup. Run release.ps1 rather than this file.
#ifndef Version
  #error Run release.ps1, which passes the version
#endif

[Setup]
AppId={{6F0B3C52-3E0E-4B0B-9C57-5B7F1D4B8E21}
AppName=Ledge
AppVersion={#Version}
AppVerName=Ledge {#Version}
VersionInfoVersion={#Version}
DefaultDirName={autopf}\Ledge
DisableProgramGroupPage=yes
; Installs for the current user, so no administrator rights are needed.
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
LicenseFile=LICENSE
SetupIconFile=assets\ledge.ico
UninstallDisplayIcon={app}\ledge.exe
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
OutputDir=dist
OutputBaseFilename=Ledge-{#Version}-Setup

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "dist\ledge.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "licenses\rust-glass.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Ledge"; Filename: "{app}\ledge.exe"
Name: "{autodesktop}\Ledge"; Filename: "{app}\ledge.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\ledge.exe"; Description: "{cm:LaunchProgram,Ledge}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; Earlier versions that an update could not remove yet.
Type: files; Name: "{app}\ledge.exe.*.old"
Type: files; Name: "{app}\ledge.exe.new"

[UninstallRun]
; Lets Windows Explorer open folders again, if this copy had taken over.
Filename: "{app}\ledge.exe"; Parameters: "--release-folders"; RunOnceId: "ReleaseFolders"

; Inno Setup script for eix. `package.ps1` passes the version and the staged
; directory, so the same .iss serves a local build and CI.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "."
#endif

[Setup]
AppName=eix
AppVersion={#AppVersion}
AppPublisher=eix
DefaultDirName={autopf}\eix
DefaultGroupName=eix
OutputDir={#SourceDir}\..
OutputBaseFilename=eix-{#AppVersion}-setup-x86_64
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
SetupIconFile={#SourceDir}\eix.ico
UninstallDisplayIcon={app}\eix-desktop.exe

[Files]
Source: "{#SourceDir}\eix.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\eixd.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\eix-desktop.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\eix.png"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\eix.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\README-WINDOWS.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\eix"; Filename: "{app}\eix-desktop.exe"
Name: "{group}\Uninstall eix"; Filename: "{uninstallexe}"
Name: "{autodesktop}\eix"; Filename: "{app}\eix-desktop.exe"; Tasks: desktopicon

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"

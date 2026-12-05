#ifndef AppVersion
#define AppVersion "0.1.0"
#endif
[Setup]
AppId={{C451D011-099C-4237-BF47-010594EB63D0}
AppName=RSeekLite
AppVersion={#AppVersion}
DefaultDirName={localappdata}\Programs\RSeekLite
DefaultGroupName=RSeekLite
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputBaseFilename=RSeekLite-Setup-x64
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\RSeekLite.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ChangesAssociations=yes
LicenseFile=..\LICENSE
[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "korean"; MessagesFile: "compiler:Languages\Korean.isl"
[Files]
Source: "..\target\x86_64-pc-windows-msvc\release\RSeekLite.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\x86_64-pc-windows-msvc\release\RSeekLite-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"
Source: "..\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"
Source: "..\README.md"; DestDir: "{app}"
[Icons]
Name: "{group}\RSeekLite"; Filename: "{app}\RSeekLite.exe"
[UninstallRun]
Filename: "{app}\RSeekLite.exe"; Parameters: "--quit"; Flags: runhidden waituntilterminated
[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "RSeekLite"; Flags: dontcreatekey uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Directory\shell\RSeekLite.Search"; Flags: dontcreatekey uninsdeletekey


; Inno Setup 6 installer script for Persona Studio (Windows x86_64).
; Pass /DMyAppVersion=<version> /DSourceDir=<bundle_dir> /DOutputDir=<out_dir> /DOutputBaseFilename=<name>

#ifndef MyAppVersion
  #define MyAppVersion "0.3.0"
#endif

#ifndef SourceDir
  #error SourceDir must be defined via /DSourceDir=...
#endif

#ifndef OutputDir
  #define OutputDir "artifacts"
#endif

#ifndef OutputBaseFilename
  #define OutputBaseFilename "ai-personas-windows-x86_64-setup"
#endif

[Setup]
AppId={{7E8E6F52-3C7A-4F8A-A8D9-5A12F1C9D4E1}}
AppName=Persona Studio
AppVersion={#MyAppVersion}
AppVerName=Persona Studio {#MyAppVersion}
AppPublisher=AI Personas
AppPublisherURL=https://github.com/ai-personas/ai-personas
AppSupportURL=https://github.com/ai-personas/ai-personas/issues
AppUpdatesURL=https://github.com/ai-personas/ai-personas/releases
DefaultDirName={autopf}\Persona Studio
DefaultGroupName=Persona Studio
AllowNoIcons=yes
LicenseFile={#SourceDir}\LICENSE
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
DisableProgramGroupPage=yes
UninstallDisplayName=Persona Studio

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\Persona Studio"; Filename: "{app}\bin\personas-desktop.exe"; WorkingDir: "{app}"
Name: "{autodesktop}\Persona Studio"; Filename: "{app}\bin\personas-desktop.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\bin\personas-desktop.exe"; Description: "{cm:LaunchProgram,Persona Studio}"; Flags: nowait postinstall skipifsilent

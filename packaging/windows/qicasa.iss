; Inno Setup 6 script for qicasa. Normally driven by scripts/package-windows.ps1,
; which passes these on the ISCC command line:
;   /DAppVersion=<version>  /DStageDir=<staged files dir>  /DOutDir=<output dir>
; Optional: /DAppURL=<project url> (used for the publisher/support links).

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef StageDir
  #define StageDir "..\..\dist\stage"
#endif
#ifndef OutDir
  #define OutDir "..\..\dist"
#endif

[Setup]
; AppId identifies this application to Windows (upgrades, uninstall entry).
; It must NEVER change. The leading "{{" is Inno's escape for a literal "{".
AppId={{C9B57149-D8C4-48D9-88BC-4D607C219A5C}
AppName=qicasa
AppVersion={#AppVersion}
#ifdef AppURL
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}
#endif
DefaultDirName={autopf}\qicasa
DefaultGroupName=qicasa
DisableProgramGroupPage=yes
; x64 only.
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Per-user by default; the dialog lets the user choose all-users instead.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
; Paths below are relative to this script's directory.
LicenseFile=..\..\LICENSE
SetupIconFile=..\..\icons\qicasa.ico
UninstallDisplayIcon={app}\qicasa.exe
OutputDir={#OutDir}
OutputBaseFilename=qicasa-{#AppVersion}-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\qicasa.exe"; DestDir: "{app}"; Flags: ignoreversion
; Every *.dll the build script staged goes next to the exe: onnxruntime.dll,
; and the app-local VC++ runtime DLLs (vcruntime140*.dll) when it found them.
Source: "{#StageDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\NOTICE"; DestDir: "{app}"; Flags: ignoreversion
; Third-party licences for the bundled DLLs (licenses\onnxruntime\...).
Source: "{#StageDir}\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs

; The [Icons] shortcuts and uninstall entry are the only things besides files
; that setup creates. No [Registry] section.
[Icons]
Name: "{autoprograms}\qicasa"; Filename: "{app}\qicasa.exe"
Name: "{autodesktop}\qicasa"; Filename: "{app}\qicasa.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\qicasa.exe"; Description: "Launch qicasa"; Flags: nowait postinstall skipifsilent

; The uninstaller removes only what setup installed. It deliberately does NOT
; touch user data (%APPDATA%\qicasa, %LOCALAPPDATA%\qicasa): there is no
; [UninstallDelete] entry for them, and none must be added.

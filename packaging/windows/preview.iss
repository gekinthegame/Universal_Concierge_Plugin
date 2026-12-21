; Universal Concierge — Windows installer (Inno Setup).
; Per-user install (no admin), Start Menu + optional desktop icon. The shortcuts
; point at launch.vbs so clicking them opens the explorer with no console window.
; Build:  ISCC.exe concierge.iss   (with concierge-plugin.exe, concierge-kernel.exe,
; icon.ico, and launch.vbs staged next to this script).

#define AppName "Universal Concierge Preview"
#define AppVer "0.1.4-windows.1"

[Setup]
AppId={{2CCBEF7E-F2D0-47C2-BD01-06F2111F08CC}
AppName={#AppName}
AppVersion={#AppVer}
AppPublisher=gekinthegame
WizardStyle=modern
DefaultDirName={localappdata}\Programs\ConciergePreview
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=.
OutputBaseFilename=Universal-Concierge-windows-setup
SetupIconFile=icon.ico
UninstallDisplayIcon={app}\icon.ico
Compression=lzma
SolidCompression=yes

[Tasks]
Name: "connect"; Description: "Register the preview with installed AI clients (updates their MCP settings)"; Flags: unchecked
Name: "desktopicon"; Description: "Create a &desktop icon"; GroupDescription: "Additional icons:"

[Files]
Source: "*.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "ATTRIBUTION.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs
Source: "concierge-plugin.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "concierge-kernel.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "concierge-resident.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "icon.ico";             DestDir: "{app}"; Flags: ignoreversion
Source: "launch.vbs";           DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}";        Filename: "{app}\launch.vbs"; IconFilename: "{app}\icon.ico"
Name: "{autodesktop}\{#AppName}";  Filename: "{app}\launch.vbs"; IconFilename: "{app}\icon.ico"; Tasks: desktopicon
Name: "{group}\Uninstall {#AppName}"; Filename: "{uninstallexe}"

[Run]
; Only update client registrations if the user explicitly opts in.
Filename: "{app}\concierge-plugin.exe"; Parameters: "setup"; Tasks: connect; Flags: runhidden
Filename: "{app}\launch.vbs"; Description: "Launch {#AppName} now"; Flags: shellexec nowait postinstall skipifsilent

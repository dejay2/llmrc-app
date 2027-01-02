; The Windows installer. For one person, without administrator rights.
;   iscc /DVersion=1.2.3 /DFrom=C:\path\to\built\programs installer\llmrc.iss
#ifndef Version
  #error Say which version: /DVersion=1.2.3
#endif
#ifndef From
  #define From "..\target\release"
#endif

[Setup]
; Tells Windows that a newer version replaces an older one. Never change it.
AppId={{6C5A4B0E-6B0B-4E5C-9C0B-7D2B6E0C9A51}
AppName=llmrc
AppVersion={#Version}
AppVerName=llmrc {#Version}
AppPublisher=llmrc
AppComments=Control your other computers
DefaultDirName={localappdata}\Programs\llmrc
DisableProgramGroupPage=yes
DisableDirPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
WizardStyle=modern
SetupIconFile=..\assets\llmrc.ico
UninstallDisplayIcon={app}\llmrc.ico
OutputDir=..\target\installer
OutputBaseFilename=llmrc-setup
Compression=lzma2
SolidCompression=yes
ChangesEnvironment=yes
; For what PrepareToInstall does not end, such as a command in a terminal.
CloseApplications=yes
RestartApplications=no

[Tasks]
Name: desktop; Description: "Put an icon on the desktop"
Name: path; Description: "Let terminals and AI agents on this computer use the llmrc command"
Name: skill; Description: "Teach Claude Code on this computer how to use llmrc"

[Files]
Source: "{#From}\llmrc.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#From}\llmrc-window.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\assets\llmrc.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}\licences"; DestName: "llmrc-mit.txt"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}\licences"; DestName: "llmrc-apache.txt"; Flags: ignoreversion
Source: "..\vendor\wintun\LICENSE.txt"; DestDir: "{app}\licences"; DestName: "wintun.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\llmrc"; Filename: "{app}\llmrc-window.exe"; IconFilename: "{app}\llmrc.ico"; Comment: "Control your other computers"
Name: "{autodesktop}\llmrc"; Filename: "{app}\llmrc-window.exe"; IconFilename: "{app}\llmrc.ico"; Tasks: desktop

[Run]
Filename: "{app}\llmrc-window.exe"; Description: "Open llmrc"; Flags: postinstall nowait skipifsilent

[Code]
var
  WasShared: Boolean;

function Llmrc(What: String; var Code: Integer): Boolean;
begin
  Result := Exec(ExpandConstant('{app}\llmrc.exe'), 'installer ' + What, '', SW_HIDE, ewWaitUntilTerminated, Code);
  if Result then
    Log('llmrc installer ' + What + ': ' + IntToStr(Code))
  else
    Log('llmrc installer ' + What + ' cannot be started: ' + SysErrorMessage(Code));
end;

{ An update: Windows cannot replace a program that runs. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  if not FileExists(ExpandConstant('{app}\llmrc.exe')) then
    exit;
  { A damaged one cannot be running, and putting a good one in its place is what
    this is for. Windows ends one that lacks a part with a code below zero. }
  if not Llmrc('close', Code) or (Code < 0) then
    exit;
  if (Code = 0) or (Code = 10) then
    WasShared := Code = 10
  else
    Result := 'llmrc is still running and could not be closed. Choose Quit at its icon next to the clock, close its other windows, and try again.';
end;

{ The folders that terminals look in, between semicolons to find a whole one. }
function Folders(): String;
begin
  if not RegQueryStringValue(HKCU, 'Environment', 'Path', Result) then
    Result := '';
end;

function FoundAt(): Integer;
begin
  Result := Pos(';' + Lowercase(ExpandConstant('{app}')) + ';', ';' + Lowercase(Folders()) + ';');
end;

procedure AddToPath();
var
  Path: String;
begin
  if FoundAt() > 0 then
    exit;
  Path := Folders();
  { Never write over a list that is there but cannot be read. }
  if (Path = '') and RegValueExists(HKCU, 'Environment', 'Path')
    and not RegQueryStringValue(HKCU, 'Environment', 'Path', Path) then
  begin
    Log('cannot read Path, so it stays as it is');
    exit;
  end;
  if (Path <> '') and (Path[Length(Path)] <> ';') then
    Path := Path + ';';
  if not RegWriteExpandStringValue(HKCU, 'Environment', 'Path', Path + ExpandConstant('{app}')) then
    Log('could not add to Path');
end;

procedure RemoveFromPath();
var
  Path: String;
  At: Integer;
begin
  At := FoundAt();
  if At = 0 then
    exit;
  Path := Folders();
  { With the semicolon after it, or the one before if it is the last. }
  if At + Length(ExpandConstant('{app}')) > Length(Path) then
    Path := Copy(Path, 1, At - 2)
  else
    Delete(Path, At, Length(ExpandConstant('{app}')) + 1);
  if not RegWriteExpandStringValue(HKCU, 'Environment', 'Path', Path) then
    Log('could not remove from Path');
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
begin
  if CurStep <> ssPostInstall then
    exit;
  if WizardIsTaskSelected('path') then
    AddToPath()
  else
    RemoveFromPath();
  { If it fails, the log has the reason. llmrc itself works without it. }
  if WizardIsTaskSelected('skill') then
    Llmrc('skill', Code)
  else
    Llmrc('skill --off', Code);
  { So that the other computers can get this version from here. Only one with the
    owner's seal is kept, and nobody needs to hear of another. }
  Llmrc('keep ' + AddQuotes(ExpandConstant('{srcexe}')), Code);
  if not WasShared then
    exit;
  WasShared := False;
  if not (Llmrc('start', Code) and (Code = 0)) then
    SuppressibleMsgBox('llmrc is installed, but this computer is not shared again yet. Open llmrc and choose Share this computer.', mbError, MB_OK, IDOK);
end;

{ The update was cancelled or failed after llmrc was closed for it. }
procedure DeinitializeSetup();
var
  Code: Integer;
begin
  if WasShared then
    Llmrc('start', Code);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Code: Integer;
begin
  if CurUninstallStep <> usUninstall then
    exit;
  RemoveFromPath();
  if not (Llmrc('remove', Code) and (Code = 0)) then
    SuppressibleMsgBox('A part of llmrc could not be switched off, so something may be left behind. If you had its private network on, or let it work while this PC is locked, install llmrc again, uninstall it once more, and choose Yes when Windows asks for permission.', mbError, MB_OK, IDOK);
end;

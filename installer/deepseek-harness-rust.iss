; Deepseek Harness Rust — Inno Setup 6 installer script
;
; Per-user install (no admin rights needed) to:
;   %LOCALAPPDATA%\Programs\DeepseekHarnessRust
;
; During install this script looks for the official DeepSeek Harness
; backend (the `dsh` CLI). If found, its full path is written to
;   %APPDATA%\DeepseekHarnessRust\backend.txt
; so the app can connect to the real backend on first launch.
; If not found, nothing is written (any stale backend.txt is removed)
; and the finished page tells the user how to install the official
; harness instead of pretending a connection exists.
;
; Build:  ISCC.exe installer\deepseek-harness-rust.iss
; Output: installer\Output\DeepseekHarnessRust-0.3.0-Setup.exe

#define MyAppName "Deepseek Harness Rust"
#define MyAppVersion "0.3.0"
#define MyAppPublisher "syuankai"
#define MyAppExeName "deepseek-harness-rust.exe"
#define MyAppURL "https://github.com/syuankai/Deepseek-harness-with-rust"
#define HarnessDownloadURL "https://deepseek.com/en/harness"

[Setup]
AppId={{7FA7CAC1-F0D3-43DE-8DD5-1FCE463DC9D2}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}
DefaultDirName={localappdata}\Programs\DeepseekHarnessRust
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
LicenseFile=..\LICENSE-MIT
OutputDir=Output
OutputBaseFilename=DeepseekHarnessRust-{#MyAppVersion}-Setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\{#MyAppExeName}
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "建立桌面捷徑"; GroupDescription: "其他捷徑："; Flags: unchecked

[Files]
Source: "..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\解除安裝 {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "啟動 {#MyAppName}"; Flags: nowait postinstall skipifsilent
; Only offered when no backend was detected. Unchecked by default:
; opening a browser is the user's choice, not a silent side effect.
Filename: "{#HarnessDownloadURL}"; Description: "開啟官方 DeepSeek Harness 下載頁（尚未偵測到後端）"; Flags: shellexec postinstall skipifsilent unchecked; Check: BackendNotFound

[UninstallDelete]
; The backend pointer written by this installer. User data such as
; config.json in the same folder is deliberately left alone.
Type: files; Name: "{userappdata}\DeepseekHarnessRust\backend.txt"

[Code]
var
  BackendPath: String;
  BackendFound: Boolean;
  FinishedNoteAdded: Boolean;

{ Search the PATH environment variable for dsh.cmd, entry by entry. }
function FindDshOnPath: String;
var
  PathEnv, Entry: String;
  SepPos: Integer;
begin
  Result := '';
  PathEnv := GetEnv('PATH');
  while Length(PathEnv) > 0 do
  begin
    SepPos := Pos(';', PathEnv);
    if SepPos > 0 then
    begin
      Entry := Copy(PathEnv, 1, SepPos - 1);
      Delete(PathEnv, 1, SepPos);
    end
    else
    begin
      Entry := PathEnv;
      PathEnv := '';
    end;
    Entry := Trim(Entry);
    if (Length(Entry) > 0) and FileExists(Entry + '\dsh.cmd') then
    begin
      Result := Entry + '\dsh.cmd';
      Exit;
    end;
  end;
end;

{ Detection order:
    1. Official Desktop, per-user install (perMachine=false)
    2. npm global install
    3. Official Desktop, per-machine install under Program Files
    4. dsh.cmd anywhere on PATH }
function DetectBackend: String;
var
  Candidates: array[0..2] of String;
  I: Integer;
begin
  Candidates[0] := ExpandConstant(
    '{localappdata}\Programs\DeepSeek Harness\resources\runtime\cli\bin\dsh.cmd');
  Candidates[1] := ExpandConstant('{userappdata}\npm\dsh.cmd');
  Candidates[2] := ExpandConstant(
    '{commonpf}\DeepSeek Harness\resources\runtime\cli\bin\dsh.cmd');

  Result := '';
  for I := 0 to 2 do
  begin
    if FileExists(Candidates[I]) then
    begin
      Result := Candidates[I];
      Exit;
    end;
  end;
  Result := FindDshOnPath;
end;

function BackendNotFound: Boolean;
begin
  Result := not BackendFound;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ConfigDir, BackendFile: String;
begin
  if CurStep <> ssPostInstall then
    Exit;

  BackendPath := DetectBackend;
  BackendFound := Length(BackendPath) > 0;

  ConfigDir := ExpandConstant('{userappdata}\DeepseekHarnessRust');
  BackendFile := ConfigDir + '\backend.txt';

  if BackendFound then
  begin
    ForceDirectories(ConfigDir);
    if SaveStringToFile(BackendFile, BackendPath + #13#10, False) then
      Log('DeepSeek Harness backend found: ' + BackendPath +
        ' (written to ' + BackendFile + ')')
    else
      Log('Backend found at ' + BackendPath +
        ' but writing ' + BackendFile + ' failed');
  end
  else
  begin
    Log('No DeepSeek Harness backend (dsh.cmd) found on this machine.');
    { A stale pointer from an earlier install would make the app try
      to connect to a backend that no longer exists. Remove it so the
      app can honestly report "not connected" and guide the user. }
    if FileExists(BackendFile) then
      DeleteFile(BackendFile);
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID = wpFinished) and not FinishedNoteAdded then
  begin
    FinishedNoteAdded := True;
    if BackendFound then
      WizardForm.FinishedLabel.Caption :=
        WizardForm.FinishedLabel.Caption + #13#10#13#10 +
        '已偵測到 DeepSeek Harness 後端：' + #13#10 +
        BackendPath + #13#10 +
        '路徑已寫入 %APPDATA%\DeepseekHarnessRust\backend.txt，' +
        '開啟程式後會直接連接這個後端。'
    else
      WizardForm.FinishedLabel.Caption :=
        WizardForm.FinishedLabel.Caption + #13#10#13#10 +
        '尚未偵測到 DeepSeek Harness 後端（dsh），程式目前無法連接後端。' +
        #13#10 +
        '請先安裝官方 DeepSeek Harness：{#HarnessDownloadURL}' + #13#10 +
        '安裝完成後重新執行本安裝程式，或在程式設定裡手動指定 dsh 路徑。';
  end;
end;

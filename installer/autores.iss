; AutoRes per-user installer. Build: iscc /DAppVersion=0.1.1 installer\autores.iss
; The binaries are unpacked to a temporary folder and `autores.exe install` copies them into place,
; because that command can replace copies that open Codex tabs or the watcher are still running.

#ifndef AppVersion
  #error Pass the version, for example /DAppVersion=0.1.1
#endif
#ifndef BinDir
  #define BinDir "..\target\release"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

[Setup]
AppId={{6E0B7C2D-4F1A-4C8E-9B3D-2A5F8E1C7D90}
AppName=AutoRes
AppVersion={#AppVersion}
AppVerName=AutoRes {#AppVersion}
AppPublisherURL=https://github.com/cloim/AutoRes
AppSupportURL=https://github.com/cloim/AutoRes/issues
DefaultDirName={localappdata}\Programs\AutoRes
DisableDirPage=yes
DisableProgramGroupPage=yes
UsePreviousTasks=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#OutputDir}
OutputBaseFilename=AutoRes-Setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
UninstallDisplayName=AutoRes
UninstallDisplayIcon={app}\autores.exe

[Languages]
Name: "korean"; MessagesFile: "compiler:Languages\Korean.isl"

[Tasks]
Name: "antigravity"; Description: "Antigravity CLI(agy) 자동 재개 훅 등록 (Orca 밖에서 직접 실행 시)"; Flags: unchecked

[Files]
Source: "{#BinDir}\autores.exe"; DestDir: "{tmp}"; Flags: ignoreversion
Source: "{#BinDir}\autoresw.exe"; DestDir: "{tmp}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[UninstallRun]
Filename: "{app}\autores.exe"; Parameters: "uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "AutoResUninstall"

[UninstallDelete]
; Placed by `autores.exe install`, not by this setup. A copy still running is left behind.
Type: files; Name: "{app}\autores.exe"
Type: files; Name: "{app}\autoresw.exe"
Type: files; Name: "{app}\autores-codex.exe"
Type: files; Name: "{app}\*.old-*"

[Code]
var
  InstallFailed: Boolean;
  OrcaPath: TNewEdit;

function ReadLog(const Path: String): String;
var
  Raw: AnsiString;
begin
  if LoadStringFromFile(Path, Raw) then
    Result := UTF8Decode(Raw)
  else
    Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
  Log: String;
  InstallArgs: String;
begin
  if CurStep <> ssPostInstall then
    exit;
  WizardForm.StatusLabel.Caption := '감시 작업과 PowerShell 명령을 등록하는 중입니다...';
  Log := ExpandConstant('{tmp}\install.log');
  InstallArgs := 'install';
  if not WizardIsTaskSelected('antigravity') then
    InstallArgs := InstallArgs + ' --no-antigravity';
  if not Exec(ExpandConstant('{cmd}'),
      '/d /s /c ""' + ExpandConstant('{tmp}\autores.exe') + '" ' + InstallArgs + ' > "' + Log + '" 2>&1"',
      ExpandConstant('{tmp}'), SW_HIDE, ewWaitUntilTerminated, ResultCode) or (ResultCode <> 0) then
  begin
    InstallFailed := True;
    SuppressibleMsgBox('AutoRes 설정을 마치지 못했습니다.' + #13#10#13#10 + ReadLog(Log),
      mbCriticalError, MB_OK, IDOK);
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
var
  Text: String;
  ShowOrca: Boolean;
begin
  if CurPageID <> wpFinished then
    exit;
  ShowOrca := not InstallFailed and DirExists(ExpandConstant('{userappdata}\orca'));
  if InstallFailed then
    Text := '설치를 마치지 못했습니다. 설치 파일을 다시 실행해 주세요.'
  else
  begin
    Text := '설치가 끝났습니다. 새 터미널 창부터 바로 사용할 수 있습니다.' + #13#10#13#10 +
      '- codex: 대화형 세션이 자동 재개 대상으로 열립니다.' + #13#10 +
      '- autoresume: 감시 중인 대화 목록과 켜기/끄기' + #13#10 +
      '- autoreset 07:00: 리셋권 사용 예약';
    if ShowOrca then
      Text := Text + #13#10#13#10 + 'Orca를 쓴다면 Agents > Codex > Command에 아래 경로를 붙여 넣으세요.';
  end;
  WizardForm.FinishedLabel.Caption := Text;
  WizardForm.FinishedLabel.AdjustHeight;
  if ShowOrca then
  begin
    // A read-only box shows the whole path and lets the user copy it.
    OrcaPath := TNewEdit.Create(WizardForm);
    OrcaPath.Parent := WizardForm.FinishedPage;
    OrcaPath.Left := WizardForm.FinishedLabel.Left;
    OrcaPath.Top := WizardForm.FinishedLabel.Top + WizardForm.FinishedLabel.Height + ScaleY(8);
    OrcaPath.Width := WizardForm.FinishedLabel.Width;
    OrcaPath.ReadOnly := True;
    OrcaPath.Text := ExpandConstant('{app}\autores-codex.exe');
  end;
end;

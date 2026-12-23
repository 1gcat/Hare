; Hare Inno Setup 安装包。
; xtask 通过 /DAppVersion、/DTargetTriple、/DArchLabel、/DRepoRoot 注入构建参数。

#ifndef AppVersion
  #define AppVersion "0.1.3"
#endif
#ifndef TargetTriple
  #define TargetTriple "x86_64-pc-windows-msvc"
#endif
#ifndef ArchLabel
  #define ArchLabel "x64"
#endif
#ifndef RepoRoot
  #define RepoRoot ".."
#endif

[Setup]
AppId={{C4A9E2B1-7F34-4D8E-9C12-6B8A3E5F2D71}
AppName=Hare
AppVersion={#AppVersion}
AppPublisher=1gcat
AppPublisherURL=https://github.com/1gcat/Hare
AppSupportURL=https://github.com/1gcat/Hare/issues
AppUpdatesURL=https://github.com/1gcat/Hare/releases
DefaultDirName={autopf}\Hare
DefaultGroupName=Hare
DisableProgramGroupPage=yes
LicenseFile={#RepoRoot}\LICENSE
SetupIconFile={#RepoRoot}\app\icons\icon.ico
OutputDir={#RepoRoot}
OutputBaseFilename=Hare-{#AppVersion}-windows-{#ArchLabel}-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
ChangesEnvironment=yes
#if ArchLabel == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#endif

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "filesearchservice"; Description: "Install high-speed NTFS full-disk file search service (indexes fixed NTFS metadata for interactive local users)"; GroupDescription: "Optional features:"; Flags: checkedonce
Name: "addtopath"; Description: "Add 'hare' CLI to system PATH (allows running 'hare' from any terminal)"; GroupDescription: "Optional features:"; Flags: checkedonce

[Files]
Source: "{#RepoRoot}\target\{#TargetTriple}\release\hare-gpui.exe"; DestDir: "{app}"; DestName: "Hare.exe"; Flags: ignoreversion
Source: "{#RepoRoot}\target\{#TargetTriple}\release\hare-fs-daemon.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\target\{#TargetTriple}\release\hare.exe"; DestDir: "{app}\bin"; Flags: ignoreversion
Source: "{#RepoRoot}\app\icons\*"; DestDir: "{app}\icons"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#RepoRoot}\crates\hare-core\locales\*"; DestDir: "{app}\locales"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#RepoRoot}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\PRIVACY.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Hare"; Filename: "{app}\Hare.exe"
Name: "{autodesktop}\Hare"; Filename: "{app}\Hare.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Classes\hare"; ValueType: string; ValueName: ""; ValueData: "URL:Hare Protocol"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\hare"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\hare\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\Hare.exe,0"
Root: HKCU; Subkey: "Software\Classes\hare\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\Hare.exe"" ""%1"""

[Run]
Filename: "{app}\hare-fs-daemon.exe"; Parameters: "install --owner=installer --silent"; Flags: runhidden waituntilterminated; Tasks: filesearchservice
Filename: "{app}\hare-fs-daemon.exe"; Parameters: "uninstall --only-if-owner=installer --silent"; Flags: runhidden waituntilterminated; Tasks: not filesearchservice
Filename: "{app}\Hare.exe"; Description: "{cm:LaunchProgram,Hare}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\Hare.exe"; Flags: nowait runasoriginaluser; Check: ShouldRelaunchAfterSilentUpdate

[UninstallRun]
Filename: "{app}\hare-fs-daemon.exe"; Parameters: "uninstall --only-if-owner=installer --silent"; Flags: runhidden waituntilterminated; RunOnceId: "UninstallFileSearchService"

[Code]
const
  SystemEnvSubKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  SystemPathValueName = 'Path';

function NormalizePathEntry(Entry: String): String;
begin
  Result := Uppercase(RemoveBackslashUnlessRoot(Trim(Entry)));
end;

procedure AddDirToSystemPath(TargetDir: String);
var
  CurrentPath: String;
  Remaining: String;
  Entry: String;
  NormalizedTarget: String;
  NormalizedEntry: String;
  SepPos: Integer;
  NewPath: String;
begin
  NormalizedTarget := NormalizePathEntry(TargetDir);
  if NormalizedTarget = '' then
    exit;

  // 若系统 Path 键已存在但读取失败，直接放弃修改，避免意外覆盖原 PATH。
  if RegValueExists(HKEY_LOCAL_MACHINE, SystemEnvSubKey, SystemPathValueName) then
  begin
    if not RegQueryStringValue(HKEY_LOCAL_MACHINE, SystemEnvSubKey, SystemPathValueName, CurrentPath) then
      exit;
  end
  else
    CurrentPath := '';

  Remaining := CurrentPath;
  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Entry := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;

    NormalizedEntry := NormalizePathEntry(Entry);
    if (NormalizedEntry <> '') and (NormalizedEntry = NormalizedTarget) then
      exit;
  end;

  NewPath := CurrentPath;
  while (Length(NewPath) > 0) and (Copy(NewPath, Length(NewPath), 1) = ';') do
    Delete(NewPath, Length(NewPath), 1);

  if NewPath <> '' then
    NewPath := NewPath + ';';
  NewPath := NewPath + RemoveBackslashUnlessRoot(Trim(TargetDir));

  RegWriteExpandStringValue(HKEY_LOCAL_MACHINE, SystemEnvSubKey, SystemPathValueName, NewPath);
end;

procedure RemoveDirFromSystemPath(TargetDir: String);
var
  CurrentPath: String;
  Remaining: String;
  Entry: String;
  NormalizedTarget: String;
  NormalizedEntry: String;
  SepPos: Integer;
  NewPath: String;
  Changed: Boolean;
begin
  NormalizedTarget := NormalizePathEntry(TargetDir);
  if NormalizedTarget = '' then
    exit;

  if not RegQueryStringValue(HKEY_LOCAL_MACHINE, SystemEnvSubKey, SystemPathValueName, CurrentPath) then
    exit;

  Remaining := CurrentPath;
  NewPath := '';
  Changed := False;

  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Entry := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;

    NormalizedEntry := NormalizePathEntry(Entry);
    if (NormalizedEntry <> '') and (NormalizedEntry = NormalizedTarget) then
    begin
      Changed := True;
    end
    else if Trim(Entry) <> '' then
    begin
      if NewPath <> '' then
        NewPath := NewPath + ';';
      NewPath := NewPath + Entry;
    end;
  end;

  if Changed then
    RegWriteExpandStringValue(HKEY_LOCAL_MACHINE, SystemEnvSubKey, SystemPathValueName, NewPath);
end;

function HasSwitch(SwitchName: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), SwitchName) = 0 then
    begin
      Result := True;
      exit;
    end;
  end;
end;

function GetSwitchValue(SwitchPrefix: String): String;
var
  I: Integer;
  Arg: String;
  PrefixLen: Integer;
begin
  Result := '';
  PrefixLen := Length(SwitchPrefix);
  for I := 1 to ParamCount do
  begin
    Arg := ParamStr(I);
    if (Length(Arg) > PrefixLen) and
       (CompareText(Copy(Arg, 1, PrefixLen), SwitchPrefix) = 0) then
    begin
      Result := Copy(Arg, PrefixLen + 1, MaxInt);
      exit;
    end;
  end;
end;

function ShouldRelaunchAfterSilentUpdate: Boolean;
begin
  Result := HasSwitch('/RELAUNCH');
end;

procedure WaitForHostExitByPid(HostPid: String);
var
  Pid: Integer;
  PidText: String;
  CmdExe: String;
  TasklistExe: String;
  ResultCode: Integer;
  Attempt: Integer;
begin
  Pid := StrToIntDef(Trim(HostPid), 0);
  if Pid <= 0 then
    exit;
  PidText := IntToStr(Pid);
  CmdExe := ExpandConstant('{cmd}');
  TasklistExe := ExpandConstant('{sys}\tasklist.exe');
  // 最多等待约 5 秒（20 × 250ms），让运行中的 Hare 完成退出前清理（配置落盘与插件停机）。
  for Attempt := 1 to 20 do
  begin
    if (not Exec(CmdExe,
      '/C ""' + TasklistExe + '" /FI "PID eq ' + PidText + '" /NH | findstr /C:"' + PidText + '" >nul"',
      '', SW_HIDE, ewWaitUntilTerminated, ResultCode)) or (ResultCode <> 0) then
      break;
    Sleep(250);
  end;
end;

procedure StopRunningHost;
var
  TaskkillExe: String;
  ResultCode: Integer;
begin
  // 不使用 /T：自动更新时 SetupLdr 由 Hare.exe 非提权拉起，/T 会连带杀掉安装器进程树；
  // 优雅退出时主程序已关闭全部插件子进程，兜底终止主程序后插件也会因管道断开自行退出。
  TaskkillExe := ExpandConstant('{sys}\taskkill.exe');
  Exec(TaskkillExe, '/F /IM Hare.exe', '', SW_HIDE,
    ewWaitUntilTerminated, ResultCode);
  Exec(TaskkillExe, '/F /IM hare-gpui.exe', '', SW_HIDE,
    ewWaitUntilTerminated, ResultCode);
end;

procedure StopFileSearchService;
var
  ScExe: String;
  CmdExe: String;
  ResultCode: Integer;
  QueryCode: Integer;
  Attempt: Integer;
begin
  ScExe := ExpandConstant('{sys}\sc.exe');
  CmdExe := ExpandConstant('{cmd}');
  if Exec(ScExe, 'stop HareFileSearch', '', SW_HIDE,
    ewWaitUntilTerminated, ResultCode) then
  begin
    // 0 = 停止指令已下发；1061 = 服务正处于状态切换中，短轮询等待彻底停止（最多约 5 秒）。
    if (ResultCode = 0) or (ResultCode = 1061) then
    begin
      for Attempt := 1 to 20 do
      begin
        if (not Exec(ScExe, 'query HareFileSearch', '', SW_HIDE,
          ewWaitUntilTerminated, QueryCode)) or (QueryCode <> 0) then
          break;
        if Exec(CmdExe,
          '/C ""' + ScExe + '" query HareFileSearch | findstr /C:STOPPED >nul"',
          '', SW_HIDE, ewWaitUntilTerminated, QueryCode) and (QueryCode = 0) then
          break;
        Sleep(250);
      end;
    end;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ReadyFile: String;
  HostPid: String;
begin
  ReadyFile := GetSwitchValue('/HARE_READY_FILE=');
  if ReadyFile <> '' then
  begin
    SaveStringToFile(ReadyFile, 'ready', False);
    HostPid := GetSwitchValue('/HARE_PID=');
    WaitForHostExitByPid(HostPid);
  end;
  StopRunningHost;
  StopFileSearchService;
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningHost;
  Result := True;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  CliBinDir: String;
begin
  if CurStep = ssPostInstall then
  begin
    CliBinDir := ExpandConstant('{app}\bin');
    if WizardIsTaskSelected('addtopath') then
      AddDirToSystemPath(CliBinDir)
    else
      RemoveDirFromSystemPath(CliBinDir);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveDirFromSystemPath(ExpandConstant('{app}\bin'));
end;

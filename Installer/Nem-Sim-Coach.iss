#ifndef AppVersion
  #error "AppVersion must be passed via /DAppVersion=X.Y.Z (no leading v)"
#endif
#ifndef AppVerNumeric
  #error "AppVerNumeric must be passed via /DAppVerNumeric=X.Y.Z.0"
#endif
#ifndef SourceDir
  #error "SourceDir must be passed via /DSourceDir=<absolute path>"
#endif
#ifndef OutputDir
  #error "OutputDir must be passed via /DOutputDir=<absolute path>"
#endif

[Setup]
AppId={{F89782D5-CE29-4977-ABDB-4A62BB3A3B89}
AppName=Nem Sim Coach
AppVersion={#AppVersion}
AppVerName=Nem Sim Coach v{#AppVersion}
AppPublisher=Nemreaper
AppPublisherURL=https://github.com/Nemreaper/Nem-Sim-Coach
AppSupportURL=https://github.com/Nemreaper/Nem-Sim-Coach/issues
AppUpdatesURL=https://github.com/Nemreaper/Nem-Sim-Coach/releases
DefaultDirName={localappdata}\Programs\Nem Sim Coach
DefaultGroupName=Nem Sim Coach
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no
UninstallDisplayName=Nem Sim Coach
UninstallDisplayIcon={app}\NemSimCoach.exe
SetupIconFile=..\App\window\assets\AppIcon.ico
VersionInfoCompany=Nemreaper
VersionInfoProductName=Nem Sim Coach
VersionInfoVersion={#AppVerNumeric}
OutputDir={#OutputDir}
OutputBaseFilename=Nem-Sim-Coach-v{#AppVersion}-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=no

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\NemSimCoach.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\simcoach.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\Nem Sim Coach"; Filename: "{app}\NemSimCoach.exe"
Name: "{autodesktop}\Nem Sim Coach"; Filename: "{app}\NemSimCoach.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\NemSimCoach.exe"; Description: "{cm:LaunchProgram,{#StringChange('Nem Sim Coach', '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: files; Name: "{app}\NemSimCoach.exe.old"
Type: files; Name: "{app}\NemSimCoach.exe.old.*"
Type: files; Name: "{app}\NemSimCoach.exe.new.*"
Type: files; Name: "{app}\simcoach.exe.old"
Type: files; Name: "{app}\simcoach.exe.old.*"
Type: files; Name: "{app}\simcoach.exe.new.*"
Type: files; Name: "{app}\.nem-update-write-probe.*"
Type: dirifempty; Name: "{app}"

[Code]
function IsFileLocked(const FileName: string): Boolean;
var
  Stream: TFileStream;
begin
  Result := False;
  if not FileExists(FileName) then
    Exit;
  try
    Stream := TFileStream.Create(FileName, fmOpenReadWrite or fmShareExclusive);
    try
    finally
      Stream.Free;
    end;
  except
    Result := True;
  end;
end;

function AnyAppBinaryLocked(): Boolean;
begin
  Result := IsFileLocked(ExpandConstant('{app}\NemSimCoach.exe')) or
    IsFileLocked(ExpandConstant('{app}\simcoach.exe'));
end;

function InitializeUninstall(): Boolean;
begin
  Result := True;
  while AnyAppBinaryLocked() do
  begin
    if UninstallSilent then
    begin
      Result := False;
      Exit;
    end;
    if MsgBox('Nem Sim Coach is currently running. Please close it, then click Retry to uninstall.', mbError, MB_RETRYCANCEL) <> IDRETRY then
    begin
      Result := False;
      Exit;
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: string;
begin
  if (CurUninstallStep = usPostUninstall) and (not UninstallSilent) then
  begin
    DataDir := ExpandConstant('{localappdata}\NemSimCoach');
    if DirExists(DataDir) then
    begin
      if MsgBox('Also remove saved settings and local data in:' + #13#10 + DataDir + #13#10#13#10 + 'Choose No to keep your data if you plan to reinstall or use the portable ZIP.', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
        DelTree(DataDir, True, True, True);
    end;
  end;
end;

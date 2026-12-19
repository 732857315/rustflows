; RustFlows Windows 原生安装向导脚本（Inno Setup 6）
; 默认免 UAC 安装到当前用户目录（%LocalAppData%\Programs\RustFlows），
; 既可直接双击使用，又支持后续应用内零权限弹窗原地自动更新。

#ifndef MyAppVersion
  #define MyAppVersion "1.0.10"
#endif
#ifndef MyExePath
  #define MyExePath "..\..\target\x86_64-pc-windows-msvc\release\rustflows.exe"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\..\release-out"
#endif
#ifndef MyOutputBaseFilename
  #define MyOutputBaseFilename "rustflows-v0.8.0-windows-x86_64-setup"
#endif

[Setup]
AppId={{8E9B7F51-4C2B-4A3E-A9D2-732857315001}}
AppName=RustFlows
AppVersion={#MyAppVersion}
AppVerName=RustFlows {#MyAppVersion}
AppPublisher=RustFlows
AppPublisherURL=https://github.com/732857315/rustflows
AppSupportURL=https://github.com/732857315/rustflows/issues
AppUpdatesURL=https://github.com/732857315/rustflows/releases
DefaultDirName={autopf}\RustFlows
DefaultGroupName=RustFlows
AllowNoIcons=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir={#MyOutputDir}
OutputBaseFilename={#MyOutputBaseFilename}
SetupIconFile=..\..\assets\icon.ico
UninstallDisplayIcon={app}\rustflows.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=force
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "installservice"; Description: "Install RustFlows SYSTEM service (supports lock screen, UAC & Ctrl+Alt+Del)"; GroupDescription: "System Service (Admin only):"; Flags: unchecked; Check: IsAdminInstallMode

[Files]
Source: "{#MyExePath}"; DestDir: "{app}"; DestName: "rustflows.exe"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\assets\icon.svg"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\RustFlows"; Filename: "{app}\rustflows.exe"
Name: "{group}\{cm:UninstallProgram,RustFlows}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\RustFlows"; Filename: "{app}\rustflows.exe"; Tasks: desktopicon

[Registry]
; 应用自身会按用户偏好管理开机自启，卸载时确保顺手清理注册表启动项避免残留。
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "RustFlows"; Flags: uninsdeletevalue dontcreatekey

[Run]
Filename: "{app}\rustflows.exe"; Parameters: "service install"; StatusMsg: "Installing RustFlows SYSTEM service..."; Flags: runhidden waituntilterminated; Tasks: installservice
Filename: "{app}\rustflows.exe"; Description: "{cm:LaunchProgram,RustFlows}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\rustflows.exe"; Parameters: "service uninstall"; RunOnceId: "RustFlowsUninstallService"; Flags: runhidden waituntilterminated skipifdoesntexist

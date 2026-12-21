; FastView per-user installer (Inno Setup 6)
; 文件关联由安装器/卸载器通过 fastview.exe --register-assoc / --unregister-assoc 统一写入与清理；
; 安装目录的 fastview.installed 标记让应用启动时不再自行写注册表。

#define MyAppName "FastView"
#define MyAppExeName "fastview.exe"
#ifndef MyVersion
  #define MyVersion "0.0.0"
#endif
#ifndef MyVersionNumeric
  #define MyVersionNumeric "0.0.0.0"
#endif

[Setup]
AppId={{B43C2F1E-9A7D-4E56-8C0B-6D2A9F4E7C13}
AppName={#MyAppName}
AppVersion={#MyVersion}
AppVerName={#MyAppName} {#MyVersion}
AppPublisher=FastView
AppPublisherURL=https://github.com/wsyqn6/fastview
AppSupportURL=https://github.com/wsyqn6/fastview/issues
AppUpdatesURL=https://github.com/wsyqn6/fastview/releases/latest
DefaultDirName={localappdata}\Programs\FastView
DefaultGroupName=FastView
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\target\release
OutputBaseFilename=FastView-Setup-{#MyVersion}-x64
SetupIconFile=..\assets\logo\fastview.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
LicenseFile=..\LICENSE
AppMutex=Local\FastView.SingleInstance
CloseApplications=no
ChangesAssociations=yes
VersionInfoVersion={#MyVersionNumeric}
VersionInfoProductName={#MyAppName}
VersionInfoDescription=FastView Setup

[Languages]
; 语言按系统 UI 自动选择；ChineseSimplified.isl 取自 Inno Setup 6.7.4（6.5.0+ 译文，仓库内自带）
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"

[Tasks]
Name: "startmenuicon"; Description: "{cm:FastViewStartMenuIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "assoc"; Description: "{cm:FastViewAssocTask}"; GroupDescription: "{cm:FastViewAssocGroup}"

[CustomMessages]
english.FastViewStartMenuIcon=Create a &Start Menu shortcut
english.FastViewAssocGroup=File associations
english.FastViewAssocTask=Show FastView in "Open with" (and the Default apps list)
english.FastViewAssocStatus=Registering file associations...
english.FastViewOpenDefaultApps=Open Windows Default apps settings when done
chinesesimplified.FastViewStartMenuIcon=创建开始菜单快捷方式
chinesesimplified.FastViewAssocGroup=文件关联
chinesesimplified.FastViewAssocTask=在「打开方式」中显示 FastView（并加入默认应用列表）
chinesesimplified.FastViewAssocStatus=正在注册文件关联...
chinesesimplified.FastViewOpenDefaultApps=完成后打开 Windows 默认应用设置

[Files]
Source: "..\target\release\fastview.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\assets\fastview.installed"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\FastView"; Filename: "{app}\fastview.exe"; Tasks: startmenuicon
Name: "{group}\卸载 FastView"; Filename: "{uninstallexe}"; Tasks: startmenuicon
Name: "{userdesktop}\FastView"; Filename: "{app}\fastview.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\fastview.exe"; Parameters: "--register-assoc"; StatusMsg: "{cm:FastViewAssocStatus}"; Flags: runhidden waituntilterminated; Tasks: assoc
Filename: "{app}\fastview.exe"; Description: "{cm:LaunchProgram,FastView}"; Flags: nowait postinstall skipifsilent
Filename: "ms-settings:defaultapps?registeredAppUser=FastView"; Description: "{cm:FastViewOpenDefaultApps}"; Flags: shellexec nowait postinstall skipifsilent unchecked; Tasks: assoc

[UninstallRun]
Filename: "{app}\fastview.exe"; Parameters: "--unregister-assoc"; Flags: runhidden waituntilterminated; RunOnceId: "UnregisterAssoc"

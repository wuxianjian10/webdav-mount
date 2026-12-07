; WebDAV Mount 安装包脚本（Inno Setup 6.5+，7.x 亦可）
;
; 编译（在仓库根目录执行）：
;     ISCC.exe installer\webdav-mount.iss
; 产物：
;     dist\WebDAVMount-<版本>-setup.exe
;
; 前置：app\target\release\webdav-mount.exe 必须已经构建好
;       （含内嵌 WinAppSDK 运行时的单 exe，见 README 的「构建单 exe」）。

; 版本号必须与 app/Cargo.toml 的 version 保持一致（发 tag 前务必核对）。
#define AppName        "WebDAV Mount"
#define AppVersion     "0.2.5"
#define AppVersionInfo "0.2.5.0"
#define AppExeName     "webdav-mount.exe"
#define AppIconName    "icon.ico"
; AppId 固定：换版本升级时靠它识别同一个程序，不能随意改。
#define AppId          "{{9F3C1D2E-7B54-4A61-9E2D-5C8A3F6B1D40}"

[Setup]
AppId={#AppId}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
VersionInfoVersion={#AppVersionInfo}
VersionInfoDescription={#AppName} 安装程序

; 默认装到「当前用户的 Program Files」，不需要管理员权限；
; 同时允许用户在向导里改成「所有用户」（会弹 UAC）。
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
DefaultDirName={autopf}\WebDAVMount
DefaultGroupName={#AppName}

ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; WinUI 3 / WinAppSDK 自包含运行时要求 Windows 10 1809 起
MinVersion=10.0.17763

OutputDir=..\dist
OutputBaseFilename=WebDAVMount-{#AppVersion}-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\app\assets\{#AppIconName}
UninstallDisplayIcon={app}\{#AppIconName}

; 明确保留「选择安装目录」向导页（这就是「可更改安装目录」）
DisableDirPage=no
; 不显示语言选择页：按系统语言自动挑（简体中文系统会选 zh）
ShowLanguageDialog=no

[Languages]
Name: "zh"; MessagesFile: "lang\ChineseSimplified.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加任务："

[Files]
; 单 exe 本身已内嵌 WinAppSDK 运行时，不需要额外的 DLL
Source: "..\app\target\release\{#AppExeName}"; DestDir: "{app}"; Flags: ignoreversion
; 图标文件：exe 没有图标资源，快捷方式靠它显示图标
Source: "..\app\assets\{#AppIconName}";        DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}";       Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\{#AppIconName}"
Name: "{group}\卸载 {#AppName}";  Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\{#AppIconName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExeName}"; Description: "启动 {#AppName}"; Flags: nowait postinstall skipifsilent

[Code]
// WinFsp 是否已安装。
// 它的安装程序固定把 InstallDir 写在 32 位视图（WOW6432Node）下，
// 所以这里用 HKLM32 —— 与 app\src\winfsp_probe.rs 的读法保持一致。
function IsWinFspInstalled(): Boolean;
var
  InstallDir: String;
begin
  Result := False;
  if RegQueryStringValue(HKLM32, 'SOFTWARE\WinFsp', 'InstallDir', InstallDir) then
    Result := (InstallDir <> '') and DirExists(InstallDir);
end;

function InitializeSetup(): Boolean;
begin
  Result := True;
  if not IsWinFspInstalled() then
  begin
    if MsgBox('未检测到 WinFsp 驱动。' + #13#10 + #13#10 +
              '{#AppName} 需要 WinFsp 才能把 WebDAV 挂载成盘符。' + #13#10 +
              '本安装包不会安装驱动（按设计复用系统里已有的 WinFsp）。' + #13#10 +
              '装完程序后请先安装 WinFsp：https://winfsp.dev/' + #13#10 + #13#10 +
              '仍然继续安装吗？',
              mbConfirmation, MB_YESNO) = IDNO then
      Result := False;   // 返回 False 即中止安装
  end;
end;

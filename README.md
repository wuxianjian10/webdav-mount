# WebDAV Mount

把 WebDAV 挂载成 Windows **本地磁盘**盘符的工具。Rust + WinUI 3（亚克力玻璃界面）+ WinFsp。

## 功能

- **多配置挂载点**：自定义盘符、只读挂载、Basic / Digest 认证、302 CDN 跳转与认证剥离
- **读缓存**：分块缓存 + LRU、顺序预取、整文件预热、同目录下一集预取、403 退避
- **传输控制**：字节令牌桶限速、并发闸门、超时与重试
- **元数据缓存**：目录 / 文件 / 负缓存 + TTL
- **界面**：挂载点、缓存与传输、运行状态、日志与诊断、设置五个页面
- **系统集成**：开机自启、托盘常驻、日志脱敏与导出、DPAPI 密码保护
- **单 exe 交付**：内嵌 WinAppSDK 自包含运行时，双击即用

## 运行环境

| 项目 | 要求 |
|---|---|
| 系统 | Windows 10 1809（17763）及以上，x64 |
| 驱动 | **WinFsp 2.0+**（运行期必需） |
| 构建 | Rust stable + MSVC 工具链、Python 3 |

> 安装包**不内嵌 WinFsp**（按设计复用系统里已有的安装）。没装驱动时程序能正常启动，但挂载会失败并给出原因。WinFsp 下载：<https://winfsp.dev/>

## 构建单 exe

必须两步——内嵌的运行时包来自第一次构建的产物：

```powershell
cd app
cargo build --release          # 产出 target\release\naui-winappsdk\ 运行时目录
python tools\pack_runtime.py   # 压成 assets\runtime_bundle.bin（约 20 MB）
cargo build --release          # 再次构建，把运行时内嵌进 exe
```

产物：`app\target\release\webdav-mount.exe`（约 23 MB）

### 为什么单 exe 要「解压—复制自身—重启」

WinUI 的资源系统按 **exe 所在目录** 查找 `.pri` 等资源文件。实测只做 activation context 会报 `0x8007007E`；改用 `AddDllDirectory` 或 `SetDllDirectoryW` 能加载 DLL，但 `OnLaunched` 之后进程直接崩溃。

所以 `src/runtime.rs` 的做法是：首次启动把内嵌运行时解压到 `%LOCALAPPDATA%\WebDAVMount\rt\<版本>-<哈希>\`，把自身复制进去，再用 `CreateProcessW` 从那里启动子进程，父进程立即退出。子进程 exe 旁边就是运行时，`naui-winui3` 的自包含激活原样生效，不需要额外 hack。

## 构建安装包

```powershell
ISCC.exe installer\webdav-mount.iss
```

产物：`dist\WebDAVMount-0.1.0-setup.exe`

- 可更改安装目录（向导保留「选择安装目录」页）
- 可勾选创建桌面快捷方式
- 默认按当前用户安装（免管理员），也可在向导里改成「所有用户」
- 启动时检测 WinFsp，未安装则提示，不自动装驱动
- 卸载时保留用户配置与缓存（`%APPDATA%\WebDAVMount`、`%LOCALAPPDATA%\WebDAVMount`）

## 目录结构

```
app/                        正式工程（Rust）
  src/                      config / dpapi / logging / ratelimit / webdav / cache /
                            metacache / fs / mount / tray / ui / runtime
  tools/pack_runtime.py     把 WinAppSDK 运行时打成内嵌资源
  tools/make_icon.py        生成 assets/icon.ico
  assets/                   图标 + 生成的运行时包（后者已 gitignore）
installer/                  Inno Setup 脚本与简体中文语言包
vendor/                     WinFsp 导入库、头文件与 MSI
spike-hello/ spike-winfsp/  早期技术验证工程
.github/workflows/          构建与发布
```

## 测试

```powershell
cd app
cargo test --lib      # 211 项单元测试
```

## 已知限制

- 挂载出来的卷在「此电脑」里**图标可能显示成地球**。卷类型本身是本地磁盘（`GetDriveType` 返回 3、系统里没有 WNet 映射记录），只是 Windows 对 WinFsp 磁盘卷的图标选择如此。
- 旧版本运行时目录（`%LOCALAPPDATA%\WebDAVMount\rt\`）不会自动清理，可手动删除。
- 开机自启写 `HKCU\...\Run`，值为 `"<exe>" --minimized`。

//! 构建脚本：让 `winfsp-*.dll` 变成**延迟加载**依赖。
//!
//! ## 为什么必须延迟加载
//!
//! 我们用自建的 `winfsp-x64.lib` 导入库链接 WinFsp。如果不做延迟加载，
//! `winfsp-x64.dll` 就成了**加载期**依赖——进程启动时 Windows 加载器就要找到它。
//! 而 WinFsp 的 `bin` 目录并不在 PATH 里，于是 exe 一启动就报：
//!
//! ```text
//! error while loading shared libraries: api-ms-win-crt-heap-l1-1-0.dll
//! ```
//!
//! （报错信息具有误导性，真正缺的是 `winfsp-x64.dll`，只是加载器报的是它
//! 第一个解析失败的导入符号对应的 API set。）
//!
//! 延迟加载之后，`winfsp_wrs::init()` 会在运行时从注册表
//! `SOFTWARE\WOW6432Node\WinFsp\InstallDir` 读出安装路径并自己 `LoadLibraryW`，
//! 于是「驱动没装」可以变成一个可捕获的错误，用来给用户友好提示，
//! 而不是进程直接起不来。
//!
//! ## 什么时候才需要 WinFsp
//!
//! 只有真正执行挂载时才需要。UI 启动、配置管理、日志面板、驱动探测都不需要它，
//! 所以延迟加载是「按需依赖」而不只是绕开 PATH 问题。

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let dll = match arch.as_str() {
        "x86_64" => "winfsp-x64.dll",
        "x86" => "winfsp-x86.dll",
        "aarch64" => "winfsp-a64.dll",
        other => panic!("unsupported target arch for WinFsp: {other}"),
    };

    // delayimp 提供 __delayLoadHelper2；/DELAYLOAD 告诉链接器这个 DLL 用延迟解析
    println!("cargo:rustc-link-lib=dylib=delayimp");
    println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");

    // 提醒：这些符号只有在调用到 winfsp_wrs 的函数时才会被解析。
    // 也就是说「首次挂载」这一步如果 WinFsp 没装，会以
    // ERROR_MOD_NOT_FOUND / 延迟加载异常的形式失败，需要在挂载前先做探测。
    println!("cargo:warning=WinFsp 延迟加载已启用：{dll} 将在首次调用时解析");

    embed_resources();
    pack_runtime_bundle();
}

/// 把图标与版本信息嵌进 exe 的资源段。
///
/// ## 为什么必须做
///
/// 实测旧版 exe 的 PE 里**资源目录 RVA=0、大小=0**——一个资源都没有。
/// Windows 取任务栏/窗口图标的方式是读 exe 的第一个 `RT_GROUP_ICON`，
/// 没有就退化成系统默认的通用程序图标；「属性 → 详细信息」里也全是空的。
///
/// ## 为什么用 winresource
///
/// 它内部用 `res` crate 纯 Rust 拼出 `.res`（COFF 资源文件），
/// 不需要 Windows SDK 的 `rc.exe`，所以 GitHub Actions 上不用额外装东西。
///
/// ## 刻意不加 manifest
///
/// WinAppSDK 的激活靠 `src/runtime.rs` 的自举（解压运行时 + activation context），
/// 运行时目录里自带 manifest。往 exe 里塞一个 application manifest
/// 会和自举路径打架，所以这里只放图标和版本信息。
fn embed_resources() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR 未设置"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR 未设置"));
    let icon = manifest_dir.join("assets").join("icon.ico");

    println!("cargo:rerun-if-changed=assets/icon.ico");
    if !icon.is_file() {
        println!(
            "cargo:warning=assets/icon.ico 不存在，本次构建的 exe 没有图标（任务栏会显示默认图标）"
        );
        return;
    }

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());

    let mut res = winresource::WindowsResource::new();
    res.set_output_directory(&out_dir.to_string_lossy());

    // winresource 默认靠 `reg query` 找 Windows SDK 的 rc.exe。
    // 实测本机沙箱拦了 reg.exe，它就报「系统找不到指定的路径」并静默跳过，
    // 所以这里自己扫盘定位，扫不到再退回它的默认逻辑。
    match find_rc_exe() {
        Some(rc) => {
            if let Some(dir) = rc.parent() {
                println!("cargo:warning=使用资源编译器 {}", rc.display());
                res.set_toolkit_path(&dir.to_string_lossy());
            }
        }
        None => {
            println!(
                "cargo:warning=没扫到 Windows SDK 的 rc.exe，交给 winresource 自行查找（可能失败）"
            );
        }
    }

    res.set_icon(&icon.to_string_lossy());
    res.set("FileDescription", "WebDAV 挂载工具");
    res.set("ProductName", "WebDAV Mount");
    res.set("CompanyName", "wuxianjian10");
    res.set("LegalCopyright", "MIT License");
    res.set("OriginalFilename", "webdav-mount.exe");
    res.set("InternalName", "webdav-mount");
    res.set("FileVersion", &version);
    res.set("ProductVersion", &version);

    // 只给主程序嵌资源：`compile()` 会给 crate 里所有 target（包括 lib 和
    // 临时工具 bin）都挂上 .res，没有意义。
    if let Err(e) = res.compile_for("webdav-mount") {
        // 图标只是锦上添花，失败不该让整个构建挂掉。
        println!("cargo:warning=嵌入图标资源失败：{e}（exe 将使用系统默认图标）");
    }
}

/// 找 Windows SDK 的 `rc.exe`。
///
/// 优先级：`RC_PATH` 环境变量 > 扫常见 Kits 根目录（取版本号最大的）。
/// 架构子目录按目标架构选（x86_64 → `x64`）。
fn find_rc_exe() -> Option<PathBuf> {
    if let Some(p) = env::var_os("RC_PATH") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }

    let arch_dir = match env::var("CARGO_CFG_TARGET_ARCH")
        .unwrap_or_default()
        .as_str()
    {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => "x86",
    };

    let mut best: Option<([u32; 4], PathBuf)> = None;
    for root in [
        r"C:\Program Files (x86)\Windows Kits\10",
        r"C:\Program Files\Windows Kits\10",
    ] {
        let bin = PathBuf::from(root).join("bin");
        let Ok(entries) = fs::read_dir(&bin) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(key) = parse_version(&name) else {
                continue;
            };
            let rc = entry.path().join(arch_dir).join("rc.exe");
            if !rc.is_file() {
                continue;
            }
            if best.as_ref().map_or(true, |(k, _)| key > *k) {
                best = Some((key, rc));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// 解析 `10.0.26100.0` 形式的目录名，用于比较 SDK 新旧。
fn parse_version(name: &str) -> Option<[u32; 4]> {
    let mut out = [0u32; 4];
    let mut it = name.split('.');
    for slot in out.iter_mut() {
        *slot = it.next()?.parse().ok()?;
    }
    if it.next().is_some() {
        return None;
    }
    Some(out)
}

/// 把 WinAppSDK 自包含运行时内嵌进 exe（仅 release）。
///
/// ## 为什么分两步
///
/// 运行时包由 naui 的 build.rs 放到 `target/<profile>/naui-winappsdk/`，
/// 但它和我们的 build.rs 是**并行**执行的，不能在 build.rs 里去读那个目录——
/// 首次构建时它可能还不存在（实测就是如此）。
///
/// 所以流程是显式的两步：
///
/// 1. `cargo build --release` —— 产出 exe，同时 naui 把运行时包放到
///    `target/release/naui-winappsdk/`；
/// 2. `python tools/pack_runtime.py` —— 把那个目录压成 `assets/runtime_bundle.bin`；
/// 3. 再 `cargo build --release` —— 这次 build.rs 发现 `assets/` 里有包，把它内嵌进去。
///
/// ## 为什么 debug 不内嵌
///
/// 包体 57 MB（210 个文件），压缩后仍有 20 MB 以上。debug 也内嵌的话，
/// 每次改一行代码都要重新链接几十 MB 的 exe。debug 下 exe 旁边本来就有
/// naui 放好的运行时包，直接用即可。
///
/// ## 包格式
///
/// 由 `tools/pack_runtime.py` 生成，格式说明见 `src/runtime.rs`。
fn pack_runtime_bundle() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR 未设置"));
    let profile = env::var("PROFILE").unwrap_or_default();
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR 未设置"));

    let bin_path = out_dir.join("runtime_bundle.bin");
    let info_path = out_dir.join("runtime_bundle.txt");

    let src_bin = manifest_dir.join("assets").join("runtime_bundle.bin");
    let src_info = manifest_dir.join("assets").join("runtime_bundle.txt");

    println!("cargo:rerun-if-changed=assets/runtime_bundle.bin");
    println!("cargo:rerun-if-changed=assets/runtime_bundle.txt");

    if profile != "release" {
        fs::write(&bin_path, b"").expect("写空包失败");
        fs::write(&info_path, "absent\n").expect("写标记失败");
        return;
    }

    if !src_bin.is_file() || !src_info.is_file() {
        println!(
            "cargo:warning=assets/ 里没有 runtime_bundle.bin：本次构建的 exe 不含 WinAppSDK 运行时。\
             先 `cargo build --release`，再 `python tools/pack_runtime.py`，然后重新构建"
        );
        fs::write(&bin_path, b"").expect("写空包失败");
        fs::write(&info_path, "absent\n").expect("写标记失败");
        return;
    }

    fs::copy(&src_bin, &bin_path).expect("复制运行时包失败");
    fs::copy(&src_info, &info_path).expect("复制运行时标记失败");

    let size = fs::metadata(&bin_path).map(|m| m.len()).unwrap_or(0);
    println!(
        "cargo:warning=已内嵌 WinAppSDK 运行时：{:.1} MB",
        size as f64 / (1024.0 * 1024.0)
    );
}

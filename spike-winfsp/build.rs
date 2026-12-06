//! WinFsp 的 DLL 不在系统 PATH 里，也不和 exe 同目录，
//! 所以必须延迟加载：进程先正常启动，再由 `winfsp_wrs::init()`
//! 从注册表读出安装路径并 LoadLibrary。
//! 不加这个的话，exe 会在启动阶段就因为找不到 winfsp-x64.dll 而失败。

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let dll = match arch.as_str() {
        "x86_64" => "winfsp-x64.dll",
        "x86" => "winfsp-x86.dll",
        "aarch64" => "winfsp-a64.dll",
        other => panic!("unsupported arch: {other}"),
    };

    println!("cargo:rustc-link-lib=dylib=delayimp");
    println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
}

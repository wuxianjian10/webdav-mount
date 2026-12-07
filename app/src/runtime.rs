//! 单 exe 自举：把内嵌的 WinAppSDK 运行时解压出来，并从那里重新启动自己。
//!
//! ## 为什么必须「重新启动」而不是「就地激活」
//!
//! 第一版实现是就地激活：解压运行时 → 创建 activation context → 把解压目录
//! 加进 DLL 搜索路径。实测走到 `Application::Start` 就失败：
//!
//! - 不加 DLL 目录：报 `0x8007007E`（找不到模块）——activation context 只负责
//!   把「WinRT 类名 → DLL 文件名」映射出来，真正加载 `Microsoft.UI.Xaml.dll`
//!   时走的是标准 DLL 搜索路径，而解压目录不在其中；
//! - 加上 DLL 目录（`AddDllDirectory` + `SetDefaultDllDirectories`）：
//!   DLL 能加载了，但 `OnLaunched` 之后进程直接崩溃；
//! - 换成 `SetDllDirectoryW`：`Application::Start` 通过，`OnLaunched` 之后仍然崩溃。
//!
//! 对照实验把 exe 放进解压目录里跑就一切正常。可见 WinUI（准确说是 XAML 的
//! 资源系统）会按 **exe 所在目录** 找 `.pri` 等资源文件，光把 DLL 搜索路径指过去不够。
//!
//! 所以最终方案是自举：
//!
//! 1. 首次启动时把内嵌运行时解压到 `%LOCALAPPDATA%\WebDAVMount\rt\<版本>-<哈希>\`；
//! 2. 把当前 exe 复制到那个目录（已存在且一致就跳过）；
//! 3. 用 `CreateProcessW` 从那个目录启动自己，透传命令行参数；
//! 4. 父进程立即退出——真正干活的子进程 exe 旁边就是运行时，
//!    `naui-winui3` 的自包含激活逻辑原样生效，不需要我们再做任何 hack。
//!
//! 子进程启动后发现自己已经在运行时目录里（[`should_bootstrap`] 返回 `false`），
//! 于是正常走主流程，不会无限自举。
//!
//! ## 父进程不能持有单实例锁
//!
//! 自举必须发生在 `main` 里**获取单实例互斥量之前**：子进程要自己拿锁。
//! 这也正好符合预期行为——已经有实例在跑时，用户再双击一次，
//! 子进程会检测到锁并让已有实例把窗口显示出来。

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::System::Threading::{
    CreateProcessW, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
};

/// 内嵌的运行时包（release 下有内容，debug 下为空）。
static BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/runtime_bundle.bin"));
/// 第一行 `present` 或 `absent`；第二行是内容哈希（十六进制）。
static BUNDLE_INFO: &str = include_str!(concat!(env!("OUT_DIR"), "/runtime_bundle.txt"));

/// 包格式魔数，必须与 `tools/pack_runtime.py` 一致。
const MAGIC: &[u8; 8] = b"WDMRTB01";

/// manifest 文件名（naui 生成的 reg-free WinRT 清单）。
const MANIFEST_FILE: &str = naui_winui3::self_contained::SelfContained::MANIFEST_FILE;

/// 标记「这套运行时已完整解压」的文件名。
const READY_FILE: &str = ".ready";

/// 运行时目录里 exe 副本的文件名。
const APP_EXE_NAME: &str = "webdav-mount.exe";

/// 本次构建是否内嵌了运行时包。
pub fn has_embedded_bundle() -> bool {
    BUNDLE_INFO.lines().next().map(|l| l.trim()) == Some("present")
}

/// 内嵌包的内容哈希（十六进制），用于目录命名与完整性标记。
fn bundle_hash() -> Result<&'static str> {
    BUNDLE_INFO
        .lines()
        .nth(1)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("runtime_bundle.txt 缺少哈希行")
}

/// 运行时解压目标目录。
pub fn runtime_target_dir() -> Result<PathBuf> {
    let hash = bundle_hash()?;
    let version = naui_winui3::self_contained::SelfContained::WINDOWS_APP_SDK_VERSION;
    Ok(crate::paths::runtime_dir().join(format!("{version}-{hash}")))
}

/// 当前进程是否需要自举。
///
/// 三个条件同时满足才需要：
/// - 这个构建内嵌了运行时包（release）；
/// - 当前 exe 旁边没有现成的运行时包（绿色目录部署时直接用旁边的，不折腾）；
/// - 当前 exe 不在运行时目录里（否则子进程会无限自举）。
pub fn should_bootstrap() -> bool {
    if !has_embedded_bundle() {
        return false;
    }
    let Ok(current) = std::env::current_exe() else {
        return false;
    };
    if has_runtime_beside(&current) {
        return false;
    }
    match (runtime_target_dir(), current.parent()) {
        (Ok(target), Some(parent)) => !same_dir(parent, &target),
        _ => false,
    }
}

/// exe 旁边是否已经有一整套运行时（manifest + 入口 DLL）。
fn has_runtime_beside(exe: &Path) -> bool {
    let Some(dir) = exe.parent() else {
        return false;
    };
    dir.join(MANIFEST_FILE).is_file() && dir.join("Microsoft.WindowsAppRuntime.dll").is_file()
}

/// 两个目录是否是同一个（忽略大小写与尾部分隔符差异）。
fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// 执行自举：解压运行时 → 复制自身 → 从运行时目录启动子进程。
///
/// 返回 `Ok(())` 时调用方应当立即退出进程（子进程已经接手）。
pub fn bootstrap() -> Result<()> {
    let dir = ensure_extracted()?;

    let current = std::env::current_exe().context("取当前 exe 路径失败")?;
    let target_exe = dir.join(APP_EXE_NAME);
    copy_self(&current, &target_exe)?;

    // 子进程跑在 rt\<版本>\ 里，`current_exe()` 不再是用户双击的那个 exe。
    // 便携模式判定要看的是「用户双击的那个 exe 在哪」，所以把原始目录传过去。
    // CreateProcessW 的 lpEnvironment 传 None → 子进程继承父进程环境。
    if let Some(parent) = current.parent() {
        std::env::set_var(crate::paths::APP_DIR_ENV, parent);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let command_line = build_command_line(&target_exe, &args);

    spawn(&target_exe, &command_line)?;
    tracing::info!(
        "已自举：子进程 {} 已启动（参数 {} 个）",
        target_exe.display(),
        args.len()
    );
    Ok(())
}

/// 把当前 exe 复制到运行时目录。
///
/// 目标已存在且与源一致时跳过：每次启动都复制 24 MB 既慢又没必要。
/// 目标正在运行（另一个实例）时复制会失败——那说明目标本来就是可用的，忽略即可。
fn copy_self(source: &Path, target: &Path) -> Result<()> {
    if is_same_file(source, target) {
        return Ok(());
    }

    // 先写到临时文件再改名：避免「复制到一半被读到/被执行」。
    let tmp = target.with_extension(format!("new-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    fs::copy(source, &tmp).with_context(|| format!("复制 exe 到 {} 失败", tmp.display()))?;

    match fs::rename(&tmp, target) {
        Ok(()) => {
            tracing::info!("已把 exe 复制到运行时目录：{}", target.display());
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            if target.is_file() {
                // 目标被占用（正在运行）：用旧副本即可，它和运行时是配套的。
                tracing::warn!("无法替换运行时目录里的 exe（{e}），沿用已有副本");
                Ok(())
            } else {
                Err(e).with_context(|| format!("把 exe 放到 {} 失败", target.display()))
            }
        }
    }
}

/// 两个路径是否指向同一份内容（长度相同即视为同一份）。
///
/// 不做逐字节比对：exe 每次构建大小几乎必然不同，
/// 真要逐字节读 24 MB 反而拖慢启动。
fn is_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.len() == mb.len(),
        _ => false,
    }
}

/// 拼出子进程的命令行：exe 路径加引号，参数各自按需加引号。
fn build_command_line(exe: &Path, args: &[String]) -> Vec<u16> {
    let mut line = String::new();
    line.push('"');
    line.push_str(&exe.to_string_lossy());
    line.push('"');
    for arg in args {
        line.push(' ');
        if arg.is_empty() || arg.contains([' ', '\t', '"']) {
            line.push('"');
            // 内部引号按 CommandLineToArgvW 的规则转义（反斜杠 + 引号）
            for ch in arg.chars() {
                if ch == '"' {
                    line.push('\\');
                }
                line.push(ch);
            }
            line.push('"');
        } else {
            line.push_str(arg);
        }
    }
    line.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 启动子进程（不等待）。
fn spawn(exe: &Path, command_line: &[u16]) -> Result<()> {
    let exe_wide: Vec<u16> = exe
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut startup = STARTUPINFOW::default();
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process_info = PROCESS_INFORMATION::default();

    // SAFETY: 两个字符串都以 NUL 结尾；CreateProcessW 可能改写命令行缓冲区，
    // 所以传的是可变指针而不是常量指针
    let created = unsafe {
        CreateProcessW(
            PCWSTR(exe_wide.as_ptr()),
            Some(PWSTR(command_line.as_ptr() as *mut u16)),
            None,
            None,
            false,
            // CREATE_NO_WINDOW：万一 exe 是控制台子系统（或被别的构建配置改成那样），
            // 子进程也不会带出一个黑框。
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup,
            &mut process_info,
        )
    };

    match created {
        Ok(()) => {
            // SAFETY: 句柄由 CreateProcessW 成功返回后有效
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(process_info.hProcess);
                let _ = windows::Win32::Foundation::CloseHandle(process_info.hThread);
            }
            Ok(())
        }
        Err(e) => Err(anyhow::anyhow!("启动子进程失败（{}）：{e}", exe.display())),
    }
}

/// 确保运行时已解压到目标目录，返回该目录。
pub fn ensure_extracted() -> Result<PathBuf> {
    let dir = runtime_target_dir()?;
    let hash = bundle_hash()?;

    if is_ready(&dir, hash) {
        return Ok(dir);
    }

    let parent = dir
        .parent()
        .context("运行时目录没有父目录")?
        .to_path_buf();
    fs::create_dir_all(&parent)
        .with_context(|| format!("创建目录失败：{}", parent.display()))?;

    // 先解压到临时目录，成功后再整体改名：避免「解压到一半被杀」留下半套运行时。
    let tmp = dir.with_extension(format!("tmp-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).with_context(|| format!("创建临时目录失败：{}", tmp.display()))?;

    let result = (|| -> Result<()> {
        extract(BUNDLE, &tmp)?;
        fs::write(tmp.join(READY_FILE), hash)?;
        Ok(())
    })();

    if let Err(e) = result {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e).context("解压内嵌运行时失败");
    }

    // 目标目录可能是旧版本或上次崩溃的残留：先删掉再改名。
    if dir.exists() {
        if let Err(e) = fs::remove_dir_all(&dir) {
            if is_ready(&dir, hash) {
                // 删不掉但内容完整（可能正被另一个实例使用）：直接用它。
                let _ = fs::remove_dir_all(&tmp);
                return Ok(dir);
            }
            let _ = fs::remove_dir_all(&tmp);
            return Err(e).with_context(|| format!("清理旧运行时目录失败：{}", dir.display()));
        }
    }

    fs::rename(&tmp, &dir)
        .with_context(|| format!("把临时目录改名为 {} 失败", dir.display()))?;

    Ok(dir)
}

/// 目录里的运行时是否完整、且与当前内嵌包一致。
fn is_ready(dir: &Path, hash: &str) -> bool {
    if !dir.join(READY_FILE).is_file() || !dir.join(MANIFEST_FILE).is_file() {
        return false;
    }
    fs::read_to_string(dir.join(READY_FILE))
        .map(|s| s.trim() == hash)
        .unwrap_or(false)
}

/// 把内嵌包解压到 `dest`。
fn extract(blob: &[u8], dest: &Path) -> Result<()> {
    if blob.len() < MAGIC.len() || &blob[..MAGIC.len()] != MAGIC {
        bail!("内嵌运行时包格式不正确（魔数不匹配）");
    }
    let mut decoder = flate2::read::DeflateDecoder::new(&blob[MAGIC.len()..]);

    let mut payload = Vec::new();
    decoder
        .read_to_end(&mut payload)
        .context("解压 deflate 数据失败")?;

    let mut cur = 0usize;
    let file_count = read_u32(&payload, &mut cur)?;

    for index in 0..file_count {
        let path_len = read_u16(&payload, &mut cur)? as usize;
        let rel = read_slice(&payload, &mut cur, path_len)?;
        let rel = std::str::from_utf8(rel).context("路径不是合法 UTF-8")?;
        let data_len = read_u32(&payload, &mut cur)? as usize;
        let data = read_slice(&payload, &mut cur, data_len)?;

        let target = safe_join(dest, rel)
            .with_context(|| format!("第 {index} 个文件的路径不安全：{rel}"))?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建目录失败：{}", parent.display()))?;
        }
        fs::write(&target, data).with_context(|| format!("写入文件失败：{}", target.display()))?;
    }

    Ok(())
}

/// 把包内相对路径安全地拼到 `base` 下：拒绝绝对路径和 `..`。
///
/// 包是我们自己打的，但解压代码不应该假设这一点——
/// 一个被篡改的 exe 不该有机会往任意目录写文件。
fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
    let mut out = base.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains('\\') || part.contains(':') {
            bail!("非法路径片段：{part}");
        }
        out.push(part);
    }
    if out == base {
        bail!("路径为空");
    }
    Ok(out)
}

fn read_u16(buf: &[u8], cur: &mut usize) -> Result<u16> {
    let bytes = read_slice(buf, cur, 2)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(buf: &[u8], cur: &mut usize) -> Result<u32> {
    let bytes = read_slice(buf, cur, 4)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_slice<'a>(buf: &'a [u8], cur: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = cur.checked_add(len).context("长度溢出")?;
    if end > buf.len() {
        bail!("内嵌运行时包已损坏（读取越界）");
    }
    let out = &buf[*cur..end];
    *cur = end;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_join_rejects_traversal() {
        let base = Path::new("C:\\base");
        assert!(safe_join(base, "../evil.dll").is_err());
        assert!(safe_join(base, "a/../../b").is_err());
        assert!(safe_join(base, "C:/abs.dll").is_err());
        assert!(safe_join(base, "a\\b").is_err());
        assert!(safe_join(base, "").is_err());
    }

    #[test]
    fn safe_join_accepts_normal_paths() {
        let base = Path::new("C:\\base");
        let p = safe_join(base, "Microsoft.UI.Xaml.dll").unwrap();
        assert_eq!(p, base.join("Microsoft.UI.Xaml.dll"));

        let p = safe_join(base, "zh-CN/Resources.pri").unwrap();
        assert_eq!(p, base.join("zh-CN").join("Resources.pri"));

        let p = safe_join(base, "./a/./b.dll").unwrap();
        assert_eq!(p, base.join("a").join("b.dll"));
    }

    #[test]
    fn extract_rejects_bad_magic() {
        let tmp = std::env::temp_dir().join("wdm-runtime-badmagic");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        assert!(extract(b"NOTMAGIC", &tmp).is_err());
        assert!(extract(b"", &tmp).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn extract_rejects_truncated_payload() {
        let tmp = std::env::temp_dir().join("wdm-runtime-trunc");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mut blob = MAGIC.to_vec();
        blob.extend_from_slice(&[0u8; 16]);
        assert!(extract(&blob, &tmp).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn roundtrip_extract_writes_files() {
        // 手工造一个包：1 个文件 "a/b.txt"
        let mut payload: Vec<u8> = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        let rel = "a/b.txt".as_bytes();
        payload.extend_from_slice(&(rel.len() as u16).to_le_bytes());
        payload.extend_from_slice(rel);
        let data = b"hello";
        payload.extend_from_slice(&(data.len() as u32).to_le_bytes());
        payload.extend_from_slice(data);

        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &payload).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut blob = MAGIC.to_vec();
        blob.extend_from_slice(&compressed);

        let tmp = std::env::temp_dir().join("wdm-runtime-roundtrip");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        extract(&blob, &tmp).unwrap();
        let written = fs::read(tmp.join("a").join("b.txt")).unwrap();
        assert_eq!(written, data);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bundle_info_shape() {
        let first = BUNDLE_INFO.lines().next().unwrap_or("").trim();
        assert!(first == "present" || first == "absent", "第一行：{first}");
        if first == "present" {
            assert!(bundle_hash().is_ok());
            assert!(runtime_target_dir().is_ok());
        }
    }

    #[test]
    fn same_dir_ignores_case_and_trailing_separator() {
        assert!(same_dir(Path::new("C:\\a\\b"), Path::new("c:\\A\\B\\")));
        assert!(!same_dir(Path::new("C:\\a\\b"), Path::new("C:\\a\\bc")));
    }

    #[test]
    fn command_line_quotes_exe_and_spaced_args() {
        let line = build_command_line(
            Path::new("C:\\Program Files\\app\\webdav-mount.exe"),
            &["--minimized".to_string()],
        );
        let s = String::from_utf16_lossy(&line);
        assert!(
            s.starts_with("\"C:\\Program Files\\app\\webdav-mount.exe\""),
            "{s}"
        );
        assert!(s.ends_with(" --minimized\0"), "{s}");
    }

    #[test]
    fn command_line_quotes_args_with_spaces_and_escapes_quotes() {
        let line = build_command_line(
            Path::new("C:\\app.exe"),
            &["a b".to_string(), "say\"hi".to_string(), String::new()],
        );
        let s = String::from_utf16_lossy(&line);
        assert!(s.contains("\"a b\""), "{s}");
        assert!(s.contains("\"say\\\"hi\""), "{s}");
        assert!(s.contains(" \"\""), "空参数应写成一对引号：{s}");
    }

    #[test]
    fn has_runtime_beside_detects_missing_files() {
        let tmp = std::env::temp_dir().join("wdm-runtime-beside");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let fake_exe = tmp.join("app.exe");
        fs::write(&fake_exe, b"x").unwrap();

        assert!(!has_runtime_beside(&fake_exe));

        fs::write(tmp.join(MANIFEST_FILE), b"x").unwrap();
        assert!(!has_runtime_beside(&fake_exe), "只有 manifest 还不够");

        fs::write(tmp.join("Microsoft.WindowsAppRuntime.dll"), b"x").unwrap();
        assert!(has_runtime_beside(&fake_exe));

        let _ = fs::remove_dir_all(&tmp);
    }
}

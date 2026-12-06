//! 自动发现点播软件的状态接口。
//!
//! ## 为什么需要它
//!
//! [`crate::playlist`] 需要一个状态接口地址。手填地址有两个问题：
//!
//! 1. 用户不知道该填什么——点播软件的端口可能是 8080，也可能被改过；
//! 2. 端口会变：用户改了 `port` 配置、或者同时跑了两份，手填的地址就失效了。
//!
//! 所以这里改成**从进程反推**：找到点播软件的进程 → 拿到它监听的端口 →
//! 逐个试探哪个端口响应状态接口。
//!
//! ## 判定标准（宁可找不到，不能找错）
//!
//! 不能只靠「进程名叫 node」就认定——用户机器上可能有十几个 node 进程。
//! 必须是**响应内容对得上**才算数：
//!
//! - 进程是 `node.exe`（或带 `douyu` 字样的可执行文件）；
//! - 进程**正在监听**某个本地 TCP 端口；
//! - 对该端口请求 `/api/state` 返回 2xx；
//! - 响应体能解析成 [`PlaylistState`]，且片库非空。
//!
//! 四条都满足才返回地址。任何一条不满足就跳过这个端口继续试下一个。
//!
//! ## 为什么不用 WMI 查命令行
//!
//! WMI 查 `Win32_Process.CommandLine` 需要 COM 初始化、且在某些权限下拿不到，
//! 还慢。更关键的是：命令行里有路径也**不等于**知道端口。
//! 直接从监听端口反推 + 试探响应，既快又准。
//!
//! ## 失败怎么办
//!
//! 返回 `None`，调用方回落到配置里的手填地址。发现失败不是错误。

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCP_STATE_LISTEN, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
    TH32CS_SNAPPROCESS,
};

/// 一个候选：进程 + 它监听的端口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub pid: u32,
    pub name: String,
    /// 进程镜像完整路径（拿不到时为空）。
    pub image: String,
    pub ports: Vec<u16>,
}

/// 额外的匹配条件（来自用户设置）。
#[derive(Debug, Clone, Default)]
pub struct MatchRules {
    /// 自定义进程名。空表示不额外匹配。
    pub extra_names: Vec<String>,
    /// 自定义软件路径（exe 或其所在目录）。空表示不按路径匹配。
    pub app_path: String,
}

impl MatchRules {
    /// 从逗号/分号/换行分隔的文本里解析进程名。
    pub fn parse_names(raw: &str) -> Vec<String> {
        raw.split([',', ';', '\n', '\r', '，', '；'])
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()
    }
}

/// 找到的接口地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    pub url: String,
    pub pid: u32,
    pub name: String,
    pub port: u16,
}

impl Discovered {
    pub fn describe(&self) -> String {
        format!(
            "已自动识别：{}（PID {}）监听 {}，状态接口 {}",
            self.name, self.pid, self.port, self.url
        )
    }
}

/// 进程名是否匹配自定义规则。
///
/// 大小写不敏感；支持用户只写主干名（`DouyuVod` 能匹配 `DouyuVod.exe`）。
pub fn matches_extra_name(name: &str, extra: &[String]) -> bool {
    if extra.is_empty() {
        return false;
    }
    let n = name.trim().to_ascii_lowercase();
    let stem = n.strip_suffix(".exe").unwrap_or(&n);
    extra.iter().any(|e| {
        let want = e.trim().to_ascii_lowercase();
        if want.is_empty() {
            return false;
        }
        let want_stem = want.strip_suffix(".exe").unwrap_or(&want);
        n == want || stem == want_stem
    })
}

/// 进程镜像路径是否落在用户指定的软件路径下。
///
/// `app_path` 可以是 exe 本身，也可以是它的安装目录：
/// 传目录时按「路径前缀」匹配，传 exe 时按「完全相等或同目录」匹配。
/// 统一成前缀比较最实用——用户通常复制的是安装目录。
pub fn matches_app_path(image: &str, app_path: &str) -> bool {
    let want = app_path.trim();
    if want.is_empty() || image.trim().is_empty() {
        return false;
    }
    let norm = |s: &str| {
        s.trim()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_ascii_lowercase()
    };
    let img = norm(image);
    let w = norm(want);
    if img == w {
        return true;
    }
    // 目录前缀：必须是完整路径段，避免 `C:\app` 误匹配 `C:\apple\x.exe`
    img.starts_with(&format!("{w}\\"))
}
///
/// 实测本机进程名是 **`斗鱼点播影院`**（Electron 打包，5 个实例：主进程 +
/// 渲染/工具子进程），另有 `DouyuVodLauncher-...` 启动器与若干 `node` 进程。
///
/// 匹配规则按可靠性排序：
///
/// 1. 名字含 `斗鱼点播影院` / `douyuvod` / `douyu-vod` / `douyu_vod`——最准；
/// 2. 名字含 `douyu` 且含 `vod`（覆盖 `DouyuVodLauncher-1.0.81-x64-...` 这类启动器）；
/// 3. `node.exe`——兜底，覆盖用户直接用 node 跑服务的情况。
///
/// **为什么要兜底但不能只靠兜底**：`node` 进程本机有 4 个，
/// 全靠名字会把它们都当候选。所以真正的判定在 [`probe`]——
/// 必须响应 `/api/state` 且片库非空才算数。名字只是用来减少试探次数。
pub fn is_candidate_name(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    if n.is_empty() {
        return false;
    }
    // 中文进程名：原样匹配（to_ascii_lowercase 不影响中文）
    if name.contains("斗鱼点播影院") || name.contains("点播影院") {
        return true;
    }
    if n.contains("douyuvod") || n.contains("douyu-vod") || n.contains("douyu_vod") {
        return true;
    }
    if n.contains("douyu") && n.contains("vod") {
        return true;
    }
    n == "node.exe" || n == "node"
}

/// 枚举所有进程，返回 `pid → (进程名, 镜像路径)`。
///
/// 镜像路径用 `QueryFullProcessImageNameW` 取；拿不到（权限不足、
/// 进程已退出）时留空——**不因此跳过该进程**，名字匹配仍然有效。
///
/// 失败返回空表——发现流程退化成「只在配置地址上试」。
pub fn list_processes() -> HashMap<u32, (String, String)> {
    let mut out = HashMap::new();
    // SAFETY: 标准的 ToolHelp 用法。快照句柄用完必须 CloseHandle。
    unsafe {
        let snap: HANDLE = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(h) => h,
            Err(e) => {
                tracing::debug!("创建进程快照失败：{e}");
                return out;
            }
        };
        if snap.is_invalid() {
            return out;
        }

        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = OsString::from_wide(&entry.szExeFile[..len])
                    .to_string_lossy()
                    .to_string();
                let pid = entry.th32ProcessID;
                out.insert(pid, (name, image_path_of(pid)));
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// 取进程镜像路径。失败返回空串。
///
/// 用 `QueryFullProcessImageNameW` 而不是 `K32GetModuleFileNameExW`：
/// 前者只需要 `PROCESS_QUERY_LIMITED_INFORMATION`，跨进程读别人的模块列表
/// 反而要更高权限，Electron 子进程经常拿不到。
fn image_path_of(pid: u32) -> String {
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::core::PWSTR;

    // SAFETY: 打开后必须 CloseHandle；缓冲区长度按实际容量传。
    unsafe {
        let h = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(_) => return String::new(),
        };
        if h.is_invalid() {
            return String::new();
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 {
            return String::new();
        }
        let n = (len as usize).min(buf.len());
        OsString::from_wide(&buf[..n])
            .to_string_lossy()
            .to_string()
    }
}

/// 枚举所有处于 LISTEN 状态的本地 TCP 端口，返回 `pid → 端口列表`。
///
/// 端口在 `MIB_TCPROW_OWNER_PID.dwLocalPort` 里是**网络字节序**，
/// 必须按字节翻转后再用——这一点搞错会拿到完全无关的端口。
pub fn listening_ports() -> HashMap<u32, Vec<u16>> {
    let mut out: HashMap<u32, Vec<u16>> = HashMap::new();

    // SAFETY: 两段式调用是 GetExtendedTcpTable 的标准用法：
    // 先问需要多大缓冲区，再按该大小分配。
    unsafe {
        let mut size: u32 = 0;
        // 第一次：只要大小
        let _ = GetExtendedTcpTable(
            None,
            &mut size,
            false,
            2, // AF_INET
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if size == 0 {
            return out;
        }

        // 缓冲区按 4 字节对齐
        let mut buf = vec![0u8; size as usize + 64];
        let mut size2 = buf.len() as u32;
        let ret = GetExtendedTcpTable(
            Some(buf.as_mut_ptr() as *mut _),
            &mut size2,
            false,
            2,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if ret != 0 {
            tracing::debug!("GetExtendedTcpTable 失败：{ret}");
            return out;
        }

        // 缓冲区开头是 MIB_TCP_TABLE_OWNER_PID { dwNumEntries, table[] }
        // 手工按布局读，避免为这个结构再引入一层绑定。
        if buf.len() < 4 {
            return out;
        }
        let num = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        let row_size = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        // 行数组从偏移 4 开始（结构体对齐后）
        let base = 4usize;

        for i in 0..num {
            let off = base + i * row_size;
            if off + row_size > buf.len() {
                break;
            }
            let row = std::ptr::read_unaligned(
                buf.as_ptr().add(off) as *const MIB_TCPROW_OWNER_PID
            );
            if row.dwState != MIB_TCP_STATE_LISTEN.0 as u32 {
                continue;
            }
            // 网络字节序 → 主机字节序
            let port = ((row.dwLocalPort & 0xFF) << 8 | (row.dwLocalPort >> 8) & 0xFF) as u16;
            if port == 0 {
                continue;
            }
            out.entry(row.dwOwningPid).or_default().push(port);
        }
    }

    for v in out.values_mut() {
        v.sort_unstable();
        v.dedup();
    }
    out
}

/// 收集所有候选（进程名或路径匹配 + 有监听端口）。
pub fn candidates(rules: &MatchRules) -> Vec<Candidate> {
    let procs = list_processes();
    let ports = listening_ports();

    let mut out: Vec<Candidate> = procs
        .into_iter()
        .filter(|(_, (name, image))| {
            is_candidate_name(name)
                || matches_extra_name(name, &rules.extra_names)
                || matches_app_path(image, &rules.app_path)
        })
        .filter_map(|(pid, (name, image))| {
            let p = ports.get(&pid)?.clone();
            if p.is_empty() {
                return None;
            }
            Some(Candidate {
                pid,
                name,
                image,
                ports: p,
            })
        })
        .collect();

    // 端口多的排前面：监听得多的大概率是主服务
    out.sort_by(|a, b| b.ports.len().cmp(&a.ports.len()).then(a.pid.cmp(&b.pid)));
    out
}

/// 试探某个端口是否是点播状态接口。
///
/// 成功返回完整 URL。判定标准见模块文档：必须 2xx + 能解析 + 片库非空。
fn probe(port: u16) -> Option<String> {
    let url = format!("http://127.0.0.1:{port}/api/state");
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()
        .ok()?;
    let resp = client.get(&url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().ok()?;
    let state = crate::playlist::parse_state(&text).ok()?;
    // 片库为空说明不是点播服务（可能只是别的 node 服务恰好有同名路由）
    if state.library.is_empty() {
        return None;
    }
    Some(url)
}

/// 自动发现点播状态接口。
///
/// `extra_ports` 是额外要试的端口（例如配置里手填的地址解析出来的端口），
/// 排在进程发现之后——手填优先，但进程发现能覆盖「配置是旧端口」的情况。
pub fn discover(extra_ports: &[u16], rules: &MatchRules) -> Option<Discovered> {
    let mut tried: Vec<u16> = Vec::new();

    for c in candidates(rules) {
        for &port in &c.ports {
            if tried.contains(&port) {
                continue;
            }
            tried.push(port);
            if let Some(url) = probe(port) {
                return Some(Discovered {
                    url,
                    pid: c.pid,
                    name: c.name.clone(),
                    port,
                });
            }
        }
    }

    for &port in extra_ports {
        if tried.contains(&port) {
            continue;
        }
        tried.push(port);
        if let Some(url) = probe(port) {
            return Some(Discovered {
                url,
                pid: 0,
                name: "（按端口试探）".to_string(),
                port,
            });
        }
    }

    None
}

/// 从配置地址里解析端口，供 [`discover`] 作为额外候选。
pub fn port_of_url(url: &str) -> Option<u16> {
    let u = url::Url::parse(url.trim()).ok()?;
    u.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_names() {
        assert!(is_candidate_name("node.exe"));
        assert!(is_candidate_name("Node.EXE"));
        assert!(is_candidate_name("douyu-vod.exe"));
        assert!(is_candidate_name("my-vod-server.exe") == false, "只含 vod 不算");
        assert!(!is_candidate_name("chrome.exe"));
        assert!(!is_candidate_name("explorer.exe"));
        assert!(!is_candidate_name(""));
    }

    #[test]
    fn real_process_names_are_matched() {
        // 本机实测的进程名
        assert!(is_candidate_name("斗鱼点播影院"));
        assert!(is_candidate_name("DouyuVodLauncher-1.0.81-x64-panel-startup-v100"));
        assert!(is_candidate_name("DouyuVodServer.exe"));
    }

    #[test]
    fn unrelated_douyu_processes_are_not_matched() {
        // 斗鱼直播伴侣本体不是点播服务，不该当候选
        assert!(!is_candidate_name("douyin"));
        assert!(!is_candidate_name("douyin_guard"));
        assert!(!is_candidate_name("DyWebClient"));
        assert!(!is_candidate_name("DyMiracastRpcClient"));
    }

    #[test]
    fn candidate_name_does_not_match_substring_node() {
        // "node_modules" 之类不该被当成 node 进程
        assert!(!is_candidate_name("nodejs-tools.exe"));
    }

    #[test]
    fn port_extracted_from_url() {
        assert_eq!(port_of_url("http://127.0.0.1:8080/api/state"), Some(8080));
        assert_eq!(port_of_url("http://127.0.0.1/api/state"), Some(80));
        assert_eq!(port_of_url("https://h/api/state"), Some(443));
        assert_eq!(port_of_url("not a url"), None);
        assert_eq!(port_of_url(""), None);
    }

    #[test]
    fn process_enumeration_does_not_panic() {
        // 只能断言「能跑完」：具体内容取决于机器
        let procs = list_processes();
        assert!(!procs.is_empty(), "本机至少应有一个进程");
        // 自己的进程一定在里面
        let me = std::process::id();
        assert!(procs.contains_key(&me), "应能看到自己");
    }

    #[test]
    fn listening_ports_do_not_panic() {
        let ports = listening_ports();
        // 正常机器上一定有监听端口；但 CI 里可能没有，所以只断言不 panic
        for v in ports.values() {
            for &p in v {
                assert!(p > 0, "端口不应为 0");
            }
        }
    }

    #[test]
    fn candidates_are_subset_of_processes() {
        let procs = list_processes();
        for c in candidates(&MatchRules::default()) {
            assert!(procs.contains_key(&c.pid), "候选必须来自真实进程");
            assert!(!c.ports.is_empty(), "候选必须有监听端口");
            assert!(is_candidate_name(&c.name));
        }
    }

    #[test]
    fn parse_names_splits_on_multiple_separators() {
        let v = MatchRules::parse_names("a.exe, b.exe；c\nd , ,");
        assert_eq!(v, vec!["a.exe", "b.exe", "c", "d"]);
        assert!(MatchRules::parse_names("").is_empty());
        assert!(MatchRules::parse_names("  ,, ;").is_empty());
    }

    #[test]
    fn extra_name_match_is_case_and_ext_insensitive() {
        let extra = vec!["MyVod".to_string()];
        assert!(matches_extra_name("MyVod.exe", &extra));
        assert!(matches_extra_name("myvod.EXE", &extra));
        assert!(matches_extra_name("MyVod", &extra));
        assert!(!matches_extra_name("MyVodServer.exe", &extra), "不应部分匹配");
        assert!(!matches_extra_name("other.exe", &extra));
    }

    #[test]
    fn extra_name_empty_rules_match_nothing() {
        assert!(!matches_extra_name("node.exe", &[]));
    }

    #[test]
    fn app_path_matches_directory_prefix() {
        assert!(matches_app_path(
            r"C:\Program Files\MyVod\app.exe",
            r"C:\Program Files\MyVod"
        ));
        assert!(matches_app_path(
            r"C:\Program Files\MyVod\app.exe",
            r"C:\Program Files\MyVod\"
        ));
        assert!(matches_app_path(
            r"c:/program files/myvod/app.exe",
            r"C:\Program Files\MyVod"
        ));
    }

    #[test]
    fn app_path_rejects_sibling_prefix() {
        // C:\app 不应匹配 C:\apple\x.exe
        assert!(!matches_app_path(r"C:\apple\x.exe", r"C:\app"));
    }

    #[test]
    fn app_path_matches_exact_exe() {
        assert!(matches_app_path(r"C:\a\b.exe", r"C:\a\b.exe"));
    }

    #[test]
    fn app_path_empty_is_false() {
        assert!(!matches_app_path(r"C:\a\b.exe", ""));
        assert!(!matches_app_path("", r"C:\a"));
    }

    #[test]
    fn custom_rules_can_add_candidates() {
        // 用一个必然存在的进程名做规则，验证「自定义名字」这条路径真的生效
        let procs = list_processes();
        let some_name = procs
            .values()
            .map(|(n, _)| n.clone())
            .find(|n| !is_candidate_name(n) && !n.is_empty())
            .expect("应至少有一个非候选进程");
        let rules = MatchRules {
            extra_names: vec![some_name.clone()],
            app_path: String::new(),
        };
        assert!(matches_extra_name(&some_name, &rules.extra_names));
    }

    #[test]
    fn probe_rejects_unreachable_port() {
        // 1 端口几乎不可能有服务；不应 panic，也不应误判
        assert_eq!(probe(1), None);
    }

    #[test]
    fn discovered_describe_mentions_port() {
        let d = Discovered {
            url: "http://127.0.0.1:8080/api/state".into(),
            pid: 123,
            name: "node.exe".into(),
            port: 8080,
        };
        let s = d.describe();
        assert!(s.contains("8080"));
        assert!(s.contains("node.exe"));
        assert!(s.contains("123"));
    }
}

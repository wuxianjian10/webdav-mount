//! 托盘常驻（`Shell_NotifyIcon` + 消息专用窗口）。
//!
//! ## 为什么自己开一个消息窗口
//!
//! 托盘图标需要一个 `HWND` 来收 `WM_APP+1` 回调消息。用 WinUI 主窗口的 HWND
//! 也能做，但那样托盘逻辑就和窗口生命周期绑死了——用户「关闭到托盘」时窗口
//! 要隐藏，隐藏后 WinUI 的消息泵仍在跑，可一旦窗口销毁，托盘也就跟着没了。
//! 单独开一个 `HWND_MESSAGE` 窗口：主窗口关了它还活着，语义干净。
//!
//! ## 菜单是动态的
//!
//! 右键菜单在**弹出那一刻**才生成，所以「挂载 / 卸载」项永远反映实时状态，
//! 不需要我们在状态变化时去同步菜单——少一类「菜单显示的和实际不符」的 bug。
//!
//! ## 线程约束
//!
//! `Tray::create` 必须在 UI 线程调用（窗口消息泵在 UI 线程）。
//! 事件通过 [`crossbeam_channel`] 送出去，接收方可以是任何线程。

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crossbeam_channel::Sender;
use windows::core::{PCWSTR, w};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, GetCursorPos, LoadCursorW, PostQuitMessage,
    RegisterClassExW, SetForegroundWindow, TrackPopupMenu, CS_HREDRAW, CS_VREDRAW, HICON,
    HWND_MESSAGE, IDC_ARROW, LR_DEFAULTCOLOR, MF_BYCOMMAND, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_DESTROY,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};

/// 托盘回调消息。
const WM_TRAY: u32 = WM_APP + 1;
/// 托盘图标 ID（一个窗口只挂一个图标）。
const TRAY_ID: u32 = 1;
/// 菜单项 ID 起始值。
const MENU_ID_BASE: usize = 1000;

/// 托盘菜单触发的事件。
#[derive(Debug, Clone)]
pub enum TrayEvent {
    /// 显示主窗口。
    Show,
    /// 挂载/卸载指定 profile（由菜单项自带）。
    ToggleProfile(String),
    /// 卸载全部。
    UnmountAll,
    /// 退出程序。
    Quit,
}

/// 动态菜单项。
#[derive(Debug, Clone)]
pub struct TrayMenuItem {
    pub label: String,
    pub event: TrayEvent,
    pub enabled: bool,
    /// 在这一项之前插一条分隔线。
    pub separator_before: bool,
}

impl TrayMenuItem {
    pub fn new(label: impl Into<String>, event: TrayEvent) -> Self {
        Self {
            label: label.into(),
            event,
            enabled: true,
            separator_before: false,
        }
    }

    pub fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }

    pub fn with_separator(mut self) -> Self {
        self.separator_before = true;
        self
    }
}

type MenuProvider = Box<dyn Fn() -> Vec<TrayMenuItem> + Send + Sync + 'static>;

static EVENT_TX: OnceLock<Sender<TrayEvent>> = OnceLock::new();
static MENU_PROVIDER: OnceLock<MenuProvider> = OnceLock::new();
/// 当前菜单项 ID → 事件。窗口过程和菜单构建都在 UI 线程，锁只是为了满足 `Sync`。
static MENU_MAP: Mutex<Vec<(usize, TrayEvent)>> = Mutex::new(Vec::new());
/// 窗口句柄（供 `Tray::destroy` 用）。存成 isize 以便放原子量。
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_ICON: AtomicIsize = AtomicIsize::new(0);

const CLASS_NAME: PCWSTR = w!("WebDAVMountTrayWindow");

/// 嵌入的图标资源（由 `tools/make_icon.py` 生成）。
static ICON_DATA: &[u8] = include_bytes!("../assets/icon.ico");

/// 从内嵌 ICO 里挑一个最接近 `cx` 的图像并创建 `HICON`。
///
/// 直接 `LoadIconW(NULL, IDI_APPLICATION)` 也能用，但那是系统默认图标，
/// 任务栏上会和别的程序撞脸；而且高 DPI 下系统默认图标会发虚。
fn create_icon(cx: i32) -> Option<HICON> {
    if ICON_DATA.len() < 6 {
        return None;
    }
    let count = u16::from_le_bytes([ICON_DATA[4], ICON_DATA[5]]) as usize;
    let mut best: Option<(i32, usize, usize)> = None; // (尺寸差, offset, size)

    for i in 0..count {
        let base = 6 + 16 * i;
        if base + 16 > ICON_DATA.len() {
            break;
        }
        let w = ICON_DATA[base] as i32;
        let w = if w == 0 { 256 } else { w };
        let size = u32::from_le_bytes([
            ICON_DATA[base + 8],
            ICON_DATA[base + 9],
            ICON_DATA[base + 10],
            ICON_DATA[base + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            ICON_DATA[base + 12],
            ICON_DATA[base + 13],
            ICON_DATA[base + 14],
            ICON_DATA[base + 15],
        ]) as usize;
        if offset + size > ICON_DATA.len() {
            continue;
        }
        let diff = (w - cx).abs();
        if best.map(|(d, _, _)| diff < d).unwrap_or(true) {
            best = Some((diff, offset, size));
        }
    }

    let (_, offset, size) = best?;
    // SAFETY: offset+size 已在上面校验在 ICON_DATA 范围内；
    // CreateIconFromResourceEx 只读这段数据，返回的 HICON 由调用方销毁。
    unsafe {
        CreateIconFromResourceEx(
            &ICON_DATA[offset..offset + size],
            true,
            0x0003_0000,
            cx,
            cx,
            LR_DEFAULTCOLOR,
        )
        .ok()
    }
}

/// 窗口过程。
///
/// # Safety
/// 由 Windows 消息循环调用，参数由系统保证有效。
unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let mouse = (lparam.0 & 0xFFFF) as u32;
            match mouse {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    send(TrayEvent::Show);
                }
                WM_RBUTTONUP => {
                    // SAFETY: hwnd 是本模块创建的存活窗口
                    unsafe { show_menu(hwnd) };
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as usize;
            let ev = {
                let map = MENU_MAP.lock().unwrap_or_else(|p| p.into_inner());
                map.iter().find(|(k, _)| *k == id).map(|(_, v)| v.clone())
            };
            if let Some(ev) = ev {
                // 菜单事件直接派发；「退出」由应用层决定要不要真的退。
                send(ev);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: 当前线程就是创建窗口的线程
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: 交给系统默认处理
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn send(ev: TrayEvent) {
    if let Some(tx) = EVENT_TX.get() {
        // 接收端已断开（程序正在退出）时忽略。
        let _ = tx.send(ev);
    }
}

/// 弹出右键菜单。
///
/// # Safety
/// `hwnd` 必须是存活的窗口。
unsafe fn show_menu(hwnd: HWND) {
    let items = MENU_PROVIDER.get().map(|f| f()).unwrap_or_default();

    // SAFETY: 以下均为标准 Win32 菜单调用；menu 在函数末尾销毁。
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };

        MENU_MAP.lock().unwrap_or_else(|p| p.into_inner()).clear();
        let mut next_id = MENU_ID_BASE;
        // 没有任何可切换项时也至少给出「显示主窗口 / 退出」
        let mut pushed = 0usize;
        for item in &items {
            if item.separator_before && pushed > 0 {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
            let id = next_id;
            next_id += 1;
            let label: Vec<u16> = item.label.encode_utf16().chain(Some(0)).collect();
            let mut flags = MF_BYCOMMAND | MF_STRING;
            if !item.enabled {
                flags |= MF_GRAYED;
            }
            let _ = AppendMenuW(menu, flags, id, PCWSTR(label.as_ptr()));
            MENU_MAP
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((id, item.event.clone()));
            pushed += 1;
        }

        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            let _ = DestroyMenu(menu);
            return;
        }

        // 必须先把窗口置前，否则菜单弹出后点别处菜单不会自动消失
        // （这是 Shell_NotifyIcon 的经典坑）。
        let _ = SetForegroundWindow(hwnd);

        let _ = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }
}

/// 托盘实例。
pub struct Tray {
    hwnd: HWND,
    icon: Option<HICON>,
}

// SAFETY: `Tray` 只持有 HWND / HICON 两个句柄值，没有独占的线程亲和性要求。
// `Shell_NotifyIconW` 允许在任意线程调用（它只是往 Shell 发消息），
// 而窗口过程回调仍然由创建窗口的线程（UI 线程）接收。
// 为稳妥起见，`notify` / `set_tooltip` 这两个全局入口都把调用编组回 UI 线程。
unsafe impl Send for Tray {}
unsafe impl Sync for Tray {}

/// 全局托盘实例。界面层通过 [`notify`] / [`set_tooltip`] 访问。
///
/// 用 `Arc` 持有且从不释放：托盘图标应该与进程同生共死，
/// 而 `Tray::drop` 会移除图标——如果放在某个会被提前释放的地方，
/// 图标会在用户没预期的时候消失。
static INSTANCE: OnceLock<Mutex<Option<Arc<Tray>>>> = OnceLock::new();

fn instance_slot() -> &'static Mutex<Option<Arc<Tray>>> {
    INSTANCE.get_or_init(|| Mutex::new(None))
}

/// 登记全局实例。
pub fn set_instance(t: Arc<Tray>) {
    *instance_slot().lock().unwrap_or_else(|p| p.into_inner()) = Some(t);
}

/// 弹一条气泡通知（没有托盘时静默忽略）。
///
/// 调用可能来自后台线程（挂载结束、导出日志），所以统一编组到 UI 线程。
pub fn notify(title: &str, body: &str) {
    let t = instance_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if let Some(t) = t {
        let title = title.to_string();
        let body = body.to_string();
        crate::ui::run_on_ui(move || t.notify(&title, &body));
    }
}

/// 改托盘提示文字（没有托盘时静默忽略）。
pub fn set_tooltip(tip: &str) {
    let t = instance_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if let Some(t) = t {
        let tip = tip.to_string();
        crate::ui::run_on_ui(move || t.set_tooltip(&tip));
    }
}

impl Tray {
    /// 创建托盘图标。**必须在 UI 线程调用。**
    pub fn create(tx: Sender<TrayEvent>, tooltip: &str) -> anyhow::Result<Self> {
        let _ = EVENT_TX.set(tx);

        // SAFETY: 标准窗口类注册与创建流程
        let hwnd = unsafe {
            let hinst = GetModuleHandleW(None)?;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: CLASS_NAME,
                ..Default::default()
            };
            // 重复注册会失败（返回 0），但此时类已存在，可以继续用。
            let _ = RegisterClassExW(&wc);

            CreateWindowExW(
                Default::default(),
                CLASS_NAME,
                w!("WebDAVMount Tray"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinst.into()),
                None,
            )?
        };

        // 16px 是 100% DPI 下的托盘尺寸；高 DPI 系统会自己从多尺寸 ICO 里挑。
        let icon = create_icon(16);
        if let Some(i) = icon {
            TRAY_ICON.store(i.0 as isize, Ordering::Relaxed);
        }

        let tray = Self { hwnd, icon };
        tray.add(tooltip)?;
        TRAY_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
        tracing::info!("托盘图标已创建");
        Ok(tray)
    }

    /// 注册动态菜单生成器。
    pub fn set_menu_provider<F>(f: F)
    where
        F: Fn() -> Vec<TrayMenuItem> + Send + Sync + 'static,
    {
        let _ = MENU_PROVIDER.set(Box::new(f));
    }

    fn base_data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: self.icon.unwrap_or_default(),
            ..Default::default()
        };
        data.szTip = [0u16; 128];
        data
    }

    fn add(&self, tooltip: &str) -> anyhow::Result<()> {
        let mut data = self.base_data();
        write_tip(&mut data, tooltip);
        // SAFETY: data 结构完整，cbSize 已按实际大小填写
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
        if !ok.as_bool() {
            anyhow::bail!("Shell_NotifyIconW(NIM_ADD) 失败");
        }
        Ok(())
    }

    /// 改提示文字（最多 127 个宽字符，超出截断——超出部分反正显示不出来）。
    pub fn set_tooltip(&self, tooltip: &str) {
        let mut data = self.base_data();
        write_tip(&mut data, tooltip);
        // SAFETY: 同 add
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    /// 弹一条气泡通知（挂载成功/失败时用）。
    pub fn notify(&self, title: &str, body: &str) {
        let mut data = self.base_data();
        data.uFlags |= NIF_INFO;
        write_wide(&mut data.szInfoTitle, title);
        write_wide(&mut data.szInfo, body);
        data.dwInfoFlags = NIIF_INFO;
        // SAFETY: 同 add
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    /// 窗口句柄（供外部在需要时置前）。
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: 删除图标、销毁图标资源、销毁窗口，都是本模块创建的对象
        unsafe {
            let data = self.base_data();
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            if let Some(i) = self.icon.take() {
                let _ = DestroyIcon(i);
            }
            TRAY_ICON.store(0, Ordering::Relaxed);
            TRAY_HWND.store(0, Ordering::Relaxed);
            let _ = DestroyWindow(self.hwnd);
        }
        tracing::info!("托盘图标已移除");
    }
}

fn write_wide(dst: &mut [u16], s: &str) {
    let n = dst.len().saturating_sub(1);
    let mut i = 0;
    for c in s.encode_utf16() {
        if i >= n {
            break;
        }
        dst[i] = c;
        i += 1;
    }
    dst[i] = 0;
}

fn write_tip(data: &mut NOTIFYICONDATAW, tip: &str) {
    write_wide(&mut data.szTip, tip);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_wide_truncates_and_terminates() {
        let mut buf = [0u16; 5];
        write_wide(&mut buf, "abcdefg");
        assert_eq!(buf[0], b'a' as u16);
        assert_eq!(buf[3], b'd' as u16);
        assert_eq!(buf[4], 0, "必须留出结尾 NUL");
    }

    #[test]
    fn write_wide_handles_empty() {
        let mut buf = [7u16; 4];
        write_wide(&mut buf, "");
        assert_eq!(buf[0], 0);
    }

    #[test]
    fn write_wide_fits_exactly() {
        let mut buf = [0u16; 4];
        write_wide(&mut buf, "abc");
        assert_eq!(&buf[..3], &[b'a' as u16, b'b' as u16, b'c' as u16]);
        assert_eq!(buf[3], 0);
    }

    #[test]
    fn embedded_icon_is_valid_ico() {
        assert!(ICON_DATA.len() > 100);
        assert_eq!(&ICON_DATA[0..2], &[0, 0], "reserved 必须为 0");
        assert_eq!(&ICON_DATA[2..4], &[1, 0], "type 必须为 1（图标）");
        let count = u16::from_le_bytes([ICON_DATA[4], ICON_DATA[5]]);
        assert!(count >= 1, "至少要有一个图像");
        // 头部 + 目录项必须完整落在文件内
        assert!(
            ICON_DATA.len() > 6 + 16 * count as usize,
            "目录项越界：count={count} len={}",
            ICON_DATA.len()
        );
    }

    #[test]
    fn icon_entries_stay_in_bounds() {
        let count = u16::from_le_bytes([ICON_DATA[4], ICON_DATA[5]]) as usize;
        for i in 0..count {
            let base = 6 + 16 * i;
            let size = u32::from_le_bytes([
                ICON_DATA[base + 8],
                ICON_DATA[base + 9],
                ICON_DATA[base + 10],
                ICON_DATA[base + 11],
            ]) as usize;
            let offset = u32::from_le_bytes([
                ICON_DATA[base + 12],
                ICON_DATA[base + 13],
                ICON_DATA[base + 14],
                ICON_DATA[base + 15],
            ]) as usize;
            assert!(
                offset + size <= ICON_DATA.len(),
                "第 {i} 个图像越界：offset={offset} size={size} len={}",
                ICON_DATA.len()
            );
            assert_eq!(
                &ICON_DATA[offset..offset + 4],
                b"\x89PNG",
                "第 {i} 个图像应为 PNG"
            );
        }
    }

    #[test]
    fn menu_item_builder() {
        let it = TrayMenuItem::new("退出", TrayEvent::Quit).with_separator();
        assert!(it.separator_before);
        assert!(it.enabled);
        let it2 = TrayMenuItem::new("x", TrayEvent::Show).disabled();
        assert!(!it2.enabled);
        assert!(!it2.separator_before);
    }
}

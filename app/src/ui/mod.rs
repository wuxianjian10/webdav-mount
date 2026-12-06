//! 界面层入口：WinUI 3 应用骨架、窗口、导航、托盘、关闭拦截。
//!
//! ## 线程模型
//!
//! - **UI 线程**：XAML 对象、WinFsp 之外的界面状态、托盘窗口过程都在这里。
//! - **后台线程**：挂载/卸载、连接测试、缓存索引扫描。这些会阻塞，
//!   所以一律 `std::thread::spawn`，结果通过 [`DispatcherQueue::TryEnqueue`]
//!   送回 UI 线程。
//! - **WinFsp 线程**：由驱动自己起，读请求直接打到缓存引擎，不经过 UI 线程。
//!
//! ## 关闭到托盘
//!
//! `Window::Closed` 事件**不可取消**，所以「点关闭只是收进托盘」
//! 只能靠子类化窗口过程拦截 `WM_CLOSE`。这是 WinUI 3 桌面应用的标准做法。

pub mod backdrop;
pub mod cachepage;
pub mod ctl;
pub mod fmt;
pub mod folderpicker;
pub mod logspage;
pub mod mountpage;
pub mod settingspage;
pub mod state;
pub mod statuspage;
pub mod xaml;

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;

use crossbeam_channel::{unbounded, Receiver, Sender};
use naui_winui3::Microsoft::UI::Xaml::Controls::XamlControlsResources;
use naui_winui3::Microsoft::UI::Xaml::Markup::{
    IXamlMetadataProvider, IXamlMetadataProvider_Impl, IXamlMetadataProvider_Vtbl, IXamlType,
    XamlReader, XmlnsDefinition,
};
use naui_winui3::Microsoft::UI::Xaml::XamlTypeInfo::XamlControlsXamlMetaDataProvider;
use naui_winui3::Microsoft::UI::Xaml::Controls::Grid;
use naui_winui3::Microsoft::UI::Xaml::{
    Application, ApplicationInitializationCallback, FrameworkElement, IApplicationFactory,
    IApplicationOverrides, IApplicationOverrides_Impl, IApplicationOverrides_Vtbl,
    LaunchActivatedEventArgs, Visibility, Window,
};
use naui_winui3::Windows::UI::Xaml::Interop::TypeName;
use naui_winui3::{init_apartment, ApartmentType, ChildClass, Compose, CreateInstanceFn, IWindowNative};
use windows::core::{
    Array, ComObject, ComObjectInner, ComObjectInterface, Interface, InterfaceRef, IInspectable,
    IInspectable_Vtbl, IUnknown, IUnknownImpl, Ref, HRESULT, HSTRING,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    SetForegroundWindow, SetWindowLongPtrW, ShowWindow, GWL_WNDPROC, SW_HIDE, SW_RESTORE,
    WM_CLOSE,
};

use crate::config::Profile;
use crate::tray::{Tray, TrayEvent, TrayMenuItem};

// ---------------------------------------------------------------------------
// 全局窗口状态（窗口过程是 C 回调，只能读静态量）
// ---------------------------------------------------------------------------

/// 主窗口 HWND。
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
/// 原始窗口过程。
static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);
/// 点关闭是否收进托盘。
static CLOSE_TO_TRAY: AtomicBool = AtomicBool::new(true);
/// 真正要退出了（此时不再拦截关闭）。
static QUITTING: AtomicBool = AtomicBool::new(false);
/// 当前页面索引（0..=4），定时器据此决定刷新哪一页。
static CURRENT_PAGE: AtomicIsize = AtomicIsize::new(0);

/// 定时器与后台任务把「需要在 UI 线程执行的动作」丢进这个通道。
///
/// 用通道而不是直接 `TryEnqueue`：后台线程可能拿不到 DispatcherQueue，
/// 而通道让「投递」和「执行」解耦，退出时也更容易收尾。
static UI_TX: Mutex<Option<Sender<Box<dyn FnOnce() + Send>>>> = Mutex::new(None);

/// 在 UI 线程执行一个闭包。
///
/// 已经身处 UI 线程时**直接执行**——`TryEnqueue` 会把任务排到消息循环后面，
/// 在事件回调里这么做会让界面出现「点了没反应，下一帧才变」的一帧延迟。
pub fn on_ui<F: FnOnce() + Send + 'static>(f: F) {
    let direct = {
        match UI_TX.lock() {
            Ok(g) => g.is_none(),
            Err(p) => p.into_inner().is_none(),
        }
    };
    if direct {
        f();
        return;
    }
    let boxed: Box<dyn FnOnce() + Send> = Box::new(f);
    let guard = UI_TX.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(tx) = guard.as_ref() {
        if tx.send(boxed).is_err() {
            tracing::debug!("UI 通道已关闭，丢弃一个界面动作");
        }
    } else {
        drop(guard);
        boxed();
    }
}

/// 当前是否在 UI 线程。
///
/// `DispatcherQueue` 提供了 `HasThreadAccess`，但我们没有保留它的句柄；
/// 改用「能否从通道里同步取到东西」来判断不可靠，所以直接记一个线程 ID。
static UI_THREAD_ID: AtomicIsize = AtomicIsize::new(0);

fn mark_ui_thread() {
    // 用线程 ID 的地址作为唯一标识不合适，这里用 `GetCurrentThreadId` 的值。
    // SAFETY: 无参数、无副作用
    let id = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    UI_THREAD_ID.store(id as isize, Ordering::Relaxed);
}

/// 是否身处 UI 线程。
pub fn is_ui_thread() -> bool {
    // SAFETY: 无参数、无副作用
    let id = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    UI_THREAD_ID.load(Ordering::Relaxed) == id as isize
}

/// 智能的 `on_ui`：已在 UI 线程则直接跑，否则排队。
pub fn run_on_ui<F: FnOnce() + Send + 'static>(f: F) {
    if is_ui_thread() {
        f();
    } else {
        on_ui(f);
    }
}

/// 启动失败时弹一个消息框，让用户（和我）能看到原因。
pub fn fatal_startup(msg: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let text: Vec<u16> = format!("WebDAV Mount 启动失败：\n\n{msg}")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let title: Vec<u16> = "WebDAV Mount".encode_utf16().chain(Some(0)).collect();
    // SAFETY: 两个字符串都以 NUL 结尾
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_ICONERROR | MB_OK,
        );
    }
}

/// 退出程序（卸载全部卷、移除托盘、销毁窗口）。
pub fn request_quit() {
    QUITTING.store(true, Ordering::Relaxed);
    crate::mount::shutdown_all();
    let hwnd = MAIN_HWND.load(Ordering::Relaxed);
    if hwnd != 0 {
        // SAFETY: hwnd 是我们创建的主窗口，且在 UI 线程调用
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                Some(HWND(hwnd as *mut _)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// 显示主窗口（托盘菜单、开机启动后点图标）。
pub fn show_main_window() {
    let hwnd = MAIN_HWND.load(Ordering::Relaxed);
    if hwnd == 0 {
        return;
    }
    let h = HWND(hwnd as *mut _);
    // SAFETY: hwnd 有效
    unsafe {
        let _ = ShowWindow(h, SW_RESTORE);
        let _ = SetForegroundWindow(h);
    }
}

/// 隐藏主窗口。
pub fn hide_main_window() {
    let hwnd = MAIN_HWND.load(Ordering::Relaxed);
    if hwnd == 0 {
        return;
    }
    // SAFETY: hwnd 有效
    unsafe {
        let _ = ShowWindow(HWND(hwnd as *mut _), SW_HIDE);
    }
}

/// 弹一条托盘气泡通知。
pub fn notify_tray(title: &str, body: &str) {
    crate::tray::notify(title, body);
}

/// 设置「关闭按钮收进托盘」。
pub fn set_close_to_tray(on: bool) {
    CLOSE_TO_TRAY.store(on, Ordering::Relaxed);
}

/// 当前页面索引。
pub fn current_page() -> usize {
    CURRENT_PAGE.load(Ordering::Relaxed).max(0) as usize
}

// ---------------------------------------------------------------------------
// 窗口子类化：拦截 WM_CLOSE
// ---------------------------------------------------------------------------

/// # Safety
/// 由 Windows 消息循环调用。
unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLOSE && !QUITTING.load(Ordering::Relaxed) && CLOSE_TO_TRAY.load(Ordering::Relaxed)
    {
        // SAFETY: hwnd 有效
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        tracing::debug!("主窗口已收进托盘");
        return LRESULT(0);
    }
    let orig = ORIG_WNDPROC.load(Ordering::Relaxed);
    if orig == 0 {
        // SAFETY: 理论上不会走到这里；退化为默认处理
        return unsafe {
            windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam)
        };
    }
    // SAFETY: orig 是 SetWindowLongPtrW 返回的原始窗口过程
    let f: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
        unsafe { std::mem::transmute(orig as *mut std::ffi::c_void) };
    unsafe { f(hwnd, msg, wparam, lparam) }
}

// ---------------------------------------------------------------------------
// Application 组合（naui-winui3 的要求）
// ---------------------------------------------------------------------------

type BuildFn = Box<dyn FnOnce() -> windows::core::Result<()> + Send + 'static>;

pub struct App {
    provider: XamlControlsXamlMetaDataProvider,
    build: &'static Mutex<Option<BuildFn>>,
}

impl IApplicationOverrides_Impl for AppImpl {
    fn OnLaunched(&self, _args: Ref<'_, LaunchActivatedEventArgs>) -> windows::core::Result<()> {
        tracing::info!("[boot] OnLaunched enter");
        let current = Application::Current()?;

        // Fluent 默认样式（圆角、配色、阴影、主题画刷）必须手动并入，
        // 否则 XAML 里的 `{ThemeResource CardBackgroundFillColorDefaultBrush}` 全部解析失败。
        let fluent = XamlControlsResources::new()?
            .cast::<naui_winui3::Microsoft::UI::Xaml::ResourceDictionary>()?;
        current.Resources()?.MergedDictionaries()?.Append(&fluent)?;
        std::mem::forget(fluent);

        tracing::info!("[boot] fluent merged");
        let build = self.this.build.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(build) = build {
            // **不能**把错误往上抛：WinUI 在 `OnLaunched` 里遇到未处理异常会
            // 直接终止进程，日志里什么都不会留下。这里吞掉错误并记日志，
            // 让界面至少能显示「初始化失败」而不是凭空消失。
            if let Err(e) = build() {
                tracing::error!("[boot] 构建界面失败：{e}");
                crate::ui::fatal_startup(&format!("{e}"));
            }
        }
        tracing::info!("[boot] OnLaunched leave");
        Ok(())
    }
}

impl IXamlMetadataProvider_Impl for AppImpl {
    fn GetXamlType(&self, r#type: &TypeName) -> windows::core::Result<IXamlType> {
        self.this.provider.GetXamlType(r#type)
    }
    fn GetXamlTypeByFullName(&self, full_name: &HSTRING) -> windows::core::Result<IXamlType> {
        self.this.provider.GetXamlTypeByFullName(full_name)
    }
    fn GetXmlnsDefinitions(&self) -> windows::core::Result<Array<XmlnsDefinition>> {
        self.this.provider.GetXmlnsDefinitions()
    }
}

#[repr(C)]
pub struct AppImpl {
    identity: &'static IInspectable_Vtbl,
    overrides: &'static IApplicationOverrides_Vtbl,
    metadata: &'static IXamlMetadataProvider_Vtbl,
    this: App,
    count: windows_core::imp::WeakRefCount,
}

impl AppImpl {
    const VTABLE_IDENTITY: IInspectable_Vtbl = IInspectable_Vtbl::new::<Self, Application, 0>();
    const VTABLE_OVERRIDES: IApplicationOverrides_Vtbl =
        IApplicationOverrides_Vtbl::new::<Self, -1>();
    const VTABLE_METADATA: IXamlMetadataProvider_Vtbl =
        IXamlMetadataProvider_Vtbl::new::<Self, -2>();

    fn into_outer(this: App) -> Self {
        Self {
            identity: &Self::VTABLE_IDENTITY,
            overrides: &Self::VTABLE_OVERRIDES,
            metadata: &Self::VTABLE_METADATA,
            this,
            count: windows_core::imp::WeakRefCount::new(),
        }
    }
}

impl IUnknownImpl for AppImpl {
    type Impl = App;

    fn get_impl(&self) -> &Self::Impl {
        &self.this
    }
    fn get_impl_mut(&mut self) -> &mut Self::Impl {
        &mut self.this
    }
    fn into_inner(self) -> Self::Impl {
        self.this
    }
    fn AddRef(&self) -> u32 {
        self.count.add_ref()
    }
    unsafe fn Release(self_: *mut Self) -> u32 {
        let remaining = (*self_).count.release();
        if remaining == 0 {
            drop(Box::from_raw(self_));
        }
        remaining
    }
    fn is_reference_count_one(&self) -> bool {
        self.count.is_one()
    }
    unsafe fn GetTrustLevel(&self, value: *mut i32) -> HRESULT {
        if value.is_null() {
            return HRESULT(-2147467261);
        }
        *value = 0;
        HRESULT(0)
    }
    fn to_object(&self) -> ComObject<Self::Impl> {
        self.count.add_ref();
        unsafe { ComObject::from_raw(NonNull::from(self)) }
    }
    unsafe fn QueryInterface(
        &self,
        iid: *const windows::core::GUID,
        interface: *mut *mut std::ffi::c_void,
    ) -> HRESULT {
        use windows::core::HRESULT;
        if iid.is_null() || interface.is_null() {
            return HRESULT(-2147467261);
        }
        let iid = *iid;
        let interface_ptr = if iid == <IInspectable as Interface>::IID
            || iid == <IUnknown as Interface>::IID
        {
            &self.identity as *const _ as *const std::ffi::c_void
        } else if IApplicationOverrides_Vtbl::matches(&iid) {
            &self.overrides as *const _ as *const std::ffi::c_void
        } else if IXamlMetadataProvider_Vtbl::matches(&iid) {
            &self.metadata as *const _ as *const std::ffi::c_void
        } else if iid == <windows_core::imp::IMarshal as Interface>::IID {
            return windows_core::imp::marshaler(
                self.to_interface::<IInspectable>().into(),
                interface,
            );
        } else {
            std::ptr::null()
        };

        *interface = interface_ptr as *mut std::ffi::c_void;
        if interface_ptr.is_null() {
            HRESULT(-2147467262)
        } else {
            self.count.add_ref();
            HRESULT(0)
        }
    }
}

impl ComObjectInterface<IInspectable> for AppImpl {
    fn as_interface_ref(&self) -> InterfaceRef<'_, IInspectable> {
        unsafe { std::mem::transmute(&self.identity) }
    }
}

impl ComObjectInterface<IUnknown> for AppImpl {
    fn as_interface_ref(&self) -> InterfaceRef<'_, IUnknown> {
        unsafe { std::mem::transmute(&self.identity) }
    }
}

impl ComObjectInterface<IApplicationOverrides> for AppImpl {
    fn as_interface_ref(&self) -> InterfaceRef<'_, IApplicationOverrides> {
        unsafe { std::mem::transmute(&self.overrides) }
    }
}

impl ComObjectInterface<IXamlMetadataProvider> for AppImpl {
    fn as_interface_ref(&self) -> InterfaceRef<'_, IXamlMetadataProvider> {
        unsafe { std::mem::transmute(&self.metadata) }
    }
}

impl ComObjectInner for App {
    type Outer = AppImpl;

    fn into_object(self) -> ComObject<Self> {
        let boxed = Box::new(AppImpl::into_outer(self));
        unsafe { ComObject::from_raw(NonNull::new_unchecked(Box::into_raw(boxed))) }
    }
}

impl From<App> for IInspectable {
    fn from(app: App) -> Self {
        ComObject::new(app).into_interface()
    }
}

impl ChildClass for App {
    type BaseType = Application;
    type FactoryInterface = IApplicationFactory;

    fn create_interface_fn(
        vtable: &<Self::FactoryInterface as Interface>::Vtable,
    ) -> CreateInstanceFn {
        vtable.CreateInstance
    }
    fn identity_vtable(vtable: &mut Self::Outer) -> &mut &'static IInspectable_Vtbl {
        &mut vtable.identity
    }
    fn ref_count(vtable: &Self::Outer) -> &windows_core::imp::WeakRefCount {
        &vtable.count
    }
    fn into_outer(self) -> Self::Outer {
        AppImpl::into_outer(self)
    }
}

// ---------------------------------------------------------------------------
// 窗口构建
// ---------------------------------------------------------------------------

/// 页面索引 → 页面元素。
fn page_element(ui: &ctl::Ui, idx: usize) -> Option<&dyn PageLike> {
    match idx {
        0 => Some(&ui.page_mount),
        1 => Some(&ui.page_cache),
        2 => Some(&ui.page_status),
        3 => Some(&ui.page_logs),
        4 => Some(&ui.page_settings),
        _ => None,
    }
}

/// 统一处理「显示第 idx 页」。
trait PageLike {
    fn set_visible(&self, on: bool) -> windows::core::Result<()>;
}

impl PageLike for Grid {
    fn set_visible(&self, on: bool) -> windows::core::Result<()> {
        self.SetVisibility(if on {
            Visibility::Visible
        } else {
            Visibility::Collapsed
        })
    }
}

impl PageLike for naui_winui3::Microsoft::UI::Xaml::Controls::ScrollViewer {
    fn set_visible(&self, on: bool) -> windows::core::Result<()> {
        self.SetVisibility(if on {
            Visibility::Visible
        } else {
            Visibility::Collapsed
        })
    }
}

fn build_ui() -> windows::core::Result<()> {
    mark_ui_thread();
    tracing::info!("[boot] build_ui enter");

    let window = Window::new()?;
    window.SetTitle(&HSTRING::from("WebDAV Mount"))?;
    tracing::info!("[boot] window created");

    // 调试用：WDM_XAML_FILE 指向一个 XAML 文件时用它代替内置骨架，
    // 便于在不重新编译的情况下二分定位 XAML 问题。
    let shell_owned: String = match std::env::var("WDM_XAML_FILE") {
        Ok(p) if !p.trim().is_empty() => std::fs::read_to_string(&p).unwrap_or_else(|e| {
            tracing::error!("读取 {p} 失败：{e}");
            xaml::SHELL.to_string()
        }),
        _ => xaml::SHELL.to_string(),
    };
    let root_obj = match XamlReader::Load(&HSTRING::from(shell_owned.as_str())) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("[boot] XAML 解析失败：{e}");
            return Err(e);
        }
    };
    tracing::info!("[boot] xaml loaded");
    let root: FrameworkElement = root_obj.cast()?;
    let ui = ctl::Ui::resolve(root.clone())?;
    tracing::info!("[boot] ui resolved");
    let ui = std::sync::Arc::new(ui);

    // ---- 窗口尺寸 ----
    if let Ok(appwin) = window.AppWindow() {
        let _ = appwin.Resize(windows::Graphics::SizeInt32 {
            Width: 1080,
            Height: 760,
        });
    }

    window.SetContent(&ui.root)?;

    // ---- 玻璃背景 ----
    match backdrop::acrylic() {
        Ok(b) => {
            window.SetSystemBackdrop(&b)?;
            std::mem::forget(b);
        }
        Err(e) => tracing::warn!("亚克力背景创建失败，改用纯色背景：{e}"),
    }

    // ---- HWND + 子类化 ----
    // SAFETY: window 是刚创建的存活窗口；IWindowNative 由同一对象实现
    let hwnd = unsafe {
        let native: IWindowNative = window.cast()?;
        native.WindowHandle()?
    };
    MAIN_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
    // SAFETY: hwnd 有效；subclass_proc 是合法的窗口过程；返回值是原始过程
    unsafe {
        let prev = SetWindowLongPtrW(hwnd, GWL_WNDPROC, subclass_proc as *const () as isize);
        ORIG_WNDPROC.store(prev, Ordering::Relaxed);
    }

    // ---- UI 动作通道 + 定时器 ----
    let (tx, rx): (Sender<Box<dyn FnOnce() + Send>>, Receiver<Box<dyn FnOnce() + Send>>) =
        unbounded();
    *UI_TX.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);

    if let Ok(dq) = window.DispatcherQueue() {
        let timer = dq.CreateTimer()?;
        timer.SetInterval(windows::Foundation::TimeSpan {
            Duration: 1_000_0000, // 1 秒（单位 100ns）
        })?;
        timer.SetIsRepeating(true)?;
        let ui_t = ui.clone();
        timer.Tick(&windows::Foundation::TypedEventHandler::new(
            move |_sender, _args| {
                // 把通道里的动作排空
                while let Ok(f) = rx.try_recv() {
                    f();
                }
                tick(&ui_t);
                Ok(())
            },
        ))?;
        timer.Start()?;
        std::mem::forget(timer);
        std::mem::forget(dq);
    } else {
        tracing::error!("取不到 DispatcherQueue，后台任务的界面更新将不会生效");
    }

    // ---- 托盘 ----
    let (tray_tx, tray_rx) = unbounded::<TrayEvent>();
    Tray::set_menu_provider(build_tray_menu);
    match Tray::create(tray_tx, "WebDAV Mount") {
        Ok(t) => {
            crate::tray::set_instance(std::sync::Arc::new(t));
        }
        Err(e) => tracing::warn!("托盘创建失败（程序仍可用，但没有托盘图标）：{e:#}"),
    }
    std::thread::spawn(move || {
        while let Ok(ev) = tray_rx.recv() {
            handle_tray_event(ev);
        }
    });

    // ---- 导航 ----
    {
        let ui_n = ui.clone();
        ui.nav.SelectionChanged(
            &windows::Foundation::TypedEventHandler::<
                naui_winui3::Microsoft::UI::Xaml::Controls::NavigationView,
                naui_winui3::Microsoft::UI::Xaml::Controls::NavigationViewSelectionChangedEventArgs,
            >::new(move |_sender, _args| {
                let idx = nav_selected_index(&ui_n);
                show_page(&ui_n, idx);
                Ok(())
            }),
        )?;
    }

    // ---- 各页面接线 ----
    mountpage::wire(&ui);
    cachepage::wire(&ui);
    statuspage::wire(&ui);
    logspage::wire(&ui);
    settingspage::wire(&ui);

    // ---- 初始状态 ----
    mountpage::refresh_list(&ui);
    mountpage::load_selected(&ui);
    cachepage::load(&ui);
    statuspage::refresh(&ui);
    logspage::refresh(&ui);
    settingspage::load(&ui);
    // 自检用：WDM_PAGE=0..4 指定启动后停在哪个页面，方便逐页截图排查。
    let boot_page: usize = std::env::var("WDM_PAGE")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(4);
    show_page(&ui, boot_page);

    // 选中对应导航项（触发 SelectionChanged 会再走一遍 show_page，无害）
    if let Ok(items) = ui.nav.MenuItems() {
        if items.Size().unwrap_or(0) > boot_page as u32 {
            if let Ok(item) = items.GetAt(boot_page as u32) {
                let _ = ui.nav.SetSelectedItem(&item);
            }
        }
    }

    // ---- 显示 ----
    window.Activate()?;
    std::mem::forget(window);

    // 自检用：WDM_TOPMOST=1 时把自己置顶，方便外部截图工具抓到本窗口。
    // 对自己的窗口调用 SetWindowPos 不需要前台权限（SetForegroundWindow 才需要）。
    if std::env::var("WDM_TOPMOST").map(|v| v != "0").unwrap_or(false) {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };
        // SAFETY: hwnd 是我们刚创建并激活的主窗口
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    // 等别的实例来喊「显示窗口」
    spawn_show_listener();

    // 启动时最小化到托盘：先激活再隐藏，避免窗口闪一下。
    let minimized = state::state().start_minimized;
    if minimized {
        hide_main_window();
    }

    // 开机自动挂载
    mountpage::auto_mount_all();

    tracing::info!("界面已就绪");
    Ok(())
}

/// 取导航当前选中项的下标。
fn nav_selected_index(ui: &ctl::Ui) -> usize {
    let Ok(selected) = ui.nav.SelectedItem() else {
        return 0;
    };
    let Ok(items) = ui.nav.MenuItems() else {
        return 0;
    };
    let n = items.Size().unwrap_or(0);
    for i in 0..n {
        if let Ok(item) = items.GetAt(i) {
            // 指针比较：同一个对象
            if std::ptr::eq(
                windows::core::Interface::as_raw(&item),
                windows::core::Interface::as_raw(&selected),
            ) {
                return i as usize;
            }
        }
    }
    0
}

/// 切换页面。
pub fn show_page(ui: &ctl::Ui, idx: usize) {
    let idx = idx.min(4);
    CURRENT_PAGE.store(idx as isize, Ordering::Relaxed);
    for i in 0..5 {
        if let Some(p) = page_element(ui, i) {
            let _ = p.set_visible(i == idx);
        }
    }
    // 切到某页时立刻刷新一次，避免看到上一秒的旧数据
    match idx {
        1 => {
            // 回填输入框会触发「把获得焦点的元素滚进视口」，表单一打开就滚过了标题。
            // 切回顶部，保证用户看到的是完整的一页。
            let _ = ui.page_cache.ScrollToVerticalOffset(0.0);
        }
        2 => statuspage::refresh(ui),
        3 => logspage::refresh(ui),
        4 => {
            let _ = ui.page_settings.ScrollToVerticalOffset(0.0);
        }
        _ => {}
    }
}

/// 每秒一次：刷新当前页与状态栏。
fn tick(ui: &ctl::Ui) {
    statuspage::update_bar(ui);
    match current_page() {
        2 => statuspage::refresh(ui),
        3 => {
            if logspage::auto_refresh() {
                logspage::refresh(ui);
            }
        }
        _ => {}
    }
    mountpage::update_buttons(ui);
}

// ---------------------------------------------------------------------------
// 托盘
// ---------------------------------------------------------------------------

fn build_tray_menu() -> Vec<TrayMenuItem> {
    let st = state::state();
    let mut items = vec![TrayMenuItem::new("显示主窗口", TrayEvent::Show)];

    if !st.cfg.profiles.is_empty() {
        items.push(
            TrayMenuItem::new("— 挂载点 —", TrayEvent::Show)
                .disabled()
                .with_separator(),
        );
    }
    let mounted: Vec<String> = crate::mount::MountManager::global()
        .snapshots()
        .into_iter()
        .map(|s| s.profile_id)
        .collect();

    for p in &st.cfg.profiles {
        let is_on = mounted.iter().any(|id| id == &p.id);
        let label = if is_on {
            let letter = crate::mount::MountManager::global()
                .snapshot(&p.id)
                .map(|s| s.letter)
                .map(|c| format!("{c}:"))
                .unwrap_or_default();
            format!("卸载 {}（{}）", profile_label(p), letter)
        } else {
            format!("挂载 {}", profile_label(p))
        };
        items.push(TrayMenuItem::new(
            label,
            TrayEvent::ToggleProfile(p.id.clone()),
        ));
    }

    if !mounted.is_empty() {
        items.push(TrayMenuItem::new("全部卸载", TrayEvent::UnmountAll).with_separator());
    }
    items.push(TrayMenuItem::new("退出", TrayEvent::Quit).with_separator());
    items
}

fn profile_label(p: &Profile) -> String {
    if p.name.trim().is_empty() {
        "未命名".to_string()
    } else {
        p.name.clone()
    }
}

fn handle_tray_event(ev: TrayEvent) {
    match ev {
        TrayEvent::Show => run_on_ui(show_main_window),
        TrayEvent::Quit => run_on_ui(request_quit),
        TrayEvent::UnmountAll => {
            std::thread::spawn(|| {
                crate::mount::MountManager::global().unmount_all();
                run_on_ui(|| {
                    if let Some(ui) = current_ui() {
                        statuspage::refresh(&ui);
                        mountpage::refresh_list(&ui);
                        mountpage::update_buttons(&ui);
                    }
                });
            });
        }
        TrayEvent::ToggleProfile(id) => {
            std::thread::spawn(move || {
                mountpage::toggle_mount_blocking(&id);
            });
        }
    }
}

/// 当前界面句柄（供托盘等非页面代码刷新用）。
///
/// 由 [`mountpage::wire`] 在接线时登记。
static CURRENT_UI: Mutex<Option<std::sync::Arc<ctl::Ui>>> = Mutex::new(None);

/// 登记全局界面句柄。
pub fn register_ui(ui: std::sync::Arc<ctl::Ui>) {
    *CURRENT_UI.lock().unwrap_or_else(|p| p.into_inner()) = Some(ui);
}

/// 取全局界面句柄。
pub fn current_ui() -> Option<std::sync::Arc<ctl::Ui>> {
    CURRENT_UI
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 启动界面。阻塞直到程序退出。
pub fn run() -> windows::core::Result<()> {
    // ---- WinAppSDK 自包含运行时 ----
    //
    // 运行时必须就在 exe 旁边：WinUI 的资源系统按 exe 所在目录找 `.pri`，
    // 光把 DLL 搜索路径指过去是不够的（实测会在 OnLaunched 之后崩溃）。
    //
    // 单 exe 交付时，`runtime::bootstrap()` 已经把自己复制到运行时目录并重启，
    // 所以走到这里时旁边一定已经有运行时包，naui 的激活逻辑原样生效。
    match naui_winui3::self_contained::SelfContained::activate() {
        Ok(Some(sc)) => {
            tracing::info!("WinAppSDK 自包含运行时已激活：{}", sc.directory());
            std::mem::forget(sc);
        }
        Ok(None) => {
            let msg = "exe 旁边没有 WinAppSDK 运行时包（单 exe 应当先由 runtime::bootstrap 自举）";
            tracing::error!("{msg}");
            return Err(windows::core::Error::new(
                windows::core::HRESULT(0x8007_0000u32 as i32),
                msg,
            ));
        }
        Err(e) => {
            tracing::error!("激活自包含运行时失败：{e}");
            return Err(e);
        }
    }

    init_apartment(ApartmentType::SingleThreaded)?;
    tracing::info!("[boot] apartment ok");

    let build: BuildFn = Box::new(build_ui);
    let slot: &'static Mutex<Option<BuildFn>> = Box::leak(Box::new(Mutex::new(Some(build))));

    tracing::info!("[boot] calling Application::Start");
    Application::Start(&ApplicationInitializationCallback::new(move |_| {
        tracing::info!("[boot] callback enter");
        // 元数据 provider 必须先初始化，否则主题资源解析不了
        XamlControlsXamlMetaDataProvider::Initialize()?;
        tracing::info!("[boot] metadata initialized");
        let provider = XamlControlsXamlMetaDataProvider::new()?;
        let app = Compose::compose(App {
            provider,
            build: slot,
        })?;
        std::mem::forget(app);
        tracing::info!("[boot] app composed");
        Ok(())
    }))?;
    tracing::info!("[boot] Application::Start returned");

    Ok(())
}

/// 单实例守卫。
///
/// 两个实例同时挂同一个盘符会互相打架（后一个挂载失败或覆盖前一个），
/// 而且托盘会出现两个图标。返回 `None` 表示已有实例在跑。
pub fn acquire_single_instance() -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = MUTEX_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: name 以 NUL 结尾；句柄在进程存活期间保持打开（我们故意不关闭它）
    let handle = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) };
    match handle {
        Ok(h) => {
            // SAFETY: 无参数
            let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            if exists {
                // SAFETY: 我们刚创建的句柄
                unsafe {
                    let _ = windows::Win32::Foundation::CloseHandle(h);
                }
                None
            } else {
                Some(h)
            }
        }
        Err(e) => {
            tracing::warn!("创建单实例互斥量失败（忽略，继续运行）：{e}");
            // 拿不到锁就当作没有其他实例：宁可允许双开，也不要让程序起不来。
            None.or(Some(windows::Win32::Foundation::HANDLE::default()))
        }
    }
}

const MUTEX_NAME: &str = "Local\\WebDAVMountSingleInstance";
const SHOW_EVENT_NAME: &str = "Local\\WebDAVMountShowWindow";

/// 通知已在运行的实例「把窗口显示出来」。
///
/// 双击 exe 第二次时，新实例不该只是静默退出——用户会以为程序没反应。
pub fn signal_existing_instance() {
    use windows::core::PCWSTR;
    use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};

    let name: Vec<u16> = SHOW_EVENT_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: name 以 NUL 结尾；事件不存在时返回错误，忽略即可
    unsafe {
        if let Ok(h) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) {
            let _ = SetEvent(h);
            let _ = windows::Win32::Foundation::CloseHandle(h);
        }
    }
}

/// 起一个线程等「显示窗口」事件（已有实例用）。
fn spawn_show_listener() {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{
        CreateEventW, ResetEvent, WaitForSingleObject,
    };

    std::thread::spawn(|| {
        let name: Vec<u16> = SHOW_EVENT_NAME.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: name 以 NUL 结尾；事件句柄由本线程持有直到线程结束
        let handle = unsafe {
            CreateEventW(
                None,
                true, // 手动重置
                false,
                PCWSTR(name.as_ptr()),
            )
        };
        let Ok(h) = handle else {
            tracing::warn!("创建「显示窗口」事件失败：{handle:?}");
            return;
        };
        loop {
            // SAFETY: h 有效；无限等待由事件触发，进程退出时线程随之结束
            let r = unsafe { WaitForSingleObject(h, windows::Win32::System::Threading::INFINITE) };
            if r != WAIT_OBJECT_0 {
                break;
            }
            // SAFETY: h 有效
            unsafe {
                let _ = ResetEvent(h);
            }
            run_on_ui(show_main_window);
        }
    });
}

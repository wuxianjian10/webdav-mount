//! 技术验证：WinUI 3 + Rust + Acrylic 玻璃背景 + 自包含运行时。
//!
//! 关键点（从 naui-windows 的 app.rs 学到）：
//! Application 必须聚合一个实现了 IApplicationOverrides 与 IXamlMetadataProvider
//! 的对象，并先初始化 XamlControlsXamlMetaDataProvider，否则 XAML 运行时
//! 解析不了 Microsoft.UI.Xaml.Controls 的主题资源。

use std::io::Write;
use std::ptr::NonNull;
use std::sync::Mutex;

use naui_winui3::Microsoft::UI::Xaml::Controls::XamlControlsResources;
use naui_winui3::Microsoft::UI::Xaml::Markup::{
    IXamlMetadataProvider, IXamlMetadataProvider_Impl, IXamlMetadataProvider_Vtbl, IXamlType,
    XamlReader, XmlnsDefinition,
};
use naui_winui3::Microsoft::UI::Xaml::Media::SystemBackdrop;
use naui_winui3::Microsoft::UI::Xaml::XamlTypeInfo::XamlControlsXamlMetaDataProvider;
use naui_winui3::Microsoft::UI::Xaml::{
    Application, ApplicationInitializationCallback, IApplicationFactory, IApplicationOverrides,
    IApplicationOverrides_Impl, IApplicationOverrides_Vtbl, LaunchActivatedEventArgs, Window,
};
use naui_winui3::Windows::UI::Xaml::Interop::TypeName;
use naui_winui3::{init_apartment, ApartmentType, ChildClass, Compose, CreateInstanceFn};
use windows::core::{
    Array, ComObject, ComObjectInner, ComObjectInterface, IInspectable, IInspectable_Vtbl,
    Interface, InterfaceRef, IUnknown, IUnknownImpl, Ref, GUID, HRESULT, HSTRING,
};
use windows::Win32::System::WinRT::RoGetActivationFactory;

fn marker(msg: &str) {
    let path = std::env::temp_dir().join("wdm-spike-marker.txt");
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(f, "{msg}").unwrap();
}

/// 创建 DesktopAcrylicBackdrop（Win10 没有 Mica，玻璃模糊只能靠它）。
///
/// 它是可组合类，`IActivationFactory::ActivateInstance` 返回 E_NOTIMPL，
/// 必须走它自己的组合工厂 `IDesktopAcrylicBackdropFactory::CreateInstance`。
/// 该接口不在投影里，但 ABI 与所有组合工厂一致（IInspectable 6 槽 + CreateInstance），
/// 所以枚举工厂实现的接口、跳过 IActivationFactory 后按槽位调用。
fn acrylic_backdrop() -> windows::core::Result<SystemBackdrop> {
    use windows_core::Type;

    // IActivationFactory 的第 6 槽是 ActivateInstance(this, result)，
    // 与 CreateInstance(this, outer, inner, result) 的 ABI 不同，误调会写空指针崩溃。
    const IID_ACTIVATION_FACTORY: GUID = GUID::from_u128(0x00000035_0000_0000_c000_000000000046);

    let class = HSTRING::from("Microsoft.UI.Xaml.Media.DesktopAcrylicBackdrop");
    let factory: IInspectable = unsafe { RoGetActivationFactory(&class)? };

    // IInspectable 没投影 GetIids，手动走 vtable
    let iids: Vec<GUID> = unsafe {
        let vtable = Interface::vtable(&factory);
        let mut count: u32 = 0;
        let mut values: *mut GUID = std::ptr::null_mut();
        (vtable.GetIids)(Interface::as_raw(&factory), &mut count, &mut values).ok()?;
        let list = std::slice::from_raw_parts(values, count as usize).to_vec();
        windows::Win32::System::Com::CoTaskMemFree(Some(values as *const _));
        list
    };
    marker(&format!("backdrop: factory exposes {} iids", iids.len()));

    for iid in &iids {
        if *iid == <IInspectable as Interface>::IID
            || *iid == <IUnknown as Interface>::IID
            || *iid == IID_ACTIVATION_FACTORY
        {
            continue;
        }
        let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
        if unsafe { factory.query(iid, &mut raw) }.is_err() || raw.is_null() {
            continue;
        }
        unsafe {
            let vtbl = *(raw as *const *const std::ffi::c_void);
            let create: unsafe extern "system" fn(
                *mut std::ffi::c_void,
                *mut std::ffi::c_void,
                *mut *mut std::ffi::c_void,
                *mut *mut std::ffi::c_void,
            ) -> HRESULT = std::mem::transmute(*(vtbl as *const *const std::ffi::c_void).add(6));

            let mut inner: *mut std::ffi::c_void = std::ptr::null_mut();
            let mut result: *mut std::ffi::c_void = std::ptr::null_mut();
            let hr = create(raw, std::ptr::null_mut(), &mut inner, &mut result);
            marker(&format!("backdrop: CreateInstance on {iid:?} -> 0x{:08x}", hr.0 as u32));
            if hr.is_err() || result.is_null() {
                continue;
            }
            return SystemBackdrop::from_abi(result);
        }
    }

    Err(windows::core::Error::from(HRESULT(-2147467262)))
}

type BuildFn = Box<dyn FnOnce() -> windows::core::Result<()> + Send + 'static>;

pub struct App {
    provider: XamlControlsXamlMetaDataProvider,
    state: &'static Mutex<Option<BuildFn>>,
}

impl IApplicationOverrides_Impl for AppImpl {
    fn OnLaunched(&self, _args: Ref<'_, LaunchActivatedEventArgs>) -> windows::core::Result<()> {
        marker("OnLaunched: enter");
        let current = Application::Current()?;

        // Fluent 默认样式（圆角、配色、阴影）必须手动并入
        let fluent = XamlControlsResources::new()?
            .cast::<naui_winui3::Microsoft::UI::Xaml::ResourceDictionary>()?;
        current.Resources()?.MergedDictionaries()?.Append(&fluent)?;
        std::mem::forget(fluent);
        marker("OnLaunched: fluent resources merged");

        let build = self.this.state.lock().unwrap().take();
        if let Some(build) = build {
            if let Err(e) = build() {
                marker(&format!("build: ERROR {e}"));
            }
        }
        marker("OnLaunched: leave");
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
        iid: *const GUID,
        interface: *mut *mut std::ffi::c_void,
    ) -> HRESULT {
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

const UI_XAML: &str = r##"<StackPanel
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Spacing="14" Padding="32">
    <TextBlock x:Name="Title" Text="WebDAV Mount" FontSize="30" FontWeight="SemiBold"/>
    <TextBlock Text="WinUI 3 + Rust + Acrylic 玻璃模糊" FontSize="16" Opacity="0.8"/>
    <Button x:Name="MountButton" Content="挂载" HorizontalAlignment="Left"/>
</StackPanel>"##;

fn build_ui() -> windows::core::Result<()> {
    let window = Window::new()?;
    window.SetTitle(&HSTRING::from("WebDAV Mount 技术验证"))?;

    // 用 XAML 字符串在运行时构建界面
    let root = XamlReader::Load(&HSTRING::from(UI_XAML))?;
    let element = root.cast::<naui_winui3::Microsoft::UI::Xaml::FrameworkElement>()?;
    marker("xaml: loaded via XamlReader");

    // 验证 FindName 能取到命名元素
    match element.FindName(&HSTRING::from("MountButton")) {
        Ok(btn) => {
            let btn = btn.cast::<naui_winui3::Microsoft::UI::Xaml::Controls::Button>()?;
            marker(&format!("findname: ok, content={:?}", btn.Content()?));
        }
        Err(e) => marker(&format!("findname: FAILED {e}")),
    }

    window.SetContent(&element)?;

    // 玻璃模糊
    match acrylic_backdrop() {
        Ok(backdrop) => {
            window.SetSystemBackdrop(&backdrop)?;
            std::mem::forget(backdrop);
            marker("backdrop: acrylic applied");
        }
        Err(e) => marker(&format!("backdrop: FAILED {e}")),
    }

    window.Activate()?;
    std::mem::forget(window);
    marker("window: activated");
    Ok(())
}

fn main() -> windows::core::Result<()> {
    let _ = std::fs::remove_file(std::env::temp_dir().join("wdm-spike-marker.txt"));
    marker("main: enter");

    let mode = std::env::var("WDM_MODE").unwrap_or_else(|_| "selfcontained".into());
    marker(&format!("mode: {mode}"));

    if mode == "bootstrap" {
        match naui_winui3::bootstrap::PackageDependency::initialize(
            naui_winui3::bootstrap::Version::V1_4,
        ) {
            Ok(dep) => {
                marker(&format!("bootstrap: ok, {}", dep.package_full_name()));
                std::mem::forget(dep);
            }
            Err(e) => marker(&format!("bootstrap: ERROR {e}")),
        }
    } else {
        match naui_winui3::self_contained::SelfContained::activate() {
            Ok(Some(sc)) => {
                marker(&format!("self-contained: ok, dir={}", sc.directory()));
                std::mem::forget(sc);
            }
            Ok(None) => marker("self-contained: no bundle next to exe"),
            Err(e) => marker(&format!("self-contained: ERROR {e}")),
        }
    }

    init_apartment(ApartmentType::SingleThreaded)?;
    marker("apartment: ok");

    let build: BuildFn = Box::new(build_ui);
    let state: &'static Mutex<Option<BuildFn>> =
        Box::leak(Box::new(Mutex::new(Some(build))));

    Application::Start(&ApplicationInitializationCallback::new(move |_| {
        marker("callback: enter");
        // 元数据 provider 必须先初始化，否则主题资源解析不了
        XamlControlsXamlMetaDataProvider::Initialize()?;
        let provider = XamlControlsXamlMetaDataProvider::new()?;
        let app = Compose::compose(App { provider, state })?;
        std::mem::forget(app);
        marker("callback: app composed");
        Ok(())
    }))?;

    marker("Start: returned");
    Ok(())
}

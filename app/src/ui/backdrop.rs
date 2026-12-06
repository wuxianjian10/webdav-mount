//! 亚克力（Acrylic）玻璃背景。
//!
//! WinUI 3 的 `DesktopAcrylicBackdrop` 是**可组合类**：
//! 它的 `IActivationFactory::ActivateInstance` 返回 `E_NOTIMPL`，
//! 必须走它自己的组合工厂 `IDesktopAcrylicBackdropFactory::CreateInstance`。
//! 而这个接口不在 `naui-winui3` 的投影里。
//!
//! 办法：所有组合工厂的 ABI 都一样（`IInspectable` 6 槽 + `CreateInstance`），
//! 所以枚举工厂实现的接口、跳过 `IActivationFactory` 后按槽位调用第 6 槽。
//!
//! ## 为什么不用 Mica
//!
//! Mica 需要 Windows 11。用户的机器是 Windows 10（Acrylic 在 Win10 上可用），
//! 而且明确要求「玻璃模糊」——Acrylic 才是那个「毛玻璃」观感。

use naui_winui3::Microsoft::UI::Xaml::Media::SystemBackdrop;
use windows::core::{Interface, GUID, HRESULT, HSTRING, IInspectable, IUnknown};
use windows_core::Type;
use windows::Win32::System::WinRT::RoGetActivationFactory;

/// `IActivationFactory` 的 IID。它的第 6 槽是 `ActivateInstance(this, result)`，
/// 与 `CreateInstance(this, outer, inner, result)` 的 ABI **不同**，
/// 误调会往空指针写数据直接崩，所以必须显式跳过。
const IID_ACTIVATION_FACTORY: GUID = GUID::from_u128(0x00000035_0000_0000_c000_000000000046);

/// 创建 `DesktopAcrylicBackdrop`。
pub fn acrylic() -> windows::core::Result<SystemBackdrop> {
    let class = HSTRING::from("Microsoft.UI.Xaml.Media.DesktopAcrylicBackdrop");
    // SAFETY: class 是合法的 WinRT 类名；返回的工厂由 RAII 管理
    let factory: IInspectable = unsafe { RoGetActivationFactory(&class)? };

    // `IInspectable` 没有投影 `GetIids`，手动走 vtable。
    // SAFETY: factory 是有效的 IInspectable，vtable 布局由 WinRT 规范保证
    let iids: Vec<GUID> = unsafe {
        let vtable = Interface::vtable(&factory);
        let mut count: u32 = 0;
        let mut values: *mut GUID = std::ptr::null_mut();
        (vtable.GetIids)(Interface::as_raw(&factory), &mut count, &mut values).ok()?;
        let list = std::slice::from_raw_parts(values, count as usize).to_vec();
        windows::Win32::System::Com::CoTaskMemFree(Some(values as *const _));
        list
    };

    for iid in &iids {
        if *iid == <IInspectable as Interface>::IID
            || *iid == <IUnknown as Interface>::IID
            || *iid == IID_ACTIVATION_FACTORY
        {
            continue;
        }
        let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: iid 来自 GetIids，一定是该对象实现的接口
        if unsafe { factory.query(iid, &mut raw) }.is_err() || raw.is_null() {
            continue;
        }
        // SAFETY: raw 指向一个组合工厂；第 6 槽是 CreateInstance(this, outer, inner, result)。
        // 调用成功后 result 的所有权交给 SystemBackdrop，raw 由本作用域末尾释放。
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
            if hr.is_err() || result.is_null() {
                // inner 在失败时可能非空，必须释放，否则泄漏
                if !inner.is_null() {
                    let unk: IUnknown = IUnknown::from_raw(inner);
                    drop(unk);
                }
                continue;
            }
            // inner 是聚合对象的「非委托 IUnknown」，由外层对象持有，这里不能释放
            let backdrop = SystemBackdrop::from_abi(result);
            let _ = IUnknown::from_raw(raw);
            return backdrop;
        }
    }

    Err(windows::core::Error::from(HRESULT(-2147467262))) // E_FAIL
}

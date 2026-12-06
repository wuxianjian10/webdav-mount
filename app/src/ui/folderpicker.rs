//! 文件夹选择对话框（`IFileDialog` + `FOS_PICKFOLDERS`）。
//!
//! WinUI 的 `FolderPicker` 在**非打包**应用里需要额外初始化窗口所有者，
//! 还要处理 `IInitializeWithWindow`；而 Win32 的 `IFileDialog` 在桌面应用里
//! 直接可用、行为一致，所以这里用它。
//!
//! ## 为什么不用 `SHBrowseForFolder`
//!
//! 老 API 不能设置初始目录、不能改标题、也不能在对话框里新建文件夹——
//! 而「自定义缓存目录」恰恰经常需要新建一个空目录。

use std::path::PathBuf;

use windows::core::PCWSTR;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileDialog, IShellItem, SHCreateItemFromParsingName, FILEOPENDIALOGOPTIONS,
    FOS_FORCEFILESYSTEM, FOS_NOVALIDATE, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

/// 弹出「选择文件夹」对话框。
///
/// `initial` 是对话框打开时所在的目录（不存在则忽略）。
/// 用户取消返回 `None`。
///
/// **必须在 UI 线程调用**（对话框是模态的）。
pub fn pick_folder(initial: &str) -> Option<PathBuf> {
    // SAFETY: 以下均为标准 COM 调用。所有 out 参数在返回前检查，
    // 失败路径上不泄漏已创建的接口。
    unsafe {
        // 线程可能已经初始化过（WinUI 的 STA），重复初始化返回 S_FALSE 也算成功。
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = hr.is_ok();

        let result = (|| -> Option<PathBuf> {
            let dialog: IFileDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let flags = dialog.GetOptions().ok()?;
            dialog
                .SetOptions(FILEOPENDIALOGOPTIONS(
                    flags.0
                        | FOS_PICKFOLDERS.0
                        | FOS_FORCEFILESYSTEM.0
                        | FOS_PATHMUSTEXIST.0
                        | FOS_NOVALIDATE.0,
                ))
                .ok()?;

            let title: Vec<u16> = "选择缓存目录".encode_utf16().chain(Some(0)).collect();
            let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));

            // 初始目录
            let trimmed = initial.trim();
            if !trimmed.is_empty() && std::path::Path::new(trimmed).is_dir() {
                let wide: Vec<u16> = trimmed.encode_utf16().chain(Some(0)).collect();
                if let Ok(item) =
                    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None)
                {
                    let _ = dialog.SetFolder(&item);
                }
            }

            // Show 返回 HRESULT：用户取消是 HRESULT_FROM_WIN32(ERROR_CANCELLED)
            if dialog.Show(None).is_err() {
                return None;
            }

            let item: IShellItem = dialog.GetResult().ok()?;
            let ptr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            if ptr.is_null() {
                return None;
            }
            let s = ptr.to_string().ok();
            CoTaskMemFree(Some(ptr.0 as *const _));
            s.map(PathBuf::from)
        })();

        if need_uninit {
            CoUninitialize();
        }
        result
    }
}

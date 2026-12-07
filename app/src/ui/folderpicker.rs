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
    Common::COMDLG_FILTERSPEC, FileOpenDialog, FileSaveDialog, IFileDialog, IShellItem,
    SHCreateItemFromParsingName, FILEOPENDIALOGOPTIONS, FOS_FORCEFILESYSTEM, FOS_NOVALIDATE,
    FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

/// 弹出「选择文件夹」对话框。
///
/// `initial` 是对话框打开时所在的目录（不存在则忽略）。
/// 用户取消返回 `None`。
///
/// **必须在 UI 线程调用**（对话框是模态的）。
pub fn pick_folder(initial: &str) -> Option<PathBuf> {
    run_dialog(DialogKind::PickFolder, initial, None).map(|(p, _)| p)
}

/// 弹出「选择要导入的配置文件」对话框。
///
/// 返回 `(路径, 是否用户主动取消)`：取消时路径为 `None`，
/// 这样调用方能区分「用户取消」和「对话框创建失败」——
///
/// **必须在 UI 线程调用。**
pub fn pick_open_file(initial: &str) -> Option<PathBuf> {
    run_dialog(DialogKind::OpenFile, initial, None).map(|(p, _)| p)
}

/// 弹出「保存配置文件」对话框。
///
/// `suggested` 是预填的文件名。用户取消返回 `None`。
///
/// **必须在 UI 线程调用。**
pub fn pick_save_file(initial: &str, suggested: &str) -> Option<PathBuf> {
    run_dialog(DialogKind::SaveFile, initial, Some(suggested)).map(|(p, _)| p)
}

#[derive(Clone, Copy, PartialEq)]
enum DialogKind {
    PickFolder,
    OpenFile,
    SaveFile,
}

/// 三个对话框共用的实现：只有 `CLSID`、选项位和标题不同。
fn run_dialog(
    kind: DialogKind,
    initial: &str,
    suggested: Option<&str>,
) -> Option<(PathBuf, bool)> {
    // SAFETY: 以下均为标准 COM 调用。所有 out 参数在返回前检查，
    // 失败路径上不泄漏已创建的接口。
    unsafe {
        // 线程可能已经初始化过（WinUI 的 STA），重复初始化返回 S_FALSE 也算成功。
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = hr.is_ok();

        let result = (|| -> Option<PathBuf> {
            let dialog: IFileDialog = match kind {
                DialogKind::SaveFile => {
                    CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?
                }
                _ => CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?,
            };

            let flags = dialog.GetOptions().ok()?;
            let mut extra = FOS_FORCEFILESYSTEM.0 | FOS_NOVALIDATE.0;
            match kind {
                DialogKind::PickFolder => {
                    extra |= FOS_PICKFOLDERS.0 | FOS_PATHMUSTEXIST.0;
                }
                DialogKind::OpenFile => {
                    extra |= FOS_PATHMUSTEXIST.0;
                }
                DialogKind::SaveFile => {
                    // 覆盖已有文件前必须问一句，否则手滑就把别的配置盖了
                    extra |= FOS_OVERWRITEPROMPT.0;
                }
            }
            dialog
                .SetOptions(FILEOPENDIALOGOPTIONS(flags.0 | extra))
                .ok()?;

            let title = match kind {
                DialogKind::PickFolder => "选择缓存目录",
                DialogKind::OpenFile => "选择要导入的配置文件",
                DialogKind::SaveFile => "导出配置到…",
            };
            let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
            let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));

            // 只有文件对话框需要类型过滤器
            if kind != DialogKind::PickFolder {
                let name: Vec<u16> = "WebDAV Mount 配置 (*.json)"
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
                let pattern: Vec<u16> = "*.json".encode_utf16().chain(Some(0)).collect();
                let all_name: Vec<u16> = "所有文件 (*.*)".encode_utf16().chain(Some(0)).collect();
                let all_pattern: Vec<u16> = "*.*".encode_utf16().chain(Some(0)).collect();
                let specs = [
                    COMDLG_FILTERSPEC {
                        pszName: PCWSTR(name.as_ptr()),
                        pszSpec: PCWSTR(pattern.as_ptr()),
                    },
                    COMDLG_FILTERSPEC {
                        pszName: PCWSTR(all_name.as_ptr()),
                        pszSpec: PCWSTR(all_pattern.as_ptr()),
                    },
                ];
                let _ = dialog.SetFileTypes(&specs);
                let _ = dialog.SetFileTypeIndex(1);
            }

            if let Some(name) = suggested {
                let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
                let _ = dialog.SetFileName(PCWSTR(wide.as_ptr()));
            }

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
        result.map(|p| (p, false))
    }
}


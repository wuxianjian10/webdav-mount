//! 「日志」页面。
//!
//! ## 只显示尾部
//!
//! 环形缓冲最多 5000 条，全量塞进 `TextBox` 会让界面明显卡顿。
//! 这里只取最后 800 条，并且按级别过滤后再截断。
//!
//! ## 滚动位置
//!
//! `TextBox` 没有投影 `ScrollToEnd`，所以「自动刷新」时把新内容整体替换，
//! 文本框会回到顶部。日志是倒序显示（最新在最上面）就没有这个问题，
//! 也符合「诊断时先看最近发生了什么」的习惯。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use naui_winui3::Microsoft::UI::Xaml::Controls::SelectionChangedEventHandler;
use naui_winui3::Microsoft::UI::Xaml::RoutedEventHandler;
use windows::core::HSTRING;

use crate::logging::{self, LogLevel};
use crate::ui::ctl::Ui;

/// 一次最多显示多少行。
const MAX_LINES: usize = 800;

static AUTO_REFRESH: AtomicBool = AtomicBool::new(true);

/// 是否自动刷新（定时器每帧会问一次）。
pub fn auto_refresh() -> bool {
    AUTO_REFRESH.load(Ordering::Relaxed)
}

pub fn wire(ui: &Arc<Ui>) {
    {
        let u = ui.clone();
        let _ = ui
            .log_level_box
            .SelectionChanged(&SelectionChangedEventHandler::new(move |_, _| {
                refresh(&u);
                Ok(())
            }));
    }
    {
        let b = ui.log_auto_box.clone();
        let _ = ui
            .log_auto_box
            .Toggled(&RoutedEventHandler::new(move |_, _| {
                AUTO_REFRESH.store(b.IsOn().unwrap_or(false), Ordering::Relaxed);
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .log_refresh_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                refresh(&u);
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .log_export_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                export(&u);
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .log_clear_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                if let Some(h) = logging::handle() {
                    h.clear();
                }
                refresh(&u);
                Ok(())
            }));
    }

    let _ = ui.log_path_text.SetText(&HSTRING::from(format!(
        "日志目录：{}",
        crate::paths::log_dir().display()
    )));

    // ComboBox 不设 SelectedIndex 就是空白（XAML 里静态声明的项不会自动选第一项）。
    // 默认「全部」，与 min_level() 的 `_ => None` 对应。
    let _ = ui.log_level_box.SetSelectedIndex(0);
}

fn min_level(ui: &Ui) -> Option<LogLevel> {
    match ui.log_level_box.SelectedIndex().unwrap_or(0) {
        1 => Some(LogLevel::Error),
        2 => Some(LogLevel::Warn),
        3 => Some(LogLevel::Info),
        4 => Some(LogLevel::Debug),
        _ => None, // 全部
    }
}

/// 重新填充日志框。
pub fn refresh(ui: &Ui) {
    let Some(handle) = logging::handle() else {
        let _ = ui
            .log_box
            .SetText(&HSTRING::from("日志系统尚未初始化。"));
        return;
    };

    let min = min_level(ui);
    // all() 是按时间正序的（最旧在前），过滤后取尾部，再倒序显示。
    let mut lines: Vec<String> = handle
        .all()
        .into_iter()
        .filter(|e| match min {
            Some(m) => e.level >= m,
            None => true,
        })
        .map(|e| logging::format_line(&e))
        .collect();
    if lines.len() > MAX_LINES {
        let skip = lines.len() - MAX_LINES;
        lines.drain(..skip);
    }
    lines.reverse();

    let dropped = handle.dropped();
    if dropped > 0 {
        lines.insert(
            0,
            format!("—— 环形缓冲已丢弃 {dropped} 条更早的日志 ——"),
        );
    }

    let _ = ui.log_box.SetText(&HSTRING::from(lines.join("\n")));
}

/// 导出到文件。
fn export(ui: &Ui) {
    let Some(handle) = logging::handle() else {
        return;
    };
    let path = crate::paths::log_dir().join(format!(
        "wdm-export-{}.log",
        logging::format_time(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        )
        .replace(':', "")
    ));
    match logging::export_to_file(&handle, &path) {
        Ok(()) => {
            crate::ui::notify_tray("日志已导出", &path.display().to_string());
            // 借用状态页的消息栏不合适（跨页），这里直接用日志框顶部提示
            let _ = ui.log_path_text.SetText(&HSTRING::from(format!(
                "已导出到：{}",
                path.display()
            )));
        }
        Err(e) => {
            let _ = ui
                .log_path_text
                .SetText(&HSTRING::from(format!("导出失败：{e:#}")));
        }
    }
}

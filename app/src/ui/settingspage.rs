//! 「设置」页面。
//!
//! 这里改的是**应用级**设置（`AppSettings`），与具体挂载点无关。
//! 开机自启要写注册表，属于「外部副作用」，所以：
//!
//! - 开关状态以**注册表实际内容**为准，而不是配置文件里的字段；
//! - 写注册表失败时把开关弹回去，并明确报错——不能出现
//!   「界面显示已开启，实际没写进去」的情况。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use naui_winui3::Microsoft::UI::Xaml::Controls::{
    InfoBarSeverity, SelectionChangedEventHandler, TextChangedEventHandler,
};
use naui_winui3::Microsoft::UI::Xaml::RoutedEventHandler;
use windows::core::HSTRING;

use crate::ui::ctl::Ui;
use crate::ui::mountpage::{hide_msg, show_msg};
use crate::ui::state;

static LOADING: AtomicBool = AtomicBool::new(false);

/// 日志级别下拉框顺序。
const LEVELS: [&str; 5] = ["error", "warn", "info", "debug", "trace"];

fn level_index(s: &str) -> i32 {
    LEVELS
        .iter()
        .position(|l| l.eq_ignore_ascii_case(s.trim()))
        .unwrap_or(2) as i32
}

pub fn wire(ui: &Arc<Ui>) {
    {
        let u = ui.clone();
        let _ = ui
            .auto_start_box
            .Toggled(&RoutedEventHandler::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    apply_auto_start(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui.start_min_box.Toggled(&RoutedEventHandler::new(move |_, _| {
            if !LOADING.load(Ordering::Relaxed) {
                pull(&u);
            }
            Ok(())
        }));
    }
    {
        let u = ui.clone();
        let _ = ui.close_tray_box.Toggled(&RoutedEventHandler::new(move |_, _| {
            if !LOADING.load(Ordering::Relaxed) {
                pull(&u);
                crate::ui::set_close_to_tray(u.close_tray_box.IsOn().unwrap_or(true));
            }
            Ok(())
        }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .log_level_setting_box
            .SelectionChanged(&SelectionChangedEventHandler::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    pull(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .log_keep_box
            .TextChanged(&TextChangedEventHandler::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    pull(&u);
                }
                Ok(())
            }));
    }
    {
        let _ = ui
            .driver_open_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                open_url("https://winfsp.dev/rel/");
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .driver_recheck_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                load(&u);
                show_msg(
                    &u.settings_msg_bar,
                    InfoBarSeverity::Informational,
                    "已重新检测",
                    "驱动状态已刷新。",
                );
                Ok(())
            }));
    }
}

/// 回填。
pub fn load(ui: &Ui) {
    LOADING.store(true, Ordering::Relaxed);

    let settings = {
        let st = state::state();
        st.cfg.settings.clone()
    };

    // 开机自启以注册表为准
    let reg_enabled = crate::autostart::is_enabled();
    let reg_current = crate::autostart::points_to_current_exe();
    let _ = ui.auto_start_box.SetIsOn(reg_enabled);
    let _ = ui.start_min_box.SetIsOn(settings.start_minimized);
    let _ = ui.close_tray_box.SetIsOn(settings.close_to_tray);
    crate::ui::set_close_to_tray(settings.close_to_tray);

    let _ = ui
        .log_level_setting_box
        .SetSelectedIndex(level_index(&settings.log_level));
    let _ = ui
        .log_keep_box
        .SetText(&HSTRING::from(settings.log_keep_days.to_string()));

    let hint = if reg_enabled && !reg_current {
        "⚠ 注册表里的自启命令指向的不是当前这个 exe（程序被移动过）。关掉再打开即可重新登记。"
    } else if reg_enabled {
        "已登记到 HKCU\\...\\Run，当前用户登录时自动启动。"
    } else {
        "未开启。开启后会在当前用户的启动项里登记，不需要管理员权限。"
    };
    let _ = ui.auto_start_hint.SetText(&HSTRING::from(hint));

    // 驱动
    let drv = crate::winfsp_probe::detect();
    let _ = ui.driver_text.SetText(&HSTRING::from(drv.summary()));
    let _ = ui
        .driver_open_button
        .SetIsEnabled(drv.problem.is_some() || !drv.ok());

    // 路径
    let paths = format!(
        "配置文件：{}\n日志目录：{}\n缓存根目录：{}\n运行时目录：{}",
        crate::paths::config_file().display(),
        crate::paths::log_dir().display(),
        crate::paths::local_data_dir().join("cache").display(),
        crate::paths::runtime_dir().display(),
    );
    let _ = ui.paths_text.SetText(&HSTRING::from(paths));

    let about = format!(
        "WebDAV Mount {}\n\
         把 WebDAV 挂载为本地盘符。WinFsp 负责文件系统层，WinUI 3 负责界面。\n\
         密码用 Windows DPAPI 加密保存，只有当前账户能解开。",
        env!("CARGO_PKG_VERSION")
    );
    let _ = ui.about_text.SetText(&HSTRING::from(about));

    LOADING.store(false, Ordering::Relaxed);
}

/// 读表单写回 `AppSettings`（内存）。
pub fn pull(ui: &Ui) {
    let start_min = ui.start_min_box.IsOn().unwrap_or(true);
    let close_tray = ui.close_tray_box.IsOn().unwrap_or(true);
    let level = LEVELS
        .get(ui.log_level_setting_box.SelectedIndex().unwrap_or(2).max(0) as usize)
        .copied()
        .unwrap_or("info")
        .to_string();
    let keep = ui
        .log_keep_box
        .Text()
        .unwrap_or_default()
        .to_string()
        .trim()
        .parse::<u32>()
        .ok();

    let mut st = state::state();
    st.cfg.settings.start_minimized = start_min;
    st.cfg.settings.close_to_tray = close_tray;
    st.cfg.settings.log_level = level;
    if let Some(k) = keep {
        st.cfg.settings.log_keep_days = k.clamp(1, 365);
    }
    st.dirty = true;
}

/// 应用开机自启开关（写注册表）。
fn apply_auto_start(ui: &Ui) {
    let want = ui.auto_start_box.IsOn().unwrap_or(false);
    match crate::autostart::set_enabled(want) {
        Ok(()) => {
            {
                let mut st = state::state();
                st.cfg.settings.auto_start = want;
                st.dirty = true;
            }
            hide_msg(&ui.settings_msg_bar);
        }
        Err(e) => {
            // 写失败要把开关弹回去，否则界面撒谎
            LOADING.store(true, Ordering::Relaxed);
            let _ = ui.auto_start_box.SetIsOn(!want);
            LOADING.store(false, Ordering::Relaxed);
            show_msg(
                &ui.settings_msg_bar,
                InfoBarSeverity::Error,
                "设置开机自启失败",
                &format!("{e:#}"),
            );
        }
    }
    load(ui);
}

fn open_url(url: &str) {
    // SAFETY: 只是启动一个进程，参数是固定 URL
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
}

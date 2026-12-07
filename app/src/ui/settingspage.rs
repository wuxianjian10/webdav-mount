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
        let u = ui.clone();
        let _ = ui
            .playlist_follow_box
            .Toggled(&RoutedEventHandler::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    pull(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .playlist_auto_discover_box
            .Toggled(&RoutedEventHandler::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    pull(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .playlist_url_box
            .TextChanged(&TextChangedEventHandler::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    pull(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .playlist_names_box
            .TextChanged(&TextChangedEventHandler::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    pull(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .playlist_path_box
            .TextChanged(&TextChangedEventHandler::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    pull(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .playlist_detect_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                run_detect(&u);
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .playlist_poll_box
            .TextChanged(&TextChangedEventHandler::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    pull(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui.playlist_ahead_slider.ValueChanged(
            &naui_winui3::Microsoft::UI::Xaml::Controls::Primitives::RangeBaseValueChangedEventHandler::new(
                move |_, _| {
                    if !LOADING.load(Ordering::Relaxed) {
                        pull(&u);
                    }
                    Ok(())
                },
            ),
        );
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
    {
        let u = ui.clone();
        let _ = ui
            .config_export_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                run_export(&u);
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .config_import_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                run_import(&u);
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

    // 点播列表跟随
    let _ = ui.playlist_follow_box.SetIsOn(settings.playlist_follow);
    let _ = ui
        .playlist_auto_discover_box
        .SetIsOn(settings.playlist_auto_discover);
    let _ = ui
        .playlist_url_box
        .SetText(&HSTRING::from(settings.playlist_url.as_str()));
    let _ = ui
        .playlist_poll_box
        .SetText(&HSTRING::from(settings.playlist_poll_secs.to_string()));
    let _ = ui
        .playlist_names_box
        .SetText(&HSTRING::from(settings.playlist_process_names.as_str()));
    let _ = ui
        .playlist_path_box
        .SetText(&HSTRING::from(settings.playlist_app_path.as_str()));
    let ahead = settings.playlist_ahead.clamp(1, 10);
    let _ = ui.playlist_ahead_slider.SetValue2(ahead as f64);
    let _ = ui
        .playlist_ahead_label
        .SetText(&HSTRING::from(format!("提前预取 {ahead} 集")));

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

    let portable = if crate::paths::is_portable() {
        "当前为便携模式：配置、缓存、日志、运行时都放在 exe 所在目录，整个文件夹拷走即可换机器使用。"
    } else {
        "当前为普通模式：数据放在 AppData。想改成便携模式，把 exe 和 config.json 放进同一个文件夹（或在 exe 旁建一个 portable.txt）即可。"
    };
    let _ = ui.portable_text.SetText(&HSTRING::from(portable));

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

    // 点播列表跟随
    let playlist_follow = ui.playlist_follow_box.IsOn().unwrap_or(false);
    let playlist_auto = ui.playlist_auto_discover_box.IsOn().unwrap_or(true);
    let playlist_url = ui
        .playlist_url_box
        .Text()
        .unwrap_or_default()
        .to_string()
        .trim()
        .to_string();
    let playlist_poll = ui
        .playlist_poll_box
        .Text()
        .unwrap_or_default()
        .to_string()
        .trim()
        .parse::<u64>()
        .ok();
    let playlist_names = ui
        .playlist_names_box
        .Text()
        .unwrap_or_default()
        .to_string()
        .trim()
        .to_string();
    let playlist_path = ui
        .playlist_path_box
        .Text()
        .unwrap_or_default()
        .to_string()
        .trim()
        .to_string();
    let playlist_ahead = ui.playlist_ahead_slider.Value().unwrap_or(2.0).round() as u32;

    let mut st = state::state();
    st.cfg.settings.start_minimized = start_min;
    st.cfg.settings.close_to_tray = close_tray;
    st.cfg.settings.log_level = level;
    if let Some(k) = keep {
        st.cfg.settings.log_keep_days = k.clamp(1, 365);
    }
    st.cfg.settings.playlist_follow = playlist_follow;
    st.cfg.settings.playlist_auto_discover = playlist_auto;
    if !playlist_url.is_empty() {
        st.cfg.settings.playlist_url = playlist_url;
    }
    if let Some(p) = playlist_poll {
        st.cfg.settings.playlist_poll_secs = p.clamp(1, 300);
    }
    st.cfg.settings.playlist_process_names = playlist_names;
    st.cfg.settings.playlist_app_path = playlist_path;
    st.cfg.settings.playlist_ahead = playlist_ahead.clamp(1, 10);
    st.dirty = true;

    // 设置页没有「保存」按钮，改动必须立刻落盘：
    // 点播列表跟随是轮询线程在读的，不落盘的话关了窗口设置就丢了。
    if let Err(e) = st.save() {
        tracing::warn!("保存设置失败：{e:#}");
    }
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

/// 立即探测一次点播软件。
///
/// 探测要枚举进程 + 逐个端口试探，可能要一两秒，所以放后台线程跑，
/// 结果回来后再写界面——不能在 UI 线程里同步等。
fn run_detect(ui: &Arc<Ui>) {
    let _ = ui
        .playlist_detect_text
        .SetText(&HSTRING::from("正在探测…"));

    let settings = {
        let st = state::state();
        crate::playlist::PlaylistSettings::from_app(&st.cfg.settings)
    };
    let extra: Vec<u16> = crate::discover::port_of_url(&settings.url)
        .into_iter()
        .collect();
    let rules = settings.match_rules();
    let u = ui.clone();

    std::thread::spawn(move || {
        let found = crate::discover::discover(&extra, &rules);
        let text = match &found {
            Some(d) => d.describe(),
            None => "未识别到点播软件进程。请确认它正在运行，或在下面手填进程名 / 软件路径 / 接口地址。".to_string(),
        };
        // 回到 UI 线程写控件
        let _ = u.playlist_detect_text.SetText(&HSTRING::from(text));
        if let Some(d) = found {
            LOADING.store(true, Ordering::Relaxed);
            let _ = u.playlist_url_box.SetText(&HSTRING::from(d.url.as_str()));
            LOADING.store(false, Ordering::Relaxed);
            let mut st = state::state();
            st.cfg.settings.playlist_url = d.url;
            if let Err(e) = st.save() {
                tracing::warn!("保存探测结果失败：{e:#}");
            }
        }
    });
}

fn open_url(url: &str) {
    // SAFETY: 只是启动一个进程，参数是固定 URL
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
}

/// 导出配置到用户选的位置。
///
/// 先 `save()` 再导出：用户在界面上改的密码只存在内存里（明文），
/// 不落盘的话导出去的是旧密文，导入方拿到的就是个过期密码。
fn run_export(ui: &Arc<Ui>) {
    let initial = crate::paths::app_data_dir().display().to_string();
    let suggested = crate::configio::suggested_file_name();

    let Some(dest) = crate::ui::folderpicker::pick_save_file(&initial, &suggested) else {
        // 用户取消，不该弹报错
        return;
    };

    let cfg = {
        let mut st = state::state();
        if let Err(e) = st.save() {
            show_msg(
                &ui.settings_msg_bar,
                InfoBarSeverity::Error,
                "导出前保存配置失败",
                &format!("{e:#}"),
            );
            return;
        }
        st.cfg.clone()
    };

    match crate::configio::export_config(&cfg, &dest) {
        Ok(sum) => {
            let mut msg = format!(
                "已导出 {} 个挂载点到：\n{}",
                sum.profiles,
                sum.path.display()
            );
            if sum.with_password > 0 {
                msg.push_str(&format!(
                    "\n其中 {} 个带密码——密码是 DPAPI 密文，换机器或换账户后需要重新输入。",
                    sum.with_password
                ));
            }
            let _ = ui.config_io_text.SetText(&HSTRING::from(msg.clone()));
            show_msg(
                &ui.settings_msg_bar,
                InfoBarSeverity::Success,
                "配置已导出",
                &msg,
            );
        }
        Err(e) => {
            let text = format!("导出失败：{e:#}");
            let _ = ui.config_io_text.SetText(&HSTRING::from(text.clone()));
            show_msg(&ui.settings_msg_bar, InfoBarSeverity::Error, "导出失败", &text);
        }
    }
}

/// 从用户选的文件导入配置。
///
/// 导入是**整体覆盖**，所以 `configio::import_config` 内部会先备份。
/// 写盘后必须 `reload()`——否则界面还拿着旧配置的内存副本，
/// 下次任何一次 `pull()` 都会把导入的配置又覆盖回去。
fn run_import(ui: &Arc<Ui>) {
    let initial = crate::paths::app_data_dir().display().to_string();

    let Some(src) = crate::ui::folderpicker::pick_open_file(&initial) else {
        return;
    };

    let result = {
        let st = state::state();
        crate::configio::import_config(&st.store, &src)
    };

    match result {
        Ok(sum) => {
            {
                let mut st = state::state();
                st.reload();
            }
            load(ui);

            let mut msg = format!("已导入 {} 个挂载点。", sum.profiles);
            if let Some(b) = &sum.backup {
                msg.push_str(&format!("\n覆盖前的配置已备份到：{}", b.display()));
            }
            if sum.passwords_unreadable > 0 {
                msg.push_str(&format!(
                    "\n⚠ 有 {} 个挂载点的密码在当前机器上解不开（DPAPI 绑定导出时的用户与机器），请到挂载页重新输入。",
                    sum.passwords_unreadable
                ));
            }
            if !sum.warnings.is_empty() {
                msg.push_str("\n导入的配置自身有这些问题（挂载页会再校验一次）：");
                for w in sum.warnings.iter().take(5) {
                    msg.push_str(&format!("\n· {w}"));
                }
            }
            msg.push_str("\n已挂载的盘符不受影响；重启程序后新配置才完全生效。");

            let _ = ui.config_io_text.SetText(&HSTRING::from(msg.clone()));
            show_msg(
                &ui.settings_msg_bar,
                if sum.passwords_unreadable > 0 {
                    InfoBarSeverity::Warning
                } else {
                    InfoBarSeverity::Success
                },
                "配置已导入",
                &msg,
            );
        }
        Err(e) => {
            let text = format!("导入失败，当前配置未被改动：{e:#}");
            let _ = ui.config_io_text.SetText(&HSTRING::from(text.clone()));
            show_msg(&ui.settings_msg_bar, InfoBarSeverity::Error, "导入失败", &text);
        }
    }
}

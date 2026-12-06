//! 「挂载点」页面。
//!
//! ## 表单同步策略
//!
//! 字段一改就写回内存里的工作副本（[`crate::ui::state::AppState`]），
//! **但不落盘**。落盘只发生在用户点「保存配置」时。
//! 这样：
//!
//! - 切换 profile 不会丢改动；
//! - 输了一半密码切走也不会把半截密码写进磁盘；
//! - 不会在用户不知情的情况下改配置文件。
//!
//! ## 回填时的反馈环
//!
//! `load_selected` 给输入框赋值会触发 `TextChanged`，
//! 而 `TextChanged` 又会调 `pull_form` 把表单写回去——看似死循环，
//! 实际是幂等的，但会**在每次加载时把 `dirty` 置真**，
//! 还会把密码框清空的动作当成「用户清空了密码」。
//! 所以用 [`LOADING`] 守卫：回填期间忽略所有变更事件。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use naui_winui3::Microsoft::UI::Xaml::Controls::{
    Button, ComboBoxItem, InfoBar, InfoBarSeverity, SelectionChangedEventHandler, TextBlock,
    TextChangedEventHandler,
};
use naui_winui3::Microsoft::UI::Xaml::RoutedEventHandler;
use naui_winui3::Microsoft::UI::Xaml::Markup::XamlReader;
use naui_winui3::Microsoft::UI::Xaml::Media::SolidColorBrush;
use naui_winui3::Microsoft::UI::Xaml::FrameworkElement;
use windows::core::{Interface, HSTRING};

use crate::config::{AuthKind, Profile};
use crate::mount::{self, MountManager};
use crate::ui::ctl::{find_in, Ui};
use crate::ui::{fmt, run_on_ui, state, xaml};

/// 回填期间忽略变更事件。
static LOADING: AtomicBool = AtomicBool::new(false);
/// 挂载/卸载进行中（防止重复点击）。
static BUSY: AtomicBool = AtomicBool::new(false);

fn is_loading() -> bool {
    LOADING.load(Ordering::Relaxed)
}

/// InfoBar 提示。
pub fn show_msg(bar: &InfoBar, severity: InfoBarSeverity, title: &str, message: &str) {
    let _ = bar.SetSeverity(severity);
    let _ = bar.SetTitle(&HSTRING::from(title));
    let _ = bar.SetMessage(&HSTRING::from(message));
    let _ = bar.SetIsOpen(true);
}

pub fn hide_msg(bar: &InfoBar) {
    let _ = bar.SetIsOpen(false);
}

/// 接线所有事件。
pub fn wire(ui: &Arc<Ui>) {
    crate::ui::register_ui(ui.clone());

    // ---- 字段变更 → 写回工作副本 ----
    {
        let u = ui.clone();
        let _ = ui.name_box.TextChanged(&TextChangedEventHandler::new(move |_, _| {
            if !is_loading() {
                pull_form(&u);
            }
            Ok(())
        }));
    }
    {
        let u = ui.clone();
        let _ = ui.url_box.TextChanged(&TextChangedEventHandler::new(move |_, _| {
            if !is_loading() {
                pull_form(&u);
            }
            Ok(())
        }));
    }
    {
        let u = ui.clone();
        let _ = ui.user_box.TextChanged(&TextChangedEventHandler::new(move |_, _| {
            if !is_loading() {
                pull_form(&u);
            }
            Ok(())
        }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .pass_box
            .PasswordChanged(&RoutedEventHandler::new(move |_, _| {
                if !is_loading() {
                    pull_form(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .auth_box
            .SelectionChanged(&SelectionChangedEventHandler::new(move |_, _| {
                if !is_loading() {
                    pull_form(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .letter_box
            .SelectionChanged(&SelectionChangedEventHandler::new(move |_, _| {
                if !is_loading() {
                    pull_form(&u);
                    update_letter_hint(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .read_only_box
            .Toggled(&RoutedEventHandler::new(move |_, _| {
                if !is_loading() {
                    pull_form(&u);
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .auto_mount_box
            .Toggled(&RoutedEventHandler::new(move |_, _| {
                if !is_loading() {
                    pull_form(&u);
                }
                Ok(())
            }));
    }

    // ---- 按钮 ----
    {
        let u = ui.clone();
        let _ = ui
            .add_profile_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                state::state().add_profile();
                refresh_list(&u);
                load_selected(&u);
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .remove_profile_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                remove_selected(&u);
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui.test_button.Click(&RoutedEventHandler::new(move |_, _| {
            test_connection(&u);
            Ok(())
        }));
    }
    {
        let u = ui.clone();
        let _ = ui.save_button.Click(&RoutedEventHandler::new(move |_, _| {
            save_config(&u);
            Ok(())
        }));
    }
    {
        let u = ui.clone();
        let _ = ui.mount_button.Click(&RoutedEventHandler::new(move |_, _| {
            mount_selected(&u);
            Ok(())
        }));
    }
    {
        let u = ui.clone();
        let _ = ui.unmount_button.Click(&RoutedEventHandler::new(move |_, _| {
            unmount_selected(&u);
            Ok(())
        }));
    }
}

// ---------------------------------------------------------------------------
// 列表
// ---------------------------------------------------------------------------

/// 重建左侧列表。
pub fn refresh_list(ui: &Ui) {
    let Ok(children) = ui.profile_list.Children() else {
        return;
    };
    let _ = children.Clear();

    let (profiles, selected, mounted): (Vec<Profile>, Option<String>, Vec<String>) = {
        let st = state::state();
        (
            st.cfg.profiles.clone(),
            st.selected.clone(),
            MountManager::global()
                .snapshots()
                .into_iter()
                .map(|s| s.profile_id)
                .collect(),
        )
    };

    for p in &profiles {
        let Ok(obj) = XamlReader::Load(&HSTRING::from(xaml::PROFILE_ITEM)) else {
            continue;
        };
        let Ok(btn) = obj.cast::<Button>() else { continue };
        let scope: FrameworkElement = match btn.cast() {
            Ok(s) => s,
            Err(_) => continue,
        };

        if let Some(t) = find_in::<naui_winui3::Microsoft::UI::Xaml::Controls::TextBlock>(
            &scope, "ItemName",
        ) {
            let _ = t.SetText(&HSTRING::from(if p.name.trim().is_empty() {
                "（未命名）"
            } else {
                p.name.as_str()
            }));
        }
        if let Some(t) = find_in::<naui_winui3::Microsoft::UI::Xaml::Controls::TextBlock>(
            &scope, "ItemSub",
        ) {
            let _ = t.SetText(&HSTRING::from(if p.url.trim().is_empty() {
                "未填写地址"
            } else {
                p.url.as_str()
            }));
        }
        let is_mounted = mounted.iter().any(|id| id == &p.id);
        if let Some(t) = find_in::<naui_winui3::Microsoft::UI::Xaml::Controls::TextBlock>(
            &scope, "ItemBadge",
        ) {
            let text = if is_mounted {
                let letter = MountManager::global()
                    .snapshot(&p.id)
                    .map(|s| s.letter)
                    .map(|c| format!("{c}:"))
                    .unwrap_or_default();
                letter
            } else {
                String::new()
            };
            let _ = t.SetText(&HSTRING::from(text));
        }

        // 选中项高亮
        if selected.as_deref() == Some(p.id.as_str()) {
            if let Ok(brush) = SolidColorBrush::new() {
                let _ = brush.SetColor(windows::UI::Color {
                    A: 36,
                    R: 0,
                    G: 120,
                    B: 212,
                });
                let _ = btn.SetBackground(&brush);
            }
        }

        let id = p.id.clone();
        let u = ui.clone_handle();
        let _ = btn.Click(&RoutedEventHandler::new(move |_, _| {
            state::state().select(&id);
            refresh_list(&u);
            load_selected(&u);
            Ok(())
        }));

        let _ = children.Append(&btn);
    }

    update_buttons(ui);
}

/// 选中项变化后回填表单。
pub fn load_selected(ui: &Ui) {
    LOADING.store(true, Ordering::Relaxed);

    let (profile, password, locked) = {
        let st = state::state();
        match st.selected_profile().cloned() {
            Some(p) => {
                let pwd = st.password_of(&p.id);
                let locked = st.is_password_locked(&p.id);
                (Some(p), pwd, locked)
            }
            None => (None, String::new(), false),
        }
    };

    match profile {
        None => {
            let _ = ui.name_box.SetText(&HSTRING::from(""));
            let _ = ui.url_box.SetText(&HSTRING::from(""));
            let _ = ui.user_box.SetText(&HSTRING::from(""));
            let _ = ui.pass_box.SetPassword(&HSTRING::from(""));
            let _ = ui.auth_box.SetSelectedIndex(0);
            let _ = ui.read_only_box.SetIsOn(true);
            let _ = ui.auto_mount_box.SetIsOn(false);
            let _ = ui.pass_hint.SetText(&HSTRING::from(""));
        }
        Some(p) => {
            let _ = ui.name_box.SetText(&HSTRING::from(p.name.as_str()));
            let _ = ui.url_box.SetText(&HSTRING::from(p.url.as_str()));
            let _ = ui.user_box.SetText(&HSTRING::from(p.username.as_str()));
            // 密码框永远回填空串：回显明文既没必要也不安全，
            // 占位符会告诉用户「已保存」。
            let _ = ui.pass_box.SetPassword(&HSTRING::from(""));
            let _ = ui
                .auth_box
                .SetSelectedIndex(auth_to_index(p.auth));
            let _ = ui.read_only_box.SetIsOn(p.read_only);
            let _ = ui.auto_mount_box.SetIsOn(p.auto_mount);

            let hint = if locked {
                "⚠ 已保存的密码无法解密（配置可能来自其他机器或账户），请重新输入。"
            } else if !password.is_empty() {
                "密码已保存。留空表示不修改；输入新内容会覆盖。"
            } else {
                "未设置密码。"
            };
            let _ = ui.pass_hint.SetText(&HSTRING::from(hint));

            rebuild_letter_box(ui, &p);
        }
    }

    LOADING.store(false, Ordering::Relaxed);
    // 回填会触发输入框「把焦点元素滚进视口」，导致表单一打开就滚过了标题和名称。
    // 切回顶部，保证用户看到的是一张完整的表单。
    let _ = ui.mount_scroll.ScrollToVerticalOffset(0.0);
    update_buttons(ui);
}

fn auth_to_index(a: AuthKind) -> i32 {
    match a {
        AuthKind::Basic => 0,
        AuthKind::Digest => 1,
        AuthKind::None => 2,
    }
}

fn index_to_auth(i: i32) -> AuthKind {
    match i {
        1 => AuthKind::Digest,
        2 => AuthKind::None,
        _ => AuthKind::Basic,
    }
}

/// 重建盘符下拉框：第 0 项是「自动」，后面是当前可用的盘符。
fn rebuild_letter_box(ui: &Ui, p: &Profile) {
    let Ok(items) = ui.letter_box.Items() else {
        return;
    };
    let _ = items.Clear();

    let mut letters: Vec<char> = Vec::new();
    // 当前配置里的盘符即使被系统占用也要保留，否则用户保存后盘符就丢了
    if let Some(c) = p.drive_letter {
        letters.push(c.to_ascii_uppercase());
    }
    for c in ('D'..='Z').rev() {
        if letters.contains(&c) {
            continue;
        }
        if crate::winfsp_probe::is_letter_free(c) {
            letters.push(c);
        }
    }
    letters.sort_unstable();

    let mut selected = 0i32;
    let mut table: Vec<Option<char>> = vec![None];
    if let Some(item) = make_letter_item("自动分配") {
        let _ = items.Append(&item);
    }
    for (i, c) in letters.iter().enumerate() {
        if let Some(item) = make_letter_item(&format!("{c}:")) {
            let _ = items.Append(&item);
            table.push(Some(*c));
            if Some(*c) == p.drive_letter.map(|x| x.to_ascii_uppercase()) {
                selected = (i + 1) as i32;
            }
        }
    }
    *LETTERS.lock().unwrap_or_else(|p| p.into_inner()) = table;
    let _ = ui.letter_box.SetSelectedIndex(selected);
    update_letter_hint(ui);
}

/// 盘符提示：告诉用户当前选择是否可用。
fn update_letter_hint(ui: &Ui) {
    let idx = ui.letter_box.SelectedIndex().unwrap_or(-1);
    let text = if idx <= 0 {
        "自动分配：挂载时从 Z: 往前找第一个空闲盘符。".to_string()
    } else {
        let taken = {
            let st = state::state();
            let cur = st.selected.clone();
            let letter = letter_at(ui, idx);
            match letter {
                Some(c) => st.cfg.drive_letter_taken(c, cur.as_deref()),
                None => false,
            }
        };
        if taken {
            "⚠ 该盘符已被本程序的另一个挂载点使用。".to_string()
        } else {
            "挂载时若该盘符被占用，会提示错误而不会自动换盘符。".to_string()
        }
    };
    let _ = ui.letter_hint.SetText(&HSTRING::from(text));
}

/// 造一个只显示文字的下拉项。
///
/// 内容用 `TextBlock` 而不是字符串：`SetContent` 要的是 `IInspectable`，
/// 而 `HSTRING` 在这个投影里没有到 `IInspectable` 的转换。
/// 显示效果完全一样。
fn make_letter_item(text: &str) -> Option<ComboBoxItem> {
    let item = ComboBoxItem::new().ok()?;
    let tb = TextBlock::new().ok()?;
    let _ = tb.SetText(&HSTRING::from(text));
    let _ = item.SetContent(&tb);
    Some(item)
}

/// 下拉框第 `idx` 项对应的盘符（第 0 项是「自动」）。
///
/// 不从 `ComboBoxItem.Content` 反解——那需要把装箱的字符串从 `IInspectable`
/// 拆回 `HSTRING`，容易出错。下拉框是我们自己重建的，
/// 所以直接维护一份「下标 → 盘符」的平行表更可靠。
static LETTERS: Mutex<Vec<Option<char>>> = Mutex::new(Vec::new());

fn letter_at(_ui: &Ui, idx: i32) -> Option<char> {
    if idx <= 0 {
        return None;
    }
    let g = LETTERS.lock().unwrap_or_else(|p| p.into_inner());
    g.get(idx as usize).copied().flatten()
}

// ---------------------------------------------------------------------------
// 表单 ↔ 工作副本
// ---------------------------------------------------------------------------

/// 把表单内容写回当前选中的 profile（内存）。
pub fn pull_form(ui: &Ui) {
    let name = ui.name_box.Text().unwrap_or_default().to_string();
    let url = ui.url_box.Text().unwrap_or_default().to_string();
    let user = ui.user_box.Text().unwrap_or_default().to_string();
    let auth = index_to_auth(ui.auth_box.SelectedIndex().unwrap_or(0));
    let read_only = ui.read_only_box.IsOn().unwrap_or(true);
    let auto_mount = ui.auto_mount_box.IsOn().unwrap_or(false);
    let letter = letter_at(ui, ui.letter_box.SelectedIndex().unwrap_or(0));

    let mut st = state::state();
    let Some(id) = st.selected.clone() else {
        return;
    };
    if let Some(p) = st.selected_profile_mut() {
        p.name = name;
        p.url = url;
        p.username = user;
        p.auth = auth;
        p.read_only = read_only;
        p.auto_mount = auto_mount;
        p.drive_letter = letter;
    }

    // 密码：只有用户真的输入了内容才覆盖。
    // 密码框回填时是空的，空串在「已保存密码」的情况下意味着「不改」。
    let typed = ui.pass_box.Password().unwrap_or_default().to_string();
    if !typed.is_empty() {
        st.set_password_plain(&id, &typed);
    }

    st.dirty = true;
}

/// 更新按钮可用性与状态文字。
pub fn update_buttons(ui: &Ui) {
    let (id, dirty, name) = {
        let st = state::state();
        (
            st.selected.clone(),
            st.dirty,
            st.selected_profile().map(|p| p.name.clone()),
        )
    };

    let busy = BUSY.load(Ordering::Relaxed);
    let mounted = id
        .as_deref()
        .map(|i| MountManager::global().is_mounted(i))
        .unwrap_or(false);

    let _ = ui.mount_busy.SetIsActive(busy);
    let _ = ui.mount_button.SetIsEnabled(!busy && id.is_some() && !mounted);
    let _ = ui
        .unmount_button
        .SetIsEnabled(!busy && id.is_some() && mounted);
    let _ = ui.test_button.SetIsEnabled(!busy && id.is_some());
    let _ = ui.save_button.SetIsEnabled(!busy && id.is_some());
    let _ = ui.remove_profile_button.SetIsEnabled(!busy && id.is_some());

    let text = match (&id, mounted) {
        (None, _) => "请先新增一个挂载点。".to_string(),
        (Some(i), true) => {
            let snap = MountManager::global().snapshot(i);
            match snap {
                Some(s) => format!(
                    "已挂载到 {}:，已运行 {}。缓存占用 {}。",
                    s.letter,
                    fmt::duration(s.uptime_secs),
                    fmt::bytes(s.cache_used)
                ),
                None => "已挂载。".to_string(),
            }
        }
        (Some(_), false) => {
            if dirty {
                "未挂载。配置有未保存的改动。".to_string()
            } else {
                "未挂载。".to_string()
            }
        }
    };
    let _ = ui.mount_state_text.SetText(&HSTRING::from(text));

    // 标题栏与状态栏
    let count = MountManager::global().mounted_count();
    let _ = ui.title_state.SetText(&HSTRING::from(if count == 0 {
        "未挂载"
    } else {
        "已挂载 {count} 个"
    }
    .replace("{count}", &count.to_string())));
    let _ = ui.status_right.SetText(&HSTRING::from(format!(
        "{}{}",
        if dirty { "● 有未保存的改动　" } else { "" },
        name.unwrap_or_default()
    )));
}

// ---------------------------------------------------------------------------
// 动作
// ---------------------------------------------------------------------------

/// 保存配置到磁盘。
pub fn save_config(ui: &Ui) {
    pull_form(ui);
    let result = state::state().save();
    match result {
        Ok(()) => {
            show_msg(
                &ui.mount_msg_bar,
                InfoBarSeverity::Informational,
                "已保存",
                "配置已写入磁盘。",
            );
        }
        Err(e) => {
            show_msg(
                &ui.mount_msg_bar,
                InfoBarSeverity::Error,
                "保存失败",
                &format!("{e:#}"),
            );
        }
    }
    update_buttons(ui);
}

fn set_busy(on: bool) {
    BUSY.store(on, Ordering::Relaxed);
}

/// 取当前选中的 profile 快照 + 明文密码（供后台线程使用）。
fn snapshot_selected() -> Option<(Profile, String)> {
    let st = state::state();
    let p = st.selected_profile()?.clone();
    let pwd = st.password_of(&p.id);
    Some((p, pwd))
}

/// 测试连接。
pub fn test_connection(ui: &Arc<Ui>) {
    pull_form(ui);
    let Some((profile, password)) = snapshot_selected() else {
        return;
    };
    hide_msg(&ui.mount_msg_bar);
    set_busy(true);
    update_buttons(ui);

    let u = ui.clone_handle();
    std::thread::spawn(move || {
        let result = mount::test_connection(&profile, &password);
        run_on_ui(move || {
            set_busy(false);
            match result {
                Ok(info) => show_msg(
                    &u.mount_msg_bar,
                    InfoBarSeverity::Success,
                    "连接成功",
                    &info,
                ),
                Err(e) => show_msg(
                    &u.mount_msg_bar,
                    InfoBarSeverity::Error,
                    "连接失败",
                    &e.message(),
                ),
            }
            update_buttons(&u);
        });
    });
}

/// 挂载当前选中的 profile。
pub fn mount_selected(ui: &Arc<Ui>) {
    pull_form(ui);
    let Some((profile, password)) = snapshot_selected() else {
        return;
    };
    hide_msg(&ui.mount_msg_bar);
    set_busy(true);
    update_buttons(ui);

    let u = ui.clone_handle();
    std::thread::spawn(move || {
        let result = MountManager::global().mount(&profile, &password);
        run_on_ui(move || {
            set_busy(false);
            match result {
                Ok(letter) => {
                    show_msg(
                        &u.mount_msg_bar,
                        InfoBarSeverity::Success,
                        "挂载成功",
                        &format!("已挂载到 {letter}:。"),
                    );
                    crate::ui::notify_tray("挂载成功", &format!("{} → {letter}:", profile.name));
                }
                Err(e) => {
                    let mut msg = e.message();
                    if e.is_driver_missing() {
                        msg.push_str(" 请到「设置」页面查看驱动状态与下载引导。");
                    }
                    show_msg(&u.mount_msg_bar, InfoBarSeverity::Error, "挂载失败", &msg);
                    crate::ui::notify_tray("挂载失败", &e.message());
                }
            }
            refresh_list(&u);
            update_buttons(&u);
            crate::ui::statuspage::refresh(&u);
        });
    });
}

/// 卸载当前选中的 profile。
pub fn unmount_selected(ui: &Arc<Ui>) {
    let Some(id) = state::state().selected.clone() else {
        return;
    };
    hide_msg(&ui.mount_msg_bar);
    set_busy(true);
    update_buttons(ui);

    let u = ui.clone_handle();
    std::thread::spawn(move || {
        let ok = MountManager::global().unmount(&id);
        run_on_ui(move || {
            set_busy(false);
            if ok {
                show_msg(
                    &u.mount_msg_bar,
                    InfoBarSeverity::Informational,
                    "已卸载",
                    "盘符已移除，缓存索引已落盘。",
                );
            }
            refresh_list(&u);
            update_buttons(&u);
            crate::ui::statuspage::refresh(&u);
        });
    });
}

/// 托盘菜单触发的挂载/卸载切换（后台线程里直接跑）。
pub fn toggle_mount_blocking(id: &str) {
    let mgr = MountManager::global();
    if mgr.is_mounted(id) {
        mgr.unmount(id);
        run_on_ui(|| {
            if let Some(ui) = crate::ui::current_ui() {
                refresh_list(&ui);
                update_buttons(&ui);
                crate::ui::statuspage::refresh(&ui);
            }
        });
        return;
    }

    let (profile, password) = {
        let st = state::state();
        match st.cfg.profile(id).cloned() {
            Some(p) => (p, st.password_of(id)),
            None => return,
        }
    };

    let result = mgr.mount(&profile, &password);
    match &result {
        Ok(letter) => {
            crate::ui::notify_tray("挂载成功", &format!("{} → {letter}:", profile.name));
        }
        Err(e) => {
            crate::ui::notify_tray("挂载失败", &e.message());
        }
    }
    run_on_ui(move || {
        if let Some(ui) = crate::ui::current_ui() {
            refresh_list(&ui);
            update_buttons(&ui);
            crate::ui::statuspage::refresh(&ui);
        }
    });
}

/// 开机自动挂载所有勾选了「自动挂载」的 profile。
pub fn auto_mount_all() {
    let profiles: Vec<Profile> = {
        let st = state::state();
        st.cfg
            .profiles
            .iter()
            .filter(|p| p.auto_mount)
            .cloned()
            .collect()
    };
    if profiles.is_empty() {
        return;
    }
    tracing::info!("开机自动挂载 {} 个配置", profiles.len());
    for p in profiles {
        std::thread::spawn(move || {
            let pwd = state::state().password_of(&p.id);
            let result = MountManager::global().mount(&p, &pwd);
            match &result {
                Ok(letter) => {
                    tracing::info!("自动挂载成功：{} → {letter}:", p.name);
                    crate::ui::notify_tray("已自动挂载", &format!("{} → {letter}:", p.name));
                }
                Err(e) => {
                    tracing::warn!("自动挂载失败：{}：{}", p.name, e.message());
                    crate::ui::notify_tray("自动挂载失败", &format!("{}：{}", p.name, e.message()));
                }
            }
            run_on_ui(|| {
                if let Some(ui) = crate::ui::current_ui() {
                    refresh_list(&ui);
                    update_buttons(&ui);
                    crate::ui::statuspage::refresh(&ui);
                }
            });
        });
    }
}

/// 删除当前选中的 profile。
fn remove_selected(ui: &Ui) {
    let (id, name) = {
        let st = state::state();
        match st.selected_profile() {
            Some(p) => (p.id.clone(), p.name.clone()),
            None => return,
        }
    };

    // 已挂载的先卸载，否则盘符会残留
    if MountManager::global().is_mounted(&id) {
        MountManager::global().unmount(&id);
    }
    state::state().remove_profile(&id);
    show_msg(
        &ui.mount_msg_bar,
        InfoBarSeverity::Informational,
        "已删除",
        &format!("挂载点「{name}」已从配置中移除。缓存目录不会自动删除。"),
    );
    refresh_list(ui);
    load_selected(ui);
}

/// 给 `Arc<Ui>` 加一个便捷克隆（各页面模块到处要用）。
trait CloneHandle {
    fn clone_handle(&self) -> Arc<Ui>;
}

impl CloneHandle for Ui {
    fn clone_handle(&self) -> Arc<Ui> {
        crate::ui::current_ui().expect("界面句柄尚未登记")
    }
}

//! 「缓存与传输」页面。
//!
//! 与「挂载点」页面共用同一套「改了先写内存、保存才落盘」的策略，
//! 并且共用 [`LOADING`] 守卫（两个页面的回填互不干扰，因为它们不同时可见，
//! 但字段变更事件仍然会触发，必须挡掉）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use naui_winui3::Microsoft::UI::Xaml::Controls::Primitives::RangeBaseValueChangedEventHandler;
use naui_winui3::Microsoft::UI::Xaml::Controls::{
    InfoBarSeverity, SelectionChangedEventHandler, TextChangedEventHandler,
};
use naui_winui3::Microsoft::UI::Xaml::RoutedEventHandler;
use windows::core::HSTRING;

use crate::config::Profile;
use crate::ui::ctl::Ui;
use crate::ui::mountpage::show_msg;
use crate::ui::{fmt, state};

static LOADING: AtomicBool = AtomicBool::new(false);

/// 块大小下拉框的选项（字节）。
const BLOCK_SIZES: [u64; 5] = [
    4 * 1024 * 1024,
    8 * 1024 * 1024,
    16 * 1024 * 1024,
    32 * 1024 * 1024,
    64 * 1024 * 1024,
];

fn block_index(bytes: u32) -> i32 {
    BLOCK_SIZES
        .iter()
        .position(|b| *b == bytes as u64)
        .unwrap_or(2) as i32
}

fn block_bytes(idx: i32) -> u32 {
    BLOCK_SIZES
        .get(idx.max(0) as usize)
        .copied()
        .unwrap_or(16 * 1024 * 1024) as u32
}

pub fn wire(ui: &Arc<Ui>) {
    // 事件签名各不相同（TextChanged / SelectionChanged / Toggled / ValueChanged），
    // 用宏统一「变更 → 写回内存」这层逻辑，避免手写四遍。
    macro_rules! on_change {
        ($field:expr, $method:ident, $ctor:ident) => {{
            let u = ui.clone();
            let _ = $field.$method(&$ctor::new(move |_, _| {
                if !LOADING.load(Ordering::Relaxed) {
                    pull(&u);
                }
                Ok(())
            }));
        }};
    }

    on_change!(ui.cache_dir_box, TextChanged, TextChangedEventHandler);
    on_change!(ui.cache_size_box, TextChanged, TextChangedEventHandler);
    on_change!(ui.block_size_box, SelectionChanged, SelectionChangedEventHandler);
    on_change!(
        ui.read_ahead_slider,
        ValueChanged,
        RangeBaseValueChangedEventHandler
    );
    on_change!(ui.next_episode_box, Toggled, RoutedEventHandler);
    on_change!(
        ui.threshold_slider,
        ValueChanged,
        RangeBaseValueChangedEventHandler
    );
    on_change!(ui.prefetch_max_box, TextChanged, TextChangedEventHandler);
    on_change!(ui.down_limit_box, TextChanged, TextChangedEventHandler);
    on_change!(ui.up_limit_box, TextChanged, TextChangedEventHandler);
    on_change!(
        ui.concurrency_slider,
        ValueChanged,
        RangeBaseValueChangedEventHandler
    );
    on_change!(ui.write_cache_box, Toggled, RoutedEventHandler);

    {
        let u = ui.clone();
        let _ = ui
            .cache_save_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                pull(&u);
                let r = state::state().save();
                match r {
                    Ok(()) => show_msg(
                        &u.cache_msg_bar,
                        InfoBarSeverity::Informational,
                        "已保存",
                        "缓存与传输设置已写入磁盘，重新挂载后生效。",
                    ),
                    Err(e) => show_msg(
                        &u.cache_msg_bar,
                        InfoBarSeverity::Error,
                        "保存失败",
                        &format!("{e:#}"),
                    ),
                }
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .cache_reset_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                reset_defaults(&u);
                Ok(())
            }));
    }
    {
        let u = ui.clone();
        let _ = ui
            .browse_cache_button
            .Click(&RoutedEventHandler::new(move |_, _| {
                let current = u.cache_dir_box.Text().unwrap_or_default().to_string();
                if let Some(dir) = crate::ui::folderpicker::pick_folder(&current) {
                    let _ = u.cache_dir_box.SetText(&HSTRING::from(
                        dir.to_string_lossy().to_string(),
                    ));
                }
                Ok(())
            }));
    }
}

/// 从当前选中的 profile 回填。
pub fn load(ui: &Ui) {
    LOADING.store(true, Ordering::Relaxed);

    let profile: Option<Profile> = state::state().selected_profile().cloned();
    match profile {
        None => {
            let _ = ui.cache_dir_box.SetText(&HSTRING::from(""));
            let _ = ui.cache_size_box.SetText(&HSTRING::from(""));
            let _ = ui.prefetch_max_box.SetText(&HSTRING::from(""));
            let _ = ui.down_limit_box.SetText(&HSTRING::from(""));
            let _ = ui.up_limit_box.SetText(&HSTRING::from(""));
            let _ = ui.cache_dir_hint.SetText(&HSTRING::from(""));
            let _ = ui.cache_size_hint.SetText(&HSTRING::from(""));
        }
        Some(p) => {
            let _ = ui.cache_dir_box.SetText(&HSTRING::from(p.cache.dir.as_str()));
            let _ = ui
                .cache_size_box
                .SetText(&HSTRING::from(fmt::bytes(p.cache.max_bytes)));
            let _ = ui
                .prefetch_max_box
                .SetText(&HSTRING::from(fmt::bytes(p.cache.prefetch_max_file_bytes)));
            let _ = ui
                .down_limit_box
                .SetText(&HSTRING::from(p.limits.download_kbps.to_string()));
            let _ = ui
                .up_limit_box
                .SetText(&HSTRING::from(p.limits.upload_kbps.to_string()));
            let _ = ui
                .block_size_box
                .SetSelectedIndex(block_index(p.cache.block_size));
            let _ = ui
                .read_ahead_slider
                .SetValue2(p.cache.read_ahead_blocks as f64);
            let _ = ui
                .next_episode_box
                .SetIsOn(p.cache.prefetch_next_episode);
            let _ = ui
                .threshold_slider
                .SetValue2(p.cache.prefetch_threshold * 100.0);
            let _ = ui
                .concurrency_slider
                .SetValue2(p.limits.max_concurrent as f64);
            let _ = ui.risk_guard_box.SetIsOn(p.limits.risk_guard);
            let _ = ui
                .prefetch_concurrency_slider
                .SetValue2(p.limits.prefetch_concurrency.max(1) as f64);
            let _ = ui
                .min_request_gap_box
                .SetText(&HSTRING::from(p.limits.min_request_gap_ms.to_string()));
            let _ = ui.write_cache_box.SetIsOn(p.cache.write_cache);

            let default_dir = crate::paths::default_cache_dir(&p.id);
            let hint = if p.cache.dir.trim().is_empty() {
                format!("当前使用默认目录：{}", default_dir.display())
            } else {
                format!("当前目录占用：{}", fmt::bytes(crate::mount::dir_size(
                    std::path::Path::new(p.cache.dir.trim())
                )))
            };
            let _ = ui.cache_dir_hint.SetText(&HSTRING::from(hint));
        }
    }

    LOADING.store(false, Ordering::Relaxed);
    update_labels(ui);
}

/// 读表单写回 profile（内存）。
pub fn pull(ui: &Ui) {
    let dir = ui.cache_dir_box.Text().unwrap_or_default().to_string();
    let size_text = ui.cache_size_box.Text().unwrap_or_default().to_string();
    let prefetch_text = ui.prefetch_max_box.Text().unwrap_or_default().to_string();
    let down = ui.down_limit_box.Text().unwrap_or_default().to_string();
    let up = ui.up_limit_box.Text().unwrap_or_default().to_string();
    let block = block_bytes(ui.block_size_box.SelectedIndex().unwrap_or(2));
    let read_ahead = ui.read_ahead_slider.Value().unwrap_or(2.0).round() as u32;
    let next_ep = ui.next_episode_box.IsOn().unwrap_or(true);
    let threshold = ui.threshold_slider.Value().unwrap_or(45.0) / 100.0;
    let concurrency = ui.concurrency_slider.Value().unwrap_or(6.0).round() as u32;
    let write_cache = ui.write_cache_box.IsOn().unwrap_or(true);

    // 解析失败就保留原值，不把 0 写进去把缓存清空。
    let parsed_size = fmt::parse_size(&size_text);
    let parsed_prefetch = fmt::parse_size(&prefetch_text);
    let parsed_down = down.trim().parse::<u64>().ok();
    let parsed_up = up.trim().parse::<u64>().ok();

    let mut st = state::state();
    let Some(p) = st.selected_profile_mut() else {
        return;
    };
    p.cache.dir = dir;
    if let Some(v) = parsed_size {
        p.cache.max_bytes = v;
    }
    if let Some(v) = parsed_prefetch {
        p.cache.prefetch_max_file_bytes = v;
    }
    if let Some(v) = parsed_down {
        p.limits.download_kbps = v;
    }
    if let Some(v) = parsed_up {
        p.limits.upload_kbps = v;
    }
    p.cache.block_size = block;
    p.cache.read_ahead_blocks = read_ahead;
    p.cache.prefetch_next_episode = next_ep;
    p.cache.prefetch_threshold = threshold.clamp(0.0, 1.0);
    p.limits.max_concurrent = concurrency.max(1);
    p.limits.risk_guard = ui.risk_guard_box.IsOn().unwrap_or(true);
    p.limits.prefetch_concurrency = ui
        .prefetch_concurrency_slider
        .Value()
        .unwrap_or(1.0)
        .round()
        .clamp(1.0, 4.0) as u32;
    if let Some(gap) = ui
        .min_request_gap_box
        .Text()
        .unwrap_or_default()
        .to_string()
        .trim()
        .parse::<u64>()
        .ok()
    {
        p.limits.min_request_gap_ms = gap.min(5000);
    }
    p.cache.write_cache = write_cache;
    st.dirty = true;

    drop(st);
    update_labels(ui);
}

/// 更新带数值的标签（滑块当前值、解析结果提示）。
fn update_labels(ui: &Ui) {
    let ra = ui.read_ahead_slider.Value().unwrap_or(0.0).round();
    let _ = ui.read_ahead_label.SetText(&HSTRING::from(format!(
        "顺序预取块数：{ra:.0}"
    )));

    let th = ui.threshold_slider.Value().unwrap_or(45.0);
    let _ = ui
        .threshold_label
        .SetText(&HSTRING::from(format!("触发进度：{th:.0}%")));

    let cc = ui.concurrency_slider.Value().unwrap_or(6.0).round();
    let _ = ui
        .concurrency_label
        .SetText(&HSTRING::from(format!("最大并发：{cc:.0}")));

    let pc = ui
        .prefetch_concurrency_slider
        .Value()
        .unwrap_or(1.0)
        .round();
    let _ = ui
        .prefetch_concurrency_label
        .SetText(&HSTRING::from(format!("后台预取并发：{pc:.0}")));

    // 缓存大小解析提示
    let size_text = ui.cache_size_box.Text().unwrap_or_default().to_string();
    let hint = match fmt::parse_size(&size_text) {
        Some(v) => {
            if v < 64 * 1024 * 1024 {
                format!("{} —— 小于 64 MiB，挂载时会报错", fmt::bytes(v))
            } else {
                format!("= {}", fmt::bytes(v))
            }
        }
        None => {
            if size_text.trim().is_empty() {
                "留空表示沿用当前值".to_string()
            } else {
                "无法识别，可填 8G、512M、1024K 或纯字节数".to_string()
            }
        }
    };
    let _ = ui.cache_size_hint.SetText(&HSTRING::from(hint));
}

/// 恢复默认值（只改内存，不落盘）。
fn reset_defaults(ui: &Ui) {
    let defaults = crate::config::CacheConfig::default();
    let limits = crate::config::LimitsConfig::default();

    let mut st = state::state();
    let Some(p) = st.selected_profile_mut() else {
        return;
    };
    let keep_dir = p.cache.dir.clone();
    p.cache = defaults;
    p.cache.dir = keep_dir; // 目录是用户显式选的，不该被「恢复默认」清掉
    p.limits = limits;
    st.dirty = true;
    drop(st);

    load(ui);
    show_msg(
        &ui.cache_msg_bar,
        InfoBarSeverity::Informational,
        "已恢复默认",
        "缓存目录保持不变。点「保存配置」后落盘。",
    );
}

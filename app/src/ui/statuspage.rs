//! 「运行状态」页面。
//!
//! ## 为什么不用数据绑定
//!
//! 每秒刷新一次，如果每次都把卡片整张重建，鼠标悬停状态会丢、按钮会闪，
//! 而且每秒创建一批 XAML 对象也很浪费。
//! 所以这里维护「profile id → 卡片句柄」的表：卡片只在挂载状态变化时创建，
//! 平时只改文字。
//!
//! ## 缓存占用条的分母
//!
//! 挂载后才知道配置里的 `max_bytes`，所以卡片上直接读 profile 的当前值。
//! 用户在「缓存与传输」里改了上限但没重新挂载时，条会按新上限画——
//! 这比显示一个和实际不符的旧值更诚实。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use naui_winui3::Microsoft::UI::Xaml::Controls::{Button, ProgressBar, TextBlock};
use naui_winui3::Microsoft::UI::Xaml::RoutedEventHandler;
use naui_winui3::Microsoft::UI::Xaml::Markup::XamlReader;
use naui_winui3::Microsoft::UI::Xaml::{FrameworkElement, Visibility};
use windows::core::{Interface, HSTRING};

use crate::mount::MountManager;
use crate::ui::ctl::{find_in, Ui};
use crate::ui::{fmt, run_on_ui, state, xaml};

/// 一张卡片的句柄。
struct Card {
    root: FrameworkElement,
    title: TextBlock,
    sub: TextBlock,
    cache_bar: ProgressBar,
    cache: TextBlock,
    hit: TextBlock,
    uptime: TextBlock,
    pending: TextBlock,
    net: TextBlock,
    local: TextBlock,
    prefetch: TextBlock,
    errors: TextBlock,
}

static CARDS: Mutex<Option<HashMap<String, Card>>> = Mutex::new(None);

fn cards() -> std::sync::MutexGuard<'static, Option<HashMap<String, Card>>> {
    let mut g = CARDS.lock().unwrap_or_else(|p| p.into_inner());
    if g.is_none() {
        *g = Some(HashMap::new());
    }
    g
}

pub fn wire(_ui: &Arc<Ui>) {
    // 状态页没有需要一次性接线的控件：卡片的按钮在创建卡片时接线。
}

/// 刷新卡片与驱动状态。
pub fn refresh(ui: &Ui) {
    let driver = crate::winfsp_probe::detect();
    let _ = ui.driver_text.SetText(&HSTRING::from(driver.summary()));

    let snaps = MountManager::global().snapshots();
    let empty = snaps.is_empty();
    let _ = ui.status_empty.SetVisibility(if empty {
        Visibility::Visible
    } else {
        Visibility::Collapsed
    });

    let limits: HashMap<String, u64> = {
        let st = state::state();
        st.cfg
            .profiles
            .iter()
            .map(|p| (p.id.clone(), p.cache.max_bytes))
            .collect()
    };

    let Ok(children) = ui.status_list.Children() else {
        return;
    };

    let mut guard = cards();
    let map = guard.as_mut().unwrap();

    // 卸掉的卡片要移除
    let alive: Vec<String> = snaps.iter().map(|s| s.profile_id.clone()).collect();
    let gone: Vec<String> = map
        .keys()
        .filter(|id| !alive.contains(id))
        .cloned()
        .collect();
    for id in gone {
        if let Some(card) = map.remove(&id) {
            remove_child(&children, &card.root);
        }
    }

    for s in &snaps {
        let max_bytes = limits.get(&s.profile_id).copied().unwrap_or(0);
        if !map.contains_key(&s.profile_id) {
            if let Some(card) = create_card(ui, &s.profile_id) {
                let _ = children.Append(&card.root);
                map.insert(s.profile_id.clone(), card);
            }
        }
        if let Some(card) = map.get(&s.profile_id) {
            fill(card, s, max_bytes);
        }
    }
}

/// 从 `UIElementCollection` 里移除一个元素。
fn remove_child(
    children: &naui_winui3::Microsoft::UI::Xaml::Controls::UIElementCollection,
    el: &FrameworkElement,
) {
    let n = children.Size().unwrap_or(0);
    for i in 0..n {
        if let Ok(item) = children.GetAt(i) {
            let item_fe: Result<FrameworkElement, _> = item.cast();
            if let Ok(item_fe) = item_fe {
                if std::ptr::eq(
                    windows::core::Interface::as_raw(&item_fe),
                    windows::core::Interface::as_raw(el),
                ) {
                    let _ = children.RemoveAt(i);
                    return;
                }
            }
        }
    }
}

fn create_card(_ui: &Ui, profile_id: &str) -> Option<Card> {
    let obj = XamlReader::Load(&HSTRING::from(xaml::STATUS_CARD)).ok()?;
    let root: FrameworkElement = obj.cast().ok()?;

    let card = Card {
        title: find_in(&root, "CardTitle")?,
        sub: find_in(&root, "CardSub")?,
        cache_bar: find_in(&root, "CardCacheBar")?,
        cache: find_in(&root, "CardCache")?,
        hit: find_in(&root, "CardHit")?,
        uptime: find_in(&root, "CardUptime")?,
        pending: find_in(&root, "CardPending")?,
        net: find_in(&root, "CardNet")?,
        local: find_in(&root, "CardLocal")?,
        prefetch: find_in(&root, "CardPrefetch")?,
        errors: find_in(&root, "CardErrors")?,
        root: root.clone(),
    };

    // ---- 按钮 ----
    if let Some(b) = find_in::<Button>(&root, "CardOpenButton") {
        let id = profile_id.to_string();
        let _ = b.Click(&RoutedEventHandler::new(move |_, _| {
            if let Some(s) = MountManager::global().snapshot(&id) {
                open_drive(s.letter);
            }
            Ok(())
        }));
    }
    if let Some(b) = find_in::<Button>(&root, "CardClearButton") {
        let id = profile_id.to_string();
        let _ = b.Click(&RoutedEventHandler::new(move |_, _| {
            MountManager::global().clear_cache(&id);
            run_on_ui(|| {
                if let Some(ui) = crate::ui::current_ui() {
                    refresh(&ui);
                }
            });
            Ok(())
        }));
    }
    if let Some(b) = find_in::<Button>(&root, "CardUnmountButton") {
        let id = profile_id.to_string();
        let _ = b.Click(&RoutedEventHandler::new(move |_, _| {
            let id = id.clone();
            std::thread::spawn(move || {
                MountManager::global().unmount(&id);
                run_on_ui(|| {
                    if let Some(ui) = crate::ui::current_ui() {
                        refresh(&ui);
                        crate::ui::mountpage::refresh_list(&ui);
                        crate::ui::mountpage::update_buttons(&ui);
                    }
                });
            });
            Ok(())
        }));
    }

    Some(card)
}

fn fill(card: &Card, s: &crate::mount::MountSnapshot, max_bytes: u64) {
    let _ = card
        .title
        .SetText(&HSTRING::from(format!("{}:　{}", s.letter, s.name)));
    let _ = card.sub.SetText(&HSTRING::from(format!(
        "{}{}",
        s.url,
        if s.read_only { "　·　只读" } else { "" }
    )));

    let ratio = if max_bytes == 0 {
        0.0
    } else {
        (s.cache_used as f64 / max_bytes as f64).clamp(0.0, 1.0)
    };
    let _ = card.cache_bar.SetValue2(ratio * 100.0);

    let _ = card.cache.SetText(&HSTRING::from(if max_bytes == 0 {
        fmt::bytes(s.cache_used)
    } else {
        format!(
            "{} / {}（{} 块）",
            fmt::bytes(s.cache_used),
            fmt::bytes(max_bytes),
            s.cache_blocks
        )
    }));
    let _ = card
        .hit
        .SetText(&HSTRING::from(fmt::percent(s.stats.hit_rate())));
    let _ = card
        .uptime
        .SetText(&HSTRING::from(fmt::duration(s.uptime_secs)));
    let _ = card
        .pending
        .SetText(&HSTRING::from(format!("{} 个任务", s.pending_jobs)));
    let _ = card
        .net
        .SetText(&HSTRING::from(fmt::bytes(s.stats.bytes_from_net)));
    let _ = card
        .local
        .SetText(&HSTRING::from(fmt::bytes(s.stats.bytes_from_cache)));
    let _ = card.prefetch.SetText(&HSTRING::from(format!(
        "{} / {}",
        s.stats.prefetched_blocks, s.stats.prefetched_episodes
    )));
    let _ = card.errors.SetText(&HSTRING::from(format!(
        "{} / {}",
        s.stats.throttled, s.stats.errors
    )));
}

/// 打开资源管理器到某个盘符。
fn open_drive(letter: char) {
    let path = format!("{letter}:\\");
    // SAFETY: 只是启动一个进程，参数是固定盘符路径
    let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
}

/// 更新底部状态栏（每分钟级的汇总信息，不重建卡片）。
pub fn update_bar(ui: &Ui) {
    let snaps = MountManager::global().snapshots();
    if snaps.is_empty() {
        let _ = ui
            .status_text
            .SetText(&HSTRING::from("没有已挂载的盘符"));
        return;
    }
    let mut parts = Vec::new();
    for s in &snaps {
        parts.push(format!(
            "{}: {} 缓存 {} 命中 {}",
            s.letter,
            s.name,
            fmt::bytes(s.cache_used),
            fmt::percent(s.stats.hit_rate())
        ));
    }
    let _ = ui
        .status_text
        .SetText(&HSTRING::from(parts.join("　|　")));
}

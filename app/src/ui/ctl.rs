//! 命名元素注册表。
//!
//! `XamlReader::Load` 出来的界面是一棵匿名对象树，要从 Rust 侧操作，
//! 只能靠 `x:Name` + `FindName`。这里把所有需要的元素一次性取出来存进
//! [`Ui`]，之后各页面模块直接用字段访问，省掉到处 `FindName` + `cast`。
//!
//! ## 为什么用 `Option` 而不是直接存
//!
//! XAML 里少写一个 `x:Name`、或者名字拼错，`FindName` 就会失败。
//! 用 `Option` 存，界面能照常启动，只是那一块功能不可用，
//! 并在日志里留一条警告——比启动即崩好得多。
//! 但**静态已知**的元素（骨架、导航、按钮）一律用必填字段：
//! 它们缺了说明 XAML 本身有问题，应该在开发期就暴露出来。

use naui_winui3::Microsoft::UI::Xaml::Controls::{
    Button, ComboBox, Grid, InfoBar, NavigationView, PasswordBox, ProgressRing,
    ScrollViewer, Slider, StackPanel, TextBlock, TextBox, ToggleSwitch,
};
use naui_winui3::Microsoft::UI::Xaml::{FrameworkElement, UIElement};
use windows::core::{Interface, HSTRING};

/// 必填元素：缺失即返回错误。
fn need<T: Interface>(root: &FrameworkElement, name: &str) -> windows::core::Result<T> {
    let obj = root.FindName(&HSTRING::from(name))?;
    obj.cast::<T>()
}

/// 可选元素：缺失返回 `None` 并记一条警告。
fn opt<T: Interface>(root: &FrameworkElement, name: &str) -> Option<T> {
    match root.FindName(&HSTRING::from(name)) {
        Ok(obj) => match obj.cast::<T>() {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("元素 {name} 类型转换失败：{e}");
                None
            }
        },
        Err(e) => {
            tracing::warn!("元素 {name} 未找到：{e}");
            None
        }
    }
}

/// 全部命名元素。
pub struct Ui {
    pub root: FrameworkElement,
    pub nav: NavigationView,

    // ---- 标题与状态栏 ----
    pub title_state: TextBlock,
    pub status_text: TextBlock,
    pub status_right: TextBlock,

    // ---- 页面容器 ----
    pub pages: Grid,
    pub page_mount: Grid,
    pub page_cache: ScrollViewer,
    pub page_status: Grid,
    pub page_logs: Grid,
    pub page_settings: ScrollViewer,

    // ---- 挂载点页 ----
    pub mount_scroll: ScrollViewer,
    pub profile_list: StackPanel,
    pub add_profile_button: Button,
    pub remove_profile_button: Button,
    pub mount_msg_bar: InfoBar,
    pub name_box: TextBox,
    pub url_box: TextBox,
    pub auth_box: ComboBox,
    pub user_box: TextBox,
    pub pass_box: PasswordBox,
    pub pass_hint: TextBlock,
    pub letter_box: ComboBox,
    pub letter_hint: TextBlock,
    pub read_only_box: ToggleSwitch,
    pub auto_mount_box: ToggleSwitch,
    pub test_button: Button,
    pub save_button: Button,
    pub mount_button: Button,
    pub unmount_button: Button,
    pub mount_busy: ProgressRing,
    pub mount_state_text: TextBlock,

    // ---- 缓存与传输页 ----
    pub cache_msg_bar: InfoBar,
    pub cache_dir_box: TextBox,
    pub browse_cache_button: Button,
    pub cache_dir_hint: TextBlock,
    pub cache_size_box: TextBox,
    pub cache_size_hint: TextBlock,
    pub block_size_box: ComboBox,
    pub read_ahead_label: TextBlock,
    pub read_ahead_slider: Slider,
    pub next_episode_box: ToggleSwitch,
    pub threshold_label: TextBlock,
    pub threshold_slider: Slider,
    pub prefetch_max_box: TextBox,
    pub down_limit_box: TextBox,
    pub up_limit_box: TextBox,
    pub concurrency_label: TextBlock,
    pub concurrency_slider: Slider,
    pub risk_guard_box: ToggleSwitch,
    pub prefetch_concurrency_label: TextBlock,
    pub prefetch_concurrency_slider: Slider,
    pub min_request_gap_box: TextBox,
    pub write_cache_box: ToggleSwitch,
    pub cache_save_button: Button,
    pub cache_reset_button: Button,

    // ---- 运行状态页 ----
    pub status_driver_text: TextBlock,
    pub status_empty: UIElement,
    pub status_list: StackPanel,

    // ---- 日志页 ----
    pub log_path_text: TextBlock,
    pub log_level_box: ComboBox,
    pub log_auto_box: ToggleSwitch,
    pub log_refresh_button: Button,
    pub log_export_button: Button,
    pub log_clear_button: Button,
    pub log_box: TextBox,

    // ---- 设置页 ----
    pub settings_msg_bar: InfoBar,
    pub auto_start_box: ToggleSwitch,
    pub start_min_box: ToggleSwitch,
    pub close_tray_box: ToggleSwitch,
    pub auto_start_hint: TextBlock,
    pub playlist_follow_box: ToggleSwitch,
    pub playlist_auto_discover_box: ToggleSwitch,
    pub playlist_url_box: TextBox,
    pub playlist_poll_box: TextBox,
    pub playlist_names_box: TextBox,
    pub playlist_path_box: TextBox,
    pub playlist_detect_button: Button,
    pub playlist_detect_text: TextBlock,
    pub playlist_ahead_label: TextBlock,
    pub playlist_ahead_slider: Slider,
    pub log_level_setting_box: ComboBox,
    pub log_keep_box: TextBox,
    pub driver_text: TextBlock,
    pub driver_open_button: Button,
    pub driver_recheck_button: Button,
    pub config_export_button: Button,
    pub config_import_button: Button,
    pub config_io_text: TextBlock,
    pub paths_text: TextBlock,
    pub portable_text: TextBlock,
    pub about_text: TextBlock,
}

impl Ui {
    /// 从根元素解析全部命名元素。
    pub fn resolve(root: FrameworkElement) -> windows::core::Result<Self> {
        Ok(Self {
            nav: need(&root, "Nav")?,
            title_state: need(&root, "TitleState")?,
            status_text: need(&root, "StatusText")?,
            status_right: need(&root, "StatusRight")?,
            pages: need(&root, "Pages")?,
            page_mount: need(&root, "PageMount")?,
            page_cache: need(&root, "PageCache")?,
            page_status: need(&root, "PageStatus")?,
            page_logs: need(&root, "PageLogs")?,
            page_settings: need(&root, "PageSettings")?,

            mount_scroll: need(&root, "MountScroll")?,
            profile_list: need(&root, "ProfileList")?,
            add_profile_button: need(&root, "AddProfileButton")?,
            remove_profile_button: need(&root, "RemoveProfileButton")?,
            mount_msg_bar: need(&root, "MountMsgBar")?,
            name_box: need(&root, "NameBox")?,
            url_box: need(&root, "UrlBox")?,
            auth_box: need(&root, "AuthBox")?,
            user_box: need(&root, "UserBox")?,
            pass_box: need(&root, "PassBox")?,
            pass_hint: need(&root, "PassHint")?,
            letter_box: need(&root, "LetterBox")?,
            letter_hint: need(&root, "LetterHint")?,
            read_only_box: need(&root, "ReadOnlyBox")?,
            auto_mount_box: need(&root, "AutoMountBox")?,
            test_button: need(&root, "TestButton")?,
            save_button: need(&root, "SaveButton")?,
            mount_button: need(&root, "MountButton")?,
            unmount_button: need(&root, "UnmountButton")?,
            mount_busy: need(&root, "MountBusy")?,
            mount_state_text: need(&root, "MountStateText")?,

            cache_msg_bar: need(&root, "CacheMsgBar")?,
            cache_dir_box: need(&root, "CacheDirBox")?,
            browse_cache_button: need(&root, "BrowseCacheButton")?,
            cache_dir_hint: need(&root, "CacheDirHint")?,
            cache_size_box: need(&root, "CacheSizeBox")?,
            cache_size_hint: need(&root, "CacheSizeHint")?,
            block_size_box: need(&root, "BlockSizeBox")?,
            read_ahead_label: need(&root, "ReadAheadLabel")?,
            read_ahead_slider: need(&root, "ReadAheadSlider")?,
            next_episode_box: need(&root, "NextEpisodeBox")?,
            threshold_label: need(&root, "ThresholdLabel")?,
            threshold_slider: need(&root, "ThresholdSlider")?,
            prefetch_max_box: need(&root, "PrefetchMaxBox")?,
            down_limit_box: need(&root, "DownLimitBox")?,
            up_limit_box: need(&root, "UpLimitBox")?,
            concurrency_label: need(&root, "ConcurrencyLabel")?,
            concurrency_slider: need(&root, "ConcurrencySlider")?,
            risk_guard_box: need(&root, "RiskGuardBox")?,
            prefetch_concurrency_label: need(&root, "PrefetchConcurrencyLabel")?,
            prefetch_concurrency_slider: need(&root, "PrefetchConcurrencySlider")?,
            min_request_gap_box: need(&root, "MinRequestGapBox")?,
            write_cache_box: need(&root, "WriteCacheBox")?,
            cache_save_button: need(&root, "CacheSaveButton")?,
            cache_reset_button: need(&root, "CacheResetButton")?,

            status_driver_text: need(&root, "StatusDriverText")?,
            status_empty: need(&root, "StatusEmpty")?,
            status_list: need(&root, "StatusList")?,

            log_path_text: need(&root, "LogPathText")?,
            log_level_box: need(&root, "LogLevelBox")?,
            log_auto_box: need(&root, "LogAutoBox")?,
            log_refresh_button: need(&root, "LogRefreshButton")?,
            log_export_button: need(&root, "LogExportButton")?,
            log_clear_button: need(&root, "LogClearButton")?,
            log_box: need(&root, "LogBox")?,

            settings_msg_bar: need(&root, "SettingsMsgBar")?,
            auto_start_box: need(&root, "AutoStartBox")?,
            start_min_box: need(&root, "StartMinBox")?,
            close_tray_box: need(&root, "CloseTrayBox")?,
            auto_start_hint: need(&root, "AutoStartHint")?,
            playlist_follow_box: need(&root, "PlaylistFollowBox")?,
            playlist_auto_discover_box: need(&root, "PlaylistAutoDiscoverBox")?,
            playlist_url_box: need(&root, "PlaylistUrlBox")?,
            playlist_poll_box: need(&root, "PlaylistPollBox")?,
            playlist_names_box: need(&root, "PlaylistNamesBox")?,
            playlist_path_box: need(&root, "PlaylistPathBox")?,
            playlist_detect_button: need(&root, "PlaylistDetectButton")?,
            playlist_detect_text: need(&root, "PlaylistDetectText")?,
            playlist_ahead_label: need(&root, "PlaylistAheadLabel")?,
            playlist_ahead_slider: need(&root, "PlaylistAheadSlider")?,
            log_level_setting_box: need(&root, "LogLevelSettingBox")?,
            log_keep_box: need(&root, "LogKeepBox")?,
            driver_text: need(&root, "DriverText")?,
            driver_open_button: need(&root, "DriverOpenButton")?,
            driver_recheck_button: need(&root, "DriverRecheckButton")?,
            config_export_button: need(&root, "ConfigExportButton")?,
            config_import_button: need(&root, "ConfigImportButton")?,
            config_io_text: need(&root, "ConfigIoText")?,
            paths_text: need(&root, "PathsText")?,
            portable_text: need(&root, "PortableText")?,
            about_text: need(&root, "AboutText")?,

            root,
        })
    }
}

/// 在任意 `FrameworkElement` 命名空间里取一个元素（动态生成的卡片用）。
pub fn find_in<T: Interface>(scope: &FrameworkElement, name: &str) -> Option<T> {
    opt::<T>(scope, name)
}

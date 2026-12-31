//! WebDAV Mount 可执行入口。
//!
//! 启动顺序有意为之：
//!
//! 1. **解析命令行**——`--minimized` 必须在建窗口前就知道，
//!    否则窗口会先闪一下再隐藏。
//! 2. **日志**——后面任何一步失败都要有记录。
//! 3. **单实例**——两个实例抢同一个盘符只会互相打架。
//! 4. **配置**——加载、解密密码、给界面一份工作副本。
//! 5. **界面**——阻塞到用户退出。
//! 6. **收尾**——卸载全部卷。

// release 构建用 GUI 子系统：控制台子系统会被 Windows 无条件分配一个 conhost
// 黑框窗口，双击运行时非常显眼。debug 保留控制台，方便开发时看输出。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use webdav_mount::ui;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli_minimized = args.iter().any(|a| a == "--minimized" || a == "-m");

    // 先读一次配置：日志级别和「启动时最小化」都要在建窗口前知道。
    let boot_cfg = webdav_mount::config::ConfigStore::new_default().load();
    let level = boot_cfg.settings.log_level;
    // `--minimized` 优先；否则看设置项。
    let start_minimized = cli_minimized || boot_cfg.settings.start_minimized;
    let _handle = match webdav_mount::logging::init(&level) {
        Ok(h) => h,
        Err(e) => {
            // GUI 子系统下没有控制台，eprintln! 会被静默丢弃，
            // 所以启动期的致命错误一律走 MessageBox。
            ui::fatal_startup(&format!("日志初始化失败：{e:#}"));
            std::process::exit(1);
        }
    };

    tracing::info!(
        "WebDAV Mount {} 启动（minimized={start_minimized}）",
        env!("CARGO_PKG_VERSION")
    );
    tracing::info!("DPAPI 可用：{}", webdav_mount::dpapi::is_available());

    // 便携模式的判定发生在上面读配置的时候，那时 tracing 还没初始化，
    // 所以判定时打的日志会被丢掉——在这里补打一次，让日志里能看出数据放在哪。
    match webdav_mount::paths::portable_root() {
        Some(dir) => tracing::info!(
            "[路径] 便携模式：配置/缓存/日志/运行时全部放在 {}",
            dir.display()
        ),
        None => tracing::info!(
            "[路径] 普通模式：数据放在 AppData（{}）",
            webdav_mount::paths::app_data_dir().display()
        ),
    }

    // ---- 单 exe 自举 ----
    //
    // 必须在获取单实例锁**之前**：子进程要自己拿锁。
    //
    // 内嵌了 WinAppSDK 运行时的单 exe 会把自己复制到运行时目录再重启——
    // WinUI 的资源系统按 exe 所在目录找 `.pri`，运行时不在 exe 旁边就起不来。
    // 已经是运行时目录里的副本（或绿色目录部署、debug 构建）时这里什么都不做。
    if webdav_mount::runtime::should_bootstrap() {
        match webdav_mount::runtime::bootstrap() {
            Ok(()) => {
                tracing::info!("自举完成，交由子进程接管，本进程退出");
                return;
            }
            Err(e) => {
                tracing::error!("自举失败：{e:#}");
                ui::fatal_startup(&format!("自举失败：{e:#}"));
                std::process::exit(1);
            }
        }
    }

    // ---- 单实例 ----
    if ui::acquire_single_instance().is_none() {
        tracing::warn!("已有实例在运行，本次启动退出");
        // 让已经在跑的那个实例把窗口显示出来
        ui::signal_existing_instance();
        return;
    }

    // ---- 配置 ----
    if let Err(e) = ui::state::init(start_minimized) {
        tracing::error!("初始化界面状态失败：{e:#}");
        ui::fatal_startup(&format!("初始化界面状态失败：{e:#}"));
        std::process::exit(1);
    }

    // ---- 点播列表跟随 ----
    //
    // 每次轮询都重新读一遍配置，用户在界面上改开关不用重启就能生效。
    webdav_mount::playlist::spawn(
        || {
            let st = webdav_mount::ui::state::state();
            webdav_mount::playlist::PlaylistSettings::from_app(&st.cfg.settings)
        },
        |target| {
            let caches = webdav_mount::mount::MountManager::global().caches();
            webdav_mount::playlist::dispatch(&target, &caches);
        },
        // 点播跟随开关同步给缓存引擎：开启时停用「同目录下一集」猜测预取，
        // 改由点播列表（队列 + 轮播 + 续播点）决定预取目标。
        |enabled| {
            let caches = webdav_mount::mount::MountManager::global().caches();
            for c in &caches {
                c.set_playlist_follow(enabled);
            }
        },
        // 保留集 → 主动清理已播完的缓存。
        //
        // 缓存淘汰是被动的（只在写入新块且超上限时触发），缓存顶满又没有新数据
        // 进来时，播完的视频会永久占着空间。这一层由点播状态驱动：
        // 不在保留集、且空闲超过阈值 的文件整份删掉。
        //
        // **只有真的拿到点播状态才会走到这里**（见 `playlist::spawn`），
        // 所以点播软件没启动时绝不会误删。
        {
            // 清理要扫索引 + stat 磁盘，按 60 秒节流；
            // 保留集则**每轮都要刷新**（5 秒一次）——预算闸靠它区分
            // 「该留的」和「垃圾」，用旧保留集会把刚播完的那一集
            // 继续算进占用，等于没修。
            let last_prune = std::sync::Mutex::new(None::<std::time::Instant>);
            move |keep: std::collections::HashSet<String>| {
                let caches = webdav_mount::mount::MountManager::global().caches();
                for c in &caches {
                    c.set_keep_hint(&keep);
                }

                let st = webdav_mount::ui::state::state();
                let s = &st.cfg.settings;
                if !s.playlist_prune_finished {
                    return;
                }
                let mut last = last_prune.lock().unwrap_or_else(|e| e.into_inner());
                let due = match *last {
                    None => true,
                    Some(t) => t.elapsed() >= webdav_mount::playlist::PRUNE_MIN_INTERVAL,
                };
                if !due {
                    return;
                }
                *last = Some(std::time::Instant::now());
                drop(last);

                let idle =
                    std::time::Duration::from_secs(s.playlist_prune_idle_secs.clamp(10, 86_400));
                for c in &caches {
                    c.prune_finished(&keep, idle);
                }
            }
        },
    );

    // ---- 健康摘要 ----
    //
    // 每 30 秒往日志里写一行缓存与风控摘要。用户报「播放卡顿」时，
    // 这一行能直接区分问题在哪一层：命中率低（预取没跟上）、风控计数在涨
    // （并发太高）、还是未命中耗时高但风控为 0（远端本身慢）。
    // 逐条请求日志要翻几百行才能得出同样的结论。
    std::thread::Builder::new()
        .name("wdm-health".into())
        .spawn(|| {
            use std::time::Duration;
            loop {
                // 分片睡眠，保证进程退出时不会卡住 30 秒
                for _ in 0..30 {
                    std::thread::sleep(Duration::from_secs(1));
                }
                let caches = webdav_mount::mount::MountManager::global().caches();
                if caches.is_empty() {
                    continue;
                }
                for (i, c) in caches.iter().enumerate() {
                    tracing::info!("[健康] 挂载点 #{} {}", i, c.health_summary());
                }
            }
        })
        .ok();

    // ---- 界面 ----
    if let Err(e) = ui::run() {
        tracing::error!("界面运行失败：{e}");
        ui::fatal_startup(&format!("界面运行失败：{e}"));
        webdav_mount::mount::shutdown_all();
        std::process::exit(1);
    }

    // ---- 收尾 ----
    webdav_mount::playlist::stop();
    webdav_mount::mount::shutdown_all();
    tracing::info!("程序退出");
}

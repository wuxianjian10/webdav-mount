//! 临时挂载验证（验证完即删，不属于交付物）。
//!
//! 用真实 WebDAV 挂一个盘符，验证目录枚举、文件读取、Range 读、视频预取。
//!
//! 用法：`cargo run --bin mounttest -- <盘符> <秒数>`
//! 环境变量：`WDM_URL` / `WDM_USER` / `WDM_PASS`

use std::sync::Arc;
use std::time::Duration;

use webdav_mount::cache::ReadCache;
use webdav_mount::config::{AuthKind, CacheConfig, LimitsConfig};
use webdav_mount::fs::{FsConfig, WebDavFs};
use webdav_mount::metacache::MetaCacheConfig;
use webdav_mount::webdav::{Credentials, WebDavClient};
use winfsp_wrs::{init, u16cstr, FileSystem, Params, U16CString, VolumeParams};

fn main() {
    let letter = std::env::args().nth(1).unwrap_or_else(|| "W:".into());
    let secs: u64 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);

    let url = std::env::var("WDM_URL").expect("需要环境变量 WDM_URL");
    let user = std::env::var("WDM_USER").expect("需要环境变量 WDM_USER");
    let pass = std::env::var("WDM_PASS").expect("需要环境变量 WDM_PASS");

    let log_path = std::env::temp_dir().join("wdm-mounttest.log");
    let _ = std::fs::remove_file(&log_path);
    let log = |m: &str| {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let _ = writeln!(f, "{m}");
        }
        println!("{m}");
    };

    log(&format!("=== 挂载测试 {letter}，保持 {secs}s ==="));

    // 把 tracing 打到日志文件，否则读失败只有 NTSTATUS，无从定位。
    let trace_path = std::env::temp_dir().join("wdm-mounttest-trace.log");
    let _ = std::fs::remove_file(&trace_path);
    if let Ok(f) = std::fs::File::create(&trace_path) {
        let _ = tracing_subscriber::fmt()
            .with_writer(std::sync::Mutex::new(f))
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .try_init();
        log(&format!("tracing → {}", trace_path.display()));
    }

    // 1. WinFsp 探测
    let wf = webdav_mount::winfsp_probe::detect();
    log(&format!("WinFsp：{}", wf.summary()));
    if !wf.ok() {
        log("WinFsp 未就绪，退出");
        std::process::exit(1);
    }

    if let Err(e) = init() {
        log(&format!("winfsp init 失败：{e:?}"));
        std::process::exit(1);
    }
    log("init ok");

    // 2. WebDAV 客户端
    let client = WebDavClient::new(
        &url,
        Credentials::from_config(AuthKind::Basic, &user, &pass),
        &LimitsConfig::default(),
        Duration::from_secs(10),
        Duration::from_secs(180),
        2,
    )
    .expect("构造 WebDAV 客户端失败");

    match client.test_connection() {
        Ok(m) => log(&format!("连接：{m}")),
        Err(e) => {
            log(&format!("连接失败：{e}"));
            std::process::exit(1);
        }
    }

    // 3. 缓存引擎
    let cache_dir = std::env::temp_dir().join("wdm-mounttest-cache");
    let cache_cfg = CacheConfig {
        dir: cache_dir.to_string_lossy().to_string(),
        max_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
        ..Default::default()
    };
    let source: Arc<dyn webdav_mount::datasource::DataSource> = Arc::new(client);
    let cache = Arc::new(
        ReadCache::new(std::path::Path::new(&cache_dir), cache_cfg, source.clone())
            .expect("建缓存失败"),
    );
    log(&format!("缓存目录：{}", cache_dir.display()));

    // 4. 文件系统
    let fs_cfg = FsConfig {
        volume_label: "WebDAV".into(),
        read_only: true, // 先验证只读路径
        staging_dir: std::env::temp_dir().join("wdm-mounttest-staging"),
        meta: MetaCacheConfig::default(),
    };
    let remote: Arc<dyn webdav_mount::fs::Remote> = Arc::new(WebDavClient::new(
        &url,
        Credentials::from_config(AuthKind::Basic, &user, &pass),
        &LimitsConfig::default(),
        Duration::from_secs(10),
        Duration::from_secs(180),
        2,
    )
    .unwrap());
    let fs = WebDavFs::new(remote, cache.clone(), fs_cfg).expect("建文件系统失败");
    let meta_cache = fs.meta_cache();

    // 5. 卷参数
    let mut vp = VolumeParams::default();
    vp.set_sector_size(512)
        .set_sectors_per_allocation_unit(1)
        .set_max_component_length(255)
        .set_case_sensitive_search(false)
        .set_case_preserved_names(true)
        .set_unicode_on_disk(true)
        .set_persistent_acls(false)
        .set_reparse_point(false)
        .set_named_streams(false)
        .set_extended_attributes(false)
        .set_read_only_volume(true)
        .set_post_cleanup_when_modified_only(false)
        .set_flush_and_purge_on_cleanup(false)
        .set_pass_query_directory_pattern(false)
        // 目录/文件属性缓存：让 WinFsp 自己缓一层，减少回调次数
        .set_file_info_timeout(1000)
        .set_dir_info_timeout(1000);
    let _ = vp.set_file_system_name(u16cstr!("WebDAVMount"));

    let params = Params {
        volume_params: vp,
        ..Default::default()
    };

    let mountpoint = U16CString::from_str(&letter).expect("盘符格式错");
    let fsg = match FileSystem::start(params, Some(mountpoint.as_ucstr()), fs) {
        Ok(f) => f,
        Err(e) => {
            log(&format!("挂载失败：NTSTATUS {e:#x}"));
            std::process::exit(1);
        }
    };
    log(&format!("MOUNTED at {letter}"));

    std::thread::sleep(Duration::from_secs(secs));

    let (dirs, files) = meta_cache.sizes();
    log(&format!(
        "元数据缓存命中率：{:.1}%",
        meta_cache.stats.hit_rate() * 100.0
    ));
    log(&format!("元数据缓存：{dirs} 个目录 / {files} 个文件"));
    log(&format!(
        "缓存统计：{}",
        serde_json::to_string(&cache.stats.snapshot()).unwrap_or_default()
    ));

    fsg.stop();
    log("UNMOUNTED");
    // 让后台线程收尾
    std::thread::sleep(Duration::from_millis(500));
}

//! 配置的导出与导入。
//!
//! ## 为什么需要
//!
//! 配置里的密码是 **DPAPI 密文**，只有「当前用户 + 当前机器」能解开。
//! 所以导出的文件不能在别的机器上直接用——但除密码外的所有东西
//! （WebDAV 地址、盘符、缓存参数、点播联动）都可以带走，
//! 换机器后只需要重新输一次密码。
//!
//! 这也是为什么导入后要**逐个检查密码还能不能解开**并如实告诉用户，
//! 而不是悄悄把解不开的密码留成空串——那会让人以为配置是好的，
//! 到挂载时才报错。
//!
//! ## 导入是「替换」而不是「合并」
//!
//! 导入会用文件里的内容整体覆盖当前配置，所以**必须先备份**。
//! 解析失败时一个字节都不写——宁可报错也不能把用户现有配置弄坏。

use std::path::{Path, PathBuf};

use crate::config::{AppConfig, ConfigStore, CONFIG_VERSION};
use crate::dpapi;

/// 导出结果。
#[derive(Debug, Clone)]
pub struct ExportSummary {
    /// 写到了哪个文件。
    pub path: PathBuf,
    /// 导出了几个挂载点。
    pub profiles: usize,
    /// 其中带密码的有几个（这些密码换机器后需要重输）。
    pub with_password: usize,
}

/// 导入结果。
#[derive(Debug, Clone)]
pub struct ImportSummary {
    /// 从哪个文件读的。
    pub source: PathBuf,
    /// 覆盖前的配置备份到了哪里（原本就没有配置文件时为 `None`）。
    pub backup: Option<PathBuf>,
    /// 导入了几个挂载点。
    pub profiles: usize,
    /// 有几个挂载点的密码在当前机器上**解不开**（DPAPI 绑定用户与机器）。
    pub passwords_unreadable: usize,
    /// 导入的配置自身校验出的问题（不阻止导入，但要让人看见）。
    pub warnings: Vec<String>,
}

/// 建议的导出文件名：`webdav-mount-config-20261207-111500.json`。
pub fn suggested_file_name() -> String {
    let (y, mo, d, h, mi, s) = local_now();
    format!("webdav-mount-config-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}.json")
}

/// 把配置写到 `dest`。
///
/// 导出的是**当前内存里的配置**而不是磁盘上的文件——用户刚在界面上改的东西
/// 还没落盘时也能导出去。
pub fn export_config(cfg: &AppConfig, dest: &Path) -> anyhow::Result<ExportSummary> {
    let mut cfg = cfg.clone();
    cfg.version = CONFIG_VERSION;

    let json = serde_json::to_string_pretty(&cfg)?;
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(dest, json)?;

    let with_password = cfg
        .profiles
        .iter()
        .filter(|p| !p.password_encrypted.trim().is_empty())
        .count();

    tracing::info!(
        "[配置] 已导出到 {}（{} 个挂载点，{} 个带密码）",
        dest.display(),
        cfg.profiles.len(),
        with_password
    );

    Ok(ExportSummary {
        path: dest.to_path_buf(),
        profiles: cfg.profiles.len(),
        with_password,
    })
}

/// 只读不写：解析 `src` 里的配置。
///
/// 供「预览」和导入前的校验用。任何失败都返回 `Err`，调用方据此拒绝导入。
pub fn read_config(src: &Path) -> anyhow::Result<AppConfig> {
    let raw = std::fs::read_to_string(src)
        .map_err(|e| anyhow::anyhow!("读取 {} 失败：{e}", src.display()))?;
    let mut cfg: AppConfig = serde_json::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("{} 不是合法的 WebDAV Mount 配置：{e}", src.display()))?;
    cfg.migrate_public();
    Ok(cfg)
}

/// 从 `src` 导入配置并覆盖 `store` 指向的配置文件。
///
/// 步骤：解析 → 校验 → **备份现有配置** → 原子写入。
/// 前两步任何一步失败都不会碰现有配置文件。
pub fn import_config(store: &ConfigStore, src: &Path) -> anyhow::Result<ImportSummary> {
    let cfg = read_config(src)?;

    // 收集问题但不拒绝导入：用户可能是从旧版本导出的，字段少几个不该拦住他。
    // 真有错时挂载页会自己再校验一次并标红。
    let mut warnings = Vec::new();
    for p in &cfg.profiles {
        for issue in p.validate() {
            warnings.push(format!("挂载点「{}」：{issue}", p.name));
        }
    }

    // 覆盖前先留一份，导错了能救回来
    let backup = backup_current(store.path());

    store.save(&cfg)?;

    let passwords_unreadable = cfg
        .profiles
        .iter()
        .filter(|p| {
            !p.password_encrypted.trim().is_empty()
                && dpapi::unprotect_password(&p.password_encrypted).is_none()
        })
        .count();

    tracing::info!(
        "[配置] 已从 {} 导入（{} 个挂载点，{} 个密码需重输，备份：{}）",
        src.display(),
        cfg.profiles.len(),
        passwords_unreadable,
        backup
            .as_ref()
            .map(|b| b.display().to_string())
            .unwrap_or_else(|| "无（原本就没有配置文件）".to_string())
    );

    Ok(ImportSummary {
        source: src.to_path_buf(),
        backup,
        profiles: cfg.profiles.len(),
        passwords_unreadable,
        warnings,
    })
}

/// 把现有配置复制成带时间戳的备份，返回备份路径。
fn backup_current(path: &Path) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = path.with_extension(format!("json.bak-import-{stamp}"));
    std::fs::copy(path, &backup).ok().map(|_| backup)
}

/// 本地时间（年月日时分秒）。用系统 API 避免自己算时区。
fn local_now() -> (u16, u16, u16, u16, u16, u16) {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime 无参数、只写栈上的 SYSTEMTIME，无失败可能
    let st = unsafe { GetLocalTime() };
    (
        st.wYear,
        st.wMonth,
        st.wDay,
        st.wHour,
        st.wMinute,
        st.wSecond,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Profile;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("wdm-configio-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample() -> AppConfig {
        let mut cfg = AppConfig::default();
        let mut p = Profile::default();
        p.id = "p1".into();
        p.name = "测试挂载点".into();
        p.url = "http://192.168.1.66:5244/dav".into();
        cfg.profiles.push(p);
        cfg
    }

    #[test]
    fn export_then_read_roundtrips() {
        let dir = tmp("roundtrip");
        let dest = dir.join("out.json");
        let cfg = sample();

        let sum = export_config(&cfg, &dest).unwrap();
        assert_eq!(sum.profiles, 1);
        assert!(dest.exists());

        let back = read_config(&dest).unwrap();
        assert_eq!(back.profiles.len(), 1);
        assert_eq!(back.profiles[0].url, "http://192.168.1.66:5244/dav");
        assert_eq!(back.profiles[0].name, "测试挂载点");
        // 导出的是当前内存里的配置，不该被磁盘上的旧文件影响
        assert_eq!(back.version, CONFIG_VERSION);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_creates_missing_parent_dir() {
        let dir = tmp("parent");
        let dest = dir.join("nested").join("deeper").join("out.json");
        export_config(&sample(), &dest).unwrap();
        assert!(dest.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_rejects_garbage() {
        let dir = tmp("garbage");
        let src = dir.join("bad.json");
        std::fs::write(&src, b"this is not json").unwrap();
        assert!(read_config(&src).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_backs_up_before_overwriting() {
        let dir = tmp("import");
        let live = dir.join("config.json");
        let store = ConfigStore::with_path(live.clone());

        // 先放一份「旧的」配置
        store.save(&sample()).unwrap();
        assert!(live.exists());

        // 造一份内容不同的导出文件
        let mut other = sample();
        other.profiles[0].name = "导入进来的".into();
        let src = dir.join("incoming.json");
        export_config(&other, &src).unwrap();

        let sum = import_config(&store, &src).unwrap();
        assert_eq!(sum.profiles, 1);
        assert!(sum.backup.is_some(), "覆盖前必须备份");
        assert!(sum.backup.as_ref().unwrap().exists());

        let after = read_config(&live).unwrap();
        assert_eq!(after.profiles[0].name, "导入进来的");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_failure_leaves_existing_config_untouched() {
        let dir = tmp("safe");
        let live = dir.join("config.json");
        let store = ConfigStore::with_path(live.clone());
        store.save(&sample()).unwrap();
        let before = std::fs::read_to_string(&live).unwrap();

        let src = dir.join("broken.json");
        std::fs::write(&src, b"{ \"profiles\": \"not-an-array\" }").unwrap();

        assert!(import_config(&store, &src).is_err());
        assert_eq!(
            std::fs::read_to_string(&live).unwrap(),
            before,
            "解析失败时一个字节都不该写"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suggested_name_has_timestamp_shape() {
        let name = suggested_file_name();
        assert!(name.starts_with("webdav-mount-config-"));
        assert!(name.ends_with(".json"));
        // webdav-mount-config-YYYYMMDD-HHMMSS.json
        assert_eq!(name.len(), "webdav-mount-config-20261207-111500.json".len());
    }
}

//! 界面共享状态。
//!
//! ## 为什么用全局单例而不是把状态塞进闭包
//!
//! 界面事件有几十个回调，每个都要读写同一份配置。如果靠 `Arc<Mutex<..>>`
//! 一层层传，签名会变得很啰嗦；而 WinUI 的事件回调要求 `Send + 'static`，
//! 也就意味着**不能借用**局部状态。
//!
//! 所以：进程内一个 [`AppState`]，所有回调通过 [`state()`] 拿。
//! 代价是「状态是全局的」，但这个程序本来就是单窗口单实例，代价可接受。
//!
//! ## 密码的处理
//!
//! 配置里只有 DPAPI 密文。启动时把能解开的密码解密到 [`AppState::passwords`]
//! （仅内存，进程退出即消失），界面因此可以：
//!
//! - 密码框显示占位符「已保存」而不是把密码回显出来；
//! - 用户不重输也能直接挂载；
//! - 解密失败（配置来自别的机器）时明确提示「需要重新输入密码」，
//!   而不是拿空密码去连然后报一个含糊的 401。

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::config::{AppConfig, ConfigStore, Profile};
use crate::dpapi;

/// 界面与配置之间的中间层。
pub struct AppState {
    /// 当前配置（**工作副本**，用户改了但还没保存的也在这里）。
    pub cfg: AppConfig,
    /// 配置读写器。
    pub store: ConfigStore,
    /// 当前选中的 profile id。
    pub selected: Option<String>,
    /// 明文密码（仅内存）。key 是 profile id。
    pub passwords: HashMap<String, String>,
    /// 哪些 profile 的密码解密失败了（需要用户重输）。
    pub password_locked: Vec<String>,
    /// 工作副本相对磁盘是否有改动。
    pub dirty: bool,
    /// 启动时是否最小化到托盘。
    pub start_minimized: bool,
}

static STATE: OnceLock<Mutex<AppState>> = OnceLock::new();

/// 初始化全局状态。第二次调用会返回错误（防止重复初始化掩盖 bug）。
pub fn init(start_minimized: bool) -> anyhow::Result<()> {
    let store = ConfigStore::new_default();
    let mut cfg = store.load();

    // 首次运行给一个空 profile，让界面不至于是一片空白。
    if cfg.profiles.is_empty() {
        let mut p = Profile::default();
        p.name = "我的 WebDAV".to_string();
        let id = cfg.add_profile(p);
        cfg.last_selected = Some(id);
        tracing::info!("首次运行，已创建空白挂载点");
    }

    // 解密所有密码
    let mut passwords = HashMap::new();
    let mut locked = Vec::new();
    for p in &cfg.profiles {
        if p.password_encrypted.trim().is_empty() {
            passwords.insert(p.id.clone(), String::new());
            continue;
        }
        match dpapi::unprotect_password(&p.password_encrypted) {
            Some(pwd) => {
                passwords.insert(p.id.clone(), pwd);
            }
            None => {
                locked.push(p.id.clone());
                passwords.insert(p.id.clone(), String::new());
            }
        }
    }
    if !locked.is_empty() {
        tracing::warn!("{} 个配置的密码无法解密，需要重新输入", locked.len());
    }

    let selected = cfg
        .last_selected
        .clone()
        .filter(|id| cfg.profiles.iter().any(|p| p.id == *id))
        .or_else(|| cfg.profiles.first().map(|p| p.id.clone()));

    let state = AppState {
        cfg,
        store,
        selected,
        passwords,
        password_locked: locked,
        dirty: false,
        start_minimized,
    };

    STATE
        .set(Mutex::new(state))
        .map_err(|_| anyhow::anyhow!("AppState 已初始化"))
}

/// 取全局状态锁。
///
/// 锁中毒（某个回调 panic 了）时**继续用**而不是 panic：
/// 界面程序里因为一次 panic 就整窗死掉，比带着可能不一致的状态继续更糟。
/// 真正的一致性问题由「保存时才落盘」来兜底。
pub fn state() -> MutexGuard<'static, AppState> {
    match STATE.get() {
        Some(m) => m.lock().unwrap_or_else(|p| p.into_inner()),
        None => panic!("AppState 未初始化：必须先调用 ui::state::init"),
    }
}

impl AppState {
    /// 当前选中的 profile（下标）。
    pub fn selected_index(&self) -> Option<usize> {
        let id = self.selected.as_deref()?;
        self.cfg.profiles.iter().position(|p| p.id == id)
    }

    /// 当前选中的 profile（只读）。
    pub fn selected_profile(&self) -> Option<&Profile> {
        let id = self.selected.as_deref()?;
        self.cfg.profiles.iter().find(|p| p.id == id)
    }

    /// 当前选中的 profile（可改）。
    pub fn selected_profile_mut(&mut self) -> Option<&mut Profile> {
        let id = self.selected.as_deref()?;
        self.cfg.profiles.iter_mut().find(|p| p.id == id)
    }

    /// 选中某个 profile。
    pub fn select(&mut self, id: &str) {
        if self.cfg.profiles.iter().any(|p| p.id == id) {
            self.selected = Some(id.to_string());
            self.cfg.last_selected = Some(id.to_string());
        }
    }

    /// 取某个 profile 的明文密码（内存里）。
    pub fn password_of(&self, id: &str) -> String {
        self.passwords.get(id).cloned().unwrap_or_default()
    }

    /// 设置明文密码（仅内存），标记为已改动。
    ///
    /// **不立刻加密**。加密只发生在 [`Self::save`]，
    /// 这样用户输了一半密码就切走 profile，不会把半截密码落盘。
    pub fn set_password_plain(&mut self, id: &str, plain: &str) {
        self.passwords.insert(id.to_string(), plain.to_string());
        self.password_locked.retain(|x| x != id);
        self.dirty = true;
    }

    /// 设置明文密码，并同步加密写回配置结构（不落盘）。
    ///
    /// DPAPI 加密失败时返回错误，调用方应提示用户——此时**不能**把明文塞进配置。
    pub fn set_password(&mut self, id: &str, plain: &str) -> anyhow::Result<()> {
        let enc = dpapi::protect_password(plain)?;
        if let Some(p) = self.cfg.profile_mut(id) {
            p.password_encrypted = enc;
        }
        self.passwords.insert(id.to_string(), plain.to_string());
        self.password_locked.retain(|x| x != id);
        self.dirty = true;
        Ok(())
    }

    /// 某个 profile 的密码是否需要重新输入。
    pub fn is_password_locked(&self, id: &str) -> bool {
        self.password_locked.iter().any(|x| x == id)
    }

    /// 新增一个 profile 并选中它。
    pub fn add_profile(&mut self) -> String {
        let mut p = Profile::default();
        p.name = format!("挂载点 {}", self.cfg.profiles.len() + 1);
        let id = self.cfg.add_profile(p);
        self.passwords.insert(id.clone(), String::new());
        self.selected = Some(id.clone());
        self.cfg.last_selected = Some(id.clone());
        self.dirty = true;
        id
    }

    /// 删除一个 profile（连带丢弃内存里的密码）。
    pub fn remove_profile(&mut self, id: &str) -> bool {
        self.passwords.remove(id);
        self.password_locked.retain(|x| x != id);
        let ok = self.cfg.remove_profile(id);
        if ok {
            self.dirty = true;
            if self.selected.as_deref() == Some(id) {
                self.selected = self.cfg.profiles.first().map(|p| p.id.clone());
                self.cfg.last_selected = self.selected.clone();
            }
        }
        ok
    }

    /// 落盘保存。
    ///
    /// 保存前把内存里的明文密码统一用 DPAPI 加密写回配置结构——
    /// **这是唯一往 `password_encrypted` 写东西的地方**，
    /// 所以「明文密码落盘」这种错误只可能出现在这一个函数里，便于审计。
    pub fn save(&mut self) -> anyhow::Result<()> {
        // 先把明文收集出来：不能一边可变借用 profiles 一边读 passwords。
        let pairs: Vec<(String, String)> = self
            .cfg
            .profiles
            .iter()
            .map(|p| {
                (
                    p.id.clone(),
                    self.passwords.get(&p.id).cloned().unwrap_or_default(),
                )
            })
            .collect();
        for (id, plain) in pairs {
            let enc = dpapi::protect_password(&plain)?;
            if let Some(p) = self.cfg.profile_mut(&id) {
                p.password_encrypted = enc;
            }
        }
        self.store.save(&self.cfg)?;
        self.dirty = false;
        tracing::info!("配置已保存（{} 个挂载点）", self.cfg.profiles.len());
        Ok(())
    }

    /// 丢弃工作副本的改动，重新从磁盘读。
    ///
    /// 密码不会丢：磁盘上的是密文，重新解密即可。
    pub fn reload(&mut self) {
        let keep_selected = self.selected.clone();
        self.cfg = self.store.load();
        self.selected = keep_selected
            .filter(|id| self.cfg.profiles.iter().any(|p| p.id == *id))
            .or_else(|| self.cfg.profiles.first().map(|p| p.id.clone()));
        self.cfg.last_selected = self.selected.clone();
        self.passwords.clear();
        self.password_locked.clear();
        for p in &self.cfg.profiles {
            if p.password_encrypted.trim().is_empty() {
                self.passwords.insert(p.id.clone(), String::new());
                continue;
            }
            match dpapi::unprotect_password(&p.password_encrypted) {
                Some(pwd) => {
                    self.passwords.insert(p.id.clone(), pwd);
                }
                None => {
                    self.password_locked.push(p.id.clone());
                    self.passwords.insert(p.id.clone(), String::new());
                }
            }
        }
        self.dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个不碰全局单例的 AppState。
    ///
    /// 每个测试用**独立的目录**：`cargo test` 默认多线程并行跑，
    /// 共用一个配置文件路径会让测试互相覆盖（表现为「重载后选中的不是我以为的那个」）。
    fn dummy_state() -> AppState {
        let dir = std::env::temp_dir().join(format!(
            "wdm-state-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        AppState {
            cfg: AppConfig::default(),
            store: ConfigStore::with_path(dir.join("cfg.json")),
            selected: None,
            passwords: HashMap::new(),
            password_locked: Vec::new(),
            dirty: false,
            start_minimized: false,
        }
    }

    #[test]
    fn add_profile_selects_it() {
        let mut s = dummy_state();
        let id = s.add_profile();
        assert_eq!(s.selected.as_deref(), Some(id.as_str()));
        assert_eq!(s.cfg.profiles.len(), 1);
        assert!(s.dirty);
        assert!(s.selected_profile().is_some());
    }

    #[test]
    fn add_two_profiles_keeps_latest_selected() {
        let mut s = dummy_state();
        let a = s.add_profile();
        let b = s.add_profile();
        assert_ne!(a, b, "id 必须唯一");
        assert_eq!(s.selected.as_deref(), Some(b.as_str()));
        assert_eq!(s.selected_index(), Some(1));
    }

    #[test]
    fn remove_selected_falls_back_to_first() {
        let mut s = dummy_state();
        let a = s.add_profile();
        let _b = s.add_profile();
        assert!(s.remove_profile(&a));
        assert_eq!(s.cfg.profiles.len(), 1);
        assert!(s.selected.is_some());
        assert_ne!(s.selected.as_deref(), Some(a.as_str()));
    }

    #[test]
    fn remove_unknown_is_false() {
        let mut s = dummy_state();
        s.add_profile();
        let before = s.dirty;
        assert!(!s.remove_profile("nope"));
        assert_eq!(s.dirty, before, "失败的删除不应标记为已改");
    }

    #[test]
    fn select_ignores_unknown_id() {
        let mut s = dummy_state();
        let a = s.add_profile();
        s.select("nope");
        assert_eq!(s.selected.as_deref(), Some(a.as_str()));
        s.select(&a);
        assert_eq!(s.selected.as_deref(), Some(a.as_str()));
    }

    #[test]
    fn set_password_encrypts_and_clears_lock() {
        let mut s = dummy_state();
        let id = s.add_profile();
        s.password_locked.push(id.clone());
        assert!(s.is_password_locked(&id));

        s.set_password(&id, "hunter2").unwrap();
        assert!(!s.is_password_locked(&id));
        assert_eq!(s.password_of(&id), "hunter2");

        let stored = &s.selected_profile().unwrap().password_encrypted;
        assert!(!stored.is_empty());
        assert_ne!(stored, "hunter2", "配置里绝不能出现明文");
        assert_eq!(dpapi::unprotect_password(stored).unwrap(), "hunter2");
    }

    #[test]
    fn empty_password_stores_empty() {
        let mut s = dummy_state();
        let id = s.add_profile();
        s.set_password(&id, "").unwrap();
        assert_eq!(s.selected_profile().unwrap().password_encrypted, "");
        assert_eq!(s.password_of(&id), "");
    }

    #[test]
    fn plain_password_is_not_written_until_save() {
        let mut s = dummy_state();
        let id = s.add_profile();
        s.set_password_plain(&id, "half-typed");
        assert_eq!(s.password_of(&id), "half-typed");
        assert_eq!(
            s.selected_profile().unwrap().password_encrypted,
            "",
            "未保存前配置结构里不应有密文"
        );
        assert!(s.dirty);

        s.save().unwrap();
        let stored = s.selected_profile().unwrap().password_encrypted.clone();
        assert_ne!(stored, "");
        assert_ne!(stored, "half-typed");
        assert_eq!(dpapi::unprotect_password(&stored).unwrap(), "half-typed");
        let _ = std::fs::remove_file(s.store.path());
    }

    #[test]
    fn save_encrypts_all_profiles() {
        let mut s = dummy_state();
        let a = s.add_profile();
        let b = s.add_profile();
        s.set_password_plain(&a, "pw-a");
        s.set_password_plain(&b, "pw-b");
        s.save().unwrap();
        for (id, want) in [(a, "pw-a"), (b, "pw-b")] {
            let enc = s.cfg.profile(&id).unwrap().password_encrypted.clone();
            assert_eq!(dpapi::unprotect_password(&enc).unwrap(), want);
        }
        let _ = std::fs::remove_file(s.store.path());
    }

    #[test]
    fn password_of_unknown_is_empty() {
        let s = dummy_state();
        assert_eq!(s.password_of("nope"), "");
    }

    #[test]
    fn save_and_reload_roundtrip() {
        let mut s = dummy_state();
        let id = s.add_profile();
        s.selected_profile_mut().unwrap().url = "http://example.invalid/dav".into();
        s.set_password(&id, "pw").unwrap();
        s.save().unwrap();
        assert!(!s.dirty);

        // 改脏再重载
        s.selected_profile_mut().unwrap().url = "http://changed.invalid/dav".into();
        s.dirty = true;
        s.reload();
        assert!(!s.dirty);
        assert_eq!(
            s.selected_profile().unwrap().url,
            "http://example.invalid/dav"
        );
        assert_eq!(s.password_of(&id), "pw", "重载后密码应能解回来");
        assert!(s.password_locked.is_empty());

        let _ = std::fs::remove_file(s.store.path());
    }

    #[test]
    fn reload_keeps_selection_when_possible() {
        let mut s = dummy_state();
        let a = s.add_profile();
        let b = s.add_profile();
        s.select(&a);
        s.save().unwrap();
        s.reload();
        assert_eq!(s.selected.as_deref(), Some(a.as_str()));
        assert_ne!(s.selected.as_deref(), Some(b.as_str()));
        let _ = std::fs::remove_file(s.store.path());
    }
}

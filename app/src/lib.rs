//! WebDAV Mount —— 把 WebDAV 挂载为本地盘符。
//!
//! ## 模块划分
//!
//! | 模块 | 职责 |
//! |---|---|
//! | [`paths`] | 路径约定（配置/日志/缓存/运行时目录） |
//! | [`config`] | 多配置管理、校验、原子持久化 |
//! | [`dpapi`] | 密码加密（Windows DPAPI） |
//! | [`logging`] | 文件日志 + 环形缓冲（供诊断面板） |
//!
//! 后续模块（尚未实现）：WebDAV 客户端、缓存引擎、WinFsp 文件系统、WinUI 界面。
//!
//! ## 为什么是 lib + bin 双目标
//!
//! 核心逻辑放 lib，是为了能写单元测试（`cargo test`）——
//! 尤其是缓存淘汰、预取决策这类逻辑，必须能在不挂载、不起界面的情况下验证。

pub mod autostart;
pub mod cache;
pub mod config;
pub mod configio;
pub mod datasource;
pub mod discover;
pub mod dpapi;
pub mod fs;
pub mod governor;
pub mod logging;
pub mod metacache;
pub mod mount;
pub mod paths;
pub mod playlist;
pub mod ratelimit;
pub mod runtime;
pub mod tray;
pub mod ui;
pub mod webdav;
pub mod winfsp_probe;

//! 隔离探测：绕过 WebDAV，直接问 AList 的 REST API 要**带原因的错误**。
//!
//! WebDAV 的 500 只有 21 字节裸文本 `Internal Server Error`（Go 框架层输出），
//! 看不出哪一步失败。AList 的 `/api/fs/get` 会返回 JSON，含 code/message。
//!
//! 同时回答两个问题：
//! 1. 是**账号级**故障（所有文件都挂）还是**单文件**故障？
//! 2. AList 自己说的失败原因是什么？
//!
//! 只读探测，不碰运行中的挂载服务。凭据不打印。

use std::time::Duration;

use webdav_mount::config::ConfigStore;
use webdav_mount::dpapi;

const E288: &str = "/115/RUNNING MAN (2010)/Season 1/RUNNING MAN - S01E288 - 160228 七个汤匙特辑 - 20160228 - 720p.H264.mkv";
const E289: &str = "/115/RUNNING MAN (2010)/Season 1/RUNNING MAN - S01E289 - 160306 太阳与沙之歌 - 20160306 - 720p.H264.mkv";
const E100: &str = "/115/RUNNING MAN (2010)/Season 1/RUNNING MAN - S01E100 - 130707 度假村特辑 - 20130707 - 720p.H264.mkv";

/// 取 AList 的站点根（去掉 /dav 之类的 WebDAV 前缀）。
fn api_root(webdav_url: &str) -> String {
    let u = reqwest::Url::parse(webdav_url).expect("url");
    format!(
        "{}://{}:{}",
        u.scheme(),
        u.host_str().unwrap_or("127.0.0.1"),
        u.port().unwrap_or(80)
    )
}

fn login(
    http: &reqwest::blocking::Client,
    root: &str,
    user: &str,
    pass: &str,
) -> Option<String> {
    let body = serde_json::json!({ "username": user, "password": pass }).to_string();
    let r = http
        .post(format!("{root}/api/auth/login"))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .ok()?;
    println!("  login status = {}", r.status());
    let v: serde_json::Value = serde_json::from_str(&r.text().ok()?).ok()?;
    let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
    println!("  login code = {code}");
    if code != 200 {
        println!("  login message = {}", v.get("message").and_then(|m| m.as_str()).unwrap_or("?"));
        return None;
    }
    v.get("data")
        .and_then(|d| d.get("token"))
        .and_then(|t| t.as_str())
        .map(|s| s.to_string())
}

/// 调 /api/fs/get，打印 AList 自己给的错误原因。
fn fs_get(
    http: &reqwest::blocking::Client,
    root: &str,
    token: Option<&str>,
    path: &str,
    label: &str,
) {
    println!("\n===== {label} =====");
    println!("  path = {path}");
    let body = serde_json::json!({ "path": path, "password": "" }).to_string();
    let mut req = http
        .post(format!("{root}/api/fs/get"))
        .header("Content-Type", "application/json")
        .body(body);
    if let Some(t) = token {
        req = req.header("Authorization", t);
    }
    let r = match req.send() {
        Ok(r) => r,
        Err(e) => {
            println!("  传输失败：{e}");
            return;
        }
    };
    println!("  HTTP {}", r.status());
    let text = r.text().unwrap_or_default();
    let trimmed: String = text.chars().take(1200).collect();
    println!("  body: {trimmed}");
}

#[test]
#[ignore = "需要真实 AList，只在排查时手动跑"]
fn ask_alist_for_real_error_reason() {
    let cfg = ConfigStore::new_default().load();
    let p = cfg.profiles.first().expect("应有 profile");
    let plain = dpapi::unprotect_password(&p.password_encrypted).expect("应能解密");
    let root = api_root(p.url.trim());
    println!("AList 根 = {root}");
    println!("WebDAV 账号 = {}", p.username);

    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .expect("建客户端");

    let token = login(&http, &root, &p.username, &plain);
    println!("token = {}", if token.is_some() { "已取得" } else { "未取得" });

    // 1) 正在播、正在 500 的文件
    fs_get(&http, &root, token.as_deref(), E288, "E288（正在 500）");
    // 2) 轮播下一集
    fs_get(&http, &root, token.as_deref(), E289, "E289（下一集）");
    // 3) 一个完全没碰过的老文件：判断是否账号级故障
    fs_get(&http, &root, token.as_deref(), E100, "E100（从未读过）");
}

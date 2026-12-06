//! 隔离探测：把 HTTP 500 的**响应体**打出来，判断错误来自哪一层。
//!
//! 为什么需要这个：`webdav::status_error` 只取 `canonical_reason()`，
//! 响应体被整个丢弃，所以日志里那句「Internal Server Error」是我们自己拼的，
//! AList / 115 CDN 的真实错误信息一个字都没留下。
//!
//! **不碰运行中的挂载服务**：用独立 reqwest 客户端，且**不做任何重试**，
//! 总共只发 2 个请求，避免自己加剧风控。凭据不打印。

use std::time::Duration;

use webdav_mount::config::ConfigStore;
use webdav_mount::dpapi;
use webdav_mount::webdav::Credentials;

const PATH: &str = "/115/RUNNING MAN (2010)/Season 1/RUNNING MAN - S01E288 - 160228 七个汤匙特辑 - 20160228 - 720p.H264.mkv";

/// 手工跟随重定向，逐跳打印状态码，最后打印响应体。
fn probe(
    http: &reqwest::blocking::Client,
    base: &str,
    creds: &Credentials,
    offset: u64,
    len: u64,
    label: &str,
) {
    let rel = PATH.trim_start_matches('/');
    // 与 webdav.rs 的 build_url 一致：base 的路径前缀要保留。
    // 注意不能用 Url::join —— base 若不以 '/' 结尾，join 会把最后一段替换掉，
    // 请求就会落到 OpenList 前端路由，拿到 200 + HTML 而不是 WebDAV 响应。
    let mut url = reqwest::Url::parse(base).expect("base 应可解析");
    let base_path = url.path().trim_end_matches('/').to_string();
    url.set_path(&format!("{base_path}/{rel}"));

    let range = format!("bytes={}-{}", offset, offset + len - 1);
    println!("\n===== {label}（offset={offset} len={len}）=====");

    for hop in 1..=5 {
        let mut req = http.get(url.clone()).header(reqwest::header::RANGE, &range);
        // 只对同源（AList 本身）带凭据；跳到 115 CDN 后不能带，否则会 400。
        if url.host_str() == reqwest::Url::parse(base).unwrap().host_str() {
            req = match creds {
                Credentials::None => req,
                Credentials::Basic { user, pass } => req.basic_auth(user, Some(pass)),
                Credentials::Digest { user, pass } => req.basic_auth(user, Some(pass)),
            };
        }

        let resp = match req.send() {
            Ok(r) => r,
            Err(e) => {
                println!("  第{hop}跳 传输失败：{e}");
                return;
            }
        };

        let status = resp.status();
        println!("  第{hop}跳 {} {}", url.host_str().unwrap_or("?"), status);

        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("<无 Location>")
                .to_string();
            // 只打印 host，避免把带签名的 CDN 链接整条写进日志
            let host = reqwest::Url::parse(&loc)
                .ok()
                .and_then(|u| u.host_str().map(|s| s.to_string()))
                .unwrap_or_else(|| loc.clone());
            println!("    -> 跳转至 {host}");
            match reqwest::Url::parse(&loc) {
                Ok(u) => url = u,
                Err(_) => {
                    // 相对跳转
                    match url.join(&loc) {
                        Ok(u) => url = u,
                        Err(e) => {
                            println!("    Location 无法解析：{e}");
                            return;
                        }
                    }
                }
            }
            continue;
        }

        // 终态：把响应体打出来，这才是关键
        println!("    Content-Type: {:?}", resp.headers().get("content-type"));
        println!("    Content-Range: {:?}", resp.headers().get("content-range"));
        println!("    Content-Length: {:?}", resp.headers().get("content-length"));
        println!("    Retry-After: {:?}", resp.headers().get("retry-after"));
        let body = resp.text().unwrap_or_default();
        let trimmed: String = body.chars().take(900).collect();
        println!("    --- body（前 900 字符）---");
        println!("    {trimmed}");
        return;
    }
    println!("  重定向超过 5 跳，放弃");
}

#[test]
#[ignore = "需要真实 AList，只在排查时手动跑"]
fn show_500_response_body() {
    let cfg = ConfigStore::new_default().load();
    let p = cfg.profiles.first().expect("应有 profile");
    let plain = dpapi::unprotect_password(&p.password_encrypted).expect("应能解密");
    let creds = Credentials::from_config(p.auth, &p.username, &plain);

    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("建客户端");

    println!("base = {}", p.url);
    println!("auth = {:?}", p.auth);

    // 1) 文件头：之前隔离测试成功过，用来判断「整个文件都挂了」还是「特定区间」
    probe(&http, p.url.trim(), &creds, 0, 131072, "文件头");

    // 2) 日志里正在失败的那个 offset
    probe(&http, p.url.trim(), &creds, 213836517, 131072, "日志中的失败点");
}

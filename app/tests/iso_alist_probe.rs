//! 隔离验证：直接向 AList 发 Range 请求，判断 HTTP 500 来自服务端还是本程序。
//!
//! 凭据从配置 + DPAPI 解出，**不打印**。

use webdav_mount::config::ConfigStore;
use webdav_mount::dpapi;
use webdav_mount::webdav::{Credentials, WebDavClient};
use std::time::Duration;

#[test]
#[ignore = "需要真实 AList，只在排查时手动跑"]
fn probe_alist_range() {
    let cfg = ConfigStore::new_default().load();
    let p = cfg.profiles.first().expect("应有 profile");
    let plain = dpapi::unprotect_password(&p.password_encrypted).expect("应能解密");
    let creds = Credentials::from_config(p.auth, &p.username, &plain);
    let client = WebDavClient::new(
        p.url.trim(),
        creds,
        &p.limits,
        Duration::from_secs(10),
        Duration::from_secs(30),
        1,
    )
    .expect("建客户端");

    let path = "/115/RUNNING MAN (2010)/Season 1/RUNNING MAN - S01E288 - 160228 七个汤匙特辑 - 20160228 - 720p.H264.mkv";

    println!("--- stat ---");
    match client.stat(path) {
        Ok(Some(e)) => println!("OK size={} etag={:?}", e.size, e.etag),
        Ok(None) => println!("NOT FOUND"),
        Err(e) => println!("STAT ERR: {e}"),
    }

    println!("--- read_range 0..131072 ---");
    match client.read_range(path, 0, 131072) {
        Ok(Some(d)) => println!("OK got {} bytes", d.len()),
        Ok(None) => println!("NO RANGE SUPPORT"),
        Err(e) => println!("RANGE ERR: {e}"),
    }

    println!("--- read_range 1GB 处 ---");
    match client.read_range(path, 1024 * 1024 * 1024, 131072) {
        Ok(Some(d)) => println!("OK got {} bytes", d.len()),
        Ok(None) => println!("NO RANGE SUPPORT"),
        Err(e) => println!("RANGE ERR: {e}"),
    }
}

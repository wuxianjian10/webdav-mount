//! 用 Windows DPAPI 加密密码，避免明文落盘。
//!
//! ## 为什么用 DPAPI
//!
//! - **零配置**：不需要用户设主密码、不需要装额外服务。
//! - **绑定当前用户**：`CryptProtectData` 的密文只有同一台机器上的同一个 Windows
//!   账户能解开。把 `config.json` 拷到别的机器/别的账户下，密码就是一堆乱码。
//! - **可加熵**：再叠加一层本程序自己的固定熵，防止别的程序用 DPAPI 硬解
//!   （前提是攻击者拿不到本程序的 exe），属于纵深防御。
//!
//! ## 局限（需要如实告知用户）
//!
//! DPAPI 不是「密码管理器」级别的保护：只要能以该用户身份执行代码，就能解开。
//! 所以它是「防止配置文件被顺手翻看 / 备份泄露」，而不是「防止本机恶意程序」。
//! 界面上不要把它宣传成「军用级加密」。
//!
//! ## 备份与换机
//!
//! 密文换机后无法解密，此时配置文件里的 `password_encrypted` 会被判为无效，
//! 需要用户重新输入密码。[`is_available`] 与解密失败都走这个思路：
//! **失败就当作「没有密码」，绝不崩溃、绝不静默清空配置**。

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

/// 叠加的额外熵。与 exe 一起分发，攻击者拿到 exe 就能拿到它，
/// 所以它挡的是「只拿到 config.json 的场景」，不是本机恶意程序。
const ENTROPY: &[u8] = b"WebDAVMount/v1/dpapi-entropy";

/// 加密一段敏感数据，返回 base64。
pub fn protect(plaintext: &[u8]) -> Result<String> {
    let data_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plaintext.len()).context("待加密数据过长")?,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: ENTROPY.len() as u32,
        pbData: ENTROPY.as_ptr() as *mut u8,
    };
    let mut data_out = CRYPT_INTEGER_BLOB::default();

    // SAFETY:
    // - data_in.pbData 指向调用方传入的切片，长度与 cbData 一致，且在调用期间有效；
    // - entropy 同理，指向 'static 常量；
    // - data_out 由系统分配，我们负责 LocalFree；
    // - CRYPTPROTECT_UI_FORBIDDEN 保证不会弹窗（服务/后台线程里必须加，否则可能挂死）。
    unsafe {
        CryptProtectData(
            &data_in,
            None, // 描述字符串，不需要
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut data_out,
        )
        .ok()
        .context("DPAPI 加密失败")?;
    }

    let out = unsafe {
        std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize).to_vec()
    };
    // SAFETY: data_out.pbData 由 CryptProtectData 分配，释放责任在我们，且只释放一次
    unsafe {
        let _ = LocalFree(Some(HLOCAL(data_out.pbData as *mut _)));
    }

    Ok(B64.encode(out))
}

/// 解密 base64 密文。
pub fn unprotect(ciphertext_b64: &str) -> Result<Vec<u8>> {
    if ciphertext_b64.trim().is_empty() {
        return Ok(Vec::new());
    }
    let cipher = B64
        .decode(ciphertext_b64.trim())
        .context("密文不是合法的 base64")?;

    let data_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(cipher.len()).context("密文过长")?,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: ENTROPY.len() as u32,
        pbData: ENTROPY.as_ptr() as *mut u8,
    };
    let mut data_out = CRYPT_INTEGER_BLOB::default();

    // SAFETY: 同 protect；data_in 指向的 cipher 在调用期间有效
    let hr = unsafe {
        CryptUnprotectData(
            &data_in,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut data_out,
        )
    };

    if hr.is_err() {
        // 典型原因：密文来自另一台机器 / 另一个账户 / 另一个用户。
        // 这不是错误，是需要用户重新输入密码的场景。
        return Err(anyhow!(
            "DPAPI 解密失败（可能是配置来自其他机器或账户），需要重新输入密码"
        ));
    }

    let out = unsafe {
        std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize).to_vec()
    };
    // SAFETY: 同上
    unsafe {
        let _ = LocalFree(Some(HLOCAL(data_out.pbData as *mut _)));
    }

    Ok(out)
}

/// 加密密码字符串。空密码返回空串（表示「无密码」）。
pub fn protect_password(pwd: &str) -> Result<String> {
    if pwd.is_empty() {
        return Ok(String::new());
    }
    protect(pwd.as_bytes())
}

/// 解密密码。失败时返回 `None`（调用方应提示重新输入），不返回错误。
pub fn unprotect_password(cipher_b64: &str) -> Option<String> {
    if cipher_b64.trim().is_empty() {
        return Some(String::new());
    }
    match unprotect(cipher_b64) {
        Ok(bytes) => String::from_utf8(bytes).ok(),
        Err(e) => {
            tracing::warn!("密码解密失败：{e:#}");
            None
        }
    }
}

/// DPAPI 是否可用。理论上任何 Windows 账户都可用，
/// 保留这个探测是为了「域环境/精简系统」这类边界情况。
pub fn is_available() -> bool {
    protect(b"probe").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let secret = "p@ssw0rd!中文";
        let cipher = protect_password(secret).unwrap();
        assert!(!cipher.is_empty());
        assert_ne!(cipher, secret);
        assert_eq!(unprotect_password(&cipher).unwrap(), secret);
    }

    #[test]
    fn empty_password_stays_empty() {
        assert_eq!(protect_password("").unwrap(), "");
        assert_eq!(unprotect_password("").unwrap(), String::new());
    }

    #[test]
    fn garbage_returns_none_not_panic() {
        assert!(unprotect_password("!!!not-base64!!!").is_none());
        // 合法 base64 但不是合法密文
        assert!(unprotect_password(&B64.encode(b"garbage")).is_none());
    }

    #[test]
    fn ciphertext_differs_each_time() {
        // DPAPI 每次加密都会带随机 IV，密文不应相同
        let a = protect(b"same").unwrap();
        let b = protect(b"same").unwrap();
        assert_ne!(a, b);
    }
}

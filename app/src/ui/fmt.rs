//! 展示用的格式化。纯函数，全部可单测。
//!
//! 界面里到处要显示「1.5 GB」「12.3 MiB/s」「2 小时 5 分」，
//! 抽到这里是为了：① 不在事件回调里写格式化逻辑；② 能单测。

/// 字节数 → 人类可读。
///
/// 用二进制单位（KiB/MiB/GiB）而不是十进制，因为缓存大小在配置里就是按 1024 算的，
/// 用户填「8 GB」时界面显示 8.00 GiB 会让他以为程序算错了。
pub fn bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    let n = n as f64;
    if n < KIB {
        return format!("{n:.0} B");
    }
    let units = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n / KIB;
    let mut i = 0;
    while v >= KIB && i < units.len() - 1 {
        v /= KIB;
        i += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", units[i])
    } else if v >= 10.0 {
        format!("{v:.1} {}", units[i])
    } else {
        format!("{v:.2} {}", units[i])
    }
}

/// 字节数 → 「8.00 GB」这种十进制展示（用于和用户在配置里填的数对照）。
pub fn bytes_decimal(n: u64) -> String {
    let n = n as f64;
    const KB: f64 = 1000.0;
    if n < KB {
        return format!("{n:.0} B");
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut v = n / KB;
    let mut i = 0;
    while v >= KB && i < units.len() - 1 {
        v /= KB;
        i += 1;
    }
    format!("{v:.2} {}", units[i])
}

/// 字节/秒 → 「12.3 MiB/s」。
pub fn rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", bytes(bytes_per_sec as u64))
}

/// 秒 → 「2 小时 5 分」/「3 分 12 秒」/「45 秒」。
pub fn duration(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs} 秒");
    }
    let m = secs / 60;
    let s = secs % 60;
    if m < 60 {
        return if s == 0 {
            format!("{m} 分")
        } else {
            format!("{m} 分 {s} 秒")
        };
    }
    let h = m / 60;
    let mm = m % 60;
    if h < 24 {
        return if mm == 0 {
            format!("{h} 小时")
        } else {
            format!("{h} 小时 {mm} 分")
        };
    }
    let d = h / 24;
    let hh = h % 24;
    if hh == 0 {
        format!("{d} 天")
    } else {
        format!("{d} 天 {hh} 小时")
    }
}

/// 百分比（0.0–1.0 → 「87.5%」）。
pub fn percent(ratio: f64) -> String {
    if !ratio.is_finite() {
        return "—".to_string();
    }
    let p = (ratio * 100.0).clamp(0.0, 100.0);
    format!("{p:.1}%")
}

/// GiB 数值 → 字节（配置界面输入框用）。
pub fn gib_to_bytes(gib: f64) -> u64 {
    if !gib.is_finite() || gib <= 0.0 {
        return 0;
    }
    (gib * 1024.0 * 1024.0 * 1024.0) as u64
}

/// 字节 → GiB 数值。
pub fn bytes_to_gib(n: u64) -> f64 {
    n as f64 / (1024.0 * 1024.0 * 1024.0)
}

/// 解析用户输入的字节数。
///
/// 支持：`8`、`8G`、`8GB`、`8 GiB`、`512M`、`1024K`、纯数字（按字节）。
/// 解析失败返回 `None`，由调用方提示。
pub fn parse_size(input: &str) -> Option<u64> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    // 拆成「数字部分」和「单位部分」
    let idx = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(idx);
    let num = num.replace(',', "");
    let value: f64 = num.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let unit = unit.trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let bytes = value * mult;
    if bytes > (u64::MAX as f64) {
        return None;
    }
    Some(bytes as u64)
}

/// 盘符显示：`Some('w')` → `W:`，`None` → `自动`。
pub fn drive_letter(c: Option<char>) -> String {
    match c {
        Some(c) => format!("{}:", c.to_ascii_uppercase()),
        None => "自动".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_small() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1023), "1023 B");
    }

    #[test]
    fn bytes_scales() {
        assert_eq!(bytes(1024), "1.00 KiB");
        assert_eq!(bytes(1536), "1.50 KiB");
        assert_eq!(bytes(10 * 1024), "10.0 KiB");
        assert_eq!(bytes(100 * 1024), "100 KiB");
        assert_eq!(bytes(1024 * 1024), "1.00 MiB");
        assert_eq!(bytes(8 * 1024 * 1024 * 1024), "8.00 GiB");
    }

    #[test]
    fn bytes_huge_does_not_overflow_units() {
        // 16 EiB：超过 PiB 后应停在最后一个单位而不是 panic
        let s = bytes(u64::MAX);
        assert!(s.ends_with("PiB"), "实际：{s}");
    }

    #[test]
    fn rate_formats() {
        assert_eq!(rate(0.0), "0 B/s");
        assert_eq!(rate(-1.0), "0 B/s");
        assert_eq!(rate(12.3 * 1024.0 * 1024.0), "12.3 MiB/s");
    }

    #[test]
    fn duration_formats() {
        assert_eq!(duration(0), "0 秒");
        assert_eq!(duration(59), "59 秒");
        assert_eq!(duration(60), "1 分");
        assert_eq!(duration(61), "1 分 1 秒");
        assert_eq!(duration(3600), "1 小时");
        assert_eq!(duration(3660), "1 小时 1 分");
        assert_eq!(duration(86400), "1 天");
        assert_eq!(duration(90000), "1 天 1 小时");
    }

    #[test]
    fn percent_clamps() {
        assert_eq!(percent(0.0), "0.0%");
        assert_eq!(percent(0.875), "87.5%");
        assert_eq!(percent(1.0), "100.0%");
        assert_eq!(percent(1.5), "100.0%");
        assert_eq!(percent(-0.2), "0.0%");
        assert_eq!(percent(f64::NAN), "—");
    }

    #[test]
    fn gib_roundtrip() {
        assert_eq!(gib_to_bytes(1.0), 1024 * 1024 * 1024);
        assert_eq!(gib_to_bytes(0.0), 0);
        assert_eq!(gib_to_bytes(-1.0), 0);
        assert_eq!(gib_to_bytes(f64::NAN), 0);
        assert!((bytes_to_gib(1024 * 1024 * 1024) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn parse_size_units() {
        assert_eq!(parse_size("1024"), Some(1024));
        assert_eq!(parse_size("1K"), Some(1024));
        assert_eq!(parse_size("1kb"), Some(1024));
        assert_eq!(parse_size("1 KiB"), Some(1024));
        assert_eq!(parse_size("8G"), Some(8 * 1024 * 1024 * 1024));
        assert_eq!(parse_size("8 GB"), Some(8 * 1024 * 1024 * 1024));
        assert_eq!(parse_size("512M"), Some(512 * 1024 * 1024));
        assert_eq!(parse_size("1.5G"), Some(1610612736));
        assert_eq!(parse_size("1,024"), Some(1024));
    }

    #[test]
    fn parse_size_rejects_garbage() {
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("   "), None);
        assert_eq!(parse_size("abc"), None);
        assert_eq!(parse_size("8X"), None);
        assert_eq!(parse_size("-1"), None);
        assert_eq!(parse_size("1e9"), None);
    }

    #[test]
    fn parse_size_zero_ok() {
        assert_eq!(parse_size("0"), Some(0));
    }

    #[test]
    fn drive_letter_display() {
        assert_eq!(drive_letter(Some('w')), "W:");
        assert_eq!(drive_letter(Some('Z')), "Z:");
        assert_eq!(drive_letter(None), "自动");
    }

    #[test]
    fn bytes_decimal_uses_1000() {
        assert_eq!(bytes_decimal(1000), "1.00 KB");
        assert_eq!(bytes_decimal(1_000_000_000), "1.00 GB");
    }
}

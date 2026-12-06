//! GDI 截图，写出 BMP。用于验证界面渲染效果。
//!
//! 用法：
//!   shot <out.bmp>                      全屏
//!   shot <out.bmp> <x> <y> <w> <h>      指定区域
//!   shot <out.bmp> title <窗口标题子串>  窗口区域（外扩 margin）

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, GetDC, GetDIBits, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetSystemMetrics, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, IsWindowVisible, SetForegroundWindow, ShowWindow, SM_CXSCREEN, SM_CYSCREEN,
    SW_RESTORE,
};

/// 按标题（精确匹配）找**可见且足够大**的窗口。
///
/// 不用 `FindWindowW`：同名的隐藏窗口（比如托盘消息窗口、提示条）可能先被匹配到，
/// 它们的 rect 通常是 `-32000,-32000` 或者只有几十像素，截出来毫无意义。
fn find_visible_window(needle: &str) -> windows::core::Result<HWND> {
    struct Ctx {
        needle: String,
        found: Option<HWND>,
    }

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam 是 main 里传入的 &mut Ctx，生命周期覆盖整个 EnumWindows 调用
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };

        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if n <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..n as usize]);
        if title != ctx.needle {
            return BOOL(1);
        }
        // 同名窗口里只要第一个足够大的（主窗口）
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return BOOL(1);
        }
        if rect.right - rect.left < 300 || rect.bottom - rect.top < 200 {
            return BOOL(1);
        }
        ctx.found = Some(hwnd);
        // 返回 FALSE 停止枚举
        BOOL(0)
    }

    let mut ctx = Ctx {
        needle: needle.to_string(),
        found: None,
    };
    // SAFETY: cb 的签名符合 WNDENUMPROC；ctx 在调用期间有效。
    // 注意：回调返回 FALSE（找到后主动停止枚举）会让 EnumWindows 的投影返回 Err，
    // 所以这里**不能**用 `?`，否则「成功找到」反而被当成失败。
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    match ctx.found {
        Some(h) => Ok(h),
        None => Err(windows::core::Error::new(
            windows::core::HRESULT(0x8007_0000u32 as i32),
            format!("找不到可见窗口：{needle}"),
        )),
    }
}

#[repr(C)]
struct FileHeader {
    bf_type: u16,
    bf_size: u32,
    bf_reserved1: u16,
    bf_reserved2: u16,
    bf_off_bits: u32,
}

fn main() -> windows::core::Result<()> {
    let args: Vec<String> = std::env::args().collect();

    // 诊断模式：列出所有可见窗口的标题与尺寸
    if args.get(1).map(|s| s == "list").unwrap_or(false) {
        list_windows();
        return Ok(());
    }

    let path = args.get(1).cloned().unwrap_or_else(|| "shot.bmp".into());
    let mut front_restore: Option<HWND> = None;

    let (mut x, mut y, mut width, mut height) = unsafe {
        (
            0,
            0,
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
        )
    };

    if args.len() >= 6 {
        x = args[2].parse().unwrap();
        y = args[3].parse().unwrap();
        width = args[4].parse().unwrap();
        height = args[5].parse().unwrap();
    } else if args.len() >= 4 && args[2] == "title" {
        let needle = args[3].clone();
        let hwnd = find_visible_window(&needle)?;
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect)? };
        const MARGIN: i32 = 30;
        x = rect.left - MARGIN;
        y = rect.top - MARGIN;
        width = rect.right - rect.left + MARGIN * 2;
        height = rect.bottom - rect.top + MARGIN * 2;
        println!(
            "window rect = ({},{}) {}x{}  -> capture ({},{}) {}x{}",
            rect.left, rect.top,
            rect.right - rect.left, rect.bottom - rect.top,
            x, y, width, height
        );

        // 窗口可能被其他窗口挡住：临时提到前台，截完恢复原前台窗口
        unsafe {
            let previous = GetForegroundWindow();
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
            std::thread::sleep(std::time::Duration::from_millis(900));
            front_restore = Some(previous);
        }
    }

    unsafe {
        let screen = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        SelectObject(mem_dc, bitmap.into());

        BitBlt(mem_dc, 0, 0, width, height, Some(screen), x, y, SRCCOPY)?;

        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                ..Default::default()
            },
            ..Default::default()
        };

        let stride = width as usize * 4;
        let mut pixels = vec![0u8; stride * height as usize];
        GetDIBits(
            mem_dc,
            bitmap,
            0,
            height as u32,
            Some(pixels.as_mut_ptr() as *mut _),
            &mut info,
            DIB_RGB_COLORS,
        );

        // GDI 给出的是 BGRA，PNG 要 RGBA；alpha 直接置 255
        let mut rgba = vec![0u8; stride * height as usize];
        for (src, dst) in pixels.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }

        let file = std::fs::File::create(&path).unwrap();
        let mut encoder = png::Encoder::new(file, width as u32, height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&rgba).unwrap();

        println!("saved {path} ({width}x{height})");

        if let Some(previous) = front_restore {
            let _ = SetForegroundWindow(previous);
        }
    }
    Ok(())
}


/// 诊断：打印所有可见窗口（标题 + 尺寸 + 位置）。
fn list_windows() {
    unsafe extern "system" fn cb(hwnd: HWND, _lparam: LPARAM) -> BOOL {
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if n <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..n as usize]);
        let mut rect = RECT::default();
        let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
        println!(
            "hwnd={:?} [{}x{}] at ({},{})  {:?}",
            hwnd.0,
            rect.right - rect.left,
            rect.bottom - rect.top,
            rect.left,
            rect.top,
            title
        );
        BOOL(1)
    }
    // SAFETY: cb 签名符合 WNDENUMPROC
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(0));
    }
}

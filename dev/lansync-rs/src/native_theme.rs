//! 进程 DPI 感知与逻辑/物理像素换算。
//!
//! 1.0.0 的原生 Win32 自绘界面已换成 WebView2 前端（2026-12-20），原来的
//! 调色板、字体与 GDI 控件绘制代码随原生界面在 2026-12-23 一并清理
//! （历史见 git 与归档 D:\Backup\lan-sync-archive-20261221）；这里只保留
//! 进程启动时的 DPI 感知声明与缩放换算。

#![cfg(windows)]

use std::sync::OnceLock;

use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, LOGPIXELSY};

/// 系统 DPI（96 为 100%）。进程启动时调用 `enable_dpi_awareness` 后取值。
pub fn dpi() -> i32 {
    static VALUE: OnceLock<i32> = OnceLock::new();
    *VALUE.get_or_init(|| {
        // 测试/截图钩子：LANSYNC_DPI=144/192 可模拟高 DPI（仅 debug 构建）。
        #[cfg(debug_assertions)]
        if let Ok(forced) = std::env::var("LANSYNC_DPI") {
            if let Ok(value) = forced.trim().parse::<i32>() {
                return value.max(96);
            }
        }
        let hdc = unsafe { GetDC(std::ptr::null_mut()) };
        if hdc.is_null() {
            return 96;
        }
        let dpi = unsafe { GetDeviceCaps(hdc, LOGPIXELSY as i32) };
        unsafe { ReleaseDC(std::ptr::null_mut(), hdc) };
        dpi.max(96)
    })
}

/// 逻辑像素 → 物理像素。
pub fn px(value: i32) -> i32 {
    ((value as f64) * (dpi() as f64) / 96.0).round() as i32
}

/// 声明系统 DPI 感知，避免 Windows 把窗口位图整体拉伸成马赛克。
/// 必须在创建任何窗口之前调用。
pub fn enable_dpi_awareness() {
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetProcessDPIAware();
    }
}

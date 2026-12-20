//! 原生窗口句柄桥接：托盘唤回窗口、退出时投递 WM_CLOSE。
//!
//! 1.0.0 起主界面是原生 Win32 窗口（`native_ui`），这里只保存句柄，
//! 供托盘菜单、单实例唤回和 /api/window/show 使用。

use std::sync::atomic::{AtomicIsize, Ordering};

static HWND: AtomicIsize = AtomicIsize::new(0);

pub fn register_hwnd(hwnd: isize) {
    HWND.store(hwnd, Ordering::Relaxed);
}

pub fn unregister_hwnd(hwnd: isize) {
    let _ = HWND.compare_exchange(hwnd, 0, Ordering::SeqCst, Ordering::Relaxed);
}

pub fn request_show() -> bool {
    if HWND.load(Ordering::Relaxed) == 0 {
        return false;
    }
    // 轻量模式下 WebView2 可能已被销毁：必须经事件循环重建并唤回，否则只显示空壳。
    // webui::request_show 内部含前台锁解除/最小化还原，代理不可用时直接 ShowWindow。
    crate::webui::request_show()
}

pub fn request_quit() -> bool {
    let hwnd = HWND.load(Ordering::Relaxed);
    if hwnd == 0 {
        return false;
    }
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        PostMessageW(hwnd as _, WM_CLOSE, 0, 0) != 0
    }
}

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
    let hwnd = HWND.load(Ordering::Relaxed);
    if hwnd == 0 {
        return false;
    }
    unsafe {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };
        let hwnd = hwnd as HWND;
        ShowWindow(hwnd, SW_SHOW);
        ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
    }
    true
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

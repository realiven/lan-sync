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
            BringWindowToTop, GetLastActivePopup, IsIconic, IsWindow, IsWindowVisible,
            SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };
        let main = hwnd as HWND;
        if IsWindow(main) == 0 {
            return false;
        }
        // 第二个实例通过 /api/window/show 唤回时，本进程没有前台权限，
        // SetForegroundWindow 经常被系统拒绝。先显式解除前台锁（本进程是
        // 请求方，被唤醒的是同一用户会话里的窗口），失败也不影响后续尝试。
        // ASFW_ANY = -1（windows-sys 未导出该常量）。
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(u32::MAX);
        // 模态弹窗打开时主窗口被禁用，应唤回并激活当前弹窗而不是被禁用的主窗口。
        let popup = GetLastActivePopup(main);
        let target = if !popup.is_null() && popup != main && IsWindowVisible(popup) != 0 {
            popup
        } else {
            main
        };
        // 仅最小化时才 SW_RESTORE，避免把用户最大化的窗口还原成普通尺寸。
        if IsIconic(target) != 0 {
            ShowWindow(target, SW_RESTORE);
        } else {
            ShowWindow(target, SW_SHOW);
        }
        if SetForegroundWindow(target) == 0 {
            // 系统仍拒绝时退一步：至少把窗口提到 Z 序顶部并显示，避免
            // “接口返回成功但窗口藏在其他程序后面”的假成功。
            BringWindowToTop(target);
            ShowWindow(target, SW_SHOW);
        }
        IsWindowVisible(target) != 0
    }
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

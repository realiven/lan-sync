//! Windows 托盘图标与菜单（手写 Win32，无第三方 crate）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::Value;
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DispatchMessageW, GetCursorPos, GetMessageW, LoadCursorW, LoadImageW, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu,
    TranslateMessage, HICON, IDC_ARROW, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, MF_DISABLED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_COMMAND, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

use crate::orchestrator::Orchestrator;

struct TrayContext {
    host: Arc<Orchestrator>,
    url: String,
}

static CONTEXT: Mutex<Option<Arc<TrayContext>>> = Mutex::new(None);
static ICON_PATH: OnceLock<PathBuf> = OnceLock::new();
static ICON_OK: AtomicBool = AtomicBool::new(false);
static ICON_HANDLE: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static UPDATE_CHECKING: AtomicBool = AtomicBool::new(false);
struct CheckingGuard;
impl Drop for CheckingGuard {
    fn drop(&mut self) {
        UPDATE_CHECKING.store(false, Ordering::SeqCst);
    }
}

const MENU_OPEN: u32 = 1001;
const MENU_SYNC: u32 = 1002;
const MENU_EXIT: u32 = 1003;
const MENU_CHECK_UPDATE: u32 = 1004;
const WM_TRAY: u32 = WM_APP + 1;

pub struct TrayHandle {
    hwnd: Arc<AtomicIsize>,
    handle: Option<JoinHandle<()>>,
}

impl TrayHandle {
    pub fn stop(&mut self) {
        // 清理上下文，避免 stop 后仍持有旧 host/url（同进程二次 start 会用旧值）。
        if let Ok(mut g) = CONTEXT.lock() {
            *g = None;
        }
        let hwnd = self.hwnd.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            unsafe {
                use windows_sys::Win32::Foundation::HWND;
                PostMessageW(hwnd as HWND, 0x0010, 0, 0); // WM_CLOSE
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        } else if let Some(handle) = self.handle.take() {
            // 托盘线程在创建窗口前就卡住/超时时，不能无限 join；直接分离线程。
            drop(handle);
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn start(host: Arc<Orchestrator>, url: String, icon_dir: PathBuf) -> Option<TrayHandle> {
    let icon_path = icon_dir.join("lansync-tray.ico");
    if std::fs::write(&icon_path, crate::assets::ICON_ICO).is_err() {
        crate::logging::warn("lansync.tray", "无法写入托盘图标文件");
    }
    if let Ok(mut g) = CONTEXT.lock() {
        *g = Some(Arc::new(TrayContext { host, url }));
    }
    let _ = ICON_PATH.set(icon_path);

    let (tx, rx) = mpsc::sync_channel(1);
    let hwnd_slot = Arc::new(AtomicIsize::new(0));
    let abandoned = Arc::new(AtomicBool::new(false));
    let thread_slot = Arc::clone(&hwnd_slot);
    let thread_abandoned = Arc::clone(&abandoned);
    let handle = std::thread::Builder::new()
        .name("lansync-tray".into())
        .spawn(move || unsafe {
            run_message_loop(thread_slot, tx, thread_abandoned);
        })
        .ok()?;
    let ready = rx.recv_timeout(Duration::from_secs(3)).unwrap_or(false);
    if !ready {
        crate::logging::warn("lansync.tray", "托盘图标创建失败，关窗将直接退出");
        // 通知消息循环线程：启动已放弃，窗口若随后建好应立即销毁退出（防线程泄漏）。
        abandoned.store(true, Ordering::SeqCst);
        // 若线程已经创建了窗口但尚未/无法报告就绪，补发 WM_CLOSE；不 join，
        // 避免线程卡在窗口创建阶段时阻塞启动或退出流程。
        let hwnd = hwnd_slot.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            unsafe {
                use windows_sys::Win32::Foundation::HWND;
                PostMessageW(hwnd as HWND, 0x0010, 0, 0);
            }
        }
        drop(handle);
        return None;
    }
    Some(TrayHandle {
        hwnd: hwnd_slot,
        handle: Some(handle),
    })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide(dst: &mut [u16], text: &str) {
    let values: Vec<u16> = text.encode_utf16().collect();
    let take = values.len().min(dst.len().saturating_sub(1));
    dst[..take].copy_from_slice(&values[..take]);
    if !dst.is_empty() {
        dst[take] = 0;
    }
}

fn tray_context() -> Option<Arc<TrayContext>> {
    CONTEXT.lock().ok().and_then(|g| g.clone())
}

fn open_ui() {
    if !crate::window::request_show() {
        if let Some(context) = tray_context() {
            if context.url.is_empty() {
                crate::logging::warn("lansync.tray", "界面服务未启动，无法打开窗口");
            } else {
                open_url(&context.url);
            }
        }
    }
}

fn sync_now() {
    if let Some(context) = tray_context() {
        context.host.sync_now(None);
    }
}

fn exit_app() {
    // 只投递退出请求并返回：主线程（有窗口时由 WM_CLOSE 唤醒，无窗口时
    // wait_headless 轮询）负责依次停止 web/托盘/同步核心并释放单实例锁。
    // 不能在托盘线程里 sleep 后 process::exit，否则 host.stop() 与锁释放会被跳过。
    if let Some(context) = tray_context() {
        context.host.request_quit();
    }
}

/// 把检查更新结果转成提示文案与消息框图标（MB_ICONINFORMATION / MB_ICONERROR）。
fn update_result_text(info: &Value) -> (String, u32) {
    let available = info.get("available").and_then(|v| v.as_bool()).unwrap_or(false);
    let error = info.get("error").and_then(|v| v.as_str()).unwrap_or("");
    let current = info.get("current").and_then(|v| v.as_str()).unwrap_or("");
    let latest = info.get("latest").and_then(|v| v.as_str()).unwrap_or("");
    if available {
        (format!("发现新版本 v{latest}（当前 v{current}）。\n请打开界面，在「设置 → 检查更新」里下载安装。"), 0x0040)
    } else if !error.is_empty() {
        (format!("检查更新失败：{error}"), 0x0010)
    } else {
        (format!("已是最新版本 v{current}。"), 0x0040)
    }
}

fn check_update() {
    let Some(context) = tray_context() else {
        return;
    };
    // 检查更新要走网络（最长约 10 秒），放到独立线程，不卡住托盘消息循环。
    if UPDATE_CHECKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let host = Arc::clone(&context.host);
    let _ = std::thread::Builder::new()
        .name("lansync-tray-update".into())
        .spawn(move || {
            let _guard = CheckingGuard;
            let info = host.check_update_with(true, None);
            let (body, icon) = update_result_text(&info);
            crate::logging::info("lansync.tray", &format!("托盘检查更新：{body}"));
            if host.should_quit() {
                return;
            }
            unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW;
                // 无父窗口：提示框居中于屏幕，不会贴到 0×0 的托盘隐藏窗口左上角。
                // MB_OK | MB_SETFOREGROUND | icon
                let flags = 0x0000u32 | 0x10000u32 | icon;
                MessageBoxW(std::ptr::null_mut(), wide(&body).as_ptr(), wide("LanSync 检查更新").as_ptr(), flags);
            }
        });
}

fn open_url(url: &str) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let operation = wide("open");
    let file = wide(url);
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn handle_menu(id: u32) {
    match id {
        MENU_OPEN => open_ui(),
        MENU_SYNC => sync_now(),
        MENU_CHECK_UPDATE => check_update(),
        MENU_EXIT => exit_app(),
        _ => {}
    }
}

unsafe fn build_menu() -> windows_sys::Win32::UI::WindowsAndMessaging::HMENU {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return menu;
    }
    let title = wide("LanSync 局域网文件夹同步");
    AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, title.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let open = wide("打开界面");
    let sync = wide("立即同步");
    let check = wide("检查更新");
    let exit = wide("退出 LanSync");
    AppendMenuW(menu, MF_STRING, MENU_OPEN as usize, open.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_SYNC as usize, sync.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_CHECK_UPDATE as usize, check.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, MENU_EXIT as usize, exit.as_ptr());
    menu
}

unsafe fn show_menu(hwnd: windows_sys::Win32::Foundation::HWND) {
    let menu = build_menu();
    if menu.is_null() {
        return;
    }
    let mut point: POINT = std::mem::zeroed();
    GetCursorPos(&mut point);
    SetForegroundWindow(hwnd);
    let command = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
        point.x,
        point.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    if command != 0 {
        handle_menu(command as u32);
    }
}

unsafe fn remove_icon(hwnd: windows_sys::Win32::Foundation::HWND) {
    let mut data: NOTIFYICONDATAW = std::mem::zeroed();
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = 1;
    Shell_NotifyIconW(NIM_DELETE, &data);
    ICON_OK.store(false, Ordering::Relaxed);
}

unsafe fn add_icon(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    let icon = ICON_HANDLE.load(Ordering::SeqCst) as HICON;
    if icon.is_null() {
        return false;
    }
    let mut data: NOTIFYICONDATAW = std::mem::zeroed();
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = 1;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = icon;
    copy_wide(&mut data.szTip, "LanSync 局域网文件夹同步");
    let ok = Shell_NotifyIconW(NIM_ADD, &data) != 0;
    ICON_OK.store(ok, Ordering::Relaxed);
    ok
}

unsafe extern "system" fn wnd_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_created = TASKBAR_CREATED.load(Ordering::Relaxed);
    if taskbar_created != 0 && msg == taskbar_created {
        // 资源管理器重启后旧的托盘图标已失效，需重新向新的任务栏注册。
        add_icon(hwnd);
        return 0;
    }
    match msg {
        WM_TRAY => {
            let event = lparam as u32;
            if event == WM_LBUTTONUP {
                open_ui();
            } else if event == WM_RBUTTONUP {
                show_menu(hwnd);
            }
            0
        }
        WM_COMMAND => {
            handle_menu((wparam & 0xffff) as u32);
            0
        }
        WM_DESTROY => {
            remove_icon(hwnd);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn run_message_loop(
    hwnd_slot: Arc<AtomicIsize>,
    ready: mpsc::SyncSender<bool>,
    abandoned: Arc<AtomicBool>,
) {
    let instance = GetModuleHandleW(std::ptr::null());
    TASKBAR_CREATED.store(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), Ordering::SeqCst);
    let class_name = wide("LanSyncTrayWindow");
    let mut window_class: WNDCLASSW = std::mem::zeroed();
    window_class.lpfnWndProc = Some(wnd_proc);
    window_class.hInstance = instance;
    window_class.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
    window_class.lpszClassName = class_name.as_ptr();
    RegisterClassW(&window_class);
    let title = wide("LanSync");
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPED,
        0,
        0,
        0,
        0,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null_mut(),
    );
    if hwnd.is_null() {
        let _ = ready.send(false);
        return;
    }
    // 启动方已超时放弃：直接销毁窗口退出，避免消息循环线程泄漏。
    if abandoned.load(Ordering::SeqCst) {
        let _ = ready.send(false);
        let _ = windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        return;
    }
    hwnd_slot.store(hwnd as isize, Ordering::SeqCst);

    let mut icon = std::ptr::null_mut();
    let mut icon_owned = false;
    if let Some(path) = ICON_PATH.get() {
        let wide_path = wide(&path.to_string_lossy());
        icon = LoadImageW(
            std::ptr::null_mut(),
            wide_path.as_ptr(),
            IMAGE_ICON,
            0,
            0,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        ) as windows_sys::Win32::UI::WindowsAndMessaging::HICON;
        icon_owned = !icon.is_null();
    }
    if icon.is_null() {
        // LoadIconW 返回系统共享图标，不能 DestroyIcon。
        icon = windows_sys::Win32::UI::WindowsAndMessaging::LoadIconW(
            std::ptr::null_mut(),
            windows_sys::Win32::UI::WindowsAndMessaging::IDI_APPLICATION,
        );
        icon_owned = false;
    }
    ICON_HANDLE.store(icon as isize, Ordering::SeqCst);

    let ok = add_icon(hwnd);
    let _ = ready.send(ok);
    if !ok {
        let _ = PostMessageW(hwnd, 0x0010, 0, 0);
    }

    let mut message: MSG = std::mem::zeroed();
    while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }
    remove_icon(hwnd);
    ICON_HANDLE.store(0, Ordering::SeqCst);
    if icon_owned && !icon.is_null() {
        DestroyIcon(icon);
    }
    hwnd_slot.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tray_update_result_text_covers_all_states() {
        let (body, icon) = update_result_text(&json!({
            "available": false, "current": "1.0.3", "error": ""
        }));
        assert_eq!(body, "已是最新版本 v1.0.3。");
        assert_eq!(icon, 0x0040);

        let (body, icon) = update_result_text(&json!({
            "available": true, "current": "1.0.3", "latest": "1.0.4", "error": ""
        }));
        assert!(body.contains("发现新版本 v1.0.4"));
        assert!(body.contains("设置 → 检查更新"));
        assert_eq!(icon, 0x0040);

        let (body, icon) = update_result_text(&json!({
            "available": false, "current": "1.0.3", "error": "网络超时"
        }));
        assert_eq!(body, "检查更新失败：网络超时");
        assert_eq!(icon, 0x0010);
    }

    #[test]
    fn tray_menu_has_check_update_entry() {
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                DestroyMenu, GetMenuStringW, MF_BYCOMMAND,
            };
            let menu = build_menu();
            assert!(!menu.is_null());
            let mut buf = [0u16; 64];
            for (id, expected) in [
                (MENU_OPEN, "打开界面"),
                (MENU_SYNC, "立即同步"),
                (MENU_CHECK_UPDATE, "检查更新"),
                (MENU_EXIT, "退出 LanSync"),
            ] {
                let n = GetMenuStringW(menu, id, buf.as_mut_ptr(), buf.len() as i32, MF_BYCOMMAND);
                assert!(n > 0, "菜单项 {id} 不存在");
                assert_eq!(String::from_utf16_lossy(&buf[..n as usize]), expected);
            }
            DestroyMenu(menu);
        }
    }
}
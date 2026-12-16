//! Windows 托盘图标与菜单（手写 Win32，无第三方 crate）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DispatchMessageW, GetCursorPos, GetMessageW, LoadCursorW, LoadImageW, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
    IDC_ARROW, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, MF_DISABLED, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_DESTROY,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

use crate::orchestrator::Orchestrator;

struct TrayContext {
    host: Arc<Orchestrator>,
    url: String,
}

static CONTEXT: OnceLock<Arc<TrayContext>> = OnceLock::new();
static ICON_PATH: OnceLock<PathBuf> = OnceLock::new();
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static ICON_OK: AtomicBool = AtomicBool::new(false);

const MENU_OPEN: u32 = 1001;
const MENU_SYNC: u32 = 1002;
const MENU_EXIT: u32 = 1003;
const WM_TRAY: u32 = WM_APP + 1;

pub struct TrayHandle {
    hwnd: Arc<AtomicIsize>,
    handle: Option<JoinHandle<()>>,
}

impl TrayHandle {
    pub fn stop(&mut self) {
        let hwnd = self.hwnd.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            unsafe {
                use windows_sys::Win32::Foundation::HWND;
                PostMessageW(hwnd as HWND, 0x0010, 0, 0); // WM_CLOSE
            }
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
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
    let _ = CONTEXT.set(Arc::new(TrayContext { host, url }));
    let _ = ICON_PATH.set(icon_path);

    let (tx, rx) = mpsc::sync_channel(1);
    let hwnd_slot = Arc::new(AtomicIsize::new(0));
    let thread_slot = Arc::clone(&hwnd_slot);
    let handle = std::thread::Builder::new()
        .name("lansync-tray".into())
        .spawn(move || unsafe {
            run_message_loop(thread_slot, tx);
        })
        .ok()?;
    let ready = rx.recv_timeout(Duration::from_secs(3)).unwrap_or(false);
    if !ready {
        crate::logging::warn("lansync.tray", "托盘图标创建失败，关窗将直接退出");
        let mut handle = TrayHandle {
            hwnd: hwnd_slot,
            handle: Some(handle),
        };
        handle.stop();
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

fn open_ui() {
    if !crate::window::request_show() {
        if let Some(context) = CONTEXT.get() {
            open_url(&context.url);
        }
    }
}

fn sync_now() {
    if let Some(context) = CONTEXT.get() {
        context.host.sync_now(None);
    }
}

fn exit_app() {
    if let Some(context) = CONTEXT.get() {
        context.host.request_quit();
    }
    if !crate::window::request_quit() {
        // 没有内嵌窗口：主线程正在 wait_headless 里等这个标志，会自己走完
        // web/tray/host 停止与单实例锁释放。先给它时间收尾，只有卡住才硬退出，
        // 避免丢状态或把 lansync.lock 留在占用状态。
        std::thread::sleep(std::time::Duration::from_millis(2000));
        std::process::exit(0);
    }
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
        MENU_EXIT => exit_app(),
        _ => {}
    }
}

unsafe fn show_menu(hwnd: windows_sys::Win32::Foundation::HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let title = wide("LanSync 局域网文件夹同步");
    AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, title.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let open = wide("打开界面");
    let sync = wide("立即同步");
    let exit = wide("退出 LanSync");
    AppendMenuW(menu, MF_STRING, MENU_OPEN as usize, open.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_SYNC as usize, sync.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, MENU_EXIT as usize, exit.as_ptr());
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

unsafe extern "system" fn wnd_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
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

unsafe fn run_message_loop(hwnd_slot: Arc<AtomicIsize>, ready: mpsc::SyncSender<bool>) {
    let instance = GetModuleHandleW(std::ptr::null());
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
    hwnd_slot.store(hwnd as isize, Ordering::SeqCst);
    TRAY_HWND.store(hwnd as isize, Ordering::SeqCst);

    let mut icon = std::ptr::null_mut();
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
    }
    if icon.is_null() {
        icon = windows_sys::Win32::UI::WindowsAndMessaging::LoadIconW(
            std::ptr::null_mut(),
            windows_sys::Win32::UI::WindowsAndMessaging::IDI_APPLICATION,
        );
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
    if !icon.is_null() {
        DestroyIcon(icon);
    }
    hwnd_slot.store(0, Ordering::SeqCst);
    TRAY_HWND.store(0, Ordering::SeqCst);
}
//! 更新窗口（原生）：检查更新、显示可用版本、启动更新并实时显示进度。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::orchestrator::Orchestrator;

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::native_theme::{self as theme, ButtonKind};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WS_MAXIMIZEBOX, WS_THICKFRAME,
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect,
        GetWindowLongPtrW, KillTimer, LoadCursorW, PostQuitMessage, RegisterClassW,
        SendMessageW,
        SetTimer, SetWindowLongPtrW, SetWindowTextW, ShowWindow, CREATESTRUCTW,
        GWLP_USERDATA, IDC_ARROW, SW_SHOW, WM_COMMAND,
        WM_CREATE, WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSW,
        WS_OVERLAPPEDWINDOW,
    };

    const CLASS_NAME: &str = "LanSyncUpdate";
    const CLIENT_W: i32 = 640;
    const CLIENT_H: i32 = 480;
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    const TIMER: usize = 1;
    const WM_CHECK_DONE: u32 = 0x8001;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn set_text(hwnd: HWND, text: &str) {
        let wide = wide(text);
        unsafe { SetWindowTextW(hwnd, wide.as_ptr()) };
    }
    fn place(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
        unsafe { theme::place(hwnd, x, y, w, h) };
    }

    /// 更新说明/进度文本：换内容后滚回顶部，避免沿用上次滚动位置。
    fn set_details(ctx: &Ctx, text: &str) {
        set_text(ctx.details, text);
        unsafe {
            SendMessageW(ctx.details, 0x00B1, 0, 0); // EM_SETSEL 光标移到开头
            SendMessageW(ctx.details, 0x00B7, 0, 0); // EM_SCROLLCARET
        }
    }

    fn paint(hwnd: HWND) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let (content_w, content_h) = theme::scroll_content_size(hwnd, rc.right, rc.bottom);
            let saved = theme::scroll_paint_begin(hwnd, hdc);
            theme::paint_dialog_shell(
                hdc,
                content_w,
                content_h,
                "软件更新",
                "检查并安装新版本，下载后自动校验 SHA-256",
            );
            theme::draw_input_frame(hdc, 24, 132, 592, 270);
            theme::draw_divider(hdc, 0, 418, CLIENT_W);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            EndPaint(hwnd, &ps);
        }
    }

    struct Ctx {
        host: Arc<Orchestrator>,
        hwnd: HWND,
        status: HWND,
        details: HWND,
        result: Arc<Mutex<Option<Value>>>,
        timer_on: bool,
    }

    fn show_info(ctx: &Ctx, info: &Value) {
        let available = info.get("available").and_then(|v| v.as_bool()) == Some(true);
        let latest = info.get("latest").and_then(|v| v.as_str()).unwrap_or("");
        let error = info.get("error").and_then(|v| v.as_str()).unwrap_or("");
        let known = info.get("available").is_some()
            || info.get("latest").is_some()
            || !error.is_empty();
        if !known {
            set_text(ctx.status, "尚未检查更新，点「检查更新」获取最新版本信息。");
            set_details(
                ctx,
                &format!(
                    "当前版本：v{}\r\n\r\n点「检查更新」后会显示最新版本与更新说明。",
                    crate::VERSION
                ),
            );
            unsafe { theme::enable_control(ctx.hwnd, 2601, true) };
            unsafe { theme::enable_control(ctx.hwnd, 2602, false) };
            return;
        }
        if available {
            set_text(
                ctx.status,
                &format!("发现新版本 v{latest}（当前 v{}），点「立即更新」。", crate::VERSION),
            );
        } else if !error.is_empty() {
            set_text(ctx.status, &format!("检查更新失败：{error}"));
        } else {
            set_text(ctx.status, &format!("已是最新版本 v{}。", crate::VERSION));
        }
        let notes = info
            .get("notes")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .unwrap_or("（没有更新说明）");
        set_details(ctx, &format!("当前版本：v{}\r\n最新版本：v{}\r\n\r\n{}", crate::VERSION, if latest.is_empty() { crate::VERSION } else { latest }, notes));
        unsafe { theme::enable_control(ctx.hwnd, 2601, true) };
        unsafe { theme::enable_control(ctx.hwnd, 2602, available) };
    }

    fn check(ctx: &mut Ctx) {
        set_text(ctx.status, "正在检查更新…");
        set_details(ctx, "正在检查更新，请稍候…");
        unsafe { theme::enable_control(ctx.hwnd, 2601, false) };
        unsafe { theme::enable_control(ctx.hwnd, 2602, false) };
        let host = Arc::clone(&ctx.host);
        let result = Arc::clone(&ctx.result);
        let hwnd = ctx.hwnd as isize;
        std::thread::spawn(move || {
            let info = host.check_update(true);
            *result.lock().unwrap() = Some(info);
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    hwnd as _,
                    WM_CHECK_DONE,
                    0,
                    0,
                );
            }
        });
    }

    fn apply(ctx: &mut Ctx) {
        unsafe { theme::enable_control(ctx.hwnd, 2601, false) };
        unsafe { theme::enable_control(ctx.hwnd, 2602, false) };
        match ctx.host.apply_update() {
            Ok(_) => {
                set_text(ctx.status, "正在下载更新…");
                // 上一次失败会停掉轮询定时器；再次开始更新时必须重新开启，
                // 否则界面会永远停在「正在下载更新…」看不到进度和结果。
                ctx.start_timer();
            }
            Err(err) => {
                set_text(ctx.status, &format!("无法更新：{err}"));
                unsafe { theme::enable_control(ctx.hwnd, 2601, true) };
                unsafe { theme::enable_control(ctx.hwnd, 2602, true) };
            }
        }
    }

    fn poll_job(ctx: &mut Ctx) {
        let state = ctx.host.snapshot();
        let job = state.get("update_job").cloned().unwrap_or_default();
        if job.as_object().map(|o| o.is_empty()).unwrap_or(true) {
            return;
        }
        let running = job.get("running").and_then(|v| v.as_bool()) == Some(true);
        let phase = job.get("phase").and_then(|v| v.as_str()).unwrap_or("");
        let percent = job.get("percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let ok = job.get("ok").and_then(|v| v.as_bool());
        let error = job.get("error").and_then(|v| v.as_str()).unwrap_or("");
        if running {
            unsafe { theme::enable_control(ctx.hwnd, 2601, false) };
            unsafe { theme::enable_control(ctx.hwnd, 2602, false) };
            set_text(ctx.status, &format!("{phase} · {percent:.0}%"));
        } else if ok == Some(true) {
            set_text(ctx.status, "更新完成，程序正在重启。");
            ctx.stop_timer();
        } else if !error.is_empty() {
            set_text(ctx.status, &format!("更新失败：{error}"));
            unsafe { theme::enable_control(ctx.hwnd, 2601, true) };
            unsafe { theme::enable_control(ctx.hwnd, 2602, false) };
            ctx.stop_timer();
        } else {
            set_text(ctx.status, "更新状态未知，请重试或查看日志。");
            unsafe { theme::enable_control(ctx.hwnd, 2601, true) };
            unsafe { theme::enable_control(ctx.hwnd, 2602, false) };
            ctx.stop_timer();
        }
    }

    impl Ctx {
        fn start_timer(&mut self) {
            if !self.timer_on {
                unsafe { SetTimer(self.hwnd, TIMER, 500, None) };
                self.timer_on = true;
            }
        }
        fn stop_timer(&mut self) {
            if self.timer_on {
                unsafe { KillTimer(self.hwnd, TIMER) };
                self.timer_on = false;
            }
        }
    }

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_CREATE {
            let create = l as *const CREATESTRUCTW;
            let ptr = (*create).lpCreateParams as *mut Ctx;
            if ptr.is_null() {
                return -1;
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            (*ptr).hwnd = hwnd;
            theme::apply_dialog(hwnd);
            return 0;
        }
        if let Some(result) = theme::handle_common(hwnd, msg, w, l) {
            return result;
        }
        if msg == WM_PAINT {
            paint(hwnd);
            return 0;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Ctx;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, msg, w, l) };
        }
        let ctx = &mut *ptr;
        match msg {
            WM_COMMAND => {
                match w & 0xffff {
                    2601 => check(ctx),
                    2602 => apply(ctx),
                    2603 => {
                        unsafe { DestroyWindow(hwnd) };
                    }
                    _ => {}
                }
                0
            }
            WM_TIMER if w == TIMER => {
                poll_job(ctx);
                0
            }
            WM_CHECK_DONE => {
                let info = ctx.result.lock().unwrap().clone().unwrap_or_default();
                if info.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                    set_text(ctx.status, "检查更新失败：没有返回结果。");
                    unsafe { theme::enable_control(ctx.hwnd, 2601, true) };
                    unsafe { theme::enable_control(ctx.hwnd, 2602, false) };
                } else {
                    show_info(ctx, &info);
                }
                0
            }
            WM_DESTROY => {
                ctx.stop_timer();
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
        }
    }

    pub(super) fn run(host: Arc<Orchestrator>, parent: HWND) -> bool {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide(CLASS_NAME);
            if !REGISTERED.swap(true, Ordering::SeqCst) {
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: instance,
                    hIcon: std::ptr::null_mut(),
                    hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                    hbrBackground: std::ptr::null_mut(),
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class.as_ptr(),
                };
                RegisterClassW(&wc);
            }
            let mut ctx = Box::new(Ctx {
                host,
                hwnd: std::ptr::null_mut(),
                status: std::ptr::null_mut(),
                details: std::ptr::null_mut(),
                result: Arc::new(Mutex::new(None)),
                timer_on: false,
            });
            let ptr = &mut *ctx as *mut Ctx;
            let title = wide("LanSync 更新");
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX,
                0,
                0,
                theme::px(640),
                theme::px(480),
                parent,
                std::ptr::null_mut(),
                instance,
                ptr as *const core::ffi::c_void,
            );
            if hwnd.is_null() {
                return false;
            }
            theme::fit_client_size(hwnd, CLIENT_W, CLIENT_H);
            theme::center_window(hwnd, parent);
            ctx.status = theme::create_label(hwnd, "");
            place(ctx.status, 24, 84, 592, 40);
            ctx.details = theme::create_input(hwnd, "", true);
            SendMessageW(ctx.details, 0x00CF, 1, 0); // EM_SETREADONLY
            theme::place_multiline_input(ctx.details, 24, 132, 592, 270);
            theme::create_button(hwnd, "检查更新", 304, 432, 104, 32, 2601, ButtonKind::Secondary);
            theme::create_button(hwnd, "立即更新", 416, 432, 104, 32, 2602, ButtonKind::Primary);
            theme::create_button(hwnd, "关闭", 528, 432, 88, 32, 2603, ButtonKind::Secondary);
            show_info(
                &ctx,
                &ctx.host
                    .snapshot()
                    .get("update")
                    .cloned()
                    .unwrap_or_default(),
            );
            ctx.start_timer();
            ShowWindow(hwnd, SW_SHOW);
            theme::focus_control_id(hwnd, 2601);
            theme::run_modal_loop(hwnd, parent, 2601);
            drop(ctx);
            true
        }
    }
}

pub fn run(host: Arc<Orchestrator>, parent: isize) -> bool {
    #[cfg(windows)]
    {
        return imp::run(host, parent as _);
    }
    #[cfg(not(windows))]
    {
        let _ = (host, parent);
        false
    }
}
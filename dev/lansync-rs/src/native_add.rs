//! 「添加共享文件夹」原生对话框：名称 + 路径 + 系统目录选择。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::orchestrator::Orchestrator;

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::native_theme::{self as theme, ButtonKind};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS,
        BROWSEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowLongPtrW,
        LoadCursorW, MessageBoxW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW,
        SetWindowTextW, ShowWindow, CREATESTRUCTW, GWLP_USERDATA, IDC_ARROW, MB_ICONINFORMATION,
        MB_ICONWARNING, MB_OK, SW_SHOW, WM_COMMAND, WM_CREATE, WM_DESTROY, WM_PAINT, WNDCLASSW,
        WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_THICKFRAME,
    };

    const CLASS_NAME: &str = "LanSyncAddFolder";
    const CLIENT_W: i32 = 600;
    const CLIENT_H: i32 = 236;
    const FIELD_H: i32 = 34;
    static REGISTERED: AtomicBool = AtomicBool::new(false);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn set_text(hwnd: HWND, text: &str) {
        let wide = wide(text);
        unsafe { SetWindowTextW(hwnd, wide.as_ptr()) };
    }

    fn text_of(hwnd: HWND) -> String {
        unsafe { theme::text_of(hwnd) }
    }

    fn message(parent: HWND, title: &str, body: &str, warning: bool) {
        let title = wide(title);
        let body = wide(body);
        let flags = if warning {
            MB_OK | MB_ICONWARNING
        } else {
            MB_OK | MB_ICONINFORMATION
        };
        unsafe { MessageBoxW(parent, body.as_ptr(), title.as_ptr(), flags) };
    }

    struct AddFolder {
        host: Arc<Orchestrator>,
        hwnd: HWND,
        name: HWND,
        path: HWND,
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
                "添加共享文件夹",
                "输入或选择本地文件夹路径，添加后可在「文件夹管理」授权给其他设备",
            );
            let p = theme::palette();
            let body = theme::ui_fonts().body;
            let line = theme::DT_LEFT | theme::DT_VCENTER | theme::DT_SINGLELINE;
            theme::draw_text(hdc, "显示名称", 24, 84, 90, FIELD_H, p.muted, body, line);
            theme::draw_text(hdc, "文件夹路径", 24, 128, 90, FIELD_H, p.muted, body, line);
            theme::draw_input_frame(hdc, 124, 84, 452, FIELD_H);
            theme::draw_input_frame(hdc, 124, 128, 352, FIELD_H);
            theme::draw_divider(hdc, 0, 176, CLIENT_W);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            EndPaint(hwnd, &ps);
        }
    }

    fn browse(ctx: &AddFolder) {
        let mut display = [0u16; 1024];
        let title = wide("选择要共享的文件夹");
        let mut info = BROWSEINFOW {
            hwndOwner: ctx.hwnd,
            pidlRoot: std::ptr::null_mut(),
            pszDisplayName: display.as_mut_ptr(),
            lpszTitle: title.as_ptr(),
            ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
            lpfn: None,
            lParam: 0,
            iImage: 0,
        };
        let pidl = unsafe { SHBrowseForFolderW(&mut info) };
        if pidl.is_null() {
            return;
        }
        let mut path = [0u16; 32768];
        let ok = unsafe { SHGetPathFromIDListW(pidl, path.as_mut_ptr()) };
        unsafe { CoTaskMemFree(pidl as *const core::ffi::c_void) };
        if ok != 0 {
            let text = String::from_utf16_lossy(&path);
            let text = text.trim_end_matches('\0');
            let old_path = text_of(ctx.path);
            let old_auto = std::path::Path::new(old_path.trim())
                .file_name()
                .map(|base| base.to_string_lossy().into_owned());
            let current_name = text_of(ctx.name);
            let current = current_name.trim();
            let should_fill_name = current.is_empty()
                || old_auto.as_deref().map(|auto| auto == current).unwrap_or(false);
            set_text(ctx.path, text);
            if should_fill_name {
                if let Some(base) = std::path::Path::new(text).file_name() {
                    set_text(ctx.name, &base.to_string_lossy());
                }
            }
        }
    }

    fn save(ctx: &AddFolder) {
        let raw_path = text_of(ctx.path);
        // 资源管理器「复制文件地址」会带一对双引号，直接粘贴时先去掉。
        let path = raw_path.trim().trim_matches('"').trim().to_string();
        if path.is_empty() {
            message(ctx.hwnd, "添加文件夹", "请选择或填写文件夹路径。", true);
            unsafe { theme::focus_control(ctx.path) };
            return;
        }
        let name = text_of(ctx.name);
        let name = name.trim();
        let name = if name.is_empty() { None } else { Some(name) };
        match ctx.host.add_folder(&path, name, None) {
            Ok(_) => {
                unsafe { DestroyWindow(ctx.hwnd) };
            }
            Err(err) => message(ctx.hwnd, "添加失败", &format!("{err}"), true),
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_CREATE {
            let create = lparam as *const CREATESTRUCTW;
            let ptr = (*create).lpCreateParams as *mut AddFolder;
            if ptr.is_null() {
                return -1;
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            (*ptr).hwnd = hwnd;
            theme::apply_dialog(hwnd);
            return 0;
        }
        if let Some(result) = theme::handle_common(hwnd, message, wparam, lparam) {
            return result;
        }
        if message == WM_PAINT {
            paint(hwnd);
            return 0;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AddFolder;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        let ctx = &mut *ptr;
        match message {
            WM_COMMAND => {
                match wparam & 0xffff {
                    2201 => save(ctx),
                    2202 => {
                        unsafe { DestroyWindow(hwnd) };
                    }
                    2203 => browse(ctx),
                    2204 => theme::focus_control(ctx.path),
                    _ => {}
                }
                0
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        }
    }

    pub(super) fn run(host: Arc<Orchestrator>, parent: HWND) -> bool {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide(CLASS_NAME);
            if !REGISTERED.swap(true, Ordering::SeqCst) {
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(wnd_proc),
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
            let mut ctx = Box::new(AddFolder {
                host,
                hwnd: std::ptr::null_mut(),
                name: std::ptr::null_mut(),
                path: std::ptr::null_mut(),
            });
            let ptr = &mut *ctx as *mut AddFolder;
            let title = wide("添加共享文件夹");
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX & !WS_MINIMIZEBOX,
                0,
                0,
                theme::px(620),
                theme::px(230),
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
            ctx.name = theme::create_input(hwnd, "", false);
            theme::set_cue(ctx.name, "可选，默认取文件夹名");
            theme::set_max_len(ctx.name, 32);
            // 名称框按 Enter 跳到路径框，避免没填路径就触发保存报错。
            theme::bind_enter(ctx.name, 2204);
            theme::place_input(ctx.name, 124, 84, 452, FIELD_H);
            ctx.path = theme::create_input(hwnd, "", false);
            theme::set_cue(ctx.path, "选择或粘贴本地文件夹路径");
            theme::set_max_len(ctx.path, 1024);
            theme::place_input(ctx.path, 124, 128, 352, FIELD_H);
            theme::create_button(hwnd, "浏览…", 486, 128, 90, FIELD_H, 2203, ButtonKind::Secondary);
            theme::create_button(hwnd, "添加", 392, 188, 88, 32, 2201, ButtonKind::Primary);
            theme::create_button(hwnd, "取消", 488, 188, 88, 32, 2202, ButtonKind::Secondary);
            ShowWindow(hwnd, SW_SHOW);
            theme::focus_control(ctx.name);
            theme::run_modal_loop(hwnd, parent, 2201);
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

//! 「添加共享文件夹」原生对话框：名称 + 路径 + 系统目录选择。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::orchestrator::Orchestrator;

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::native_theme::{self as theme, ButtonKind};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{BeginPaint, PAINTSTRUCT};
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        DragAcceptFiles, DragFinish, DragQueryFileW, SHAutoComplete, SHBrowseForFolderW,
        SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, HDROP,
        SHACF_FILESYSTEM,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        GetClientRect, GetCursorPos, GetWindowLongPtrW, LoadCursorW, PostQuitMessage,
        RegisterClassW, SetWindowLongPtrW, TrackPopupMenu, MF_STRING, TPM_LEFTALIGN, TPM_RETURNCMD,
        TPM_TOPALIGN,
        SetWindowTextW, ShowWindow, CREATESTRUCTW, GWLP_USERDATA, IDC_ARROW, SW_HIDE, SW_SHOW, WM_COMMAND, WM_CREATE, WM_DESTROY, WM_PAINT,
        WNDCLASSW,
        WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW,
    };

    const CLASS_NAME: &str = "LanSyncAddFolder";
    const CLIENT_W: i32 = 640;
    const CLIENT_H: i32 = 300;
    const FIELD_H: i32 = 34;
    const WM_DROPFILES: u32 = 0x0233;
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
        unsafe {
            theme::message_box(
                parent,
                title,
                body,
                if warning {
                    theme::MsgBoxKind::Warning
                } else {
                    theme::MsgBoxKind::Info
                },
            );
        }
    }

    struct AddFolder {
        host: Arc<Orchestrator>,
        hwnd: HWND,
        name: HWND,
        path: HWND,
        hint: HWND,
        summary: HWND,
        /// 本次弹窗内已成功添加的文件夹（支持连续添加多个）。
        added: Vec<String>,
        /// 路径框内容签名：变化时刷新即时校验提示。
        last_path: String,
    }

    /// 去掉粘贴路径常见的引号/首尾空白。
    fn clean_path(raw: &str) -> String {
        raw.trim().trim_matches('"').trim().to_string()
    }

    /// 中间省略长路径，保留盘符开头和最后两级，便于确认选对了目录。
    fn shorten_path(path: &str, max_chars: usize) -> String {
        let count = path.chars().count();
        if count <= max_chars || max_chars < 8 {
            return path.to_string();
        }
        let head = (max_chars - 1) / 2;
        let tail = max_chars - 1 - head;
        let mut out: String = path.chars().take(head).collect();
        out.push('…');
        out.extend(path.chars().skip(count - tail));
        out
    }

    /// 路径实时校验结果：(提示文字, 是否错误)。
    fn path_hint(path: &str) -> (String, bool) {
        if path.is_empty() {
            return ("支持直接拖入文件夹，可连续添加多个".to_string(), false);
        }
        if !path.contains(['\\', '/']) && path.len() <= 2 {
            return ("路径不完整，请继续输入或点「浏览…」".to_string(), false);
        }
        let p = std::path::Path::new(path);
        if p.is_dir() {
            (format!("路径可用 · {}", shorten_path(path, 72)), false)
        } else if p.exists() {
            ("这是一个文件，需要选择文件夹".to_string(), true)
        } else {
            (format!("路径不存在（可先输入，添加时会自动创建）· {}", shorten_path(path, 60)), true)
        }
    }

    fn refresh_hint(ctx: &mut AddFolder) {
        let path = clean_path(&text_of(ctx.path));
        if path == ctx.last_path {
            return;
        }
        ctx.last_path = path.clone();
        let (text, error) = path_hint(&path);
        set_text(ctx.hint, &text);
        unsafe { crate::native_theme::set_label_danger(ctx.hint, error) };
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
                "新增共享文件夹",
                "输入或选择本地文件夹路径，添加后可在「文件夹管理」授权给其他设备",
            );
            let p = theme::palette();
            let body = theme::ui_fonts().body;
            let small = theme::ui_fonts().small;
            let line = theme::DT_LEFT | theme::DT_VCENTER | theme::DT_SINGLELINE;
            theme::draw_text(hdc, "显示名称", 24, 84, 90, FIELD_H, p.muted, body, line);
            theme::draw_text(hdc, "文件夹路径", 24, 126, 90, FIELD_H, p.muted, body, line);
            // 两个输入框等宽（480），与「浏览…」左右分列，长路径可见范围更大。
            theme::draw_input_frame(hdc, 124, 84, 480, FIELD_H);
            theme::draw_input_frame(hdc, 124, 126, 330, FIELD_H);
            theme::draw_divider(hdc, 0, 236, CLIENT_W);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            let _ = small;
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

    /// 「最近目录」：列出当前已共享文件夹的路径供快速填入（相当于最近使用目录）。
    fn recent_menu(ctx: &AddFolder) {
        let state = ctx.host.snapshot();
        let mut paths: Vec<String> = Vec::new();
        if let Some(folders) = state.get("folders").and_then(|v| v.as_array()) {
            for folder in folders {
                if let Some(path) = folder.get("path").and_then(|v| v.as_str()) {
                    if !path.is_empty() && !paths.iter().any(|p| p == path) {
                        paths.push(path.to_string());
                    }
                }
            }
        }
        if paths.is_empty() {
            return;
        }
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            for (idx, path) in paths.iter().take(12).enumerate() {
                let text = wide(path);
                AppendMenuW(menu, MF_STRING, idx + 1, text.as_ptr());
            }
            let mut pt: POINT = std::mem::zeroed();
            GetCursorPos(&mut pt);
            let cmd = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
                pt.x,
                pt.y,
                0,
                ctx.hwnd,
                std::ptr::null(),
            );
            DestroyMenu(menu);
            if cmd > 0 {
                if let Some(path) = paths.get((cmd - 1) as usize) {
                    fill_from_path(ctx, path);
                }
            }
        }
    }

    fn fill_from_path(ctx: &AddFolder, text: &str) {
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

    fn handle_drop(ctx: &mut AddFolder, hdrop: HDROP) {
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0) };
        if count > 1 {
            // 一次拖入多个文件夹：直接全部添加并汇总，避免逐个重复操作。
            let mut added = Vec::new();
            let mut errors = Vec::new();
            for i in 0..count {
                let len = unsafe { DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0) };
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; len as usize + 1];
                let got = unsafe { DragQueryFileW(hdrop, i, buf.as_mut_ptr(), len + 1) };
                if got == 0 {
                    continue;
                }
                let path = String::from_utf16_lossy(&buf[..got as usize]);
                if !std::path::Path::new(&path).is_dir() {
                    errors.push(format!("{path}：不是文件夹"));
                    continue;
                }
                match ctx.host.add_folder(&path, None, None) {
                    Ok(folder) => {
                        let label = folder
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&path)
                            .to_string();
                        added.push(label);
                    }
                    Err(err) => errors.push(format!("{path}：{err}")),
                }
            }
            ctx.added.extend(added.iter().cloned());
            let mut summary = format!(
                "已添加 {} 个文件夹：{}。可继续添加，完成后点「完成」。",
                added.len(),
                added.join("、")
            );
            if !errors.is_empty() {
                summary.push_str(&format!("\r\n{} 个失败：{}", errors.len(), errors.join("；")));
            }
            set_text(ctx.summary, &summary);
            unsafe { ShowWindow(ctx.summary, SW_SHOW) };
            unsafe { DragFinish(hdrop) };
            return;
        }
        let len = unsafe { DragQueryFileW(hdrop, 0, std::ptr::null_mut(), 0) };
        if len > 0 {
            let mut buf = vec![0u16; len as usize + 1];
            let got = unsafe { DragQueryFileW(hdrop, 0, buf.as_mut_ptr(), len + 1) };
            if got > 0 {
                let path = String::from_utf16_lossy(&buf[..got as usize]);
                if std::path::Path::new(&path).is_dir() {
                    fill_from_path(ctx, &path);
                } else {
                    message(ctx.hwnd, "添加文件夹", "只能拖入文件夹。", true);
                }
            }
        }
        unsafe { DragFinish(hdrop) };
    }

    fn save(ctx: &mut AddFolder) {
        let raw = text_of(ctx.path);
        // 支持一次粘贴/输入多个路径：按换行或分号拆分，逐个添加。
        let parts: Vec<String> = raw
            .split(['\n', '\r', ';', '；'])
            .map(clean_path)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() > 1 {
            let mut added = Vec::new();
            let mut errors = Vec::new();
            for path in parts {
                match ctx.host.add_folder(&path, None, None) {
                    Ok(folder) => {
                        let label = folder
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&path)
                            .to_string();
                        added.push(label);
                    }
                    Err(err) => errors.push(format!("{path}：{err}")),
                }
            }
            ctx.added.extend(added.iter().cloned());
            set_text(ctx.path, "");
            ctx.last_path.clear();
            let mut summary = format!(
                "已添加 {} 个文件夹：{}。可继续添加，完成后点「完成」。",
                added.len(),
                added.join("、")
            );
            if !errors.is_empty() {
                summary.push_str(&format!("\r\n{} 个失败：{}", errors.len(), errors.join("；")));
            }
            set_text(ctx.summary, &summary);
            unsafe {
                ShowWindow(ctx.summary, SW_SHOW);
                theme::focus_control(ctx.path)
            };
            return;
        }
        let path = clean_path(&text_of(ctx.path));
        if path.is_empty() {
            message(ctx.hwnd, "添加文件夹", "请选择或填写文件夹路径。", true);
            unsafe { theme::focus_control(ctx.path) };
            return;
        }
        let name = text_of(ctx.name);
        let name = name.trim();
        let name = if name.is_empty() { None } else { Some(name) };
        match ctx.host.add_folder(&path, name, None) {
            Ok(folder) => {
                let label = folder
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if label.is_empty() {
                    ctx.added.push(path.clone());
                } else {
                    ctx.added.push(label);
                }
                // 连续添加：清空两个输入框，把已添加数量显示在窗口里。
                set_text(ctx.path, "");
                set_text(ctx.name, "");
                ctx.last_path.clear();
                set_text(ctx.hint, "支持直接拖入文件夹，可连续添加多个");
                let summary = format!(
                    "已添加 {} 个文件夹：{}。可继续添加，完成后点「完成」。",
                    ctx.added.len(),
                    ctx.added.join("、")
                );
                set_text(ctx.summary, &summary);
                unsafe {
                    ShowWindow(ctx.summary, SW_SHOW);
                    theme::focus_control(ctx.path)
                };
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
            WM_DROPFILES => {
                handle_drop(ctx, wparam as HDROP);
                0
            }
            0x0300 => {
                // EN_CHANGE：路径框变化时即时校验（存在/不存在/是文件）。
                if lparam as HWND == ctx.path {
                    refresh_hint(ctx);
                }
                0
            }
            WM_COMMAND => {
                match wparam & 0xffff {
                    2201 => save(ctx),
                    2205 => {
                        unsafe { DestroyWindow(hwnd) };
                    }
                    2202 => {
                        unsafe { DestroyWindow(hwnd) };
                    }
                    2203 => browse(ctx),
                    2206 => recent_menu(ctx),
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
                hint: std::ptr::null_mut(),
                summary: std::ptr::null_mut(),
                added: Vec::new(),
                last_path: String::new(),
            });
            let ptr = &mut *ctx as *mut AddFolder;
            let title = wide("添加共享文件夹");
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                // 允许拖动边框调整大小（长路径需要更宽），但不需要最大化按钮。
                WS_OVERLAPPEDWINDOW & !WS_MAXIMIZEBOX & !WS_MINIMIZEBOX,
                0,
                0,
                theme::px(660),
                theme::px(340),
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
            theme::place_input(ctx.name, 124, 84, 480, FIELD_H);
            ctx.path = theme::create_input(hwnd, "", false);
            theme::set_cue(ctx.path, "选择或粘贴本地文件夹路径（可直接拖入文件夹）");
            theme::set_max_len(ctx.path, 1024);
            theme::place_input(ctx.path, 124, 126, 330, FIELD_H);
            theme::create_button(hwnd, "浏览…", 460, 126, 70, FIELD_H, 2203, ButtonKind::Secondary);
            theme::create_button(hwnd, "最近", 536, 126, 68, FIELD_H, 2206, ButtonKind::Secondary);
            // 路径框启用系统文件系统自动补全（输入盘符/目录前缀时给出候选）。
            let _ = SHAutoComplete(ctx.path, SHACF_FILESYSTEM);
            // 路径校验提示（存在/不存在/是文件），跟随路径框实时变化。
            ctx.hint = theme::create_label(hwnd, "支持直接拖入文件夹，可连续添加多个");
            theme::place(ctx.hint, 124, 162, 480, 18);
            // 已添加摘要：连续添加时显示已经加进去的文件夹，避免“点了添加窗口没反应”的误解。
            ctx.summary = theme::create_label(hwnd, "");
            theme::place(ctx.summary, 24, 190, 592, 34);
            ShowWindow(ctx.summary, SW_HIDE);
            theme::create_button(hwnd, "添加并继续", 360, 250, 104, 32, 2201, ButtonKind::Primary);
            theme::create_button(hwnd, "完成", 472, 250, 72, 32, 2205, ButtonKind::Secondary);
            theme::create_button(hwnd, "取消", 552, 250, 64, 32, 2202, ButtonKind::Secondary);
            DragAcceptFiles(hwnd, 1);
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

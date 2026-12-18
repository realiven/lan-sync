//! 冲突副本列表（原生）：查看副本/原文件、标记已处理。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::orchestrator::Orchestrator;

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::native_theme::{self as theme, ButtonKind};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_THICKFRAME,
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect,
        GetWindowLongPtrW, LoadCursorW, MessageBoxW, PostQuitMessage, RegisterClassW,
        SendMessageW, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
        CREATESTRUCTW, GWLP_USERDATA, IDC_ARROW, LB_ADDSTRING, LB_GETCURSEL,
        LB_RESETCONTENT, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, SW_SHOW, WM_COMMAND,
        WM_CREATE, WM_DESTROY, WM_KEYDOWN, WM_PAINT, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };

    const CLASS_NAME: &str = "LanSyncConflicts";
    const CLIENT_W: i32 = 800;
    const CLIENT_H: i32 = 520;
    const ID_LIST: usize = 2300;
    const ID_OPEN_COPY: usize = 2301;
    const ID_OPEN_ORIGINAL: usize = 2302;
    const ID_RESOLVE: usize = 2303;
    const ID_CLOSE: usize = 2304;
    const ID_REFRESH: usize = 2305;
    static REGISTERED: AtomicBool = AtomicBool::new(false);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn set_text(hwnd: HWND, text: &str) {
        let wide = wide(text);
        unsafe { SetWindowTextW(hwnd, wide.as_ptr()) };
    }
    fn message(parent: HWND, title: &str, body: &str) {
        let title = wide(title);
        let body = wide(body);
        unsafe { MessageBoxW(parent, body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION) };
    }
    fn warning(parent: HWND, title: &str, body: &str) {
        let title = wide(title);
        let body = wide(body);
        unsafe { MessageBoxW(parent, body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING) };
    }
    fn move_to(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
        unsafe { theme::place(hwnd, x, y, w, h) };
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
                "冲突副本",
                "双方同时修改时保留副本，可打开比对后标记已处理",
            );
            theme::draw_input_frame(hdc, 24, 84, 752, 330);
            theme::draw_divider(hdc, 0, 456, CLIENT_W);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            EndPaint(hwnd, &ps);
        }
    }

    struct Ctx {
        host: Arc<Orchestrator>,
        hwnd: HWND,
        list: HWND,
        status: HWND,
        rows: Vec<crate::store::Conflict>,
    }

    fn reload(ctx: &mut Ctx) {
        let prev_id = selected(ctx).map(|row| row.id);
        let loaded = ctx.host.store.list_conflicts(None, 100);
        let total: i64 = match &loaded {
            Ok(rows) => {
                let state = ctx.host.snapshot();
                let state_total: i64 = state
                    .get("folders")
                    .and_then(|v| v.as_array())
                    .map(|folders| {
                        folders
                            .iter()
                            .filter_map(|f| f.get("conflicts").and_then(|c| c.as_i64()))
                            .sum()
                    })
                    .unwrap_or(0);
                state_total.max(rows.len() as i64)
            }
            Err(_) => 0,
        };
        let state = ctx.host.snapshot();
        let mut folder_names: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if let Some(rows) = state.get("folders").and_then(|v| v.as_array()) {
            for folder in rows {
                if let (Some(id), Some(name)) = (
                    folder.get("id").and_then(|v| v.as_str()),
                    folder.get("name").and_then(|v| v.as_str()),
                ) {
                    folder_names.insert(id.to_string(), name.to_string());
                }
            }
        }
        unsafe { SendMessageW(ctx.list, LB_RESETCONTENT, 0, 0) };
        let load_error = match loaded {
            Ok(rows) => {
                ctx.rows = rows;
                None
            }
            Err(err) => {
                ctx.rows.clear();
                Some(format!("{err}"))
            }
        };
        for row in &ctx.rows {
            let folder = folder_names
                .get(&row.folder_id)
                .cloned()
                .unwrap_or_else(|| "已移除的文件夹".to_string());
            let text = format!(
                "{}  ·  {}  →  {}",
                folder, row.relpath, row.conflict_path
            );
            let text = wide(&text);
            unsafe { SendMessageW(ctx.list, LB_ADDSTRING, 0, text.as_ptr() as LPARAM) };
        }
        if !ctx.rows.is_empty() {
            // 刷新后保持原选中冲突；原项已被处理时回落到第一条。
            let index = prev_id
                .and_then(|id| ctx.rows.iter().position(|row| row.id == id))
                .unwrap_or(0);
            unsafe { SendMessageW(ctx.list, 0x0186, index, 0) };
        }
        if let Some(err) = load_error {
            set_text(ctx.status, &format!("读取冲突列表失败：{err}"));
        } else if ctx.rows.is_empty() {
            set_text(ctx.status, "没有待处理的冲突。");
        } else {
            let shown = ctx.rows.len();
            let count_note = if total > shown as i64 {
                format!("共 {total} 个冲突副本，当前显示最近 {shown} 个。")
            } else {
                format!("共 {shown} 个冲突副本。")
            };
            set_text(
                ctx.status,
                &format!(
                    "{count_note}确认内容已合并后可点「标记已处理」从列表移除（不会删除磁盘文件）。"
                ),
            );
        }
        refresh_buttons(ctx);
    }

    fn refresh_buttons(ctx: &Ctx) {
        let has = selected(ctx).is_some();
        unsafe { theme::enable_control(ctx.hwnd, ID_OPEN_COPY as i32, has) };
        unsafe { theme::enable_control(ctx.hwnd, ID_OPEN_ORIGINAL as i32, has) };
        unsafe { theme::enable_control(ctx.hwnd, ID_RESOLVE as i32, has) };
    }

    fn selected(ctx: &Ctx) -> Option<&crate::store::Conflict> {
        let index = unsafe { SendMessageW(ctx.list, LB_GETCURSEL, 0, 0) };
        if index < 0 {
            return None;
        }
        ctx.rows.get(index as usize)
    }

    fn open(ctx: &Ctx, use_conflict: bool) {
        let Some(row) = selected(ctx) else {
            message(ctx.hwnd, "冲突副本", "请先选中一条冲突。");
            return;
        };
        let path = if use_conflict {
            &row.conflict_path
        } else {
            &row.relpath
        };
        if !ctx.host.reveal(&row.folder_id, Some(path)) {
            message(ctx.hwnd, "打开失败", "找不到文件或文件已被移走。");
        }
    }

    fn resolve(ctx: &mut Ctx) {
        let Some(row) = selected(ctx) else {
            message(ctx.hwnd, "冲突副本", "请先选中一条冲突。");
            return;
        };
        let id = row.id;
        if !ctx.host.resolve_conflict(id) {
            warning(
                ctx.hwnd,
                "标记失败",
                "无法更新这条冲突记录（可能已被处理或数据库暂时不可用），列表将刷新。",
            );
        }
        reload(ctx);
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
            WM_KEYDOWN if w == 0x74 => {
                reload(ctx);
                0
            }
            WM_COMMAND => {
                let id = w & 0xffff;
                let code = (w >> 16) & 0xffff;
                if id == ID_LIST && code == 1 {
                    refresh_buttons(ctx);
                    return 0;
                }
                if id == ID_LIST && code == 2 {
                    // 双击列表项：直接打开冲突副本
                    open(ctx, true);
                    return 0;
                }
                match id {
                    ID_OPEN_COPY => open(ctx, true),
                    ID_OPEN_ORIGINAL => open(ctx, false),
                    ID_RESOLVE => resolve(ctx),
                    ID_CLOSE => {
                        unsafe { DestroyWindow(hwnd) };
                    }
                    ID_REFRESH => reload(ctx),
                    _ => {}
                }
                0
            }
            WM_DESTROY => {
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
                list: std::ptr::null_mut(),
                status: std::ptr::null_mut(),
                rows: Vec::new(),
            });
            let ptr = &mut *ctx as *mut Ctx;
            let title = wide("LanSync 冲突副本");
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX & !WS_MINIMIZEBOX,
                0,
                0,
                theme::px(780),
                theme::px(540),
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
            ctx.list = theme::create_listbox_id(hwnd, ID_LIST);
            move_to(ctx.list, 26, 86, 748, 326);
            ctx.status = theme::create_label(hwnd, "");
            theme::place(ctx.status, 24, 420, 752, 22);
            theme::create_button(hwnd, "刷新", 244, 470, 88, 32, ID_REFRESH, ButtonKind::Secondary);
            theme::create_button(hwnd, "打开副本", 344, 470, 100, 32, ID_OPEN_COPY, ButtonKind::Secondary);
            theme::create_button(hwnd, "打开原文件", 452, 470, 108, 32, ID_OPEN_ORIGINAL, ButtonKind::Secondary);
            theme::create_button(hwnd, "标记已处理", 568, 470, 112, 32, ID_RESOLVE, ButtonKind::Primary);
            theme::create_button(hwnd, "关闭", 688, 470, 88, 32, ID_CLOSE, ButtonKind::Secondary);
            reload(&mut ctx);
            ShowWindow(hwnd, SW_SHOW);
            theme::focus_control(ctx.list);
            // 默认回车打开冲突副本，避免直接标记已处理。
            theme::run_modal_loop(hwnd, parent, ID_OPEN_COPY);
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
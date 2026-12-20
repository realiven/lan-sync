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
        GetWindowLongPtrW, KillTimer, LoadCursorW, PostQuitMessage, RegisterClassW,
        SendMessageW, SetTimer, SetWindowLongPtrW, SetWindowTextW, ShowWindow, SW_HIDE,
        CREATESTRUCTW, GWLP_USERDATA, IDC_ARROW, LB_ADDSTRING, LB_GETCURSEL,
        LB_RESETCONTENT, SW_SHOW, WM_COMMAND,
        WM_CREATE, WM_DESTROY, WM_KEYDOWN, WM_PAINT, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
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
    const ID_FILTER: usize = 2306;
    const TIMER_REFRESH: usize = 2320;
    const REFRESH_MS: u32 = 2000;
    static REGISTERED: AtomicBool = AtomicBool::new(false);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn set_text(hwnd: HWND, text: &str) {
        let wide = wide(text);
        unsafe { SetWindowTextW(hwnd, wide.as_ptr()) };
    }
    fn message(parent: HWND, title: &str, body: &str) {
        unsafe { theme::message_box(parent, title, body, theme::MsgBoxKind::Info) };
    }
    fn warning(parent: HWND, title: &str, body: &str) {
        unsafe { theme::message_box(parent, title, body, theme::MsgBoxKind::Warning) };
    }
    fn confirm(parent: HWND, title: &str, body: &str) -> bool {
        unsafe { theme::message_box(parent, title, body, theme::MsgBoxKind::Confirm) }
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
                "冲突处理",
                "双方同时修改时保留副本（打开=在资源管理器中定位文件），确认合并后点「标记已处理」（Esc 关闭）",
            );
            theme::draw_input_frame(hdc, 24, 84, 752, 330);
            theme::draw_divider(hdc, 0, 464, CLIENT_W);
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
        empty: HWND,
        rows: Vec<crate::store::Conflict>,
        /// 当前筛选的文件夹 id（None = 全部）。
        filter_folder: Option<String>,
        /// 全部文件夹（id, 名称）列表，供筛选按钮循环切换。
        folders: Vec<(String, String)>,
        last_sig: String,
        hover_saved: Option<String>,
    }

    fn folder_filter_label(ctx: &Ctx) -> String {
        match &ctx.filter_folder {
            None => "筛选：全部文件夹".to_string(),
            Some(id) => {
                let name = ctx
                    .folders
                    .iter()
                    .find(|(fid, _)| fid == id)
                    .map(|(_, name)| name.as_str())
                    .unwrap_or("未知文件夹");
                format!("筛选：{name}")
            }
        }
    }

    fn conflicts_sig(ctx: &Ctx) -> String {
        ctx.host
            .store
            .list_conflicts(None, 100)
            .map(|rows| serde_json::to_string(&rows).unwrap_or_default())
            .unwrap_or_default()
    }

    fn auto_refresh(ctx: &mut Ctx) {
        let sig = conflicts_sig(ctx);
        if sig != ctx.last_sig {
            reload(ctx);
        }
    }

    fn reload(ctx: &mut Ctx) {
        let prev_id = selected(ctx).map(|row| row.id);
        ctx.last_sig = conflicts_sig(ctx);
        let state = ctx.host.snapshot();
        // 文件夹名 + 设备名映射（冲突记录的 peer_device 存的是 device_id）
        let mut folder_names: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        ctx.folders.clear();
        if let Some(rows) = state.get("folders").and_then(|v| v.as_array()) {
            for folder in rows {
                if let (Some(id), Some(name)) = (
                    folder.get("id").and_then(|v| v.as_str()),
                    folder.get("name").and_then(|v| v.as_str()),
                ) {
                    folder_names.insert(id.to_string(), name.to_string());
                    ctx.folders.push((id.to_string(), name.to_string()));
                }
            }
        }
        let mut peer_names: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if let Some(rows) = state.get("peers").and_then(|v| v.as_array()) {
            for peer in rows {
                if let (Some(id), Some(name)) = (
                    peer.get("device_id").and_then(|v| v.as_str()),
                    peer.get("name").and_then(|v| v.as_str()),
                ) {
                    if !id.is_empty() && !name.is_empty() {
                        peer_names.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
        // 如果筛选的文件夹已经被移除，回到全部。
        if let Some(filter) = &ctx.filter_folder {
            if !folder_names.contains_key(filter) {
                ctx.filter_folder = None;
            }
        }
        let loaded = ctx.host.store.list_conflicts(None, 100);
        let load_error = match loaded {
            Ok(rows) => {
                let filter = ctx.filter_folder.clone();
                ctx.rows = rows
                    .into_iter()
                    .filter(|row| match &filter {
                        Some(id) => &row.folder_id == id,
                        None => true,
                    })
                    .collect();
                None
            }
            Err(err) => {
                ctx.rows.clear();
                Some(format!("{err}"))
            }
        };
        unsafe { SendMessageW(ctx.list, LB_RESETCONTENT, 0, 0) };
        for row in &ctx.rows {
            let folder = folder_names
                .get(&row.folder_id)
                .cloned()
                .unwrap_or_else(|| "已移除的文件夹".to_string());
            let conflict_name = row
                .conflict_path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&row.conflict_path)
                .to_string();
            let when = chrono::DateTime::from_timestamp(row.created_at as i64, 0)
                .map(|t| t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
                .unwrap_or_default();
            let source = if row.peer_device.is_empty() {
                "未知来源".to_string()
            } else if let Some(name) = peer_names.get(&row.peer_device) {
                format!("来自 {name}")
            } else {
                let short: String = row.peer_device.chars().take(8).collect();
                format!("来自 {short}…")
            };
            // 两行显示：第一行原路径，第二行冲突副本文件名 + 文件夹/时间/来源。
            let detail = if when.is_empty() {
                format!("{} → {} · {}", conflict_name, folder, source)
            } else {
                format!("{} → {} · {} · {}", conflict_name, folder, when, source)
            };
            let text = format!("{}\n{}", row.relpath, detail);
            let text = wide(&text);
            unsafe { SendMessageW(ctx.list, LB_ADDSTRING, 0, text.as_ptr() as LPARAM) };
        }
        if !ctx.empty.is_null() {
            unsafe { ShowWindow(ctx.empty, if ctx.rows.is_empty() { SW_SHOW } else { SW_HIDE }) };
        }
        if !ctx.rows.is_empty() {
            let index = prev_id
                .and_then(|id| ctx.rows.iter().position(|row| row.id == id))
                .unwrap_or(0);
            unsafe { SendMessageW(ctx.list, 0x0186, index, 0) };
        }
        if let Some(err) = load_error {
            set_text(ctx.status, &format!("读取冲突列表失败：{err}"));
        } else if ctx.rows.is_empty() {
            let suffix = if ctx.filter_folder.is_some() {
                "当前筛选下没有待处理的冲突，可点左侧「筛选」切回全部文件夹。"
            } else {
                "没有待处理的冲突。"
            };
            set_text(ctx.status, suffix);
        } else {
            let shown = ctx.rows.len();
            let filter_note = match &ctx.filter_folder {
                Some(_) => format!("「{}」下共 {shown} 个冲突副本。", folder_filter_label(ctx)),
                None => format!("共 {shown} 个冲突副本。"),
            };
            set_text(
                ctx.status,
                &format!("{filter_note}确认内容已合并后可点「标记已处理」从列表移除（不会删除磁盘文件）。"),
            );
        }
        set_text(
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem(ctx.hwnd, ID_FILTER as i32)
            },
            &folder_filter_label(ctx),
        );
        refresh_buttons(ctx);
    }

    fn refresh_buttons(ctx: &Ctx) {
        let sel = selected(ctx);
        let has = sel.is_some();
        // 原文件可能已经被删除/移走，此时禁用「打开原文件」，避免点了才弹错误框。
        let original_exists = sel
            .map(|row| ctx.host.folder_entry_exists(&row.folder_id, &row.relpath))
            .unwrap_or(false);
        unsafe { theme::enable_control(ctx.hwnd, ID_OPEN_COPY as i32, has) };
        unsafe { theme::enable_control(ctx.hwnd, ID_OPEN_ORIGINAL as i32, original_exists) };
        unsafe { theme::enable_control(ctx.hwnd, ID_RESOLVE as i32, has) };
        if let Some(row) = sel {
            // 列表行受宽度限制只显示文件名；状态栏补全完整路径与来源，便于确认。
            let source = if row.peer_device.is_empty() {
                String::new()
            } else {
                let state = ctx.host.snapshot();
                let name = state
                    .get("peers")
                    .and_then(|v| v.as_array())
                    .and_then(|rows| {
                        rows.iter().find(|p| {
                            p.get("device_id").and_then(|v| v.as_str())
                                == Some(row.peer_device.as_str())
                        })
                    })
                    .and_then(|p| p.get("name").and_then(|v| v.as_str()))
                    .filter(|n| !n.is_empty())
                    .map(String::from);
                match name {
                    Some(name) => format!(" · 来源 {name}"),
                    None => {
                        let short: String = row.peer_device.chars().take(8).collect();
                        format!(" · 来源 {short}…")
                    }
                }
            };
            let missing = if original_exists {
                ""
            } else {
                "（原文件已不在磁盘上）"
            };
            set_text(
                ctx.status,
                &format!(
                    "共 {} 个冲突 · 原文件：{}{} · 冲突副本：{}{}\n",
                    ctx.rows.len(),
                    row.relpath,
                    missing,
                    row.conflict_path,
                    source
                ),
            );
        }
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
        let rel = row.relpath.clone();
        let conflict_path = row.conflict_path.clone();
        if !confirm(
            ctx.hwnd,
            "标记已处理",
            &format!(
                "确认内容已合并，把这条冲突从列表移除？\r\n\r\n原文件：{rel}\r\n冲突副本：{conflict_path}\r\n\r\n不会删除磁盘上的文件。"
            ),
        ) {
            return;
        }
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
            theme::LIST_HOVER_MSG => {
                if w == 0 {
                    if let Some(saved) = ctx.hover_saved.take() {
                        set_text(ctx.status, &saved);
                    }
                } else {
                    let text = theme::listbox_item_text(ctx.list, (w - 1) as usize);
                    if !text.is_empty() {
                        if ctx.hover_saved.is_none() {
                            ctx.hover_saved = Some(theme::text_of(ctx.status));
                        }
                        set_text(ctx.status, &format!("悬停：{text}"));
                    }
                }
                0
            }
            WM_TIMER if w == TIMER_REFRESH => {
                auto_refresh(ctx);
                0
            }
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
                    ID_FILTER => {
                        // 依次循环：全部文件夹 → 文件夹1 → 文件夹2 → … → 全部
                        let next = match &ctx.filter_folder {
                            None => ctx.folders.first().map(|(id, _)| id.clone()),
                            Some(current) => {
                                let pos = ctx
                                    .folders
                                    .iter()
                                    .position(|(id, _)| id == current);
                                match pos {
                                    Some(i) if i + 1 < ctx.folders.len() => {
                                        Some(ctx.folders[i + 1].0.clone())
                                    }
                                    _ => None,
                                }
                            }
                        };
                        ctx.filter_folder = next;
                        reload(ctx);
                    }
                    ID_CLOSE => {
                        unsafe { DestroyWindow(hwnd) };
                    }
                    ID_REFRESH => reload(ctx),
                    _ => {}
                }
                0
            }
            WM_DESTROY => {
                unsafe {
                    KillTimer(hwnd, TIMER_REFRESH);
                    PostQuitMessage(0);
                }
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
                empty: std::ptr::null_mut(),
                rows: Vec::new(),
                filter_folder: None,
                folders: Vec::new(),
                last_sig: String::new(),
                hover_saved: None,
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
            theme::attach_list_hover(ctx.list);
            theme::set_listbox_row_height(ctx.list, 44);
            move_to(ctx.list, 26, 86, 748, 326);
            ctx.empty = theme::create_empty_state(hwnd, 4, "没有待处理的冲突");
            theme::place(ctx.empty, 250, 170, 300, 160);
            ctx.status = theme::create_label(hwnd, "");
            theme::place(ctx.status, 24, 420, 752, 40);
            theme::create_button(hwnd, "筛选：全部文件夹", 24, 470, 180, 32, ID_FILTER, ButtonKind::Secondary);
            theme::create_button(hwnd, "刷新", 244, 470, 88, 32, ID_REFRESH, ButtonKind::Secondary);
            theme::create_button(hwnd, "打开副本", 344, 470, 100, 32, ID_OPEN_COPY, ButtonKind::Secondary);
            theme::create_button(hwnd, "打开原文件", 452, 470, 108, 32, ID_OPEN_ORIGINAL, ButtonKind::Secondary);
            theme::create_button(hwnd, "标记已处理", 568, 470, 112, 32, ID_RESOLVE, ButtonKind::Primary);
            theme::create_button(hwnd, "关闭", 688, 470, 88, 32, ID_CLOSE, ButtonKind::Secondary);
            reload(&mut ctx);
            SetTimer(hwnd, TIMER_REFRESH, REFRESH_MS, None);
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
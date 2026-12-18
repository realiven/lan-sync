//! 共享文件夹管理（原生）：暂停/启用、移除、勾选授权设备。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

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
        CreateWindowExW, DefWindowProcW, DestroyWindow, KillTimer,
        GetClientRect, GetWindowLongPtrW, LoadCursorW, MessageBoxW,
        PostQuitMessage, RegisterClassW,
        SendMessageW, SetTimer, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
        CREATESTRUCTW, GWLP_USERDATA, IDC_ARROW, LB_ADDSTRING, LB_GETCURSEL,
        LB_RESETCONTENT, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_YESNO, SW_SHOW, WM_COMMAND,
        WM_CREATE, WM_DESTROY, WM_KEYDOWN, WM_PAINT, WM_TIMER, WNDCLASSW,
        WS_OVERLAPPEDWINDOW,
    };

    const CLASS_NAME: &str = "LanSyncFolders";
    const CLIENT_W: i32 = 860;
    const CLIENT_H: i32 = 560;
    const FIELD_H: i32 = 34;
    const ID_FOLDERS: usize = 2401;
    const ID_TOGGLE_ENABLED: usize = 2402;
    const ID_REMOVE: usize = 2403;
    const ID_TOGGLE_PEER: usize = 2404;
    const ID_CLOSE: usize = 2405;
    const ID_RENAME: usize = 2406;
    const ID_PEERS: usize = 2407;
    const ID_NAME_EDIT: usize = 2408;
    const ID_REFRESH: usize = 2409;
    /// 弹窗打开期间每 2 秒检查一次共享状态（对端接受/拒绝/撤销授权后
    /// 界面不再停留在旧的「待接受」，避免据此误点取消把对方刚接受的授权撤掉）。
    const TIMER_REFRESH: usize = 2420;
    const REFRESH_MS: u32 = 2000;
    static REGISTERED: AtomicBool = AtomicBool::new(false);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn set_text(hwnd: HWND, text: &str) {
        let wide = wide(text);
        unsafe { SetWindowTextW(hwnd, wide.as_ptr()) };
    }
    fn message(parent: HWND, title: &str, body: &str, warning: bool) {
        let title = wide(title);
        let body = wide(body);
        let flags = if warning {
            MB_OK | MB_ICONWARNING
        } else {
            MB_OK
        };
        unsafe { MessageBoxW(parent, body.as_ptr(), title.as_ptr(), flags) };
    }
    fn place(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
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
                "共享文件夹与授权",
                "左侧选择共享文件夹，右侧选择设备后点「授权/取消授权」",
            );
            let p = theme::palette();
            let bold = theme::ui_fonts().bold;
            let line = theme::DT_LEFT | theme::DT_VCENTER | theme::DT_SINGLELINE;
            theme::draw_text(hdc, "共享文件夹", 24, 80, 200, 18, p.text, bold, line);
            theme::draw_text(hdc, "授权设备", 428, 80, 200, 18, p.text, bold, line);
            theme::draw_input_frame(hdc, 24, 104, 390, 304);
            theme::draw_input_frame(hdc, 428, 104, 408, 304);
            theme::draw_input_frame(hdc, 24, 446, 280, FIELD_H);
            theme::draw_divider(hdc, 0, 490, CLIENT_W);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            EndPaint(hwnd, &ps);
        }
    }

    struct FolderRow {
        id: String,
        name: String,
        path: String,
        enabled: bool,
        peers: Vec<String>,
        pending: Vec<String>,
    }

    struct PeerRow {
        id: String,
    }

    struct Ctx {
        host: Arc<Orchestrator>,
        hwnd: HWND,
        folders: HWND,
        peers: HWND,
        status: HWND,
        name_edit: HWND,
        rows: Vec<FolderRow>,
        peer_rows: Vec<PeerRow>,
        /// 上次 reload 时的数据签名：定时器只在共享状态真的变化时才重建列表。
        last_sig: String,
        /// 程序上次写入名称输入框的内容；输入框内容与它不同说明用户正在改名。
        name_shown: String,
        /// 名称输入框当前对应的文件夹 id，用于切换文件夹时重置名称框。
        shown_folder_id: String,
    }

    fn snapshot(host: &Orchestrator) -> Value {
        host.snapshot()
    }

    /// 只提取文件夹弹窗关心的字段做签名：共享授权/待接受设备/设备名/在线态。
    fn rows_signature(state: &Value) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(folders) = state.get("folders").and_then(|v| v.as_array()) {
            for f in folders {
                parts.push(format!(
                    "F|{}|{}|{}|{}|{}|{}",
                    f.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                    f.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    f.get("path").and_then(|v| v.as_str()).unwrap_or(""),
                    f.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
                    f.get("peers").map(|v| v.to_string()).unwrap_or_default(),
                    f.get("pending_peers")
                        .or_else(|| f.get("pending"))
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                ));
            }
        }
        if let Some(peers) = state.get("peers").and_then(|v| v.as_array()) {
            for p in peers {
                parts.push(format!(
                    "P|{}|{}|{}",
                    p.get("device_id").and_then(|v| v.as_str()).unwrap_or(""),
                    p.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    p.get("online").and_then(|v| v.as_bool()).unwrap_or(false),
                ));
            }
        }
        parts.join("\n")
    }

    /// 定时器回调：共享状态（尤其 pending_peers/peers）变化时刷新；用户正在改名
    /// 或输入框有未提交内容时保留输入框文字，不覆盖。
    fn auto_refresh(ctx: &mut Ctx) {
        let state = snapshot(&ctx.host);
        if rows_signature(&state) != ctx.last_sig {
            apply_reload(ctx, &state);
        }
    }

    fn reload(ctx: &mut Ctx) {
        let state = snapshot(&ctx.host);
        apply_reload(ctx, &state);
    }

    fn apply_reload(ctx: &mut Ctx, state: &Value) {
        ctx.last_sig = rows_signature(state);
        let prev_folder = selected_folder(ctx).map(|i| ctx.rows[i].id.clone());
        ctx.rows.clear();
        unsafe { SendMessageW(ctx.folders, LB_RESETCONTENT, 0, 0) };
        if let Some(items) = state.get("folders").and_then(|v| v.as_array()) {
            for folder in items {
                let id = folder
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = folder.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                let path = folder.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let enabled = folder.get("enabled").and_then(|v| v.as_bool()) != Some(false);
                let peers: Vec<String> = folder
                    .get("peers")
                    .and_then(|v| v.as_array())
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let pending: Vec<String> = folder
                    .get("pending_peers")
                    .and_then(|v| v.as_array())
                    .or_else(|| folder.get("pending").and_then(|v| v.as_array()))
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let text = if path.is_empty() {
                    format!(
                        "{}  ·  {}  ·  授权 {} 台{}",
                        name,
                        if enabled { "启用" } else { "已暂停" },
                        peers.len(),
                        if pending.is_empty() {
                            String::new()
                        } else {
                            format!(" · 待接受 {}", pending.len())
                        }
                    )
                } else {
                    // 含路径，两个同名文件夹（如 D:\work\Docs 与 D:\home\Docs）可以区分。
                    format!(
                        "{}  ·  {}  ·  {}  ·  授权 {} 台{}",
                        name,
                        path,
                        if enabled { "启用" } else { "已暂停" },
                        peers.len(),
                        if pending.is_empty() {
                            String::new()
                        } else {
                            format!(" · 待接受 {}", pending.len())
                        }
                    )
                };
                let text = wide(&text);
                unsafe { SendMessageW(ctx.folders, LB_ADDSTRING, 0, text.as_ptr() as LPARAM) };
                ctx.rows.push(FolderRow {
                    id,
                    name: name.to_string(),
                    path: path.to_string(),
                    enabled,
                    peers,
                    pending,
                });
            }
        }
        if !ctx.rows.is_empty() {
            // 刷新后优先保持原选中文件夹；原项已移除时回落到第一项。
            let index = prev_folder
                .and_then(|id| ctx.rows.iter().position(|row| row.id == id))
                .unwrap_or(0);
            unsafe { SendMessageW(ctx.folders, 0x0186, index, 0) };
        }
        reload_peers(ctx);
        if ctx.rows.is_empty() {
            set_text(ctx.status, "还没有共享文件夹。请回主界面点「＋ 添加」。");
        } else {
            set_text(
                ctx.status,
                "选中左侧文件夹，在右侧选择设备并点「授权/取消授权」；未授权设备不同步该文件夹。",
            );
        }
    }

    fn selected_folder(ctx: &Ctx) -> Option<usize> {
        let index = unsafe { SendMessageW(ctx.folders, LB_GETCURSEL, 0, 0) };
        if index < 0 || index as usize >= ctx.rows.len() {
            None
        } else {
            Some(index as usize)
        }
    }

    fn reload_peers(ctx: &mut Ctx) {
        let prev_peer = selected_peer(ctx)
            .and_then(|i| ctx.peer_rows.get(i))
            .map(|row| row.id.clone());
        ctx.peer_rows.clear();
        unsafe { SendMessageW(ctx.peers, LB_RESETCONTENT, 0, 0) };
        let Some(index) = selected_folder(ctx) else {
            ctx.name_shown.clear();
            ctx.shown_folder_id.clear();
            set_text(ctx.name_edit, "");
            refresh_buttons(ctx);
            return;
        };
        let state = snapshot(&ctx.host);
        let folder = &ctx.rows[index];
        let mut seen: Vec<String> = Vec::new();
        let mut push_peer = |id: String, name: String| {
            if id.is_empty() || seen.iter().any(|s| s == &id) {
                return;
            }
            seen.push(id.clone());
            let authorized = folder.peers.iter().any(|p| p == &id);
            let pending = folder.pending.iter().any(|p| p == &id);
            let mark = if authorized {
                "[已授权]"
            } else if pending {
                "[待接受]"
            } else {
                "[未授权]"
            };
            let text = format!("{mark} {name}  ({id})");
            let text = wide(&text);
            unsafe { SendMessageW(ctx.peers, LB_ADDSTRING, 0, text.as_ptr() as LPARAM) };
            ctx.peer_rows.push(PeerRow { id });
        };
        if let Some(peers) = state.get("peers").and_then(|v| v.as_array()) {
            for peer in peers {
                let id = peer
                    .get("device_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = peer.get("name").and_then(|v| v.as_str()).unwrap_or("设备");
                push_peer(id, name.to_string());
            }
        }
        for id in folder.peers.iter().chain(folder.pending.iter()) {
            push_peer(id.clone(), "已知设备".to_string());
        }
        if !ctx.peer_rows.is_empty() {
            // 勾选授权后保持当前设备选中，不跳回第一行。
            let index = prev_peer
                .and_then(|id| ctx.peer_rows.iter().position(|row| row.id == id))
                .unwrap_or(0);
            unsafe { SendMessageW(ctx.peers, 0x0186, index, 0) };
        }
        let name = ctx.rows[index].name.clone();
        let folder_id = ctx.rows[index].id.clone();
        let current = unsafe { theme::text_of(ctx.name_edit) };
        // 切换文件夹，或输入框内容仍是程序上次写入的名称（用户没有改过）时才更新；
        // 用户手动输入了新名称时，定时刷新绝不能覆盖他的输入。
        if ctx.shown_folder_id != folder_id || current == ctx.name_shown {
            set_text(ctx.name_edit, &name);
            ctx.name_shown = name;
        }
        ctx.shown_folder_id = folder_id;
        refresh_buttons(ctx);
    }

    fn refresh_buttons(ctx: &Ctx) {
        let folder_index = selected_folder(ctx);
        let has_folder = folder_index.is_some();
        let peer_index = selected_peer(ctx);
        let has_peer = has_folder && peer_index.is_some();
        unsafe { theme::enable_control(ctx.hwnd, ID_TOGGLE_ENABLED as i32, has_folder) };
        unsafe { theme::enable_control(ctx.hwnd, ID_REMOVE as i32, has_folder) };
        unsafe { theme::enable_control(ctx.hwnd, ID_RENAME as i32, has_folder) };
        unsafe { theme::enable_control(ctx.hwnd, ID_NAME_EDIT as i32, has_folder) };
        unsafe { theme::enable_control(ctx.hwnd, ID_TOGGLE_PEER as i32, has_peer) };
        // 按钮文字直接说明点下去会发生什么，避免「暂停/启用」二义性。
        let enabled_label = match folder_index {
            Some(index) if !ctx.rows[index].enabled => "启用",
            _ => "暂停",
        };
        set_text(
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem(ctx.hwnd, ID_TOGGLE_ENABLED as i32) },
            enabled_label,
        );
        let peer_label = match (folder_index, peer_index) {
            (Some(fi), Some(pi)) => {
                let peer_id = &ctx.peer_rows[pi].id;
                if ctx.rows[fi].peers.iter().any(|p| p == peer_id)
                    || ctx.rows[fi].pending.iter().any(|p| p == peer_id)
                {
                    "取消授权"
                } else {
                    "授权"
                }
            }
            _ => "授权",
        };
        set_text(
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem(ctx.hwnd, ID_TOGGLE_PEER as i32) },
            peer_label,
        );
    }

    fn selected_peer(ctx: &Ctx) -> Option<usize> {
        let index = unsafe { SendMessageW(ctx.peers, LB_GETCURSEL, 0, 0) };
        if index < 0 || index as usize >= ctx.peer_rows.len() {
            None
        } else {
            Some(index as usize)
        }
    }

    fn toggle_peer(ctx: &mut Ctx) {
        let Some(fi) = selected_folder(ctx) else {
            message(ctx.hwnd, "文件夹", "请先选中一个共享文件夹。", true);
            return;
        };
        let Some(pi) = selected_peer(ctx) else {
            message(ctx.hwnd, "授权设备", "请先选中右侧一台设备。", true);
            return;
        };
        let folder_id = ctx.rows[fi].id.clone();
        let peer_id = ctx.peer_rows[pi].id.clone();
        let state = snapshot(&ctx.host);
        // 方向以最新快照为准：弹窗打开期间对端可能刚接受/撤销邀请，缓存的
        // [待接受] 行不代表当前真实授权状态。
        let fresh = state
            .get("folders")
            .and_then(|v| v.as_array())
            .and_then(|rows| {
                rows.iter().find(|f| {
                    f.get("id").and_then(|v| v.as_str()) == Some(folder_id.as_str())
                })
            });
        let mut desired: Vec<String> = Vec::new();
        let mut was_requested = false;
        if let Some(folder) = fresh {
            for key in ["peers", "pending_peers", "pending"] {
                if let Some(rows) = folder.get(key).and_then(|v| v.as_array()) {
                    for id in rows.iter().filter_map(|v| v.as_str()) {
                        if id == peer_id {
                            was_requested = true;
                        }
                        if !desired.iter().any(|p| p == id) {
                            desired.push(id.to_string());
                        }
                    }
                }
            }
        } else {
            was_requested = ctx.rows[fi].peers.iter().any(|p| p == &peer_id)
                || ctx.rows[fi].pending.iter().any(|p| p == &peer_id);
            desired = ctx.rows[fi]
                .peers
                .iter()
                .chain(ctx.rows[fi].pending.iter())
                .cloned()
                .collect();
        }
        if was_requested {
            desired.retain(|p| p != &peer_id);
        } else if !desired.iter().any(|p| p == &peer_id) {
            desired.push(peer_id);
        }
        match ctx.host.update_folder(&folder_id, &json!({"peers": desired})) {
            Ok(_) => reload(ctx),
            Err(err) => message(ctx.hwnd, "授权失败", &format!("{err}"), true),
        }
    }

    fn rename(ctx: &mut Ctx) {
        let Some(fi) = selected_folder(ctx) else {
            message(ctx.hwnd, "文件夹", "请先选中一个共享文件夹。", true);
            return;
        };
        let name = unsafe { theme::text_of(ctx.name_edit) };
        let name = name.trim();
        if name.is_empty() {
            message(ctx.hwnd, "重命名", "名称不能为空。", true);
            return;
        }
        if ctx.rows[fi].name == name {
            // 名称没变就不写配置，只把焦点放回名称框。
            unsafe { theme::focus_control(ctx.name_edit) };
            return;
        }
        let folder_id = ctx.rows[fi].id.clone();
        match ctx.host.update_folder(&folder_id, &json!({"name": name})) {
            Ok(_) => {
                reload(ctx);
                unsafe { theme::focus_control(ctx.folders) };
            }
            Err(err) => message(ctx.hwnd, "重命名失败", &format!("{err}"), true),
        }
    }

    fn toggle_enabled(ctx: &mut Ctx) {
        let Some(fi) = selected_folder(ctx) else {
            message(ctx.hwnd, "文件夹", "请先选中一个共享文件夹。", true);
            return;
        };
        let folder_id = ctx.rows[fi].id.clone();
        let target = !ctx.rows[fi].enabled;
        match ctx
            .host
            .update_folder(&folder_id, &json!({"enabled": target}))
        {
            Ok(_) => reload(ctx),
            Err(err) => message(ctx.hwnd, "操作失败", &format!("{err}"), true),
        }
    }

    fn remove(ctx: &mut Ctx) {
        let Some(fi) = selected_folder(ctx) else {
            message(ctx.hwnd, "文件夹", "请先选中一个共享文件夹。", true);
            return;
        };
        let folder_id = ctx.rows[fi].id.clone();
        let folder_name = ctx.rows[fi].name.clone();
        let folder_path = ctx.rows[fi].path.clone();
        let title = wide("移除共享文件夹");
        let body_text = if folder_path.is_empty() {
            format!("只从同步列表移除，不会删除磁盘上的文件。\r\n\r\n文件夹：{folder_name}\r\n\r\n确定移除？")
        } else {
            format!("只从同步列表移除，不会删除磁盘上的文件。\r\n\r\n文件夹：{folder_name}\r\n路径：{folder_path}\r\n\r\n确定移除？")
        };
        let body = wide(&body_text);
        let answer = unsafe {
            MessageBoxW(
                ctx.hwnd,
                body.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONQUESTION | 0x0100, // MB_DEFBUTTON2：默认停在「否」
            )
        };
        if answer == 6 {
            ctx.host.remove_folder(&folder_id);
            reload(ctx);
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
                if id == ID_FOLDERS && code == 1 {
                    reload_peers(ctx);
                    return 0;
                }
                if id == ID_FOLDERS && code == 2 {
                    // 双击文件夹：聚焦名称框并全选，方便直接改名
                    theme::focus_control_id(hwnd, ID_NAME_EDIT as i32);
                    return 0;
                }
                if id == ID_PEERS && code == 1 {
                    refresh_buttons(ctx);
                    return 0;
                }
                if id == ID_PEERS && code == 2 {
                    // 双击设备：快速切换授权
                    toggle_peer(ctx);
                    return 0;
                }
                match id {
                    ID_TOGGLE_ENABLED => toggle_enabled(ctx),
                    ID_REMOVE => remove(ctx),
                    ID_TOGGLE_PEER => toggle_peer(ctx),
                    ID_RENAME => rename(ctx),
                    ID_CLOSE => {
                        unsafe { DestroyWindow(hwnd) };
                    }
                    ID_REFRESH => reload(ctx),
                    _ => {}
                }
                0
            }
            WM_DESTROY => {
                unsafe { KillTimer(hwnd, TIMER_REFRESH) };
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
                folders: std::ptr::null_mut(),
                peers: std::ptr::null_mut(),
                status: std::ptr::null_mut(),
                name_edit: std::ptr::null_mut(),
                rows: Vec::new(),
                peer_rows: Vec::new(),
                last_sig: String::new(),
                name_shown: String::new(),
                shown_folder_id: String::new(),
            });
            let ptr = &mut *ctx as *mut Ctx;
            let title = wide("LanSync 共享文件夹与授权");
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX & !WS_MINIMIZEBOX,
                0,
                0,
                theme::px(860),
                theme::px(560),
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
            ctx.folders = theme::create_listbox_id(hwnd, ID_FOLDERS);
            place(ctx.folders, 26, 106, 386, 300);
            ctx.peers = theme::create_listbox_id(hwnd, ID_PEERS);
            place(ctx.peers, 430, 106, 404, 300);
            ctx.status = theme::create_label(hwnd, "");
            place(ctx.status, 24, 416, 812, 22);
            ctx.name_edit = theme::create_input(hwnd, "", false);
            theme::set_cue(ctx.name_edit, "输入新名称后点「重命名」或按 Enter");
            theme::set_max_len(ctx.name_edit, 32);
            theme::bind_enter(ctx.name_edit, ID_RENAME);
            SetWindowLongPtrW(ctx.name_edit, -12, ID_NAME_EDIT as isize); // GWLP_ID
            theme::place_input(ctx.name_edit, 24, 446, 280, FIELD_H);
            theme::create_button(hwnd, "重命名", 312, 446, 88, FIELD_H, ID_RENAME, ButtonKind::Secondary);
            theme::create_button(hwnd, "刷新", 24, 504, 88, 32, ID_REFRESH, ButtonKind::Secondary);
            theme::create_button(hwnd, "暂停/启用", 408, 504, 100, 32, ID_TOGGLE_ENABLED, ButtonKind::Secondary);
            theme::create_button(hwnd, "移除", 516, 504, 84, 32, ID_REMOVE, ButtonKind::Danger);
            theme::create_button(hwnd, "授权/取消授权", 608, 504, 132, 32, ID_TOGGLE_PEER, ButtonKind::Primary);
            theme::create_button(hwnd, "关闭", 748, 504, 88, 32, ID_CLOSE, ButtonKind::Secondary);
            reload(&mut ctx);
            // 对端接受/拒绝/撤销共享不会通知本弹窗；定时对账，避免「待接受」
            // 过期状态误导用户把刚接受的授权又取消掉。
            SetTimer(hwnd, TIMER_REFRESH, REFRESH_MS, None);
            ShowWindow(hwnd, SW_SHOW);
            theme::focus_control(ctx.folders);
            // 默认回车落在安全的「关闭」上：列表获得焦点时误按 Enter 不会悄悄改授权。
            theme::run_modal_loop(hwnd, parent, ID_CLOSE);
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
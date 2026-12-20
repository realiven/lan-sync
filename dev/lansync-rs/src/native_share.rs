//! 共享邀请（原生）：列出收到的邀请，选择本地目录接受或拒绝。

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
        WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_THICKFRAME,
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect,
        GetWindowLongPtrW, KillTimer, LoadCursorW, PostQuitMessage, RegisterClassW,
        SendMessageW, SetTimer, SetWindowLongPtrW, SetWindowTextW, ShowWindow, SW_HIDE,
        CREATESTRUCTW, GWLP_USERDATA, IDC_ARROW, LB_ADDSTRING, LB_GETCURSEL,
        LB_RESETCONTENT, SW_SHOW, WM_COMMAND,
        WM_CREATE, WM_DESTROY, WM_KEYDOWN, WM_PAINT, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };

    const CLASS_NAME: &str = "LanSyncShareOffers";
    const CLIENT_W: i32 = 680;
    const CLIENT_H: i32 = 456;
    const ID_LIST: usize = 2500;
    const ID_ACCEPT: usize = 2501;
    const ID_REJECT: usize = 2502;
    const ID_CLOSE: usize = 2503;
    const ID_REFRESH: usize = 2504;
    const ID_REJECT_ALL: usize = 2505;
    const TIMER_REFRESH: usize = 2520;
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
                "收到的邀请",
                "对方邀请你同步其文件夹；接受后可选择本地保存目录",
            );
            theme::draw_input_frame(hdc, 24, 84, 632, 250);
            theme::draw_divider(hdc, 0, 394, CLIENT_W);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            EndPaint(hwnd, &ps);
        }
    }

    struct OfferRow {
        folder_id: String,
        peer_id: String,
        name: String,
    }

    struct Ctx {
        host: Arc<Orchestrator>,
        hwnd: HWND,
        list: HWND,
        status: HWND,
        empty: HWND,
        rows: Vec<OfferRow>,
        last_sig: String,
        hover_saved: Option<String>,
    }

    fn set_status(ctx: &Ctx, text: &str) {
        set_text(ctx.status, text);
    }

    fn confirm(parent: HWND, title: &str, body: &str) -> bool {
        unsafe { theme::message_box(parent, title, body, theme::MsgBoxKind::Confirm) }
    }

    fn offers_sig(ctx: &Ctx) -> String {
        serde_json::to_string(&ctx.host.share_offers()).unwrap_or_default()
    }

    fn auto_refresh(ctx: &mut Ctx) {
        let sig = offers_sig(ctx);
        if sig != ctx.last_sig {
            reload(ctx);
        }
    }

    fn reload(ctx: &mut Ctx) {
        let prev_key = selected(ctx).and_then(|index| {
            ctx.rows
                .get(index)
                .map(|row| (row.folder_id.clone(), row.peer_id.clone()))
        });
        ctx.last_sig = offers_sig(ctx);
        ctx.rows.clear();
        unsafe { SendMessageW(ctx.list, LB_RESETCONTENT, 0, 0) };
        let this_year = chrono::Local::now().format("%Y").to_string();
        for offer in ctx.host.share_offers() {
            let folder_id = offer
                .get("folder_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let peer_id = offer
                .get("peer_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let name = offer
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("共享文件夹")
                .to_string();
            let peer_name = offer
                .get("peer_name")
                .and_then(|v| v.as_str())
                .unwrap_or("未知设备")
                .to_string();
            let existing_path = offer
                .get("existing")
                .and_then(|v| v.get("path"))
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .map(String::from);
            let created_at = offer
                .get("created_at")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let when = chrono::DateTime::from_timestamp(created_at as i64, 0)
                .map(|t| {
                    let local = t.with_timezone(&chrono::Local);
                    if local.format("%Y").to_string() == this_year {
                        local.format("%m-%d %H:%M").to_string()
                    } else {
                        local.format("%Y-%m-%d %H:%M").to_string()
                    }
                })
                .unwrap_or_default();
            let existing_note = match &existing_path {
                Some(_) => "本机已有同标识文件夹（接受前会确认复用）".to_string(),
                None => String::new(),
            };
            let online = offer
                .get("peer_online")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // 两行显示：第一行邀请的文件夹名，第二行来源设备/在线状态/时间/备注。
            let mut detail = vec![format!("来自 {peer_name}")];
            detail.push(if online { "在线".to_string() } else { "离线".to_string() });
            if !when.is_empty() {
                detail.push(format!("邀请于 {when}"));
            }
            if !existing_note.is_empty() {
                detail.push(existing_note);
            }
            let text = wide(&format!("{name}
{}", detail.join(" · ")));
            unsafe { SendMessageW(ctx.list, LB_ADDSTRING, 0, text.as_ptr() as LPARAM) };
            ctx.rows.push(OfferRow {
                folder_id,
                peer_id,
                name,
            });
        }
        if !ctx.empty.is_null() {
            unsafe { ShowWindow(ctx.empty, if ctx.rows.is_empty() { SW_SHOW } else { SW_HIDE }) };
        }
        if !ctx.rows.is_empty() {
            // 刷新后优先保持原选中邀请；原项已消失时回落到第一条。
            let index = prev_key
                .and_then(|(folder_id, peer_id)| {
                    ctx.rows
                        .iter()
                        .position(|row| row.folder_id == folder_id && row.peer_id == peer_id)
                })
                .unwrap_or(0);
            unsafe { SendMessageW(ctx.list, 0x0186, index, 0) };
        }
        set_status(
            ctx,
            if ctx.rows.is_empty() {
                "收到对方的共享邀请后会显示在这里；可随时点「刷新」或按 F5。"
            } else {
                "选中邀请后点「接受邀请」或「拒绝」；本机已有同标识文件夹时，接受前会先确认是否复用该目录。"
            },
        );
        refresh_buttons(ctx);
    }

    fn selected(ctx: &Ctx) -> Option<usize> {
        let index = unsafe { SendMessageW(ctx.list, LB_GETCURSEL, 0, 0) };
        if index < 0 || index as usize >= ctx.rows.len() {
            None
        } else {
            Some(index as usize)
        }
    }

    fn refresh_buttons(ctx: &Ctx) {
        let has = selected(ctx).is_some();
        unsafe { theme::enable_control(ctx.hwnd, ID_ACCEPT as i32, has) };
        unsafe { theme::enable_control(ctx.hwnd, ID_REJECT as i32, has) };
    }

    fn browse_folder(parent: HWND, title_text: &str) -> Option<String> {
        let mut display = [0u16; 1024];
        let title = wide(title_text);
        let mut info = BROWSEINFOW {
            hwndOwner: parent,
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
            return None;
        }
        let mut path = [0u16; 32768];
        let ok = unsafe { SHGetPathFromIDListW(pidl, path.as_mut_ptr()) };
        unsafe { CoTaskMemFree(pidl as *const core::ffi::c_void) };
        if ok == 0 {
            return None;
        }
        Some(
            String::from_utf16_lossy(&path)
                .trim_end_matches('\0')
                .to_string(),
        )
    }

    fn accept(ctx: &mut Ctx) {
        let Some(index) = selected(ctx) else {
            message(ctx.hwnd, "共享邀请", "请先选中一条邀请。", true);
            return;
        };
        let folder_id = ctx.rows[index].folder_id.clone();
        let peer_id = ctx.rows[index].peer_id.clone();
        let name = ctx.rows[index].name.clone();
        // 选择目录前先复核邀请仍然存在（可能已被对方撤销或在别处处理）。
        let fresh = ctx.host.share_offers().into_iter().find(|offer| {
            offer.get("folder_id").and_then(|v| v.as_str()) == Some(folder_id.as_str())
                && offer.get("peer_id").and_then(|v| v.as_str()) == Some(peer_id.as_str())
        });
        let Some(offer) = fresh else {
            reload(ctx);
            set_status(ctx, "该邀请已被撤销或已处理，列表已刷新。");
            return;
        };
        // 本机已有同标识文件夹时直接复用，不再要求选择目录。
        let existing_path = offer
            .get("existing")
            .and_then(|v| v.get("path"))
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(String::from);
        let (path_arg, display_path) = match existing_path {
            Some(path) => {
                if !confirm(
                    ctx.hwnd,
                    "接受共享邀请",
                    &format!(
                        "本机已有同标识文件夹「{name}」，将直接复用目录：\r\n{}\r\n\r\n确定接受并复用该目录？",
                        path
                    ),
                ) {
                    return;
                }
                (None, path)
            }
            None => {
                let Some(path) = browse_folder(ctx.hwnd, "选择接收该共享文件夹的本地目录") else {
                    return;
                };
                (Some(path.clone()), path)
            }
        };
        // 接受可能涉及建目录/写配置，先给出进度文案并禁用按钮，避免用户重复点击。
        set_status(ctx, &format!("正在接受共享「{name}」，请稍候…"));
        unsafe {
            theme::enable_control(ctx.hwnd, ID_ACCEPT as i32, false);
            theme::enable_control(ctx.hwnd, ID_REJECT as i32, false);
        }
        match ctx
            .host
            .accept_share(&folder_id, &peer_id, path_arg.as_deref(), Some(&name))
        {
            Ok(_) => {
                reload(ctx);
                set_status(
                    ctx,
                    &format!("已接受共享「{name}」，本地目录：{display_path}，开始同步。"),
                );
            }
            Err(err) => {
                reload(ctx);
                message(ctx.hwnd, "接受失败", &format!("{err}"), true);
            }
        }
    }

    fn reject(ctx: &mut Ctx) {
        let Some(index) = selected(ctx) else {
            message(ctx.hwnd, "共享邀请", "请先选中一条邀请。", true);
            return;
        };
        let folder_id = ctx.rows[index].folder_id.clone();
        let peer_id = ctx.rows[index].peer_id.clone();
        let name = ctx.rows[index].name.clone();
        if !confirm(
            ctx.hwnd,
            "拒绝共享邀请",
            &format!("拒绝后对方不会同步「{name}」。\r\n\r\n确定拒绝这条邀请？"),
        ) {
            return;
        }
        match ctx.host.reject_share(&folder_id, &peer_id) {
            Ok(()) => {
                reload(ctx);
                set_status(ctx, &format!("已拒绝共享「{name}」。"));
            }
            Err(err) => message(ctx.hwnd, "拒绝失败", &format!("{err}"), true),
        }
    }

    /// 全部拒绝：逐条拒绝当前所有邀请（先确认），结束后刷新列表并汇总结果。
    fn reject_all(ctx: &mut Ctx) {
        if ctx.rows.is_empty() {
            return;
        }
        let count = ctx.rows.len();
        if !confirm(
            ctx.hwnd,
            "全部拒绝共享邀请",
            &format!("拒绝全部 {count} 条共享邀请？

拒绝后对方不会同步这些文件夹。"),
        ) {
            return;
        }
        let offers: Vec<(String, String, String)> = ctx
            .rows
            .iter()
            .map(|row| (row.folder_id.clone(), row.peer_id.clone(), row.name.clone()))
            .collect();
        let mut ok = 0usize;
        let mut failed = Vec::new();
        for (folder_id, peer_id, name) in offers {
            match ctx.host.reject_share(&folder_id, &peer_id) {
                Ok(()) => ok += 1,
                Err(err) => failed.push(format!("{name}：{err}")),
            }
        }
        reload(ctx);
        if failed.is_empty() {
            set_status(ctx, &format!("已拒绝全部 {ok} 条共享邀请。"));
        } else {
            set_status(
                ctx,
                &format!("已拒绝 {ok} 条；{} 条失败：{}", failed.len(), failed.join("；")),
            );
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
                // F5 刷新邀请列表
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
                match id {
                    ID_ACCEPT => accept(ctx),
                    ID_REJECT => reject(ctx),
                    ID_REJECT_ALL => reject_all(ctx),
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
                last_sig: String::new(),
                hover_saved: None,
            });
            let ptr = &mut *ctx as *mut Ctx;
            let title = wide("LanSync 共享邀请");
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX & !WS_MINIMIZEBOX,
                0,
                0,
                theme::px(680),
                theme::px(440),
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
            place(ctx.list, 26, 86, 628, 246);
            ctx.empty = theme::create_empty_state(hwnd, 3, "暂无待处理的共享邀请");
            place(ctx.empty, 190, 140, 300, 150);
            ctx.status = theme::create_label(hwnd, "");
            place(ctx.status, 24, 342, 632, 40);
            theme::create_button(hwnd, "刷新", 180, 408, 80, 32, ID_REFRESH, ButtonKind::Secondary);
            theme::create_button(hwnd, "全部拒绝", 268, 408, 92, 32, ID_REJECT_ALL, ButtonKind::Secondary);
            theme::create_button(hwnd, "接受邀请", 368, 408, 108, 32, ID_ACCEPT, ButtonKind::Primary);
            theme::create_button(hwnd, "拒绝", 484, 408, 80, 32, ID_REJECT, ButtonKind::Secondary);
            theme::create_button(hwnd, "关闭", 572, 408, 80, 32, ID_CLOSE, ButtonKind::Secondary);
            reload(&mut ctx);
            SetTimer(hwnd, TIMER_REFRESH, REFRESH_MS, None);
            ShowWindow(hwnd, SW_SHOW);
            theme::focus_control(ctx.list);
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
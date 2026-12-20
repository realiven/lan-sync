//! 原生 Win32 对话框：设置、回收区。
//!
//! 全部使用系统标准控件（STATIC/EDIT/BUTTON/LISTBOX），不引第三方 GUI 框架；
//! 模态窗口禁用父窗口，关闭时恢复。窗口只在打开期间存在，关闭即销毁。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::orchestrator::Orchestrator;

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::native_theme::{self as theme, ButtonKind};
    use crate::native_update::{self, UpdatePanel};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow,
        GetClientRect, GetDlgItem, GetWindowLongPtrW, KillTimer, LoadCursorW, PostQuitMessage, PostMessageW, RegisterClassW,
        SendMessageW, SetTimer, SetWindowLongPtrW, SetWindowTextW, ShowWindow, SW_HIDE,
        CREATESTRUCTW, GWLP_USERDATA, IDC_ARROW, LB_ADDSTRING,
        LB_GETCURSEL, LB_RESETCONTENT, SW_SHOW, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY, WM_PAINT, WM_TIMER,
        WNDCLASSW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_THICKFRAME,
    };
    const SETTINGS_COPY_TIMER: usize = 1;
    const SETTINGS_SHORTCUT_TIMER: usize = 3;
    const SETTINGS_SHORTCUT_BUTTON_ID: usize = 2008;

    const SETTINGS_CLASS: &str = "LanSyncSettings";
    const TRASH_CLASS: &str = "LanSyncTrash";
    static SETTINGS_REGISTERED: AtomicBool = AtomicBool::new(false);
    static TRASH_REGISTERED: AtomicBool = AtomicBool::new(false);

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

    fn confirm(parent: HWND, title: &str, body: &str) -> bool {
        unsafe { theme::message_box(parent, title, body, theme::MsgBoxKind::Confirm) }
    }

    fn place(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
        unsafe { theme::place(hwnd, x, y, w, h) };
    }

    fn run_modal(hwnd: HWND, parent: HWND, default_id: usize) {
        unsafe { theme::run_modal_loop(hwnd, parent, default_id) };
    }

// ------------------------------------------------------------------ 设置
    const SETTINGS_W: i32 = 640;
    /// 1.0.3 压缩后的设置高度：1366×768@100%（工作区约 720px）下整窗连同
    /// 底部按钮完整可见；150% 缩放下也只在极边缘需要轻微滚动，不再一打开
    /// 就把「保存/取消」裁掉。
    const SETTINGS_H: i32 = 678;
    const THEME_SYSTEM_ID: usize = 2031;
    const THEME_LIGHT_ID: usize = 2032;
    const THEME_DARK_ID: usize = 2033;
    const UPDATE_CHECK_BUTTON_ID: usize = native_update::UPDATE_CHECK_ID;
    const UPDATE_APPLY_BUTTON_ID: usize = native_update::UPDATE_APPLY_ID;
    const CARD_X: i32 = 24;
    const CARD_W: i32 = 576;
    const LABEL_X: i32 = 44;
    const LABEL_W: i32 = 128;
    const FIELD_X: i32 = 180;
    const FIELD_W: i32 = 400;
    const FIELD_H: i32 = 30;

    fn copy_to_clipboard(parent: HWND, text: &str) -> bool {
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
        if text.is_empty() {
            return false;
        }
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * 2;
        unsafe {
            if OpenClipboard(parent) == 0 {
                return false;
            }
            EmptyClipboard();
            let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if handle.is_null() {
                CloseClipboard();
                return false;
            }
            let ptr = GlobalLock(handle) as *mut u16;
            if ptr.is_null() {
                CloseClipboard();
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            GlobalUnlock(handle);
            // CF_UNICODETEXT = 13
            let ok = !SetClipboardData(13, handle).is_null();
            CloseClipboard();
            ok
        }
    }

    struct Settings {
        host: Arc<Orchestrator>,
        data_dir: PathBuf,
        parent: HWND,
        hwnd: HWND,
        name: HWND,
        secret: HWND,
        scan: HWND,
        concurrency: HWND,
        ignore: HWND,
        update: HWND,
        update_details: HWND,
        update_panel: Option<UpdatePanel>,
        original_theme: String,
        original_name: String,
        original_secret: String,
        original_scan: String,
        original_concurrency: String,
        original_ignore: String,
        original_update: bool,
        saved: bool,
        secret_visible: bool,
        /// 校验失败字段：1 设备名 / 2 配对码 / 3 扫描间隔 / 4 并发数；0 无。
        error_field: u8,
    }

    /// 是否有未保存的修改（关闭/取消时提示，避免误丢输入）。
    fn settings_dirty(ctx: &Settings) -> bool {
        unsafe {
            theme::text_of(ctx.name).trim() != ctx.original_name.trim()
                || theme::text_of(ctx.secret).trim() != ctx.original_secret.trim()
                || theme::text_of(ctx.scan).trim() != ctx.original_scan.trim()
                || theme::text_of(ctx.concurrency).trim() != ctx.original_concurrency.trim()
                || theme::text_of(ctx.ignore).trim() != ctx.original_ignore.trim()
                || theme::checked(ctx.update) != ctx.original_update
                || selected_theme(ctx.hwnd) != ctx.original_theme
        }
    }

    fn settings_save(ctx: &mut Settings) {
        ctx.error_field = 0;
        let raw_name = unsafe { theme::text_of(ctx.name) };
        let name = raw_name.trim().to_string();
        if name.is_empty() {
            ctx.error_field = 1;
            message(ctx.hwnd, "设置未保存", "设备名称不能为空。", true);
            unsafe { theme::focus_control(ctx.name) };
            unsafe { InvalidateRect(ctx.hwnd, std::ptr::null(), 0) };
            return;
        }
        let raw_secret = unsafe { theme::text_of(ctx.secret) };
        let secret = raw_secret.trim().to_string();
        if secret.chars().count() < 6 {
            ctx.error_field = 2;
            message(ctx.hwnd, "设置未保存", "配对码至少需要 6 个字符。", true);
            unsafe { theme::focus_control(ctx.secret) };
            unsafe { InvalidateRect(ctx.hwnd, std::ptr::null(), 0) };
            return;
        }
        let scan_text = unsafe { theme::text_of(ctx.scan) };
        let scan = match scan_text.trim().parse::<f64>() {
            Ok(v) if (1.0..=60.0).contains(&v) => v,
            _ => {
                ctx.error_field = 3;
                message(ctx.hwnd, "设置未保存", "兜底扫描间隔应为 1–60 秒之间的数字。", true);
                unsafe { theme::focus_control(ctx.scan) };
                unsafe { InvalidateRect(ctx.hwnd, std::ptr::null(), 0) };
                return;
            }
        };
        let concurrency_text = unsafe { theme::text_of(ctx.concurrency) };
        let concurrency = match concurrency_text.trim().parse::<i64>() {
            Ok(v) if (1..=8).contains(&v) => v,
            _ => {
                ctx.error_field = 4;
                message(ctx.hwnd, "设置未保存", "同时传输数应为 1–8 之间的整数。", true);
                unsafe { theme::focus_control(ctx.concurrency) };
                unsafe { InvalidateRect(ctx.hwnd, std::ptr::null(), 0) };
                return;
            }
        };
        let patterns: Vec<String> = unsafe { theme::text_of(ctx.ignore) }
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect();
        let update_enabled = unsafe { theme::checked(ctx.update) };
        let theme_mode = selected_theme(ctx.hwnd);
        let patch = json!({
            "device_name": name,
            "cluster_secret": secret,
            "scan_interval": scan,
            "max_concurrency": concurrency,
            "ignore_patterns": patterns,
            "update_enabled": update_enabled,
            "theme": theme_mode,
        });
        match ctx.host.update_settings(&patch) {
            Ok(_) => {
                ctx.saved = true;
                theme::set_theme_mode(theme_mode);
                if !ctx.parent.is_null() {
                    unsafe {
                        theme::apply_window(ctx.parent);
                        InvalidateRect(ctx.parent, std::ptr::null(), 1);
                    }
                }
                unsafe { DestroyWindow(ctx.hwnd) };
            }
            Err(err) => message(ctx.hwnd, "设置未保存", &format!("{err}"), true),
        }
        let _ = &ctx.data_dir;
    }

    /// 主题选择即时预览：设置窗口与主窗口立刻按新配色重绘，点「取消」再还原。
    fn preview_theme(ctx: &Settings, id: usize) {
        let mode = match id {
            THEME_SYSTEM_ID => "system",
            THEME_LIGHT_ID => "light",
            THEME_DARK_ID => "dark",
            _ => return,
        };
        select_theme(ctx.hwnd, id);
        theme::set_theme_mode(mode);
        unsafe { theme::apply_dialog(ctx.hwnd) };
        if !ctx.parent.is_null() {
            unsafe {
                theme::apply_window(ctx.parent);
                InvalidateRect(ctx.parent, std::ptr::null(), 1);
            }
        }
    }

    fn restore_original_theme(ctx: &Settings) {
        if ctx.saved {
            return;
        }
        theme::set_theme_mode(&ctx.original_theme);
        if !ctx.parent.is_null() {
            unsafe {
                theme::apply_window(ctx.parent);
                InvalidateRect(ctx.parent, std::ptr::null(), 1);
            }
        }
    }

    fn selected_theme(hwnd: HWND) -> &'static str {
        unsafe {
            let dark = GetDlgItem(hwnd, THEME_DARK_ID as i32);
            if !dark.is_null() && theme::choice_selected(dark) {
                return "dark";
            }
            let light = GetDlgItem(hwnd, THEME_LIGHT_ID as i32);
            if !light.is_null() && theme::choice_selected(light) {
                return "light";
            }
        }
        "system"
    }

    fn select_theme(hwnd: HWND, active: usize) {
        for id in [THEME_SYSTEM_ID, THEME_LIGHT_ID, THEME_DARK_ID] {
            let control = unsafe { GetDlgItem(hwnd, id as i32) };
            if !control.is_null() {
                unsafe { theme::set_choice_selected(control, id == active) };
            }
        }
    }

    /// 自绘设置窗口：统一头部 + 分组卡片 + 圆角输入框 + 焦点环。
    fn paint_settings(hwnd: HWND, update_status: &str, error_field: u8) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let (content_w, content_h) = theme::scroll_content_size(hwnd, rc.right, rc.bottom);
            let saved = theme::scroll_paint_begin(hwnd, hdc);
            let p = theme::palette();
            let h2 = theme::ui_fonts().h2;
            let body = theme::ui_fonts().body;
            let small = theme::ui_fonts().small;
            let line = theme::DT_LEFT | theme::DT_VCENTER | theme::DT_SINGLELINE;

            theme::paint_dialog_shell(hdc, content_w, content_h, "基本设置", "设备、同步、更新与忽略规则");

            // 四张分组卡片：设备 / 同步（含主题） / 忽略规则 / 软件更新
            for (top, height) in [(72, 112), (192, 142), (342, 90), (440, 182)] {
                theme::draw_card(hdc, CARD_X, top, CARD_W, height);
            }
            theme::draw_text(hdc, "设备", CARD_X + 20, 77, 200, 20, p.text, h2, line);
            theme::draw_text(hdc, "同步", CARD_X + 20, 197, 200, 20, p.text, h2, line);
            theme::draw_text(hdc, "忽略规则", CARD_X + 20, 347, 200, 20, p.text, h2, line);
            theme::draw_text(hdc, "软件更新", CARD_X + 20, 445, 200, 20, p.text, h2, line);
            theme::draw_text(
                hdc,
                &format!("当前版本 v{}", crate::VERSION),
                CARD_X + 300,
                445,
                CARD_W - 320,
                20,
                p.muted,
                small,
                theme::DT_RIGHT | theme::DT_VCENTER | theme::DT_SINGLELINE,
            );
            theme::draw_text(
                hdc,
                "每行一条，支持 ! 例外与 / 锚定",
                CARD_X + 300,
                347,
                CARD_W - 320,
                20,
                p.muted,
                small,
                theme::DT_RIGHT | theme::DT_VCENTER | theme::DT_SINGLELINE,
            );

            // 字段标签（与输入框同一字号，垂直居中）
            let label = |text: &str, y: i32| {
                theme::draw_text(hdc, text, LABEL_X, y, LABEL_W, FIELD_H, p.muted, body, line);
            };
            label("设备名称 *", 104);
            label("配对码 *", 140);
            label("兜底扫描间隔（秒）", 224);
            label("同时传输数（1–8）", 260);
            label("主题", 296);
            theme::draw_text(hdc, "默认 10 秒，仅作兜底", 308, 224, 288, FIELD_H, p.muted, small, line);
            theme::draw_text(hdc, "越大越快，但更占带宽", 308, 260, 288, FIELD_H, p.muted, small, line);


            // 输入框圆角外框（内部由无边框 EDIT 子控件填充）；主题按钮为自绘分段选择
            for (idx, (x, y, w, h)) in [
                (FIELD_X, 104, FIELD_W, FIELD_H),
                (FIELD_X, 140, 240, FIELD_H),
                (FIELD_X, 224, 120, FIELD_H),
                (FIELD_X, 260, 120, FIELD_H),
                (44, 372, 536, 52),
                (44, 484, 536, 92),
            ]
            .into_iter()
            .enumerate()
            {
                // 校验失败的输入框用红色边框，配合下方说明直接指出哪个字段有问题。
                let field_idx = match idx {
                    0 => 1,
                    1 => 2,
                    2 => 3,
                    3 => 4,
                    _ => 0,
                };
                if field_idx != 0 && field_idx == error_field {
                    theme::draw_round(hdc, x, y, w, h, 8, p.danger);
                    theme::draw_round(hdc, x + 1, y + 1, w - 2, h - 2, 7, p.input_bg);
                } else {
                    theme::draw_input_frame(hdc, x, y, w, h);
                }
            }
            if !update_status.is_empty() {
                theme::draw_text(
                    hdc,
                    update_status,
                    44,
                    465,
                    CARD_W - 40,
                    18,
                    p.text,
                    body,
                    line | theme::DT_END_ELLIPSIS,
                );
            }
            theme::draw_divider(hdc, 0, 628, SETTINGS_W);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            EndPaint(hwnd, &ps);
        }
    }

    unsafe extern "system" fn settings_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_CREATE {
            let create = lparam as *const CREATESTRUCTW;
            let ptr = (*create).lpCreateParams as *mut Settings;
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
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Settings;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        let ctx = &mut *ptr;
        if message == WM_PAINT {
            let status = ctx
                .update_panel
                .as_ref()
                .map(|panel| panel.status())
                .unwrap_or("");
            paint_settings(hwnd, status, ctx.error_field);
            return 0;
        }
        match message {
            0x0024 => {
                // WM_GETMINMAXINFO：设置页内容为固定布局，限制最小尺寸避免拖小后裁切。
                let mmi = lparam as *mut windows_sys::Win32::UI::WindowsAndMessaging::MINMAXINFO;
                if !mmi.is_null() {
                    // 允许适度缩小（内容会滚动），但别缩到按钮都点不到。
                    (*mmi).ptMinTrackSize.x = theme::px(560);
                    (*mmi).ptMinTrackSize.y = theme::px(500);
                }
                0
            }
            WM_TIMER if wparam == SETTINGS_SHORTCUT_TIMER => {
                unsafe { KillTimer(hwnd, SETTINGS_SHORTCUT_TIMER) };
                let button = unsafe { GetDlgItem(hwnd, SETTINGS_SHORTCUT_BUTTON_ID as i32) };
                if !button.is_null() {
                    set_text(button, "放到桌面");
                }
                0
            }
            WM_TIMER if wparam == SETTINGS_COPY_TIMER => {
                unsafe { KillTimer(hwnd, SETTINGS_COPY_TIMER) };
                let button = unsafe { GetDlgItem(hwnd, 2006) };
                if !button.is_null() {
                    set_text(button, "复制");
                }
                0
            }
            WM_TIMER if wparam == native_update::UPDATE_TIMER_ID => {
                if let Some(panel) = ctx.update_panel.as_mut() {
                    panel.on_timer();
                }
                0
            }
            native_update::UPDATE_CHECK_DONE_MSG => {
                if let Some(panel) = ctx.update_panel.as_mut() {
                    panel.on_check_done(wparam);
                }
                0
            }
            WM_COMMAND => {
                match wparam & 0xffff {
                    2001 => settings_save(ctx),
                    2002 => {
                        // 走 WM_CLOSE，有未保存修改时先确认。
                        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                    }
                    UPDATE_CHECK_BUTTON_ID => {
                        if let Some(panel) = ctx.update_panel.as_mut() {
                            panel.check();
                        }
                    }
                    UPDATE_APPLY_BUTTON_ID => {
                        if let Some(panel) = ctx.update_panel.as_mut() {
                            panel.apply();
                        }
                    }
                    2004 => settings_import(ctx),
                    2011 => advanced_dialog(Arc::clone(&ctx.host), ctx.hwnd),
                    2005 => settings_generate(ctx),
                    2006 => settings_copy_secret(ctx),
                    2014 => {
                        let text = theme::text_of(ctx.update_details);
                        text_viewer(ctx.hwnd, "更新说明", &text);
                    }
                    2012 => {
                        // 恢复同步相关默认值（不覆盖设备名/配对码/忽略规则）。
                        set_text(ctx.scan, "10");
                        set_text(ctx.concurrency, "3");
                        select_theme(ctx.hwnd, THEME_SYSTEM_ID);
                        preview_theme(ctx, THEME_SYSTEM_ID);
                        ctx.error_field = 0;
                        unsafe { InvalidateRect(ctx.hwnd, std::ptr::null(), 0) };
                    }
                    2009 => {
                        // 打开程序数据目录（用户排查/备份日志与配置）。
                        let _ = std::process::Command::new("explorer")
                            .arg(&ctx.data_dir)
                            .spawn();
                    }
                    2010 => {
                        // 显示/隐藏配对码（配对码默认圆点遮挡）。
                        ctx.secret_visible = !ctx.secret_visible;
                        let ch = if ctx.secret_visible { 0 } else { 0x25CFusize };
                        unsafe { SendMessageW(ctx.secret, 0x00CC, ch, 0) };
                        unsafe { InvalidateRect(ctx.secret, std::ptr::null(), 1) };
                        let button = unsafe { GetDlgItem(ctx.hwnd, 2010) };
                        if !button.is_null() {
                            set_text(button, if ctx.secret_visible { "隐藏" } else { "显示" });
                        }
                    }
                    SETTINGS_SHORTCUT_BUTTON_ID => settings_shortcut(ctx),
                    THEME_SYSTEM_ID | THEME_LIGHT_ID | THEME_DARK_ID => {
                        preview_theme(ctx, (wparam & 0xffff) as usize);
                    }
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                if !ctx.saved && settings_dirty(ctx) {
                    if !confirm(
                        hwnd,
                        "放弃修改",
                        "设置有尚未保存的修改，确定放弃并关闭？",
                    ) {
                        return 0;
                    }
                }
                unsafe { DestroyWindow(hwnd) };
                0
            }
            WM_DESTROY => {
                if let Some(panel) = ctx.update_panel.as_mut() {
                    panel.cleanup();
                }
                restore_original_theme(ctx);
                unsafe {
                    KillTimer(hwnd, SETTINGS_COPY_TIMER);
                    KillTimer(hwnd, SETTINGS_SHORTCUT_TIMER);
                    PostQuitMessage(0);
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        }
    }

    fn settings_generate(ctx: &Settings) {
        // 生成新的配对码并填入输入框，点「保存」后生效。
        let current = unsafe { theme::text_of(ctx.secret) };
        if !current.trim().is_empty()
            && !confirm(
                ctx.hwnd,
                "重新生成配对码",
                "生成新配对码后，其他设备需要填写新的配对码才能同步。\r\n\r\n确定替换当前输入框中的配对码？",
            )
        {
            return;
        }
        let secret = crate::identity::new_cluster_secret();
        set_text(ctx.secret, &secret);
    }

    fn settings_copy_secret(ctx: &Settings) {
        let secret = unsafe { theme::text_of(ctx.secret) };
        if secret.trim().is_empty() {
            message(
                ctx.hwnd,
                "还没有配对码",
                "请先点「生成」或填写配对码，再复制给其他设备。",
                true,
            );
            unsafe { theme::focus_control(ctx.secret) };
            return;
        }
        if copy_to_clipboard(ctx.hwnd, &secret) {
            unsafe {
                let button = GetDlgItem(ctx.hwnd, 2006);
                if !button.is_null() {
                    set_text(button, "已复制");
                    SetTimer(ctx.hwnd, SETTINGS_COPY_TIMER, 1500, None);
                }
            }
        } else {
            message(
                ctx.hwnd,
                "复制失败",
                "无法写入剪贴板，请手动选中复制配对码。",
                true,
            );
        }
    }

    fn settings_shortcut(ctx: &Settings) {
        match crate::shortcut::create_with_icon(&ctx.data_dir) {
            Ok(_) => {
                unsafe {
                    let button = GetDlgItem(ctx.hwnd, SETTINGS_SHORTCUT_BUTTON_ID as i32);
                    if !button.is_null() {
                        set_text(button, "已放到桌面");
                        SetTimer(ctx.hwnd, SETTINGS_SHORTCUT_TIMER, 1800, None);
                    }
                }
            }
            Err(err) => message(ctx.hwnd, "放到桌面", &format!("{err}"), true),
        }
    }

    fn settings_import(ctx: &Settings) {
        let Some(path) = pick_config_file(ctx.hwnd) else {
            return;
        };
        if !confirm(
            ctx.hwnd,
            "导入旧配置",
            "导入会覆盖当前设备名、配对码、共享文件夹与忽略规则（保留本机界面令牌与端口）。\r\n\r\n确定继续？",
        ) {
            return;
        }
        match ctx.host.import_config_file(&path) {
            Ok(result) => {
                let folders = result.get("folders").and_then(|v| v.as_i64()).unwrap_or(0);
                let name = result
                    .get("device_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                message(
                    ctx.hwnd,
                    "已导入配置",
                    &format!(
                        "设备名：{name}\r\n共享文件夹：{folders} 个\r\n\r\n设置窗口将关闭，重新打开后显示新配置。"
                    ),
                    false,
                );
                unsafe { DestroyWindow(ctx.hwnd) };
            }
            Err(err) => message(ctx.hwnd, "导入失败", &format!("{err}"), true),
        }
    }

    fn pick_config_file(parent: HWND) -> Option<PathBuf> {
        use windows_sys::Win32::UI::Controls::Dialogs::{
            GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_PATHMUSTEXIST,
            OPENFILENAMEW,
        };
        let filter: Vec<u16> = "LanSync 配置 (config.json)\0*.json\0所有文件 (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect();
        let title: Vec<u16> = "选择旧版 config.json"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut buf = [0u16; 1024];
        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = parent;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY;
        let ok = unsafe { GetOpenFileNameW(&mut ofn) };
        if ok == 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if len == 0 {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }

    // ------------------------------------------------------------------ 文本查看器
    const VIEWER_CLASS: &str = "LanSyncTextViewer";
    static VIEWER_REGISTERED: AtomicBool = AtomicBool::new(false);

    struct Viewer {
        hwnd: HWND,
        edit: HWND,
    }

    fn paint_viewer(hwnd: HWND) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let (content_w, content_h) = theme::scroll_content_size(hwnd, rc.right, rc.bottom);
            let saved = theme::scroll_paint_begin(hwnd, hdc);
            theme::paint_dialog_shell(hdc, content_w, content_h, "更新说明", "完整更新内容（可复制）");
            theme::draw_input_frame(hdc, 24, 84, 632, 320);
            theme::draw_divider(hdc, 0, 418, 680);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            EndPaint(hwnd, &ps);
        }
    }

    unsafe extern "system" fn viewer_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_CREATE {
            let create = lparam as *const CREATESTRUCTW;
            let ptr = (*create).lpCreateParams as *mut Viewer;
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
            paint_viewer(hwnd);
            return 0;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        match message {
            WM_COMMAND => {
                if wparam & 0xffff == 3202 {
                    unsafe { DestroyWindow(hwnd) };
                }
                0
            }
            WM_CLOSE => {
                unsafe { DestroyWindow(hwnd) };
                0
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        }
    }

    /// 弹出可滚动的文本查看器（用于完整更新说明/长错误）。
    fn text_viewer(parent: HWND, title: &str, text: &str) {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide(VIEWER_CLASS);
            if !VIEWER_REGISTERED.swap(true, Ordering::SeqCst) {
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(viewer_proc),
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
            let mut ctx = Box::new(Viewer {
                hwnd: std::ptr::null_mut(),
                edit: std::ptr::null_mut(),
            });
            let ptr = &mut *ctx as *mut Viewer;
            let title_w = wide(title);
            let style = WS_OVERLAPPEDWINDOW & !WS_MAXIMIZEBOX & !WS_MINIMIZEBOX;
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title_w.as_ptr(),
                style,
                0,
                0,
                theme::px(696),
                theme::px(480),
                parent,
                std::ptr::null_mut(),
                instance,
                ptr as *const core::ffi::c_void,
            );
            if hwnd.is_null() {
                return;
            }
            theme::fit_client_size(hwnd, 680, 460);
            theme::center_window(hwnd, parent);
            ctx.edit = theme::create_input(hwnd, "", true);
            SendMessageW(ctx.edit, 0x00CF, 1, 0); // EM_SETREADONLY
            theme::place_multiline_input(ctx.edit, 26, 86, 628, 316);
            set_text(ctx.edit, text);
            theme::refresh_multiline_scrollbar(ctx.edit);
            theme::create_button(hwnd, "关闭", 568, 424, 88, 32, 3202, ButtonKind::Secondary);
            ShowWindow(hwnd, SW_SHOW);
            theme::focus_control(ctx.edit);
            run_modal(hwnd, parent, 3202);
            drop(ctx);
        }
    }

    // ------------------------------------------------------------------ 高级设置
    const ADV_CLASS: &str = "LanSyncAdvancedSettings";
    const ADV_W: i32 = 520;
    const ADV_H: i32 = 322;
    static ADV_REGISTERED: AtomicBool = AtomicBool::new(false);

    struct Advanced {
        host: Arc<Orchestrator>,
        hwnd: HWND,
        max_file: HWND,
        tombstone: HWND,
        trash_days: HWND,
        max_conflicts: HWND,
    }

    fn adv_paint(hwnd: HWND) {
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
                "清理与容量",
                "清理与容量策略；端口请编辑 config.json 后重启生效",
            );
            let p = theme::palette();
            let body = theme::ui_fonts().body;
            let small = theme::ui_fonts().small;
            let line = theme::DT_LEFT | theme::DT_VCENTER | theme::DT_SINGLELINE;
            for (label, y, hint) in [
                ("单文件上限（MB）", 92, "0 表示不限制"),
                ("墓碑保留（天）", 132, "删除记录保留时长"),
                ("回收区保留（天）", 172, "超期自动清理"),
                ("最大冲突副本数", 212, "同一文件最多保留份数"),
            ] {
                theme::draw_text(hdc, label, 24, y, 150, FIELD_H, p.muted, body, line);
                theme::draw_input_frame(hdc, 180, y, 120, FIELD_H);
                theme::draw_text(hdc, hint, 316, y, 180, FIELD_H, p.muted, small, line);
            }
            theme::draw_text(
                hdc,
                "当前端口：同步 8788 / 界面 8787（如需修改请编辑 config.json 后重启）",
                24,
                250,
                ADV_W - 48,
                16,
                p.muted,
                small,
                line | theme::DT_END_ELLIPSIS,
            );
            theme::draw_divider(hdc, 0, 272, ADV_W);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            EndPaint(hwnd, &ps);
        }
    }

    fn adv_save(ctx: &mut Advanced) {
        let parse = |text: String, lo: i64, hi: i64, label: &str, control: HWND| -> Option<i64> {
            match text.trim().parse::<i64>() {
                Ok(v) if (lo..=hi).contains(&v) => Some(v),
                _ => {
                    message(
                        ctx.hwnd,
                        "高级设置未保存",
                        &format!("{label}应为 {lo}–{hi} 之间的整数。"),
                        true,
                    );
                    unsafe { theme::focus_control(control) };
                    None
                }
            }
        };
        let Some(max_file) = parse(
            unsafe { theme::text_of(ctx.max_file) },
            0,
            1_048_576,
            "单文件上限（MB）",
            ctx.max_file,
        ) else {
            return;
        };
        let Some(tombstone) = parse(
            unsafe { theme::text_of(ctx.tombstone) },
            1,
            3650,
            "墓碑保留天数",
            ctx.tombstone,
        ) else {
            return;
        };
        let Some(trash_days) = parse(
            unsafe { theme::text_of(ctx.trash_days) },
            1,
            3650,
            "回收区保留天数",
            ctx.trash_days,
        ) else {
            return;
        };
        let Some(max_conflicts) = parse(
            unsafe { theme::text_of(ctx.max_conflicts) },
            1,
            1000,
            "最大冲突副本数",
            ctx.max_conflicts,
        ) else {
            return;
        };
        let patch = json!({
            "max_file_size_mb": max_file,
            "tombstone_days": tombstone,
            "trash_days": trash_days,
            "max_conflicts": max_conflicts,
        });
        match ctx.host.update_settings(&patch) {
            Ok(_) => unsafe {
                DestroyWindow(ctx.hwnd);
            },
            Err(err) => message(ctx.hwnd, "高级设置未保存", &format!("{err}"), true),
        }
    }

    unsafe extern "system" fn adv_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_CREATE {
            let create = lparam as *const CREATESTRUCTW;
            let ptr = (*create).lpCreateParams as *mut Advanced;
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
            adv_paint(hwnd);
            return 0;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Advanced;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        let ctx = &mut *ptr;
        match message {
            WM_COMMAND => {
                match wparam & 0xffff {
                    3101 => adv_save(ctx),
                    3102 => unsafe {
                        DestroyWindow(hwnd);
                    },
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                unsafe { DestroyWindow(hwnd) };
                0
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        }
    }

    fn advanced_dialog(host: Arc<Orchestrator>, parent: HWND) {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide(ADV_CLASS);
            if !ADV_REGISTERED.swap(true, Ordering::SeqCst) {
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(adv_proc),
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
            let state = host.snapshot();
            let config = state.get("config").cloned().unwrap_or(Value::Null);
            let get_int = |key: &str, fallback: i64| config.get(key).and_then(|v| v.as_i64()).unwrap_or(fallback);
            let mut ctx = Box::new(Advanced {
                host,
                hwnd: std::ptr::null_mut(),
                max_file: std::ptr::null_mut(),
                tombstone: std::ptr::null_mut(),
                trash_days: std::ptr::null_mut(),
                max_conflicts: std::ptr::null_mut(),
            });
            let ptr = &mut *ctx as *mut Advanced;
            let title = wide("LanSync 高级设置");
            let style = WS_OVERLAPPEDWINDOW & !WS_MAXIMIZEBOX & !WS_MINIMIZEBOX;
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                style,
                0,
                0,
                theme::px(ADV_W + 16),
                theme::px(ADV_H + 16),
                parent,
                std::ptr::null_mut(),
                instance,
                ptr as *const core::ffi::c_void,
            );
            if hwnd.is_null() {
                return;
            }
            theme::fit_client_size(hwnd, ADV_W, ADV_H);
            theme::center_window(hwnd, parent);
            let make_input = |value: i64, y: i32| {
                let input = theme::create_input(hwnd, "", false);
                theme::place_input(input, 180, y, 120, FIELD_H);
                set_text(input, &value.to_string());
                theme::set_max_len(input, 8);
                input
            };
            ctx.max_file = make_input(get_int("max_file_size_mb", 0), 92);
            ctx.tombstone = make_input(get_int("tombstone_days", 30), 132);
            ctx.trash_days = make_input(get_int("trash_days", 30), 172);
            ctx.max_conflicts = make_input(get_int("max_conflicts", 10), 212);
            theme::create_button(hwnd, "保存", 328, 284, 84, 32, 3101, ButtonKind::Primary);
            theme::create_button(hwnd, "取消", 420, 284, 76, 32, 3102, ButtonKind::Secondary);
            ShowWindow(hwnd, SW_SHOW);
            theme::focus_control(ctx.max_file);
            theme::run_modal_loop(hwnd, parent, 3101);
            drop(ctx);
        }
    }

    pub(super) fn settings(host: Arc<Orchestrator>, parent: HWND, data_dir: PathBuf) -> bool {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide(SETTINGS_CLASS);
            if !SETTINGS_REGISTERED.swap(true, Ordering::SeqCst) {
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(settings_proc),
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
            let state = host.snapshot();
            let config = state.get("config").cloned().unwrap_or(Value::Null);
            if let Some(mode) = config.get("theme").and_then(|value| value.as_str()) {
                theme::set_theme_mode(mode);
                if !parent.is_null() {
                    theme::apply_window(parent);
                    windows_sys::Win32::Graphics::Gdi::InvalidateRect(parent, std::ptr::null(), 1);
                }
            }
            let get_str = |key: &str, fallback: &str| {
                config
                    .get(key)
                    .and_then(|value| value.as_str())
                    .unwrap_or(fallback)
                    .to_string()
            };
            let original_theme =
                crate::config::normalize_theme(&get_str("theme", "system")).to_string();
            let mut ctx = Box::new(Settings {
                host,
                data_dir,
                parent,
                hwnd: std::ptr::null_mut(),
                name: std::ptr::null_mut(),
                secret: std::ptr::null_mut(),
                scan: std::ptr::null_mut(),
                concurrency: std::ptr::null_mut(),
                ignore: std::ptr::null_mut(),
                update: std::ptr::null_mut(),
                update_details: std::ptr::null_mut(),
                update_panel: None,
                original_theme,
                original_name: String::new(),
                original_secret: String::new(),
                original_scan: String::new(),
                original_concurrency: String::new(),
                original_ignore: String::new(),
                original_update: true,
                saved: false,
                secret_visible: false,
                error_field: 0,
            });
            let ptr = &mut *ctx as *mut Settings;
            let title = wide("LanSync 设置");
            let style = WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX & !WS_MINIMIZEBOX;
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                style,
                0,
                0,
                theme::px(SETTINGS_W + 16),
                theme::px(SETTINGS_H + 16),
                parent,
                std::ptr::null_mut(),
                instance,
                ptr as *const core::ffi::c_void,
            );
            if hwnd.is_null() {
                return false;
            }
            theme::fit_client_size(hwnd, SETTINGS_W, SETTINGS_H);
            theme::center_window(hwnd, parent);
            let card = theme::palette().card;

            ctx.name = theme::create_input(hwnd, "", false);
            theme::place_input(ctx.name, FIELD_X, 104, FIELD_W, FIELD_H);
            let device_name = get_str("device_name", "");
            set_text(ctx.name, &device_name);
            theme::set_cue(ctx.name, "例如：书房电脑（最多 32 字）");
            theme::set_max_len(ctx.name, 32);

            ctx.secret = theme::create_input(hwnd, "", false);
            theme::place_input(ctx.secret, FIELD_X, 140, 240, FIELD_H);
            // 默认用圆点遮挡配对码；点「显示」可临时查看（复制不依赖可见）。
            SendMessageW(ctx.secret, 0x00CC, 0x25CF, 0); // EM_SETPASSWORDCHAR '●'
            let secret = get_str("cluster_secret", "");
            set_text(ctx.secret, &secret);
            theme::set_cue(ctx.secret, "至少 6 位");
            theme::set_max_len(ctx.secret, 128);
            let generate = theme::create_button(hwnd, "生成", 424, 140, 62, FIELD_H, 2005, ButtonKind::Secondary);
            theme::set_button_bg(generate, card);
            let copy = theme::create_button(hwnd, "复制", 490, 140, 58, FIELD_H, 2006, ButtonKind::Secondary);
            theme::set_button_bg(copy, card);
            let reveal = theme::create_button(hwnd, "显示", 552, 140, 44, FIELD_H, 2010, ButtonKind::Secondary);
            theme::set_button_bg(reveal, card);

            ctx.scan = theme::create_input(hwnd, "", false);
            theme::place_input(ctx.scan, FIELD_X, 224, 120, FIELD_H);
            let scan = config
                .get("scan_interval")
                .and_then(|v| v.as_f64())
                .unwrap_or(10.0);
            set_text(ctx.scan, &format!("{scan:.0}"));
            theme::set_cue(ctx.scan, "1–60，默认 10");
            theme::set_max_len(ctx.scan, 5);

            ctx.concurrency = theme::create_input(hwnd, "", false);
            theme::place_input(ctx.concurrency, FIELD_X, 260, 120, FIELD_H);
            let concurrency = config
                .get("max_concurrency")
                .and_then(|v| v.as_i64())
                .unwrap_or(3);
            set_text(ctx.concurrency, &concurrency.to_string());
            theme::set_cue(ctx.concurrency, "1–8");
            theme::set_max_len(ctx.concurrency, 2);

            let reset = theme::create_button(hwnd, "恢复默认值", CARD_X + CARD_W - 108, 196, 96, 24, 2012, ButtonKind::Secondary);
            theme::set_button_bg(reset, card);

            // 主题：跟随系统 / 浅色 / 深色（分段选择，保存后立即生效）
            let theme_value = get_str("theme", "system");
            let theme_value = crate::config::normalize_theme(&theme_value);
            for (id, key, label, x) in [
                (THEME_SYSTEM_ID, "system", "跟随系统", FIELD_X),
                (THEME_LIGHT_ID, "light", "浅色", FIELD_X + 112),
                (THEME_DARK_ID, "dark", "深色", FIELD_X + 224),
            ] {
                let choice = theme::create_choice(
                    hwnd,
                    label,
                    x,
                    296,
                    104,
                    FIELD_H,
                    id,
                    theme_value == key,
                );
                theme::set_choice_bg(choice, card);
            }

            // 按视觉顺序创建控件，Tab 焦点顺序从上到下
            ctx.ignore = theme::create_input(hwnd, "", true);
            theme::place_multiline_input(ctx.ignore, 44, 372, 536, 52);
            let patterns = config
                .get("ignore_patterns")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|value| value.as_str())
                        .collect::<Vec<_>>()
                        .join("\r\n")
                })
                .unwrap_or_default();
            set_text(ctx.ignore, &patterns);
            theme::refresh_multiline_scrollbar(ctx.ignore);
            theme::set_max_len(ctx.ignore, 16384);

            // 软件更新内嵌卡片：说明框只读、按钮与自动检查开关都在同一张卡片里。
            ctx.update_details = theme::create_input(hwnd, "", true);
            SendMessageW(ctx.update_details, 0x00CF, 1, 0); // EM_SETREADONLY
            theme::place_multiline_input(ctx.update_details, 44, 484, 536, 92);
            theme::refresh_multiline_scrollbar(ctx.update_details);
            // 更新说明最多 8000 字（updater 侧上限），这里给足，不能截断后误导用户。
            theme::set_max_len(ctx.update_details, 16384);

            let check_button = theme::create_button(
                hwnd,
                "检查更新",
                44,
                580,
                104,
                32,
                UPDATE_CHECK_BUTTON_ID,
                ButtonKind::Secondary,
            );
            theme::set_button_bg(check_button, card);
            let apply_button = theme::create_button(
                hwnd,
                "立即更新",
                156,
                580,
                104,
                32,
                UPDATE_APPLY_BUTTON_ID,
                ButtonKind::Primary,
            );
            theme::set_button_bg(apply_button, card);
            theme::create_button(hwnd, "查看全部", 268, 580, 100, 32, 2014, ButtonKind::Secondary);
            ctx.update = theme::create_checkbox(hwnd, "自动检查更新（每6小时）");
            place(ctx.update, 388, 584, 192, 24);
            theme::set_check_bg(ctx.update, card);
            let update_enabled = config
                .get("update_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            theme::set_checked(ctx.update, update_enabled);

            theme::create_button(hwnd, "导入旧配置", 24, 640, 132, 32, 2004, ButtonKind::Secondary);
            theme::create_button(
                hwnd,
                "放到桌面",
                164,
                640,
                100,
                32,
                SETTINGS_SHORTCUT_BUTTON_ID,
                ButtonKind::Secondary,
            );
            theme::create_button(hwnd, "数据目录", 272, 640, 92, 32, 2009, ButtonKind::Secondary);
            theme::create_button(hwnd, "高级…", 372, 640, 66, 32, 2011, ButtonKind::Secondary);
            theme::create_button(hwnd, "保存", 444, 640, 88, 32, 2001, ButtonKind::Primary);
            theme::create_button(hwnd, "取消", 540, 640, 60, 32, 2002, ButtonKind::Secondary);

            // 记录初始值，用于关闭时提示未保存修改。
            ctx.original_name = theme::text_of(ctx.name);
            ctx.original_secret = theme::text_of(ctx.secret);
            ctx.original_scan = theme::text_of(ctx.scan);
            ctx.original_concurrency = theme::text_of(ctx.concurrency);
            ctx.original_ignore = theme::text_of(ctx.ignore);
            ctx.original_update = update_enabled;

            ctx.update_panel = Some(UpdatePanel::new(Arc::clone(&ctx.host), hwnd, ctx.update_details));
            ShowWindow(hwnd, SW_SHOW);
            theme::focus_control(ctx.name);
            run_modal(hwnd, parent, 2001);
            drop(ctx);
            true
        }
    }

    // ------------------------------------------------------------------ 回收区
    const TRASH_TIMER: usize = 2120;
    const TRASH_REFRESH_MS: u32 = 2000;

    struct Trash {
        host: Arc<Orchestrator>,
        hwnd: HWND,
        list: HWND,
        status: HWND,
        empty: HWND,
        /// (folder_id, stamp, relpath, 文件夹显示名, 完整路径)
        rows: Vec<(String, String, String, String, String)>,
        last_sig: String,
        hover_saved: Option<String>,
    }

    fn trash_sig(ctx: &Trash) -> String {
        serde_json::to_string(&ctx.host.list_trash()).unwrap_or_default()
    }

    fn trash_auto_refresh(ctx: &mut Trash) {
        let sig = trash_sig(ctx);
        if sig != ctx.last_sig {
            trash_reload(ctx);
        }
    }

    fn trash_reload(ctx: &mut Trash) {
        let prev_index = unsafe { SendMessageW(ctx.list, LB_GETCURSEL, 0, 0) };
        let prev_key = if prev_index >= 0 {
            ctx.rows.get(prev_index as usize).map(|(folder_id, stamp, relpath, _, _)| {
                (folder_id.clone(), stamp.clone(), relpath.clone())
            })
        } else {
            None
        };
        ctx.last_sig = trash_sig(ctx);
        ctx.rows.clear();
        unsafe { SendMessageW(ctx.list, LB_RESETCONTENT, 0, 0) };
        let entries = ctx.host.list_trash();
        let this_year = chrono::Local::now().format("%Y").to_string();
        if let Some(items) = entries.as_array() {
            for entry in items {
                let mut folder = entry
                    .get("folder_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let folder_path = entry
                    .get("folder_path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if folder.is_empty() {
                    folder = "已移除的文件夹".to_string();
                } else if !folder_path.is_empty() {
                    // 同名文件夹用路径末尾目录名区分（如「照片 [docs]」）。
                    let tail = folder_path
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or("");
                    if !tail.is_empty() && tail != folder {
                        folder = format!("{folder} [{tail}]");
                    }
                }
                let folder_id = entry
                    .get("folder_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let stamp = entry
                    .get("stamp")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let relpath = entry
                    .get("relpath")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let size = entry.get("size").and_then(|v| v.as_i64()).unwrap_or(0);
                let deleted_at = entry
                    .get("deleted_at")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let when = chrono::DateTime::from_timestamp(deleted_at as i64, 0)
                    .map(|t| {
                        let local = t.with_timezone(&chrono::Local);
                        if local.format("%Y").to_string() == this_year {
                            local.format("%m-%d %H:%M").to_string()
                        } else {
                            local.format("%Y-%m-%d %H:%M").to_string()
                        }
                    })
                    .unwrap_or_else(|| "?".to_string());
                let size_text = crate::util::format_bytes(size.max(0) as f64);
                // 两行显示：第一行文件名，第二行所在文件夹 + 大小 + 删除时间。
                let display = format!(
                    "{}\n{}  ·  {}  ·  删除于 {}",
                    relpath, folder, size_text, when
                );
                let wide = wide(&display);
                unsafe { SendMessageW(ctx.list, LB_ADDSTRING, 0, wide.as_ptr() as LPARAM) };
                let full_path = if folder_path.is_empty() {
                    relpath.clone()
                } else {
                    let sep = if folder_path.contains('\\') { '\\' } else { '/' };
                    format!(
                        "{}{}{}",
                        folder_path.trim_end_matches(['/', '\\']),
                        sep,
                        relpath
                    )
                };
                ctx.rows.push((folder_id, stamp, relpath, folder, full_path));
            }
        }
        if !ctx.rows.is_empty() {
            // 刷新/删除后优先按原选中条目（folder+stamp+relpath）保持选中，
            // 原来那条不见了再回落到原索引/最后一条，避免跳到另一个文件。
            // 原来选中的条目还在就继续选中；如果它刚被恢复/删除，则清空选中，
            // 不自动跳到相邻文件（避免连续误删下一个文件）。
            let found = prev_key.as_ref().and_then(|(f, s, r)| {
                ctx.rows
                    .iter()
                    .position(|row| &row.0 == f && &row.1 == s && &row.2 == r)
            });
            let index = match (found, prev_key.is_some()) {
                (Some(i), _) => Some(i),
                (None, true) => None,
                (None, false) => Some(0),
            };
            if let Some(index) = index {
                unsafe { SendMessageW(ctx.list, 0x0186, index, 0) };
            } else {
                unsafe { SendMessageW(ctx.list, 0x0186, usize::MAX, 0) }; // LB_SETCURSEL -1
            }
        }
        if !ctx.empty.is_null() {
            unsafe { ShowWindow(ctx.empty, if ctx.rows.is_empty() { SW_SHOW } else { SW_HIDE }) };
        }
        let status = if ctx.rows.is_empty() {
            "回收区是空的。删除传播的文件会先保留在这里，可恢复或永久删除。".to_string()
        } else {
            format!(
                "共 {} 个文件。恢复会同步给其他电脑；删除/清空为永久删除，不进系统回收站。",
                ctx.rows.len()
            )
        };
        set_text(ctx.status, &status);
        refresh_trash_buttons(ctx);
    }

    fn refresh_trash_buttons(ctx: &Trash) {
        let has_rows = !ctx.rows.is_empty();
        let selected =
            unsafe { SendMessageW(ctx.list, LB_GETCURSEL, 0, 0) } >= 0;
        unsafe { theme::enable_control(ctx.hwnd, 2101, selected) };
        unsafe { theme::enable_control(ctx.hwnd, 2104, selected) };
        unsafe { theme::enable_control(ctx.hwnd, 2105, has_rows) };
    }

    fn trash_restore(ctx: &mut Trash) {
        let selected = unsafe { SendMessageW(ctx.list, LB_GETCURSEL, 0, 0) };
        if selected < 0 {
            message(ctx.hwnd, "回收区", "请先选中一个文件。", true);
            return;
        }
        let index = selected as usize;
        let Some((folder_id, stamp, relpath, _, _)) = ctx.rows.get(index).cloned() else {
            return;
        };
        match ctx.host.restore_trash(&folder_id, &stamp, &relpath) {
            Ok(_) => {
                message(
                    ctx.hwnd,
                    "已恢复",
                    &format!("{relpath}\r\n\r\n已放回原路径，并会同步给其他电脑。"),
                    false,
                );
                trash_reload(ctx);
            }
            Err(err) => message(ctx.hwnd, "恢复失败", &format!("{err}"), true),
        }
    }

    fn trash_delete(ctx: &mut Trash) {
        let selected = unsafe { SendMessageW(ctx.list, LB_GETCURSEL, 0, 0) };
        if selected < 0 {
            message(ctx.hwnd, "回收区", "请先选中一个文件。", true);
            return;
        }
        let index = selected as usize;
        let Some((folder_id, stamp, relpath, _, _)) = ctx.rows.get(index).cloned() else {
            return;
        };
        if !confirm(
            ctx.hwnd,
            "永久删除",
            &format!("永久删除回收区里的这个文件？\r\n\r\n{relpath}\r\n\r\n删除后无法再从 LanSync 恢复。"),
        ) {
            return;
        }
        match ctx.host.delete_trash(&folder_id, &stamp, &relpath) {
            Ok(_) => trash_reload(ctx),
            Err(err) => message(ctx.hwnd, "删除失败", &format!("{err}"), true),
        }
    }

    fn trash_clear(ctx: &mut Trash) {
        if ctx.rows.is_empty() {
            message(ctx.hwnd, "回收区", "回收区已经是空的。", false);
            return;
        }
        if !confirm(
            ctx.hwnd,
            "清空回收区",
            &format!(
                "永久删除回收区里全部 {} 个文件？\r\n\r\n清空后无法再从 LanSync 恢复。",
                ctx.rows.len()
            ),
        ) {
            return;
        }
        let result = ctx.host.clear_trash();
        let removed = result
            .get("removed")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        trash_reload(ctx);
        message(
            ctx.hwnd,
            "已清空",
            &format!("已永久删除 {removed} 个文件。"),
            false,
        );
    }

    fn paint_trash(hwnd: HWND) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let (content_w, content_h) = theme::scroll_content_size(hwnd, rc.right, rc.bottom);
            let saved = theme::scroll_paint_begin(hwnd, hdc);
            theme::paint_dialog_shell(hdc, content_w, content_h, "已删除文件", "删除的文件先保留在这里，可恢复或永久删除（Esc 关闭）");
            theme::draw_input_frame(hdc, 24, 84, 832, 340);
            theme::draw_divider(hdc, 0, 458, 880);
            theme::paint_focus_outline(hwnd, hdc);
            theme::scroll_paint_end(hdc, saved);
            EndPaint(hwnd, &ps);
        }
    }

    unsafe extern "system" fn trash_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_CREATE {
            let create = lparam as *const CREATESTRUCTW;
            let ptr = (*create).lpCreateParams as *mut Trash;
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
            paint_trash(hwnd);
            return 0;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Trash;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        let ctx = &mut *ptr;
        match message {
            theme::LIST_HOVER_MSG => {
                if wparam == 0 {
                    if let Some(saved) = ctx.hover_saved.take() {
                        set_text(ctx.status, &saved);
                    }
                } else {
                    let text = theme::listbox_item_text(ctx.list, (wparam - 1) as usize);
                    if !text.is_empty() {
                        if ctx.hover_saved.is_none() {
                            ctx.hover_saved = Some(theme::text_of(ctx.status));
                        }
                        set_text(ctx.status, &format!("悬停：{text}"));
                    }
                }
                0
            }
            WM_TIMER if wparam == TRASH_TIMER => {
                trash_auto_refresh(ctx);
                0
            }
            WM_COMMAND => {
                let id = wparam & 0xffff;
                let code = (wparam >> 16) & 0xffff;
                if id == 2100 && code == 1 {
                    refresh_trash_buttons(ctx);
                    // 选中条目时状态栏显示完整路径，长路径也能确认是哪个文件。
                    let sel = SendMessageW(ctx.list, LB_GETCURSEL, 0, 0);
                    if sel >= 0 {
                        if let Some(row) = ctx.rows.get(sel as usize) {
                            if !row.4.is_empty() {
                                set_text(ctx.status, &format!("选中：{}", row.4));
                            }
                        }
                    } else if !ctx.rows.is_empty() {
                        set_text(
                            ctx.status,
                            &format!(
                                "共 {} 个文件。恢复会同步给其他电脑；删除/清空为永久删除，不进系统回收站。",
                                ctx.rows.len()
                            ),
                        );
                    }
                    return 0;
                }
                match id {
                    2101 => trash_restore(ctx),
                    2102 => trash_reload(ctx),
                    2103 => { unsafe { DestroyWindow(hwnd) }; } ,
                    2104 => trash_delete(ctx),
                    2105 => trash_clear(ctx),
                    _ => {}
                }
                0
            }
            WM_DESTROY => {
                unsafe {
                    KillTimer(hwnd, TRASH_TIMER);
                    PostQuitMessage(0);
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        }
    }

    pub(super) fn trash(host: Arc<Orchestrator>, parent: HWND) -> bool {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide(TRASH_CLASS);
            if !TRASH_REGISTERED.swap(true, Ordering::SeqCst) {
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(trash_proc),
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
            let mut ctx = Box::new(Trash {
                host,
                hwnd: std::ptr::null_mut(),
                list: std::ptr::null_mut(),
                status: std::ptr::null_mut(),
                empty: std::ptr::null_mut(),
                rows: Vec::new(),
                last_sig: String::new(),
                hover_saved: None,
            });
            let ptr = &mut *ctx as *mut Trash;
            let title = wide("LanSync 回收区");
            let style = WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX & !WS_MINIMIZEBOX;
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                style,
                0,
                0,
                theme::px(900),
                theme::px(560),
                parent,
                std::ptr::null_mut(),
                instance,
                ptr as *const core::ffi::c_void,
            );
            if hwnd.is_null() {
                return false;
            }
            theme::fit_client_size(hwnd, 880, 520);
            theme::center_window(hwnd, parent);
            ctx.list = theme::create_listbox_id(hwnd, 2100);
            theme::attach_list_hover(ctx.list);
            theme::set_listbox_row_height(ctx.list, 44);
            place(ctx.list, 26, 86, 828, 336);
            ctx.empty = theme::create_empty_state(hwnd, 5, "回收区是空的\r\n删除传播的文件会先保留在这里");
            place(ctx.empty, 300, 160, 280, 170);
            ctx.status = theme::create_label(hwnd, "");
            place(ctx.status, 24, 436, 832, 22);
            // 危险操作（删除/清空）放左侧，安全操作（恢复/刷新/关闭）放右侧，拉开间距防误点。
            theme::create_button(hwnd, "删除", 24, 472, 84, 32, 2104, ButtonKind::Danger);
            theme::create_button(hwnd, "清空", 116, 472, 84, 32, 2105, ButtonKind::Danger);
            theme::create_button(hwnd, "恢复", 556, 472, 84, 32, 2101, ButtonKind::Primary);
            theme::create_button(hwnd, "刷新", 648, 472, 84, 32, 2102, ButtonKind::Secondary);
            theme::create_button(hwnd, "关闭", 740, 472, 84, 32, 2103, ButtonKind::Secondary);
            trash_reload(&mut ctx);
            SetTimer(hwnd, TRASH_TIMER, TRASH_REFRESH_MS, None);
            ShowWindow(hwnd, SW_SHOW);
            theme::focus_control(ctx.list);
            run_modal(hwnd, parent, 2103);
            drop(ctx);
            true
        }
    }
}

pub fn settings(host: Arc<Orchestrator>, parent: isize, data_dir: PathBuf) -> bool {
    #[cfg(windows)]
    {
        return imp::settings(host, parent as _, data_dir);
    }
    #[cfg(not(windows))]
    {
        let _ = (host, parent, data_dir);
        false
    }
}

pub fn trash(host: Arc<Orchestrator>, parent: isize) -> bool {
    #[cfg(windows)]
    {
        return imp::trash(host, parent as _);
    }
    #[cfg(not(windows))]
    {
        let _ = (host, parent);
        false
    }
}

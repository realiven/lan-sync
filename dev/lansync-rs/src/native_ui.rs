//! 原生 Win32 主窗口（1.0.0）：自绘卡片式界面。
//!
//! 浅色背景 + 白色圆角卡片、主色蓝按钮、状态点、KPI 卡片、传输进度条；
//! GDI 双缓冲自绘，只依赖 windows-sys，无浏览器内核/GUI 框架。
//! 窗口可见时每秒刷新；隐藏到托盘停表。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::orchestrator::Orchestrator;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush,
        DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, GetMonitorInfoW, GetStockObject,
        InvalidateRect, MonitorFromWindow, SelectObject, SetBkMode, SetTextColor, RoundRect, HDC,
        HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, SRCCOPY, ScreenToClient,
        TRANSPARENT, NULL_PEN,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    };
    use windows_sys::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, DestroyWindow, GetClientRect,
        GetCursorPos, GetMessageW, GetWindowLongPtrW, GetWindowPlacement, GetSystemMetrics,
        GetWindowRect, IsZoomed, KillTimer, LoadCursorW,
        PostQuitMessage, RegisterClassW, SetTimer, SetWindowLongPtrW,
        SetCursor, ShowWindow, SystemParametersInfoW, TranslateMessage, IDC_ARROW, IDC_HAND,
        SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA, SW_HIDE, SW_SHOW, WM_CLOSE,
        WM_CREATE, WM_DESTROY, MINMAXINFO, WINDOWPLACEMENT,
        WM_GETMINMAXINFO, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WM_SHOWWINDOW, WM_SIZE,
        WM_ERASEBKGND, WM_TIMER, WM_MOUSEWHEEL, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };

    const CLASS_NAME: &str = "LanSyncNativeMain";
    const TIMER_ID: usize = 1;
    const WM_DROPFILES: u32 = 0x0233;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_MOUSELEAVE: u32 = 0x02A3;
    const WM_SETTINGCHANGE: u32 = 0x001A;

    // 主题取色：浅色/深色由系统「应用模式」决定（见 native_theme）。
    #[allow(non_snake_case)]
    fn BG() -> u32 { crate::native_theme::palette().bg }
    #[allow(non_snake_case)]
    fn CARD() -> u32 { crate::native_theme::palette().card }
    #[allow(non_snake_case)]
    fn BORDER() -> u32 { crate::native_theme::palette().border }
    #[allow(non_snake_case)]
    fn TEXT() -> u32 { crate::native_theme::palette().text }
    #[allow(non_snake_case)]
    fn MUTED() -> u32 { crate::native_theme::palette().muted }
    #[allow(non_snake_case)]
    fn PRIMARY() -> u32 { crate::native_theme::palette().primary }
    #[allow(non_snake_case)]
    fn PRIMARY_DARK() -> u32 { crate::native_theme::palette().primary_dark }
    #[allow(non_snake_case)]
    fn PRIMARY_SOFT() -> u32 { crate::native_theme::palette().primary_soft }
    // 主色蓝按钮/图标上的前景色固定为白色，不能跟随卡片色（深色卡片色会变成深灰字）。
    #[allow(non_snake_case)]
    fn ON_PRIMARY() -> u32 { crate::native_theme::rgb(255, 255, 255) }
    #[allow(non_snake_case)]
    fn SUCCESS() -> u32 { crate::native_theme::palette().success }
    #[allow(non_snake_case)]
    fn DANGER() -> u32 { crate::native_theme::palette().danger }
    #[allow(non_snake_case)]
    fn TRACK() -> u32 { crate::native_theme::palette().track }
    #[allow(non_snake_case)]
    fn SOFT_RED() -> u32 { crate::native_theme::palette().soft_red }
    #[allow(non_snake_case)]
    fn SOFT_GREEN() -> u32 { crate::native_theme::palette().soft_green }
    #[allow(non_snake_case)]
    fn DIVIDER() -> u32 { crate::native_theme::palette().divider }
    #[allow(non_snake_case)]
    fn SHADOW() -> u32 { crate::native_theme::palette().shadow }

    const DT_LEFT: u32 = 0x0000;
    const DT_CENTER: u32 = 0x0001;
    const DT_RIGHT: u32 = 0x0002;
    const DT_VCENTER: u32 = 0x0004;
    const DT_SINGLELINE: u32 = 0x0020;
    const DT_END_ELLIPSIS: u32 = 0x8000;

    const BTN_SYNC: usize = 101;
    const BTN_SETTINGS: usize = 102;
    const BTN_TRASH: usize = 103;
    const BTN_ADD: usize = 104;
    const BTN_CONFLICTS: usize = 105;
    const BTN_FOLDERS: usize = 106;
    const BTN_SHARE: usize = 107;
    const BTN_DEVICES: usize = 108;
    // KPI 卡片悬停高亮用的伪 id（不参与 action，只用于 hover 对比）。
    const KPI_HOVER_BASE: usize = 801;

    static REGISTERED: AtomicBool = AtomicBool::new(false);
    static QUIT_CLEANED: AtomicBool = AtomicBool::new(false);

    #[derive(Clone)]
    struct FolderRow {
        name: String,
        path: String,
        enabled: bool,
        status: &'static str,
        conflicts: i64,
        files: i64,
        peers: usize,
        pending: usize,
        last_sync: f64,
        error: String,
    }

    #[derive(Clone)]
    struct PeerRow {
        name: String,
        online: bool,
        address: String,
    }

    #[derive(Clone)]
    struct ItemRow {
        path: String,
        direction: &'static str,
        status: &'static str,
        percent: f64,
        speed: f64,
        error: String,
    }

    struct Ui {
        host: Arc<Orchestrator>,
        data_dir: PathBuf,
        keep_in_tray: bool,
        cleanup: Arc<dyn Fn() + Send + Sync>,
        hwnd: HWND,
        timer_on: bool,
        f_title: HGDIOBJ,
        f_h2: HGDIOBJ,
        f_body: HGDIOBJ,
        f_bold: HGDIOBJ,
        f_small: HGDIOBJ,
        f_kpi: HGDIOBJ,
        device_name: String,
        version: String,
        online: usize,
        peers: Vec<PeerRow>,
        folders: Vec<FolderRow>,
        active: i64,
        done: i64,
        conflicts: i64,
        failed: i64,
        percent: f64,
        items: Vec<ItemRow>,
        item_total: usize,
        share_offers: usize,
        last_sync: f64,
        hover: usize,
        tracking: bool,
        theme_mode: String,
        /// 上次实际绘制时的界面签名与时间：内容没变时定时刷新不重绘整窗。
        render_sig: String,
        last_render: f64,
        /// 吞吐与剩余时间（来自 stats，仅同步中显示）。
        speed: f64,
        eta: f64,
        /// 列表滚轮偏移：文件夹/设备超过可见行数时翻看。
        folder_scroll: usize,
        device_scroll: usize,
        /// 悬停的文件夹/设备列表行（滚轮偏移后的绝对下标），用于在列表下方
        /// 显示完整路径/地址或错误原因——自绘列表没有系统 tooltip，靠详情行替代。
        hover_folder: Option<usize>,
        hover_device: Option<usize>,
        /// 悬停的传输队列条目下标（底部状态栏显示完整路径与失败原因）。
        hover_item: Option<usize>,
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn status_text(status: &str) -> &'static str {
        match status {
            "synced" => "已同步",
            "syncing" => "同步中",
            "scanning" => "扫描中",
            "offline" => "等待设备",
            "paused" => "已暂停",
            "error" => "错误",
            _ => "待同步",
        }
    }

    fn item_status(status: &str) -> &'static str {
        match status {
            "transferring" => "传输中",
            "verifying" => "校验中",
            "done" => "完成",
            "conflict" => "冲突",
            "failed" => "失败",
            "skipped" => "跳过",
            "blocked" => "被占用",
            "pending" => "排队",
            _ => "准备",
        }
    }

    fn direction_text(dir: &str) -> &'static str {
        match dir {
            "up" => "↑",
            "down" => "↓",
            "delete" => "×",
            _ => "•",
        }
    }

    // ------------------------------------------------------------------ GDI
    fn fill(hdc: HDC, x: i32, y: i32, w: i32, h: i32, color: u32) {
        let (x, y, w, h) = (crate::native_theme::px(x), crate::native_theme::px(y), crate::native_theme::px(w), crate::native_theme::px(h));
        let mut rect = RECT {
            left: x,
            top: y,
            right: x + w.max(0),
            bottom: y + h.max(0),
        };
        let brush = unsafe { CreateSolidBrush(color) };
        unsafe {
            FillRect(hdc, &mut rect, brush);
            DeleteObject(brush as _);
        }
    }

    fn round_fill(hdc: HDC, x: i32, y: i32, w: i32, h: i32, radius: i32, color: u32) {
        let (x, y, w, h) = (crate::native_theme::px(x), crate::native_theme::px(y), crate::native_theme::px(w), crate::native_theme::px(h));
        let radius = crate::native_theme::px(radius);
        let brush = unsafe { CreateSolidBrush(color) };
        let pen = unsafe { GetStockObject(NULL_PEN) };
        unsafe {
            let old_brush = SelectObject(hdc, brush as _);
            let old_pen = SelectObject(hdc, pen as _);
            RoundRect(hdc, x, y, x + w.max(1), y + h.max(1), radius, radius);
            SelectObject(hdc, old_brush);
            SelectObject(hdc, old_pen);
            DeleteObject(brush as _);
        }
    }

    fn circle(hdc: HDC, x: i32, y: i32, d: i32, color: u32) {
        // 与 fill/round_fill 一样按系统 DPI 换算，否则高 DPI 下圆点和头像会缩到左上角。
        let (x, y, d) = (
            crate::native_theme::px(x),
            crate::native_theme::px(y),
            crate::native_theme::px(d),
        );
        let brush = unsafe { CreateSolidBrush(color) };
        unsafe {
            let old_brush = SelectObject(hdc, brush as HGDIOBJ);
            let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
            windows_sys::Win32::Graphics::Gdi::Ellipse(hdc, x, y, x + d, y + d);
            SelectObject(hdc, old_pen);
            SelectObject(hdc, old_brush);
            DeleteObject(brush as _);
        }
    }

    fn text(hdc: HDC, value: &str, x: i32, y: i32, w: i32, h: i32, color: u32, font: HGDIOBJ, flags: u32) {
        let (x, y, w, h) = (crate::native_theme::px(x), crate::native_theme::px(y), crate::native_theme::px(w), crate::native_theme::px(h));
        let mut buf: Vec<u16> = value.encode_utf16().collect();
        let mut rect = RECT {
            left: x,
            top: y,
            right: x + w.max(1),
            bottom: y + h.max(1),
        };
        unsafe {
            let old = SelectObject(hdc, font);
            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, color);
            DrawTextW(hdc, buf.as_mut_ptr(), buf.len() as i32, &mut rect, flags | 0x0800);
            SelectObject(hdc, old);
        }
    }

    /// 带轻微投影的卡片：圆角 12、1px 边框。
    fn soft_card(hdc: HDC, x: i32, y: i32, w: i32, h: i32) {
        round_fill(hdc, x, y + 2, w, h, 12, SHADOW());
        round_fill(hdc, x, y, w, h, 12, BORDER());
        round_fill(hdc, x + 1, y + 1, w - 2, h - 2, 11, CARD());
    }

    fn folder_glyph(hdc: HDC, x: i32, y: i32, size: i32, color: u32) {
        let tab_w = (size * 45 / 100).max(6);
        let tab_h = (size / 4).max(4);
        let body_y = (size / 5).max(3);
        round_fill(hdc, x, y, tab_w, tab_h + 3, 2, color);
        round_fill(hdc, x, y + body_y, size, size - body_y, (size / 6).max(3), color);
    }

    fn pill(
        hdc: HDC,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        bg: u32,
        fg: u32,
        label: &str,
        font: HGDIOBJ,
    ) {
        round_fill(hdc, x, y, w, h, h / 2, bg);
        text(hdc, label, x, y, w, h, fg, font, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }

    fn ago_text(stamp: f64) -> String {
        if stamp <= 0.0 {
            return "等待首次同步".to_string();
        }
        let secs = (crate::util::now_secs() - stamp).max(0.0);
        if secs < 60.0 {
            "刚刚".to_string()
        } else if secs < 3600.0 {
            format!("{} 分钟前", (secs / 60.0) as i64)
        } else if secs < 86400.0 {
            format!("{} 小时前", (secs / 3600.0) as i64)
        } else {
            format!("{} 天前", (secs / 86400.0) as i64)
        }
    }

    fn empty_icon(hdc: HDC, cx: i32, cy: i32, kind: u8, bg: u32, fg: u32) {
        // kind：0 共享文件夹（文件夹图形）、1 局域网设备（显示器图形）、2 传输队列（双向箭头）。
        round_fill(hdc, cx - 30, cy - 30, 60, 60, 30, bg);
        match kind {
            0 => {
                // 文件夹
                round_fill(hdc, cx - 14, cy - 10, 12, 6, 2, fg);
                round_fill(hdc, cx - 14, cy - 6, 28, 19, 3, fg);
                fill(hdc, cx - 10, cy - 1, 20, 2, bg);
            }
            1 => {
                // 显示器 + 底座
                round_fill(hdc, cx - 16, cy - 14, 32, 21, 3, fg);
                round_fill(hdc, cx - 12, cy - 10, 24, 13, 2, bg);
                fill(hdc, cx - 3, cy + 7, 6, 5, fg);
                fill(hdc, cx - 10, cy + 12, 20, 3, fg);
            }
            _ => {
                // 传输：上箭头 + 下箭头
                fill(hdc, cx - 12, cy - 10, 3, 16, fg);
                round_fill(hdc, cx - 16, cy - 13, 11, 6, 2, fg);
                round_fill(hdc, cx - 16, cy - 9, 11, 6, 2, fg);
                fill(hdc, cx + 9, cy - 6, 3, 16, fg);
                round_fill(hdc, cx + 5, cy + 7, 11, 6, 2, fg);
                round_fill(hdc, cx + 5, cy + 3, 11, 6, 2, fg);
            }
        }
    }

    fn format_speed(bytes_per_sec: f64) -> String {
        if bytes_per_sec <= 0.0 {
            return String::new();
        }
        if bytes_per_sec >= 1024.0 * 1024.0 {
            format!("{:.1} MB/s", bytes_per_sec / 1024.0 / 1024.0)
        } else if bytes_per_sec >= 1024.0 {
            format!("{:.0} KB/s", bytes_per_sec / 1024.0)
        } else {
            format!("{:.0} B/s", bytes_per_sec)
        }
    }

    fn format_eta(secs: f64) -> String {
        if !secs.is_finite() || secs <= 0.0 {
            return String::new();
        }
        if secs >= 60.0 {
            format!("剩余 {} 分 {} 秒", (secs / 60.0) as i64, (secs % 60.0) as i64)
        } else {
            format!("剩余 {:.0} 秒", secs)
        }
    }

    /// 头像首字符：中文/字母取首字；纯数字（IP/端口）等取「网」而不是「1」。
    fn avatar_letter(name: &str) -> String {
        let first = name.chars().next().unwrap_or('?');
        if first.is_alphabetic() {
            first.to_string()
        } else {
            "网".to_string()
        }
    }

    fn status_pill(status: &str) -> (u32, u32) {
        match status {
            "已同步" => (SOFT_GREEN(), SUCCESS()),
            "同步中" | "扫描中" => (PRIMARY_SOFT(), PRIMARY()),
            "待同步" => (PRIMARY_SOFT(), PRIMARY()),
            "错误" => (SOFT_RED(), DANGER()),
            _ => (TRACK(), MUTED()),
        }
    }

    #[derive(Clone)]
    struct Hit {
        id: usize,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    }

    fn layout_buttons(width: i32, height: i32) -> (Vec<Hit>, RECT, RECT, RECT, RECT) {
        // 小窗口优先：默认 800×560，最小 740×500；内容按高度自适应压缩。
        let pad = 14;
        let header = 64;
        let footer = 30;
        // 大窗口下适当加宽侧栏，避免最大化后左侧占比过小、右侧传输队列被拉得过宽。
        let side_w = if width >= 1200 {
            340
        } else if width >= 1000 {
            308
        } else {
            276
        };
        let side_x = pad;
        let side_top = header;
        let actions_h = 38;
        let devices_h = if height < 620 { 166 } else { 216 };
        let actions_y = height - footer - actions_h;
        let devices_y = (actions_y - 8 - devices_h).max(side_top + 150);
        let folders_rect = RECT {
            left: side_x,
            top: side_top,
            right: side_x + side_w,
            bottom: devices_y - 8,
        };
        let devices_rect = RECT {
            left: side_x,
            top: devices_y,
            right: side_x + side_w,
            bottom: actions_y - 8,
        };
        let content_x = side_x + side_w + 12;
        let content_w = (width - content_x - pad).max(240);
        let kpi_h = 72;
        let kpi_rect = RECT {
            left: content_x,
            top: side_top,
            right: content_x + content_w,
            bottom: side_top + kpi_h,
        };
        let transfers_rect = RECT {
            left: content_x,
            top: side_top + kpi_h + 10,
            right: content_x + content_w,
            bottom: height - footer,
        };

        let mut hits = Vec::new();
        let sync_w = 92;
        let set_w = 64;
        let settings_x = width - pad - set_w;
        hits.push(Hit {
            id: BTN_SETTINGS,
            x: settings_x,
            y: 17,
            w: set_w,
            h: 30,
        });
        hits.push(Hit {
            id: BTN_SYNC,
            x: settings_x - 8 - sync_w,
            y: 17,
            w: sync_w,
            h: 30,
        });
        hits.push(Hit {
            id: BTN_ADD,
            x: folders_rect.right - 14 - 62,
            y: folders_rect.top + 8,
            w: 62,
            h: 24,
        });
        // 设备卡片标题区可点：打开文件夹与授权弹窗查看全部设备（含手动设备）。
        hits.push(Hit {
            id: BTN_DEVICES,
            x: devices_rect.left + 6,
            y: devices_rect.top + 4,
            w: side_w - 12,
            h: 30,
        });
        let labels = [BTN_FOLDERS, BTN_SHARE, BTN_CONFLICTS, BTN_TRASH];
        // 四段按文案+角标所需宽度分配（总宽 276）：「共享邀请」4 字 + 2 位角标需要 ~90px。
        let widths = [56, 94, 68, 58];
        let mut nx = side_x;
        for (idx, id) in labels.iter().enumerate() {
            let w = widths[idx];
            hits.push(Hit {
                id: *id,
                x: nx,
                y: actions_y,
                w,
                h: actions_h,
            });
            nx += w;
        }
        (hits, folders_rect, devices_rect, kpi_rect, transfers_rect)
    }

    impl Ui {
        fn refresh(&mut self) {
            let state = self.host.snapshot();
            // 主题统一在 UI 线程读取配置后应用：设置页、Web API、手改配置
            // 都会在下一次刷新（≤1 秒）生效，也不会在后台线程删 GDI 画刷。
            if let Some(mode) = state
                .get("config")
                .and_then(|cfg| cfg.get("theme"))
                .and_then(|value| value.as_str())
            {
                if mode != self.theme_mode {
                    self.theme_mode = mode.to_string();
                    crate::native_theme::set_theme_mode(mode);
                    unsafe { crate::native_theme::apply_window(self.hwnd) };
                }
            }
            let device = state.get("device").cloned().unwrap_or_default();
            self.device_name = device
                .get("device_name")
                .and_then(|v| v.as_str())
                .unwrap_or("本机")
                .to_string();
            self.version = device
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or(crate::VERSION)
                .to_string();
            self.peers.clear();
            if let Some(rows) = state.get("peers").and_then(|v| v.as_array()) {
                for peer in rows {
                    self.peers.push(PeerRow {
                        name: peer
                            .get("name")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("设备")
                            .to_string(),
                        online: peer.get("online").and_then(|v| v.as_bool()) == Some(true),
                        address: peer
                            .get("address")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
            self.online = self.peers.iter().filter(|p| p.online).count();
            self.folders.clear();
            self.last_sync = 0.0;
            if let Some(rows) = state.get("folders").and_then(|v| v.as_array()) {
                for folder in rows {
                    let status = folder
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("idle");
                    let last = folder
                        .get("last_sync")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    if last > self.last_sync {
                        self.last_sync = last;
                    }
                    self.folders.push(FolderRow {
                        name: folder
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_string(),
                        enabled: folder.get("enabled").and_then(|v| v.as_bool()) != Some(false),
                        status: status_text(status),
                        conflicts: folder
                            .get("conflicts")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0),
                        files: folder.get("files").and_then(|v| v.as_i64()).unwrap_or(0),
                        peers: folder
                            .get("peers")
                            .and_then(|v| v.as_array())
                            .map(|rows| rows.len())
                            .unwrap_or(0),
                        pending: folder
                            .get("pending_peers")
                            .and_then(|v| v.as_array())
                            .map(|rows| rows.len())
                            .unwrap_or(0),
                        last_sync: last,
                        path: folder
                            .get("path")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        error: folder
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
            // 列表滚轮偏移不超过可翻看范围（实际范围在 draw 里按可视行数再夹取）。
            let max_scroll = self.folders.len().saturating_sub(1);
            if self.folder_scroll > max_scroll {
                self.folder_scroll = max_scroll;
            }
            let max_dev_scroll = self.peers.len().saturating_sub(1);
            if self.device_scroll > max_dev_scroll {
                self.device_scroll = max_dev_scroll;
            }
            let stats = state.get("stats").cloned().unwrap_or_default();
            self.active = stats.get("active").and_then(|v| v.as_i64()).unwrap_or(0);
            self.percent = stats
                .get("percent")
                .and_then(|v| v.as_f64())
                .unwrap_or(100.0);
            let counts = stats.get("counts").cloned().unwrap_or_default();
            self.done = counts.get("done").and_then(|v| v.as_i64()).unwrap_or(0);
            self.speed = stats.get("speed").and_then(|v| v.as_f64()).unwrap_or(0.0);
            self.eta = stats.get("eta").and_then(|v| v.as_f64()).unwrap_or(0.0);
            // 冲突数以持久化台账为准（与文件夹行、冲突弹窗一致），不再用会随
            // 进程重启/历史清理消失的会话内存计数。
            self.conflicts = self.folders.iter().map(|folder| folder.conflicts).sum();
            self.failed = counts.get("failed").and_then(|v| v.as_i64()).unwrap_or(0);
            self.share_offers = state
                .get("share_offers")
                .and_then(|v| v.as_array())
                .map(|rows| rows.len())
                .unwrap_or(0);
            self.items.clear();
            self.item_total = 0;
            if let Some(rows) = state.get("items").and_then(|v| v.as_array()) {
                self.item_total = rows.len();
                let mut list: Vec<&serde_json::Value> = rows.iter().collect();
                list.sort_by(|a, b| {
                    let ta = a.get("updated_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let tb = b.get("updated_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
                });
                for item in list.into_iter().take(64) {
                    let dir = item.get("direction").and_then(|v| v.as_str()).unwrap_or("");
                    let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    let size = item.get("size").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let done = item.get("done").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let percent = if size > 0.0 {
                        (done * 100.0 / size).clamp(0.0, 100.0)
                    } else if status == "done" {
                        100.0
                    } else {
                        0.0
                    };
                    let folder = item.get("folder_name").and_then(|v| v.as_str()).unwrap_or("");
                    let rel = item.get("relpath").and_then(|v| v.as_str()).unwrap_or("");
                    let path = if folder.is_empty() {
                        rel.to_string()
                    } else {
                        format!("{folder} / {rel}")
                    };
                    self.items.push(ItemRow {
                        path,
                        direction: direction_text(dir),
                        status: item_status(status),
                        percent,
                        speed: item.get("speed").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        error: item
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
            // 内容签名：只有显示内容真的变化（或每 30 秒刷新相对时间）才重绘，
            // 空闲时不再每秒整窗重绘。
            let mut sig = format!(
                "{}|{}|{}|{}|{}|{}|{}|{}|{}|",
                self.theme_mode,
                self.device_name,
                self.version,
                self.online,
                self.active,
                self.done,
                self.conflicts,
                self.failed,
                self.share_offers
            );
            sig.push_str(&format!("{:.1}|", self.percent));
            for peer in &self.peers {
                sig.push_str(&format!("{}:{}:{};", peer.name, peer.online, peer.address));
            }
            for folder in &self.folders {
                sig.push_str(&format!(
                    "{}:{}:{}:{}:{}:{}:{}:{};",
                    folder.name,
                    folder.enabled,
                    folder.status,
                    folder.conflicts,
                    folder.files,
                    folder.peers,
                    folder.pending,
                    folder.error
                ));
            }
            for item in &self.items {
                sig.push_str(&format!(
                    "{}:{}:{}:{:.1}:{};",
                    item.path, item.direction, item.status, item.percent, item.error
                ));
            }
            let now = crate::util::now_secs();
            let due = now - self.last_render >= 30.0;
            if sig != self.render_sig || due {
                self.render_sig = sig;
                self.last_render = now;
                unsafe { InvalidateRect(self.hwnd, std::ptr::null(), 0) };
            }
        }

        fn paint(&mut self) {
            unsafe {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(self.hwnd, &mut ps);
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetClientRect(self.hwnd, &mut rect);
                let width = rect.right.max(1);
                let height = rect.bottom.max(1);
                let mem = CreateCompatibleDC(hdc);
                let bmp = CreateCompatibleBitmap(hdc, width, height);
                let old_bmp = SelectObject(mem, bmp as _);
                self.draw(mem, width, height);
                BitBlt(hdc, 0, 0, width, height, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old_bmp);
                DeleteObject(bmp as _);
                DeleteDC(mem);
                EndPaint(self.hwnd, &ps);
            }
        }

        fn draw(&self, hdc: HDC, width: i32, height: i32) {
            // 绘制坐标用 96 DPI 逻辑单位，低层函数按系统 DPI 换算成物理像素。
            let dpi = crate::native_theme::dpi();
            let width = (width * 96 / dpi).max(1);
            let height = (height * 96 / dpi).max(1);
            fill(hdc, 0, 0, width, height, BG());
            let pad = 14;
            let footer = 30;
            let (hits, folders_rect, devices_rect, kpi_rect, transfers_rect) =
                layout_buttons(width, height);

            // 顶栏：白底 + 细分隔线
            fill(hdc, 0, 0, width, 63, CARD());
            fill(hdc, 0, 63, width, 1, BORDER());
            round_fill(hdc, pad, 15, 34, 34, 9, PRIMARY());
            folder_glyph(hdc, pad + 7, 22, 20, ON_PRIMARY());
            // 标题栏已显示 LanSync；页头大标题改为设备名，避免重复且信息量更大。
            text(hdc, &self.device_name, pad + 44, 9, 420, 24, TEXT(), self.f_title, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            let sub = format!("{} 台设备在线", self.online);
            text(hdc, &sub, pad + 45, 32, 460, 16, MUTED(), self.f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);

            // 顶部按钮
            for hit in &hits {
                match hit.id {
                    BTN_SYNC => {
                        let syncing = self.active > 0;
                        let color = if syncing {
                            TRACK()
                        } else if self.hover == hit.id {
                            PRIMARY_DARK()
                        } else {
                            PRIMARY()
                        };
                        round_fill(hdc, hit.x, hit.y, hit.w, hit.h, 10, color);
                        let label = if syncing { "同步中…" } else { "立即同步" };
                        text(hdc, label, hit.x, hit.y, hit.w, hit.h, if syncing { MUTED() } else { ON_PRIMARY() }, self.f_bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    }
                    BTN_SETTINGS => {
                        let fill_c = if self.hover == hit.id { PRIMARY_SOFT() } else { CARD() };
                        round_fill(hdc, hit.x, hit.y, hit.w, hit.h, 10, BORDER());
                        round_fill(hdc, hit.x + 1, hit.y + 1, hit.w - 2, hit.h - 2, 9, fill_c);
                        let label_color = if self.hover == BTN_SETTINGS { PRIMARY() } else { TEXT() };
                        text(hdc, "设置", hit.x, hit.y, hit.w, hit.h, label_color, self.f_body, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    }
                    _ => {}
                }
            }

            // 共享文件夹卡片
            let fw = folders_rect.right - folders_rect.left;
            let fh = folders_rect.bottom - folders_rect.top;
            soft_card(hdc, folders_rect.left, folders_rect.top, fw, fh);
            text(hdc, "共享文件夹", folders_rect.left + 14, folders_rect.top + 8, 160, 22, TEXT(), self.f_h2, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            if !self.folders.is_empty() {
                let count = self.folders.len().to_string();
                let count_w = 14 + count.len() as i32 * 7;
                pill(hdc, folders_rect.left + 92, folders_rect.top + 10, count_w, 18, PRIMARY_SOFT(), PRIMARY(), &count, self.f_small);
            }
            for hit in &hits {
                if hit.id == BTN_ADD {
                    let hot = self.hover == BTN_ADD;
                    round_fill(
                        hdc,
                        hit.x,
                        hit.y,
                        hit.w,
                        hit.h,
                        7,
                        if hot { PRIMARY() } else { PRIMARY_SOFT() },
                    );
                    text(
                        hdc,
                        "＋ 添加",
                        hit.x,
                        hit.y,
                        hit.w,
                        hit.h,
                        if hot { ON_PRIMARY() } else { PRIMARY() },
                        self.f_bold,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
            }
            if self.folders.is_empty() {
                // 高度不足（窗口拉到最小）时整体上移并隐藏第二行提示，
                // 避免空状态文字画出卡片、被下方设备卡片盖住。
                let fh = folders_rect.bottom - folders_rect.top;
                let block_h = if fh >= 130 { 106 } else { 82 };
                let icon_cy = folders_rect.top + (fh.saturating_sub(block_h)) / 2 + 30;
                empty_icon(hdc, folders_rect.left + fw / 2, icon_cy, 0, PRIMARY_SOFT(), PRIMARY());
                text(hdc, "还没有共享文件夹", folders_rect.left + 16, icon_cy + 36, fw - 32, 22, TEXT(), self.f_bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                if icon_cy + 58 + 20 <= folders_rect.bottom - 6 {
                    text(hdc, "点「＋ 添加」选择要共享的目录", folders_rect.left + 16, icon_cy + 58, fw - 32, 20, MUTED(), self.f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            } else {
                // 固定行高 44：可在默认窗口显示 3 行；超出时预留底部提示行并支持滚轮翻看。
                let start_y = folders_rect.top + if height < 520 { 34 } else { 40 };
                let row_h = 44;
                let total = self.folders.len();
                let avail = (folders_rect.bottom - 6 - start_y).max(0);
                let fit_all = (avail / row_h).max(1) as usize;
                let with_hint = ((folders_rect.bottom - 24 - start_y).max(0) / row_h).max(1) as usize;
                let capacity = if total > fit_all { with_hint } else { fit_all }.min(total).max(1);
                let max_scroll = total.saturating_sub(capacity);
                let scroll = self.folder_scroll.min(max_scroll);
                let shown = capacity.min(total.saturating_sub(scroll));
                let mut y = start_y;
                for (row_idx, folder) in self.folders[scroll..scroll + shown]
                    .iter()
                    .enumerate()
                {
                    let abs_idx = scroll + row_idx;
                    if self.hover_folder == Some(abs_idx) {
                        round_fill(hdc, folders_rect.left + 6, y + 1, fw - 12, row_h - 4, 7, crate::native_theme::palette().row_hover);
                    }
                    round_fill(hdc, folders_rect.left + 14, y + 7, 30, 30, 8, PRIMARY_SOFT());
                    folder_glyph(hdc, folders_rect.left + 20, y + 13, 18, PRIMARY());
                    let (bg, fg, badge) = if !folder.enabled {
                        (TRACK(), MUTED(), "已暂停")
                    } else if !folder.error.is_empty() {
                        (SOFT_RED(), DANGER(), "错误")
                    } else if folder.peers == 0 && folder.pending > 0 {
                        // 已发出邀请、等待对方接受：不能显示成“未授权”让用户以为没操作成功。
                        (PRIMARY_SOFT(), PRIMARY(), "待确认")
                    } else if folder.peers == 0 {
                        (TRACK(), MUTED(), "未授权")
                    } else {
                        let (bg, fg) = status_pill(folder.status);
                        (bg, fg, folder.status)
                    };
                    pill(hdc, folders_rect.right - 78, y + 7, 64, 19, bg, fg, badge, self.f_small);
                    text(hdc, &folder.name, folders_rect.left + 52, y + 2, fw - 52 - 92, 19, TEXT(), self.f_bold, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                    let meta = if !folder.error.is_empty() {
                        format!("{} 个文件 · {}", folder.files, folder.error)
                    } else if folder.conflicts > 0 {
                        format!("{} 个文件 · {} 个冲突待处理", folder.files, folder.conflicts)
                    } else if !folder.enabled {
                        format!("{} 个文件 · 已暂停同步", folder.files)
                    } else if folder.peers == 0 && folder.pending > 0 {
                        format!("{} 个文件 · 已邀请 {} 台设备，等待对方接受", folder.files, folder.pending)
                    } else if folder.peers == 0 {
                        format!("{} 个文件 · 未共享给设备", folder.files)
                    } else {
                        format!("{} 个文件 · {}", folder.files, ago_text(folder.last_sync))
                    };
                    let meta_color = if !folder.error.is_empty() || folder.conflicts > 0 { DANGER() } else { MUTED() };
                    text(hdc, &meta, folders_rect.left + 52, y + 21, fw - 66, 16, meta_color, self.f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                    y += row_h;
                    if scroll + shown < total || y < folders_rect.bottom - 6 {
                        fill(hdc, folders_rect.left + 16, y - 1, fw - 32, 1, DIVIDER());
                    }
                }
                let detail = self.hover_folder.and_then(|idx| self.folders.get(idx)).map(|folder| {
                    if !folder.error.is_empty() {
                        format!("{} · {}", folder.path, folder.error)
                    } else {
                        folder.path.clone()
                    }
                });
                if let Some(detail) = detail.filter(|text| !text.is_empty()) {
                    text(hdc, &detail, folders_rect.left + 14, folders_rect.bottom - 21, fw - 28, 16, MUTED(), self.f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                } else if scroll + shown < total {
                    let hint = if scroll == 0 {
                        format!("还有 {} 个共享文件夹…（滚轮翻看）", total - shown)
                    } else {
                        format!("还有 {} 个共享文件夹…（滚轮翻看）", total - scroll - shown)
                    };
                    text(hdc, &hint, folders_rect.left + 14, folders_rect.bottom - 21, fw - 28, 16, MUTED(), self.f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                }
            }

            // 局域网设备卡片
            let dw = devices_rect.right - devices_rect.left;
            soft_card(hdc, devices_rect.left, devices_rect.top, dw, devices_rect.bottom - devices_rect.top);
            text(
                hdc,
                "局域网设备",
                devices_rect.left + 14,
                devices_rect.top + 8,
                160,
                22,
                if self.hover == BTN_DEVICES { PRIMARY() } else { TEXT() },
                self.f_h2,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            if self.hover == BTN_DEVICES {
                text(hdc, "查看全部 ›", devices_rect.left + 14, devices_rect.top + 10, dw - 28, 18, PRIMARY(), self.f_small, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
            }
            if !self.peers.is_empty() {
                let count = self.peers.len().to_string();
                let count_w = 14 + count.len() as i32 * 7;
                pill(hdc, devices_rect.left + 92, devices_rect.top + 10, count_w, 18, PRIMARY_SOFT(), PRIMARY(), &count, self.f_small);
            }
            if self.peers.is_empty() {
                let dh = devices_rect.bottom - devices_rect.top;
                let icon_cy = devices_rect.top + dh / 2 - 26;
                empty_icon(hdc, devices_rect.left + dw / 2, icon_cy, 1, TRACK(), MUTED());
                text(hdc, "未发现其他设备", devices_rect.left + 14, icon_cy + 34, dw - 28, 20, TEXT(), self.f_bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                text(hdc, "在「设置」里填写相同的配对码", devices_rect.left + 14, icon_cy + 54, dw - 28, 18, MUTED(), self.f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            } else {
                let start_y = devices_rect.top + 40;
                let row_h = 46;
                let total = self.peers.len();
                let avail = (devices_rect.bottom - 8 - start_y).max(0);
                let fit_all = (avail / row_h).max(1) as usize;
                let with_hint = ((devices_rect.bottom - 22 - start_y).max(0) / row_h).max(1) as usize;
                let capacity = if total > fit_all { with_hint } else { fit_all }.min(total).max(1);
                let max_scroll = total.saturating_sub(capacity);
                let scroll = self.device_scroll.min(max_scroll);
                let shown = capacity.min(total.saturating_sub(scroll));
                let mut y = start_y;
                for (row_idx, peer) in self.peers[scroll..scroll + shown].iter().enumerate() {
                    let abs_idx = scroll + row_idx;
                    if self.hover_device == Some(abs_idx) {
                        round_fill(hdc, devices_rect.left + 6, y + 1, dw - 12, row_h - 4, 7, crate::native_theme::palette().row_hover);
                    }
                    circle(hdc, devices_rect.left + 14, y + 9, 26, PRIMARY_SOFT());
                    let letter = avatar_letter(&peer.name);
                    text(hdc, &letter, devices_rect.left + 14, y + 9, 26, 26, PRIMARY(), self.f_bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    text(hdc, &peer.name, devices_rect.left + 50, y + 4, dw - 50 - 76, 18, TEXT(), self.f_body, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                    if !peer.address.is_empty() {
                        text(hdc, &peer.address, devices_rect.left + 50, y + 22, dw - 50 - 76, 16, MUTED(), self.f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                    }
                    if peer.online {
                        pill(hdc, devices_rect.right - 60, y + 11, 46, 18, SOFT_GREEN(), SUCCESS(), "在线", self.f_small);
                    } else {
                        pill(hdc, devices_rect.right - 60, y + 11, 46, 18, TRACK(), MUTED(), "离线", self.f_small);
                    }
                    y += row_h;
                }
                let device_detail = self
                    .hover_device
                    .and_then(|idx| self.peers.get(idx))
                    .map(|peer| {
                        let state = if peer.online { "在线" } else { "离线" };
                        if peer.address.is_empty() {
                            format!("{} · {state}", peer.name)
                        } else {
                            format!("{} · {state} · {}", peer.name, peer.address)
                        }
                    })
                    .filter(|text| !text.is_empty());
                if let Some(detail) = device_detail {
                    text(hdc, &detail, devices_rect.left + 14, devices_rect.bottom - 22, dw - 28, 17, MUTED(), self.f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                } else if scroll + shown < total {
                    let more = format!("还有 {} 台设备…（滚轮翻看）", total - scroll - shown);
                    text(hdc, &more, devices_rect.left + 14, devices_rect.bottom - 22, dw - 28, 17, MUTED(), self.f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                }
            }

            // 底部动作条：一张圆角条，四段
            let nav_ids = [BTN_FOLDERS, BTN_SHARE, BTN_CONFLICTS, BTN_TRASH];
            let nav: Vec<&Hit> = hits.iter().filter(|h| nav_ids.contains(&h.id)).collect();
            if let Some(first) = nav.first() {
                let nav_w: i32 = nav.iter().map(|h| h.w).sum();
                round_fill(hdc, first.x, first.y, nav_w, first.h, 10, BORDER());
                round_fill(hdc, first.x + 1, first.y + 1, nav_w - 2, first.h - 2, 9, CARD());
                for hit in &nav {
                    let label = match hit.id {
                        BTN_FOLDERS => "文件夹",
                        BTN_SHARE => "共享邀请",
                        BTN_CONFLICTS => "冲突",
                        BTN_TRASH => "回收区",
                        _ => continue,
                    };
                    if self.hover == hit.id {
                        round_fill(hdc, hit.x + 4, hit.y + 4, hit.w - 8, hit.h - 8, 8, PRIMARY_SOFT());
                    }
                    let badge_info = if hit.id == BTN_CONFLICTS && self.conflicts > 0 {
                        Some((self.conflicts.to_string(), SOFT_RED(), DANGER()))
                    } else if hit.id == BTN_SHARE && self.share_offers > 0 {
                        Some((self.share_offers.to_string(), PRIMARY_SOFT(), PRIMARY()))
                    } else {
                        None
                    };
                    // 有角标时文字区域向右让出角标宽度，避免“冲突”“共享邀请”被角标盖住。
                    let reserve = badge_info
                        .as_ref()
                        .map(|(badge, _, _)| 14 + badge.len() as i32 * 7 + 8)
                        .unwrap_or(0);
                    text(hdc, label, hit.x + 4, hit.y, hit.w - reserve - 4, hit.h, if self.hover == hit.id { PRIMARY() } else { MUTED() }, self.f_body, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    if let Some((badge, bg, fg)) = badge_info {
                        let bw = 14 + badge.len() as i32 * 7;
                        pill(hdc, hit.x + hit.w - bw - 6, hit.y + 4, bw, 16, bg, fg, &badge, self.f_small);
                    }
                }
            }

            // KPI 卡片：进行中 / 已完成 / 冲突 / 失败（拆开避免“3 / 0”含义不明）
            let gap = 10;
            let kpi_w = (kpi_rect.right - kpi_rect.left - gap * 3) / 4;
            let conflict_color = if self.conflicts > 0 { DANGER() } else { MUTED() };
            let failed_color = if self.failed > 0 { DANGER() } else { MUTED() };
            let kpis = [
                ("进行中", self.active.to_string(), PRIMARY(), PRIMARY_SOFT(), "↑"),
                ("已完成", self.done.to_string(), SUCCESS(), SOFT_GREEN(), "√"),
                (
                    "冲突",
                    self.conflicts.to_string(),
                    conflict_color,
                    if self.conflicts > 0 { SOFT_RED() } else { TRACK() },
                    "!",
                ),
                (
                    "失败",
                    self.failed.to_string(),
                    failed_color,
                    if self.failed > 0 { SOFT_RED() } else { TRACK() },
                    "×",
                ),
            ];
            for (idx, (label, value, color, soft, glyph)) in kpis.iter().enumerate() {
                let x = kpi_rect.left + idx as i32 * (kpi_w + gap);
                let h = kpi_rect.bottom - kpi_rect.top;
                soft_card(hdc, x, kpi_rect.top, kpi_w, h);
                if self.hover == KPI_HOVER_BASE + idx {
                    // 悬停只描一圈主色细框；内部内容仍由后面的统一绘制补上。
                    round_fill(hdc, x, kpi_rect.top, kpi_w, h, 11, PRIMARY());
                    round_fill(hdc, x + 1, kpi_rect.top + 1, kpi_w - 2, h - 2, 10, CARD());
                }
                let icon_y = kpi_rect.top + (h - 30) / 2;
                round_fill(hdc, x + 12, icon_y, 30, 30, 15, *soft);
                text(hdc, glyph, x + 12, icon_y, 30, 30, *color, self.f_bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                text(hdc, label, x + 50, kpi_rect.top + 10, kpi_w - 58, 16, MUTED(), self.f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                text(hdc, value, x + 50, kpi_rect.top + 26, kpi_w - 58, 34, *color, self.f_kpi, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            }

            // 传输队列
            let tw = transfers_rect.right - transfers_rect.left;
            let th = transfers_rect.bottom - transfers_rect.top;
            soft_card(hdc, transfers_rect.left, transfers_rect.top, tw, th);
            let inner_x = transfers_rect.left + 18;
            let inner_w = tw - 36;
            text(hdc, "传输队列", inner_x, transfers_rect.top + 10, 160, 22, TEXT(), self.f_h2, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            if self.item_total > 0 {
                let count = self.item_total.to_string();
                let count_w = 14 + count.len() as i32 * 7;
                pill(hdc, inner_x + 64, transfers_rect.top + 12, count_w, 18, PRIMARY_SOFT(), PRIMARY(), &count, self.f_small);
            }
            if self.active > 0 {
                let pct = format!("{:.0}%", self.percent.clamp(0.0, 100.0));
                text(hdc, &pct, inner_x + inner_w - 70, transfers_rect.top + 10, 70, 22, PRIMARY(), self.f_bold, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                let mut info = format_speed(self.speed);
                let eta = format_eta(self.eta);
                if !eta.is_empty() {
                    if info.is_empty() {
                        info = eta;
                    } else {
                        info = format!("{} · {}", info, eta);
                    }
                }
                if !info.is_empty() && inner_w > 330 {
                    text(hdc, &info, inner_x + 150, transfers_rect.top + 10, inner_w - 150 - 76, 22, MUTED(), self.f_small, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                }
            }
            let mut list_top = transfers_rect.top + 42;
            if self.active > 0 {
                round_fill(hdc, inner_x, list_top, inner_w, 5, 5, TRACK());
                let done_w = ((inner_w as f64) * (self.percent.clamp(0.0, 100.0) / 100.0)) as i32;
                if done_w > 0 {
                    round_fill(hdc, inner_x, list_top, done_w.max(5), 5, 5, PRIMARY());
                }
                list_top += 14;
            }
            if self.items.is_empty() {
                let center_y = transfers_rect.top + th / 2 - 28;
                empty_icon(hdc, transfers_rect.left + tw / 2, center_y, 2, PRIMARY_SOFT(), PRIMARY());
                text(hdc, "暂无传输任务", transfers_rect.left, center_y + 42, tw, 20, TEXT(), self.f_bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                text(hdc, "文件有变化时会自动同步", transfers_rect.left, center_y + 62, tw, 18, MUTED(), self.f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            } else {
                let row_h = 52;
                let max_rows = ((transfers_rect.bottom - list_top - 10) / row_h).max(0) as usize;
                for (idx, item) in self.items.iter().take(max_rows).enumerate() {
                    let y = list_top + idx as i32 * row_h;
                    let dir_color = match item.status {
                        "失败" | "冲突" => DANGER(),
                        "完成" => SUCCESS(),
                        _ => PRIMARY(),
                    };
                    let dir_bg = if dir_color == DANGER() {
                        SOFT_RED()
                    } else if dir_color == SUCCESS() {
                        SOFT_GREEN()
                    } else {
                        PRIMARY_SOFT()
                    };
                    round_fill(hdc, inner_x, y + 8, 28, 28, 8, dir_bg);
                    text(hdc, item.direction, inner_x, y + 8, 28, 28, dir_color, self.f_bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    text(hdc, &item.path, inner_x + 40, y + 4, inner_w - 40 - 150, 20, TEXT(), self.f_body, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                    let status_line = if !item.error.is_empty() && matches!(item.status, "失败" | "冲突") {
                        format!("{} · {}", item.status, item.error)
                    } else if item.percent > 0.0 && item.percent < 100.0 {
                        let spd = format_speed(item.speed);
                        if spd.is_empty() {
                            format!("{} · {:.0}%", item.status, item.percent)
                        } else {
                            format!("{} · {:.0}% · {}", item.status, item.percent, spd)
                        }
                    } else {
                        item.status.to_string()
                    };
                    text(hdc, &status_line, inner_x + inner_w - 150, y + 4, 150, 20, if item.error.is_empty() { MUTED() } else { DANGER() }, self.f_small, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                    let bar_x = inner_x + 40;
                    let bar_w = inner_w - 40;
                    round_fill(hdc, bar_x, y + 31, bar_w, 4, 4, TRACK());
                    let done_w = ((bar_w as f64) * (item.percent / 100.0)) as i32;
                    if done_w > 0 {
                        round_fill(hdc, bar_x, y + 31, done_w.max(4), 4, 4, dir_color);
                    }
                    if idx + 1 < self.items.len() && idx + 1 < max_rows {
                        fill(hdc, inner_x, y + row_h - 1, inner_w, 1, DIVIDER());
                    }
                }
                if self.item_total > max_rows {
                    text(hdc, &format!("还有 {} 项…", self.item_total - max_rows), inner_x, transfers_rect.bottom - 20, inner_w, 18, MUTED(), self.f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }

            // 状态栏：悬停传输条目时改为显示其完整路径与失败原因（长文本可读全）。
            let status = if let Some(item) = self.hover_item.and_then(|idx| self.items.get(idx)) {
                if !item.error.is_empty() {
                    format!("{} · {} · {}", item.path, item.status, item.error)
                } else {
                    format!("{} · {}", item.path, item.status)
                }
            } else if self.last_sync > 0.0 {
                format!("已连接 {} 台 · 上次同步 {}", self.online, ago_text(self.last_sync))
            } else {
                format!("已连接 {} 台 · 等待首次同步", self.online)
            };
            let footer_y = height - footer;
            fill(hdc, 0, footer_y, width, footer, CARD());
            fill(hdc, 0, footer_y, width, 1, BORDER());
            let version_x = width - pad - 52;
            let hint_x = version_x - 6 - 260;
            circle(hdc, pad, footer_y + 11, 8, if self.online > 0 { SUCCESS() } else { MUTED() });
            text(hdc, &status, pad + 16, footer_y + 3, (hint_x - 8 - pad - 16).max(80), footer - 6, MUTED(), self.f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            text(hdc, "F5 同步 · Ctrl+1–4 页面 · Ctrl+, 设置", hint_x, footer_y + 3, 260, footer - 6, MUTED(), self.f_small, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
            text(hdc, &format!("v{}", self.version), version_x, footer_y + 3, 52, footer - 6, MUTED(), self.f_small, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
        }

        /// 按当前布局和滚轮偏移计算文件夹/设备列表每一行的逻辑坐标区域，
        /// 供 WM_MOUSEMOVE 判断悬停行（用于列表下方详情条与滚轮提示）。
        fn row_rects(&self) -> (Vec<(usize, RECT)>, Vec<(usize, RECT)>, Vec<(usize, RECT)>) {
            let dpi = crate::native_theme::dpi();
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe { GetClientRect(self.hwnd, &mut rect) };
            let width = (rect.right * 96 / dpi).max(1);
            let height = (rect.bottom * 96 / dpi).max(1);
            let (_, folders_rect, devices_rect, _, transfers_rect) = layout_buttons(width, height);
            let mut folder_rows = Vec::new();
            if !self.folders.is_empty() {
                let start_y = folders_rect.top + if height < 520 { 34 } else { 40 };
                let row_h = 44;
                let total = self.folders.len();
                let avail = (folders_rect.bottom - 6 - start_y).max(0);
                let fit_all = (avail / row_h).max(1) as usize;
                let with_hint = ((folders_rect.bottom - 24 - start_y).max(0) / row_h).max(1) as usize;
                let capacity = if total > fit_all { with_hint } else { fit_all }.min(total).max(1);
                let scroll = self.folder_scroll.min(total.saturating_sub(capacity));
                for idx in 0..capacity.min(total.saturating_sub(scroll)) {
                    let y = start_y + idx as i32 * row_h;
                    folder_rows.push((
                        scroll + idx,
                        RECT {
                            left: folders_rect.left + 4,
                            top: y,
                            right: folders_rect.right - 4,
                            bottom: y + row_h - 2,
                        },
                    ));
                }
            }
            let mut device_rows = Vec::new();
            if !self.peers.is_empty() {
                let start_y = devices_rect.top + 40;
                let row_h = 46;
                let total = self.peers.len();
                let avail = (devices_rect.bottom - 8 - start_y).max(0);
                let fit_all = (avail / row_h).max(1) as usize;
                let with_hint = ((devices_rect.bottom - 22 - start_y).max(0) / row_h).max(1) as usize;
                let capacity = if total > fit_all { with_hint } else { fit_all }.min(total).max(1);
                let scroll = self.device_scroll.min(total.saturating_sub(capacity));
                for idx in 0..capacity.min(total.saturating_sub(scroll)) {
                    let y = start_y + idx as i32 * row_h;
                    device_rows.push((
                        scroll + idx,
                        RECT {
                            left: devices_rect.left + 4,
                            top: y,
                            right: devices_rect.right - 4,
                            bottom: y + row_h - 2,
                        },
                    ));
                }
            }
            let mut item_rows = Vec::new();
            if !self.items.is_empty() {
                let list_top = transfers_rect.top + 42 + if self.active > 0 { 14 } else { 0 };
                let row_h = 52;
                let max_rows = ((transfers_rect.bottom - list_top - 10) / row_h).max(0) as usize;
                for idx in 0..max_rows.min(self.items.len()) {
                    let y = list_top + idx as i32 * row_h;
                    item_rows.push((
                        idx,
                        RECT {
                            left: transfers_rect.left + 18,
                            top: y,
                            right: transfers_rect.right - 18,
                            bottom: y + row_h - 2,
                        },
                    ));
                }
            }
            (folder_rows, device_rows, item_rows)
        }

        /// KPI 四个卡片的逻辑坐标矩形（进行中/已完成/冲突/失败），供点击跳转。
        fn kpi_rects(&self) -> Vec<(usize, RECT)> {
            let dpi = crate::native_theme::dpi();
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe { GetClientRect(self.hwnd, &mut rect) };
            let width = (rect.right * 96 / dpi).max(1);
            let height = (rect.bottom * 96 / dpi).max(1);
            let (_, _, _, kpi_rect, _) = layout_buttons(width, height);
            let gap = 10;
            let kpi_w = (kpi_rect.right - kpi_rect.left - gap * 3) / 4;
            let mut out = Vec::new();
            for idx in 0..4usize {
                let x = kpi_rect.left + idx as i32 * (kpi_w + gap);
                out.push((
                    idx,
                    RECT {
                        left: x,
                        top: kpi_rect.top,
                        right: x + kpi_w,
                        bottom: kpi_rect.bottom,
                    },
                ));
            }
            out
        }

        fn hit_test(&self, x: i32, y: i32) -> usize {
            let dpi = crate::native_theme::dpi();
            let x = x * 96 / dpi;
            let y = y * 96 / dpi;
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe { GetClientRect(self.hwnd, &mut rect) };
            // 与绘制一致：宽高也换算到逻辑坐标，否则 200% 缩放下布局
            // 按逻辑尺寸算、点击却拿物理宽高，右下区域按钮点不中。
            let width = (rect.right * 96 / dpi).max(1);
            let height = (rect.bottom * 96 / dpi).max(1);
            let (hits, _, _, _, _) = layout_buttons(width, height);
            for hit in hits {
                if x >= hit.x && x < hit.x + hit.w && y >= hit.y && y < hit.y + hit.h {
                    return hit.id;
                }
            }
            0
        }

        /// 命中 KPI 卡片时返回卡片序号（0–3：进行中/已完成/冲突/失败）。
        fn kpi_hit(&self, x: i32, y: i32) -> Option<usize> {
            let dpi = crate::native_theme::dpi();
            let (x, y) = (x * 96 / dpi, y * 96 / dpi);
            self.kpi_rects()
                .into_iter()
                .find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
                .map(|(idx, _)| idx)
        }

        fn action(&mut self, id: usize) {
            match id {
                BTN_SYNC => {
                    if self.active == 0 {
                        self.host.sync_now(None);
                        self.refresh();
                    }
                }
                BTN_SETTINGS => {
                    crate::native_dialogs::settings(Arc::clone(&self.host), self.hwnd as isize, self.data_dir.clone());
                    self.refresh();
                }
                BTN_ADD => {
                    crate::native_add::run(Arc::clone(&self.host), self.hwnd as isize);
                    self.refresh();
                }
                BTN_FOLDERS => {
                    crate::native_folders::run(Arc::clone(&self.host), self.hwnd as isize);
                    self.refresh();
                }
                BTN_SHARE => {
                    crate::native_share::run(Arc::clone(&self.host), self.hwnd as isize);
                    self.refresh();
                }
                BTN_DEVICES => {
                    crate::native_folders::run(Arc::clone(&self.host), self.hwnd as isize);
                    self.refresh();
                }
                BTN_CONFLICTS => {
                    crate::native_conflicts::run(Arc::clone(&self.host), self.hwnd as isize);
                    self.refresh();
                }
                BTN_TRASH => {
                    crate::native_dialogs::trash(Arc::clone(&self.host), self.hwnd as isize);
                    self.refresh();
                }
                _ => {}
            }
        }

        fn save_window(&self) {
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe {
                if IsZoomed(self.hwnd) != 0 {
                    // 最大化时保存还原后的正常尺寸，避免下次启动继承整屏尺寸。
                    let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
                    wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
                    if GetWindowPlacement(self.hwnd, &mut wp) != 0 {
                        rect = wp.rcNormalPosition;
                    } else {
                        GetWindowRect(self.hwnd, &mut rect);
                    }
                } else {
                    GetWindowRect(self.hwnd, &mut rect);
                }
            }
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            if width < 400 || height < 300 {
                return;
            }
            // v3 起同时记录窗口左上角坐标（最大化时用 rcNormalPosition），
            // 下次启动沿用用户摆放的位置，多显示器下不再总被搬回主屏居中。
            let value = serde_json::json!({
                "v": 3,
                "w": width,
                "h": height,
                "x": rect.left,
                "y": rect.top,
            });
            let path = self.data_dir.join(".native-window.json");
            let _ = std::fs::write(path, value.to_string());
        }

        fn start_timer(&mut self) {
            if !self.timer_on {
                unsafe { SetTimer(self.hwnd, TIMER_ID, 1000, None) };
                self.timer_on = true;
            }
        }

        fn stop_timer(&mut self) {
            if self.timer_on {
                unsafe { KillTimer(self.hwnd, TIMER_ID) };
                self.timer_on = false;
            }
        }
    }

    /// 测试钩子专用：按资源管理器 WM_DROPFILES 的格式构造 HDROP（DROPFILES 头 + UTF-16 路径列表）。
    #[cfg(debug_assertions)]
    unsafe fn build_drop_handle(paths: &[&str]) -> Option<HDROP> {
        use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
        let mut utf16: Vec<u16> = Vec::new();
        for path in paths {
            utf16.extend(path.encode_utf16());
            utf16.push(0);
        }
        utf16.push(0);
        let header = 20usize; // DROPFILES: DWORD pFiles + POINT(8) + BOOL fNC + BOOL fWide
        let bytes = header + utf16.len() * 2;
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if handle.is_null() {
            return None;
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return None;
        }
        let base = ptr as *mut u8;
        *(base as *mut u32) = header as u32;
        *(base.add(4) as *mut i32) = 0;
        *(base.add(8) as *mut i32) = 0;
        *(base.add(12) as *mut i32) = 0;
        *(base.add(16) as *mut i32) = 1; // fWide
        std::ptr::copy_nonoverlapping(
            utf16.as_ptr(),
            base.add(header) as *mut u16,
            utf16.len(),
        );
        GlobalUnlock(handle);
        Some(handle as HDROP)
    }

    /// 接收资源管理器拖入的文件夹并加入共享列表。
    unsafe fn handle_drop(ui: &mut Ui, hdrop: HDROP) {
        let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0);
        let mut paths: Vec<String> = Vec::new();
        for index in 0..count {
            let len = DragQueryFileW(hdrop, index, std::ptr::null_mut(), 0) as usize;
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len + 1];
            let got = DragQueryFileW(hdrop, index, buf.as_mut_ptr(), (len + 1) as u32) as usize;
            if got > 0 {
                paths.push(String::from_utf16_lossy(&buf[..got]));
            }
        }
        DragFinish(hdrop);
        let (added, errors, skipped) = ui.host.add_dropped_paths(&paths);
        let lines = if added > 0 && errors.is_empty() && skipped == 0 {
            None
        } else {
            let mut lines = Vec::new();
            if added > 0 {
                lines.push(format!("已添加 {added} 个共享文件夹。"));
            }
            if skipped > 0 {
                lines.push(format!("已忽略 {skipped} 个非文件夹项目（只能拖入文件夹）。"));
            }
            if !errors.is_empty() {
                lines.push("以下文件夹未能添加：".to_string());
                lines.extend(errors);
            }
            Some(lines.join("\r\n"))
        };
        if let Some(body) = lines {
            unsafe {
                crate::native_theme::message_box(
                    ui.hwnd,
                    "拖入共享文件夹",
                    &body,
                    crate::native_theme::MsgBoxKind::Warning,
                );
            }
        }
        if added > 0 {
            ui.refresh();
        }
    }

    unsafe extern "system" fn wnd_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if message == WM_CREATE {
            let create = lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            let ui_ptr = (*create).lpCreateParams as *mut Ui;
            if ui_ptr.is_null() {
                return -1;
            }
            SetWindowLongPtrW(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA, ui_ptr as isize);
            (*ui_ptr).hwnd = hwnd;
            crate::window::register_hwnd(hwnd as isize);
            return 0;
        }
        if message == 0x003D {
            return unsafe { crate::native_theme::handle_wm_getobject(hwnd, wparam, lparam) };
        }
        let ui_ptr = GetWindowLongPtrW(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA) as *mut Ui;
        if ui_ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        let ui = &mut *ui_ptr;
        match message {
            WM_PAINT => {
                ui.paint();
                0
            }
            WM_ERASEBKGND => unsafe { crate::native_theme::paint_background(hwnd) },
            WM_SETTINGCHANGE => {
                // 系统深浅色切换：刷新缓存后每个窗口都重绘（主窗口不能等
                // “变化检测”返回 true，否则弹窗先处理时主窗口会停在旧主题）。
                let _ = crate::native_theme::refresh_system_theme();
                unsafe { crate::native_theme::apply_window(hwnd) };
                unsafe { InvalidateRect(hwnd, std::ptr::null(), 1) };
                0
            }
            WM_SIZE => {
                unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                0
            }
            WM_TIMER if wparam == TIMER_ID => {
                if ui.host.should_quit() {
                    // 兜底：退出请求若发生在主窗口注册之前，用定时器补投 WM_CLOSE。
                    unsafe {
                        windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                            hwnd, 0x0010, 0, 0,
                        );
                    }
                } else {
                    ui.refresh();
                }
                0
            }
            WM_MOUSEMOVE => {
                if !ui.tracking {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe { TrackMouseEvent(&mut track) };
                    ui.tracking = true;
                }
                let x = (lparam & 0xffff) as i16 as i32;
                let y = ((lparam >> 16) & 0xffff) as i16 as i32;
                let mut hover = ui.hit_test(x, y);
                if hover == 0 {
                    if let Some(kpi) = ui.kpi_hit(x, y) {
                        hover = KPI_HOVER_BASE + kpi;
                    }
                }
                // 悬停文件夹/设备行：列表下方显示完整路径或错误原因，替代没有
                // 系统 tooltip 的短板（自绘列表）。
                let logical_x = x * 96 / crate::native_theme::dpi();
                let logical_y = y * 96 / crate::native_theme::dpi();
                let (folder_rows, device_rows, item_rows) = ui.row_rects();
                let hit_row = |rows: &[(usize, RECT)]| {
                    rows.iter()
                        .find(|(_, rect)| {
                            logical_x >= rect.left
                                && logical_x < rect.right
                                && logical_y >= rect.top
                                && logical_y < rect.bottom
                        })
                        .map(|(idx, _)| *idx)
                };
                let hover_folder = hit_row(&folder_rows);
                let hover_device = hit_row(&device_rows);
                let hover_item = hit_row(&item_rows);
                if hover != ui.hover
                    || hover_folder != ui.hover_folder
                    || hover_device != ui.hover_device
                    || hover_item != ui.hover_item
                {
                    ui.hover = hover;
                    ui.hover_folder = hover_folder;
                    ui.hover_device = hover_device;
                    ui.hover_item = hover_item;
                    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                }
                0
            }
            WM_MOUSELEAVE => {
                // 鼠标移出窗口后清掉悬停高亮，避免按钮一直“亮着”。
                ui.tracking = false;
                if ui.hover != 0
                    || ui.hover_folder.is_some()
                    || ui.hover_device.is_some()
                    || ui.hover_item.is_some()
                {
                    ui.hover = 0;
                    ui.hover_folder = None;
                    ui.hover_device = None;
                    ui.hover_item = None;
                    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                }
                0
            }
            WM_SETCURSOR => {
                // 窗口客户区命中可点击区域时显示手型光标（HTCLIENT = 1）。
                if (lparam & 0xffff) as u32 == 1 {
                    let mut pt = POINT { x: 0, y: 0 };
                    unsafe {
                        GetCursorPos(&mut pt);
                        ScreenToClient(hwnd, &mut pt);
                    }
                    let hit = ui.hit_test(pt.x, pt.y);
                    let cursor = unsafe {
                        LoadCursorW(std::ptr::null_mut(), if hit != 0 { IDC_HAND } else { IDC_ARROW })
                    };
                    unsafe { SetCursor(cursor) };
                    return 1;
                }
                unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
            }
            WM_KEYDOWN => {
                let vk = wparam as u32;
                let ctrl = unsafe { GetKeyState(0x11) as u16 & 0x8000 != 0 };
                let action = match vk {
                    0x74 => BTN_SYNC, // F5
                    0x31 if ctrl => BTN_FOLDERS,
                    0x32 if ctrl => BTN_SHARE,
                    0x33 if ctrl => BTN_CONFLICTS,
                    0x34 if ctrl => BTN_TRASH,
                    0xBC if ctrl => BTN_SETTINGS, // Ctrl+,
                    _ => 0,
                };
                if action != 0 {
                    ui.action(action);
                }
                0
            }
            WM_LBUTTONDOWN => {
                let x = (lparam & 0xffff) as i16 as i32;
                let y = ((lparam >> 16) & 0xffff) as i16 as i32;
                let id = ui.hit_test(x, y);
                if id != 0 {
                    ui.action(id);
                } else if let Some(kpi) = ui.kpi_hit(x, y) {
                    // KPI 卡片可点：冲突/失败直达对应列表，进行中/已完成去传输队列。
                    match kpi {
                        2 => ui.action(BTN_CONFLICTS),
                        3 => ui.action(BTN_TRASH),
                        _ => {
                            ui.host.sync_now(None);
                            ui.refresh();
                        }
                    }
                }
                0
            }
            WM_MOUSEWHEEL => {
                // 在文件夹/设备卡片上滚动滚轮时翻看隐藏的列表项。
                let delta = (((wparam >> 16) & 0xffff) as u16 as i16) as i32;
                if delta != 0 {
                    let mut pt = POINT {
                        x: (lparam & 0xffff) as i16 as i32,
                        y: ((lparam >> 16) & 0xffff) as i16 as i32,
                    };
                    unsafe { ScreenToClient(hwnd, &mut pt) };
                    let dpi = crate::native_theme::dpi().max(1);
                    let mut cr: RECT = std::mem::zeroed();
                    unsafe { GetClientRect(hwnd, &mut cr) };
                    let (w, h) = (cr.right * 96 / dpi, cr.bottom * 96 / dpi);
                    let lx = pt.x * 96 / dpi;
                    let ly = pt.y * 96 / dpi;
                    let (_, folders_rect, devices_rect, _, _) = layout_buttons(w, h);
                    let inside = |r: RECT| lx >= r.left && lx < r.right && ly >= r.top && ly < r.bottom;
                    if inside(folders_rect) && ui.folders.len() > 1 {
                        let cur = ui.folder_scroll as i32;
                        let max = ui.folders.len().saturating_sub(1) as i32;
                        ui.folder_scroll = if delta > 0 { (cur - 1).max(0) } else { (cur + 1).min(max) } as usize;
                        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                    } else if inside(devices_rect) && ui.peers.len() > 1 {
                        let cur = ui.device_scroll as i32;
                        let max = ui.peers.len().saturating_sub(1) as i32;
                        ui.device_scroll = if delta > 0 { (cur - 1).max(0) } else { (cur + 1).min(max) } as usize;
                        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                    }
                }
                0
            }
            WM_SHOWWINDOW => {
                if wparam == 1 {
                    ui.start_timer();
                    ui.refresh();
                } else {
                    ui.stop_timer();
                }
                0
            }
            WM_GETMINMAXINFO => {
                let info = lparam as *mut MINMAXINFO;
                if !info.is_null() {
                    // 最小尺寸不能超过当前显示器工作区：1366×768@150% 等小屏上
                    // 固定 px(740)×px(500) 会超出可视区域，窗口无法完整显示。
                    let mut min_w = crate::native_theme::px(740);
                    let mut min_h = crate::native_theme::px(500);
                    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                    let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
                    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                    if !monitor.is_null() && unsafe { GetMonitorInfoW(monitor, &mut mi) } != 0 {
                        let work_w = mi.rcWork.right - mi.rcWork.left;
                        let work_h = mi.rcWork.bottom - mi.rcWork.top;
                        min_w = min_w.min((work_w - 40).max(360));
                        min_h = min_h.min((work_h - 60).max(280));
                    }
                    (*info).ptMinTrackSize.x = min_w;
                    (*info).ptMinTrackSize.y = min_h;
                }
                0
            }
            WM_DROPFILES => {
                unsafe { handle_drop(ui, wparam as HDROP) };
                0
            }
            WM_CLOSE => {
                if ui.keep_in_tray && !ui.host.should_quit() {
                    unsafe { ShowWindow(hwnd, SW_HIDE) };
                    0
                } else {
                    unsafe { DestroyWindow(hwnd) };
                    0
                }
            }
            WM_DESTROY => {
                ui.stop_timer();
                ui.save_window();
                crate::window::unregister_hwnd(hwnd as isize);
                if !QUIT_CLEANED.swap(true, Ordering::SeqCst) {
                    (ui.cleanup)();
                }
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        }
    }

    pub(super) fn run(
        host: Arc<Orchestrator>,
        data_dir: PathBuf,
        keep_in_tray: bool,
        cleanup: Arc<dyn Fn() + Send + Sync>,
        mut update_notice: Option<String>,
    ) -> bool {
        unsafe {
            // BIF_NEWDIALOGSTYLE 的系统目录选择框要求调用线程先初始化 COM 为 STA；
            // UI 线程统一初始化一次，弹窗关闭后进程退出时由系统回收。
            use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
            let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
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
            let title = wide("LanSync");
            let mut ui = Box::new(Ui {
                host,
                data_dir,
                keep_in_tray,
                cleanup,
                hwnd: std::ptr::null_mut(),
                timer_on: false,
                f_title: crate::native_theme::ui_fonts().title,
                f_h2: crate::native_theme::ui_fonts().h2,
                f_body: crate::native_theme::ui_fonts().body,
                f_bold: crate::native_theme::ui_fonts().bold,
                f_small: crate::native_theme::ui_fonts().small,
                f_kpi: crate::native_theme::ui_fonts().kpi,
                device_name: String::new(),
                version: crate::VERSION.to_string(),
                online: 0,
                peers: Vec::new(),
                folders: Vec::new(),
                active: 0,
                done: 0,
                conflicts: 0,
                failed: 0,
                percent: 100.0,
                items: Vec::new(),
                item_total: 0,
                share_offers: 0,
                last_sync: 0.0,
                hover: 0,
                tracking: false,
                theme_mode: String::new(),
                render_sig: String::new(),
                last_render: 0.0,
                speed: 0.0,
                eta: 0.0,
                folder_scroll: 0,
                device_scroll: 0,
                hover_folder: None,
                hover_device: None,
                hover_item: None,
            });
            let ui_ptr = &mut *ui as *mut Ui;
            let (mut w, mut h) = (crate::native_theme::px(800), crate::native_theme::px(560));
            let min_w = crate::native_theme::px(740);
            let min_h = crate::native_theme::px(500);
            // 只接受合理范围内的窗口尺寸记忆；旧版留下的超大尺寸（如 2320×1480）
            // 直接回落到默认小窗口，不再一打开就占满屏幕。
            let max_saved_w = crate::native_theme::px(1100);
            let max_saved_h = crate::native_theme::px(780);
            // 上次记住的窗口左上角（v3 起）；校验坐标落在某个显示器工作区内才使用。
            let mut saved_pos: Option<(i32, i32)> = None;
            if let Ok(text) = std::fs::read_to_string(ui.data_dir.join(".native-window.json")) {
                if let Ok(saved) = serde_json::from_str::<serde_json::Value>(&text) {
                    // 1.0.0 的旧文件没有版本号：一律当作旧尺寸忽略，
                    // 升级后第一次打开回到 800×560，避免继续继承“大窗口”。
                    let version = saved.get("v").and_then(|v| v.as_i64());
                    let is_current = version == Some(2) || version == Some(3);
                    if is_current {
                        if let (Some(sw), Some(sh)) = (
                            saved.get("w").and_then(|v| v.as_i64()),
                            saved.get("h").and_then(|v| v.as_i64()),
                        ) {
                            let (sw, sh) = (sw as i32, sh as i32);
                            if (min_w..=max_saved_w).contains(&sw)
                                && (min_h..=max_saved_h).contains(&sh)
                            {
                                w = sw;
                                h = sh;
                            }
                        }
                        if version == Some(3) {
                            saved_pos = saved
                                .get("x")
                                .and_then(|v| v.as_i64())
                                .zip(saved.get("y").and_then(|v| v.as_i64()))
                                .map(|(x, y)| (x as i32, y as i32));
                        }
                    }
                }
            }
            // 每次打开主窗口都居中到当前显示器工作区（尺寸保留上次记忆）。
            // 用工作区而不是整屏：高 DPI 小屏（如 1366×768@125%）窗口不能
            // 压到任务栏下面。
            let mut work: RECT = std::mem::zeroed();
            let have_work = SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                &mut work as *mut RECT as *mut core::ffi::c_void,
                0,
            ) != 0;
            let (work_w, work_h) = if have_work && work.right > work.left && work.bottom > work.top {
                (work.right - work.left, work.bottom - work.top)
            } else {
                (
                    GetSystemMetrics(SM_CXSCREEN).max(800),
                    GetSystemMetrics(SM_CYSCREEN).max(600),
                )
            };
            let eff_min_w = min_w.min((work_w - 20).max(320));
            let eff_min_h = min_h.min((work_h - 40).max(260));
            w = w.clamp(eff_min_w, (work_w - 20).max(eff_min_w));
            h = h.clamp(eff_min_h, (work_h - 40).max(eff_min_h));
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                w,
                h,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                ui_ptr as *const c_void,
            );
            if hwnd.is_null() {
                drop(ui);
                return false;
            }
            // 优先沿用上次位置（确保仍与某个显示器工作区有足够重叠），否则居中。
            let positioned = if let Some((sx, sy)) = saved_pos {
                crate::native_theme::place_window_if_visible(hwnd, sx, sy, w, h)
            } else {
                false
            };
            if !positioned {
                crate::native_theme::center_window(hwnd, std::ptr::null_mut());
            }
            crate::native_theme::apply_window(hwnd);
            DragAcceptFiles(hwnd, 1);
            ui.hwnd = hwnd;
            ui.start_timer();
            ui.refresh();
            ShowWindow(hwnd, SW_SHOW);
            if ui.host.should_quit() {
                // WebUI/托盘先于原生窗口启动；窗口注册前收到的 /api/quit 或托盘退出
                // 在这里补投 WM_CLOSE，避免退出标志被阻塞的消息循环忽略。
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(hwnd, 0x0010, 0, 0);
            }
            // 上次自动更新失败的提示：主窗口已建立后再弹（owner=主窗口），
            // 不再在同步核心启动前用 owner=NULL 阻塞整个启动过程。
            if let Some(notice) = update_notice.take() {
                crate::native_theme::message_box(
                    hwnd,
                    "LanSync 更新提示",
                    &notice,
                    crate::native_theme::MsgBoxKind::Warning,
                );
            }
            // 测试钩子：启动后模拟一次资源管理器拖入（多个路径用 | 分隔）。
            // 仅调试构建启用：正式版不允许通过环境变量绕过共享目录确认直接注入。
            #[cfg(debug_assertions)]
            if let Ok(spec) = std::env::var("LANSYNC_TEST_DROP") {
                if !spec.is_empty() {
                    let paths: Vec<&str> = spec.split('|').filter(|s| !s.is_empty()).collect();
                    if let Some(hdrop) = build_drop_handle(&paths) {
                        windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                            hwnd,
                            WM_DROPFILES,
                            hdrop as usize,
                            0,
                        );
                    }
                }
            }
            // 测试钩子：高 DPI 截图时直接打开设置窗口（仅调试构建）。
            #[cfg(debug_assertions)]
            if std::env::var("LANSYNC_OPEN_SETTINGS").is_ok() {
                crate::native_dialogs::settings(
                    Arc::clone(&ui.host),
                    hwnd as isize,
                    ui.data_dir.clone(),
                );
            }
            let mut msg: windows_sys::Win32::UI::WindowsAndMessaging::MSG = std::mem::zeroed();
            loop {
                let result = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
                if result == -1 || result == 0 {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            drop(ui);
            true
        }
    }
}

pub fn run(
    host: Arc<Orchestrator>,
    data_dir: PathBuf,
    keep_in_tray: bool,
    cleanup: Arc<dyn Fn() + Send + Sync>,
    update_notice: Option<String>,
) -> bool {
    #[cfg(windows)]
    {
        return imp::run(host, data_dir, keep_in_tray, cleanup, update_notice);
    }
    #[cfg(not(windows))]
    {
        let _ = (host, data_dir, keep_in_tray, cleanup, update_notice);
        false
    }
}

//! 原生界面统一主题（1.0.0）：浅色/深色配色、字体、自绘按钮与控件配色。
//!
//! 全部基于系统控件 + GDI 自绘，不引第三方 GUI 框架。主题支持「跟随系统 /
//! 浅色 / 深色」，保存在配置 theme 字段，切换后即时生效。
//! 设计基调：浅灰背景、白色卡片、蓝色主按钮、圆角、微软雅黑。

#![cfg(windows)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicI8, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, FillRect, GetDC,
    GetDeviceCaps, GetMonitorInfoW, GetStockObject, IntersectClipRect, InvalidateRect, LineTo,
    MapWindowPoints, MonitorFromWindow, MoveToEx, ReleaseDC, RestoreDC, RoundRect, SaveDC, ScreenToClient,
    SelectObject, SetBkColor, SetBkMode, SetTextColor, SetViewportOrgEx, CLEARTYPE_QUALITY,
    DEFAULT_CHARSET, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC, HGDIOBJ, LOGPIXELSY,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, NULL_PEN, PS_SOLID, TRANSPARENT,
};
use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD,
};
use windows_sys::Win32::UI::Controls::{
    SetScrollInfo, SetWindowTheme, DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED,
    ODT_BUTTON,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, IsWindowEnabled, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_ESCAPE, VK_RETURN,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, GetClassNameW, GetClientRect, GetCursorPos, GetDlgItem,
    GetScrollInfo, GetMessageW, GetParent, GetPropW, GetSystemMetrics, GetWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GW_CHILD, GW_HWNDNEXT, IsChild,
    IsDialogMessageW, IsWindow, MoveWindow, PostMessageW, PostQuitMessage,
    SendMessageW, SetForegroundWindow, SetPropW, SetWindowLongPtrW, SetWindowPos, SetWindowTextW,
    TranslateMessage, GWLP_USERDATA, GWL_STYLE, MSG,
    SB_HORZ, SB_VERT, SCROLLINFO, SIF_PAGE, SIF_POS, SIF_RANGE, SIF_TRACKPOS,
    SM_CXSCREEN, SM_CYSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, WM_COMMAND, WM_KEYDOWN, WM_SETFONT,
};

pub const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

/// 统一配色。字段语义与主窗口原有常量一致。
#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: u32,
    pub card: u32,
    pub border: u32,
    pub text: u32,
    pub muted: u32,
    pub primary: u32,
    pub primary_dark: u32,
    pub primary_soft: u32,
    pub success: u32,
    pub warn: u32,
    pub danger: u32,
    pub track: u32,
    pub soft_red: u32,
    pub soft_green: u32,
    pub divider: u32,
    pub input_bg: u32,
    pub input_border: u32,
    pub row_hover: u32,
    pub shadow: u32,
}

const LIGHT: Palette = Palette {
    bg: rgb(245, 246, 248),
    card: rgb(255, 255, 255),
    border: rgb(229, 231, 235),
    text: rgb(17, 24, 39),
    muted: rgb(107, 114, 128),
    primary: rgb(37, 99, 235),
    primary_dark: rgb(29, 78, 216),
    primary_soft: rgb(239, 246, 255),
    success: rgb(22, 163, 74),
    warn: rgb(217, 119, 6),
    danger: rgb(220, 38, 38),
    track: rgb(229, 231, 235),
    soft_red: rgb(254, 226, 226),
    soft_green: rgb(220, 252, 231),
    divider: rgb(243, 244, 246),
    input_bg: rgb(243, 244, 246),
    input_border: rgb(209, 213, 219),
    row_hover: rgb(249, 250, 251),
    shadow: rgb(232, 235, 240),
};

const DARK: Palette = Palette {
    bg: rgb(20, 22, 26),
    card: rgb(30, 33, 38),
    border: rgb(44, 49, 56),
    text: rgb(229, 231, 235),
    muted: rgb(156, 163, 175),
    // 主按钮用白字：深色主题下蓝色/红色填充都要保持 >= 4.5:1 对比度。
    primary: rgb(37, 99, 235),
    primary_dark: rgb(29, 78, 216),
    primary_soft: rgb(30, 42, 68),
    success: rgb(74, 222, 128),
    warn: rgb(251, 191, 36),
    danger: rgb(185, 28, 28),
    track: rgb(44, 49, 56),
    soft_red: rgb(59, 29, 29),
    soft_green: rgb(20, 48, 31),
    divider: rgb(38, 43, 49),
    input_bg: rgb(23, 26, 31),
    input_border: rgb(58, 64, 74),
    row_hover: rgb(35, 40, 48),
    shadow: rgb(12, 14, 18),
};

static THEME_MODE: AtomicU8 = AtomicU8::new(0);
static SYSTEM_DARK: AtomicI8 = AtomicI8::new(-1);
/// 正在被按下的自绘复选框 HWND（拖动移出后松开不切换）。
static CHECK_PRESSED: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[cfg(debug_assertions)]
fn env_forced_dark() -> Option<bool> {
    // 测试/截图钩子：LANSYNC_THEME=dark|light 可强制主题，不影响产品默认行为。
    let forced = std::env::var("LANSYNC_THEME").ok()?;
    match forced.trim().to_ascii_lowercase().as_str() {
        "dark" => Some(true),
        "light" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_dark_prefers_light_theme_value() {
        // Windows 10/11 标准：AppsUseLightTheme 0 = 深色、1 = 浅色。
        assert!(system_dark_from_values(Some(0), None));
        assert!(!system_dark_from_values(Some(1), None));
        // 两个值同时存在时以 AppsUseLightTheme 为准（旧键只作兼容）。
        assert!(system_dark_from_values(Some(0), Some(0)));
        assert!(!system_dark_from_values(Some(1), Some(1)));
        // 旧预览版只有 AppsUseDarkMode（非 0 = 深色）。
        assert!(system_dark_from_values(None, Some(1)));
        assert!(!system_dark_from_values(None, Some(0)));
        // 都读不到时按浅色处理（与系统默认一致）。
        assert!(!system_dark_from_values(None, None));
    }

    #[test]
    fn theme_mode_normalizes_unknown_values() {
        assert_eq!(set_theme_mode("dark"), "dark");
        assert_eq!(set_theme_mode("light"), "light");
        assert_eq!(set_theme_mode("system"), "system");
        assert_eq!(set_theme_mode("blue"), "system");
        let _ = set_theme_mode("system");
    }
}

/// 把「应用使用浅色主题」与旧版「应用使用深色模式」两个注册表值换算为
/// 当前是否为深色。Windows 10/11 标准值是 `AppsUseLightTheme`（0 深色 / 1 浅色）；
/// 部分旧预览版只有 `AppsUseDarkMode`（非 0 深色）。
fn system_dark_from_values(light_theme: Option<u32>, dark_mode: Option<u32>) -> bool {
    if let Some(light) = light_theme {
        return light == 0;
    }
    matches!(dark_mode, Some(value) if value != 0)
}

fn registry_personalize_dword(name: &str) -> Option<u32> {
    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let value: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut data as *mut u32 as *mut core::ffi::c_void,
            &mut size,
        )
    };
    if rc == 0 && size as usize >= std::mem::size_of::<u32>() {
        Some(data)
    } else {
        None
    }
}

fn registry_system_dark() -> bool {
    system_dark_from_values(
        registry_personalize_dword("AppsUseLightTheme"),
        registry_personalize_dword("AppsUseDarkMode"),
    )
}

/// 当前主题模式："system" / "light" / "dark"。
pub fn theme_mode() -> &'static str {
    match THEME_MODE.load(Ordering::SeqCst) {
        1 => "light",
        2 => "dark",
        _ => "system",
    }
}

/// 设置界面主题（设置页/启动时调用），立即生效。
pub fn set_theme_mode(mode: &str) -> &'static str {
    let normalized = crate::config::normalize_theme(mode);
    let code = match normalized {
        "light" => 1,
        "dark" => 2,
        _ => 0,
    };
    let before_dark = is_dark();
    THEME_MODE.store(code, Ordering::SeqCst);
    SYSTEM_DARK.store(-1, Ordering::SeqCst);
    if is_dark() != before_dark {
        reset_brushes();
    }
    normalized
}

/// 是否使用深色：配置为 light/dark 时固定，system 时跟随系统「应用模式」。
/// 读取失败按浅色处理。
pub fn is_dark() -> bool {
    #[cfg(debug_assertions)]
    if let Some(forced) = env_forced_dark() {
        return forced;
    }
    match THEME_MODE.load(Ordering::SeqCst) {
        1 => false,
        2 => true,
        _ => {
            let cached = SYSTEM_DARK.load(Ordering::SeqCst);
            if cached >= 0 {
                cached == 1
            } else {
                let value = registry_system_dark();
                SYSTEM_DARK.store(if value { 1 } else { 0 }, Ordering::SeqCst);
                value
            }
        }
    }
}

/// 系统主题变化（WM_SETTINGCHANGE）时调用：重新读取系统模式，
/// 若解析结果发生变化则刷新画刷并返回 true。
pub fn refresh_system_theme() -> bool {
    let before = is_dark();
    SYSTEM_DARK.store(-1, Ordering::SeqCst);
    let after = is_dark();
    if before != after {
        reset_brushes();
    }
    before != after
}

/// 调色板按当前主题动态返回（不再在进程启动时锁死）。
pub fn palette() -> &'static Palette {
    if is_dark() {
        &DARK
    } else {
        &LIGHT
    }
}

fn reset_brushes() {
    // 所有窗口类注册时 hbrBackground 均为空（WM_ERASEBKGND 里按当前主题画刷重绘），
    // 因此这里删除旧画刷不会留下窗口类持有的悬空 GDI 句柄。
    for slot in [&BG_BRUSH, &INPUT_BRUSH] {
        let old = slot.swap(0, Ordering::SeqCst);
        if old != 0 {
            unsafe { DeleteObject(old as HGDIOBJ) };
        }
    }
}

/// 系统 DPI（96 为 100%）。进程启动时调用 `enable_dpi_awareness` 后取值。
pub fn dpi() -> i32 {
    static VALUE: OnceLock<i32> = OnceLock::new();
    *VALUE.get_or_init(|| {
        // 测试/截图钩子：LANSYNC_DPI=144/192 可模拟高 DPI（仅 debug 构建）。
        #[cfg(debug_assertions)]
        if let Ok(forced) = std::env::var("LANSYNC_DPI") {
            if let Ok(value) = forced.trim().parse::<i32>() {
                return value.max(96);
            }
        }
        let hdc = unsafe { GetDC(std::ptr::null_mut()) };
        if hdc.is_null() {
            return 96;
        }
        let dpi = unsafe { GetDeviceCaps(hdc, LOGPIXELSY as i32) };
        unsafe { ReleaseDC(std::ptr::null_mut(), hdc) };
        dpi.max(96)
    })
}

/// 逻辑像素 → 物理像素。
pub fn px(value: i32) -> i32 {
    ((value as f64) * (dpi() as f64) / 96.0).round() as i32
}

/// 声明系统 DPI 感知，避免 Windows 把窗口位图整体拉伸成马赛克。
/// 必须在创建任何窗口之前调用。
pub fn enable_dpi_awareness() {
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetProcessDPIAware();
    }
}

pub struct Fonts {
    pub title: HGDIOBJ,
    pub h2: HGDIOBJ,
    pub body: HGDIOBJ,
    pub bold: HGDIOBJ,
    pub small: HGDIOBJ,
    pub kpi: HGDIOBJ,
}

// GDI 字体句柄是进程级只读值，跨线程读取安全（只在 UI 线程使用）。
unsafe impl Send for Fonts {}
unsafe impl Sync for Fonts {}

pub fn fonts() -> &'static Fonts {
    // 统一走按 DPI 缩放的字号，避免不同弹窗混用逻辑字号导致高 DPI 下大小不一。
    ui_fonts()
}

/// 子控件与自绘统一字体：按 DPI 放大后的物理像素尺寸。
/// 字号规范（96 DPI 逻辑像素）：标题 20 / 区块标题 14 / 正文 13 / 辅助 12 / 指标 24。
pub fn ui_fonts() -> &'static Fonts {
    static FONTS: OnceLock<Fonts> = OnceLock::new();
    FONTS.get_or_init(|| Fonts {
        title: make_font(px(-20), FW_SEMIBOLD),
        h2: make_font(px(-14), FW_SEMIBOLD),
        body: make_font(px(-13), FW_NORMAL),
        bold: make_font(px(-13), FW_SEMIBOLD),
        small: make_font(px(-12), FW_NORMAL),
        kpi: make_font(px(-24), FW_BOLD),
    })
}

fn make_font(height: i32, weight: u32) -> HGDIOBJ {
    let face: Vec<u16> = "Microsoft YaHei UI"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let font = unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    };
    font as HGDIOBJ
}

static BG_BRUSH: AtomicUsize = AtomicUsize::new(0);
static INPUT_BRUSH: AtomicUsize = AtomicUsize::new(0);

fn cached_brush(slot: &AtomicUsize, color: u32) -> HBRUSH {
    let cached = slot.load(Ordering::Relaxed);
    if cached != 0 {
        return cached as HBRUSH;
    }
    let handle = unsafe { CreateSolidBrush(color) } as usize;
    slot.store(handle, Ordering::Relaxed);
    handle as HBRUSH
}

pub fn bg_brush() -> HBRUSH {
    cached_brush(&BG_BRUSH, palette().bg)
}

fn input_brush() -> HBRUSH {
    cached_brush(&INPUT_BRUSH, palette().input_bg)
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_text(hwnd: HWND, text: &str) {
    let text = wide(text);
    unsafe { SetWindowTextW(hwnd, text.as_ptr()) };
}

///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn text_of(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd).max(0) as usize;
    let mut buffer = vec![0u16; len + 2];
    let copied = GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
    String::from_utf16_lossy(&buffer[..copied.max(0) as usize])
}

/// 按钮视觉类型：主操作、次操作、危险操作。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary = 1,
    Secondary = 2,
    Danger = 3,
    Check = 4,
    Choice = 5,
}

const WM_MOUSEMOVE: u32 = 0x0200;
const WM_MOUSELEAVE: u32 = 0x02A3;

const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const LBS_NOTIFY: u32 = 0x0001;
const LBS_OWNERDRAWFIXED: u32 = 0x0010;
const LBS_HASSTRINGS: u32 = 0x0040;
const WS_BORDER: u32 = 0x0080_0000;
const WS_VSCROLL: u32 = 0x0020_0000;
const WS_HSCROLL: u32 = 0x0010_0000;
const BS_OWNERDRAW: u32 = 0x000B;
const ES_AUTOHSCROLL: u32 = 0x0080;
const ES_MULTILINE: u32 = 0x0004;
const ES_WANTRETURN: u32 = 0x1000;
const SS_NOPREFIX: u32 = 0x0080;

pub const WM_CTLCOLORSTATIC: u32 = 0x0138;
pub const WM_CTLCOLOREDIT: u32 = 0x0133;
pub const WM_CTLCOLORBTN: u32 = 0x0135;
pub const WM_CTLCOLORLISTBOX: u32 = 0x0134;
pub const WM_ERASEBKGND: u32 = 0x0014;
pub const WM_DRAWITEM: u32 = 0x002B;
const LB_SETITEMHEIGHT: u32 = 0x01A0;
const WM_SETICON: u32 = 0x0080;

fn hot_set() -> &'static Mutex<Vec<isize>> {
    static HOT: OnceLock<Mutex<Vec<isize>>> = OnceLock::new();
    HOT.get_or_init(|| Mutex::new(Vec::new()))
}

fn is_hot(hwnd: HWND) -> bool {
    hot_set()
        .lock()
        .map(|list| list.contains(&(hwnd as isize)))
        .unwrap_or(false)
}

fn hot_remove(hwnd: HWND) {
    if let Ok(mut list) = hot_set().lock() {
        list.retain(|item| *item != hwnd as isize);
    }
}

unsafe extern "system" fn button_subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match message {
        0x0082 => {
            // WM_NCDESTROY：清掉悬停记录，避免销毁后的句柄值被新控件复用时误判为悬停。
            hot_remove(hwnd);
        }
        WM_MOUSEMOVE => {
            let first = {
                let mut list = match hot_set().lock() {
                    Ok(list) => list,
                    Err(_) => return DefSubclassProc(hwnd, message, wparam, lparam),
                };
                if list.contains(&(hwnd as isize)) {
                    false
                } else {
                    list.push(hwnd as isize);
                    true
                }
            };
            if first {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
        }
        WM_MOUSELEAVE => {
            hot_remove(hwnd);
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        0x0202 => {
            // 自绘复选框：自己切换勾选状态（BS_OWNERDRAW 不会自动切换）。
            // 只有按下时落在控件上、松开时仍在控件内才切换，和系统复选框一致。
            let kind = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as i64;
            if kind == ButtonKind::Check as i64 {
                let pressed = CHECK_PRESSED.load(Ordering::SeqCst) == hwnd as isize;
                CHECK_PRESSED.store(0, Ordering::SeqCst);
                if pressed {
                    let mut cursor = POINT { x: 0, y: 0 };
                    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    let inside = if GetCursorPos(&mut cursor) != 0
                        && ScreenToClient(hwnd, &mut cursor) != 0
                        && GetClientRect(hwnd, &mut rc) != 0
                    {
                        cursor.x >= rc.left && cursor.x < rc.right && cursor.y >= rc.top && cursor.y < rc.bottom
                    } else {
                        let cx = (lparam & 0xffff) as i16 as i32;
                        let cy = ((lparam >> 16) & 0xffff) as i16 as i32;
                        GetClientRect(hwnd, &mut rc) != 0
                            && cx >= rc.left && cx < rc.right && cy >= rc.top && cy < rc.bottom
                    };
                    if inside {
                        let next = !checked(hwnd);
                        set_checked(hwnd, next);
                    }
                }
            }
        }
        0x0201 => {
            let kind = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as i64;
            if kind == ButtonKind::Check as i64 {
                CHECK_PRESSED.store(hwnd as isize, Ordering::SeqCst);
            }
        }
        0x0215 => {
            // WM_CAPTURECHANGED：按下后拖走/失去捕获，取消本次切换。
            if CHECK_PRESSED.load(Ordering::SeqCst) == hwnd as isize {
                CHECK_PRESSED.store(0, Ordering::SeqCst);
            }
        }
        0x00F0 => {
            // BM_GETCHECK：向系统/辅助功能暴露真实勾选状态。
            let kind = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as i64;
            if kind == ButtonKind::Check as i64 {
                return if checked(hwnd) { 1 } else { 0 };
            }
        }
        0x00F1 => {
            // BM_SETCHECK：同步自绘状态与系统记录。
            let kind = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as i64;
            if kind == ButtonKind::Check as i64 {
                set_checked(hwnd, wparam != 0);
                return 0;
            }
        }
        0x0101 => {
            // WM_KEYUP：键盘 Space 也要能切换自绘复选框（BS_OWNERDRAW 不会自动切换）。
            let kind = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as i64;
            if kind == ButtonKind::Check as i64 && wparam as u32 == 0x20 {
                let next = !checked(hwnd);
                set_checked(hwnd, next);
            }
        }
        0x0007 | 0x0008 => {
            // WM_SETFOCUS / WM_KILLFOCUS：刷新焦点环
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        _ => {}
    }
    DefSubclassProc(hwnd, message, wparam, lparam)
}

/// 创建自绘按钮。kind 存进 GWLP_USERDATA，WM_DRAWITEM 时读取。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn create_button(
    parent: HWND,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
    kind: ButtonKind,
) -> HWND {
    let class = wide("BUTTON");
    let text = wide(text);
    let style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_OWNERDRAW;
    let (x, y, w, h) = (px(x), px(y), px(w), px(h));
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            text.as_ptr(),
            style,
            x,
            y,
            w,
            h,
            parent,
            id as _,
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, kind as isize);
        SendMessageW(hwnd, WM_SETFONT, ui_fonts().body as WPARAM, 1);
        SetWindowSubclass(hwnd, Some(button_subclass), 0x4C53, 0);
    }
    // 焦点在某个按钮上时按 Enter 触发该按钮本身，而不是弹窗默认按钮。
    bind_enter(hwnd, id);
    hwnd
}

fn create_child(parent: HWND, class: &str, text: &str, style: u32, id: usize) -> HWND {
    let class = wide(class);
    let text = wide(text);
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            text.as_ptr(),
            style,
            0,
            0,
            10,
            10,
            parent,
            id as _,
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    unsafe { SendMessageW(hwnd, WM_SETFONT, ui_fonts().body as WPARAM, 1) };
    hwnd
}

pub fn create_label(parent: HWND, text: &str) -> HWND {
    create_child(parent, "STATIC", text, WS_CHILD | WS_VISIBLE | SS_NOPREFIX, 0)
}

/// 无边框输入框（由父窗口自绘圆角边框），带 10px 左右内边距。
/// 多行 EDIT 按内容多少动态显示/隐藏竖向滚动条：内容少时保持干净，
/// 内容超出可视行数时才出现滚动条（替代固定 WS_VSCROLL）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn refresh_multiline_scrollbar(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetClientRect(hwnd, &mut rc) } == 0 {
        return;
    }
    let visible_lines = ((rc.bottom - px(10)) / px(18)).max(1) as usize;
    let lines = unsafe { text_of(hwnd) }.lines().count().max(1);
    let need = lines > visible_lines;
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 };
    let has = style & 0x0020_0000 != 0; // WS_VSCROLL
    if need != has {
        let new_style = if need {
            style | 0x0020_0000
        } else {
            style & !0x0020_0000
        };
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

pub fn create_input(parent: HWND, text: &str, multiline: bool) -> HWND {
    // 多行输入：自动换行并竖向滚动（不能带 ES_AUTOHSCROLL 否则长说明不换行）。
    // 不常驻 WS_VSCROLL：内容少时不显示多余滚动条；多行仍可用滚轮/键盘滚动。
    let style = if multiline {
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_MULTILINE | ES_WANTRETURN | 0x0040
    } else {
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL
    };
    let hwnd = create_child(parent, "EDIT", text, style, 0);
    unsafe {
        // EM_SETMARGINS(EC_LEFTMARGIN|EC_RIGHTMARGIN, left|right<<16)
        // 边距按 DPI 缩放，否则 200% 缩放下文字几乎贴边。
        let margin = px(10).clamp(0, 0x7fff) as u32;
        SendMessageW(
            hwnd,
            0x00D3,
            0x0001 | 0x0002,
            (margin | (margin << 16)) as isize,
        );
        SetWindowSubclass(hwnd, Some(edit_subclass), 0x4C53, 0);
        theme_control_scrollbars(hwnd);
    }
    hwnd
}

pub fn create_edit(parent: HWND, text: &str, multiline: bool) -> HWND {
    let mut style = WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL;
    if multiline {
        style |= ES_MULTILINE | ES_WANTRETURN;
    }
    let hwnd = create_child(parent, "EDIT", text, style, 0);
    unsafe { SetWindowSubclass(hwnd, Some(edit_subclass), 0x4C53, 0) };
    hwnd
}

/// 输入框键盘快捷键：Ctrl+A/C/V/X/Z（TranslateMessage 把它们翻成 WM_CHAR 控制码）。
unsafe extern "system" fn edit_subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == 0x0007 || message == 0x0008 {
        // 焦点进入/离开输入框：让父窗口重绘输入框焦点环
        let parent = GetParent(hwnd);
        if !parent.is_null() {
            InvalidateRect(parent, std::ptr::null(), 0);
        }
    }
    if message == 0x0082 {
        // WM_NCDESTROY：清掉占位文案记录，避免窗口句柄复用后串提示。
        if let Ok(mut map) = cue_map().lock() {
            map.remove(&(hwnd as isize));
        }
        if let Ok(mut map) = frame_map().lock() {
            map.remove(&(hwnd as isize));
        }
    }
    if message == 0x000F {
        // WM_PAINT：先让 EDIT 画完背景/文本，再在空内容上叠加占位提示。
        let result = DefSubclassProc(hwnd, message, wparam, lparam);
        draw_edit_cue(hwnd);
        return result;
    }
    if message == 0x020A {
        // WM_MOUSEWHEEL：多行 EDIT 去掉常驻 WS_VSCROLL 后，滚轮需要手动滚动。
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & ES_MULTILINE != 0 {
            let delta = (((wparam >> 16) & 0xffff) as u16 as i16) as i32;
            if delta != 0 {
                let lines = if delta > 0 { -3 } else { 3 };
                SendMessageW(hwnd, 0x00B6, 0, (lines as isize) as LPARAM); // EM_LINESCROLL
                return 0;
            }
        }
    }
    if message == 0x0102 {
        match wparam as u32 {
            1 => {
                SendMessageW(hwnd, 0x00B1, 0, -1isize); // EM_SETSEL 全选
                return 0;
            }
            3 => {
                SendMessageW(hwnd, 0x0301, 0, 0); // WM_COPY
                return 0;
            }
            22 => {
                SendMessageW(hwnd, 0x0302, 0, 0); // WM_PASTE
                return 0;
            }
            24 => {
                SendMessageW(hwnd, 0x0300, 0, 0); // WM_CUT
                return 0;
            }
            26 => {
                SendMessageW(hwnd, 0x0304, 0, 0); // WM_UNDO
                return 0;
            }
            _ => {}
        }
    }
    DefSubclassProc(hwnd, message, wparam, lparam)
}

/// 当前焦点是否为多行输入框（此时 Enter 应换行，不触发默认按钮）。
unsafe fn focus_is_multiline(hwnd: HWND) -> bool {
    let focus = GetFocus();
    if focus.is_null() || IsChild(hwnd, focus) == 0 {
        return false;
    }
    let style = GetWindowLongPtrW(focus, GWL_STYLE) as u32;
    if style & 0x0004 == 0 {
        return false;
    }
    let mut buf = [0u16; 16];
    let n = GetClassNameW(focus, buf.as_mut_ptr(), buf.len() as i32);
    if n <= 0 {
        return false;
    }
    String::from_utf16_lossy(&buf[..n as usize]).eq_ignore_ascii_case("edit")
}

/// 模态弹窗统一消息循环：Tab 焦点切换（IsDialogMessage）、Esc 关闭、Enter 触发默认按钮。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn run_modal_loop(hwnd: HWND, parent: HWND, default_id: usize) {
    // 真正禁用父窗口：弹窗打开期间父窗口的按钮/拖拽/快捷键都不响应，避免叠出多个弹窗。
    let parent_disabled = if !parent.is_null() {
        let was_enabled = IsWindowEnabled(parent) != 0;
        if was_enabled {
            EnableWindow(parent, 0);
        }
        was_enabled
    } else {
        false
    };
    let mut msg: MSG = std::mem::zeroed();
    // 打开弹窗时先把初始焦点控件滚入视口（例如更新窗口的底部按钮）；
    // 之后只在焦点真正切换（Tab/点击）时自动滚动，避免用户手动滚到底
    // 又被顶部仍持有焦点的控件“拽回去”。
    let mut last_focus = GetFocus();
    scroll_focus_into_view(hwnd);
    loop {
        let result = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
        if result == 0 {
            // 收到 WM_QUIT。弹窗自身销毁会 PostQuitMessage（只用于结束本层
            // 模态循环）；如果父窗口此时已经不在了，说明整个程序正在退出
            // （主窗口被销毁会连带销毁它的所有 owner 弹窗），必须把 WM_QUIT
            // 继续投给外层主消息循环，否则主循环永远阻塞，进程变成无窗口
            // 僵尸并继续占用端口与单实例锁。
            if !parent.is_null() && IsWindow(parent) == 0 {
                PostQuitMessage(0);
            }
            break;
        }
        if result == -1 || msg.message == 0x0012 {
            // 0x0012 = WM_QUIT：模态窗口销毁时投递，只结束本次模态循环。
            break;
        }
        if msg.message == WM_KEYDOWN {
            let vk = msg.wParam as u32;
            if vk == VK_ESCAPE as u32 {
                PostMessageW(hwnd, 0x0010, 0, 0); // WM_CLOSE
                continue;
            }
            if vk == VK_RETURN as u32 && !focus_is_multiline(hwnd) {
                // 忽略长按自动重复（lParam bit 30）与目标按钮不存在/被禁用的回车，
                // 避免对着灰掉的默认按钮反复投递 WM_COMMAND。
                let repeat = (msg.lParam & (1 << 30)) != 0;
                if repeat {
                    continue;
                }
                let focus = GetFocus();
                let target = if !focus.is_null() {
                    let bound = GetPropW(focus, enter_prop().as_ptr()) as usize;
                    if bound != 0 { bound } else { default_id }
                } else {
                    default_id
                };
                if target != 0 {
                    let control = GetDlgItem(hwnd, target as i32);
                    if !control.is_null() && IsWindowEnabled(control) != 0 {
                        PostMessageW(hwnd, WM_COMMAND, target, 0);
                    }
                    continue;
                }
            }
        }
        if IsDialogMessageW(hwnd, &mut msg) != 0 {
            let focus = GetFocus();
            if focus != last_focus {
                last_focus = focus;
                scroll_focus_into_view(hwnd);
            }
            continue;
        }
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
        let focus = GetFocus();
        if focus != last_focus {
            last_focus = focus;
            scroll_focus_into_view(hwnd);
        }
    }
    if parent_disabled && IsWindow(parent) != 0 {
        EnableWindow(parent, 1);
    }
    SetForegroundWindow(parent);
}

unsafe extern "system" fn focus_subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == 0x0007 || message == 0x0008 {
        let parent = GetParent(hwnd);
        if !parent.is_null() {
            InvalidateRect(parent, std::ptr::null(), 0);
        }
    }
    DefSubclassProc(hwnd, message, wparam, lparam)
}

/// 设置列表项行高（逻辑像素），用于需要两行文字的列表（邀请/冲突/回收区）。
/// 必须在填充条目之前调用，之后自动重绘。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_listbox_row_height(hwnd: HWND, logical_h: i32) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SendMessageW(hwnd, LB_SETITEMHEIGHT, 0, px(logical_h) as isize);
        InvalidateRect(hwnd, std::ptr::null(), 1);
    }
}

/// 返回鼠标指针当前所在列表项的下标（不在列表/不在条目上返回 None）。
/// 供各弹窗实现“悬停查看完整文本”，避免长路径/长名称被截断后无法读全。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn listbox_hit_item(list: HWND) -> Option<usize> {
    if list.is_null() {
        return None;
    }
    unsafe {
        let mut pt: POINT = std::mem::zeroed();
        if GetCursorPos(&mut pt) == 0 {
            return None;
        }
        ScreenToClient(list, &mut pt);
        let mut rc: RECT = std::mem::zeroed();
        if GetClientRect(list, &mut rc) == 0 {
            return None;
        }
        if pt.x < rc.left || pt.x >= rc.right || pt.y < rc.top || pt.y >= rc.bottom {
            return None;
        }
        let packed = ((pt.y as isize) << 16) | (pt.x as isize & 0xffff);
        let result = SendMessageW(list, 0x01A9, 0, packed); // LB_ITEMFROMPOINT
        let index = (result & 0xffff) as usize;
        let outside = (result >> 16) & 0xffff;
        if outside != 0 {
            return None;
        }
        let count = SendMessageW(list, 0x018B, 0, 0) as usize; // LB_GETCOUNT
        if index < count {
            Some(index)
        } else {
            None
        }
    }
}

/// 读取列表项完整文本。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn listbox_item_text(list: HWND, index: usize) -> String {
    if list.is_null() {
        return String::new();
    }
    unsafe {
        let len = SendMessageW(list, 0x018A, index, 0); // LB_GETTEXTLEN
        if len <= 0 {
            return String::new();
        }
        let mut buffer = vec![0u16; len as usize + 1];
        let got = SendMessageW(list, 0x0189, index, buffer.as_mut_ptr() as isize); // LB_GETTEXT
        if got <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buffer[..got as usize]).replace(['\r', '\n'], "  ")
    }
}

/// 列表悬停通知消息（发往列表父窗口）：wparam = 条目下标 + 1，0 表示移出列表。
pub const LIST_HOVER_MSG: u32 = 0x8000 + 0x51;

fn hover_last() -> &'static Mutex<HashMap<isize, usize>> {
    static MAP: OnceLock<Mutex<HashMap<isize, usize>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

unsafe extern "system" fn list_hover_subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match message {
        0x0200 => {
            // WM_MOUSEMOVE：计算指针下条目，变化时通知父窗口显示完整文本。
            let mut track = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            unsafe { TrackMouseEvent(&mut track) };
            let current = unsafe { listbox_hit_item(hwnd) }.map(|i| i + 1).unwrap_or(0);
            let changed = {
                if let Ok(mut map) = hover_last().lock() {
                    let old = map.get(&(hwnd as isize)).copied().unwrap_or(0);
                    if old != current {
                        map.insert(hwnd as isize, current);
                        true
                    } else {
                        false
                    }
                } else {
                    true
                }
            };
            if changed {
                let parent = unsafe { GetParent(hwnd) };
                if !parent.is_null() {
                    unsafe { SendMessageW(parent, LIST_HOVER_MSG, current, hwnd as isize) };
                }
            }
        }
        0x02A3 => {
            // WM_MOUSELEAVE：清空悬停提示。
            if let Ok(mut map) = hover_last().lock() {
                map.insert(hwnd as isize, 0);
            }
            let parent = unsafe { GetParent(hwnd) };
            if !parent.is_null() {
                unsafe { SendMessageW(parent, LIST_HOVER_MSG, 0, 0) };
            }
        }
        0x0002 => {
            if let Ok(mut map) = hover_last().lock() {
                map.remove(&(hwnd as isize));
            }
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

/// 给列表启用“悬停通知父窗口”（父窗口处理 LIST_HOVER_MSG 后在状态栏/提示区显示全文）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn attach_list_hover(list: HWND) {
    if !list.is_null() {
        unsafe { SetWindowSubclass(list, Some(list_hover_subclass), 0x4C54, 0) };
    }
}

pub fn create_listbox(parent: HWND) -> HWND {
    create_listbox_id(parent, 0)
}

pub fn create_listbox_id(parent: HWND, id: usize) -> HWND {
    let hwnd = create_child(
        parent,
        "LISTBOX",
        "",
        WS_CHILD
            | WS_VISIBLE
            | WS_VSCROLL
            | WS_TABSTOP
            | LBS_NOTIFY
            | LBS_OWNERDRAWFIXED
            | LBS_HASSTRINGS,
        id,
    );
    // 行高 28 逻辑像素：与 13px 正文字体协调，中文行不拥挤。
    unsafe {
        SendMessageW(hwnd, LB_SETITEMHEIGHT, 0, px(28) as isize);
        SetWindowSubclass(hwnd, Some(focus_subclass), 0x4C53, 0);
        theme_control_scrollbars(hwnd);
    }
    hwnd
}

fn button_bg_prop() -> Vec<u16> {
    "LanSync buttonBg".encode_utf16().chain(std::iter::once(0)).collect()
}

/// 让自绘按钮使用卡片底色，圆角外露出的背景与卡片一致。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_button_bg(hwnd: HWND, color: u32) {
    unsafe { SetPropW(hwnd, button_bg_prop().as_ptr(), color as usize as _) };
}

fn check_bg_prop() -> Vec<u16> {
    "LanSyncCheckBg".encode_utf16().chain(std::iter::once(0)).collect()
}

/// 让复选框绘制在卡片上时使用卡片底色（默认窗口底色）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_check_bg(hwnd: HWND, color: u32) {
    unsafe { SetPropW(hwnd, check_bg_prop().as_ptr(), color as usize as _) };
}

fn check_prop() -> Vec<u16> {
    "LanSyncChecked".encode_utf16().chain(std::iter::once(0)).collect()
}

/// 读取自绘复选框勾选状态。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn checked(hwnd: HWND) -> bool {
    unsafe { GetPropW(hwnd, check_prop().as_ptr()) as isize == 1 }
}

/// 设置自绘复选框勾选状态并重绘。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_checked(hwnd: HWND, value: bool) {
    unsafe {
        SetPropW(hwnd, check_prop().as_ptr(), if value { 1 } else { 0 } as _);
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

pub fn create_checkbox(parent: HWND, text: &str) -> HWND {
    let hwnd = create_child(
        parent,
        "BUTTON",
        text,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_OWNERDRAW,
        0,
    );
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ButtonKind::Check as isize);
        SetWindowSubclass(hwnd, Some(button_subclass), 0x4C53, 0);
    }
    hwnd
}

fn choice_prop() -> Vec<u16> {
    "LanSync choice".encode_utf16().chain(std::iter::once(0)).collect()
}

/// 让自绘选项按钮（分段选择）使用指定底色（卡片色），避免圆角外露页面底色。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_choice_bg(hwnd: HWND, color: u32) {
    unsafe { SetPropW(hwnd, check_bg_prop().as_ptr(), color as usize as _) };
}

/// 读取分段选项是否被选中。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn choice_selected(hwnd: HWND) -> bool {
    unsafe { GetPropW(hwnd, choice_prop().as_ptr()) as isize == 1 }
}

/// 设置分段选项选中状态并重绘。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_choice_selected(hwnd: HWND, value: bool) {
    unsafe {
        SetPropW(hwnd, choice_prop().as_ptr(), if value { 1 } else { 0 } as _);
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

/// 创建分段选项按钮（三选一，如主题选择）。选中态由调用方在 WM_COMMAND 中维护。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn create_choice(
    parent: HWND,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
    selected: bool,
) -> HWND {
    let hwnd = unsafe { create_button(parent, text, x, y, w, h, id, ButtonKind::Choice) };
    unsafe { set_choice_selected(hwnd, selected) };
    hwnd
}

///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn place(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    unsafe { MoveWindow(hwnd, px(x), px(y), px(w), px(h), 1) };
}

/// 放置单行输入框：原生单行 EDIT 文字贴顶，直接撑满外框时文字会明显偏上。
/// 这里把 EDIT 子窗口缩到 19 逻辑像素高并下移，使 13px 文字在 34px 外框内视觉居中；
/// 空内容时的自绘占位提示与实际输入文字落在同一基线。外框仍由父窗口绘制。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn place_input(hwnd: HWND, frame_x: i32, frame_y: i32, frame_w: i32, frame_h: i32) {
    if hwnd.is_null() {
        return;
    }
    if let Ok(mut map) = frame_map().lock() {
        map.insert(hwnd as isize, (frame_x, frame_y, frame_w, frame_h));
    }
    let edit_h = 19.min((frame_h - 4).max(12));
    let y_off = ((frame_h - edit_h) / 2 + 2).max(0);
    place(hwnd, frame_x + 2, frame_y + y_off, frame_w - 4, edit_h);
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

/// 放置多行输入框：撑满外框并给文字上下留出 8px 内边距（原生多行 EDIT 默认贴顶）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn place_multiline_input(hwnd: HWND, frame_x: i32, frame_y: i32, frame_w: i32, frame_h: i32) {
    if hwnd.is_null() {
        return;
    }
    if let Ok(mut map) = frame_map().lock() {
        map.insert(hwnd as isize, (frame_x, frame_y, frame_w, frame_h));
    }
    place(hwnd, frame_x + 2, frame_y + 2, frame_w - 4, frame_h - 4);
    unsafe {
        let mut cr: RECT = std::mem::zeroed();
        if GetClientRect(hwnd, &mut cr) != 0 {
            // EM_SETRECTNP 的排版矩形包含左右内边距，上下留 5px 与单行文字视觉高度一致。
            let pad_x = px(10);
            let pad_y = px(5);
            let rect = RECT {
                left: pad_x,
                top: pad_y,
                right: (cr.right - pad_x).max(pad_x + 1),
                bottom: (cr.bottom - pad_y).max(pad_y + 1),
            };
            let ptr = &rect as *const RECT as isize;
            SendMessageW(hwnd, 0x00B4, 0, ptr);
        }
    }
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

/// 深色模式下把标题栏切到深色；浅色模式显式关闭。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn apply_window(hwnd: HWND) {
    let enabled: i32 = if is_dark() { 1 } else { 0 };
    unsafe {
        // 20 是 Win10 2004+ / Win11 的属性号；更早的 Win10 只有 19。
        let attr = DWMWA_USE_IMMERSIVE_DARK_MODE as u32;
        let direct = DwmSetWindowAttribute(
            hwnd,
            attr,
            &enabled as *const i32 as *const core::ffi::c_void,
            4,
        );
        if direct != 0 && attr != 19 {
            DwmSetWindowAttribute(hwnd, 19, &enabled as *const i32 as *const core::ffi::c_void, 4);
        }
        let icon = app_icon();
        if icon != 0 {
            SendMessageW(hwnd, WM_SETICON, 0, icon as LPARAM);
            SendMessageW(hwnd, WM_SETICON, 1, icon as LPARAM);
        }
    }
}

/// 从内嵌 ICO 解析出窗口图标（标题栏/任务栏），只创建一次。
fn app_icon() -> isize {
    static ICON: OnceLock<isize> = OnceLock::new();
    *ICON.get_or_init(|| unsafe {
        let data = crate::assets::ICON_ICO;
        if data.len() < 6 {
            return 0;
        }
        let count = u16::from_le_bytes([data[4], data[5]]) as usize;
        let mut best: Option<(usize, usize, u32, u32)> = None; // 偏移、长度、面积、位深
        for index in 0..count {
            let at = 6 + index * 16;
            if at + 16 > data.len() {
                break;
            }
            let width = if data[at] == 0 { 256 } else { data[at] as u32 };
            let height = if data[at + 1] == 0 { 256 } else { data[at + 1] as u32 };
            let bytes = u32::from_le_bytes([
                data[at + 8],
                data[at + 9],
                data[at + 10],
                data[at + 11],
            ]) as usize;
            let offset = u32::from_le_bytes([
                data[at + 12],
                data[at + 13],
                data[at + 14],
                data[at + 15],
            ]) as usize;
            if offset + bytes > data.len() || bytes == 0 {
                continue;
            }
            let area = width * height;
            if best.map(|(_, _, a, _)| area > a).unwrap_or(true) {
                best = Some((offset, bytes, area, 0));
            }
        }
        let Some((offset, bytes, _, _)) = best else {
            return 0;
        };
        windows_sys::Win32::UI::WindowsAndMessaging::CreateIconFromResourceEx(
            data[offset..].as_ptr(),
            bytes as u32,
            1,
            0x0003_0000,
            32,
            32,
            0,
        ) as isize
    })
}

/// WM_ERASEBKGND：用主题背景色填充客户区。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn paint_background(hwnd: HWND) -> LRESULT {
    let mut rect: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut rect);
    let hdc = GetDC(hwnd);
    if !hdc.is_null() {
        FillRect(hdc, &rect, bg_brush());
        ReleaseDC(hwnd, hdc);
    }
    1
}

/// 空状态小控件：在列表为空时显示居中的图标 + 一句说明（替代纯文字标签）。
/// kind：0 共享文件夹、1 局域网设备、2 传输队列、3 共享邀请、4 冲突副本、5 回收区。
pub unsafe fn create_empty_state(parent: HWND, kind: u8, text: &str) -> HWND {
    unsafe {
        static REGISTERED: OnceLock<()> = OnceLock::new();
        let class: Vec<u16> = "LanSyncEmptyState".encode_utf16().chain(std::iter::once(0)).collect();
        let _ = REGISTERED.get_or_init(|| {
            let instance = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
            let wc = windows_sys::Win32::UI::WindowsAndMessaging::WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(empty_state_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: windows_sys::Win32::UI::WindowsAndMessaging::LoadCursorW(std::ptr::null_mut(), windows_sys::Win32::UI::WindowsAndMessaging::IDC_ARROW),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            windows_sys::Win32::UI::WindowsAndMessaging::RegisterClassW(&wc);
        });
        let instance = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
        let title = wide_null(text);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            10,
            10,
            parent,
            std::ptr::null_mut(),
            instance,
            kind as *const core::ffi::c_void,
        );
        if !hwnd.is_null() {
            SendMessageW(hwnd, WM_SETFONT, ui_fonts().body as WPARAM, 1);
        }
        hwnd
    }
}

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn empty_state_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match message {
            0x0001 => {
                // WM_CREATE：lpCreateParams 存 kind
                let create = lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
                let kind = (*create).lpCreateParams as usize;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, kind as isize);
                0
            }
            0x000F | 0x0303 => {
                // WM_PAINT / WM_PRINTCLIENT：空状态图标 + 文字居中绘制
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                let p = palette();
                let mut ps: windows_sys::Win32::Graphics::Gdi::PAINTSTRUCT = std::mem::zeroed();
                let hdc = windows_sys::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
                draw_fill(hdc, 0, 0, rc.right, rc.bottom, p.input_bg);
                let kind = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u8;
                let w = rc.right;
                let h = rc.bottom;
                let icon_cy = (h / 2 - px(34)).max(px(34));
                draw_empty_icon(hdc, w / 2, icon_cy, kind);
                let text = text_of(hwnd);
                let mut text_rc = RECT {
                    left: px(8),
                    top: icon_cy + px(40),
                    right: w - px(8),
                    bottom: h - px(4),
                };
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(hdc, p.text);
                let mut buffer: Vec<u16> = text.encode_utf16().collect();
                let old = SelectObject(hdc, ui_fonts().body);
                DrawTextW(
                    hdc,
                    buffer.as_mut_ptr(),
                    buffer.len() as i32,
                    &mut text_rc,
                    0x0001 | 0x0800, // CENTER | NOPREFIX（允许自动换行）
                );
                SelectObject(hdc, old);
                windows_sys::Win32::Graphics::Gdi::EndPaint(hwnd, &mut ps);
                0
            }
            0x0014 => 1, // WM_ERASEBKGND：自己在 WM_PAINT 画背景，避免闪烁
            _ => windows_sys::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

/// 画空状态圆形图标（与主窗口一致的风格）。
pub unsafe fn draw_empty_icon(hdc: HDC, cx: i32, cy: i32, kind: u8) {
    unsafe {
    let p = palette();
    let bg = p.primary_soft;
    let fg = p.primary;
    round_fill(hdc, cx - px(30), cy - px(30), px(60), px(60), px(60), bg);
    match kind {
        0 => {
            // 文件夹
            round_fill(hdc, cx - px(14), cy - px(10), px(12), px(6), px(2), fg);
            round_fill(hdc, cx - px(14), cy - px(6), px(28), px(19), px(3), fg);
            draw_fill(hdc, cx - px(10), cy - px(1), px(20), px(2), bg);
        }
        1 => {
            // 显示器 + 底座
            round_fill(hdc, cx - px(16), cy - px(14), px(32), px(21), px(3), fg);
            round_fill(hdc, cx - px(12), cy - px(10), px(24), px(13), px(2), bg);
            draw_fill(hdc, cx - px(3), cy + px(7), px(6), px(5), fg);
            draw_fill(hdc, cx - px(10), cy + px(12), px(20), px(3), fg);
        }
        2 => {
            // 传输：上下箭头（kind=2）
            draw_fill(hdc, cx - px(12), cy - px(10), px(3), px(16), fg);
            round_fill(hdc, cx - px(16), cy - px(13), px(11), px(6), px(2), fg);
            draw_fill(hdc, cx + px(9), cy - px(6), px(3), px(16), fg);
            round_fill(hdc, cx + px(5), cy + px(3), px(11), px(6), px(2), fg);
        }
        3 => {
            // 共享邀请：两个人形
            round_fill(hdc, cx - px(12), cy - px(12), px(10), px(10), px(5), fg);
            round_fill(hdc, cx + px(2), cy - px(12), px(10), px(10), px(5), fg);
            round_fill(hdc, cx - px(16), cy + px(0), px(18), px(12), px(6), fg);
            round_fill(hdc, cx - px(2), cy + px(0), px(18), px(12), px(6), fg);
        }
        4 => {
            // 冲突副本：两张叠放的纸
            round_fill(hdc, cx - px(12), cy - px(14), px(18), px(24), px(3), fg);
            round_fill(hdc, cx - px(6), cy - px(8), px(18), px(24), px(3), bg);
            round_fill(hdc, cx - px(4), cy - px(6), px(14), px(20), px(2), fg);
            draw_fill(hdc, cx - px(1), cy - px(1), px(8), px(2), bg);
            draw_fill(hdc, cx - px(1), cy + px(4), px(8), px(2), bg);
        }
        _ => {
            // 回收区：垃圾桶
            round_fill(hdc, cx - px(14), cy - px(15), px(28), px(5), px(2), fg);
            round_fill(hdc, cx - px(5), cy - px(19), px(10), px(5), px(2), fg);
            round_fill(hdc, cx - px(11), cy - px(8), px(22), px(24), px(3), fg);
            draw_fill(hdc, cx - px(7), cy - px(3), px(2), px(14), bg);
            draw_fill(hdc, cx - px(1), cy - px(3), px(2), px(14), bg);
            draw_fill(hdc, cx + px(5), cy - px(3), px(2), px(14), bg);
        }
    }
    }
}

/// 让静态标签使用错误色（路径校验失败等场景）。设置一个窗口属性作为标记，
/// `WM_CTLCOLORSTATIC` 里读取；标签销毁属性随之释放，无需手动清理。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_label_danger(hwnd: HWND, danger: bool) {
    if hwnd.is_null() {
        return;
    }
    let prop = label_danger_prop();
    unsafe {
        if danger {
            SetPropW(hwnd, prop.as_ptr(), 1 as _);
        } else {
            let _ = windows_sys::Win32::UI::WindowsAndMessaging::RemovePropW(hwnd, prop.as_ptr());
        }
        InvalidateRect(hwnd, std::ptr::null(), 1);
    }
}

fn label_danger_prop() -> Vec<u16> {
    "LanSync labelDanger".encode_utf16().chain(std::iter::once(0)).collect()
}

/// WM_CTLCOLORSTATIC/EDIT/BTN/LISTBOX：统一文字与背景色。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn ctl_color(message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let p = palette();
    let hdc = wparam as HDC;
    match message {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            // 只读/禁用 EDIT 的配色消息是 WM_CTLCOLORSTATIC，但外观仍应跟输入框一致。
            let control = lparam as HWND;
            if !control.is_null() && unsafe { is_edit_class(control) } {
                SetTextColor(hdc, p.text);
                SetBkColor(hdc, p.input_bg);
                return input_brush() as LRESULT;
            }
            let danger = !control.is_null()
                && !unsafe { GetPropW(control, label_danger_prop().as_ptr()) }.is_null();
            SetTextColor(hdc, if danger { p.danger } else { p.text });
            SetBkMode(hdc, TRANSPARENT as i32);
            bg_brush() as LRESULT
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            SetTextColor(hdc, p.text);
            SetBkColor(hdc, p.input_bg);
            input_brush() as LRESULT
        }
        _ => 0,
    }
}

unsafe fn is_edit_class(hwnd: HWND) -> bool {
    let mut buf = [0u16; 16];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    n > 0 && String::from_utf16_lossy(&buf[..n as usize]).eq_ignore_ascii_case("edit")
}

pub const DT_LEFT: u32 = 0x0000;
pub const DT_CENTER: u32 = 0x0001;
pub const DT_RIGHT: u32 = 0x0002;
pub const DT_VCENTER: u32 = 0x0004;
pub const DT_SINGLELINE: u32 = 0x0020;
pub const DT_END_ELLIPSIS: u32 = 0x8000;

/// 统一弹窗头部高度（逻辑像素）：白色标题带 + 分隔线。
pub const DIALOG_HEADER_H: i32 = 68;

/// 弹窗滚动状态：内容尺寸/可见客户区（物理像素）与当前滚动偏移。
#[derive(Clone, Copy)]
struct DialogScroll {
    content_w: i32,
    content_h: i32,
    view_w: i32,
    view_h: i32,
    sx: i32,
    sy: i32,
}

fn scroll_states() -> &'static Mutex<HashMap<isize, DialogScroll>> {
    static MAP: OnceLock<Mutex<HashMap<isize, DialogScroll>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn scroll_state(hwnd: HWND) -> Option<DialogScroll> {
    scroll_states()
        .lock()
        .ok()
        .and_then(|map| map.get(&(hwnd as isize)).copied())
}

/// 弹窗所在显示器的工作区尺寸（物理像素）；与 center_window 一样以父窗口为锚点。
fn dialog_work_area(hwnd: HWND) -> (i32, i32) {
    // 非 popup 的 owned 顶层窗口用 GetParent 取不到 owner（返回 NULL），
    // 窗口位于 (0,0) 时会选错显示器；用 GW_OWNER 再退回自身。
    let parent = unsafe { GetParent(hwnd) };
    let owner = unsafe { GetWindow(hwnd, 4) }; // GW_OWNER
    let anchor = if !parent.is_null() {
        parent
    } else if !owner.is_null() {
        owner
    } else {
        hwnd
    };
    let monitor = unsafe { MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST) };
    let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let mut area = RECT {
        left: 0,
        top: 0,
        right: unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800),
        bottom: unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(600),
    };
    if !monitor.is_null() && unsafe { GetMonitorInfoW(monitor, &mut mi) } != 0 {
        area = mi.rcWork;
    }
    // 测试钩子只在 debug 构建生效：release 下 w/h 不会被覆写，
    // 因此按 cfg 分别声明可变性，避免 unused_mut 告警。
    #[cfg(debug_assertions)]
    let (mut w, mut h) = (
        (area.right - area.left).max(1),
        (area.bottom - area.top).max(1),
    );
    #[cfg(not(debug_assertions))]
    let (w, h) = (
        (area.right - area.left).max(1),
        (area.bottom - area.top).max(1),
    );
    // 测试/截图钩子：模拟极小工作区（如 1366×768@150% 的物理可视区域），
    // 仅用于隐藏桌面自动化验证弹窗滚动，不影响产品默认行为（仅 debug 构建）。
    #[cfg(debug_assertions)]
    for (key, value) in [("LANSYNC_TEST_WORK_W", &mut w), ("LANSYNC_TEST_WORK_H", &mut h)] {
        if let Ok(text) = std::env::var(key) {
            if let Ok(limit) = text.trim().parse::<i32>() {
                if limit > 0 {
                    *value = (*value).min(limit);
                }
            }
        }
    }
    (w, h)
}

fn set_scroll_bar(hwnd: HWND, vertical: bool, content: i32, view: i32, pos: i32) {
    let mut info: SCROLLINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SCROLLINFO>() as u32;
    info.fMask = SIF_RANGE | SIF_PAGE | SIF_POS;
    info.nMin = 0;
    info.nMax = (content - 1).max(0);
    info.nPage = view.max(1) as u32;
    info.nPos = pos;
    unsafe {
        SetScrollInfo(
            hwnd,
            if vertical { SB_VERT } else { SB_HORZ },
            &info,
            1,
        );
    }
}

/// 弹窗内容若超出工作区，改为可滚动（自动加滚动条），否则保持原尺寸。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn fit_client_size(hwnd: HWND, client_w: i32, client_h: i32) {
    unsafe {
        let mut wr: RECT = std::mem::zeroed();
        let mut cr: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut wr) == 0 || GetClientRect(hwnd, &mut cr) == 0 {
            return;
        }
        let content_w = px(client_w);
        let content_h = px(client_h);
        let (work_w, work_h) = dialog_work_area(hwnd);
        let original_style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let mut applied_style = original_style;
        let mut extra_w = (wr.right - wr.left) - (cr.right - cr.left);
        let mut extra_h = (wr.bottom - wr.top) - (cr.bottom - cr.top);
        let mut need_v = false;
        let mut need_h = false;
        // 加滚动条会占用客户区：最多迭代 3 次让“是否需要滚动条”与边框尺寸收敛。
        for iteration in 0..3 {
            let want_v = content_h + extra_h > work_h;
            let want_h = content_w + extra_w > work_w;
            let mut new_style = original_style & !(WS_VSCROLL | WS_HSCROLL);
            if want_v {
                new_style |= WS_VSCROLL;
            }
            if want_h {
                new_style |= WS_HSCROLL;
            }
            if new_style != applied_style {
                SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize);
                applied_style = new_style;
            }
            // SWP_FRAMECHANGED 让新的非客户区（含滚动条）立即生效后再量尺寸。
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                (wr.right - wr.left).max(1),
                (wr.bottom - wr.top).max(1),
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            GetWindowRect(hwnd, &mut wr);
            GetClientRect(hwnd, &mut cr);
            let next_extra_w = (wr.right - wr.left) - (cr.right - cr.left);
            let next_extra_h = (wr.bottom - wr.top) - (cr.bottom - cr.top);
            let stable = iteration > 0
                && want_v == need_v
                && want_h == need_h
                && next_extra_w == extra_w
                && next_extra_h == extra_h;
            need_v = want_v;
            need_h = want_h;
            extra_w = next_extra_w;
            extra_h = next_extra_h;
            if stable {
                break;
            }
        }
        let outer_w = (content_w + extra_w).min(work_w);
        let outer_h = (content_h + extra_h).min(work_h);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            outer_w,
            outer_h,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        theme_control_scrollbars(hwnd);
        GetClientRect(hwnd, &mut cr);
        let view_w = cr.right;
        let view_h = cr.bottom;
        let mut map = match scroll_states().lock() {
            Ok(map) => map,
            Err(_) => return,
        };
        if need_v || need_h {
            map.insert(
                hwnd as isize,
                DialogScroll {
                    content_w,
                    content_h,
                    view_w,
                    view_h,
                    sx: 0,
                    sy: 0,
                },
            );
            drop(map);
            if need_v {
                set_scroll_bar(hwnd, true, content_h, view_h, 0);
            }
            if need_h {
                set_scroll_bar(hwnd, false, content_w, view_w, 0);
            }
        } else {
            map.remove(&(hwnd as isize));
        }
    }
}

/// 滚动弹窗的完整内容尺寸（物理像素）；未滚动时返回传入的可见客户区尺寸。
pub fn scroll_content_size(hwnd: HWND, visible_w: i32, visible_h: i32) -> (i32, i32) {
    scroll_state(hwnd)
        .map(|state| (state.content_w, state.content_h))
        .unwrap_or((visible_w, visible_h))
}

/// 开始绘制可滚动弹窗内容：按滚动偏移平移 DC 原点并裁剪到可见客户区。
/// 返回 SaveDC 句柄，EndPaint 前传给 `scroll_paint_end`。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn scroll_paint_begin(hwnd: HWND, hdc: HDC) -> isize {
    let saved = unsafe { SaveDC(hdc) } as isize;
    if let Some(state) = scroll_state(hwnd) {
        if state.sx != 0 || state.sy != 0 {
            unsafe { SetViewportOrgEx(hdc, -state.sx, -state.sy, std::ptr::null_mut()) };
        }
        unsafe {
            IntersectClipRect(
                hdc,
                state.sx,
                state.sy,
                state.sx + state.view_w,
                state.sy + state.view_h,
            );
        }
    }
    saved
}

///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn scroll_paint_end(hdc: HDC, saved: isize) {
    if saved != 0 {
        unsafe { RestoreDC(hdc, saved as i32) };
    }
}

/// 应用滚动偏移：平移所有子控件并更新滚动条位置、重绘父窗口。
unsafe fn apply_dialog_scroll(hwnd: HWND, sx: i32, sy: i32) {
    if hwnd.is_null() {
        return;
    }
    let (old_sx, old_sy, new_sx, new_sy, content_w, content_h, view_w, view_h) = {
        let mut map = match scroll_states().lock() {
            Ok(map) => map,
            Err(_) => return,
        };
        let Some(state) = map.get_mut(&(hwnd as isize)) else {
            return;
        };
        let max_x = (state.content_w - state.view_w).max(0);
        let max_y = (state.content_h - state.view_h).max(0);
        let nsx = sx.clamp(0, max_x);
        let nsy = sy.clamp(0, max_y);
        if nsx == state.sx && nsy == state.sy {
            return;
        }
        let old = (state.sx, state.sy);
        state.sx = nsx;
        state.sy = nsy;
        (
            old.0,
            old.1,
            nsx,
            nsy,
            state.content_w,
            state.content_h,
            state.view_w,
            state.view_h,
        )
    };
    let dx = old_sx - new_sx;
    let dy = old_sy - new_sy;
    unsafe {
        let mut child = GetWindow(hwnd, GW_CHILD);
        while !child.is_null() {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(child, &mut r) != 0 {
                let mut pts = [POINT { x: r.left, y: r.top }];
                MapWindowPoints(std::ptr::null_mut(), hwnd, pts.as_mut_ptr(), 1);
                SetWindowPos(
                    child,
                    std::ptr::null_mut(),
                    pts[0].x + dx,
                    pts[0].y + dy,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            child = GetWindow(child, GW_HWNDNEXT);
        }
        if content_h > view_h {
            set_scroll_bar(hwnd, true, content_h, view_h, new_sy);
        }
        if content_w > view_w {
            set_scroll_bar(hwnd, false, content_w, view_w, new_sx);
        }
        InvalidateRect(hwnd, std::ptr::null(), 1);
    }
}

unsafe fn handle_scroll_message(hwnd: HWND, vertical: bool, wparam: WPARAM) -> Option<LRESULT> {
    let state = scroll_state(hwnd)?;
    let max = if vertical {
        (state.content_h - state.view_h).max(0)
    } else {
        (state.content_w - state.view_w).max(0)
    };
    if max <= 0 {
        return Some(0);
    }
    let code = (wparam & 0xffff) as i32;
    let cur = if vertical { state.sy } else { state.sx };
    let page = if vertical { state.view_h } else { state.view_w };
    let line = px(36);
    let next = match code {
        0 => cur - line,                                          // SB_LINEUP / SB_LINELEFT
        1 => cur + line,                                          // SB_LINEDOWN / SB_LINERIGHT
        2 => cur - (page - line).max(line),                       // SB_PAGEUP / SB_PAGELEFT
        3 => cur + (page - line).max(line),                       // SB_PAGEDOWN / SB_PAGERIGHT
        4 | 5 => {
            // SB_THUMBPOSITION / SB_THUMBTRACK：优先取 32 位位置。
            let mut info: SCROLLINFO = unsafe { std::mem::zeroed() };
            info.cbSize = std::mem::size_of::<SCROLLINFO>() as u32;
            info.fMask = SIF_TRACKPOS;
            let bar = if vertical { SB_VERT } else { SB_HORZ };
            if unsafe { GetScrollInfo(hwnd, bar, &mut info) } != 0 {
                info.nTrackPos
            } else {
                ((wparam >> 16) & 0xffff) as i32
            }
        }
        6 => 0,       // SB_TOP / SB_LEFT
        7 => max,     // SB_BOTTOM / SB_RIGHT
        _ => cur,     // SB_ENDSCROLL 等
    };
    if vertical {
        unsafe { apply_dialog_scroll(hwnd, state.sx, next) };
    } else {
        unsafe { apply_dialog_scroll(hwnd, next, state.sy) };
    }
    Some(0)
}

unsafe fn handle_wheel_message(hwnd: HWND, wparam: WPARAM) -> Option<LRESULT> {
    let state = scroll_state(hwnd)?;
    let max_y = (state.content_h - state.view_h).max(0);
    let max_x = (state.content_w - state.view_w).max(0);
    if max_y <= 0 && max_x <= 0 {
        return None;
    }
    let delta = ((wparam >> 16) as u16 as i16) as i32;
    if delta == 0 {
        return Some(0);
    }
    let keys = (wparam & 0xffff) as u32;
    let horizontal = keys & 0x0004 != 0 && max_x > 0; // MK_SHIFT
    let step = px(56);
    let notches = if delta / 120 == 0 {
        delta.signum()
    } else {
        delta / 120
    };
    if horizontal {
        unsafe { apply_dialog_scroll(hwnd, state.sx - notches * step, state.sy) };
    } else if max_y > 0 {
        unsafe { apply_dialog_scroll(hwnd, state.sx, state.sy - notches * step) };
    } else {
        unsafe { apply_dialog_scroll(hwnd, state.sx - notches * step, state.sy) };
    }
    Some(0)
}

/// 键盘/Tab 切换焦点后，把获得焦点的子控件滚入可见区域。
unsafe fn scroll_focus_into_view(hwnd: HWND) {
    let Some(state) = scroll_state(hwnd) else {
        return;
    };
    let max_x = (state.content_w - state.view_w).max(0);
    let max_y = (state.content_h - state.view_h).max(0);
    if max_x <= 0 && max_y <= 0 {
        return;
    }
    let focus = unsafe { GetFocus() };
    if focus.is_null() || unsafe { IsChild(hwnd, focus) } == 0 {
        return;
    }
    let mut r: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetWindowRect(focus, &mut r) } == 0 {
        return;
    }
    let mut pts = [
        POINT { x: r.left, y: r.top },
        POINT { x: r.right, y: r.bottom },
    ];
    unsafe { MapWindowPoints(std::ptr::null_mut(), hwnd, pts.as_mut_ptr(), 2) };
    let top = pts[0].y + state.sy;
    let bottom = pts[1].y + state.sy;
    let left = pts[0].x + state.sx;
    let right = pts[1].x + state.sx;
    // 只有焦点控件已经部分移出可视区时才滚动，并且尽量少滚：先保证底部可见，
    // 再保证顶部可见；两者都在视野内就完全不移动页面（避免 Tab 时整页猛跳）。
    let fully_visible = top >= state.sy && bottom <= state.sy + state.view_h;
    let mut sy = state.sy;
    if !fully_visible {
        if bottom > sy + state.view_h && top >= sy {
            sy = bottom - state.view_h;
        } else if top < sy && bottom <= sy + state.view_h {
            sy = top;
        } else if bottom > sy + state.view_h {
            // 控件本身比视口还高：优先显示顶部。
            sy = top;
        }
    }
    sy = sy.clamp(0, max_y);
    let mut sx = state.sx;
    if right > sx + state.view_w {
        sx = right - state.view_w;
    }
    if left < sx {
        sx = left;
    }
    sx = sx.clamp(0, max_x);
    if sx != state.sx || sy != state.sy {
        unsafe { apply_dialog_scroll(hwnd, sx, sy) };
    }
}

/// 把窗口居中到父窗口（若有）或所在显示器工作区，并保证不越界。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
/// 自绘消息框类型。
#[derive(Clone, Copy, PartialEq)]
pub enum MsgBoxKind {
    Info,
    Warning,
    Confirm,
}

struct MsgBoxCtx {
    hwnd: HWND,
    title: String,
    body: String,
    kind: MsgBoxKind,
    result: bool,
}

fn msgbox_class() -> Vec<u16> {
    "LanSyncMsgBox".encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn msgbox_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == 0x0001 {
            // WM_CREATE
            let create = lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            let ptr = (*create).lpCreateParams as *mut MsgBoxCtx;
            if ptr.is_null() {
                return -1;
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            (*ptr).hwnd = hwnd;
            apply_dialog(hwnd);
            return 0;
        }
        if let Some(result) = handle_common(hwnd, message, wparam, lparam) {
            return result;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MsgBoxCtx;
        if ptr.is_null() {
            return windows_sys::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let ctx = &mut *ptr;
        match message {
            0x000F => {
                // WM_PAINT：主题色自绘（深色模式下不再白底系统框）
                let mut ps: windows_sys::Win32::Graphics::Gdi::PAINTSTRUCT = std::mem::zeroed();
                let hdc = windows_sys::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                let (w, h) = scroll_content_size(hwnd, rc.right, rc.bottom);
                let p = palette();
                let body_font = ui_fonts().body;
                paint_dialog_shell(hdc, w, h, &ctx.title, "");
                let _ = p;
                // 图标：信息=主色圆点 i，警告=红色圆点 !，确认=主色圆点 ?
                let (icon_bg, icon_fg, glyph) = match ctx.kind {
                    MsgBoxKind::Info => (p.primary_soft, p.primary, "i"),
                    MsgBoxKind::Warning => (p.soft_red, p.danger, "!"),
                    MsgBoxKind::Confirm => (p.primary_soft, p.primary, "?"),
                };
                // round_fill 与 DrawTextW 直接使用物理像素；draw_text 内部按 DPI 缩放。
                round_fill(hdc, px(24), px(78), px(30), px(30), px(30), icon_bg);
                draw_text(hdc, glyph, 24, 78, 30, 30, icon_fg, ui_fonts().bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                let mut text_rc = RECT {
                    left: px(68),
                    top: px(78),
                    right: w - px(24),
                    bottom: h - px(58),
                };
                let mut buffer: Vec<u16> = ctx.body.replace('\r', "").encode_utf16().collect();
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(hdc, p.text);
                let old = SelectObject(hdc, body_font);
                DrawTextW(hdc, buffer.as_mut_ptr(), buffer.len() as i32, &mut text_rc, 0x0010 | 0x0800); // WORDBREAK | NOPREFIX
                SelectObject(hdc, old);
                paint_focus_outline(hwnd, hdc);
                windows_sys::Win32::Graphics::Gdi::EndPaint(hwnd, &mut ps);
                0
            }
            0x0011 => 1, // WM_CTLCOLORSTATIC（静态控件不存在，保险）
            WM_COMMAND => {
                match wparam & 0xffff {
                    // 3001/IDOK(1) 视为确定；3002/IDCANCEL(2)/IDNO(7) 视为取消。
                    3001 | 1 => {
                        ctx.result = true;
                        windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
                    }
                    3002 | 2 | 7 => {
                        ctx.result = false;
                        windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                0
            }
            0x0010 => {
                // WM_CLOSE：Esc/关闭按钮都按取消处理
                windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
                0
            }
            0x0002 => {
                // WM_DESTROY
                PostQuitMessage(0);
                0
            }
            _ => windows_sys::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

/// 自绘主题消息框：返回 true=确定，false=取消/关闭。
pub unsafe fn message_box(parent: HWND, title: &str, body: &str, kind: MsgBoxKind) -> bool {
    unsafe {
        static REGISTERED: OnceLock<()> = OnceLock::new();
        let class = msgbox_class();
        let instance = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
        let _ = REGISTERED.get_or_init(|| {
            let wc = windows_sys::Win32::UI::WindowsAndMessaging::WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(msgbox_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: windows_sys::Win32::UI::WindowsAndMessaging::LoadCursorW(std::ptr::null_mut(), windows_sys::Win32::UI::WindowsAndMessaging::IDC_ARROW),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            windows_sys::Win32::UI::WindowsAndMessaging::RegisterClassW(&wc);
        });
        // 估算正文行数（按中文宽度约 30 字/行），决定窗口高度。
        let max_chars = 30usize;
        let mut lines = 0usize;
        for line in body.replace('\r', "").lines() {
            let count = line.chars().count().max(1);
            lines += (count + max_chars - 1) / max_chars;
        }
        let lines = lines.max(1) as i32;
        let client_w = 460i32;
        let client_h = (166 + lines * 20).clamp(188, 480);
        let mut ctx = Box::new(MsgBoxCtx {
            hwnd: std::ptr::null_mut(),
            title: title.to_string(),
            body: body.to_string(),
            kind,
            result: false,
        });
        let ptr = &mut *ctx as *mut MsgBoxCtx;
        let title_wide = wide_null(title);
        let style = 0x00CF_0000u32 & !0x0004_0000 & !0x0001_0000 & !0x0002_0000; // WS_OVERLAPPEDWINDOW & !THICKFRAME & !MAX & !MIN
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title_wide.as_ptr(),
            style,
            0,
            0,
            px(client_w + 16),
            px(client_h + 16),
            parent,
            std::ptr::null_mut(),
            instance,
            ptr as *const core::ffi::c_void,
        );
        if hwnd.is_null() {
            return false;
        }
        fit_client_size(hwnd, client_w, client_h);
        center_window(hwnd, parent);
        let ok_text = "确定";
        let cancel_text = "取消";
        match kind {
            MsgBoxKind::Confirm => {
                create_button(hwnd, ok_text, client_w - 24 - 88 - 8 - 88, client_h - 50, 88, 32, 3001, ButtonKind::Primary);
                let cancel = create_button(hwnd, cancel_text, client_w - 24 - 88, client_h - 50, 88, 32, 3002, ButtonKind::Secondary);
                focus_control(cancel);
            }
            _ => {
                create_button(hwnd, ok_text, client_w - 24 - 88, client_h - 50, 88, 32, 3001, ButtonKind::Primary);
            }
        }
        windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(hwnd, 5); // SW_SHOW
        let default_id = if kind == MsgBoxKind::Confirm { 3002 } else { 3001 };
        run_modal_loop(hwnd, parent, default_id);
        let result = ctx.result;
        drop(ctx);
        result
    }
}

pub unsafe fn center_window(hwnd: HWND, parent: HWND) {
    unsafe {
        let mut wr: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut wr) == 0 {
            return;
        }
        let w = wr.right - wr.left;
        let h = wr.bottom - wr.top;
        let anchor = if !parent.is_null() { parent } else { hwnd };
        let monitor = MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let mut work = RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN).max(800),
            bottom: GetSystemMetrics(SM_CYSCREEN).max(600),
        };
        if !monitor.is_null() && GetMonitorInfoW(monitor, &mut mi) != 0 {
            work = mi.rcWork;
        }
        let mut cx = work.left + ((work.right - work.left) - w) / 2;
        let mut cy = work.top + ((work.bottom - work.top) - h) / 2;
        // 模态弹窗相对父窗口居中（更贴近操作焦点），并限制在工作区内。
        if !parent.is_null() {
            let mut pr: RECT = std::mem::zeroed();
            if GetWindowRect(parent, &mut pr) != 0 && pr.right > pr.left && pr.bottom > pr.top {
                cx = pr.left + ((pr.right - pr.left) - w) / 2;
                cy = pr.top + ((pr.bottom - pr.top) - h) / 2;
            }
        }
        let max_x = (work.right - w).max(work.left);
        let max_y = (work.bottom - h).max(work.top);
        cx = cx.clamp(work.left, max_x);
        cy = cy.clamp(work.top, max_y);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            cx,
            cy,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 尝试把窗口摆到上次记住的坐标；仅当窗口有足够面积落在某个显示器工作区
/// 内才采用（换了显示器/分辨率后旧坐标可能完全在屏幕外，此时返回 false
/// 让调用方退回居中，避免窗口“消失”）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn place_window_if_visible(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) -> bool {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let mut work = RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN).max(800),
            bottom: GetSystemMetrics(SM_CYSCREEN).max(600),
        };
        if !monitor.is_null() && GetMonitorInfoW(monitor, &mut mi) != 0 {
            work = mi.rcWork;
        }
        // 标题栏至少要有 160×30 落在工作区内，用户才能拖动找回窗口。
        let overlap_w = (x + w).min(work.right) - x.max(work.left);
        let overlap_h = (y + 30).min(work.bottom) - y.max(work.top);
        if overlap_w < 160 || overlap_h < 30 {
            return false;
        }
        let cx = x.clamp(work.left, (work.right - w).max(work.left));
        let cy = y.clamp(work.top, (work.bottom - h).max(work.top));
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            cx,
            cy,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        true
    }
}

/// 绘制统一弹窗背景与头部（白色标题带 + 分隔线），返回逻辑宽高。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn paint_dialog_shell(
    hdc: HDC,
    width_px: i32,
    height_px: i32,
    title: &str,
    subtitle: &str,
) -> (i32, i32) {
    let dpi = dpi().max(1);
    let w = (width_px * 96 / dpi).max(1);
    let h = (height_px * 96 / dpi).max(1);
    let p = palette();
    unsafe {
        draw_fill(hdc, 0, 0, w, h, p.bg);
        draw_fill(hdc, 0, 0, w, DIALOG_HEADER_H, p.card);
        draw_fill(hdc, 0, DIALOG_HEADER_H - 1, w, 1, p.border);
        draw_text(
            hdc,
            title,
            24,
            12,
            w - 48,
            26,
            p.text,
            ui_fonts().title,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        if !subtitle.is_empty() {
            draw_text(
                hdc,
                subtitle,
                24,
                38,
                w - 48,
                18,
                p.muted,
                ui_fonts().small,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
    }
    (w, h)
}

/// 卡片背景（圆角边框 + 轻阴影）。
pub fn draw_card(hdc: HDC, x: i32, y: i32, w: i32, h: i32) {
    let p = palette();
    draw_round(hdc, x, y + 2, w, h, 12, p.shadow);
    draw_round(hdc, x, y, w, h, 12, p.border);
    draw_round(hdc, x + 1, y + 1, w - 2, h - 2, 11, p.card);
}

/// 输入框/列表的圆角外框（内部由不着边框的子控件填充）。
pub fn draw_input_frame(hdc: HDC, x: i32, y: i32, w: i32, h: i32) {
    let p = palette();
    draw_round(hdc, x, y, w, h, 8, p.input_border);
    draw_round(hdc, x + 1, y + 1, w - 2, h - 2, 7, p.input_bg);
}

/// 给当前获得焦点的输入框/列表框画 2px 主色焦点环。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn paint_focus_outline(parent: HWND, hdc: HDC) {
    let focus = GetFocus();
    if focus.is_null() || IsChild(parent, focus) == 0 {
        return;
    }
    let mut buf = [0u16; 16];
    let n = GetClassNameW(focus, buf.as_mut_ptr(), buf.len() as i32);
    if n <= 0 {
        return;
    }
    let cls = String::from_utf16_lossy(&buf[..n as usize]);
    if !(cls.eq_ignore_ascii_case("edit") || cls.eq_ignore_ascii_case("listbox")) {
        return;
    }
    let (x, y, w, h) = if cls.eq_ignore_ascii_case("edit") {
        if let Some((fx, fy, fw, fh)) = frame_of(focus) {
            // 单行 EDIT 子窗口已缩小居中，焦点环必须贴可见外框画。
            (fx - 2, fy - 2, fw + 4, fh + 4)
        } else {
            return;
        }
    } else {
        let mut r: RECT = std::mem::zeroed();
        if GetWindowRect(focus, &mut r) == 0 {
            return;
        }
        let mut pts = [POINT { x: r.left, y: r.top }, POINT { x: r.right, y: r.bottom }];
        MapWindowPoints(std::ptr::null_mut(), parent, pts.as_mut_ptr(), 2);
        let dpi = dpi().max(1);
        // 弹窗滚动了时子控件矩形是“视口坐标”，换算回内容坐标后再画焦点环
        // （绘制时 DC 原点还会被滚动偏移平移一次）。
        let (off_x, off_y) = scroll_state(parent)
            .map(|state| (state.sx, state.sy))
            .unwrap_or((0, 0));
        let lx = (pts[0].x + off_x) * 96 / dpi - 4;
        let ly = (pts[0].y + off_y) * 96 / dpi - 4;
        let lw = (pts[1].x - pts[0].x) * 96 / dpi + 8;
        let lh = (pts[1].y - pts[0].y) * 96 / dpi + 8;
        (lx, ly, lw, lh)
    };
    let p = palette();
    draw_round(hdc, x, y, w, h, 11, p.primary);
    draw_round(hdc, x + 2, y + 2, w - 4, h - 4, 9, p.input_bg);
}

///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn draw_divider(hdc: HDC, x: i32, y: i32, w: i32) {
    draw_fill(hdc, x, y, w, 1, palette().border);
}

/// 按控件 ID 启用/禁用子控件（自绘按钮自动显示禁用态）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn enable_control(parent: HWND, id: i32, enabled: bool) {
    unsafe {
        let hwnd = GetDlgItem(parent, id);
        if !hwnd.is_null() {
            EnableWindow(hwnd, if enabled { 1 } else { 0 });
        }
    }
}

/// 让某个子控件获得初始焦点（打开弹窗即可直接输入/键盘操作）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn focus_control(hwnd: HWND) {
    if !hwnd.is_null() {
        unsafe { SetFocus(hwnd) };
    }
}
/// 按控件 ID 聚焦并全选文本（错误定位/快捷重命名用）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn focus_control_id(parent: HWND, id: i32) {
    unsafe {
        let hwnd = GetDlgItem(parent, id);
        if !hwnd.is_null() {
            SetFocus(hwnd);
            SendMessageW(hwnd, 0x00B1, 0, -1isize); // EM_SETSEL 全选
        }
    }
}

fn cue_map() -> &'static Mutex<HashMap<isize, String>> {
    static CUES: OnceLock<Mutex<HashMap<isize, String>>> = OnceLock::new();
    CUES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 输入框可见外框（逻辑坐标）：焦点环与点击命中都按外框算，而不是按实际 EDIT 子窗口。
fn frame_map() -> &'static Mutex<HashMap<isize, (i32, i32, i32, i32)>> {
    static FRAMES: OnceLock<Mutex<HashMap<isize, (i32, i32, i32, i32)>>> = OnceLock::new();
    FRAMES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn frame_of(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    frame_map()
        .lock()
        .ok()
        .and_then(|map| map.get(&(hwnd as isize)).copied())
}

/// 单行输入框占位提示：记录文案，由输入框自身的 WM_PAINT 在内容为空时绘制。
/// 系统 EM_SETCUEBANNER 依赖 ComCtl32 v6 视觉样式（未嵌入 manifest 时不显示），
/// 所以这里自己画，浅/深色与高 DPI 表现一致。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_cue(hwnd: HWND, text: &str) {
    if hwnd.is_null() || text.is_empty() {
        return;
    }
    if let Ok(mut map) = cue_map().lock() {
        map.insert(hwnd as isize, text.to_string());
    }
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

/// 在输入框已画完背景与文字之后，若内容为空则叠加占位提示文字。
unsafe fn draw_edit_cue(hwnd: HWND) {
    let text = match cue_map().lock() {
        Ok(map) => map.get(&(hwnd as isize)).cloned(),
        Err(_) => None,
    };
    let Some(text) = text else { return };
    if GetWindowTextLengthW(hwnd) > 0 {
        return;
    }
    let mut rc: RECT = std::mem::zeroed();
    if GetClientRect(hwnd, &mut rc) == 0 {
        return;
    }
    let hdc = GetDC(hwnd);
    if hdc.is_null() {
        return;
    }
    let mut buffer: Vec<u16> = text.encode_utf16().collect();
    // 与 create_input 的 EM_SETMARGINS 左内边距保持一致（10 逻辑像素）。
    let pad = px(10);
    let mut rect = RECT {
        left: rc.left + pad,
        top: rc.top,
        right: (rc.right - pad).max(rc.left + pad + 1),
        bottom: rc.bottom,
    };
    let old = SelectObject(hdc, ui_fonts().body);
    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, palette().muted);
    DrawTextW(
        hdc,
        buffer.as_mut_ptr(),
        buffer.len() as i32,
        &mut rect,
        0x0004 | 0x0020 | 0x0800 | 0x8000, // VCENTER | SINGLELINE | NOPREFIX | END_ELLIPSIS
    );
    SelectObject(hdc, old);
    ReleaseDC(hwnd, hdc);
}

/// 输入框最大字符数（EM_SETLIMITTEXT）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn set_max_len(hwnd: HWND, len: usize) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SendMessageW(hwnd, 0x00C5, len, 0);
    }
}

fn enter_prop() -> Vec<u16> {
    "LanSyncEnterId"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// 为该输入框绑定回车触发的命令 ID（例如重命名按钮），覆盖弹窗默认按钮。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn bind_enter(hwnd: HWND, command_id: usize) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SetPropW(hwnd, enter_prop().as_ptr(), command_id as _);
    }
}

/// 深色模式下让 EDIT/LISTBOX 的滚动条使用系统深色主题。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn theme_control_scrollbars(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    if is_dark() {
        let theme_name: Vec<u16> = "DarkMode_Explorer"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            SetWindowTheme(hwnd, theme_name.as_ptr(), std::ptr::null());
        }
    } else {
        // 浅色时显式清掉深色主题，否则从深色切回浅色后滚动条仍是黑的。
        let empty: [u16; 1] = [0];
        unsafe {
            SetWindowTheme(hwnd, empty.as_ptr(), empty.as_ptr());
        }
    }
}

///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn draw_text(
    hdc: HDC,
    value: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    color: u32,
    font: HGDIOBJ,
    flags: u32,
) {
    let (x, y, w, h) = (px(x), px(y), px(w), px(h));
    let mut buffer: Vec<u16> = value.encode_utf16().collect();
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
        DrawTextW(hdc, buffer.as_mut_ptr(), buffer.len() as i32, &mut rect, flags | 0x0800); // DT_NOPREFIX：文件名里的 & 不能当快捷键前缀
        SelectObject(hdc, old);
    }
}

pub fn draw_round(hdc: HDC, x: i32, y: i32, w: i32, h: i32, radius: i32, color: u32) {
    round_fill(hdc, px(x), px(y), px(w), px(h), px(radius), color);
}

///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn draw_fill(hdc: HDC, x: i32, y: i32, w: i32, h: i32, color: u32) {
    let (x, y, w, h) = (px(x), px(y), px(w), px(h));
    let mut rect = RECT {
        left: x,
        top: y,
        right: x + w.max(0),
        bottom: y + h.max(0),
    };
    let brush = unsafe { CreateSolidBrush(color) };
    unsafe {
        FillRect(hdc, &mut rect, brush);
        DeleteObject(brush as HGDIOBJ);
    }
}

fn round_fill(hdc: HDC, x: i32, y: i32, w: i32, h: i32, radius: i32, color: u32) {
    let brush = unsafe { CreateSolidBrush(color) };
    unsafe {
        let old_brush = SelectObject(hdc, brush as HGDIOBJ);
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        RoundRect(hdc, x, y, x + w, y + h, radius, radius);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(brush as HGDIOBJ);
    }
}

/// 处理 WM_DRAWITEM：自绘列表行与圆角按钮（悬停/按下/禁用/焦点）。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn draw_item(lparam: LPARAM) {
    let dis = &*(lparam as *const DRAWITEMSTRUCT);
    if dis.CtlType == 2 { // ODT_LISTBOX
        draw_list_item(dis);
        return;
    }
    if dis.CtlType != ODT_BUTTON {
        return;
    }
    let p = palette();
    let kind = GetWindowLongPtrW(dis.hwndItem, GWLP_USERDATA) as i64;
    if kind == ButtonKind::Check as i64 {
        draw_check(dis, p);
        return;
    }
    if kind == ButtonKind::Choice as i64 {
        draw_choice(dis, p);
        return;
    }
    let pressed = dis.itemState & ODS_SELECTED != 0;
    let disabled = dis.itemState & ODS_DISABLED != 0;
    let focused = dis.itemState & ODS_FOCUS != 0;
    let hot = is_hot(dis.hwndItem);

    let (fill, border, fg) = match (kind, disabled) {
        (_, true) => (p.track, p.track, p.muted),
        (k, _) if k == ButtonKind::Primary as i64 => {
            let base = if pressed || hot { p.primary_dark } else { p.primary };
            (base, base, rgb(255, 255, 255))
        }
        (k, _) if k == ButtonKind::Danger as i64 => {
            let base = if pressed || hot { rgb(185, 28, 28) } else { p.danger };
            (base, base, rgb(255, 255, 255))
        }
        _ => {
            let base = if pressed || hot {
                p.primary_soft
            } else {
                p.input_bg
            };
            let border = if hot && !pressed { p.primary } else { p.input_border };
            (base, border, p.primary)
        }
    };

    let x = dis.rcItem.left;
    let y = dis.rcItem.top;
    let w = dis.rcItem.right - x;
    let h = dis.rcItem.bottom - y;
    if !GetPropW(dis.hwndItem, button_bg_prop().as_ptr()).is_null() {
        draw_fill(dis.hDC, x, y, w, h, p.card);
    } else {
        FillRect(dis.hDC, &dis.rcItem, bg_brush());
    }
    round_fill(dis.hDC, x, y, w, h, px(9), border);
    round_fill(dis.hDC, x + px(1), y + px(1), w - px(2), h - px(2), px(8), fill);

    if focused && !disabled {
        let ring = if kind == ButtonKind::Primary as i64 || kind == ButtonKind::Danger as i64 {
            rgb(255, 255, 255)
        } else {
            p.primary
        };
        round_fill(dis.hDC, x + px(2), y + px(2), w - px(4), h - px(4), px(7), ring);
        round_fill(dis.hDC, x + px(3), y + px(3), w - px(6), h - px(6), px(6), fill);
    }

    let mut buffer: Vec<u16> = text_of(dis.hwndItem).encode_utf16().collect();
    let mut rect = RECT {
        left: x + px(8),
        top: y,
        right: x + w - px(8),
        bottom: y + h,
    };
    SetBkMode(dis.hDC, TRANSPARENT as i32);
    SetTextColor(dis.hDC, fg);
    let old = SelectObject(dis.hDC, ui_fonts().body);
    let flags = 0x0001 | 0x0004 | 0x0020 | 0x8000 | 0x0800; // CENTER | VCENTER | SINGLELINE | END_ELLIPSIS | NOPREFIX
    DrawTextW(dis.hDC, buffer.as_mut_ptr(), buffer.len() as i32, &mut rect, flags);
    SelectObject(dis.hDC, old);
}

unsafe fn draw_choice(dis: &DRAWITEMSTRUCT, p: &Palette) {
    // 卡片底色必须跟随当前主题，不能缓存创建时的颜色。
    let on_card = !GetPropW(dis.hwndItem, check_bg_prop().as_ptr()).is_null();
    if on_card {
        draw_fill(
            dis.hDC,
            dis.rcItem.left,
            dis.rcItem.top,
            dis.rcItem.right - dis.rcItem.left,
            dis.rcItem.bottom - dis.rcItem.top,
            p.card,
        );
    } else {
        FillRect(dis.hDC, &dis.rcItem, bg_brush());
    }
    let selected = choice_selected(dis.hwndItem);
    let disabled = dis.itemState & ODS_DISABLED != 0;
    let focused = dis.itemState & ODS_FOCUS != 0;
    let hot = is_hot(dis.hwndItem);
    let (fill, border, fg) = if disabled {
        (p.track, p.track, p.muted)
    } else if selected {
        (p.primary_soft, p.primary, p.primary)
    } else if hot {
        (p.row_hover, p.primary, p.text)
    } else {
        (p.input_bg, p.input_border, p.text)
    };
    let x = dis.rcItem.left;
    let y = dis.rcItem.top;
    let w = dis.rcItem.right - x;
    let h = dis.rcItem.bottom - y;
    round_fill(dis.hDC, x, y, w, h, px(8), border);
    round_fill(dis.hDC, x + px(1), y + px(1), w - px(2), h - px(2), px(7), fill);
    if focused && !disabled {
        round_fill(dis.hDC, x + px(2), y + px(2), w - px(4), h - px(4), px(6), p.primary);
        round_fill(dis.hDC, x + px(3), y + px(3), w - px(6), h - px(6), px(5), fill);
    }
    let mut buffer: Vec<u16> = text_of(dis.hwndItem).encode_utf16().collect();
    let mut rect = RECT {
        left: x + px(6),
        top: y,
        right: x + w - px(6),
        bottom: y + h,
    };
    SetBkMode(dis.hDC, TRANSPARENT as i32);
    SetTextColor(dis.hDC, fg);
    let font = if selected { ui_fonts().bold } else { ui_fonts().body };
    let old = SelectObject(dis.hDC, font);
    let flags = 0x0001 | 0x0004 | 0x0020 | 0x8000 | 0x0800; // CENTER | VCENTER | SINGLELINE | END_ELLIPSIS | NOPREFIX
    DrawTextW(dis.hDC, buffer.as_mut_ptr(), buffer.len() as i32, &mut rect, flags);
    SelectObject(dis.hDC, old);
}

unsafe fn draw_list_item(dis: &DRAWITEMSTRUCT) {
    let p = palette();
    FillRect(dis.hDC, &dis.rcItem, input_brush());
    let len = SendMessageW(dis.hwndItem, 0x018A, dis.itemID as usize, 0); // LB_GETTEXTLEN
    if len <= 0 {
        return;
    }
    let mut buffer = vec![0u16; len as usize + 1];
    SendMessageW(dis.hwndItem, 0x0189, dis.itemID as usize, buffer.as_mut_ptr() as isize); // LB_GETTEXT
    let x = dis.rcItem.left;
    let y = dis.rcItem.top;
    let w = dis.rcItem.right - x;
    let h = dis.rcItem.bottom - y;
    let selected = dis.itemState & ODS_SELECTED != 0;
    let disabled = dis.itemState & ODS_DISABLED != 0;
    let list_focused = GetFocus() == dis.hwndItem;
    // 条目里含换行符时按两行绘制：第一行主信息（正文），第二行补充信息（小字）。
    let has_two_lines = buffer.iter().take(len as usize).any(|c| *c == 10);
    if selected {
        round_fill(
            dis.hDC,
            x + px(4),
            y + px(2),
            w - px(8),
            h - px(4),
            px(6),
            if list_focused { p.primary } else { p.primary_soft },
        );
    }
    let fg = if selected && list_focused {
        rgb(255, 255, 255)
    } else if disabled {
        p.muted
    } else {
        p.text
    };
    let sub_fg = if selected && list_focused {
        rgb(214, 225, 255)
    } else {
        p.muted
    };
    SetBkMode(dis.hDC, TRANSPARENT as i32);
    if has_two_lines && h >= px(36) {
        let split = buffer.iter().take(len as usize).position(|c| *c == 10).unwrap_or(len as usize);
        let mut line1: Vec<u16> = buffer[..split].to_vec();
        let mut line2: Vec<u16> = buffer[(split + 1).min(len as usize)..len as usize]
            .iter()
            .map(|c| if *c == 10 || *c == 13 { b' ' as u16 } else { *c })
            .collect();
        let mut rect1 = RECT {
            left: x + px(14),
            top: y + px(5),
            right: x + w - px(12),
            bottom: y + px(24),
        };
        SetTextColor(dis.hDC, fg);
        let old = SelectObject(dis.hDC, ui_fonts().body);
        DrawTextW(
            dis.hDC,
            line1.as_mut_ptr(),
            line1.len() as i32,
            &mut rect1,
            0x0020 | 0x8000 | 0x0800, // SINGLELINE | END_ELLIPSIS | NOPREFIX
        );
        let mut rect2 = RECT {
            left: x + px(14),
            top: y + px(25),
            right: x + w - px(12),
            bottom: y + h - px(3),
        };
        SelectObject(dis.hDC, ui_fonts().small);
        SetTextColor(dis.hDC, sub_fg);
        DrawTextW(
            dis.hDC,
            line2.as_mut_ptr(),
            line2.len() as i32,
            &mut rect2,
            0x0020 | 0x8000 | 0x0800,
        );
        SelectObject(dis.hDC, old);
        return;
    }
    let mut rect = RECT {
        left: x + px(14),
        top: y,
        right: x + w - px(12),
        bottom: y + h,
    };
    SetTextColor(dis.hDC, fg);
    let old = SelectObject(dis.hDC, ui_fonts().body);
    DrawTextW(
        dis.hDC,
        buffer.as_mut_ptr(),
        len as i32,
        &mut rect,
        0x0004 | 0x0020 | 0x8000 | 0x0800, // VCENTER | SINGLELINE | END_ELLIPSIS | NOPREFIX
    );
    SelectObject(dis.hDC, old);
}

unsafe fn draw_check(dis: &DRAWITEMSTRUCT, p: &Palette) {
    // 同上：只用“是否在卡片上”的标记，实际颜色每次按当前主题取。
    let on_card = !GetPropW(dis.hwndItem, check_bg_prop().as_ptr()).is_null();
    if on_card {
        draw_fill(dis.hDC, dis.rcItem.left, dis.rcItem.top, dis.rcItem.right - dis.rcItem.left, dis.rcItem.bottom - dis.rcItem.top, p.card);
    } else {
        FillRect(dis.hDC, &dis.rcItem, bg_brush());
    }
    let x = dis.rcItem.left;
    let y = dis.rcItem.top;
    let h = dis.rcItem.bottom - y;
    let size = px(16);
    let top = y + (h - size) / 2;
    let is_checked = checked(dis.hwndItem);
    let hot = is_hot(dis.hwndItem);
    let disabled = dis.itemState & ODS_DISABLED != 0;
    let focused = dis.itemState & ODS_FOCUS != 0;

    let border = if disabled {
        p.track
    } else if is_checked || hot {
        p.primary
    } else {
        p.input_border
    };
    round_fill(dis.hDC, x + px(1), top, size, size, px(5), border);
    if is_checked {
        round_fill(dis.hDC, x + px(2), top + px(1), size - px(2), size - px(2), px(4), p.primary);
        // 白色对勾
        let pen = CreatePen(PS_SOLID as i32, px(2), rgb(255, 255, 255));
        let old_pen = SelectObject(dis.hDC, pen as HGDIOBJ);
        MoveToEx(dis.hDC, x + px(5), top + px(8), std::ptr::null_mut());
        LineTo(dis.hDC, x + px(8), top + px(11));
        LineTo(dis.hDC, x + px(13), top + px(5));
        SelectObject(dis.hDC, old_pen);
        DeleteObject(pen as HGDIOBJ);
    } else {
        round_fill(dis.hDC, x + px(2), top + px(1), size - px(2), size - px(2), px(4), p.input_bg);
    }

    let mut buffer: Vec<u16> = text_of(dis.hwndItem).encode_utf16().collect();
    let mut rect = RECT {
        left: x + px(28),
        top: y,
        right: dis.rcItem.right - px(4),
        bottom: y + h,
    };
    SetBkMode(dis.hDC, TRANSPARENT as i32);
    SetTextColor(dis.hDC, if disabled { p.muted } else { p.text });
    let old = SelectObject(dis.hDC, ui_fonts().body);
    DrawTextW(
        dis.hDC,
        buffer.as_mut_ptr(),
        buffer.len() as i32,
        &mut rect,
        0x0004 | 0x0020 | 0x8000 | 0x0800, // VCENTER | SINGLELINE | END_ELLIPSIS | NOPREFIX
    );
    SelectObject(dis.hDC, old);
    if focused && !disabled {
        let pen = CreatePen(PS_SOLID as i32, px(1).max(1), p.primary);
        let old_pen = SelectObject(dis.hDC, pen as HGDIOBJ);
        let old_brush = SelectObject(dis.hDC, GetStockObject(5)); // NULL_BRUSH
        RoundRect(
            dis.hDC,
            dis.rcItem.left + px(1),
            dis.rcItem.top + px(1),
            dis.rcItem.right - px(1),
            dis.rcItem.bottom - px(1),
            px(7),
            px(7),
        );
        SelectObject(dis.hDC, old_brush);
        SelectObject(dis.hDC, old_pen);
        DeleteObject(pen as HGDIOBJ);
    }
}

/// 弹窗创建后调用：深色标题栏 + 立即重绘。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
pub unsafe fn apply_dialog(hwnd: HWND) {
    apply_window(hwnd);
    unsafe {
        // 弹窗自身的滚动条（fit_client_size 加的 WS_VSCROLL/WS_HSCROLL）也要跟随主题。
        theme_control_scrollbars(hwnd);
        InvalidateRect(hwnd, std::ptr::null(), 1);
        invalidate_children(hwnd);
    }
}

/// 主题变化后让所有子控件一起重绘（父窗口 InvalidateRect 不会重绘子窗口），
/// 并把 EDIT/LISTBOX 的滚动条切到当前主题（深色/浅色）。
unsafe fn invalidate_children(parent: HWND) {
    let mut child = GetWindow(parent, GW_CHILD);
    while !child.is_null() {
        InvalidateRect(child, std::ptr::null(), 1);
        let mut buf = [0u16; 32];
        let n = GetClassNameW(child, buf.as_mut_ptr(), buf.len() as i32);
        if n > 0 {
            let class = String::from_utf16_lossy(&buf[..n as usize]);
            if class.eq_ignore_ascii_case("edit") || class.eq_ignore_ascii_case("listbox") {
                theme_control_scrollbars(child);
            }
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
}

/// 统一处理弹窗通用消息（背景/控件配色/自绘按钮）。
/// 返回 Some 表示已处理，调用方直接作为 LRESULT 返回。
///
/// # Safety
/// 调用方必须保证传入的 Win32 句柄/参数有效（HWND/HDC 等为原生窗口或绘图句柄）；无效句柄属于未定义行为。
/// WM_GETOBJECT 处理：创建标准可访问对象（窗口名称来自窗口标题）。
/// 自绘窗口没有子控件语义，屏幕阅读器至少能读到窗口标题与角色。
pub unsafe fn handle_wm_getobject(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        // -4 = OBJID_CLIENT
        if lparam as i32 != -4 {
            return 0;
        }
        let iid = windows_sys::core::GUID {
            data1: 0x6187_36E0,
            data2: 0x3C3D,
            data3: 0x11CF,
            data4: [0x81, 0x0C, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        };
        let mut pacc: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr = windows_sys::Win32::UI::Accessibility::CreateStdAccessibleObject(
            hwnd,
            -4,
            &iid,
            &mut pacc,
        );
        if hr < 0 || pacc.is_null() {
            return 0;
        }
        let result = windows_sys::Win32::UI::Accessibility::LresultFromObject(&iid, wparam, pacc);
        // CreateStdAccessibleObject 返回带引用计数的对象；LresultFromObject 会再 AddRef，
        // 这里释放本地引用（IUnknown::Release 是 vtable 第 3 个方法）。
        let vtbl = *(pacc as *mut *mut *mut core::ffi::c_void);
        if !vtbl.is_null() {
            let release: extern "system" fn(*mut core::ffi::c_void) -> u32 =
                std::mem::transmute(*vtbl.add(2));
            release(pacc);
        }
        result
    }
}

pub unsafe fn handle_common(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    // WM_GETOBJECT：窗口级 MSAA 对象，让读屏软件至少能识别窗口名称/角色；
    // 自绘内容的完整 UIA 语义仍需后续实现（见项目已知限制）。
    if message == 0x003D {
        return Some(handle_wm_getobject(hwnd, wparam, lparam));
    }
    match message {
        WM_ERASEBKGND => Some(paint_background(hwnd)),
        WM_DRAWITEM => {
            draw_item(lparam);
            Some(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORBTN | WM_CTLCOLORLISTBOX => {
            Some(ctl_color(message, wparam, lparam))
        }
        0x0115 => handle_scroll_message(hwnd, true, wparam),   // WM_VSCROLL
        0x0114 => handle_scroll_message(hwnd, false, wparam),  // WM_HSCROLL
        0x020A => handle_wheel_message(hwnd, wparam),          // WM_MOUSEWHEEL
        0x0082 => {
            // WM_NCDESTROY：窗口销毁时清掉滚动状态，避免句柄复用串状态。
            if let Ok(mut map) = scroll_states().lock() {
                map.remove(&(hwnd as isize));
            }
            None
        }
        0x001A => {
            // WM_SETTINGCHANGE：每个窗口都刷新自己的缓存并重绘，不能依赖
            // “第一个收到消息的窗口”来代表全局变化（否则会一半新一半旧）。
            let _ = refresh_system_theme();
            apply_dialog(hwnd);
            None
        }
        0x0201 => {
            // 单行输入框的 EDIT 子窗口比外框矮，点在外框上下留白处也要聚焦输入框。
            let cx = (lparam & 0xffff) as i16 as i32;
            let cy = ((lparam >> 16) & 0xffff) as i16 as i32;
            let dpi = dpi().max(1);
            // 命中检测用内容坐标：点击的是当前视口位置，需要加上滚动偏移。
            let (sx, sy) = scroll_state(hwnd)
                .map(|state| (state.sx, state.sy))
                .unwrap_or((0, 0));
            let lx = (cx + sx) * 96 / dpi;
            let ly = (cy + sy) * 96 / dpi;
            let child = {
                let map = match frame_map().lock() {
                    Ok(map) => map,
                    Err(_) => return None,
                };
                map.iter().find_map(|(&raw, &(fx, fy, fw, fh))| {
                    let child = raw as HWND;
                    if IsChild(hwnd, child) != 0
                        && lx >= fx
                        && lx < fx + fw
                        && ly >= fy
                        && ly < fy + fh
                    {
                        Some(child)
                    } else {
                        None
                    }
                })
            };
            if let Some(child) = child {
                SetFocus(child);
                Some(0)
            } else {
                None
            }
        }
        _ => None,
    }
}

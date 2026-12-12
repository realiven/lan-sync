//! 内嵌 WebView2 单窗口。
//!
//! 双击 exe 出来就是一个独立桌面应用，没有地址栏/标签页；关窗隐藏到托盘，
//! 托盘「退出」才真正结束。WebView2 创建失败时返回 false，由调用方回退浏览器。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::WindowExtWindows;
use tao::window::{Icon, WindowBuilder};
use wry::WebViewBuilder;

use crate::assets;

static HWND: AtomicIsize = AtomicIsize::new(0);
static PROXY: OnceLock<EventLoopProxy<UserEvent>> = OnceLock::new();

#[derive(Debug, Clone, Copy)]
pub enum UserEvent {
    Show,
    Quit,
}

pub fn request_show() -> bool {
    let hwnd = HWND.load(Ordering::Relaxed);
    if hwnd == 0 {
        return false;
    }
    unsafe {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };
        let hwnd = hwnd as HWND;
        ShowWindow(hwnd, SW_SHOW);
        ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
    }
    true
}

pub fn request_quit() -> bool {
    PROXY
        .get()
        .map(|proxy| proxy.send_event(UserEvent::Quit).is_ok())
        .unwrap_or(false)
}

pub fn load_icon() -> Option<Icon> {
    let image = image::load_from_memory(assets::ICON_PNG).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    Icon::from_rgba(image.into_raw(), width, height).ok()
}

const DEFAULT_W: f64 = 1320.0;
const DEFAULT_H: f64 = 860.0;
const MIN_W: f64 = 960.0;
const MIN_H: f64 = 640.0;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct SavedWindow {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(default)]
    maximized: bool,
}

struct Geometry {
    size: LogicalSize<f64>,
    position: Option<LogicalPosition<f64>>,
    min_size: LogicalSize<f64>,
    maximized: bool,
}

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(".window.json")
}

fn load_state(data_dir: &Path) -> Option<SavedWindow> {
    let text = std::fs::read_to_string(state_path(data_dir)).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_state(data_dir: &Path, state: &SavedWindow) {
    if let Ok(text) = serde_json::to_string(state) {
        let _ = std::fs::write(state_path(data_dir), text);
    }
}

fn work_area(scale: f64) -> Option<(f64, f64, f64, f64)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
    let mut rect: RECT = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            &mut rect as *mut RECT as *mut std::ffi::c_void,
            0,
        )
    };
    if ok == 0 {
        return None;
    }
    let scale = if scale > 0.1 { scale } else { 1.0 };
    let x = rect.left as f64 / scale;
    let y = rect.top as f64 / scale;
    let w = (rect.right - rect.left) as f64 / scale;
    let h = (rect.bottom - rect.top) as f64 / scale;
    if w > 100.0 && h > 100.0 {
        Some((x, y, w, h))
    } else {
        None
    }
}

fn geometry(event_loop: &tao::event_loop::EventLoop<UserEvent>, data_dir: &Path) -> Geometry {
    let scale = event_loop
        .primary_monitor()
        .map(|monitor| monitor.scale_factor())
        .unwrap_or(1.0);
    let saved = load_state(data_dir);
    let Some((wx, wy, ww, wh)) = work_area(scale) else {
        return Geometry {
            size: LogicalSize::new(DEFAULT_W, DEFAULT_H),
            position: None,
            min_size: LogicalSize::new(MIN_W, MIN_H),
            maximized: false,
        };
    };
    let min_w = MIN_W.min(ww);
    let min_h = MIN_H.min(wh);
    let mut w = DEFAULT_W.min(ww - 48.0).max(min_w);
    let mut h = DEFAULT_H.min(wh - 72.0).max(min_h);
    let mut position = None;
    let mut maximized = ww < MIN_W + 80.0 || wh < MIN_H + 100.0;
    if let Some(saved) = saved {
        let size_ok = saved.w >= min_w - 0.5
            && saved.w <= ww + 0.5
            && saved.h >= min_h - 0.5
            && saved.h <= wh + 0.5;
        let overlap_x = (saved.x + saved.w).min(wx + ww) - saved.x.max(wx);
        let overlap_y = (saved.y + saved.h).min(wy + wh) - saved.y.max(wy);
        if size_ok && overlap_x >= 120.0 && overlap_y >= 80.0 {
            position = Some(LogicalPosition::new(
                saved.x.max(wx).min(wx + ww - saved.w),
                saved.y.max(wy).min(wy + wh - saved.h),
            ));
            w = saved.w;
            h = saved.h;
            maximized = saved.maximized;
        }
    }
    Geometry {
        size: LogicalSize::new(w, h),
        position,
        min_size: LogicalSize::new(min_w.min(w), min_h.min(h)),
        maximized,
    }
}

/// 启动窗口并进入消息循环。返回 false 表示窗口/WebView2 创建失败。
pub fn run(
    url: &str,
    data_dir: PathBuf,
    keep_in_tray: bool,
    on_exit: Arc<dyn Fn() + Send + Sync>,
) -> bool {
    // WebView2 默认把用户数据放在 exe 旁边；显式指到数据目录，避免污染安装目录。
    let webview_data = data_dir.join("webview2");
    let _ = std::fs::create_dir_all(&webview_data);
    std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", &webview_data);

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let _ = PROXY.set(proxy);

    let geo = geometry(&event_loop, &data_dir);
    let mut builder = WindowBuilder::new()
        .with_title("LanSync")
        .with_inner_size(geo.size)
        .with_min_inner_size(geo.min_size);
    if let Some(position) = geo.position {
        builder = builder.with_position(position);
    }
    if let Some(icon) = load_icon() {
        builder = builder.with_window_icon(Some(icon));
    }
    let window = match builder.build(&event_loop) {
        Ok(window) => window,
        Err(err) => {
            crate::logging::error("lansync.window", &format!("创建窗口失败：{err}"));
            return false;
        }
    };
    HWND.store(window.hwnd() as isize, Ordering::Relaxed);
    if geo.maximized {
        window.set_maximized(true);
    } else if let Some((wx, wy, ww, wh)) = work_area(
        event_loop
            .primary_monitor()
            .map(|monitor| monitor.scale_factor())
            .unwrap_or(1.0),
    ) {
        let size = window.outer_size();
        let scale = window.scale_factor();
        let outer_w = size.width as f64 / scale;
        let outer_h = size.height as f64 / scale;
        window.set_outer_position(PhysicalPosition::new(
            ((wx + (ww - outer_w) / 2.0) * scale).round() as i32,
            ((wy + (wh - outer_h) / 2.0) * scale).round() as i32,
        ));
    }

    let webview = match WebViewBuilder::new(&window)
        .with_url(url)
        .with_devtools(cfg!(debug_assertions))
        .with_clipboard(true)
        .with_hotkeys_zoom(true)
        .with_download_started_handler(|_url, path| {
            if path.as_os_str().is_empty() || path.file_name().is_none() {
                let downloads = std::env::var("USERPROFILE")
                    .map(|home| PathBuf::from(home).join("Downloads"))
                    .unwrap_or_else(|_| std::env::temp_dir());
                let _ = std::fs::create_dir_all(&downloads);
                *path = downloads.join("download.bin");
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            true
        })
        .build()
    {
        Ok(webview) => webview,
        Err(err) => {
            crate::logging::error("lansync.window", &format!("创建 WebView2 失败：{err}"));
            HWND.store(0, Ordering::Relaxed);
            return false;
        }
    };

    let scale = event_loop
        .primary_monitor()
        .map(|monitor| monitor.scale_factor())
        .unwrap_or(1.0);
    let mut last = SavedWindow {
        x: geo.position.map(|p| p.x).unwrap_or(0.0),
        y: geo.position.map(|p| p.y).unwrap_or(0.0),
        w: geo.size.width,
        h: geo.size.height,
        maximized: geo.maximized,
    };
    let mut last_save = Instant::now() - Duration::from_secs(5);
    let exited = Arc::new(AtomicBool::new(false));
    let mut _webview = webview;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                save_state(&data_dir, &last);
                if keep_in_tray {
                    unsafe {
                        use windows_sys::Win32::Foundation::HWND;
                        use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
                        ShowWindow(HWND.load(Ordering::Relaxed) as HWND, SW_HIDE);
                    }
                } else {
                    if !exited.swap(true, Ordering::SeqCst) {
                        on_exit();
                    }
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(_),
                ..
            } => {
                let maximized = window.is_maximized();
                last.maximized = maximized;
                if !maximized {
                    let size = window.inner_size();
                    if let Ok(position) = window.outer_position() {
                        last.x = position.x as f64 / scale;
                        last.y = position.y as f64 / scale;
                    }
                    last.w = size.width as f64 / scale;
                    last.h = size.height as f64 / scale;
                }
                if last_save.elapsed() > Duration::from_millis(500) {
                    last_save = Instant::now();
                    save_state(&data_dir, &last);
                }
            }
            Event::UserEvent(UserEvent::Show) => {
                let _ = request_show();
            }
            Event::UserEvent(UserEvent::Quit) => {
                save_state(&data_dir, &last);
                if !exited.swap(true, Ordering::SeqCst) {
                    on_exit();
                }
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
    HWND.store(0, Ordering::Relaxed);
    true
}
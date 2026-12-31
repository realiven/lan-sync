//! 内嵌 WebView2 窗口：把现代 Web 前端装进独立桌面窗口。
//!
//! 为什么不用系统浏览器：用户看到地址栏会当成网页，关掉标签页后服务还在托盘里跑，
//! 容易被误认为程序坏了。内嵌窗口让双击 exe 出来就是一个独立桌面应用。
//!
//! 轻量模式（照 Agent2API 做法）：关窗时真正 drop WebView2（6 个子进程随之退出，
//! 释放约 400MB），只留隐藏的宿主窗口 + 托盘 + 进程内同步后端；点托盘时经
//! EventLoopProxy 发 Show 事件，在事件循环里重建 WebView。同步后端在进程内，
//! 不受影响。关掉轻量模式则退回旧行为：关窗只隐藏、WebView 常驻。
//!
//! 兜底：WebView2 运行时缺失或窗口创建失败时返回 false，由 cli.rs 退回系统浏览器。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::WindowExtWindows;
use tao::window::{Icon, WindowBuilder};
use wry::{WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows};

/// 主窗口句柄（跨线程安全，托盘/第二实例用它唤回）。
static HWND: AtomicIsize = AtomicIsize::new(0);

/// 事件循环代理：托盘线程发 Show 事件重建 WebView（轻量模式）。
static PROXY: Mutex<Option<EventLoopProxy<WebuiEvent>>> = Mutex::new(None);

#[derive(Debug, Clone)]
enum WebuiEvent {
    Show,
    /// 测试钩子：注入 JS（仅 debug 构建，供离屏自动化真实触发前端交互）。
    #[cfg(debug_assertions)]
    EvalScript { id: String, js: String },
}

fn hwnd_ptr() -> windows_sys::Win32::Foundation::HWND {
    HWND.load(Ordering::Relaxed) as *mut std::ffi::c_void
}

/// 供托盘/第二实例调用：请求显示窗口。
/// 轻量模式下 WebView 已销毁，通过事件循环重建；非轻量模式直接 ShowWindow。
pub fn request_show() -> bool {
    if HWND.load(Ordering::Relaxed) == 0 {
        return false;
    }
    // 优先走事件循环：若 WebView 被销毁，发 Show 事件重建；否则直接显示。
    let sent = PROXY
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|p| p.send_event(WebuiEvent::Show).is_ok()))
        .unwrap_or(false);
    if sent {
        return true;
    }
    // 代理不可用时退回直接 ShowWindow（兼容非轻量模式/事件循环未就绪）。
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            AllowSetForegroundWindow, BringWindowToTop, IsIconic, SetForegroundWindow, ShowWindow,
            SW_RESTORE, SW_SHOW,
        };
        let hwnd = hwnd_ptr();
        // 第二实例唤回时本进程无前台权限，先解除前台锁；失败也不影响后续。
        AllowSetForegroundWindow(u32::MAX);
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
        if SetForegroundWindow(hwnd) == 0 {
            BringWindowToTop(hwnd);
            ShowWindow(hwnd, SW_SHOW);
        }
    }
    true
}

/// 从内嵌 PNG 生成窗口图标。
fn load_icon() -> Option<Icon> {
    let img = image::load_from_memory(crate::assets::ICON_PNG)
        .ok()?
        .to_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).ok()
}

const DEFAULT_W: f64 = 1180.0;
const DEFAULT_H: f64 = 780.0;
const MIN_W: f64 = 880.0;
const MIN_H: f64 = 600.0;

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

fn window_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(".native-window.json")
}

fn load_window_state(data_dir: &Path) -> Option<SavedWindow> {
    let text = std::fs::read_to_string(window_state_path(data_dir)).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_window_state(data_dir: &Path, s: &SavedWindow) {
    if let Ok(text) = serde_json::to_string(s) {
        let _ = std::fs::write(window_state_path(data_dir), text);
    }
}

fn work_area(scale: f64) -> Option<(f64, f64, f64, f64)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
    let mut r: RECT = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            &mut r as *mut RECT as *mut std::ffi::c_void,
            0,
        )
    };
    if ok == 0 {
        return None;
    }
    let scale = if scale > 0.1 { scale } else { 1.0 };
    let (x, y) = (r.left as f64 / scale, r.top as f64 / scale);
    let (w, h) = (
        (r.right - r.left) as f64 / scale,
        (r.bottom - r.top) as f64 / scale,
    );
    if w > 100.0 && h > 100.0 {
        Some((x, y, w, h))
    } else {
        None
    }
}

/// 主显示器工作区（物理像素）。居中统一用物理坐标，避免把主屏 scale 与
/// 窗口所在屏 scale 混用——多显示器不同 DPI 时会算错位置。
fn work_area_physical() -> Option<(i32, i32, i32, i32)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
    let mut r: RECT = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            &mut r as *mut RECT as *mut std::ffi::c_void,
            0,
        )
    };
    if ok == 0 {
        return None;
    }
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w > 100 && h > 100 {
        Some((r.left, r.top, w, h))
    } else {
        None
    }
}

/// 单轴居中并夹紧到工作区内；窗口比工作区还大时贴左上，保证左上角不越界。
fn centered_axis(origin: i32, extent: i32, size: i32) -> i32 {
    if size >= extent {
        origin
    } else {
        (origin + (extent - size) / 2)
            .max(origin)
            .min(origin + extent - size)
    }
}

/// 把窗口居中到主显示器工作区，并保证四边都不越界。
fn center_window(window: &tao::window::Window) {
    let Some((wx, wy, ww, wh)) = work_area_physical() else {
        return;
    };
    let size = window.outer_size();
    let x = centered_axis(wx, ww, size.width as i32);
    let y = centered_axis(wy, wh, size.height as i32);
    window.set_outer_position(PhysicalPosition::new(x, y));
}

fn geometry(event_loop: &tao::event_loop::EventLoopWindowTarget<WebuiEvent>, data_dir: &Path) -> Geometry {
    let scale = event_loop
        .primary_monitor()
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let saved = load_window_state(data_dir);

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
    let mut position: Option<LogicalPosition<f64>> = None;
    let mut maximized = ww < MIN_W + 80.0 || wh < MIN_H + 100.0;

    if let Some(s) = saved {
        let size_ok =
            s.w >= min_w - 0.5 && s.w <= ww + 0.5 && s.h >= min_h - 0.5 && s.h <= wh + 0.5;
        let overlap_x = (s.x + s.w).min(wx + ww) - s.x.max(wx);
        let overlap_y = (s.y + s.h).min(wy + wh) - s.y.max(wy);
        if size_ok && overlap_x >= 120.0 && overlap_y >= 80.0 {
            position = Some(LogicalPosition::new(
                s.x.max(wx).min(wx + ww - s.w),
                s.y.max(wy).min(wy + wh - s.h),
            ));
            w = s.w;
            h = s.h;
            maximized = s.maximized;
        }
    }

    Geometry {
        size: LogicalSize::new(w, h),
        position,
        min_size: LogicalSize::new(min_w.min(w), min_h.min(h)),
        maximized,
    }
}

/// 构造 WebView2 浏览器附加参数（省资源 + 可选调试端口）。
fn browser_args(url: &str) -> (String, String) {
    // url 目前仅用于占位，将来可按 URL 调整参数；先保留参数避免误用。
    let _ = url;
    #[cfg(debug_assertions)]
    let cdp_port = std::env::var("LANSYNC_TEST_CDP_PORT").ok();
    #[cfg(not(debug_assertions))]
    let cdp_port: Option<String> = None;

    let base = "--disk-cache-size=209715200 \
         --disable-background-networking \
         --disable-component-update \
         --disable-features=Translate,OptimizationHints,MediaRouter";
    let args = if let Some(port) = &cdp_port {
        format!("{base} --remote-debugging-port={port}")
    } else {
        base.to_string()
    };
    // 测试钩子（仅 debug）：LANSYNC_TEST_THEME 强制主题、LANSYNC_TEST_PAGE 直接打开指定页，
    // 供离屏自动化逐页截图（正常启动不带这些变量）。
    #[cfg(debug_assertions)]
    let mut load_url = url.to_string();
    #[cfg(debug_assertions)]
    if let Ok(theme) = std::env::var("LANSYNC_TEST_THEME") {
        if theme == "dark" || theme == "light" {
            load_url.push_str(&format!("&theme={theme}"));
        }
    }
    #[cfg(debug_assertions)]
    if let Ok(p) = std::env::var("LANSYNC_TEST_PAGE") {
        if ["home","folders","devices","trash","conflicts","settings","update"].contains(&p.as_str()) {
            load_url.push_str(&format!("&page={p}"));
        }
    }
    #[cfg(not(debug_assertions))]
    let load_url = url.to_string();
    (args, load_url)
}

/// 启动 WebView2 窗口并进入消息循环。
///
/// lightweight 开启时：关窗 drop WebView2（释放内存），托盘唤回时重建。
/// 返回 false 仅表示窗口/WebView2 创建失败（调用方应回退浏览器）。
pub fn run(
    url: &str,
    data_dir: &Path,
    keep_in_tray: bool,
    lightweight: bool,
    should_quit: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
) -> bool {
    let data_dir = data_dir.to_path_buf();
    let (args, load_url) = browser_args(url);
    let load_url = std::sync::Arc::new(load_url);
    let args = std::sync::Arc::new(args);

    let event_loop = EventLoopBuilder::<WebuiEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // 测试钩子（仅 debug）：后台轮询命令文件，把 JS 注入事件发到事件循环，
    // 执行结果写回文件。供离屏自动化真实点击/填表/读 DOM（替代无头浏览器）。
    #[cfg(debug_assertions)]
    {
        if let Ok(test_dir) = std::env::var("LANSYNC_TEST_DIR") {
            let test_dir = std::path::PathBuf::from(test_dir);
            let p = proxy.clone();
            std::thread::spawn(move || {
                let mut last_id = String::new();
                loop {
                    std::thread::sleep(Duration::from_millis(120));
                    let Ok(text) = std::fs::read_to_string(test_dir.join("cmd.json")) else { continue };
                    let Ok(cmd) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                    let id = cmd.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let js = cmd.get("js").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if id.is_empty() || js.is_empty() || id == last_id { continue; }
                    last_id = id.clone();
                    if p.send_event(WebuiEvent::EvalScript { id, js }).is_err() { break; }
                }
            });
        }
    }
    let geo = geometry(&event_loop, &data_dir);

    let mut builder = WindowBuilder::new()
        .with_title("LanSync")
        .with_inner_size(geo.size)
        .with_min_inner_size(geo.min_size);
    if let Some(pos) = geo.position {
        builder = builder.with_position(pos);
    }
    if let Some(icon) = load_icon() {
        builder = builder.with_window_icon(Some(icon));
    }
    let window = match builder.build(&event_loop) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("创建窗口失败：{e}");
            if let Ok(mut g) = PROXY.lock() { *g = None; }
            return false;
        }
    };
    let hwnd_isize = window.hwnd() as isize;
    HWND.store(hwnd_isize, Ordering::Relaxed);
    crate::window::register_hwnd(hwnd_isize);
    // PROXY 在 HWND 就绪后再发布：此前托盘调用 request_show 会因 HWND=0 返回 false
    // 并回退浏览器，不会出现"事件发进未就绪事件循环"的竞态。
    if let Ok(mut g) = PROXY.lock() {
        *g = Some(proxy.clone());
    }

    if geo.maximized {
        window.set_maximized(true);
    } else {
        // 新打开默认居中于显示器工作区（物理坐标，四边不越界）。
        center_window(&window);
    }

    // 首次建 WebView：失败则回退浏览器。
    let webview_dir = data_dir.join("webview");
    let _ = std::fs::create_dir_all(&webview_dir);
    let mut web_context = WebContext::new(Some(webview_dir.clone()));
    let first_webview = WebViewBuilder::new(&window)
        .with_web_context(&mut web_context)
        .with_url(load_url.as_str())
        .with_devtools(cfg!(debug_assertions))
        .with_clipboard(true)
        .with_hotkeys_zoom(true)
        .with_additional_browser_args(args.as_str())
        .build();
    let mut webview: Option<WebView> = match first_webview {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!("创建 WebView2 失败：{e}");
            HWND.store(0, Ordering::Relaxed);
            crate::window::unregister_hwnd(hwnd_isize);
            if let Ok(mut g) = PROXY.lock() { *g = None; }
            return false;
        }
    };
    let mut web_context: Option<WebContext> = Some(web_context);

    let scale = event_loop
        .primary_monitor()
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let mut last = SavedWindow {
        x: geo.position.map(|p| p.x).unwrap_or(0.0),
        y: geo.position.map(|p| p.y).unwrap_or(0.0),
        w: geo.size.width,
        h: geo.size.height,
        maximized: geo.maximized,
    };
    // 开机 5 秒内启动时 Instant 减法会下溢 panic，用 checked_sub 兜底。
    let mut last_save = Instant::now().checked_sub(Duration::from_secs(5)).unwrap_or_else(Instant::now);
    let data_dir = std::sync::Arc::new(data_dir);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            #[cfg(debug_assertions)]
            Event::UserEvent(WebuiEvent::EvalScript { id, js }) => {
                // 测试钩子（仅 debug）：执行注入的 JS，把结果写回文件供 Python 读取。
                if let Some(wv) = webview.as_ref() {
                    let test_dir = std::env::var("LANSYNC_TEST_DIR").ok().map(std::path::PathBuf::from);
                    if let Some(dir) = test_dir {
                        let result_path = dir.join(format!("result_{id}.json"));
                        let r = wv.evaluate_script_with_callback(&js, move |value| {
                            let _ = std::fs::write(
                                &result_path,
                                format!("{{\"ok\":true,\"value\":{value}}}"),
                            );
                        });
                        if let Err(e) = r {
                            let _ = std::fs::write(
                                dir.join(format!("result_{id}.json")),
                                format!("{{\"ok\":false,\"error\":{}}}", serde_json::to_string(&e.to_string()).unwrap_or_default()),
                            );
                        }
                    }
                }
            }
            Event::UserEvent(WebuiEvent::Show) => {
                // 轻量模式：WebView 已销毁，重建并重新显示。
                // 只在最小化时 SW_RESTORE：无条件 SW_RESTORE 会把已最大化的窗口还原成普通窗口，
                // 接着 is_maximized() 变 false 又把窗口强行挪回主屏居中。
                let was_visible = window.is_visible();
                let was_iconic = unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::IsIconic(hwnd_ptr()) != 0
                };
                unsafe {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        ShowWindow, SW_RESTORE, SW_SHOW,
                    };
                    if was_iconic {
                        ShowWindow(hwnd_ptr(), SW_RESTORE);
                    } else if !was_visible {
                        ShowWindow(hwnd_ptr(), SW_SHOW);
                    }
                }
                // 从托盘唤回原本隐藏的窗口时居中到工作区；最大化保持最大化，最小化还原回原位置。
                if !was_visible && !was_iconic && !window.is_maximized() {
                    center_window(&window);
                }
                if webview.is_none() {
                    let mut ctx = WebContext::new(Some(data_dir.join("webview")));
                    match WebViewBuilder::new(&window)
                        .with_web_context(&mut ctx)
                        .with_url(load_url.as_str())
                        .with_devtools(cfg!(debug_assertions))
                        .with_clipboard(true)
                        .with_hotkeys_zoom(true)
                        .with_additional_browser_args(args.as_str())
                        .build()
                    {
                        Ok(w) => {
                            webview = Some(w);
                            web_context = Some(ctx);
                        }
                        Err(e) => {
                            crate::logging::warn("lansync.ui", &format!("重建 WebView2 失败：{e}；回退系统浏览器"));
                            // 兜底：重建失败时打开系统浏览器，至少用户还能用界面。
                            if !load_url.is_empty() {
                                crate::cli::open_url(&load_url);
                            }
                        }
                    }
                }
                // 走事件代理唤回时也把窗口切到前台（此前 request_show 发事件成功即 return，
                // 跳过了后备分支里的 SetForegroundWindow，被其他窗口挡住时唤不到最前）。
                unsafe {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        AllowSetForegroundWindow, BringWindowToTop, SetForegroundWindow,
                        ShowWindow, SW_SHOW,
                    };
                    AllowSetForegroundWindow(u32::MAX);
                    if SetForegroundWindow(hwnd_ptr()) == 0 {
                        BringWindowToTop(hwnd_ptr());
                        ShowWindow(hwnd_ptr(), SW_SHOW);
                    }
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                save_window_state(&data_dir, &last);
                // 真正的退出请求（托盘退出/自动更新/API quit）必须让事件循环退出，
                // 否则 webui::run 不返回、cli.rs 的 stop/锁释放执行不到、更新脚本超时回滚。
                if should_quit() || !keep_in_tray {
                    if let Ok(mut g) = PROXY.lock() {
                        *g = None;
                    }
                    HWND.store(0, Ordering::Relaxed);
                    crate::window::unregister_hwnd(hwnd_isize);
                    *control_flow = ControlFlow::Exit;
                } else {
                    // 仅用户点关闭按钮：隐藏驻留托盘。
                    unsafe {
                        use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
                        ShowWindow(hwnd_ptr(), SW_HIDE);
                    }
                    // 轻量模式：drop WebView + WebContext，6 个 WebView2 子进程退出。
                    if lightweight {
                        webview.take();
                        web_context.take();
                        crate::logging::info("lansync.ui", "轻量模式：已销毁 WebView2，释放常驻内存");
                    }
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
                    if let Ok(pos) = window.outer_position() {
                        last.x = pos.x as f64 / scale;
                        last.y = pos.y as f64 / scale;
                    }
                    last.w = size.width as f64 / scale;
                    last.h = size.height as f64 / scale;
                }
                if last_save.elapsed() >= Duration::from_millis(700) {
                    save_window_state(&data_dir, &last);
                    last_save = Instant::now();
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Moved(pos),
                ..
            } if !window.is_maximized() => {
                last.x = pos.x as f64 / scale;
                last.y = pos.y as f64 / scale;
                if last_save.elapsed() >= Duration::from_millis(700) {
                    save_window_state(&data_dir, &last);
                    last_save = Instant::now();
                }
            }
            _ => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::centered_axis;

    fn assert_inside(origin: i32, extent: i32, size: i32) {
        let pos = centered_axis(origin, extent, size);
        if size >= extent {
            assert_eq!(pos, origin, "窗口不小于工作区时贴左上");
            return;
        }
        assert!(pos >= origin, "左上角不能越过工作区起点");
        assert!(pos + size <= origin + extent, "右下角不能越过工作区终点");
    }

    #[test]
    fn centered_axis_basic() {
        assert_eq!(centered_axis(0, 1000, 800), 100);
        assert_eq!(centered_axis(0, 1001, 800), 100);
        assert_eq!(centered_axis(100, 1000, 800), 200);
    }

    #[test]
    fn centered_axis_clamps_and_handles_bigger_window() {
        assert_eq!(centered_axis(0, 1000, 1000), 0);
        assert_eq!(centered_axis(0, 1000, 1200), 0);
        assert_eq!(centered_axis(0, 1000, 999), 0);
    }

    #[test]
    fn centered_axis_negative_origin_secondary_monitor() {
        // 副屏在左侧时工作区原点为负，居中后仍落在该屏内。
        assert_eq!(centered_axis(-1920, 1920, 800), -1360);
    }

    #[test]
    fn centered_axis_always_inside_work_area() {
        for origin in [-1920, -100, 0, 100, 2560] {
            for extent in [600, 1024, 1920, 3840] {
                for size in [320, 800, 1000, 4000] {
                    assert_inside(origin, extent, size);
                }
            }
        }
    }
}

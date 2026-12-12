//! 命令行入口：run / selftest / demo / run-headless / 系统集成命令。
//!
//! 默认 `run`：起同步服务 + Web 控制台 + 内嵌单窗口 + 托盘；
//! `--no-browser`（兼容旧名）与 `--no-window` 不打开任何 UI 客户端。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};

use crate::config::Config;
use crate::logging;
use crate::orchestrator::Orchestrator;
use crate::util::{resolve_data_dir, InstanceLock};
use crate::web::WebUI;

pub struct RunFlags {
    pub data_dir: Option<String>,
    pub no_ui: bool,
    pub no_tray: bool,
    pub no_discovery: bool,
    pub no_browser: bool,
    pub no_window: bool,
    pub background: bool,
    pub wait_lock: bool,
}

impl RunFlags {
    fn parse(args: &[String]) -> Self {
        let mut flags = Self {
            data_dir: None,
            no_ui: false,
            no_tray: false,
            no_discovery: false,
            no_browser: false,
            no_window: false,
            background: false,
            wait_lock: false,
        };
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--data-dir" => {
                    flags.data_dir = args.get(i + 1).cloned();
                    i += 2;
                    continue;
                }
                "--no-ui" => flags.no_ui = true,
                "--no-tray" => flags.no_tray = true,
                "--no-discovery" => flags.no_discovery = true,
                "--no-browser" | "--no-window" => {
                    flags.no_browser = true;
                    flags.no_window = true;
                }
                "--background" => flags.background = true,
                "--wait-lock" => flags.wait_lock = true,
                _ => {}
            }
            i += 1;
        }
        flags
    }
}

pub fn run(args: &[String]) -> Result<i32> {
    let flags = RunFlags::parse(args);
    let data_dir = resolve_data_dir(flags.data_dir.as_deref());
    let cfg = Config::load(&data_dir)?;
    logging::init(&cfg.log_dir(), true);
    logging::info("lansync", &format!("LanSync {} 启动", crate::VERSION));

    let mut lock = InstanceLock::new(data_dir.join("lansync.lock"));
    if !lock.acquire(if flags.wait_lock { 8.0 } else { 0.0 }) {
        logging::info("lansync", "已有实例在运行，唤回它的界面");
        if !focus_existing(&cfg) {
            logging::warn("lansync", "已有实例但界面无响应");
        }
        return Ok(0);
    }

    let enable_ui = !flags.no_ui;
    let host = Orchestrator::new(
        cfg.clone(),
        if flags.background { "background" } else { "console" },
        enable_ui,
        if flags.no_discovery { Some(false) } else { None },
        5.0,
    )?;
    host.start()?;
    crate::shortcut::ensure_first_run(&data_dir);

    let web: Option<Arc<WebUI>> = if enable_ui {
        match WebUI::start(Arc::clone(&host)) {
            Ok(web) => {
                logging::info(
                    "lansync.web",
                    &format!("界面已启动 http://{}:{}", host.ui_bind(), web.port()),
                );
                Some(web)
            }
            Err(err) => {
                logging::error("lansync.web", &format!("界面启动失败：{err}"));
                None
            }
        }
    } else {
        None
    };

    let ui_host = host.ui_bind();
    let ui_host = if ui_host.is_empty() || ui_host == "0.0.0.0" || ui_host == "::" {
        "127.0.0.1".to_string()
    } else {
        ui_host
    };
    let url = web
        .as_ref()
        .map(|web| format!("http://{ui_host}:{}/?t={}", web.port(), host.ui_token()))
        .unwrap_or_default();

    let tray = if !flags.no_tray {
        crate::tray::start(Arc::clone(&host), url.clone(), data_dir.clone())
    } else {
        None
    };
    let keep_in_tray = tray.is_some();
    let tray = Arc::new(Mutex::new(tray));

    let want_window = enable_ui
        && !flags.no_browser
        && !flags.no_window
        && !flags.background
        && !url.is_empty();
    if want_window {
        // HTTP /api/quit 只置退出标志；窗口事件循环需要一条 UserEvent 才会退出。
        let watcher_host = Arc::clone(&host);
        std::thread::Builder::new()
            .name("lansync-quit-watch".into())
            .spawn(move || {
                while !watcher_host.should_quit() {
                    std::thread::sleep(Duration::from_millis(200));
                }
                for _ in 0..100 {
                    if crate::window::request_quit() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .ok();
        let cleanup_host = Arc::clone(&host);
        let cleanup_web = web.clone();
        let cleanup_tray = Arc::clone(&tray);
        let cleanup = Arc::new(move || {
            if let Some(web) = &cleanup_web {
                web.stop();
            }
            if let Some(mut handle) = cleanup_tray.lock().unwrap().take() {
                handle.stop();
            }
            cleanup_host.stop();
        });
        let opened = crate::window::run(&url, data_dir.clone(), keep_in_tray, cleanup);
        if !opened {
            logging::warn("lansync.window", "WebView2 不可用，回退到系统浏览器");
            open_url(&url);
            wait_headless(&host);
        }
    } else {
        if !url.is_empty() && !flags.no_browser && !flags.background {
            open_url(&url);
        }
        wait_headless(&host);
    }

    if let Some(web) = &web {
        web.stop();
    }
    if let Some(mut handle) = tray.lock().unwrap().take() {
        handle.stop();
    }
    host.stop();
    lock.release();
    Ok(0)
}

fn wait_headless(host: &Arc<Orchestrator>) {
    while !host.should_quit() {
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 第二个实例：优先让已有窗口回前台；旧版（无该接口）则打开其浏览器界面。
fn focus_existing(cfg: &Config) -> bool {
    let token = &cfg.ui_token;
    let sync_port = cfg.sync_port;
    for offset in 0..12 {
        let port = cfg.ui_port + offset;
        if port > 65535 || port == sync_port {
            continue;
        }
        let base = format!("http://127.0.0.1:{port}");
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_millis(900))
            .build();
        let show_url = format!("{base}/api/window/show?t={token}");
        match agent.post(&show_url).call() {
            Ok(response) if response.status() == 200 => return true,
            Ok(_) => {}
            Err(ureq::Error::Status(404, _)) => {
                // 旧 Python 版没有 /api/window/show，但界面可用。
                open_url(&format!("{base}/?t={token}"));
                return true;
            }
            Err(_) => {}
        }
        if let Ok(response) = agent.get(&format!("{base}/?t={token}")).call() {
            if response.status() == 200 {
                open_url(&format!("{base}/?t={token}"));
                return true;
            }
        }
    }
    false
}

pub fn open_url(url: &str) {
    if url.is_empty() {
        return;
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

pub fn run_selftest(workdir: &str) -> Result<i32> {
    crate::selftest::run(Path::new(workdir))
}

pub fn run_headless(data_dir: &str, duration: f64) -> Result<()> {
    let cfg = Config::load(Path::new(data_dir))?;
    logging::init(&cfg.log_dir(), false);
    let host = Orchestrator::new(cfg, "testbed", false, Some(false), 0.5)?;
    host.start()?;
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(duration.max(1.0));
    while std::time::Instant::now() < deadline && !host.should_quit() {
        std::thread::sleep(Duration::from_millis(200));
    }
    host.stop();
    Ok(())
}

pub fn resolve_workdir(arg: Option<&String>, default: &str) -> PathBuf {
    arg.map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

pub fn ensure_nonempty(value: Option<&String>, what: &str) -> Result<String> {
    value
        .filter(|v| !v.is_empty())
        .cloned()
        .ok_or_else(|| anyhow!("缺少 {what}"))
}

// ------------------------------------------------------------------ 系统集成命令
fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn data_dir_arg(args: &[String]) -> Option<String> {
    args.iter()
        .position(|arg| arg == "--data-dir")
        .and_then(|pos| args.get(pos + 1))
        .cloned()
}

fn release_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name != "lan-sync.exe" && name != "lansync.exe" {
        return Err(anyhow!(
            "当前不是正式发布程序（{}），拒绝注册系统级入口",
            exe.display()
        ));
    }
    let text = exe.to_string_lossy().to_ascii_lowercase();
    if text.contains(".runtime")
        || text.contains("\\target\\")
        || text.contains("/target/")
        || text.contains("\\dist\\")
        || text.contains("/dist/")
    {
        return Err(anyhow!("测试/构建目录中的程序不能注册服务或自启"));
    }
    Ok(exe)
}

pub fn install(args: &[String]) -> Result<i32> {
    let user_scope = has_flag(args, "--user");
    let data_dir = match data_dir_arg(args) {
        Some(value) => crate::util::resolve_path(Path::new(&value)),
        None if user_scope => resolve_data_dir(None),
        None => crate::util::programdata_dir(),
    };
    std::fs::create_dir_all(&data_dir)?;
    let exe = release_exe()?;
    if user_scope {
        crate::service_windows::set_user_autostart(&exe, &data_dir)?;
        println!("已设置登录自启：LanSync");
    } else {
        crate::service_windows::install(&data_dir)?;
        println!("已注册 Windows 服务：LanSync（开机自启）");
    }
    match crate::shortcut::create() {
        Ok(path) => println!("桌面快捷方式：{}", path.display()),
        Err(err) => println!("未创建桌面快捷方式：{err}"),
    }
    println!("数据目录：{}", data_dir.display());
    Ok(0)
}

pub fn uninstall(args: &[String]) -> Result<i32> {
    let user_scope = has_flag(args, "--user");
    crate::service_windows::remove_user_autostart();
    if !user_scope {
        crate::service_windows::uninstall()?;
        println!("已删除 Windows 服务：LanSync");
    } else {
        println!("已移除登录自启：LanSync");
    }
    if crate::shortcut::remove() {
        println!("已删除桌面快捷方式");
    }
    println!("数据目录保留不动（如需彻底清理请手动删除）");
    Ok(0)
}

pub fn start_service_command() -> Result<i32> {
    println!("服务状态：{}", crate::service_windows::start_service()?);
    Ok(0)
}

pub fn stop_service_command() -> Result<i32> {
    println!("服务状态：{}", crate::service_windows::stop_service()?);
    Ok(0)
}

pub fn service_status_command() -> Result<i32> {
    println!("{}", crate::service_windows::status());
    Ok(0)
}

pub fn run_as_service(args: &[String]) -> Result<i32> {
    let data_dir = match data_dir_arg(args) {
        Some(value) => crate::util::resolve_path(Path::new(&value)),
        None => crate::util::programdata_dir(),
    };
    std::fs::create_dir_all(&data_dir)?;
    crate::service_windows::run_service(&data_dir)?;
    Ok(0)
}

pub fn shortcut_command(args: &[String]) -> Result<i32> {
    if has_flag(args, "--remove") {
        if crate::shortcut::remove() {
            println!("已删除桌面快捷方式");
        } else {
            println!("桌面没有 LanSync 快捷方式");
        }
        return Ok(0);
    }
    let path = crate::shortcut::create()?;
    println!("{}", path.display());
    Ok(0)
}
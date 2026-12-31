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
                    // 缺值或后面紧跟另一个 --参数 时不能把 "--wait-lock" 之类当数据目录，
                    // 否则更新重启追加的参数会把用户数据切到错误目录。
                    if let Some(value) = args.get(i + 1) {
                        if !value.starts_with("--") && !value.trim().is_empty() {
                            flags.data_dir = Some(value.clone());
                            i += 2;
                            continue;
                        }
                    }
                    i += 1;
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
    std::fs::create_dir_all(&data_dir)
        .map_err(|err| anyhow!("无法创建数据目录 {}：{err}", data_dir.display()))?;
    // 先抢单实例锁：迁移、配置加载保存、日志初始化都必须在锁内，
    // 否则第二个实例或并发首次启动会改写正在使用中的配置/日志/台账。
    let mut lock = InstanceLock::new(data_dir.join("lansync.lock"));
    if !lock.acquire(if flags.wait_lock { 8.0 } else { 0.0 }) {
        if let Some(reason) = lock.last_error() {
            // 打不开/建不了锁文件是真实错误（权限、路径无效等），不能伪装成“已在运行”。
            return Err(anyhow!("无法访问实例锁文件：{reason}"));
        }
        // 首实例已持锁但配置尚未落盘时 load 可能失败；此时确实"已在运行"，
        // 不要报成错误，直接返回（唤回失败只提示，不影响退出码）。
        match Config::load_read_only(&data_dir) {
            Ok(cfg) => {
                if !focus_existing(&cfg) {
                    eprintln!("LanSync 已在运行，但未能唤回它的界面");
                }
            }
            Err(err) => {
                eprintln!("LanSync 已在运行（配置暂不可读：{err}）");
            }
        }
        return Ok(0);
    }
    // 1.0.0 是全新同步协议（signed-v2）与原生界面：不再自动导入旧版
    // %LOCALAPPDATA%/ProgramData 数据，避免把旧文件夹、旧设备、旧台账带进新版本。
    // 旧数据由用户自行清理；本版本所有运行数据只写程序目录下的 data/。
    let cfg = Config::load(&data_dir).map_err(|err| {
        eprintln!("启动失败：{err:#}");
        crate::logging::bootstrap(
            &data_dir.join("logs"),
            &format!("启动加载配置失败：{err:#}"),
        );
        err
    })?;
    logging::init(&cfg.log_dir(), true);
    // 主题由 WebView2 前端读 config.theme 应用；native_theme 的 GDI 调色板对 WebView2 无作用，不再调用。
    logging::info("lansync", &format!("LanSync {} 启动", crate::VERSION));
    logging::info("lansync", &format!("数据目录：{}（日志：{}）", cfg.data_dir.display(), cfg.log_dir().join("lansync.log").display()));

    let enable_ui = !flags.no_ui;
    // 上次更新终态读取后写入 host.update_job，由 WebView2 界面展示（不在启动前弹窗阻塞）。
    let last_update = report_last_update_result(&cfg);
    let host = Orchestrator::new(
        cfg.clone(),
        if flags.background { "background" } else { "console" },
        enable_ui,
        if flags.no_discovery { Some(false) } else { None },
        5.0,
    )
    .map_err(|err| {
        logging::bootstrap(
            &cfg.log_dir(),
            &format!("初始化同步核心失败：{err:#}"),
        );
        err
    })?;
    if let Some((ok, phase, detail)) = &last_update {
        host.restore_last_update_result(phase, detail, *ok);
    }
    host.start().map_err(|err| {
        logging::bootstrap(&cfg.log_dir(), &format!("启动同步服务失败：{err:#}"));
        err
    })?;

    // 内存守护：空闲且工作集偏高时把页换出，长期运行不虚涨（照 ITM 做法）。
    crate::memguard::start(Arc::clone(&host));

    // 用户交互启动时自检桌面快捷方式（每个数据目录只做一次）：
    // 覆盖升级换了程序目录时，把指向旧 exe 的图标重指到当前程序；
    // 之后用户手动删除图标，不再自动补建。
    if enable_ui && !flags.background {
        match crate::shortcut::ensure_on_start(&cfg.data_dir) {
            Ok(Some(path)) => logging::info(
                "lansync",
                &format!("已创建/修复桌面快捷方式：{}", path.display()),
            ),
            Ok(None) => {}
            Err(_) => {
                // 测试副本、无桌面会话或权限不足时静默跳过，不影响启动。
            }
        }
    }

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
    // 测试钩子（仅 debug）：隐藏桌面无 explorer、托盘创建会失败，强制 keep_in_tray
    // 让关窗走轻量模式分支，供离屏验证「关窗销毁 WebView2 / 唤回重建」。
    #[cfg(debug_assertions)]
    let keep_in_tray = keep_in_tray || std::env::var("LANSYNC_TEST_KEEP_TRAY").ok().as_deref() == Some("1");
    let tray = Arc::new(Mutex::new(tray));

    let want_window = enable_ui
        && !flags.no_browser
        && !flags.no_window
        && !flags.background
        && !url.is_empty(); // WebUI 启动失败时 URL 为空，不建空白 WebView 窗口
    if want_window {
        // 轻量模式（照 Agent2API）：默认开启，关窗销毁 WebView2 释放常驻内存；
        // 配置 lightweight_mode=false 可退回「关窗仅隐藏」的旧行为。
        let lightweight = cfg
            .extra
            .get("lightweight_mode")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let quit_host = Arc::clone(&host);
        let opened = crate::webui::run(
            &url,
            &data_dir,
            keep_in_tray,
            lightweight,
            Arc::new(move || quit_host.should_quit()),
        );
        if !opened {
            logging::warn("lansync.ui", "WebView2 窗口创建失败，回退浏览器/无界面");
            if !url.is_empty() {
                open_url(&url);
            }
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

/// 替换脚本在旧进程退出后才写入最终结果；重启后的实例读取后写入 `Orchestrator::restore_last_update_result`
/// 交付给前端展示。只处理 done=true 且未消费的结果（脚本运行中间态不能被误报为失败），
/// 消费标记只落一次，同时把 (ok, phase, detail) 返回给调用方。
pub(crate) fn report_last_update_result(cfg: &Config) -> Option<(bool, String, String)> {
    let path = crate::appupdate::status_path(&cfg.data_dir);
    let mut status = crate::appupdate::read_status(&cfg.data_dir)?;
    if status.get("done").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    if status.get("consumed").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }
    let ok = status.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let phase = status.get("phase").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let detail = status.get("detail").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if ok {
        logging::info(
            "lansync.update",
            &format!("上次自动更新完成：{phase} - {detail}"),
        );
    } else {
        logging::warn(
            "lansync.update",
            &format!("上次自动更新未完成：{phase} - {detail}"),
        );
    }
    if let Some(obj) = status.as_object_mut() {
        obj.insert("consumed".into(), serde_json::Value::Bool(true));
        if let Ok(text) = serde_json::to_string(&status) {
            let _ = std::fs::write(&path, text);
        }
    }
    Some((ok, phase, detail))
}

/// 第二个实例：优先让已有窗口回前台；既有实例（无该接口）则打开其浏览器界面。
/// 先调用无令牌的 /api/hello 粗筛 LanSync（device_id 由机器 GUID 派生，同机不同
/// 数据目录的实例 device_id 相同，真正的实例归属由 ui_token 鉴权区分），
/// 再携带令牌请求，避免把 ui_token 发给端口区间里的无关本机服务。
fn focus_existing(cfg: &Config) -> bool {
    let token = &cfg.ui_token;
    let sync_port = cfg.sync_port;
    // 探测地址优先用配置的 ui_bind（非回环绑定时 127.0.0.1 可能连不上）；
    // 空 / 0.0.0.0 / :: 这类通配地址回退到 127.0.0.1。
    let probe_host = {
        let b = cfg.ui_bind.trim();
        if b.is_empty() || b == "0.0.0.0" || b == "::" || b == "127.0.0.1" || b == "localhost" {
            "127.0.0.1".to_string()
        } else if b.contains(':') {
            format!("[{b}]")
        } else {
            b.to_string()
        }
    };
    for offset in 0..12 {
        let port = cfg.ui_port + offset;
        if port < 1 || port > 65535 || port == sync_port {
            continue;
        }
        let base = format!("http://{probe_host}:{port}");
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_millis(900))
            .build();
        let hello_url = format!("{base}/api/hello");
        let Ok(response) = agent.get(&hello_url).call() else {
            continue;
        };
        if response.status() != 200 {
            continue;
        }
        let body: serde_json::Value = response.into_json().unwrap_or(serde_json::Value::Null);
        if body.get("app").and_then(|v| v.as_str()) != Some("LanSync")
            || body.get("device_id").and_then(|v| v.as_str()) != Some(cfg.device_id.as_str())
        {
            continue;
        }
        let show_url = format!("{base}/api/window/show?t={token}");
        match agent.post(&show_url).call() {
            Ok(response) if response.status() == 200 => {
                let ok = response
                    .into_json::<serde_json::Value>()
                    .ok()
                    .and_then(|json| json.get("ok").and_then(|v| v.as_bool()));
                if ok == Some(true) {
                    return true;
                }
                // 200 说明令牌已被接受（确为本数据目录实例），只是当前为无窗口模式。
                if ok == Some(false) {
                    return false;
                }
            }
            _ => {
                // 401/403（令牌不符）或请求失败：端口上可能是同机另一个数据目录的
                // 实例（device_id 与本机相同但 ui_token 不同），继续探测后续端口。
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
    crate::memguard::start(std::sync::Arc::clone(&host));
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

fn data_dir_arg(args: &[String]) -> Result<Option<String>> {
    match args.iter().position(|arg| arg == "--data-dir") {
        None => Ok(None),
        Some(pos) => match args.get(pos + 1) {
            Some(value) if !value.starts_with("--") && !value.trim().is_empty() => {
                Ok(Some(value.clone()))
            }
            _ => Err(anyhow!(
                "参数 --data-dir 缺少有效目录路径（值不能为空或以 -- 开头）"
            )),
        },
    }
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
    let exe = release_exe()?;
    let user_scope = has_flag(args, "--user");
    let data_dir = match data_dir_arg(args)? {
        Some(value) => crate::util::resolve_path(Path::new(&value)),
        None => crate::util::portable_data_dir(),
    };
    std::fs::create_dir_all(&data_dir)?;
    if user_scope {
        crate::service_windows::set_user_autostart(&exe, &data_dir)?;
        println!("已设置登录自启：LanSync");
    } else {
        // 系统服务以 LocalSystem 运行：拒绝从当前用户可写目录（桌面/下载/AppData/临时目录）
        // 加载 exe 或读取数据目录，避免同机普通用户替换程序/配置提权。
        if crate::util::is_user_writable_path(&exe)
            || crate::util::is_user_writable_path(&data_dir)
        {
            return Err(anyhow!(
                "系统服务不能从用户可写目录运行，请先把程序与数据目录放到受保护目录（如 Program Files）"
            ));
        }
        crate::service_windows::install(&data_dir)?;
        println!("已注册 Windows 服务：LanSync（开机自启）");
    }
    match crate::shortcut::create_with_icon(&data_dir) {
        Ok(path) => println!("桌面快捷方式：{}", path.display()),
        Err(err) => println!("未创建桌面快捷方式：{err}"),
    }
    println!("数据目录：{}", data_dir.display());
    Ok(0)
}

pub fn uninstall(args: &[String]) -> Result<i32> {
    // 破坏性系统集成命令必须先确认当前是正式发布程序，防止测试/开发副本误删真实服务与自启。
    let _ = release_exe()?;
    let user_scope = has_flag(args, "--user");
    if !user_scope {
        crate::service_windows::uninstall()?;
        println!("已删除 Windows 服务：LanSync");
    } else {
        crate::service_windows::remove_user_autostart();
        println!("已移除登录自启：LanSync");
    }
    if crate::shortcut::remove() {
        println!("已删除桌面快捷方式");
    }
    println!("数据目录保留不动（如需彻底清理请手动删除）");
    Ok(0)
}

pub fn start_service_command() -> Result<i32> {
    let _ = release_exe()?;
    println!("服务状态：{}", crate::service_windows::start_service()?);
    Ok(0)
}

pub fn stop_service_command() -> Result<i32> {
    let _ = release_exe()?;
    println!("服务状态：{}", crate::service_windows::stop_service()?);
    Ok(0)
}

pub fn service_status_command() -> Result<i32> {
    println!("{}", crate::service_windows::status());
    Ok(0)
}

pub fn run_as_service(args: &[String]) -> Result<i32> {
    let explicit = data_dir_arg(args)?;
    let data_dir = match &explicit {
        Some(value) => crate::util::resolve_path(Path::new(value)),
        None => crate::util::portable_data_dir(),
    };
    std::fs::create_dir_all(&data_dir)?;
    crate::service_windows::run_service(&data_dir)?;
    Ok(0)
}

pub fn shortcut_command(args: &[String]) -> Result<i32> {
    if has_flag(args, "--remove") {
        let _ = release_exe()?;
        if crate::shortcut::remove() {
            println!("已删除桌面快捷方式");
        } else {
            println!("桌面没有 LanSync 快捷方式");
        }
        return Ok(0);
    }
    let data_dir = match data_dir_arg(args)? {
        Some(value) => crate::util::resolve_path(Path::new(&value)),
        None => crate::util::portable_data_dir(),
    };
    let path = crate::shortcut::create_with_icon(&data_dir)?;
    println!("{}", path.display());
    Ok(0)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_service_commands_refuse_test_copy() {
        // 单测进程一定不是正式发布 exe，这些命令必须在触碰系统前被拒绝。
        assert!(uninstall(&[]).is_err());
        assert!(start_service_command().is_err());
        assert!(stop_service_command().is_err());
        assert!(shortcut_command(&["--remove".to_string()]).is_err());
    }

    #[test]
    fn update_result_is_consumed_only_after_done() {
        let dir = crate::testutil::test_dir("cli-update-result");
        let cfg = Config::new(dir.join("data"));
        let update_dir = cfg.data_dir.join("update");
        std::fs::create_dir_all(&update_dir).unwrap();
        let status_path = crate::appupdate::status_path(&cfg.data_dir);
        // 脚本运行中的中间状态（done=false）不能被新启动的进程当成失败结果消费。
        std::fs::write(
            &status_path,
            serde_json::json!({
                "done": false,
                "ok": false,
                "phase": "正在启动新版本",
                "detail": "第 1 次尝试启动 LanSync"
            })
            .to_string(),
        )
        .unwrap();
        report_last_update_result(&cfg);
        let status = crate::appupdate::read_status(&cfg.data_dir).unwrap();
        assert!(status.get("consumed").is_none(), "中间状态不应被消费");
        // 最终失败结果只消费一次，保留原始字段供排查。
        std::fs::write(
            &status_path,
            serde_json::json!({
                "done": true,
                "ok": false,
                "phase": "启动失败",
                "detail": "新版本未能自动启动，已恢复旧版本"
            })
            .to_string(),
        )
        .unwrap();
        let reported = report_last_update_result(&cfg);
        assert_eq!(
            reported.map(|(ok, phase, _)| (ok, phase)),
            Some((false, "启动失败".to_string())),
            "应把失败结果返回给调用方交付前端"
        );
        let status = crate::appupdate::read_status(&cfg.data_dir).unwrap();
        assert_eq!(status.get("consumed").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            status.get("detail").and_then(|v| v.as_str()),
            Some("新版本未能自动启动，已恢复旧版本"),
            "消费标记不应破坏原始状态字段"
        );
        assert!(report_last_update_result(&cfg).is_none(), "已消费结果不能重复返回");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_dir_arg_rejects_missing_or_flag_like_values() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(data_dir_arg(&args(&["--user"])).unwrap(), None);
        assert_eq!(
            data_dir_arg(&args(&["--data-dir", "D:/data"])).unwrap(),
            Some("D:/data".to_string())
        );
        assert!(data_dir_arg(&args(&["--data-dir"])).is_err());
        assert!(data_dir_arg(&args(&["--data-dir", "--user"])).is_err());
        assert!(data_dir_arg(&args(&["--data-dir", "  "])).is_err());
    }
}

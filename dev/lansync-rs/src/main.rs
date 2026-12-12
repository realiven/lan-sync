#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! LanSync 入口。完整命令解析在 `cli`，这里只做命令分发。

use std::path::Path;
use std::time::{Duration, Instant};

use lansync::config::Config;
use lansync::store::Store;

use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let tail: Vec<String> = args.iter().skip(1).cloned().collect();
    let command = tail
        .first()
        .filter(|value| !value.starts_with('-'))
        .cloned()
        .unwrap_or_else(|| "run".to_string());
    let command_args: Vec<String> = if tail
        .first()
        .is_some_and(|value| !value.starts_with('-'))
    {
        tail[1..].to_vec()
    } else {
        tail.clone()
    };

    if tail.iter().any(|value| value == "--version" || value == "-V") {
        println!("LanSync {}", lansync::VERSION);
        return;
    }
    if let Some(pos) = tail.iter().position(|value| value == "--compat-check") {
        let Some(dir) = tail.get(pos + 1) else {
            eprintln!("用法：lan-sync --compat-check <数据目录副本>");
            std::process::exit(2);
        };
        if let Err(err) = compat_check(Path::new(dir)) {
            eprintln!("兼容自检失败：{err:#}");
            std::process::exit(1);
        }
        return;
    }
    if tail.iter().any(|value| value == "--window-smoke") {
        println!("sqlite runtime: {}", lansync::sqlite::libversion());
        run_window_smoke();
        return;
    }

    match command.as_str() {
        "run" => match lansync::cli::run(&command_args) {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("启动失败：{err:#}");
                std::process::exit(1);
            }
        },
        "selftest" => {
            let workdir = option_value(&command_args, "--workdir")
                .unwrap_or_else(|| ".selftest".to_string());
            match lansync::cli::run_selftest(&workdir) {
                Ok(code) => std::process::exit(code),
                Err(err) => {
                    eprintln!("自检启动失败：{err:#}");
                    std::process::exit(1);
                }
            }
        }
        "run-headless" => {
            let Some(data_dir) = option_value(&command_args, "--data-dir") else {
                eprintln!("缺少 --data-dir");
                std::process::exit(2);
            };
            let duration = option_value(&command_args, "--duration")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(300.0);
            match lansync::cli::run_headless(&data_dir, duration) {
                Ok(()) => return,
                Err(err) => {
                    eprintln!("headless 运行失败：{err:#}");
                    std::process::exit(1);
                }
            }
        }
        "demo" => {
            let workdir = option_value(&command_args, "--workdir")
                .unwrap_or_else(|| ".demo".to_string());
            let duration = option_value(&command_args, "--duration")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(45.0);
            match lansync::demo::run(Path::new(&workdir), duration) {
                Ok(code) => std::process::exit(code),
                Err(err) => {
                    eprintln!("演示启动失败：{err:#}");
                    std::process::exit(1);
                }
            }
        }
        "service" => match lansync::cli::run_as_service(&command_args) {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("服务启动失败：{err:#}");
                std::process::exit(1);
            }
        },
        "install" => match lansync::cli::install(&command_args) {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("安装失败：{err:#}");
                std::process::exit(1);
            }
        },
        "uninstall" => match lansync::cli::uninstall(&command_args) {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("卸载失败：{err:#}");
                std::process::exit(1);
            }
        },
        "start" => match lansync::cli::start_service_command() {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("启动服务失败：{err:#}");
                std::process::exit(1);
            }
        },
        "stop" => match lansync::cli::stop_service_command() {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("停止服务失败：{err:#}");
                std::process::exit(1);
            }
        },
        "status" => match lansync::cli::service_status_command() {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("查询服务状态失败：{err:#}");
                std::process::exit(1);
            }
        },
        "shortcut" => match lansync::cli::shortcut_command(&command_args) {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("快捷方式操作失败：{err:#}");
                std::process::exit(1);
            }
        },
        other => {
            eprintln!("未知命令：{other}");
            std::process::exit(2);
        }
    }
}

fn option_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|value| value == name)
        .and_then(|pos| args.get(pos + 1))
        .cloned()
}

fn compat_check(dir: &Path) -> anyhow::Result<()> {
    let cfg = Config::load(dir)?;
    let store = Store::open(&cfg.db_path())?;
    println!(
        "config ok: device={} folders={} sync_port={} ui_port={}",
        cfg.device_name,
        cfg.folders.len(),
        cfg.sync_port,
        cfg.ui_port
    );
    for folder in &cfg.folders {
        let files = store.list_files(&folder.id)?;
        let tombs = store.list_tombstones(&folder.id)?;
        let base = store.get_base_map(&folder.id, "")?;
        println!(
            "folder {} ({}) files={} tombstones={} base={} enabled={}",
            folder.id,
            folder.name,
            files.len(),
            tombs.len(),
            base.len(),
            folder.enabled
        );
    }
    let peers = store.list_peers()?;
    println!("peers={}", peers.len());
    println!("history_recent={}", store.recent_history(5)?.len());
    println!("compat ok");
    Ok(())
}

fn run_window_smoke() {
    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("LanSync")
        .with_inner_size(tao::dpi::LogicalSize::new(900.0, 600.0))
        .build(&event_loop)
        .expect("window");

    let _webview = WebViewBuilder::new(&window)
        .with_html("<!doctype html><meta charset='utf-8'><body style='font-family:system-ui;background:#0f1115;color:#e6e8ee;display:grid;place-items:center;height:100vh;margin:0'><h1>LanSync · WebView2 OK</h1></body>")
        .with_devtools(true)
        .build()
        .expect("webview2");

    let deadline = Instant::now() + Duration::from_secs(4);
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(deadline);
        if Instant::now() >= deadline {
            *control_flow = ControlFlow::Exit;
        }
        if let Event::WindowEvent { event, .. } = event {
            if matches!(event, WindowEvent::CloseRequested) {
                *control_flow = ControlFlow::Exit;
            }
        }
    });
}
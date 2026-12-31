#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! LanSync 入口。完整命令解析在 `cli`，这里只做命令分发。

use std::path::Path;

use lansync::config::Config;
use lansync::store::Store;


fn main() {
    // 先声明 DPI 感知，避免 Windows 把窗口位图整体拉伸（高 DPI 下会发虚/像马赛克）。
    #[cfg(windows)]
    lansync::native_theme::enable_dpi_awareness();

    let args: Vec<String> = std::env::args().collect();
    let tail: Vec<String> = args.iter().skip(1).cloned().collect();
    let (command, command_args) = split_command(&tail);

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

    match command.as_str() {
        "run" => match lansync::cli::run(&command_args) {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("启动失败：{err:#}");
                std::process::exit(1);
            }
        },
        "selftest" => {
            let workdir = required_opt_if_present(&command_args, "--workdir")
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
            let Some(data_dir) = required_opt_if_present(&command_args, "--data-dir") else {
                eprintln!("缺少 --data-dir");
                std::process::exit(2);
            };
            let duration = required_opt_if_present(&command_args, "--duration")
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
            let workdir = required_opt_if_present(&command_args, "--workdir")
                .unwrap_or_else(|| ".demo".to_string());
            let duration = required_opt_if_present(&command_args, "--duration")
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

/// 拆分命令与参数。兼容旧版服务注册命令行 `lan-sync.exe --service --data-dir ...`：
/// 该写法没有位置参数，过去会被当成默认的 `run` 导致 SCM 启动超时。
fn split_command(tail: &[String]) -> (String, Vec<String>) {
    let has_named = tail.first().is_some_and(|value| !value.starts_with('-'));
    let mut command = if has_named {
        tail[0].clone()
    } else {
        "run".to_string()
    };
    let mut args: Vec<String> = if has_named {
        tail[1..].to_vec()
    } else {
        tail.to_vec()
    };
    if command == "run" && args.iter().any(|value| value == "--service") {
        command = "service".to_string();
        args.retain(|value| value != "--service");
    }
    (command, args)
}

fn option_value(args: &[String], name: &str) -> Option<String> {
    // 值缺失或下一个 token 是 `--` 参数时视为未提供有效值（不能把 `--duration` 当目录名）。
    args.iter()
        .position(|value| value == name)
        .and_then(|pos| args.get(pos + 1))
        .filter(|value| !value.starts_with("--") && !value.trim().is_empty())
        .cloned()
}

/// 当命令行里显式写了 `name` 却未给出有效值时直接报错退出码 2，不静默回退默认路径。
fn required_opt_if_present(args: &[String], name: &str) -> Option<String> {
    let present = args.iter().any(|value| value == name);
    match (present, option_value(args, name)) {
        (true, None) => {
            eprintln!("参数 {name} 缺少有效值");
            std::process::exit(2);
        }
        (_, value) => value,
    }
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

#[cfg(test)]
mod tests {
    use super::{option_value, split_command};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn service_flag_is_dispatchable() {
        let (cmd, rest) = split_command(&args(&["--service", "--data-dir", "D:/data"]));
        assert_eq!(cmd, "service");
        assert_eq!(rest, args(&["--data-dir", "D:/data"]));
        let (cmd, rest) = split_command(&args(&["service", "--data-dir", "D:/data"]));
        assert_eq!(cmd, "service");
        assert_eq!(rest, args(&["--data-dir", "D:/data"]));
    }

    #[test]
    fn normal_commands_and_default_run() {
        let (cmd, rest) = split_command(&args(&["run", "--no-tray"]));
        assert_eq!(cmd, "run");
        assert_eq!(rest, args(&["--no-tray"]));
        let (cmd, rest) = split_command(&args(&["--no-tray", "--data-dir", "x"]));
        assert_eq!(cmd, "run");
        assert_eq!(rest, args(&["--no-tray", "--data-dir", "x"]));
        let (cmd, rest) = split_command(&args(&["--service"]));
        assert_eq!(cmd, "service");
        assert!(rest.is_empty());
    }

    #[test]
    fn option_value_rejects_flag_like_values() {
        assert_eq!(option_value(&args(&["--duration", "10"]), "--duration"), Some("10".to_string()));
        assert_eq!(option_value(&args(&["--data-dir", "--duration"]), "--data-dir"), None);
        assert_eq!(option_value(&args(&["--data-dir"]), "--data-dir"), None);
        assert_eq!(option_value(&args(&["--workdir", "--x"]), "--workdir"), None);
    }
}

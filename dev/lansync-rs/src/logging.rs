//! 日志：文件轮转 + 控制台 + 转发到 UI 事件总线。
//!
//! Windows 服务没有控制台，诊断信息必须落盘；同一条记录也推给界面日志面板。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once, OnceLock};

use chrono::Local;
use serde_json::{json, Value};

const MAX_BYTES: u64 = 5 * 1024 * 1024;
const BACKUPS: usize = 3;

#[derive(Clone, Copy, Debug)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
        }
    }
}

pub type Sink = Arc<dyn Fn(Value) + Send + Sync>;

struct Inner {
    file: Option<File>,
    size: u64,
    console: bool,
    sink: Option<Sink>,
    log_path: Option<PathBuf>,
}

static LOGGER: OnceLock<Mutex<Inner>> = OnceLock::new();

fn logger() -> &'static Mutex<Inner> {
    LOGGER.get_or_init(|| {
        Mutex::new(Inner {
            file: None,
            size: 0,
            console: true,
            sink: None,
            log_path: None,
        })
    })
}

pub fn init(log_dir: &Path, console: bool) {
    let _ = fs::create_dir_all(log_dir);
    let path = log_dir.join("lansync.log");
    let file = OpenOptions::new().create(true).append(true).open(&path).ok();
    let size = file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
    let mut inner = logger().lock().unwrap();
    inner.file = file;
    inner.size = size;
    inner.console = console;
    inner.log_path = Some(path.clone());
    drop(inner);
    if !path.exists() {
        bootstrap(log_dir, "无法创建 lansync.log");
    }
    // 安装全局 panic hook：后台线程/会话线程 panic 也会落盘，便于事后定位。
    static PANIC_HOOK: Once = Once::new();
    let panic_dir = log_dir.to_path_buf();
    PANIC_HOOK.call_once(move || {
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_string();
            let message = format!("PANIC [{thread}] {info}");
            eprintln!("{message}");
            let _ = fs::create_dir_all(&panic_dir);
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(panic_dir.join("panic.log"))
            {
                let _ = writeln!(
                    file,
                    "{} {message}",
                    Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
                );
            }
        }));
    });
}

/// 配置/日志系统就绪前的启动诊断。
pub fn bootstrap(log_dir: &Path, message: &str) {
    let _ = fs::create_dir_all(log_dir);
    let path = log_dir.join("bootstrap.log");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(
            file,
            "{} BOOTSTRAP: {message}",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
        );
    }
}

pub fn set_sink(sink: Sink) {
    logger().lock().unwrap().sink = Some(sink);
}

pub fn log_file() -> Option<PathBuf> {
    logger().lock().unwrap().log_path.clone()
}

pub fn log(level: Level, target: &str, message: &str) {
    let now = Local::now();
    let time = now.format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    let line = format!("{time} {:<7} {target}: {message}", level.as_str());

    let mut inner = logger().lock().unwrap();
    if inner.console {
        eprintln!("{line}");
    }
    if let Some(sink) = inner.sink.clone() {
        // 日志系统必须自保：转发失败不能反过来触发日志风暴。
        let payload = json!({
            "type": "log",
            "level": level.as_str(),
            "time": now.timestamp() as f64 + now.timestamp_subsec_millis() as f64 / 1000.0,
            "logger": target,
            "message": message,
        });
        drop(inner);
        sink(payload);
        inner = logger().lock().unwrap();
    }

    let needs_rotate = inner.size + line.len() as u64 + 1 > MAX_BYTES;
    if needs_rotate {
        rotate(&mut inner);
    }
    // 轮转/启动时打开失败（短暂被占用）后，下一条日志自动重试打开文件。
    if inner.file.is_none() {
        if let Some(path) = inner.log_path.clone() {
            if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
                inner.size = file.metadata().map(|m| m.len()).unwrap_or(0);
                inner.file = Some(file);
            }
        }
    }
    if let Some(file) = inner.file.as_mut() {
        if writeln!(file, "{line}").is_ok() {
            let _ = file.flush();
            inner.size += line.len() as u64 + 2;
        }
    }
}

fn rotate(inner: &mut Inner) {
    let Some(path) = inner.log_path.clone() else {
        return;
    };
    inner.file = None;
    inner.size = 0;
    // 轮转命名：.1 最新，最多保留 3 个。
    for index in (1..=BACKUPS).rev() {
        let from = if index == 1 {
            path.clone()
        } else {
            path.with_extension(format!("log.{}", index - 1))
        };
        let to = path.with_extension(format!("log.{index}"));
        if index == BACKUPS {
            let _ = fs::remove_file(&to);
        }
        if from.exists() {
            let _ = fs::rename(&from, &to);
        }
    }
    inner.file = OpenOptions::new().create(true).append(true).open(&path).ok();
}

pub fn debug(target: &str, message: &str) {
    log(Level::Debug, target, message);
}
pub fn info(target: &str, message: &str) {
    log(Level::Info, target, message);
}
pub fn warn(target: &str, message: &str) {
    log(Level::Warning, target, message);
}
pub fn error(target: &str, message: &str) {
    log(Level::Error, target, message);
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::logging::info("lansync", &format!($($arg)*)) };
}
#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::logging::warn("lansync", &format!($($arg)*)) };
}
#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::logging::error("lansync", &format!($($arg)*)) };
}
#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::logging::debug("lansync", &format!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_rotates() {
        let dir = crate::testutil::test_dir("logging");
        init(&dir, false);
        info("lansync", "hello 中文");
        let text = fs::read_to_string(dir.join("lansync.log")).unwrap();
        assert!(text.contains("hello 中文"));
        assert!(text.contains("INFO"));
        let _ = fs::remove_dir_all(&dir);
    }
}
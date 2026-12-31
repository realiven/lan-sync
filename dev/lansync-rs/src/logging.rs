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
/// panic.log / bootstrap.log 兜底日志的单文件上限（各自最多 2MB + 1 份 .old）。
const AUX_MAX_BYTES: u64 = 2 * 1024 * 1024;
static AUX_LOG_LOCK: Mutex<()> = Mutex::new(());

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
    /// 上次轮转失败的时间：失败后 60 秒内不再重试，避免每条日志都去
    /// 重命名（目标文件被占用时会刷盘失败并连续删备份）。
    rotate_backoff_until: std::time::Instant,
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
            rotate_backoff_until: std::time::Instant::now(),
        })
    })
}

pub fn init(log_dir: &Path, console: bool) {
    let _ = fs::create_dir_all(log_dir);
    let path = log_dir.join("lansync.log");
    let (file, open_err) = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => (Some(file), None),
        Err(err) => (None, Some(err)),
    };
    let size = file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
    let mut inner = logger().lock().unwrap();
    inner.file = file;
    inner.size = size;
    inner.console = console;
    inner.log_path = Some(path.clone());
    drop(inner);
    if let Some(err) = open_err {
        bootstrap(log_dir, &format!("无法打开日志文件 {}: {err}", path.display()));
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
            let line = format!(
                "{} {message}",
                Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
            );
            append_aux_log(&panic_dir.join("panic.log"), &line);
        }));
    });
}

/// 配置/日志系统就绪前的启动诊断。
pub fn bootstrap(log_dir: &Path, message: &str) {
    let line = format!(
        "{} BOOTSTRAP: {message}",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
    );
    append_aux_log(&log_dir.join("bootstrap.log"), &line);
}

/// 写入带容量上限的兜底日志：多线程加锁，超过 2MB 轮转为 `.old`（只留一份旧日志）。
/// panic hook 内使用：全程不 panic（锁中毒用 into_inner 恢复，绝不 double panic）。
fn append_aux_log(path: &Path, line: &str) {
    let _guard = AUX_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    append_aux_log_inner(path, line, AUX_MAX_BYTES);
}

fn append_aux_log_inner(path: &Path, line: &str, max_bytes: u64) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let cur_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if cur_len > max_bytes {
        let old_name = format!(
            "{}.old",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "aux.log".to_string())
        );
        let old_path = path.with_file_name(old_name);
        let _ = fs::remove_file(&old_path);
        let _ = fs::rename(path, &old_path);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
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
            inner.size += line.len() as u64 + 1;
        }
    }
}

fn rotate(inner: &mut Inner) {
    let Some(path) = inner.log_path.clone() else {
        return;
    };
    if std::time::Instant::now() < inner.rotate_backoff_until {
        return;
    }
    inner.file = None;
    // 轮转命名：.1 最新，最多保留 3 个。任何一步失败都放弃本次轮转并继续
    // 追加到原日志文件，同时按磁盘实际大小恢复计数，避免重复覆盖/无限膨胀。
    let mut failed = false;
    for index in (1..=BACKUPS).rev() {
        let from = if index == 1 {
            path.clone()
        } else {
            path.with_extension(format!("log.{}", index - 1))
        };
        let to = path.with_extension(format!("log.{index}"));
        // 只有确实存在“更老的一代”时才删除最旧备份：直接无条件删 `.log.3`
        // 会在中途 rename 失败时把仍然有效的备份代际清空。
        if index == BACKUPS && to.exists() {
            let older = path.with_extension(format!("log.{}", index - 1));
            if older.exists() && fs::remove_file(&to).is_err() {
                failed = true;
                break;
            }
        }
        if from.exists() && fs::rename(&from, &to).is_err() {
            failed = true;
            break;
        }
    }
    if failed {
        // 失败后 60 秒内不再尝试，避免每条日志重复触发同一失败轮转。
        inner.rotate_backoff_until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    } else {
        inner.rotate_backoff_until = std::time::Instant::now();
    }
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => {
            inner.size = file.metadata().map(|m| m.len()).unwrap_or(0);
            inner.file = Some(file);
        }
        Err(_) => {
            inner.size = 0;
        }
    }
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

    /// 日志是进程级全局单例：多个测试并行 init 会互相改写同一份文件，
    /// 这里串行化所有日志相关测试。
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn writes_and_rotates() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = crate::testutil::test_dir("logging");
        init(&dir, false);
        info("lansync", "hello 中文");
        let text = fs::read_to_string(dir.join("lansync.log")).unwrap();
        assert!(text.contains("hello 中文"));
        assert!(text.contains("INFO"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_when_size_exceeds_limit_and_keeps_generations() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = crate::testutil::test_dir("logging-rotate");
        init(&dir, false);
        // 每条 ~1KB，写满 5MB 上限需要约 5500 条；轮转后应有 .log.1。
        let filler = "x".repeat(1000);
        for _ in 0..5600 {
            info("lansync", &filler);
        }
        assert!(dir.join("lansync.log").exists());
        assert!(
            dir.join("lansync.log.1").exists(),
            "超过 5MB 必须发生轮转，生成 .log.1"
        );
        // 继续写满下一轮，验证备份代际链 .log.1/.log.2 递推。
        for _ in 0..5600 {
            info("lansync", &filler);
        }
        assert!(dir.join("lansync.log.2").exists(), "第二次轮转应生成 .log.2");
        // 备份数量不超过上限 3 个。
        let backups = ["lansync.log.1", "lansync.log.2", "lansync.log.3"]
            .iter()
            .filter(|name| dir.join(name).exists())
            .count();
        assert!(backups <= BACKUPS, "备份代际超过上限：{backups}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_keeps_oldest_backup_when_middle_generation_missing() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = crate::testutil::test_dir("logging-rotate-gap");
        init(&dir, false);
        // 只有 .log.3（最旧代）存在、.log.2 缺失：直接删除 .log.3 会无谓丢历史。
        fs::write(dir.join("lansync.log.3"), b"oldest-generation").unwrap();
        let mut inner = logger().lock().unwrap();
        rotate(&mut inner);
        drop(inner);
        assert_eq!(
            fs::read_to_string(dir.join("lansync.log.3")).unwrap(),
            "oldest-generation",
            "没有更老代际可递推时不能删除现存最旧备份"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn aux_log_rotates_and_bounds_total_size() {
        let dir = crate::testutil::test_dir("logging-aux");
        let path = dir.join("bootstrap.log");
        for _ in 0..20 {
            append_aux_log_inner(&path, &"y".repeat(100), 500);
        }
        let main_len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let old_len = fs::metadata(dir.join("bootstrap.log.old"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert!(main_len <= 700 && main_len > 0, "主兜底日志必须有界：{main_len}");
        assert!(old_len <= 600 && old_len > 0, "旧兜底日志只保留一份：{old_len}");
        assert!(!dir.join("bootstrap.log.old.old").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}

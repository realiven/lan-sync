//! 通用工具：路径安全、原子替换、冲突命名、单实例锁、格式化。
//!
//! 与既有行为逐条对齐；Windows 是唯一发布目标。

use std::fs;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use regex::Regex;

pub fn is_windows() -> bool {
    cfg!(windows)
}

pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 去掉 Windows `\\?\` / `\\?\UNC\` 前缀，得到普通路径，方便写进 config.json。
pub fn clean_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 尽量规范化：存在则 canonicalize，不存在则退化为绝对路径。
pub fn resolve_path(path: &Path) -> PathBuf {
    match fs::canonicalize(path) {
        Ok(p) => clean_path(&p),
        Err(_) => clean_path(&absolute(path)),
    }
}

fn invalid_win_chars(part: &str) -> Option<char> {
    part.chars()
        .find(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (*c as u32) < 0x20)
}

fn is_reserved_name(part: &str) -> bool {
    // Windows 保留名对带扩展名的写法同样生效（CON.txt / NUL.log）。
    let base = part.split('.').next().unwrap_or(part).trim();
    let upper = base.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) {
        return true;
    }
    let bytes = upper.as_bytes();
    if bytes.len() == 4 {
        if bytes.starts_with(b"COM") || bytes.starts_with(b"LPT") {
            return bytes[3].is_ascii_digit();
        }
    }
    false
}

/// 落盘前拒绝 Windows 无法表达的文件名（对齐 OneDrive 官方限制）。
pub fn validate_windows_relpath(relpath: &str) -> Result<(), String> {
    if !is_windows() {
        return Ok(());
    }
    for part in relpath.replace('\\', "/").split('/') {
        if part.is_empty() {
            continue;
        }
        if let Some(ch) = invalid_win_chars(part) {
            return Err(format!(
                "文件名含 Windows 不允许的字符：{part}（字符 U+{:04X}）",
                ch as u32
            ));
        }
        if part.ends_with(' ') || part.ends_with('.') {
            return Err(format!("文件名不能以空格或点结尾：{part}"));
        }
        if is_reserved_name(part) {
            return Err(format!("文件名是 Windows 保留名：{part}"));
        }
        if part.to_lowercase().contains("_vti_") {
            return Err(format!("文件名不能包含 _vti_：{part}"));
        }
        if part.encode_utf16().count() > 255 {
            let head: String = part.chars().take(40).collect();
            return Err(format!("文件名过长（>255）：{head}…"));
        }
    }
    Ok(())
}

/// 把对端传来的相对路径安全地映射到本地根目录。
///
/// 拒绝绝对路径、盘符、`..` 以及解析后逃逸出根目录的路径（含符号链接）。
pub fn safe_join(root: &Path, relpath: &str) -> Result<PathBuf, String> {
    if relpath.is_empty() || relpath.contains('\0') {
        return Err("empty or invalid path".to_string());
    }
    let rel = Path::new(relpath);
    if rel.is_absolute() || rel.components().next().is_some_and(|c| matches!(c, Component::Prefix(_))) {
        return Err(format!("absolute path rejected: {relpath}"));
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                let text = part.to_string_lossy();
                if text.is_empty() {
                    return Err(format!("path traversal rejected: {relpath}"));
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path traversal rejected: {relpath}"));
            }
            Component::CurDir => {}
        }
    }
    validate_windows_relpath(relpath)?;

    let root_abs = absolute(root);
    // 逐级检查已存在的路径组件：悬挂符号链接 exists() 为 false 会被漏过，
    // 必须用 symlink_metadata 检查每一级，发现符号链接/重解析点直接拒绝。
    let mut cursor = root_abs.clone();
    for comp in rel.components() {
        if let Component::Normal(part) = comp {
            cursor.push(part);
            if let Ok(meta) = fs::symlink_metadata(&cursor) {
                if meta.file_type().is_symlink() {
                    return Err(format!("path contains symlink: {relpath}"));
                }
            }
        }
    }
    let joined = root_abs.join(rel);

    // 找到最深的已存在祖先并规范化，确认没有通过符号链接逃逸。
    let mut probe: &Path = &joined;
    let mut anchor = None;
    loop {
        if probe.exists() {
            anchor = Some(probe.to_path_buf());
            break;
        }
        match probe.parent() {
            Some(parent) if parent != probe => probe = parent,
            _ => break,
        }
    }
    let anchor = anchor.unwrap_or_else(|| root_abs.clone());
    let anchor_canon = fs::canonicalize(&anchor).unwrap_or_else(|_| anchor.clone());
    let root_canon = fs::canonicalize(&root_abs).unwrap_or_else(|_| root_abs.clone());
    if !anchor_canon.starts_with(&root_canon) {
        return Err(format!("path escapes root: {relpath}"));
    }
    Ok(clean_path(&joined))
}

/// Windows 上检测仅大小写不同的同名项；有冲突时返回已存在的那个。
pub fn case_collision(path: &Path) -> Option<PathBuf> {
    if !is_windows() {
        return None;
    }
    let parent = path.parent()?;
    let entries = fs::read_dir(parent).ok()?;
    let wanted = path.file_name()?.to_string_lossy().to_lowercase();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if text != path.file_name()?.to_string_lossy() && text.to_lowercase() == wanted {
            return Some(entry.path());
        }
    }
    None
}

/// 是否为本程序生成的临时文件名：`...\.lansync-tmp-<pid>-<8位十六进制>`。
/// 不用宽泛 contains，避免误删名字里带 `.lansync-tmp` 的普通用户文件。
pub fn is_app_temp_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let Some(pos) = lower.rfind(".lansync-tmp-") else {
        return false;
    };
    if pos != 0 && !lower.starts_with('.') {
        return false;
    }
    let tail = &lower[pos + ".lansync-tmp-".len()..];
    let Some((pid, token)) = tail.split_once('-') else {
        return false;
    };
    !pid.is_empty()
        && pid.chars().all(|c| c.is_ascii_digit())
        && token.len() == 8
        && token.chars().all(|c| c.is_ascii_hexdigit())
}

/// 清理本程序遗留的临时文件（严格匹配 `.lansync-tmp-<pid>-<8hex>` 格式）。
pub fn cleanup_stale_temp(root: &Path, max_age_seconds: u64) -> usize {
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(max_age_seconds))
        .unwrap_or(UNIX_EPOCH);
    let mut removed = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(path);
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_app_temp_name(&name) {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if modified < cutoff && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

fn split_name_suffix(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

fn sanitize_tag(device_name: &str) -> String {
    let mut out = String::new();
    for ch in device_name.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || (ch as u32) < 0x20
        {
            out.push('-');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(|c| c == ' ' || c == '.' || c == '-');
    if trimmed.is_empty() {
        "device".to_string()
    } else {
        trimmed.to_string()
    }
}

fn local_datetime(when: f64) -> chrono::DateTime<Local> {
    let secs = when.floor() as i64;
    let nanos = (((when - secs as f64) * 1_000_000_000.0).max(0.0) as u32).min(999_999_999);
    Local
        .timestamp_opt(secs, nanos)
        .single()
        .unwrap_or_else(|| Local.timestamp_opt(0, 0).single().unwrap())
}

/// 冲突副本相对路径：`报告 (冲突副本 PC-A 2026-12-10 132107).docx`
pub fn conflict_relpath(relpath: &str, device_name: &str, when: Option<f64>) -> String {
    let dt = local_datetime(when.unwrap_or_else(now_secs));
    let tag = sanitize_tag(device_name);
    let path = Path::new(relpath);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| relpath.to_string());
    let (stem, suffix) = split_name_suffix(&name);
    let new_name = format!(
        "{stem} (冲突副本 {tag} {}){suffix}",
        dt.format("%Y-%m-%d %H%M%S")
    );
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let joined = parent.join(new_name);
    joined.to_string_lossy().replace('\\', "/")
}

fn new_conflict_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.+?) \(冲突副本 .+?\)(\.[^.]*)?$").expect("regex"))
}

fn old_conflict_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.+?)\.sync-conflict-.+?(\.[^.]*)?$").expect("regex"))
}

/// 识别自动生成的冲突副本名，返回 (原文件 stem, 后缀)。
pub fn conflict_key(name: &str) -> Option<(String, String)> {
    for re in [new_conflict_re(), old_conflict_re()] {
        if let Some(caps) = re.captures(name) {
            let stem = caps.get(1).map(|m| m.as_str().to_string()).unwrap_or_default();
            let suffix = caps.get(2).map(|m| m.as_str().to_string()).unwrap_or_default();
            return Some((stem, suffix));
        }
    }
    None
}

/// 同一原文件只保留最新 max_conflicts 个本程序登记的冲突副本。
///
/// `registered` 是台账里登记过的冲突副本路径集合；不在集合里的同名文件
/// （例如用户自己创建的「xxx (冲突副本 ...)」）永远不会被这里删除。
pub fn prune_conflicts(
    root: &Path,
    original_relpath: &str,
    max_conflicts: i64,
    registered: &std::collections::HashSet<String>,
) -> Vec<String> {
    if max_conflicts <= 0 || registered.is_empty() {
        return Vec::new();
    }
    let original = Path::new(original_relpath);
    let name = original
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, suffix) = split_name_suffix(&name);
    let parent = root.join(original.parent().unwrap_or_else(|| Path::new("")));
    let Ok(entries) = fs::read_dir(&parent) else {
        return Vec::new();
    };
    let mut candidates: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        if conflict_key(&fname) != Some((stem.to_string(), suffix.to_string())) {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let relpath = rel.to_string_lossy().replace('\\', "/");
        if !registered.contains(&relpath) {
            continue;
        }
        let stamp = meta.created().or_else(|_| meta.modified()).unwrap_or(UNIX_EPOCH);
        candidates.push((stamp, relpath, path));
    }
    if candidates.len() as i64 <= max_conflicts {
        return Vec::new();
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let mut removed = Vec::new();
    for (_, relpath, path) in candidates.iter().skip(max_conflicts as usize) {
        if fs::remove_file(path).is_ok() {
            removed.push(relpath.clone());
        }
    }
    removed
}

/// `os.replace` 在 Windows 上会被占用中的目标文件拒绝，按指数退避重试。
pub fn atomic_replace_retry(tmp: &Path, dest: &Path, retries: u32) -> io::Result<()> {
    let mut delay = Duration::from_millis(150);
    let mut last: Option<io::Error> = None;
    for attempt in 0..=retries {
        match fs::rename(tmp, dest) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let sharing = err.raw_os_error() == Some(32)
                    || err.kind() == io::ErrorKind::PermissionDenied;
                if !sharing {
                    return Err(err);
                }
                last = Some(err);
                if attempt < retries {
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_secs(3));
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("replace failed")))
}

/// 删除文件后，向上剪掉因此变空的父目录（不含共享根本身）。
pub fn prune_empty_dirs(root: &Path, deleted: &Path) {
    let root = fs::canonicalize(root).unwrap_or_else(|_| absolute(root));
    let mut current = match deleted.parent() {
        Some(p) => fs::canonicalize(p).unwrap_or_else(|_| absolute(p)),
        None => return,
    };
    while current != root {
        if !current.starts_with(&root) {
            return;
        }
        if fs::remove_dir(&current).is_err() {
            return;
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => return,
        }
    }
}

pub fn format_bytes(n: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n.max(0.0);
    for (idx, unit) in UNITS.iter().enumerate() {
        if value < 1024.0 || idx == UNITS.len() - 1 {
            return if idx == 0 {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{n} B")
}

pub fn human_duration(seconds: Option<f64>) -> String {
    let Some(mut seconds) = seconds else {
        return "--".to_string();
    };
    if !seconds.is_finite() || seconds < 0.0 {
        return "--".to_string();
    }
    seconds = seconds.floor();
    let s = seconds as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

pub fn free_tcp_port() -> io::Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

/// 程序自身所在目录下的 `data\`：所有运行时文件（配置、台账、日志、临时文件、
/// 回收区、更新包、WebView2 缓存、导出文件）都放在这里，不写到程序目录以外。
pub fn portable_data_dir() -> PathBuf {
    let base = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    base.join("data")
}

/// 旧版本的数据目录（仅用于首次启动迁移，不再写入）。
pub fn localappdata_dir() -> PathBuf {
    if let Ok(base) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(base).join(super::APP_NAME);
    }
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join("AppData")
        .join("Local")
        .join(super::APP_NAME)
}

/// 旧版服务模式的数据目录（仅用于首次启动迁移，不再写入）。
pub fn programdata_dir() -> PathBuf {
    let base = std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".to_string());
    PathBuf::from(base).join(super::APP_NAME)
}

/// run 模式的数据目录解析：显式 --data-dir > LANSYNC_HOME > 程序目录\data。
pub fn resolve_data_dir(explicit: Option<&str>) -> PathBuf {
    if let Some(value) = explicit {
        if !value.is_empty() {
            return resolve_path(Path::new(value));
        }
    }
    if let Ok(value) = std::env::var("LANSYNC_HOME") {
        if !value.is_empty() {
            return resolve_path(Path::new(&value));
        }
    }
    portable_data_dir()
}

/// 把旧数据目录里的配置与台账复制到新目录（只复制，不删除旧数据）。
/// 新数据目录已有 config.json 时什么都不做，返回 None。
pub fn migrate_legacy_data_from(data_dir: &Path, candidates: &[PathBuf]) -> Option<PathBuf> {
    if data_dir.join("config.json").exists() {
        return None;
    }
    for legacy in candidates {
        if legacy == data_dir || !legacy.join("config.json").exists() {
            continue;
        }
        if std::fs::create_dir_all(data_dir).is_err() {
            return None;
        }
        // 先完整复制到临时暂存目录，全部成功后再逐个 rename（config.json 最后落盘，
        // 它存在即代表迁移完成）；任何文件复制失败都不会留下半套数据阻断下次重试。
        let staging = data_dir.join(format!(
            ".migrate-{}-{}",
            std::process::id(),
            now_ns()
        ));
        if std::fs::create_dir_all(&staging).is_err() {
            return None;
        }
        let mut ok = true;
        for name in ["config.json", "state.db", "state.db-wal", "state.db-shm"] {
            let src = legacy.join(name);
            if !src.exists() {
                continue;
            }
            if std::fs::copy(&src, staging.join(name)).is_err() {
                ok = false;
                break;
            }
        }
        if ok {
            // 先放台账和 WAL/SHM，最后放 config.json；目标已存在的文件不覆盖。
            for name in ["state.db", "state.db-wal", "state.db-shm", "config.json"] {
                let staged = staging.join(name);
                if !staged.exists() {
                    continue;
                }
                let dst = data_dir.join(name);
                if dst.exists() {
                    continue;
                }
                if std::fs::rename(&staged, &dst).is_err() {
                    ok = false;
                    break;
                }
            }
        }
        let _ = std::fs::remove_dir_all(&staging);
        if ok && data_dir.join("config.json").exists() {
            return Some(legacy.clone());
        }
    }
    None
}

/// 首次以程序目录为数据目录启动时，从 `%LOCALAPPDATA%\LanSync` /
/// `%PROGRAMDATA%\LanSync` 迁移旧配置与台账，避免升级后丢配对和文件夹列表。
pub fn migrate_legacy_data(data_dir: &Path) -> Option<PathBuf> {
    let candidates = [localappdata_dir(), programdata_dir()];
    migrate_legacy_data_from(data_dir, &candidates)
}

/// 系统目录下的可执行文件绝对路径（如 curl.exe / powershell.exe），
/// 避免服务/PATH 被篡改时从当前目录或用户可写目录加载同名程序。
pub fn system_tool(relative: &str, fallback: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let candidate = root.join("System32").join(relative);
    if candidate.is_file() {
        candidate
    } else {
        PathBuf::from(fallback)
    }
}

/// 路径是否位于当前用户可写目录（用户配置/临时目录/公共目录），用于拒绝从中安装系统服务。
pub fn is_user_writable_path(path: &Path) -> bool {
    let resolved = resolve_path(path).to_string_lossy().to_ascii_lowercase();
    for var in ["USERPROFILE", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP", "PUBLIC"] {
        let Ok(value) = std::env::var(var) else {
            continue;
        };
        let root = resolve_path(Path::new(&value))
            .to_string_lossy()
            .to_ascii_lowercase();
        if root.is_empty() {
            continue;
        }
        if resolved == root
            || resolved.starts_with(&format!("{root}\\"))
            || resolved.starts_with(&format!("{root}/"))
        {
            return true;
        }
    }
    false
}

/// 进程级单实例锁（沿用同一把 `lansync.lock`，多进程不会同时跑）。
pub struct InstanceLock {
    file: Option<fs::File>,
    path: PathBuf,
}

impl InstanceLock {
    pub fn new(path: PathBuf) -> Self {
        Self { file: None, path }
    }

    /// 尝试加锁；wait_seconds > 0 时在失败后重试（更新重启的交接窗口）。
    pub fn acquire(&mut self, wait_seconds: f64) -> bool {
        let deadline = now_secs() + wait_seconds.max(0.0);
        loop {
            if self.try_acquire() {
                return true;
            }
            if now_secs() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn try_acquire(&mut self) -> bool {
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)
        {
            Ok(f) => f,
            Err(_) => return false,
        };
        let mut file = file;
        // 文件为空时先写 1 字节，锁定第一个字节。
        if file.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            let _ = file.seek(SeekFrom::End(0));
            let _ = file.write_all(b"\0");
            let _ = file.flush();
        }
        let _ = file.seek(SeekFrom::Start(0));
        if !lock_file(&file) {
            return false;
        }
        self.file = Some(file);
        true
    }

    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            unlock_file(&file);
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(windows)]
fn lock_file(file: &fs::File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        ) != 0
    }
}

#[cfg(windows)]
fn unlock_file(file: &fs::File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    unsafe {
        UnlockFileEx(
            file.as_raw_handle() as HANDLE,
            0,
            1,
            0,
            &mut overlapped,
        );
    }
}

#[cfg(not(windows))]
fn lock_file(file: &fs::File) -> bool {
    use std::os::unix::io::AsRawFd;
    unsafe { libc_flock(file.as_raw_fd()) == 0 }
}

#[cfg(not(windows))]
fn unlock_file(file: &fs::File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        libc_flock_unlock(file.as_raw_fd());
    }
}

#[cfg(not(windows))]
unsafe fn libc_flock(_fd: i32) -> i32 {
    // 发布目标只有 Windows；非 Windows 仅保证编译（测试环境）。
    0
}

#[cfg(not(windows))]
unsafe fn libc_flock_unlock(_fd: i32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_name_is_readable() {
        let name = conflict_relpath("docs/报告.docx", "PC-A", Some(1_765_000_000.0));
        assert!(name.starts_with("docs/报告 (冲突副本 PC-A "));
        assert!(name.ends_with(").docx"));
    }

    #[test]
    fn conflict_key_recognizes_both_formats() {
        assert_eq!(
            conflict_key("a (冲突副本 PC 2026-01-01 000000).txt"),
            Some(("a".to_string(), ".txt".to_string()))
        );
        assert_eq!(
            conflict_key("a.sync-conflict-20260101-000000-PC.txt"),
            Some(("a".to_string(), ".txt".to_string()))
        );
        assert_eq!(conflict_key("a.txt"), None);
    }

    #[test]
    fn app_temp_name_matching_is_strict() {
        assert!(is_app_temp_name(".lansync-tmp-1234-deadbeef"));
        assert!(is_app_temp_name(".report.docx.lansync-tmp-99-0a1b2c3d"));
        assert!(!is_app_temp_name("report.lansync-tmp.docx"));
        assert!(!is_app_temp_name("backup.lansync-part1"));
        assert!(!is_app_temp_name("report.lansync-tmp-123-nothex!!"));
        assert!(!is_app_temp_name("report.lansync-tmp-123-deadbeef.docx"));
        assert!(!is_app_temp_name("report-lansync-tmp-123-deadbeef"));
    }

    #[test]
    fn cleanup_stale_temp_keeps_user_files() {
        let dir = crate::testutil::test_dir("cleanup-stale-temp");
        std::fs::create_dir_all(&dir).unwrap();
        let user = dir.join("report.lansync-tmp.docx");
        let own = dir.join(".lansync-tmp-1234-deadbeef");
        std::fs::write(&user, b"user").unwrap();
        std::fs::write(&own, b"tmp").unwrap();
        // 全部调旧，验证只删严格匹配的本程序临时文件。
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86400);
        for p in [&user, &own] {
            let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
            f.set_times(fs::FileTimes::new().set_modified(old)).unwrap();
        }
        let removed = cleanup_stale_temp(&dir, 24 * 3600);
        assert_eq!(removed, 1);
        assert!(user.exists());
        assert!(!own.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_rejects_reserved_names_with_extensions() {
        assert!(validate_windows_relpath("CON.txt").is_err());
        assert!(validate_windows_relpath("sub/NUL.log").is_err());
        assert!(validate_windows_relpath("COM1.tar.gz").is_err());
        assert!(validate_windows_relpath("console.txt").is_ok());
        assert!(validate_windows_relpath("COM10.txt").is_ok());
        let long = "😀".repeat(200); // 200 字符但 400 个 UTF-16 单元
        assert!(validate_windows_relpath(&long).is_err());
    }

    #[test]
    fn safe_join_rejects_traversal() {
        let root = std::env::temp_dir();
        assert!(safe_join(&root, "../x").is_err());
        assert!(safe_join(&root, r"C:\Windows\system32").is_err());
        assert!(safe_join(&root, "a/b.txt").is_ok());
    }

    #[test]
    fn windows_invalid_names_are_rejected() {
        assert!(validate_windows_relpath("CON").is_err());
        assert!(validate_windows_relpath("a.").is_err());
        assert!(validate_windows_relpath("a_b_vti_c").is_err());
        assert!(validate_windows_relpath("正常 文件.txt").is_ok());
    }

    #[test]
    fn bytes_format_matches_python() {
        assert_eq!(format_bytes(0.0), "0 B");
        assert_eq!(format_bytes(1536.0), "1.5 KB");
        assert_eq!(human_duration(Some(65.0)), "1m05s");
    }

    #[test]
    fn portable_data_dir_is_next_to_exe() {
        let dir = portable_data_dir();
        assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some("data"));
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap();
        assert_eq!(dir.parent(), Some(exe_dir.as_path()));
    }

    #[test]
    fn legacy_migration_failure_leaves_no_config_for_retry() {
        let root = crate::testutil::test_dir("legacy-migrate-fail");
        let legacy = root.join("legacy");
        let fresh = root.join("data");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("config.json"), b"{}").unwrap();
        // state.db 用目录模拟复制失败（锁定/IO 错误等价场景）。
        std::fs::create_dir_all(legacy.join("state.db")).unwrap();
        assert!(migrate_legacy_data_from(&fresh, &[legacy.clone()]).is_none());
        assert!(!fresh.join("config.json").exists(), "失败时不能留下 config.json 阻断重试");
        assert!(!fresh.join("state.db").exists());
        // 修复后再迁移应成功。
        std::fs::remove_dir_all(legacy.join("state.db")).unwrap();
        std::fs::write(legacy.join("state.db"), b"db").unwrap();
        assert_eq!(
            migrate_legacy_data_from(&fresh, &[legacy.clone()]).as_deref(),
            Some(legacy.as_path())
        );
        assert!(fresh.join("config.json").exists());
        assert!(fresh.join("state.db").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_data_is_copied_only_when_new_dir_empty() {
        let root = crate::testutil::test_dir("legacy-migrate");
        let legacy = root.join("legacy");
        let fresh = root.join("data");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("config.json"), b"{\"a\":1}").unwrap();
        std::fs::write(legacy.join("state.db"), b"db").unwrap();
        std::fs::write(legacy.join("state.db-wal"), b"wal").unwrap();
        let from = migrate_legacy_data_from(&fresh, &[legacy.clone()]);
        assert_eq!(from.as_deref(), Some(legacy.as_path()));
        assert!(fresh.join("config.json").exists());
        assert!(fresh.join("state.db").exists());
        assert!(fresh.join("state.db-wal").exists());
        // 已有配置时不再覆盖
        std::fs::write(fresh.join("config.json"), b"{\"b\":2}").unwrap();
        assert!(migrate_legacy_data_from(&fresh, &[legacy]).is_none());
        let text = std::fs::read_to_string(fresh.join("config.json")).unwrap();
        assert!(text.contains("\"b\""));
        let _ = std::fs::remove_dir_all(&root);
    }
}
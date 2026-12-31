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
    // 限制总长度与目录层级：Windows \\?\ 路径上限约 32,767 字符，但万层目录会在
    // 后续目录操作/重解析/工具遍历时引发栈溢出或系统限制异常；1024 个 UTF-16 单元、
    // 64 层目录对真实使用已非常宽裕。
    if relpath.encode_utf16().count() > 1024 {
        return Err("相对路径过长（超过 1024 字符）".to_string());
    }
    let normalized = relpath.replace('\\', "/");
    let mut depth = 0usize;
    for part in normalized.split('/') {
        if part.is_empty() {
            continue;
        }
        depth += 1;
        if depth > 64 {
            return Err("目录层级过深（超过 64 层）".to_string());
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
    let root_canon = match fs::canonicalize(&root_abs) {
        Ok(path) => path,
        // 共享根目录尚不存在：内部不可能存在符号链接逃逸，交给调用方按需创建。
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(clean_path(&joined)),
        Err(_) => root_abs.clone(),
    };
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

/// 截断到不超过 `max_units` 个 UTF-16 编码单元，且不切在字符中间。
fn truncate_utf16(text: &str, max_units: usize) -> &str {
    if text.encode_utf16().count() <= max_units {
        return text;
    }
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if units + width > max_units {
            break;
        }
        units += width;
        end = idx + ch.len_utf8();
    }
    &text[..end]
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
    let middle = format!(" (冲突副本 {tag} {})", dt.format("%Y-%m-%d %H%M%S"));
    // Windows 单段文件名上限 255 个 UTF-16 单元；这里留出撞名时追加 `-2`/`-3`
    // 的余量。原名过长时截短 stem（尽量保留扩展名），否则隔离改名会失败。
    const MAX_NAME_UNITS: usize = 240;
    let budget = MAX_NAME_UNITS.saturating_sub(middle.encode_utf16().count());
    let suffix_kept = truncate_utf16(suffix, budget).trim_end_matches(|c| c == ' ' || c == '.');
    let stem_budget = budget.saturating_sub(suffix_kept.encode_utf16().count());
    let stem_kept = truncate_utf16(stem, stem_budget).trim_end_matches(|c| c == ' ' || c == '.');
    let new_name = format!("{stem_kept}{middle}{suffix_kept}");
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let joined = parent.join(new_name);
    joined.to_string_lossy().replace('\\', "/")
}

fn new_conflict_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // 冲突副本名形如「原名 (冲突副本 设备 时间).ext」；同一时间戳撞名时
    // quarantine 会在后缀前追加 `-2`、`-3`…，这里要一并识别，否则这些
    // 副本不参与 max_conflicts 上限清理，上限会被悄悄突破。
    RE.get_or_init(|| Regex::new(r"^(.+?) \(冲突副本 .+?\)(?:-\d+)?(\.[^.]*)?$").expect("regex"))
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
    let mut candidates: Vec<(String, u32, SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        let matches = match conflict_key(&fname) {
            Some((kstem, ksuffix)) => {
                (kstem == stem && ksuffix == suffix)
                    // 超长文件名生成冲突副本时 stem 会被截短（预算是
                    // 240 - 冲突标记 - 后缀，随设备名/扩展名变化，不能写死阈值），
                    // 这时副本 stem 是原名 stem 的严格前缀。
                    || (ksuffix == suffix
                        && !kstem.is_empty()
                        && stem.starts_with(&kstem)
                        && stem.encode_utf16().count() > kstem.encode_utf16().count())
            }
            None => false,
        };
        if !matches {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let relpath = rel.to_string_lossy().replace('\\', "/");
        if !registered.contains(&relpath) {
            continue;
        }
        // 隔离改名会保留原文件的 CreationTime，不能按创建/修改时间排序；
        // 优先按冲突名里自带的「时间戳 + 撞名序号」判断新旧。
        let (ts, seq, fallback) = conflict_sort_key(&fname, &meta);
        candidates.push((ts, seq, fallback, relpath, path));
    }
    if candidates.len() as i64 <= max_conflicts {
        return Vec::new();
    }
    candidates.sort_by(|a, b| {
        (b.0.as_str(), b.1, b.2)
            .cmp(&(a.0.as_str(), a.1, a.2))
    });
    let mut removed = Vec::new();
    for (_, _, _, relpath, path) in candidates.iter().skip(max_conflicts as usize) {
        if fs::remove_file(path).is_ok() {
            removed.push(relpath.clone());
        }
    }
    removed
}

/// 从冲突副本文件名解析（时间戳, 撞名序号, 文件时间回退键）。
fn conflict_sort_key(fname: &str, meta: &fs::Metadata) -> (String, u32, SystemTime) {
    let mut ts = String::new();
    let mut seq = 1u32;
    if let Some(start) = fname.find(" (冲突副本 ") {
        let rest = &fname[start + " (冲突副本 ".len()..];
        if let Some(end) = rest.find(')') {
            let inner = &rest[..end];
            // 冲突名里的 `设备 年-月-日 时:分:秒`：取最后两段（日期+时间）拼成
            // 定宽 `YYYYMMDDHHMMSS`，跨天排序才不会只比较 HHMMSS。
            let mut tokens = inner.rsplit(' ');
            let time = tokens.next().unwrap_or("");
            let date = tokens.next().unwrap_or("");
            if !date.is_empty() && !time.is_empty() {
                ts = format!("{}{}", date.replace('-', ""), time);
            } else {
                ts = time.to_string();
            }
            let tail = &rest[end + 1..];
            if let Some(after_dash) = tail.strip_prefix('-') {
                let digits: String = after_dash
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(value) = digits.parse::<u32>() {
                    seq = value;
                }
            }
        }
    }
    let fallback = meta.created().or_else(|_| meta.modified()).unwrap_or(UNIX_EPOCH);
    (ts, seq, fallback)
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
/// 回收区、更新包、导出文件）都放在这里，不写到程序目录以外。
pub fn portable_data_dir() -> PathBuf {
    let base = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    base.join("data")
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

fn path_is_under_root(resolved: &str, root: &str) -> bool {
    !root.is_empty()
        && (resolved == root
            || resolved.starts_with(&format!("{root}\\"))
            || resolved.starts_with(&format!("{root}/")))
}

fn is_user_writable_in_roots(
    resolved_lower: &str,
    user_roots: &[String],
    programdata_root: Option<&str>,
) -> bool {
    if user_roots
        .iter()
        .any(|root| path_is_under_root(resolved_lower, root))
    {
        return true;
    }
    // `C:\ProgramData` 根目录本身任何普通用户都可创建子项（可预置恶意目录）；
    // 但其下的专属子目录（如 `C:\ProgramData\LanSync`）由管理员创建后是安全的，不能一刀切拒绝。
    if let Some(pd) = programdata_root {
        let pd = pd.trim_end_matches(['\\', '/']).to_ascii_lowercase();
        if !pd.is_empty() && resolved_lower == pd {
            return true;
        }
    }
    false
}

/// 路径是否位于当前用户可写目录（用户配置/临时目录/公共目录/ProgramData 根），用于拒绝从中安装系统服务。
pub fn is_user_writable_path(path: &Path) -> bool {
    let resolved = resolve_path(path).to_string_lossy().to_ascii_lowercase();
    let mut roots = Vec::new();
    for var in ["USERPROFILE", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP", "PUBLIC"] {
        let Ok(value) = std::env::var(var) else {
            continue;
        };
        if value.trim().is_empty() {
            continue;
        }
        let root = resolve_path(Path::new(&value))
            .to_string_lossy()
            .to_ascii_lowercase();
        if !root.is_empty() {
            roots.push(root);
        }
    }
    let pd_root = std::env::var("ProgramData")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| resolve_path(Path::new(&v)).to_string_lossy().to_ascii_lowercase());
    is_user_writable_in_roots(&resolved, &roots, pd_root.as_deref())
}

#[cfg(test)]
mod writable_path_tests {
    use super::{is_user_writable_in_roots, path_is_under_root};

    #[test]
    fn user_writable_rules_distinguish_programdata_root_from_lansync_subdir() {
        let roots = vec![r"c:\users\alice".to_string()];
        assert!(path_is_under_root(r"c:\users\alice\data", &roots[0]));
        assert!(!path_is_under_root(r"c:\users\alice2\data", &roots[0]), "相邻前缀目录不算子路径");
        assert!(is_user_writable_in_roots(
            r"c:\users\alice\lan-sync",
            &roots,
            Some(r"c:\programdata")
        ));
        assert!(is_user_writable_in_roots(
            r"c:\programdata",
            &roots,
            Some(r"c:\programdata")
        ));
        assert!(
            !is_user_writable_in_roots(
                r"c:\programdata\lansync",
                &roots,
                Some(r"c:\programdata")
            ),
            "C:\\ProgramData\\LanSync 是文档推荐的服务数据目录，不能被误拒"
        );
        assert!(!is_user_writable_in_roots(
            r"c:\program files\lansync\data",
            &roots,
            Some(r"c:\programdata")
        ));
    }
}

/// 进程级单实例锁（沿用同一把 `lansync.lock`，多进程不会同时跑）。
pub struct InstanceLock {
    file: Option<fs::File>,
    path: PathBuf,
    last_error: Option<String>,
}

impl InstanceLock {
    pub fn new(path: PathBuf) -> Self {
        Self {
            file: None,
            path,
            last_error: None,
        }
    }

    /// 最近一次加锁失败的原因；None 表示锁文件正常、失败是因为已有实例持锁。
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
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
            if let Err(err) = fs::create_dir_all(parent) {
                self.last_error = Some(format!("创建数据目录失败：{err}"));
                return false;
            }
        }
        let file = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)
        {
            Ok(f) => f,
            Err(err) => {
                // 锁文件打不开（权限不足/路径无效）不是“已有实例在运行”，
                // 必须把真实原因带回给用户，而不是静默退出码 0。
                self.last_error = Some(format!("打开锁文件失败：{err}"));
                return false;
            }
        };
        self.last_error = None;
        let mut file = file;
        // 文件为空时先写 1 字节，锁定第一个字节。
        if file.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            let _ = file.seek(SeekFrom::End(0));
            let _ = file.write_all(b"\0");
            let _ = file.flush();
        }
        let _ = file.seek(SeekFrom::Start(0));
        if !lock_file(&file) {
            // 文件能打开但加锁失败：另一个实例正持有锁。
            self.last_error = None;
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
    fn conflict_name_is_truncated_to_windows_limit() {
        let long_cn = format!("{}.txt", "超长文件名".repeat(40));
        let out = conflict_relpath(
            &format!("dir/{long_cn}"),
            "PC-A",
            Some(1_765_000_000.0),
        );
        let fname = out.rsplit('/').next().unwrap();
        assert!(
            fname.encode_utf16().count() <= 240,
            "冲突名超过预留上限：{}",
            fname.encode_utf16().count()
        );
        assert!(fname.contains(" (冲突副本 PC-A "));
        assert!(fname.ends_with(".txt"));
        assert!(validate_windows_relpath(&out).is_ok());

        let long_ascii = format!("{}.docx", "a".repeat(250));
        let out = conflict_relpath(&long_ascii, "PC-A", Some(1_765_000_000.0));
        let fname = out.rsplit('/').next().unwrap();
        assert!(fname.encode_utf16().count() <= 240);
        assert!(fname.ends_with(".docx"));
        assert!(conflict_key(fname).is_some());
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
    fn conflict_sort_key_keeps_date_and_seq() {
        let dir = crate::testutil::test_dir("conflict-sort-key");
        let a = dir.join("a (冲突副本 PC 2026-01-01 235959).txt");
        let b = dir.join("a (冲突副本 PC 2026-01-02 000001)-2.txt");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"b").unwrap();
        let (ts_a, seq_a, _) = conflict_sort_key(&a.to_string_lossy(), &fs::metadata(&a).unwrap());
        let (ts_b, seq_b, _) = conflict_sort_key(&b.to_string_lossy(), &fs::metadata(&b).unwrap());
        assert_eq!(ts_a, "20260101235959");
        assert_eq!(seq_a, 1);
        assert_eq!(ts_b, "20260102000001");
        assert_eq!(seq_b, 2);
        assert!(ts_b > ts_a, "跨天应比较完整日期时间，而不是只比 HHMMSS");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_conflicts_keeps_newest_across_days() {
        let dir = crate::testutil::test_dir("conflict-prune-days");
        let mut registered = std::collections::HashSet::new();
        for name in [
            "a (冲突副本 PC 2026-01-01 235959).txt",
            "a (冲突副本 PC 2026-01-02 000001).txt",
            "a (冲突副本 PC 2026-01-02 000002).txt",
            "a (冲突副本 PC 2026-01-02 000003).txt",
        ] {
            fs::write(dir.join(name), b"copy").unwrap();
            registered.insert(name.to_string());
        }
        let removed = prune_conflicts(&dir, "a.txt", 3, &registered);
        assert_eq!(
            removed,
            vec!["a (冲突副本 PC 2026-01-01 235959).txt".to_string()]
        );
        assert!(!dir.join("a (冲突副本 PC 2026-01-01 235959).txt").exists());
        assert!(dir.join("a (冲突副本 PC 2026-01-02 000003).txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_conflicts_matches_truncated_stem_without_fixed_threshold() {
        let dir = crate::testutil::test_dir("conflict-prune-truncated");
        // 210 个 UTF-16 单元的 stem 经 conflict_relpath 会被截短（预算随设备名/后缀变化），
        // 旧实现写死 `> 210` 会把这类已登记副本漏掉，导致冲突上限被绕过。
        let stem = "a".repeat(210);
        let original = format!("{stem}.txt");
        let mut registered = std::collections::HashSet::new();
        for ts in [1_767_000_000.0_f64, 1_767_000_100.0] {
            let rel = conflict_relpath(&original, "PC", Some(ts));
            let key = conflict_key(&rel).unwrap().0;
            assert!(key.encode_utf16().count() < stem.encode_utf16().count());
            let fname = rel.rsplit('/').next().unwrap().to_string();
            fs::write(dir.join(&fname), b"copy").unwrap();
            registered.insert(fname);
        }
        let removed = prune_conflicts(&dir, &original, 1, &registered);
        assert_eq!(removed.len(), 1, "截短 stem 的冲突副本应计入上限并被清理");
        assert_eq!(registered.len() - removed.len(), 1);
        let _ = fs::remove_dir_all(&dir);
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

}

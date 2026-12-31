//! 删除回收区：传播删除前先保留文件，默认 30 天内可人工恢复。
//!
//! 用户自己在资源管理器里删除的文件不经过这里，因为删除时内容已不在磁盘上。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::Local;
use serde::Serialize;

use crate::util::safe_join;

#[derive(Clone, Debug, Serialize)]
pub struct TrashEntry {
    pub folder_id: String,
    pub stamp: String,
    pub relpath: String,
    pub size: i64,
    /// 条目进入回收区的时间（stamp 目录的修改时间，秒）。
    pub deleted_at: f64,
}

pub struct Trash {
    root: PathBuf,
}

impl Trash {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("trash"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 把 src 移入 `trash/<folder>/<时间戳>/<相对路径>`，返回落点。
    /// 同卷优先 rename；跨卷/权限问题回退 copy + remove。
    pub fn move_to(&self, folder_id: &str, relpath: &str, src: &Path) -> Result<PathBuf, String> {
        let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
        // 先建好回收区根目录，再校验 folder_id 不能借 .. / 绝对路径 / 符号链接逃出回收区。
        fs::create_dir_all(&self.root).map_err(|e| e.to_string())?;
        let folder_dir = safe_join(&self.root, folder_id)?;
        // 同一秒内同名文件再次进入回收区时，另开一个带 -2/-3 后缀的时间戳目录，
        // 保留原始 relpath 不变：否则文件名变成 a-2.txt 后，list/restore 会把
        // 它恢复到错误的文件名 a-2.txt、清错墓碑，甚至与正常文件 a-2.txt 撞车。
        let mut stamp_name = stamp.clone();
        let mut counter = 2;
        let mut dest = safe_join(&folder_dir.join(&stamp_name), relpath)?;
        while dest.exists() || fs::symlink_metadata(&dest).is_ok() {
            stamp_name = format!("{stamp}-{counter}");
            counter += 1;
            dest = safe_join(&folder_dir.join(&stamp_name), relpath)?;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        move_file(src, &dest)?;
        Ok(dest)
    }

    /// 列出回收区条目（按删除时间倒序），供界面展示与恢复。
    pub fn list(&self) -> Vec<TrashEntry> {
        let mut out = Vec::new();
        if !self.root.exists() {
            return out;
        }
        let Ok(folders) = fs::read_dir(&self.root) else {
            return out;
        };
        for folder in folders.flatten() {
            if !is_real_dir(&folder.path()) {
                continue;
            }
            let folder_id = folder.file_name().to_string_lossy().into_owned();
            let Ok(stamps) = fs::read_dir(folder.path()) else {
                continue;
            };
            for stamp in stamps.flatten() {
                let stamp_path = stamp.path();
                if !is_real_dir(&stamp_path) {
                    continue;
                }
                let stamp_name = stamp.file_name().to_string_lossy().into_owned();
                // 优先从时间戳目录名解析删除时间（同一秒内多个条目一致）；
                // 目录 mtime 会因恢复/删除其中一条文件而被更新，不能作为条目时间。
                let deleted_at = stamp_time(&stamp_name).unwrap_or_else(|| {
                    stamp
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0)
                });
                let mut found = Vec::new();
                collect_files(&stamp_path, &stamp_path, &mut found);
                for relpath in found {
                    let full = stamp_path.join(&relpath);
                    let size = fs::metadata(&full).map(|m| m.len() as i64).unwrap_or(0);
                    out.push(TrashEntry {
                        folder_id: folder_id.clone(),
                        stamp: stamp_name.clone(),
                        relpath,
                        size,
                        deleted_at,
                    });
                }
            }
        }
        out.sort_by(|a, b| {
            b.deleted_at
                .partial_cmp(&a.deleted_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        out
    }

    /// 把回收区里的文件恢复到 `dest_root/<relpath>`。
    /// 恢复后把 mtime 刷成当前时间：同步端会把它当“删除之后的新版本”推给
    /// 对端，从而清掉对端的旧墓碑，而不是又被旧删除意图压回去。
    pub fn restore(
        &self,
        folder_id: &str,
        stamp: &str,
        relpath: &str,
        dest_root: &Path,
    ) -> Result<PathBuf, String> {
        if !valid_stamp(stamp) {
            return Err("回收区记录名不合法".to_string());
        }
        let stamp_dir = safe_join(&self.root, folder_id)?.join(stamp);
        let src = safe_join(&stamp_dir, relpath)?;
        if !src.is_file() {
            return Err("回收区里找不到这个文件".to_string());
        }
        let dest = safe_join(dest_root, relpath)?;
        if dest.exists() {
            return Err(format!(
                "目标位置已有同名文件，请先改名或移走：{}",
                dest.display()
            ));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // 只有完整落盘且源回收文件已删除后才算成功；跨卷 copy 失败或源删除失败
        // 都会回滚 dest，不会留下“文件已出现在目标处但墓碑没清、且永远无法重试”的状态。
        move_file(&src, &dest)?;
        if let Err(err) = refresh_mtime(&dest) {
            crate::logging::warn(
                "lansync.trash",
                &format!("恢复后刷新修改时间失败（{}）: {err}", dest.display()),
            );
        }
        // 时间戳目录空了就顺手清掉，避免界面里出现空条目。
        prune_empty_up(&src, &self.root);
        Ok(dest)
    }

    /// 永久删除回收区里的单个文件（不经过系统回收站）。
    pub fn delete_entry(&self, folder_id: &str, stamp: &str, relpath: &str) -> Result<(), String> {
        if !valid_stamp(stamp) {
            return Err("回收区记录名不合法".to_string());
        }
        let stamp_dir = safe_join(&self.root, folder_id)?.join(stamp);
        let target = safe_join(&stamp_dir, relpath)?;
        if !target.is_file() {
            return Err("回收区里找不到这个文件".to_string());
        }
        remove_file_force(&target).map_err(|e| e.to_string())?;
        prune_empty_up(&target, &self.root);
        Ok(())
    }

    /// 清空回收区，返回永久删除的文件数。
    pub fn clear(&self) -> usize {
        self.clear_with(None)
    }

    /// 带进度的清空：每删完一个时间戳目录就上报 (已删, 总数)，
    /// 让界面能显示「正在删除 x/y 个文件」而不是静默等待。
    pub fn clear_with(&self, on_progress: Option<&dyn Fn(usize, usize)>) -> usize {
        if !self.root.exists() {
            return 0;
        }
        let total = count_files(&self.root);
        let mut removed = 0;
        let Ok(folders) = fs::read_dir(&self.root) else {
            return 0;
        };
        for folder in folders.flatten() {
            let folder_path = folder.path();
            if !is_real_dir(&folder_path) {
                continue;
            }
            let Ok(stamps) = fs::read_dir(&folder_path) else {
                continue;
            };
            for stamp in stamps.flatten() {
                let stamp_path = stamp.path();
                if is_real_dir(&stamp_path) {
                    removed += clear_dir(&stamp_path);
                    if let Some(progress) = on_progress {
                        progress(removed, total);
                    }
                }
            }
            // 只调用非递归 remove_dir：非空目录不会被误删。
            let _ = fs::remove_dir(&folder_path);
        }
        removed
    }

    /// 删除超过 days 天的回收条目，返回清理的条目数。
    pub fn purge(&self, days: i64) -> usize {
        if days <= 0 || !self.root.exists() {
            return 0;
        }
        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs((days as u64) * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let cutoff_secs = cutoff
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mut removed = 0;
        let Ok(folders) = fs::read_dir(&self.root) else {
            return 0;
        };
        for folder in folders.flatten() {
            let path = folder.path();
            if !is_real_dir(&path) {
                continue;
            }
            if let Ok(stamps) = fs::read_dir(&path) {
                for stamp in stamps.flatten() {
                    let stamp_path = stamp.path();
                    if !is_real_dir(&stamp_path) {
                        continue;
                    }
                    let stamp_name = stamp.file_name().to_string_lossy().into_owned();
                    let old = match stamp_time(&stamp_name) {
                        Some(ts) => ts < cutoff_secs,
                        None => stamp
                            .metadata()
                            .and_then(|m| m.modified())
                            .map(|m| m < cutoff)
                            .unwrap_or(false),
                    };
                    if old && fs::remove_dir_all(&stamp_path).is_ok() {
                        removed += 1;
                    }
                }
            }
            let _ = fs::remove_dir(&path);
        }
        removed
    }
}

/// 解析回收区时间戳目录名 `YYYYMMDD-HHMMSS`（或冲突后缀 `-2`）为本地时间秒。
/// 带 `-N` 后缀表示同秒内更晚进入回收区的碰撞项：附加毫秒级小数偏移，
/// 使按 deleted_at 倒序列表中后删除的新版本排在先删除的旧版本前面，且两条 deleted_at 不撞同值。
fn stamp_time(stamp: &str) -> Option<f64> {
    let head = stamp.get(..15)?;
    let naive = chrono::NaiveDateTime::parse_from_str(head, "%Y%m%d-%H%M%S").ok()?;
    let local = naive.and_local_timezone(Local).single()?;
    let seq_offset_sec = if stamp.len() > 15 {
        let suffix = stamp.get(15..)?;
        let digits = suffix.strip_prefix('-')?;
        if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: f64 = digits.parse::<f64>().ok()?;
        (n - 1.0).max(0.0) * 0.001
    } else {
        0.0
    };
    Some(local.timestamp() as f64 + seq_offset_sec)
}

/// 刷新恢复文件的 mtime。只读文件不能以 write 模式打开，Windows 上用
/// FILE_WRITE_ATTRIBUTES 权限打开句柄后调用 SetFileTime。
fn refresh_mtime(path: &Path) -> std::io::Result<()> {
    let file = {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new().access_mode(0x0100).open(path)?
        }
        #[cfg(not(windows))]
        {
            fs::OpenOptions::new().write(true).open(path)?
        }
    };
    file.set_times(fs::FileTimes::new().set_modified(SystemTime::now()))
}

/// 自下而上删除空目录；只调用非递归 `remove_dir`，遇到非空或失败即停。
fn prune_empty_up(target: &Path, root: &Path) {
    let mut current = target.parent();
    while let Some(dir) = current {
        if !dir.starts_with(root) || dir == root {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| {
            meta.file_type().is_dir()
                && !meta.file_type().is_symlink()
                && !crate::scanner::is_reparse_point(&meta)
        })
        .unwrap_or(false)
}

/// 统计目录树里的文件数（只读、不跟随符号链接），用于清空回收区时给出百分比分母。
fn count_files(dir: &Path) -> usize {
    let mut stack = vec![dir.to_path_buf()];
    let mut count = 0;
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || crate::scanner::is_reparse_point(&meta) {
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(path);
            } else {
                count += 1;
            }
        }
    }
    count
}

/// 删除目录下所有文件并清掉空子目录，返回删除的文件数（不跟随符号链接/重解析点）。
fn clear_dir(dir: &Path) -> usize {
    // 后序迭代遍历（先收集子项再删文件、最后自底向上 remove_dir），不递归也不跟随重解析点。
    let mut stack: Vec<(PathBuf, bool)> = vec![(dir.to_path_buf(), false)];
    let mut removed = 0;
    while let Some((path, visited)) = stack.pop() {
        if visited {
            let _ = fs::remove_dir(&path);
            continue;
        }
        if path != dir && !is_real_dir(&path) {
            continue;
        }
        stack.push((path.clone(), true));
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            let Ok(meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            if meta.file_type().is_symlink() || crate::scanner::is_reparse_point(&meta) {
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push((child, false));
            } else if remove_file_force(&child).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// 同卷优先 rename；跨卷或只读文件回退 copy + remove。
/// copy 或删除源文件失败时会清掉目标副本并返回 Err，绝不留下半截文件/幽灵副本。
fn move_file(src: &Path, dest: &Path) -> Result<(), String> {
    match fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(rename_err) => copy_remove(src, dest).map_err(|copy_err| {
            format!("移动文件失败（rename: {rename_err}；copy: {copy_err}）")
        }),
    }
}

fn copy_remove(src: &Path, dest: &Path) -> Result<(), String> {
    if let Err(err) = fs::copy(src, dest) {
        let _ = remove_file_force(dest);
        return Err(err.to_string());
    }
    if let Err(err) = remove_file_force(src) {
        let _ = remove_file_force(dest);
        return Err(format!("删除源文件失败（已回滚目标副本）：{err}"));
    }
    Ok(())
}

/// Windows 下只读文件 `remove_file` 会报 Access Denied：先清只读属性再重试一次。
/// （本函数目的就是删除文件，清只读属性是有意为之，不是误改权限。）
#[allow(clippy::permissions_set_readonly_false)]
fn remove_file_force(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if let Ok(meta) = fs::metadata(path) {
                let mut perm = meta.permissions();
                if perm.readonly() {
                    perm.set_readonly(false);
                    let _ = fs::set_permissions(path, perm);
                }
            }
            fs::remove_file(path).map_err(|_| first_err)
        }
    }
}

fn collect_files(base: &Path, dir: &Path, out: &mut Vec<String>) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || crate::scanner::is_reparse_point(&meta) {
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if meta.file_type().is_file() {
                let Ok(rel) = path.strip_prefix(base) else {
                    continue;
                };
                let rel = rel
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                if !rel.is_empty() {
                    out.push(rel);
                }
            }
        }
    }
}

/// 回收区时间戳目录名校验：标准 `YYYYMMDD-HHMMSS` 或同秒冲突目录 `YYYYMMDD-HHMMSS-N`。
fn valid_stamp(stamp: &str) -> bool {
    let bytes = stamp.as_bytes();
    if bytes.len() < 15 || bytes[8] != b'-' {
        return false;
    }
    if !bytes[..15]
        .iter()
        .enumerate()
        .all(|(idx, byte)| idx == 8 || byte.is_ascii_digit())
    {
        return false;
    }
    if bytes.len() == 15 {
        return true;
    }
    // 后缀必须是 -<1..=6 位数字>
    bytes.len() >= 17
        && bytes.len() <= 22
        && bytes[15] == b'-'
        && bytes[16..].iter().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_rejects_escaping_folder_id() {
        let dir = crate::testutil::test_dir("trash-folder-id");
        let src = dir.join("shared").join("a.txt");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"hello").unwrap();
        let trash = Trash::new(&dir.join("data"));
        assert!(trash.move_to(r"..\..\evil", "a.txt", &src).is_err());
        assert!(trash.move_to(r"C:\evil", "a.txt", &src).is_err());
        assert!(src.exists(), "拒绝后源文件不能被移动");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_preserves_content_and_removes_source() {
        let dir = crate::testutil::test_dir("trash-move");
        let src = dir.join("shared").join("a.txt");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"hello").unwrap();
        let trash = Trash::new(&dir.join("data"));
        let dest = trash.move_to("folder", "sub/a.txt", &src).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"hello");
        assert!(!src.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_handles_existing_name() {
        let dir = crate::testutil::test_dir("trash-unique");
        let shared = dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        let trash = Trash::new(&dir.join("data"));
        let a = shared.join("a.txt");
        fs::write(&a, b"1").unwrap();
        let first = trash.move_to("f", "a.txt", &a).unwrap();
        // 共享目录里本来就有一个无关的正常文件 a-2.txt，不应阻挡恢复第二条 a.txt。
        fs::write(shared.join("a-2.txt"), b"unrelated").unwrap();
        fs::write(&a, b"2").unwrap();
        let second = trash.move_to("f", "a.txt", &a).unwrap();
        assert_ne!(first, second);
        let rows = trash.list();
        assert_eq!(rows.len(), 2, "两条同名记录都应在回收区列出");
        assert!(
            rows.iter().all(|r| r.relpath == "a.txt" && r.stamp.starts_with("2")),
            "回收记录必须保留原始 relpath=a.txt，不能被改成 a-2.txt：{:?}",
            rows.iter().map(|r| (&r.stamp, &r.relpath)).collect::<Vec<_>>()
        );
        // 恢复第二条（内容是 b"2"）到它的原始名字 a.txt，时间戳目录同时清空移除。
        let second_stamp = second
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        let second_row = rows
            .iter()
            .find(|r| r.stamp == second_stamp)
            .expect("第二条记录应有独立时间戳目录")
            .clone();
        let restored = trash
            .restore("f", &second_row.stamp, &second_row.relpath, &shared)
            .unwrap();
        assert_eq!(restored, shared.join("a.txt"));
        assert_eq!(fs::read(&restored).unwrap(), b"2");
        assert_eq!(fs::read(shared.join("a-2.txt")).unwrap(), b"unrelated");
        assert_eq!(trash.list().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_copy_remove_handles_readonly_and_rolls_back_on_locked_source() {
        let dir = crate::testutil::test_dir("trash-copy-remove");
        fs::create_dir_all(&dir).unwrap();
        // 1) 只读源文件：copy 会复制只读属性，删除源前需清只读属性才能成功移走。
        let ro_src = dir.join("ro.txt");
        fs::write(&ro_src, b"readonly-body").unwrap();
        let mut perm = fs::metadata(&ro_src).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&ro_src, perm).unwrap();
        let ro_dst = dir.join("ro-dst.txt");
        copy_remove(&ro_src, &ro_dst).unwrap();
        assert_eq!(fs::read(&ro_dst).unwrap(), b"readonly-body");
        assert!(!ro_src.exists(), "只读源文件也应被移走");
        assert!(remove_file_force(&ro_dst).is_ok());

        // 2) 源文件被不带 FILE_SHARE_DELETE 的句柄占用（显式指定 share_mode 不含删除共享）：
        //    必须返回 Err 且清理已复制的 dest，不能留下半截/幽灵副本。
        let locked_src = dir.join("locked.txt");
        fs::write(&locked_src, b"locked-body").unwrap();
        #[cfg(windows)]
        let guard = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 0x1;
            const FILE_SHARE_WRITE: u32 = 0x2;
            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&locked_src)
                .unwrap()
        };
        #[cfg(not(windows))]
        let guard = fs::OpenOptions::new().read(true).open(&locked_src).unwrap();
        let locked_dst = dir.join("locked-dst.txt");
        let res = copy_remove(&locked_src, &locked_dst);
        drop(guard);
        if cfg!(windows) {
            assert!(res.is_err(), "源句柄未释放删除权限时应失败");
            assert!(!locked_dst.exists(), "失败时必须回滚已复制的目标文件");
        }
        assert!(locked_src.exists(), "源文件始终保留未被误删");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn suffix_stamp_is_valid_and_orders_newer_first() {
        assert!(valid_stamp("20261231-123045"));
        assert!(valid_stamp("20261231-123045-2"));
        assert!(!valid_stamp("20261231-123045-"));
        assert!(!valid_stamp("20261231-123045-ab"));
        assert!(!valid_stamp("../escape"));
        let t1 = stamp_time("20261231-123045").unwrap();
        let t2 = stamp_time("20261231-123045-2").unwrap();
        assert!(t2 > t1, "-2 后缀表示同秒内更晚删除，排序时间必须晚于无后缀项");
        assert_eq!(t1 as i64, t2 as i64, "整秒删除时间仍相同，不影响按天过期清理");
    }

    #[test]
    fn purge_only_removes_old_stamps() {
        let dir = crate::testutil::test_dir("trash-purge");
        let trash = Trash::new(&dir);
        let old = trash.root().join("f").join("20200101-000000");
        let new = trash.root().join("f").join("20990101-000000");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        fs::write(old.join("a"), b"x").unwrap();
        fs::write(new.join("b"), b"y").unwrap();
        // 把 old 的目录时间改到 40 天前（目录句柄需要 backup semantics）。
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use std::os::windows::io::FromRawHandle;
            use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
            use windows_sys::Win32::Storage::FileSystem::{
                CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, OPEN_EXISTING,
            };
            let wide: Vec<u16> = old.as_os_str().encode_wide().chain(Some(0)).collect();
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    FILE_WRITE_ATTRIBUTES,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    std::ptr::null_mut(),
                )
            };
            assert_ne!(handle, INVALID_HANDLE_VALUE);
            let file = unsafe { fs::File::from_raw_handle(handle) };
            let when = SystemTime::now() - Duration::from_secs(40 * 86_400);
            file.set_times(fs::FileTimes::new().set_modified(when)).unwrap();
        }
        let removed = trash.purge(30);
        assert_eq!(removed, 1);
        assert!(!old.exists());
        assert!(new.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_and_restore_brings_file_back_with_fresh_mtime() {
        let dir = crate::testutil::test_dir("trash-restore");
        let shared = dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        let src = shared.join("报告.docx");
        fs::write(&src, b"hello").unwrap();
        let trash = Trash::new(&dir.join("data"));
        trash.move_to("folder", "报告.docx", &src).unwrap();
        assert!(!src.exists());

        let rows = trash.list();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].folder_id, "folder");
        assert_eq!(rows[0].relpath, "报告.docx");
        assert_eq!(rows[0].size, 5);

        let before = SystemTime::now() - Duration::from_secs(60);
        let dest = trash
            .restore("folder", &rows[0].stamp, "报告.docx", &shared)
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"hello");
        let mtime = fs::metadata(&dest).unwrap().modified().unwrap();
        assert!(mtime >= before, "恢复后 mtime 应刷新为当前时间");
        assert!(trash.list().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_refuses_to_overwrite_existing_file() {
        let dir = crate::testutil::test_dir("trash-restore-conflict");
        let shared = dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        let src = shared.join("a.txt");
        fs::write(&src, b"old").unwrap();
        let trash = Trash::new(&dir.join("data"));
        trash.move_to("f", "a.txt", &src).unwrap();
        fs::write(&src, b"new").unwrap();
        let rows = trash.list();
        assert!(trash.restore("f", &rows[0].stamp, "a.txt", &shared).is_err());
        assert_eq!(fs::read(&src).unwrap(), b"new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_rejects_path_traversal_and_bad_stamp() {
        let dir = crate::testutil::test_dir("trash-restore-bad");
        let shared = dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        let trash = Trash::new(&dir.join("data"));
        fs::create_dir_all(trash.root().join("f").join("20260101-000000")).unwrap();
        assert!(trash
            .restore("f", "../../x", "a.txt", &shared)
            .is_err());
        assert!(trash
            .restore("f", "20260101-000000", "../outside.txt", &shared)
            .is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_entry_removes_only_selected_and_rejects_bad_input() {
        let dir = crate::testutil::test_dir("trash-delete-entry");
        let shared = dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        let trash = Trash::new(&dir.join("data"));
        for name in ["a.txt", "sub/b.txt"] {
            let src = shared.join(name);
            fs::create_dir_all(src.parent().unwrap()).unwrap();
            fs::write(&src, name.as_bytes()).unwrap();
            trash.move_to("f", name, &src).unwrap();
        }
        let rows = trash.list();
        let a = rows.iter().find(|r| r.relpath == "a.txt").unwrap();
        let b = rows.iter().find(|r| r.relpath == "sub/b.txt").unwrap();
        trash
            .delete_entry(&a.folder_id, &a.stamp, &a.relpath)
            .unwrap();
        assert!(trash.list().iter().all(|r| r.relpath != "a.txt"));
        assert!(trash.list().iter().any(|r| r.relpath == "sub/b.txt"));
        assert!(trash.delete_entry("f", "bad-stamp", "a.txt").is_err());
        assert!(trash.delete_entry("f", &b.stamp, "../escape.txt").is_err());
        assert!(trash.delete_entry("f", &b.stamp, "missing.txt").is_err());
        // 删掉最后一个文件后，空的 stamp/folder 目录也被剪掉。
        trash
            .delete_entry(&b.folder_id, &b.stamp, &b.relpath)
            .unwrap();
        assert!(trash.list().is_empty());
        assert!(!trash.root().join("f").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_removes_all_entries_and_counts_files() {
        let dir = crate::testutil::test_dir("trash-clear");
        let shared = dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        let trash = Trash::new(&dir.join("data"));
        for (folder, name) in [("f1", "a.txt"), ("f1", "sub/b.txt"), ("f2", "c.txt")] {
            let src = shared.join(name);
            fs::create_dir_all(src.parent().unwrap()).unwrap();
            fs::write(&src, b"x").unwrap();
            trash.move_to(folder, name, &src).unwrap();
        }
        assert!(trash.clear() >= 3);
        assert!(trash.list().is_empty());
        assert_eq!(trash.clear(), 0);
        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn fix_collision_orders_newest_first_and_restores_latest() {
        let dir = crate::testutil::test_dir("trash-order");
        let trash = Trash::new(&dir.join("data"));
        let src_a = dir.join("src-a.txt");
        let src_b = dir.join("src-b.txt");
        let mut ok = false;
        for _ in 0..10 {
            let _ = trash.clear();
            fs::write(&src_a, b"V1_OLD").unwrap();
            fs::write(&src_b, b"V2_NEW").unwrap();
            let sec = chrono::Local::now().timestamp();
            while chrono::Local::now().timestamp() == sec {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let a = trash.move_to("f1", "a.txt", &src_a).unwrap();
            let b = trash.move_to("f1", "a.txt", &src_b).unwrap();
            let sa = a.parent().unwrap().file_name().unwrap().to_string_lossy().to_string();
            let sb = b.parent().unwrap().file_name().unwrap().to_string_lossy().to_string();
            if sb.starts_with(&(sa + "-")) { ok = true; break; }
        }
        assert!(ok, "应构造出同秒 -2 碰撞");
        let rows: Vec<_> = trash.list().into_iter().filter(|e| e.relpath == "a.txt").collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].deleted_at > rows[1].deleted_at, "列表首条应是后删除的新版本");
        assert!(rows[0].stamp.len() > 15, "首条应是带 -2 后缀的新目录");
        let dest = dir.join("restore");
        fs::create_dir_all(&dest).unwrap();
        let out = trash.restore("f1", &rows[0].stamp, "a.txt", &dest).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"V2_NEW", "恢复列表第一条应得到最新版本 V2");
        let _ = fs::remove_dir_all(&dir);
    }

}

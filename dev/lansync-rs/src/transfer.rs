//! 落盘原语：原子写、冲突改名、mtime 保留。
//!
//! 不变量：任何时刻目标路径要么是旧文件、要么是完整的新文件，绝不会出现
//! “半个文件”——这是同步软件最低限度的正确性要求。

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::util::{atomic_replace_retry, conflict_relpath, safe_join};

pub struct AtomicWriter {
    dest: PathBuf,
    tmp: PathBuf,
    file: Option<fs::File>,
    written: u64,
    closed: bool,
}

impl AtomicWriter {
    pub fn new(dest: &Path) -> io::Result<Self> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let token = hex::encode(crate::identity::random_bytes(4));
        // 临时文件名不拼接原文件名：接近 255 字符的长文件名 + 冲突后缀也不会超限。
        let tmp = dest
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!(".lansync-tmp-{}-{token}", std::process::id()));
        let file = fs::File::create(&tmp)?;
        Ok(Self {
            dest: dest.to_path_buf(),
            tmp,
            file: Some(file),
            written: 0,
            closed: false,
        })
    }

    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::other("writer already closed"));
        }
        let file = self.file.as_mut().expect("open");
        file.write_all(data)?;
        self.written += data.len() as u64;
        Ok(())
    }

    pub fn bytes_written(&self) -> u64 {
        self.written
    }

    pub fn abort(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if let Some(mut file) = self.file.take() {
            let _ = file.flush();
        }
        let _ = fs::remove_file(&self.tmp);
    }

    pub fn commit(&mut self, mtime_ns: Option<i64>) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::other("writer already closed"));
        }
        self.closed = true;
        let result = (|| -> io::Result<()> {
            if let Some(mut file) = self.file.take() {
                file.flush()?;
                file.sync_all()?;
            }
            // 先在临时文件上设置 mtime，再原子替换目标：替换前失败不会破坏原目标。
            if let Some(ns) = mtime_ns {
                set_mtime_ns(&self.tmp, ns)?;
            }
            atomic_replace_retry(&self.tmp, &self.dest, 5)?;
            Ok(())
        })();
        if result.is_err() {
            // flush/sync/设置时间失败同样要清掉临时文件；先丢弃文件句柄再删除。
            drop(self.file.take());
            let _ = fs::remove_file(&self.tmp);
        }
        result
    }
}

impl Drop for AtomicWriter {
    fn drop(&mut self) {
        if !self.closed {
            self.abort();
        }
    }
}

pub fn set_mtime_ns(path: &Path, ns: i64) -> io::Result<()> {
    let mtime = if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_nanos(ns.unsigned_abs()))
            .unwrap_or(UNIX_EPOCH)
    };
    let file = fs::OpenOptions::new().write(true).open(path)?;
    file.set_times(fs::FileTimes::new().set_modified(mtime))
}

/// 把将被覆盖的本地文件改名为冲突副本，绝不静默丢弃用户数据。
///
/// 返回冲突副本相对 root 的路径；dest 不存在时返回 None。
pub fn quarantine_existing(
    dest: &Path,
    root: &Path,
    device_name: &str,
) -> Result<Option<String>, String> {
    quarantine_existing_at(dest, root, device_name, None)
}

/// 同 `quarantine_existing`，但可指定冲突名里的时间戳（测试用；生产传 None）。
pub fn quarantine_existing_at(
    dest: &Path,
    root: &Path,
    device_name: &str,
    when: Option<f64>,
) -> Result<Option<String>, String> {
    if !dest.exists() {
        return Ok(None);
    }
    let rel = dest
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .map_err(|_| "目标路径不在共享根内，拒绝隔离".to_string())?;
    let mut candidate = conflict_relpath(&rel, device_name, when);
    let mut target = safe_join(root, &candidate)?;
    let mut counter = 2;
    while target.exists() {
        let path = Path::new(&candidate);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (stem, suffix) = split_name_suffix(&name);
        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        candidate = parent
            .join(format!("{stem}-{counter}{suffix}"))
            .to_string_lossy()
            .replace('\\', "/");
        target = safe_join(root, &candidate)?;
        counter += 1;
    }
    atomic_replace_retry(dest, &target, 5).map_err(|e| e.to_string())?;
    Ok(Some(candidate))
}

fn split_name_suffix(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

/// 计算文件 mtime（纳秒）与大小，供扫描/落盘复核。
pub fn stat_ns(path: &Path) -> io::Result<(i64, i64)> {
    let meta = fs::metadata(path)?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    Ok((meta.len() as i64, mtime_ns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hashing::hash_bytes;
    use crate::util::conflict_key;

    #[test]
    fn atomic_write_and_mtime() {
        let dir = crate::testutil::test_dir("transfer-atomic");
        let dest = dir.join("a.txt");
        let mut writer = AtomicWriter::new(&dest).unwrap();
        writer.write(b"hello ").unwrap();
        writer.write(b"world").unwrap();
        writer.commit(Some(1_700_000_000_000_000_000)).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"hello world");
        let (_, mtime) = stat_ns(&dest).unwrap();
        assert_eq!(mtime, 1_700_000_000_000_000_000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn abort_leaves_no_file() {
        let dir = crate::testutil::test_dir("transfer-abort");
        let dest = dir.join("a.txt");
        let mut writer = AtomicWriter::new(&dest).unwrap();
        writer.write(b"partial").unwrap();
        writer.abort();
        assert!(!dest.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quarantine_preserves_content_and_is_unique() {
        let dir = crate::testutil::test_dir("transfer-quarantine");
        let dest = dir.join("a.txt");
        // 固定时间戳：两次调用必须撞同一文件名，才能验证 -2 去重逻辑。
        let when = Some(1_700_000_000.0);
        fs::write(&dest, b"local").unwrap();
        let first = quarantine_existing_at(&dest, &dir, "PC-A", when)
            .unwrap()
            .unwrap();
        assert!(first.contains("冲突副本"));
        assert!(!dest.exists());
        fs::write(&dest, b"local2").unwrap();
        let second = quarantine_existing_at(&dest, &dir, "PC-A", when)
            .unwrap()
            .unwrap();
        assert_ne!(first, second);
        assert!(second.contains("-2"));
        assert_eq!(fs::read(dir.join(&first)).unwrap(), b"local");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quarantine_returns_none_when_missing() {
        let dir = crate::testutil::test_dir("transfer-missing");
        assert!(quarantine_existing(&dir.join("nope"), &dir, "PC")
            .unwrap()
            .is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflict_names_keep_extension() {
        let name = crate::util::conflict_relpath("a/b.tar.gz", "PC", Some(1_700_000_000.0));
        assert!(name.ends_with(".gz"));
        assert!(name.starts_with("a/b.tar (冲突副本 PC "));
        let key = conflict_key(Path::new(&name).file_name().unwrap().to_str().unwrap());
        assert_eq!(key, Some(("b.tar".to_string(), ".gz".to_string())));
    }

    #[test]
    fn hash_of_written_file_matches_bytes() {
        let dir = crate::testutil::test_dir("transfer-hash");
        let dest = dir.join("a.bin");
        let payload = vec![7u8; 4096];
        let mut writer = AtomicWriter::new(&dest).unwrap();
        writer.write(&payload).unwrap();
        writer.commit(None).unwrap();
        assert_eq!(hash_bytes(&fs::read(&dest).unwrap()), hash_bytes(&payload));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_conflicts_keeps_limit_and_only_registered_copies() {
        let dir = crate::testutil::test_dir("transfer-prune");
        fs::write(dir.join("a.txt"), b"original").unwrap();
        let mut registered = std::collections::HashSet::new();
        for index in 0..12 {
            let name = format!("a (冲突副本 PC 2026-01-01 0000{index:02}).txt");
            fs::write(dir.join(&name), format!("copy-{index}")).unwrap();
            registered.insert(name);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // 旧命名也计入上限。
        let legacy = "a.sync-conflict-20260101-000000-PC.txt".to_string();
        fs::write(dir.join(&legacy), b"legacy").unwrap();
        registered.insert(legacy);
        std::thread::sleep(std::time::Duration::from_millis(5));
        // 用户自己创建的、恰好符合冲突副本命名的文件没有登记，绝不能被清理。
        let user_file = "a (冲突副本 用户自己 2026-01-01 000000).txt";
        fs::write(dir.join(user_file), b"user-owned").unwrap();
        let removed = crate::util::prune_conflicts(&dir, "a.txt", 10, &registered);
        assert_eq!(removed.len(), 3);
        assert!(dir.join("a.txt").exists(), "原文件绝不能删");
        assert!(dir.join(user_file).exists(), "未登记的冲突副本绝不能删");
        let left = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| registered.contains(&e.file_name().to_string_lossy().into_owned()))
            .count();
        assert_eq!(left, 10);
        let _ = fs::remove_dir_all(&dir);
    }
}
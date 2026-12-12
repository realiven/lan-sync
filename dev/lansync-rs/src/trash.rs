//! 删除回收区：传播删除前先保留文件，默认 30 天内可人工恢复。
//!
//! 用户自己在资源管理器里删除的文件不经过这里，因为删除时内容已不在磁盘上。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::Local;

use crate::util::safe_join;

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
        let base = self.root.join(folder_id).join(stamp);
        // 先建好回收区根目录：safe_join 需要根存在，才能确认路径没有借符号链接逃逸。
        fs::create_dir_all(&base).map_err(|e| e.to_string())?;
        let mut dest = safe_join(&base, relpath)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut counter = 2;
        while dest.exists() {
            let name = dest
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (stem, suffix) = split_name_suffix(&name);
            dest = dest.with_file_name(format!("{stem}-{counter}{suffix}"));
            counter += 1;
        }
        match fs::rename(src, &dest) {
            Ok(()) => Ok(dest),
            Err(_) => {
                fs::copy(src, &dest).map_err(|e| e.to_string())?;
                fs::remove_file(src).map_err(|e| e.to_string())?;
                Ok(dest)
            }
        }
    }

    /// 删除超过 days 天的回收条目，返回清理的条目数。
    pub fn purge(&self, days: i64) -> usize {
        if days <= 0 || !self.root.exists() {
            return 0;
        }
        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs((days as u64) * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut removed = 0;
        let Ok(folders) = fs::read_dir(&self.root) else {
            return 0;
        };
        for folder in folders.flatten() {
            let path = folder.path();
            if !path.is_dir() {
                continue;
            }
            if let Ok(stamps) = fs::read_dir(&path) {
                for stamp in stamps.flatten() {
                    let stamp_path = stamp.path();
                    if !stamp_path.is_dir() {
                        continue;
                    }
                    let old = stamp
                        .metadata()
                        .and_then(|m| m.modified())
                        .map(|m| m < cutoff)
                        .unwrap_or(false);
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

fn split_name_suffix(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        fs::write(&a, b"2").unwrap();
        let second = trash.move_to("f", "a.txt", &a).unwrap();
        assert_ne!(first, second);
        assert!(second.to_string_lossy().contains("-2"));
        let _ = fs::remove_dir_all(&dir);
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
}
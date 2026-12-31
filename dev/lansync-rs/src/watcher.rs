//! 事件驱动文件监听：ReadDirectoryChangesW 重叠 I/O。
//!
//! 只负责「检测到变化就唤醒扫描循环」，不参与同步裁决；删除判定仍走两轮扫描。
//! 监听失败（网络盘/权限/缓冲区溢出）时自动回退到扫描循环的兜底轮询。
//!
//! 2.0 M1：单线程用 `WaitForMultipleObjects` 管理全部共享文件夹，
//! 不按文件夹创建线程；空闲时阻塞在等待上，CPU 为 0。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::orchestrator::Wake;

/// 事件防抖：最后一次变化后静默 300ms 再唤醒扫描，避免复制大文件时抖动。
pub const DEBOUNCE: Duration = Duration::from_millis(300);
/// 文件夹列表刷新周期（运行时添加/移除/改路径共享文件夹后自动跟随）。
const REFRESH_EVERY: Duration = Duration::from_secs(2);
/// 最多同时监听的文件夹数（`WaitForMultipleObjects` 上限 64）。
const MAX_WATCH: usize = 60;

pub struct WatchTarget {
    pub id: String,
    pub path: PathBuf,
}

/// 距最后一次变化是否已经过了防抖时间。
pub fn debounce_ready(last_change: Instant, now: Instant) -> bool {
    now.duration_since(last_change) >= DEBOUNCE
}

/// 启动监听线程。`snapshot` 返回当前应监听的文件夹（按配置实时读取）。
pub fn spawn<F>(snapshot: F, wake: Arc<Wake>, stop: Arc<AtomicBool>) -> JoinHandle<()>
where
    F: Fn() -> Vec<WatchTarget> + Send + 'static,
{
    std::thread::Builder::new()
        .name("lansync-watch".into())
        .spawn(move || run(snapshot, wake, stop))
        .expect("spawn watcher thread")
}

#[cfg(not(windows))]
fn run<F>(_snapshot: F, wake: Arc<Wake>, stop: Arc<AtomicBool>)
where
    F: Fn() -> Vec<WatchTarget>,
{
    // 非 Windows 平台：由扫描循环兜底轮询，这里只等停机。
    while !stop.load(Ordering::SeqCst) && !wake.is_cancelled() {
        wake.wait(Duration::from_millis(250));
    }
}

#[cfg(windows)]
fn run<F>(snapshot: F, wake: Arc<Wake>, stop: Arc<AtomicBool>)
where
    F: Fn() -> Vec<WatchTarget>,
{
    imp::run(snapshot, wake, stop);
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::collections::HashSet;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, ResetEvent, WaitForMultipleObjects, WaitForSingleObject,
    };

    const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_SIZE;
    /// 16 KB 缓冲，用 u64 保证 8 字节对齐。
    const BUFFER_WORDS: usize = 2048;
    const BUFFER_BYTES: u32 = (BUFFER_WORDS * 8) as u32;
    const ERROR_NOTIFY_ENUM_DIR: u32 = 1022;

    struct Watch {
        id: String,
        path: PathBuf,
        handle: HANDLE,
        event: HANDLE,
        overlapped: Box<OVERLAPPED>,
        buffer: Vec<u64>,
    }

    /// 把路径转成 CreateFileW 用的宽字符串；绝对路径加 `\\?\` 前缀以支持长路径。
    pub(super) fn wide_path(path: &Path) -> Vec<u16> {
        // `\\?\` 前缀只接受反斜杠；配置里的路径可能用 `/`（跨平台书写），先统一。
        let raw = path.to_string_lossy().replace('/', "\\");
        let text = if raw.starts_with(r"\\?\") {
            raw
        } else if raw.starts_with(r"\\") {
            format!(r"\\?\UNC\{}", raw.trim_start_matches('\\'))
        } else if raw.as_bytes().get(1) == Some(&b':') {
            format!(r"\\?\{}", raw)
        } else {
            raw
        };
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open(path: &Path) -> Option<Watch> {
        let wide = wide_path(path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            unsafe { CloseHandle(handle) };
            return None;
        }
        let mut overlapped: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        overlapped.hEvent = event;
        let buffer = vec![0u64; BUFFER_WORDS];
        let mut watch = Watch {
            id: String::new(),
            path: path.to_path_buf(),
            handle,
            event,
            overlapped,
            buffer,
        };
        if !arm(&mut watch) {
            close(watch);
            return None;
        }
        Some(watch)
    }

    fn arm(watch: &mut Watch) -> bool {
        unsafe { ResetEvent(watch.event) };
        let mut transferred = 0u32;
        let ok = unsafe {
            ReadDirectoryChangesW(
                watch.handle,
                watch.buffer.as_mut_ptr() as *mut core::ffi::c_void,
                BUFFER_BYTES,
                1,
                FILTER,
                &mut transferred,
                watch.overlapped.as_mut(),
                None,
            )
        };
        ok != 0
    }

    fn close(watch: Watch) {
        unsafe {
            // 先取消并等待重叠 I/O 真正完成，再关闭句柄/释放 OVERLAPPED 与缓冲区，
            // 避免内核仍在写已释放内存。
            if CancelIoEx(watch.handle, watch.overlapped.as_ref()) != 0 {
                WaitForSingleObject(watch.event, 2000);
                let mut transferred = 0u32;
                let _ = GetOverlappedResult(
                    watch.handle,
                    watch.overlapped.as_ref(),
                    &mut transferred,
                    0,
                );
            }
            CloseHandle(watch.handle);
            CloseHandle(watch.event);
        }
    }

    fn refresh(
        snapshot: &dyn Fn() -> Vec<WatchTarget>,
        watches: &mut Vec<Watch>,
        warned: &mut HashSet<String>,
    ) {
        let targets = snapshot();
        let want: Vec<WatchTarget> = targets.into_iter().take(MAX_WATCH).collect();
        let mut kept: Vec<Watch> = Vec::new();
        for watch in watches.drain(..) {
            if want
                .iter()
                .any(|target| target.id == watch.id && target.path == watch.path)
            {
                kept.push(watch);
            } else {
                close(watch);
            }
        }
        *watches = kept;
        for target in want {
            if watches.iter().any(|watch| watch.id == target.id) {
                continue;
            }
            match open(&target.path) {
                Some(mut watch) => {
                    watch.id = target.id.clone();
                    watches.push(watch);
                    warned.remove(&target.id);
                }
                None => {
                    // 每个文件夹只提示一次，避免网络盘/权限问题反复刷日志。
                    if warned.insert(target.id.clone()) {
                        crate::logging::warn(
                            "lansync.watcher",
                            &format!(
                                "无法监听文件夹变化，改用轮询兜底：{}",
                                target.path.display()
                            ),
                        );
                    }
                }
            }
        }
    }

    pub(super) fn run<F>(snapshot: F, wake: Arc<Wake>, stop: Arc<AtomicBool>)
    where
        F: Fn() -> Vec<WatchTarget>,
    {
        let mut watches: Vec<Watch> = Vec::new();
        let mut warned: HashSet<String> = HashSet::new();
        let mut last_refresh = Instant::now() - REFRESH_EVERY;
        let mut last_change: Option<Instant> = None;

        while !stop.load(Ordering::SeqCst) && !wake.is_cancelled() {
            if last_refresh.elapsed() >= REFRESH_EVERY {
                last_refresh = Instant::now();
                refresh(&snapshot, &mut watches, &mut warned);
            }
            // 空闲时 1 秒检查一次停机/文件夹变化（CPU 近 0）；有变化时
            // 100ms 粒度判断 300ms 防抖窗口。
            let timeout_ms: u32 = if last_change.is_some() { 100 } else { 1000 };
            if watches.is_empty() {
                std::thread::sleep(Duration::from_millis(timeout_ms as u64));
            } else {
                let handles: Vec<HANDLE> = watches.iter().map(|watch| watch.event).collect();
                let count = handles.len().min(64) as u32;
                let wait = unsafe {
                    WaitForMultipleObjects(count, handles.as_ptr(), 0, timeout_ms)
                };
                if wait == WAIT_FAILED {
                    // 句柄可能因目录被删/网络盘断开失效：关闭现有监听句柄，
                    // 下一轮立即重新打开，并短暂休眠避免 100% CPU 忙等。
                    for watch in watches.drain(..) {
                        close(watch);
                    }
                    last_refresh = Instant::now() - REFRESH_EVERY - Duration::from_millis(1);
                    wake.notify();
                    std::thread::sleep(Duration::from_millis(200));
                } else if wait != WAIT_TIMEOUT
                    && wait != WAIT_FAILED
                    && wait < WAIT_OBJECT_0 + count
                {
                    let idx = (wait - WAIT_OBJECT_0) as usize;
                    if idx < watches.len() {
                        let mut transferred = 0u32;
                        let ok = unsafe {
                            GetOverlappedResult(
                                watches[idx].handle,
                                watches[idx].overlapped.as_ref(),
                                &mut transferred,
                                0,
                            )
                        };
                        let overflow =
                            ok == 0 && unsafe { GetLastError() } == ERROR_NOTIFY_ENUM_DIR;
                        // 溢出（ERROR_NOTIFY_ENUM_DIR）意味着内核已经丢了事件：
                        // 立即唤醒补扫（不等 300ms 防抖），并立刻进入重开流程，
                        // 把「监听空窗期」压到一轮循环内，而不是留到 2 秒后才重开。
                        if overflow {
                            wake.notify();
                        }
                        last_change = Some(Instant::now());
                        let rearmed = if ok != 0 && !overflow {
                            arm(&mut watches[idx])
                        } else {
                            false
                        };
                        if !rearmed {
                            close(watches.remove(idx));
                            last_refresh =
                                Instant::now() - REFRESH_EVERY - Duration::from_millis(1);
                        }
                    }
                }
            }
            if let Some(changed_at) = last_change {
                if debounce_ready(changed_at, Instant::now()) {
                    wake.notify();
                    last_change = None;
                }
            }
        }
        for watch in watches.drain(..) {
            close(watch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_requires_quiet_window() {
        let start = Instant::now();
        assert!(!debounce_ready(start, start + Duration::from_millis(299)));
        assert!(debounce_ready(start, start + Duration::from_millis(300)));
    }

    #[cfg(windows)]
    #[test]
    fn wide_path_prefixes_absolute_unc_and_long_paths() {
        let normal_full = imp::wide_path(std::path::Path::new(r"D:\shared\docs"));
        let normal = String::from_utf16_lossy(&normal_full[..normal_full.len() - 1]);
        assert_eq!(normal, r"\\?\D:\shared\docs");
        let unc_full = imp::wide_path(std::path::Path::new(r"\\server\share\dir"));
        let unc = String::from_utf16_lossy(&unc_full[..unc_full.len() - 1]);
        assert_eq!(unc, r"\\?\UNC\server\share\dir");
        // 配置里用正斜杠的路径也必须能加 `\\?\` 前缀，否则 CreateFileW 报 123。
        let fwd_full = imp::wide_path(std::path::Path::new("D:/shared/docs"));
        let fwd = String::from_utf16_lossy(&fwd_full[..fwd_full.len() - 1]);
        assert_eq!(fwd, r"\\?\D:\shared\docs");
    }

    #[cfg(windows)]
    #[test]
    fn watcher_notifies_after_file_change() {
        let dir = crate::testutil::test_dir("watcher-notify");
        std::fs::create_dir_all(&dir).unwrap();
        let wake = Arc::new(Wake::new());
        let stop = Arc::new(AtomicBool::new(false));
        let target_path = dir.clone();
        let handle = spawn(
            move || {
                vec![WatchTarget {
                    id: "f".into(),
                    path: target_path.clone(),
                }]
            },
            Arc::clone(&wake),
            Arc::clone(&stop),
        );
        // 等监听线程首次打开句柄并挂起 ReadDirectoryChangesW。
        std::thread::sleep(Duration::from_millis(400));
        let before = Instant::now();
        std::fs::write(dir.join("new-file.txt"), b"hello").unwrap();
        wake.wait(Duration::from_secs(4));
        let elapsed = before.elapsed();
        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            elapsed < Duration::from_secs(3),
            "watcher 未在预期时间内唤醒：{elapsed:?}"
        );
    }
}

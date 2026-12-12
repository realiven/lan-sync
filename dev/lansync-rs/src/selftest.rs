//! 端到端自检：两个真实节点、真实 TCP、真实 SQLite。
//!
//! 覆盖：初次同步 / 双向新增 / 忽略规则 / 冲突隔离 / 删除传播 /
//! 删除-编辑并发（保留数据）/ 断线重连 / Windows 文件占用重试 / 逐条进度。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::testbed::{build_pair, tree_hashes, wait_for, write_file, Node};

struct Report {
    passed: usize,
    failed: usize,
    failures: Vec<String>,
}

impl Report {
    fn new() -> Self {
        Self {
            passed: 0,
            failed: 0,
            failures: Vec::new(),
        }
    }

    fn check(&mut self, name: &str, ok: bool, detail: &str) {
        if ok {
            self.passed += 1;
            println!("  [PASS] {name}");
        } else {
            self.failed += 1;
            self.failures.push(name.to_string());
            println!(
                "  [FAIL] {name}{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!("  — {detail}")
                }
            );
        }
    }

    fn summary(&self) -> i32 {
        println!();
        println!("结果：{}/{} 通过", self.passed, self.passed + self.failed);
        if self.failures.is_empty() {
            0
        } else {
            println!("失败项：{}", self.failures.join("、"));
            1
        }
    }
}

fn read(path: &Path) -> Option<Vec<u8>> {
    std::fs::read(path).ok()
}

pub fn run(base: &Path) -> Result<i32> {
    let base = crate::util::resolve_path(base);
    std::fs::create_dir_all(&base)?;
    let (mut a, mut b) = build_pair(&base, "selftest", 1.0, "selftest-secret")?;
    let root = a
        .data_dir
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or(&base)
        .to_path_buf();
    crate::logging::init(&root.join("logs"), false);

    println!("LanSync 端到端自检");
    println!("  节点 A：{}", a.shared.display());
    println!("  节点 B：{}", b.shared.display());
    println!("  工作目录：{}", root.display());
    println!();

    write_file(&b.shared.join("docs").join("readme.txt"), b"hello from b\n", None)?;
    write_file(
        &b.shared.join("docs").join("data.bin"),
        &crate::identity::random_bytes(1024 * 1024),
        None,
    )?;
    write_file(
        &b.shared.join("docs").join("中文 文件名.txt"),
        "中文内容\n".as_bytes(),
        None,
    )?;
    write_file(
        &b.shared.join("docs").join("emoji 😀.txt"),
        b"emoji\n",
        None,
    )?;
    write_file(&b.shared.join("docs").join("空 文件.txt"), b"", None)?;
    let long_name = format!("{}.txt", "长文件名".repeat(15));
    write_file(&b.shared.join("docs").join(&long_name), b"long\n", None)?;
    // P1-08：1000 个小文件，覆盖大清单与批量进度。
    let chunk = [b'x'; 1024];
    for index in 0..1000 {
        write_file(
            &b.shared.join("bulk").join(format!("f{index:04}.dat")),
            &chunk,
            None,
        )?;
    }
    write_file(&b.shared.join("delete-me.txt"), b"delete me\n", None)?;
    for (name, payload) in [
        ("conflict.txt", b"base\n".as_slice()),
        ("keep.txt", b"keep-v1\n".as_slice()),
        ("locked.txt", b"lock-v1\n".as_slice()),
    ] {
        write_file(&a.shared.join(name), payload, None)?;
        write_file(&b.shared.join(name), payload, None)?;
    }

    let mut report = Report::new();
    let checks = run_checks(&mut a, &mut b, &mut report);
    a.stop();
    b.stop();
    checks?;

    println!();
    println!("日志：{}", root.join("logs").join("lansync.log").display());
    Ok(report.summary())
}

fn run_checks(a: &mut Node, b: &mut Node, report: &mut Report) -> Result<()> {
    let long_name = format!("{}.txt", "长文件名".repeat(15));
    a.start(0.5)?;
    b.start(0.5)?;

    println!("[1] 初次同步");
    let ok = wait_for(
        || tree_hashes(&a.shared) == tree_hashes(&b.shared),
        Duration::from_secs(90),
    );
    report.check("两棵目录树在 90s 内收敛", ok, "初始同步未完成");
    report.check(
        "中文文件名与子目录被正确同步",
        a.shared.join("docs").join("中文 文件名.txt").exists(),
        "缺少中文文件",
    );
    report.check(
        "emoji/空格/空文件/长文件名保持不变",
        a.shared.join("docs").join("emoji 😀.txt").exists()
            && a.shared.join("docs").join("空 文件.txt").exists()
            && a.shared.join("docs").join(&long_name).exists(),
        "特殊文件名缺失",
    );
    let bulk_count = std::fs::read_dir(a.shared.join("bulk"))
        .map(|entries| entries.flatten().count())
        .unwrap_or(0);
    report.check(
        "1000×1KB 小文件全部同步",
        bulk_count == 1000,
        &format!("A 侧 bulk 文件数={bulk_count}"),
    );

    println!("[2] 双向新增");
    write_file(
        &a.shared.join("docs").join("from-a.txt"),
        &crate::identity::random_bytes(512 * 1024),
        None,
    )?;
    write_file(&b.shared.join("docs").join("from-b.txt"), b"from b\n", None)?;
    let ok = wait_for(
        || {
            b.shared.join("docs").join("from-a.txt").exists()
                && read(&a.shared.join("docs").join("from-b.txt"))
                    .is_some_and(|data| data == b"from b\n")
        },
        Duration::from_secs(60),
    );
    report.check("A 新增文件进入 B，B 新增文件进入 A", ok, "");
    report.check(
        "进度事件包含逐条明细且达到 100%",
        a.items_seen.load(std::sync::atomic::Ordering::Relaxed) > 0
            && *a.max_ratio.lock().unwrap() >= 0.99,
        &format!(
            "items_seen={} max_ratio={:.2}",
            a.items_seen.load(std::sync::atomic::Ordering::Relaxed),
            *a.max_ratio.lock().unwrap()
        ),
    );

    println!("[3] 忽略规则");
    write_file(&a.shared.join(".git").join("config"), b"[core]\n", None)?;
    write_file(&a.shared.join("junk.tmp"), b"junk", None)?;
    std::thread::sleep(Duration::from_millis(3500));
    report.check(
        ".git/ 与 *.tmp 不参与同步",
        !b.shared.join(".git").join("config").exists() && !b.shared.join("junk.tmp").exists(),
        "",
    );

    println!("[4] 冲突隔离");
    a.stop();
    b.stop();
    let now = crate::util::now_secs();
    write_file(&a.shared.join("conflict.txt"), b"A-version\n", Some(now))?;
    write_file(
        &b.shared.join("conflict.txt"),
        b"B-version\n",
        Some(now - 120.0),
    )?;
    a.start(0.5)?;
    b.start(0.5)?;
    let ok = wait_for(
        || {
            read(&a.shared.join("conflict.txt")).is_some_and(|d| d == b"A-version\n")
                && read(&b.shared.join("conflict.txt")).is_some_and(|d| d == b"A-version\n")
        },
        Duration::from_secs(90),
    );
    report.check("较新一侧成为规范版本", ok, "两端未收敛到 A-version");
    let copies = find_files(&b.shared, "冲突副本");
    report.check(
        "败者被保留为冲突副本",
        copies
            .iter()
            .any(|path| read(path).is_some_and(|d| d == b"B-version\n")),
        &format!("找到 {} 个冲突副本", copies.len()),
    );

    println!("[5] 删除传播");
    let _ = std::fs::remove_file(a.shared.join("delete-me.txt"));
    let ok = wait_for(
        || {
            !a.shared.join("delete-me.txt").exists()
                && !b.shared.join("delete-me.txt").exists()
        },
        Duration::from_secs(90),
    );
    std::thread::sleep(Duration::from_secs(4));
    report.check(
        "删除传播到对端且未复活",
        ok && !b.shared.join("delete-me.txt").exists(),
        "对端仍存在或被重新拉回",
    );
    let trashed = find_files(&b.data_dir.join("trash"), "delete-me.txt");
    report.check(
        "传播删除已进入回收区",
        trashed
            .iter()
            .any(|path| read(path).is_some_and(|d| d == b"delete me\n")),
        &format!("回收区找到 {} 个副本", trashed.len()),
    );

    println!("[6] 删除 vs 编辑（数据安全）");
    a.stop();
    b.stop();
    let _ = std::fs::remove_file(a.shared.join("keep.txt"));
    write_file(&b.shared.join("keep.txt"), b"keep-v2\n", None)?;
    a.start(0.5)?;
    b.start(0.5)?;
    let ok = wait_for(
        || {
            read(&a.shared.join("keep.txt")).is_some_and(|d| d == b"keep-v2\n")
                && read(&b.shared.join("keep.txt")).is_some_and(|d| d == b"keep-v2\n")
        },
        Duration::from_secs(90),
    );
    report.check("删除后对端又编辑：保留编辑内容并恢复文件", ok, "");

    println!("[7] 断线重连");
    b.stop();
    write_file(
        &a.shared.join("offline.txt"),
        b"written while b offline\n",
        None,
    )?;
    std::thread::sleep(Duration::from_secs(1));
    b.start(0.5)?;
    let ok = wait_for(
        || {
            read(&b.shared.join("offline.txt"))
                .is_some_and(|d| d == b"written while b offline\n")
        },
        Duration::from_secs(90),
    );
    report.check("对端重启后补齐离线期间的变更", ok, "");

    if cfg!(windows) {
        println!("[8] Windows 文件占用重试");
        let target = b.shared.join("locked.txt");
        let handle = open_without_delete(&target);
        write_file(&a.shared.join("locked.txt"), b"lock-v2\n", None)?;
        std::thread::sleep(Duration::from_secs(2));
        drop(handle);
        let ok = wait_for(
            || read(&target).is_some_and(|d| d == b"lock-v2\n"),
            Duration::from_secs(90),
        );
        report.check("目标文件被占用时退避重试，最终写入成功", ok, "");
    } else {
        println!("[8] Windows 文件占用重试（非 Windows，跳过）");
    }

    println!("[9] 暂停/恢复");
    if let Some(host) = a.orch.as_ref() {
        host.update_folder("shared", &serde_json::json!({"enabled": false}))?;
    }
    write_file(&a.shared.join("paused.txt"), b"paused\n", None)?;
    std::thread::sleep(Duration::from_secs(4));
    report.check(
        "暂停期间不传输新文件",
        !b.shared.join("paused.txt").exists(),
        "暂停后仍发生了传输",
    );
    if let Some(host) = a.orch.as_ref() {
        host.update_folder("shared", &serde_json::json!({"enabled": true}))?;
    }
    let ok = wait_for(
        || read(&b.shared.join("paused.txt")).is_some_and(|d| d == b"paused\n"),
        Duration::from_secs(90),
    );
    report.check("恢复后追平暂停期间的变更", ok, "");
    Ok(())
}

fn find_files(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if entry.file_name().to_string_lossy().contains(needle) {
                out.push(path);
            }
        }
    }
    out
}

#[cfg(windows)]
fn open_without_delete(path: &Path) -> Option<std::fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, OPEN_EXISTING,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(unsafe { std::fs::File::from_raw_handle(handle) })
    }
}

#[cfg(not(windows))]
fn open_without_delete(path: &Path) -> Option<std::fs::File> {
    std::fs::File::open(path).ok()
}
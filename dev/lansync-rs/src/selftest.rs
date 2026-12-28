//! 端到端自检：真实 TCP、真实 SQLite。
//!
//! 覆盖：初次同步 / 双向新增 / 忽略规则 / 冲突隔离 / 删除传播 /
//! 删除-编辑并发（保留数据）/ 断线重连 / Windows 文件占用重试 / 逐条进度 /
//! 三节点两文件夹并发。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use serde_json::json;

use crate::engine::SyncHost;
use crate::testbed::{
    add_shared_folder, authorize_folder, build_pair, build_trio, tree_hashes, wait_for, write_file,
    Node,
};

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
    run_pairing_cluster_checks(&root, &mut report);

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

    // 回归：曾经每轮空闲扫描都唤醒拨号器，把 5 秒节奏打成 3 秒，
    // 每轮还写「开始同步/完成 ↑0 ↓0」两条 INFO，界面日志长期刷屏。
    println!("[1.5] 空闲日志降噪");
    std::thread::sleep(Duration::from_secs(2));
    let log_path = crate::logging::log_file();
    let offset = log_path
        .as_ref()
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|meta| meta.len())
        .unwrap_or(0);
    std::thread::sleep(Duration::from_secs(20));
    let fresh = log_path
        .as_ref()
        .and_then(|path| std::fs::read(path).ok())
        .map(|bytes| {
            let start = (offset as usize).min(bytes.len());
            String::from_utf8_lossy(&bytes[start..]).into_owned()
        })
        .unwrap_or_default();
    let idle_info = fresh
        .lines()
        .filter(|line| line.contains(" INFO ") && line.contains("完成："))
        .count();
    let idle_debug = fresh
        .lines()
        .filter(|line| line.contains(" DEBUG ") && line.contains("空闲检查"))
        .count();
    report.check(
        "空闲轮询不再写 INFO 刷屏",
        idle_info == 0,
        &format!("20s 内空闲 INFO 完成行={idle_info}"),
    );
    report.check(
        "空闲轮询仍在运行（仅 DEBUG）",
        idle_debug >= 2,
        &format!("20s 内 DEBUG 空闲检查={idle_debug}"),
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

    println!("[2.5] 同名文件修改（大小不变）");
    // 原内容 "hello from b\n" 13 字节，新内容 "HELLO FROM B\n" 也是 13 字节：
    // 只有内容哈希变化，用来证明同步不是按大小/文件名判断。
    write_file(
        &a.shared.join("docs").join("readme.txt"),
        b"HELLO FROM B\n",
        None,
    )?;
    let ok = wait_for(
        || {
            read(&b.shared.join("docs").join("readme.txt"))
                .is_some_and(|data| data == b"HELLO FROM B\n")
        },
        Duration::from_secs(60),
    );
    report.check(
        "内容变了但字节数不变，对端仍收到新内容",
        ok,
        "对端仍是旧内容",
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

    println!("[5b] 回收区恢复后再同步");
    // 用户在界面上从回收区恢复：文件应回到两端，且不再被旧墓碑删掉。
    let trashed_file = trashed
        .iter()
        .find(|path| read(path).is_some_and(|d| d == b"delete me\n"))
        .cloned();
    let stamp = trashed_file
        .as_ref()
        .and_then(|path| path.parent())
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let restored = trashed_file.is_some()
        && b.orch
            .as_ref()
            .map(|orch| {
                orch.restore_trash(crate::testbed::SHARED_ID, &stamp, "delete-me.txt")
                    .is_ok()
            })
            .unwrap_or(false);
    report.check("从回收区恢复成功", restored, "找不到回收记录或恢复接口失败");
    let ok = wait_for(
        || {
            read(&a.shared.join("delete-me.txt")).is_some_and(|d| d == b"delete me\n")
                && read(&b.shared.join("delete-me.txt")).is_some_and(|d| d == b"delete me\n")
        },
        Duration::from_secs(90),
    );
    report.check("恢复的文件同步到两端", ok, "两端未同时恢复到原内容");
    // 多等几个同步周期：旧墓碑不能把刚恢复的文件再次删掉。
    std::thread::sleep(Duration::from_secs(8));
    report.check(
        "恢复后稳定存活（未被旧墓碑再次删除）",
        a.shared.join("delete-me.txt").exists() && b.shared.join("delete-me.txt").exists(),
        "恢复出来的文件又被删掉了",
    );

    // 恢复之后再次删除：正常的删除传播不能被恢复逻辑破坏。
    let _ = std::fs::remove_file(a.shared.join("delete-me.txt"));
    let ok = wait_for(
        || {
            !a.shared.join("delete-me.txt").exists()
                && !b.shared.join("delete-me.txt").exists()
        },
        Duration::from_secs(90),
    );
    report.check("恢复后再删除仍能正常传播", ok, "删除未传播，或文件被恢复逻辑拉了回来");

    println!("[5c] 手动放回回收区文件（不经过恢复按钮）");
    // 模拟用户从 Windows 回收站/资源管理器把文件复制回来：同样不能被二次删除。
    write_file(&a.shared.join("manual.txt"), b"manual restore\n", None)?;
    wait_for(
        || read(&b.shared.join("manual.txt")).is_some_and(|d| d == b"manual restore\n"),
        Duration::from_secs(90),
    );
    let _ = std::fs::remove_file(a.shared.join("manual.txt"));
    wait_for(
        || {
            !a.shared.join("manual.txt").exists()
                && !b.shared.join("manual.txt").exists()
        },
        Duration::from_secs(90),
    );
    let manual_trash = find_files(&b.data_dir.join("trash"), "manual.txt");
    let manual_src = manual_trash
        .iter()
        .find(|path| read(path).is_some_and(|d| d == b"manual restore\n"))
        .cloned();
    let mut copied = false;
    if let Some(src) = &manual_src {
        copied = std::fs::copy(src, b.shared.join("manual.txt")).is_ok();
    }
    report.check("已把回收区文件手动复制回目录", copied, "回收区里找不到原件");
    if copied {
        // 手动复制不经过恢复接口，主动唤醒本端拨号，模拟真实产品两端都会同步。
        if let Some(orch) = b.orch.as_ref() {
            orch.sync_now(Some(crate::testbed::SHARED_ID));
        }
    }
    let ok = wait_for(
        || {
            read(&a.shared.join("manual.txt")).is_some_and(|d| d == b"manual restore\n")
                && read(&b.shared.join("manual.txt")).is_some_and(|d| d == b"manual restore\n")
        },
        Duration::from_secs(90),
    );
    report.check("手动放回的文件同步到两端", ok, "手动放回后两端未收敛");
    std::thread::sleep(Duration::from_secs(8));
    report.check(
        "手动放回后稳定存活",
        a.shared.join("manual.txt").exists() && b.shared.join("manual.txt").exists(),
        "手动放回的文件又被删掉了",
    );

    println!("[5d] 手动放回（发起方 A 回收区）");
    // 对端 B 删除文件后，A 收到删除传播把文件移入 A 的回收区；再把文件手动复制回 A。
    // A 是确定性发起方，必须同样按“重新出现”推回对端，不能被旧墓碑再次删除。
    write_file(&b.shared.join("manual-a.txt"), b"manual restore from a
", None)?;
    let ok = wait_for(
        || {
            read(&a.shared.join("manual-a.txt")).is_some_and(|d| d == b"manual restore from a
")
                && read(&b.shared.join("manual-a.txt")).is_some_and(|d| d == b"manual restore from a
")
        },
        Duration::from_secs(90),
    );
    report.check("发起方 A 收到 B 新建文件", ok, "两端未同时出现 manual-a.txt");
    let _ = std::fs::remove_file(b.shared.join("manual-a.txt"));
    let ok = wait_for(
        || {
            !a.shared.join("manual-a.txt").exists() && !b.shared.join("manual-a.txt").exists()
        },
        Duration::from_secs(90),
    );
    report.check("B 删除后传播到 A 并进入 A 回收区", ok, "删除未传播");
    let mut copied_a = false;
    if wait_for(
        || {
            find_files(&a.data_dir.join("trash"), "manual-a.txt")
                .iter()
                .any(|p| read(p).is_some_and(|d| d == b"manual restore from a
"))
        },
        Duration::from_secs(90),
    ) {
        let manual_a_src = find_files(&a.data_dir.join("trash"), "manual-a.txt")
            .into_iter()
            .find(|path| read(path).is_some_and(|d| d == b"manual restore from a
"));
        if let Some(src) = &manual_a_src {
            copied_a = std::fs::copy(src, a.shared.join("manual-a.txt")).is_ok();
        }
    }
    report.check("已把 A 回收区文件手动复制回目录", copied_a, "A 回收区里找不到原件");
    if copied_a {
        if let Some(orch) = a.orch.as_ref() {
            orch.sync_now(Some(crate::testbed::SHARED_ID));
        }
    }
    let ok = wait_for(
        || {
            read(&a.shared.join("manual-a.txt")).is_some_and(|d| d == b"manual restore from a
")
                && read(&b.shared.join("manual-a.txt")).is_some_and(|d| d == b"manual restore from a
")
        },
        Duration::from_secs(90),
    );
    report.check("发起方手动放回的文件同步到两端", ok, "手动放回后两端未收敛");
    std::thread::sleep(Duration::from_secs(8));
    report.check(
        "发起方手动放回后稳定存活",
        a.shared.join("manual-a.txt").exists() && b.shared.join("manual-a.txt").exists(),
        "发起方手动放回的文件又被删掉了",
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

    println!("[10] 空目录同步（协议 v2）");
    std::fs::create_dir_all(a.shared.join("empty-dir").join("sub"))?;
    let ok = wait_for(
        || {
            b.shared.join("empty-dir").is_dir()
                && b.shared.join("empty-dir").join("sub").is_dir()
        },
        Duration::from_secs(60),
    );
    report.check(
        "空目录（含嵌套）被创建到对端",
        ok,
        "对端没有出现 empty-dir/sub",
    );
    // 反向：B 上新建空目录，A 也应拿到。
    std::fs::create_dir_all(b.shared.join("from-b-empty"))?;
    let ok = wait_for(
        || a.shared.join("from-b-empty").is_dir(),
        Duration::from_secs(60),
    );
    report.check("反向空目录同步", ok, "A 侧没有出现 from-b-empty");

    println!("[11] 目录删除传播（协议 v2）");
    let _ = std::fs::remove_dir_all(a.shared.join("empty-dir"));
    let ok = wait_for(
        || !b.shared.join("empty-dir").exists(),
        Duration::from_secs(60),
    );
    report.check(
        "删除空目录传播到对端",
        ok,
        "对端仍残留 empty-dir",
    );
    report.check(
        "非空目录不会被误删",
        b.shared.join("docs").is_dir() && a.shared.join("docs").is_dir(),
        "docs 目录被误删",
    );

    println!("[12] 目录重命名（协议 v2）");
    std::fs::create_dir_all(b.shared.join("rename-source").join("inner"))?;
    let ok = wait_for(
        || a.shared.join("rename-source").join("inner").is_dir(),
        Duration::from_secs(60),
    );
    report.check("重命名前目录已双向就绪", ok, "对端缺少 rename-source/inner");
    std::fs::rename(
        b.shared.join("rename-source"),
        b.shared.join("rename-target"),
    )?;
    let ok = wait_for(
        || {
            b.shared.join("rename-target").join("inner").is_dir()
                && a.shared.join("rename-target").join("inner").is_dir()
                && !a.shared.join("rename-source").exists()
        },
        Duration::from_secs(90),
    );
    report.check(
        "目录重命名传播（旧目录不残留、新目录含子目录）",
        ok,
        "对端未收敛到 rename-target 或旧目录残留",
    );

    // 双节点用例到此结束，先停掉，避免干扰后面的三节点场景。
    a.stop();
    b.stop();

    println!("[13] 三节点 + 两文件夹（并发写、冲突保全）");
    let trio_base = a
        .shared
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| a.shared.clone());
    let (mut n1, mut n2, mut n3) = build_trio(&trio_base, "trio", 1.0, "trio-secret")?;
    let f2_1 = add_shared_folder(&mut n1, "shared2", "第二文件夹")?;
    let f2_2 = add_shared_folder(&mut n2, "shared2", "第二文件夹")?;
    let f2_3 = add_shared_folder(&mut n3, "shared2", "第二文件夹")?;
    // 默认拒绝：第二文件夹也已由测试装配互相授权。
    let trio_ids = [
        n1.cfg.device_id.clone(),
        n2.cfg.device_id.clone(),
        n3.cfg.device_id.clone(),
    ];
    let others = |index: usize| -> Vec<String> {
        trio_ids
            .iter()
            .enumerate()
            .filter(|(slot, _)| *slot != index)
            .map(|(_, id)| id.clone())
            .collect()
    };
    authorize_folder(&mut n1, "shared2", &others(0))?;
    authorize_folder(&mut n2, "shared2", &others(1))?;
    authorize_folder(&mut n3, "shared2", &others(2))?;
    println!("  节点 1：{} / {}", n1.shared.display(), f2_1.display());
    println!("  节点 2：{} / {}", n2.shared.display(), f2_2.display());
    println!("  节点 3：{} / {}", n3.shared.display(), f2_3.display());

    // 每个节点在每个文件夹各放一份本位文件，验证三向全互联。
    write_file(&n1.shared.join("from-1.txt"), b"one\n", None)?;
    write_file(&n2.shared.join("from-2.txt"), b"two\n", None)?;
    write_file(&n3.shared.join("from-3.txt"), b"three\n", None)?;
    write_file(&f2_1.join("f2-from-1.txt"), b"f2 one\n", None)?;
    write_file(&f2_2.join("f2-from-2.txt"), b"f2 two\n", None)?;
    write_file(&f2_3.join("f2-from-3.txt"), b"f2 three\n", None)?;

    n1.start(0.5)?;
    n2.start(0.5)?;
    n3.start(0.5)?;

    let ok = wait_for(
        || {
            let h1 = tree_hashes(&n1.shared);
            let h2 = tree_hashes(&n2.shared);
            let h3 = tree_hashes(&n3.shared);
            let g1 = tree_hashes(&f2_1);
            let g2 = tree_hashes(&f2_2);
            let g3 = tree_hashes(&f2_3);
            !h1.is_empty() && h1 == h2 && h2 == h3 && !g1.is_empty() && g1 == g2 && g2 == g3
        },
        Duration::from_secs(150),
    );
    report.check(
        "三节点、两文件夹全量收敛",
        ok,
        "三端目录树未在 150s 内一致",
    );
    let h1 = tree_hashes(&n1.shared);
    report.check(
        "文件夹 1 三端内容齐全",
        ["from-1.txt", "from-2.txt", "from-3.txt"]
            .iter()
            .all(|name| h1.contains_key(*name)),
        "缺少某个节点的本位文件",
    );
    let g1 = tree_hashes(&f2_1);
    report.check(
        "文件夹 2 三端内容齐全且不串目录",
        ["f2-from-1.txt", "f2-from-2.txt", "f2-from-3.txt"]
            .iter()
            .all(|name| g1.contains_key(*name))
            && !h1.keys().any(|k| k.starts_with("f2-")),
        "第二文件夹内容缺失或被写进第一文件夹",
    );

    // 三端同时改同一个文件：模拟真实并发冲突。
    write_file(&n1.shared.join("race.txt"), b"alpha\n", None)?;
    write_file(&n2.shared.join("race.txt"), b"bravo\n", None)?;
    write_file(&n3.shared.join("race.txt"), b"charlie\n", None)?;
    let ok = wait_for(
        || {
            let t1 = tree_hashes(&n1.shared);
            let t2 = tree_hashes(&n2.shared);
            let t3 = tree_hashes(&n3.shared);
            t1 == t2 && t2 == t3
        },
        Duration::from_secs(180),
    );
    report.check(
        "并发编辑后三端收敛到同一棵树",
        ok,
        "三端未在 180s 内一致",
    );
    let race_files = find_files(&n1.shared, "race");
    let mut bodies: Vec<Vec<u8>> = Vec::new();
    for path in &race_files {
        if let Ok(body) = std::fs::read(path) {
            if !bodies.iter().any(|seen| seen == &body) {
                bodies.push(body);
            }
        }
    }
    report.check(
        "并发三写：三份内容全部保留",
        bodies.len() == 3,
        &format!("只保留了 {} 份不同内容", bodies.len()),
    );
    let copies = race_files
        .iter()
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().contains("冲突副本"))
                .unwrap_or(false)
        })
        .count();
    report.check(
        "并发三写：冲突副本数量受控（≤ 6）",
        copies <= 6,
        &format!("冲突副本 {copies} 份，疑似并发重复隔离"),
    );
    n1.stop();
    n2.stop();
    n3.stop();
    report.check("三节点干净停止", n1.orch.is_none() && n2.orch.is_none() && n3.orch.is_none(), "");

    println!("[14] 共享邀请 + 接受（新设备加入）");
    let (mut s1, mut s2) = build_pair(&trio_base, "share", 1.0, "share-secret")?;
    let s1_id = s1.cfg.device_id.clone();
    let s2_id = s2.cfg.device_id.clone();
    // B 模拟全新设备：还没有配置文件夹；A 的文件夹也还没勾选任何设备。
    s2.cfg.folders.clear();
    s2.cfg.save()?;
    s1.cfg.folders[0].peers.clear();
    s1.cfg.folders[0].pending.clear();
    s1.cfg.save()?;
    write_file(&s1.shared.join("hello.txt"), b"share hello\n", None)?;
    s1.start(0.5)?;
    s2.start(0.5)?;

    let online = wait_for(
        || {
            s1.orch
                .as_ref()
                .map(|orch| {
                    orch.snapshot()["peers"]
                        .as_array()
                        .map(|peers| {
                            peers.iter().any(|peer| {
                                peer["device_id"].as_str() == Some(s2_id.as_str())
                                    && peer["online"].as_bool() == Some(true)
                            })
                        })
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        },
        Duration::from_secs(60),
    );
    report.check("邀请前两台设备已在线", online, "60s 内未建立连接");

    s1.orch
        .as_ref()
        .unwrap()
        .update_folder("shared", &json!({"peers": [s2_id.clone()]}))?;
    let got_offer = wait_for(
        || {
            s2.orch
                .as_ref()
                .map(|orch| {
                    orch.share_offers().iter().any(|offer| {
                        offer["folder_id"].as_str() == Some("shared")
                            && offer["peer_id"].as_str() == Some(s1_id.as_str())
                    })
                })
                .unwrap_or(false)
        },
        Duration::from_secs(90),
    );
    report.check("新设备收到共享邀请", got_offer, "90s 内未收到邀请");

    let pending_before = s1
        .orch
        .as_ref()
        .map(|orch| {
            orch.snapshot()["folders"]
                .as_array()
                .and_then(|folders| {
                    folders
                        .iter()
                        .find(|folder| folder["id"].as_str() == Some("shared"))
                        .cloned()
                })
                .map(|folder| {
                    folder["pending_peers"]
                        .as_array()
                        .map(|peers| peers.iter().any(|peer| peer.as_str() == Some(s2_id.as_str())))
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        })
        .unwrap_or(false);
    report.check(
        "接受前只是待授权，不产生同步",
        pending_before && !s2.shared.join("hello.txt").exists(),
        "待授权状态或提前同步不符合预期",
    );

    // 先拒绝一次：邀请应消失、仍不同步；随后可以重新邀请并接受。
    s2.orch
        .as_ref()
        .unwrap()
        .reject_share("shared", &s1_id)?;
    let rejected = wait_for(
        || {
            s1.orch
                .as_ref()
                .map(|orch| {
                    orch.snapshot()["folders"]
                        .as_array()
                        .and_then(|folders| {
                            folders
                                .iter()
                                .find(|folder| folder["id"].as_str() == Some("shared"))
                                .cloned()
                        })
                        .map(|folder| {
                            folder["peers"].as_array().map(|a| a.is_empty()).unwrap_or(false)
                                && folder["pending_peers"]
                                    .as_array()
                                    .map(|a| a.is_empty())
                                    .unwrap_or(false)
                        })
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        },
        Duration::from_secs(60),
    );
    report.check("拒绝后邀请消失且未授权", rejected, "60s 内未撤销邀请");
    report.check(
        "拒绝后仍未同步",
        !s2.shared.join("hello.txt").exists(),
        "拒绝后仍然收到文件",
    );

    s1.orch
        .as_ref()
        .unwrap()
        .update_folder("shared", &json!({"peers": [s2_id.clone()]}))?;
    let got_again = wait_for(
        || {
            s2.orch
                .as_ref()
                .map(|orch| {
                    orch.share_offers().iter().any(|offer| {
                        offer["folder_id"].as_str() == Some("shared")
                            && offer["peer_id"].as_str() == Some(s1_id.as_str())
                    })
                })
                .unwrap_or(false)
        },
        Duration::from_secs(90),
    );
    report.check("拒绝后可重新发送邀请", got_again, "90s 内未收到重新邀请");

    let accepted = s2.orch.as_ref().unwrap().accept_share(
        "shared",
        &s1_id,
        Some(&s2.shared.to_string_lossy()),
        Some("共享测试"),
    );
    report.check(
        "接受邀请并创建本地文件夹",
        accepted.is_ok(),
        &format!("{:?}", accepted.err()),
    );

    let synced = wait_for(
        || {
            let a = tree_hashes(&s1.shared);
            let b = tree_hashes(&s2.shared);
            !a.is_empty() && a == b
        },
        Duration::from_secs(120),
    );
    report.check("接受后文件同步到新设备", synced, "120s 内未收敛");

    let folder_of = |node: &Node, id: &str| -> Option<serde_json::Value> {
        node.orch
            .as_ref()?
            .snapshot()["folders"]
            .as_array()?
            .iter()
            .find(|folder| folder["id"].as_str() == Some(id))
            .cloned()
    };
    let contains = |folder: &Option<serde_json::Value>, key: &str, id: &str| {
        folder
            .as_ref()
            .and_then(|value| value[key].as_array())
            .map(|items| items.iter().any(|item| item.as_str() == Some(id)))
            .unwrap_or(false)
    };
    let empty_pending = |folder: &Option<serde_json::Value>| {
        folder
            .as_ref()
            .and_then(|value| value["pending_peers"].as_array())
            .map(|items| items.is_empty())
            .unwrap_or(false)
    };
    let f1 = folder_of(&s1, "shared");
    let f2 = folder_of(&s2, "shared");
    report.check(
        "双方授权列表互相包含",
        contains(&f1, "peers", &s2_id)
            && empty_pending(&f1)
            && contains(&f2, "peers", &s1_id),
        "授权列表未收敛",
    );

    // 取消勾选：撤销应传播到对端，之后的新文件不再同步。
    s2.orch
        .as_ref()
        .unwrap()
        .update_folder("shared", &json!({"peers": []}))?;
    let revoked = wait_for(
        || {
            folder_of(&s1, "shared")
                .as_ref()
                .and_then(|folder| folder["peers"].as_array())
                .map(|peers| peers.is_empty())
                .unwrap_or(false)
        },
        Duration::from_secs(60),
    );
    report.check("取消勾选传播撤销", revoked, "60s 内未撤销");
    write_file(
        &s1.shared.join("after-revoke.txt"),
        b"should not sync\n",
        None,
    )?;
    std::thread::sleep(Duration::from_secs(8));
    report.check(
        "撤销后不再同步新文件",
        !s2.shared.join("after-revoke.txt").exists(),
        "撤销后仍然收到新文件",
    );

    s1.stop();
    s2.stop();

    println!("[15] 大文件块协商续传 + 回收区永久删除/清空");
    a.start(0.5)?;
    b.start(0.5)?;
    let big_path = a.shared.join("big-v5.bin");
    let size = 3 * 1024 * 1024 + 12345usize;
    let big: Vec<u8> = (0..size)
        .map(|i| ((i * 31 + 17) % 251) as u8)
        .collect();
    write_file(&big_path, &big, None)?;
    let (blocks, whole) = crate::resume::scan_blocks(&big_path)?;
    {
        // 模拟上次传输中断：B 已收到第 0 块断点数据。
        let root = b.data_dir.join("tmp").join("resume");
        let mut partial = crate::resume::PartialFile::prepare(
            &root,
            crate::testbed::SHARED_ID,
            "big-v5.bin",
            &whole,
            size as i64,
            &blocks,
        )?;
        partial.write_chunk(&big[..crate::resume::BLOCK_SIZE])?;
        partial.keep();
    }
    let ok = wait_for(
        || read(&b.shared.join("big-v5.bin")).is_some_and(|data| data == big),
        Duration::from_secs(120),
    );
    report.check("3MiB 大文件经 v5 块协商完整同步", ok, "大文件未正确收敛");
    let leftovers = std::fs::read_dir(b.data_dir.join("tmp").join("resume"))
        .map(|items| items.flatten().count())
        .unwrap_or(0);
    report.check(
        "大文件续传断点文件收尾后清理",
        leftovers == 0,
        &format!("残留 {leftovers} 个断点文件"),
    );

    write_file(&a.shared.join("trash-a.txt"), b"ta\n", None)?;
    write_file(&a.shared.join("trash-b.txt"), b"tb\n", None)?;
    let ok = wait_for(
        || b.shared.join("trash-a.txt").exists() && b.shared.join("trash-b.txt").exists(),
        Duration::from_secs(60),
    );
    report.check("回收区测试文件同步到位", ok, "");
    let _ = std::fs::remove_file(a.shared.join("trash-a.txt"));
    let _ = std::fs::remove_file(a.shared.join("trash-b.txt"));
    let ok = wait_for(
        || {
            b.orch
                .as_ref()
                .map(|orch| {
                    let items = orch.list_trash();
                    items
                        .as_array()
                        .map(|rows| {
                            rows.iter()
                                .filter(|entry| {
                                    matches!(
                                        entry["relpath"].as_str(),
                                        Some("trash-a.txt") | Some("trash-b.txt")
                                    )
                                })
                                .count()
                                == 2
                        })
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        },
        Duration::from_secs(90),
    );
    report.check("删除传播进入回收区", ok, "");
    let mut removed_one = false;
    if let Some(orch) = b.orch.as_ref() {
        let items = orch.list_trash();
        if let Some(rows) = items.as_array() {
            if let Some(entry) = rows
                .iter()
                .find(|entry| entry["relpath"].as_str() == Some("trash-a.txt"))
            {
                let folder_id = entry["folder_id"].as_str().unwrap_or("");
                let stamp = entry["stamp"].as_str().unwrap_or("");
                removed_one = orch
                    .delete_trash(folder_id, stamp, "trash-a.txt")
                    .is_ok();
            }
        }
    }
    let still_present = b
        .orch
        .as_ref()
        .map(|orch| {
            orch.list_trash()
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .any(|entry| entry["relpath"].as_str() == Some("trash-a.txt"))
                })
                .unwrap_or(true)
        })
        .unwrap_or(true);
    report.check(
        "回收区单条永久删除",
        removed_one && !still_present,
        "单条删除失败或条目仍在",
    );
    let cleared = b
        .orch
        .as_ref()
        .map(|orch| orch.clear_trash())
        .unwrap_or(json!({}));
    let empty = b
        .orch
        .as_ref()
        .and_then(|orch| {
            orch.list_trash()
                .as_array()
                .map(|rows| rows.is_empty())
        })
        .unwrap_or(false);
    report.check(
        "回收区清空",
        cleared["removed"].as_i64().unwrap_or(0) >= 1 && empty,
        &cleared.to_string(),
    );
    a.stop();
    b.stop();

    Ok(())
}

fn peer_is_online_view(host: &std::sync::Arc<crate::orchestrator::Orchestrator>, id: &str) -> bool {
    host.snapshot()["peers"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .any(|p| p["device_id"].as_str() == Some(id) && p["online"] == json!(true))
        })
        .unwrap_or(false)
}

fn run_pairing_cluster_checks(base: &Path, report: &mut Report) {
    println!("\n[附加] 多机一键配对与配对安全（三台不同初始口令、无预置地址、真实 TCP）");
    if let Err(err) = run_pairing_cluster_inner(base, report) {
        report.check("多机一键配对测试流程完整执行", false, &format!("{err:#}"));
    }
}

fn run_pairing_cluster_inner(base: &Path, report: &mut Report) -> Result<()> {
    let root = base.join(format!(
        "pair-cluster-{}-{}",
        std::process::id(),
        crate::util::now_ns()
    ));
    std::fs::create_dir_all(&root)?;
    let id_a = "1".repeat(32);
    let id_b = "2".repeat(32);
    let id_c = "3".repeat(32);
    let mut na = crate::testbed::make_node(
        "pa",
        &root,
        &id_a,
        "pair-a",
        "init-secret-A-only",
        crate::util::free_tcp_port()? as i64,
        1.0,
    )?;
    let mut nb = crate::testbed::make_node(
        "pb",
        &root,
        &id_b,
        "pair-b",
        "init-secret-B-only",
        crate::util::free_tcp_port()? as i64,
        1.0,
    )?;
    let mut nc = crate::testbed::make_node(
        "pc",
        &root,
        &id_c,
        "pair-c",
        "init-secret-C-only",
        crate::util::free_tcp_port()? as i64,
        1.0,
    )?;
    // 共享文件夹按现有「勾选设备授权」规则预先互认；口令初始各不相同且 manual_peers 为空，
    // 配对前无法握手——只靠一键配对把 B、C 拉进 A 所在的群组。
    na.cfg.folders[0].peers = vec![id_b.clone(), id_c.clone()];
    nb.cfg.folders[0].peers = vec![id_a.clone(), id_c.clone()];
    nc.cfg.folders[0].peers = vec![id_a.clone(), id_b.clone()];
    na.cfg.save()?;
    nb.cfg.save()?;
    nc.cfg.save()?;
    na.start(0.5)?;
    nb.start(0.5)?;
    nc.start(0.5)?;
    let secret_a_init = na.orch.as_ref().unwrap().session_config().cluster_secret;
    let secret_b_init = nb.orch.as_ref().unwrap().session_config().cluster_secret;

    let body = (|| -> Result<()> {
        let oa = na.orch.as_ref().unwrap();
        let ob = nb.orch.as_ref().unwrap();
        let oc = nc.orch.as_ref().unwrap();
        let addr_b = format!("127.0.0.1:{}", nb.cfg.sync_port);
        let addr_c = format!("127.0.0.1:{}", nc.cfg.sync_port);

        let do_pair = |from: &std::sync::Arc<crate::orchestrator::Orchestrator>,
                       to: &std::sync::Arc<crate::orchestrator::Orchestrator>,
                       addr: &str,
                       to_id: &str|
         -> Result<(String, String)> {
            let res = from.request_pair_at(to_id, Some(addr))?;
            let rid = res["request_id"].as_str().unwrap_or("").to_string();
            let sas = res["sas"].as_str().unwrap_or("").to_string();
            let arrived = wait_for(
                || {
                    to.snapshot()["pair_requests"]
                        .as_array()
                        .map(|arr| arr.iter().any(|r| r["request_id"].as_str() == Some(&rid)))
                        .unwrap_or(false)
                },
                Duration::from_secs(10),
            );
            if !arrived {
                return Err(anyhow::anyhow!("目标节点未收到配对请求"));
            }
            Ok((rid, sas))
        };

        write_file(&na.shared.join("pre-pair.txt"), b"pre-pair", None)?;
        std::thread::sleep(Duration::from_millis(1500));
        let isolated = !nb.shared.join("pre-pair.txt").exists()
            && !nc.shared.join("pre-pair.txt").exists()
            && secret_a_init != secret_b_init
            && secret_a_init != "init-secret-C-only";
        report.check(
            "一键配对前三台不同口令设备互不同步",
            isolated,
            "未配对设备发生了文件同步或初始口令相同",
        );

        // 1) A 向 B 发起。
        let (rid1, sas1) = do_pair(oa, ob, &addr_b, &id_b)?;
        let a_sent_has_sas = oa.snapshot()["sent_pair_requests"]
            .as_array()
            .map(|arr| arr.iter().any(|r| r["sas"].as_str() == Some(&sas1)))
            .unwrap_or(false);
        let b_item_ok = ob.snapshot()["pair_requests"]
            .as_array()
            .and_then(|arr| arr.iter().find(|r| r["request_id"].as_str() == Some(&rid1)).cloned())
            .map(|r| r.get("sas").is_none() && r.get("secret").is_none())
            .unwrap_or(false);
        report.check(
            "A 发起配对显示 6 位码，B 收到请求且不泄露答案码与口令",
            sas1.len() == 6 && a_sent_has_sas && b_item_ok,
            &format!("sas_len={} a_view={a_sent_has_sas} b_clean={b_item_ok}", sas1.len()),
        );

        // 2) 输错 1 次不改口令。
        let wrong = if sas1 == "000000" { "111111" } else { "000000" };
        let wrong_res = ob.accept_pair(&rid1, wrong);
        let wrong_kept = ob.session_config().cluster_secret == secret_b_init
            && oa.session_config().cluster_secret == secret_a_init
            && ob.snapshot()["pair_requests"]
                .as_array()
                .map(|a| a.len() == 1)
                .unwrap_or(false);
        report.check(
            "B 输入错误配对码被拒绝且双方口令不变",
            wrong_res.is_err() && wrong_kept,
            "错误配对码被放行或改动了口令",
        );

        // 3) 再错 4 次达到 5 次上限 → 作废请求并由签名拒绝帧通知 A 清等待。
        for _ in 0..4 {
            let _ = ob.accept_pair(&rid1, wrong);
        }
        let b_cleared = ob.snapshot()["pair_requests"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(false);
        let a_cleared = wait_for(
            || {
                oa.snapshot()["sent_pair_requests"]
                    .as_array()
                    .map(|arr| arr.iter().all(|r| r["request_id"].as_str() != Some(&rid1)))
                    .unwrap_or(false)
            },
            Duration::from_secs(10),
        );
        let still_unpaired = oa.snapshot()["peers"]
            .as_array()
            .and_then(|arr| arr.iter().find(|p| p["device_id"].as_str() == Some(&id_b)).cloned())
            .map(|p| p["paired"] != json!(true))
            .unwrap_or(true);
        report.check(
            "B 错码满 5 次作废请求，签名拒绝通知让 A 自动结束等待",
            b_cleared && a_cleared && still_unpaired && ob.session_config().cluster_secret == secret_b_init,
            &format!("b_cleared={b_cleared} a_cleared={a_cleared} still_unpaired={still_unpaired}"),
        );

        // 4) A 重新发起，B 输入正确码 → B 加入 A 群组并签名握手上线。
        let (rid2, sas2) = do_pair(oa, ob, &addr_b, &id_b)?;
        let acc_b = ob.accept_pair(&rid2, &sas2);
        let ab_online = wait_for(
            || peer_is_online_view(oa, &id_b) && peer_is_online_view(ob, &id_a),
            Duration::from_secs(20),
        );
        report.check(
            "B 输入正确 6 位码后配对成功，加入 A 群组并签名握手上线",
            acc_b.is_ok()
                && rid2 != rid1
                && ab_online
                && oa.session_config().cluster_secret == secret_a_init
                && ob.session_config().cluster_secret == secret_a_init,
            &format!("acc={:?} ab_online={ab_online}", acc_b.as_ref().err().map(|e| e.to_string())),
        );

        // 5) A 再与第三台 C 一键配对 → 三端口令一致，A/B 原有配对不被顶掉。
        let (rid_c, sas_c) = do_pair(oa, oc, &addr_c, &id_c)?;
        let acc_c = oc.accept_pair(&rid_c, &sas_c);
        let ac_online = wait_for(
            || peer_is_online_view(oa, &id_c) && peer_is_online_view(oc, &id_a),
            Duration::from_secs(20),
        );
        let mut ab_stays = true;
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(500));
            if !(peer_is_online_view(oa, &id_b) && peer_is_online_view(ob, &id_a)) {
                ab_stays = false;
            }
        }
        report.check(
            "A 再配对第三台 C 后三端口令一致，A 与 B 不被顶掉线",
            acc_c.is_ok()
                && ac_online
                && ab_stays
                && oa.session_config().cluster_secret == secret_a_init
                && ob.session_config().cluster_secret == secret_a_init
                && oc.session_config().cluster_secret == secret_a_init,
            &format!("acc_c={:?} ac_online={ac_online} ab_stays={ab_stays}", acc_c.as_ref().err().map(|e| e.to_string())),
        );

        // 6) 真实文件收敛：A→B、A→C、B→A（A-C 配对后 B 仍能回传 A）。
        write_file(&na.shared.join("hub-from-a.txt"), b"from-hub-a", None)?;
        write_file(&nb.shared.join("from-b-after-c.txt"), b"from-b-after-c", None)?;
        let sync_ok = wait_for(
            || {
                read(&nb.shared.join("hub-from-a.txt")).as_deref() == Some(b"from-hub-a")
                    && read(&nc.shared.join("hub-from-a.txt")).as_deref() == Some(b"from-hub-a")
                    && read(&na.shared.join("from-b-after-c.txt")).as_deref() == Some(b"from-b-after-c")
            },
            Duration::from_secs(45),
        );
        report.check(
            "多机配对后 A→B、A→C 与 B→A 文件真实同步收敛",
            sync_ok,
            "配对后文件未在预期节点到位",
        );

        // 7) 冲突分页查询与按文件夹总数口径。
        for i in 0..125 {
            oa.store
                .add_conflict(crate::testbed::SHARED_ID, &format!("c{i:03}.txt"), &format!("c{i:03} (冲突副本 X).txt"), "peer")
                .unwrap();
        }
        for i in 0..5 {
            oa.store
                .add_conflict("other-folder", &format!("d{i}.txt"), &format!("d{i} (冲突副本 X).txt"), "peer")
                .unwrap();
        }
        let p1 = oa.store.list_conflicts_page(Some(crate::testbed::SHARED_ID), 100, 0).unwrap_or_default();
        let p2 = oa.store.list_conflicts_page(Some(crate::testbed::SHARED_ID), 100, 100).unwrap_or_default();
        let count_ok = oa.store.count_conflicts_filtered(Some(crate::testbed::SHARED_ID)).unwrap_or(0) == 125
            && oa.store.count_conflicts_filtered(Some("other-folder")).unwrap_or(0) == 5
            && oa.store.count_conflicts_filtered(None).unwrap_or(0) == 130
            && p1.len() == 100
            && p2.len() == 25;
        for row in p1.iter().chain(p2.iter()) {
            let _ = oa.store.remove_conflict(row.id);
        }
        for row in oa.store.list_conflicts(Some("other-folder"), 100).unwrap_or_default() {
            let _ = oa.store.remove_conflict(row.id);
        }
        report.check(
            "冲突台账分页与按文件夹总数口径一致（125+5 条）",
            count_ok,
            "分页长度、offset 或筛选后 total 不符",
        );

        Ok(())
    })();

    na.stop();
    nb.stop();
    nc.stop();
    body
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

//! 本机双节点演示：真实 TCP/SQLite，A/B 双向同步 + 大文件进度。

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::testbed::{build_pair, tree_hashes, write_file};

pub fn run(base: &Path, duration: f64) -> Result<i32> {
    let base = crate::util::resolve_path(base);
    std::fs::create_dir_all(&base)?;
    let (mut a, mut b) = build_pair(&base, "demo", 1.0, "demo-secret")?;
    let root = a
        .data_dir
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or(&base)
        .to_path_buf();
    crate::logging::init(&root.join("logs"), false);

    println!("LanSync 双节点演示");
    println!("  A：{}", a.shared.display());
    println!("  B：{}", b.shared.display());
    println!("  工作目录：{}", root.display());
    println!();

    write_file(
        &a.shared.join("docs").join("大文件.bin"),
        &crate::identity::random_bytes(24 * 1024 * 1024),
        None,
    )?;
    write_file(&a.shared.join("from-a.txt"), b"hello from rust a\n", None)?;
    write_file(
        &b.shared.join("docs").join("readme.txt"),
        b"hello from rust b\n",
        None,
    )?;
    write_file(&b.shared.join("from-b.txt"), b"hello from rust b\n", None)?;

    a.start(0.5)?;
    b.start(0.5)?;

    let started = Instant::now();
    // infinity/NaN/超大时长会让 Duration::from_secs_f64 直接 panic，这里限制在合理范围。
    let secs = if duration.is_finite() {
        duration.clamp(5.0, 86_400.0)
    } else {
        60.0
    };
    let total = Duration::from_secs_f64(secs);
    let mut converged = false;
    while started.elapsed() < total {
        std::thread::sleep(Duration::from_secs(1));
        let same = tree_hashes(&a.shared) == tree_hashes(&b.shared);
        if same && !converged {
            converged = true;
            println!(
                "  [{:>3}s] 两棵目录树已收敛",
                started.elapsed().as_secs()
            );
        }
    }
    let same = tree_hashes(&a.shared) == tree_hashes(&b.shared);
    let hashes_a = tree_hashes(&a.shared);
    let big_ok = hashes_a.contains_key("docs/大文件.bin")
        && tree_hashes(&b.shared).contains_key("docs/大文件.bin");
    println!();
    println!(
        "进度：A 条目事件 {}，最大进度 {:.0}%",
        a.items_seen.load(std::sync::atomic::Ordering::Relaxed),
        *a.max_ratio.lock().unwrap() * 100.0
    );
    println!(
        "双向同步：{}；大文件 24MB：{}",
        if same { "通过" } else { "未收敛" },
        if big_ok { "通过" } else { "缺少" }
    );
    a.stop();
    b.stop();
    if same && big_ok {
        Ok(0)
    } else {
        Ok(1)
    }
}
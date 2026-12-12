//! 单元测试专用：所有测试产物只写项目 `.runtime/tmp/unit-tests/`。
//! 只在 `cargo test` 时编译。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn test_dir(name: &str) -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let project_root = manifest
        .parent()
        .and_then(|p| p.parent())
        .expect("project root");
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = project_root
        .join(".runtime")
        .join("tmp")
        .join("unit-tests")
        .join(format!("{name}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}
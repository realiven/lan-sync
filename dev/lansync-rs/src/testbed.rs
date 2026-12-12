//! 测试床：在一台机器上起两个真实节点（真实 TCP、真实 SQLite）。
//! selftest 与 demo 共用，确保演示与回归走同一条装配路径。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::config::Config;
use crate::hashing::hash_file;
use crate::orchestrator::Orchestrator;
use crate::util::{free_tcp_port, now_secs};

pub const SHARED_ID: &str = "shared";

pub struct Node {
    pub label: String,
    pub data_dir: PathBuf,
    pub shared: PathBuf,
    pub cfg: Config,
    pub orch: Option<Arc<Orchestrator>>,
    pub items_seen: Arc<AtomicUsize>,
    pub max_ratio: Arc<Mutex<f64>>,
    pub statuses: Arc<Mutex<HashSet<String>>>,
}

impl Node {
    pub fn start(&mut self, dial_interval: f64) -> Result<()> {
        let orch = Orchestrator::new(
            self.cfg.clone(),
            "testbed",
            false,
            Some(false),
            dial_interval,
        )?;
        let items_seen = Arc::clone(&self.items_seen);
        let max_ratio = Arc::clone(&self.max_ratio);
        let statuses = Arc::clone(&self.statuses);
        orch.bus.subscribe(Arc::new(move |event| {
            if event.get("type").and_then(|v| v.as_str()) != Some("items") {
                return;
            }
            let Some(items) = event.get("items").and_then(|v| v.as_array()) else {
                return;
            };
            for item in items {
                items_seen.fetch_add(1, Ordering::Relaxed);
                if let Some(status) = item.get("status").and_then(|v| v.as_str()) {
                    statuses.lock().unwrap().insert(status.to_string());
                }
                let size = item.get("size").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let done = item.get("done").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if size > 0.0 {
                    let ratio = (done / size).clamp(0.0, 1.0);
                    let mut max = max_ratio.lock().unwrap();
                    if ratio > *max {
                        *max = ratio;
                    }
                }
            }
        }));
        orch.start()?;
        self.orch = Some(orch);
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(orch) = self.orch.take() {
            orch.stop();
        }
    }
}

pub fn write_file(path: &Path, data: &[u8], mtime: Option<f64>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, data)?;
    if let Some(mtime) = mtime {
        let ns = (mtime * 1_000_000_000.0) as i64;
        crate::transfer::set_mtime_ns(path, ns)?;
    }
    Ok(())
}

pub fn tree_hashes(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    let cancel = std::sync::atomic::AtomicBool::new(false);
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
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains(".lansync") {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name);
            if let Ok(hash) = hash_file(&path, 512 * 1024, &cancel) {
                out.insert(rel, hash);
            }
        }
    }
    out
}

pub fn make_node(
    label: &str,
    base: &Path,
    device_id: &str,
    device_name: &str,
    secret: &str,
    sync_port: i64,
    scan_interval: f64,
) -> Result<Node> {
    let shared = base.join(label).join("shared");
    std::fs::create_dir_all(&shared)?;
    let data_dir = base.join(label).join("data");
    let mut cfg = Config::load(&data_dir)?;
    cfg.device_id = device_id.to_string();
    cfg.device_name = device_name.to_string();
    cfg.cluster_secret = secret.to_string();
    cfg.discovery_enabled = false;
    cfg.sync_port = sync_port;
    cfg.ui_port = free_tcp_port()? as i64;
    cfg.scan_interval = scan_interval;
    cfg.max_concurrency = 2;
    cfg.tombstone_days = 30;
    cfg.folders.clear();
    cfg.add_folder(
        &shared.to_string_lossy(),
        Some("共享测试"),
        Some(SHARED_ID),
    )?;
    cfg.save()?;
    Ok(Node {
        label: label.to_string(),
        data_dir,
        shared,
        cfg,
        orch: None,
        items_seen: Arc::new(AtomicUsize::new(0)),
        max_ratio: Arc::new(Mutex::new(0.0)),
        statuses: Arc::new(Mutex::new(HashSet::new())),
    })
}

pub fn build_pair(
    base: &Path,
    prefix: &str,
    scan_interval: f64,
    secret: &str,
) -> Result<(Node, Node)> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut root = base.join(format!("{prefix}-{stamp}-{}", std::process::id()));
    let mut suffix = 1;
    while root.exists() {
        root = base.join(format!(
            "{prefix}-{stamp}-{}-{suffix}",
            std::process::id()
        ));
        suffix += 1;
    }
    std::fs::create_dir_all(&root)?;

    let mut a = make_node(
        "a",
        &root,
        &"a".repeat(32),
        "selftest-a",
        secret,
        free_tcp_port()? as i64,
        scan_interval,
    )?;
    let b = make_node(
        "b",
        &root,
        &"b".repeat(32),
        "selftest-b",
        secret,
        free_tcp_port()? as i64,
        scan_interval,
    )?;
    a.cfg.manual_peers = vec![format!("127.0.0.1:{}", b.cfg.sync_port)];
    a.cfg.save()?;
    Ok((a, b))
}

pub fn wait_for<F: FnMut() -> bool>(mut predicate: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

pub fn restart(nodes: &mut [&mut Node], dial_interval: f64) -> Result<()> {
    for node in nodes.iter_mut() {
        node.stop();
    }
    for node in nodes.iter_mut() {
        node.start(dial_interval)?;
    }
    Ok(())
}

pub fn unique_stamp() -> String {
    let _ = now_secs();
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}
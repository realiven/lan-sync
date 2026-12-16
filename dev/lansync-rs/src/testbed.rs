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

fn unique_root(base: &Path, prefix: &str) -> PathBuf {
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
    root
}

pub fn build_pair(
    base: &Path,
    prefix: &str,
    scan_interval: f64,
    secret: &str,
) -> Result<(Node, Node)> {
    let root = unique_root(base, prefix);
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
    let mut b = make_node(
        "b",
        &root,
        &"b".repeat(32),
        "selftest-b",
        secret,
        free_tcp_port()? as i64,
        scan_interval,
    )?;
    // 默认拒绝：测试装配直接互相授权，模拟双方已接受共享。
    a.cfg.folders[0].peers = vec![b.cfg.device_id.clone()];
    b.cfg.folders[0].peers = vec![a.cfg.device_id.clone()];
    // 真实产品两端都会主动拨号；测试也保持双向，才能覆盖“被动端恢复后
    // 主动把文件推回去”这类场景。
    a.cfg.manual_peers = vec![format!("127.0.0.1:{}", b.cfg.sync_port)];
    b.cfg.manual_peers = vec![format!("127.0.0.1:{}", a.cfg.sync_port)];
    a.cfg.save()?;
    b.cfg.save()?;
    Ok((a, b))
}

/// 给节点追加一个共享文件夹（多文件夹场景），返回磁盘路径。
pub fn authorize_folder(node: &mut Node, folder_id: &str, peer_ids: &[String]) -> Result<()> {
    let folder = node
        .cfg
        .folder_mut(folder_id)
        .ok_or_else(|| anyhow::anyhow!("文件夹不存在: {folder_id}"))?;
    folder.peers = peer_ids.to_vec();
    folder.pending.clear();
    node.cfg.save()
}
pub fn add_shared_folder(node: &mut Node, id: &str, name: &str) -> Result<PathBuf> {
    let path = node
        .shared
        .parent()
        .ok_or_else(|| anyhow::anyhow!("节点缺少父目录"))?
        .join(id);
    std::fs::create_dir_all(&path)?;
    node.cfg
        .add_folder(&path.to_string_lossy(), Some(name), Some(id))?;
    node.cfg.save()?;
    Ok(path)
}

/// 三节点全互联装配（真实 TCP、真实 SQLite）。用于多设备并发验证。
///
/// 手动对端写成全互联，避免依赖组播发现；握手阶段会按 device_id
/// 去重，每条设备对只会保留一条会话。
pub fn build_trio(
    base: &Path,
    prefix: &str,
    scan_interval: f64,
    secret: &str,
) -> Result<(Node, Node, Node)> {
    let root = unique_root(base, prefix);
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
    let mut b = make_node(
        "b",
        &root,
        &"b".repeat(32),
        "selftest-b",
        secret,
        free_tcp_port()? as i64,
        scan_interval,
    )?;
    let mut c = make_node(
        "c",
        &root,
        &"c".repeat(32),
        "selftest-c",
        secret,
        free_tcp_port()? as i64,
        scan_interval,
    )?;
    let addr = |node: &Node| format!("127.0.0.1:{}", node.cfg.sync_port);
    // 默认拒绝：测试装配直接互相授权，模拟三方都已接受共享。
    a.cfg.folders[0].peers = vec![b.cfg.device_id.clone(), c.cfg.device_id.clone()];
    b.cfg.folders[0].peers = vec![a.cfg.device_id.clone(), c.cfg.device_id.clone()];
    c.cfg.folders[0].peers = vec![a.cfg.device_id.clone(), b.cfg.device_id.clone()];
    a.cfg.manual_peers = vec![addr(&b), addr(&c)];
    b.cfg.manual_peers = vec![addr(&a), addr(&c)];
    c.cfg.manual_peers = vec![addr(&a), addr(&b)];
    a.cfg.save()?;
    b.cfg.save()?;
    c.cfg.save()?;
    Ok((a, b, c))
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
//! 同步引擎：一次 TCP 会话内完成双向协商与传输。
//!
//! 裁决模型是三方比较（本地清单、对端清单、上次同步基线）：
//! - 只有一侧相对基线变化 → 干净的单向更新；
//! - 两侧都变化且内容不同 → 冲突，按 mtime 决胜，败者隔离为冲突副本；
//! - 删除只有在墓碑 hash 与本地文件一致时才执行。
//!
//! 线程模型：一个读线程按 stream_id 把分块分发给对应 sink；动作由
//! 固定数量的 worker 线程执行；所有帧写入经同一把写锁串行化。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use blake2::digest::Update;
use blake2::Digest;
use serde_json::{json, Value};

use crate::config::FolderConfig;
use crate::hashing::{new_hasher, HashError, Hasher, CHUNK};
use crate::protocol::{
    get_bool, get_i64, get_str, get_string_list, Frame, FrameReader, FrameWriter, PeerInfo,
};
use crate::progress::ItemManager;
use crate::scanner::ScanResult;
use crate::store::Store;
use crate::transfer::{quarantine_existing, AtomicWriter};
use crate::trash::Trash;
use crate::util::{case_collision, prune_conflicts, prune_empty_dirs, safe_join, now_ns};

pub const MANIFEST_PAGE: usize = 1500;
pub const CONFLICT_WINDOW_NS: i64 = 2 * 1024 * 1024 * 1024; // 2 秒
pub const CLOCK_SKEW_NS: i64 = 300 * 1024 * 1024 * 1024; // 5 分钟

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryView {
    pub size: i64,
    pub mtime_ns: i64,
    pub hash: String,
}

#[derive(Clone, Debug, Default)]
pub struct Action {
    pub op: String,
    pub path: String,
    pub size: i64,
    pub mtime_ns: i64,
    pub hash: String,
    pub conflict: bool,
    pub prev_hash: String,
}

impl Action {
    pub fn to_msg(&self) -> Value {
        json!({
            "op": self.op,
            "path": self.path,
            "size": self.size,
            "mtime_ns": self.mtime_ns,
            "hash": self.hash,
            "conflict": self.conflict,
            "prev_hash": self.prev_hash,
        })
    }
}

#[derive(Default)]
pub struct SessionStats {
    pub pushed: AtomicU64,
    pub pulled: AtomicU64,
    pub deleted: AtomicU64,
    pub conflicts: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub bytes_received: AtomicU64,
    pub failed: AtomicU64,
    pub folders: AtomicU64,
}

impl SessionStats {
    pub fn summary(&self) -> Value {
        json!({
            "pushed": self.pushed.load(Ordering::Relaxed),
            "pulled": self.pulled.load(Ordering::Relaxed),
            "deleted": self.deleted.load(Ordering::Relaxed),
            "conflicts": self.conflicts.load(Ordering::Relaxed),
            "bytes_sent": self.bytes_sent.load(Ordering::Relaxed),
            "bytes_received": self.bytes_received.load(Ordering::Relaxed),
            "failed": self.failed.load(Ordering::Relaxed),
        })
    }

    pub fn any(&self) -> bool {
        self.pushed.load(Ordering::Relaxed) > 0
            || self.pulled.load(Ordering::Relaxed) > 0
            || self.deleted.load(Ordering::Relaxed) > 0
            || self.conflicts.load(Ordering::Relaxed) > 0
            || self.failed.load(Ordering::Relaxed) > 0
    }
}

/// 会话所需的配置快照（避免跨线程持有 Config 锁）。
#[derive(Clone)]
pub struct SessionConfig {
    pub device_id: String,
    pub device_name: String,
    pub cluster_secret: String,
    pub chunk_size: usize,
    pub max_concurrency: usize,
    pub max_conflicts: i64,
    pub sync_port: i64,
    pub multicast_group: String,
    pub multicast_port: i64,
    pub folders: Vec<FolderConfig>,
}

/// 引擎与编排器之间的接口，保持会话逻辑可独立测试。
pub trait SyncHost: Send + Sync {
    fn session_config(&self) -> SessionConfig;
    fn store(&self) -> &Store;
    fn items(&self) -> &ItemManager;
    fn bus(&self) -> &crate::progress::EventBus;
    fn trash(&self) -> &Trash;
    fn ensure_manifest(&self, folder: &FolderConfig) -> Result<ScanResult>;
    fn matcher_for(&self, folder: &FolderConfig) -> crate::ignore::IgnoreMatcher;
    fn pending_deletions(&self, folder_id: &str) -> HashSet<String>;
    fn peer_allowed(&self, folder: &FolderConfig, device_id: &str) -> bool;
    fn accept_peer(&self, peer: &PeerInfo, address: &str) -> bool;
    fn note_peer(&self, peer: &PeerInfo, address: Option<&str>);
    fn begin_session(&self, device_id: &str) -> bool;
    fn end_session(&self, device_id: &str);
    fn after_session(&self, peer: &PeerInfo, stats: &SessionStats);
    fn log(&self, level: &str, message: &str);
    fn set_sync_port(&self, port: i64);
    fn dial_candidates(&self) -> Vec<(String, i64, Option<String>)>;
    fn note_peer_error(&self, key: &str, message: &str);
}

pub fn choose_winner(local: &EntryView, remote: &EntryView, now_ns: i64) -> &'static str {
    let l_future = local.mtime_ns > now_ns + CLOCK_SKEW_NS;
    let r_future = remote.mtime_ns > now_ns + CLOCK_SKEW_NS;
    if l_future != r_future {
        return if l_future { "remote" } else { "local" };
    }
    let delta = local.mtime_ns - remote.mtime_ns;
    if delta > CONFLICT_WINDOW_NS {
        return "local";
    }
    if delta < -CONFLICT_WINDOW_NS {
        return "remote";
    }
    if (local.size, &local.hash) >= (remote.size, &remote.hash) {
        "local"
    } else {
        "remote"
    }
}

pub fn decide(
    local: &HashMap<String, EntryView>,
    remote: &HashMap<String, EntryView>,
    local_tombs: &HashMap<String, (i64, String)>,
    remote_tombs: &HashMap<String, (i64, String)>,
    base: &BTreeMap<String, String>,
    now_ns: i64,
    suppress_pull: &HashSet<String>,
    suppress_push: &HashSet<String>,
) -> (Vec<Action>, BTreeMap<String, String>) {
    let mut actions = Vec::new();
    let mut agree = BTreeMap::new();
    let paths: BTreeSet<&String> = local.keys().chain(remote.keys()).collect();
    for path in paths {
        let l = local.get(path);
        let r = remote.get(path);
        let b = base.get(path);
        match (l, r) {
            (Some(l), Some(r)) => {
                if l.hash == r.hash {
                    agree.insert(path.clone(), l.hash.clone());
                    continue;
                }
                let l_changed = b.is_none() || &l.hash != b.unwrap();
                let r_changed = b.is_none() || &r.hash != b.unwrap();
                if b.is_some() && !l_changed {
                    actions.push(Action {
                        op: "pull".into(),
                        path: path.clone(),
                        size: r.size,
                        mtime_ns: r.mtime_ns,
                        hash: r.hash.clone(),
                        conflict: false,
                        prev_hash: l.hash.clone(),
                    });
                } else if b.is_some() && !r_changed {
                    actions.push(Action {
                        op: "push".into(),
                        path: path.clone(),
                        size: l.size,
                        mtime_ns: l.mtime_ns,
                        hash: l.hash.clone(),
                        ..Default::default()
                    });
                } else if choose_winner(l, r, now_ns) == "local" {
                    actions.push(Action {
                        op: "push".into(),
                        path: path.clone(),
                        size: l.size,
                        mtime_ns: l.mtime_ns,
                        hash: l.hash.clone(),
                        conflict: true,
                        ..Default::default()
                    });
                } else {
                    actions.push(Action {
                        op: "pull".into(),
                        path: path.clone(),
                        size: r.size,
                        mtime_ns: r.mtime_ns,
                        hash: r.hash.clone(),
                        conflict: true,
                        prev_hash: l.hash.clone(),
                    });
                }
            }
            (Some(l), None) => {
                if let Some((_, tomb_hash)) = remote_tombs.get(path) {
                    let unchanged = &l.hash == tomb_hash || b.is_some_and(|base_hash| &l.hash == base_hash);
                    if unchanged {
                        actions.push(Action {
                            op: "delete_local".into(),
                            path: path.clone(),
                            size: l.size,
                            mtime_ns: l.mtime_ns,
                            hash: l.hash.clone(),
                            ..Default::default()
                        });
                    } else {
                        actions.push(Action {
                            op: "push".into(),
                            path: path.clone(),
                            size: l.size,
                            mtime_ns: l.mtime_ns,
                            hash: l.hash.clone(),
                            conflict: true,
                            ..Default::default()
                        });
                    }
                } else if blocked(path, suppress_push) {
                    continue;
                } else {
                    actions.push(Action {
                        op: "push".into(),
                        path: path.clone(),
                        size: l.size,
                        mtime_ns: l.mtime_ns,
                        hash: l.hash.clone(),
                        ..Default::default()
                    });
                }
            }
            (None, Some(r)) => {
                if let Some((_, tomb_hash)) = local_tombs.get(path) {
                    let unchanged = &r.hash == tomb_hash || b.is_some_and(|base_hash| &r.hash == base_hash);
                    if unchanged {
                        actions.push(Action {
                            op: "delete_remote".into(),
                            path: path.clone(),
                            size: r.size,
                            mtime_ns: r.mtime_ns,
                            hash: r.hash.clone(),
                            ..Default::default()
                        });
                    } else {
                        actions.push(Action {
                            op: "pull".into(),
                            path: path.clone(),
                            size: r.size,
                            mtime_ns: r.mtime_ns,
                            hash: r.hash.clone(),
                            conflict: true,
                            ..Default::default()
                        });
                    }
                } else if blocked(path, suppress_pull) {
                    continue;
                } else {
                    actions.push(Action {
                        op: "pull".into(),
                        path: path.clone(),
                        size: r.size,
                        mtime_ns: r.mtime_ns,
                        hash: r.hash.clone(),
                        ..Default::default()
                    });
                }
            }
            (None, None) => {}
        }
    }
    (actions, agree)
}

fn blocked(path: &str, patterns: &HashSet<String>) -> bool {
    for pattern in patterns {
        if pattern.is_empty() {
            continue;
        }
        if path == pattern
            || path.starts_with(&format!("{}/", pattern.trim_end_matches('/')))
        {
            return true;
        }
    }
    false
}

enum WaiterMsg {
    Value(Value),
    Error(String),
}

struct PullSink {
    writer: AtomicWriter,
    hasher: Hasher,
    received: i64,
    item_key: String,
}

impl PullSink {
    fn feed(&mut self, data: &[u8]) -> std::io::Result<i64> {
        self.writer.write(data)?;
        Update::update(&mut self.hasher, data);
        self.received += data.len() as i64;
        Ok(self.received)
    }

    fn digest(&self) -> String {
        hex::encode(self.hasher.clone().finalize())
    }
}

struct IncomingPush {
    dest: std::path::PathBuf,
    root: std::path::PathBuf,
    folder_id: String,
    relpath: String,
    expected_size: i64,
    expected_hash: String,
    mtime_ns: i64,
    conflict: bool,
    device_name: String,
    expected_local_hash: String,
    writer: AtomicWriter,
    hasher: Hasher,
    received: i64,
    item_key: String,
}

impl IncomingPush {
    fn feed(&mut self, data: &[u8]) -> std::io::Result<i64> {
        self.writer.write(data)?;
        Update::update(&mut self.hasher, data);
        self.received += data.len() as i64;
        Ok(self.received)
    }

    fn abort(&mut self) {
        self.writer.abort();
    }

    /// 返回 (ok, error, conflict_path)。
    fn finalize(mut self) -> (bool, String, Option<String>) {
        let digest = hex::encode(self.hasher.finalize());
        if self.received != self.expected_size {
            self.writer.abort();
            return (
                false,
                format!("size mismatch {}/{}", self.received, self.expected_size),
                None,
            );
        }
        if digest != self.expected_hash {
            self.writer.abort();
            return (false, "hash mismatch".to_string(), None);
        }
        let mut conflict_rel = None;
        let mut needs_conflict = self.conflict;
        if let Some(collision) = case_collision(&self.dest) {
            self.writer.abort();
            return (
                false,
                format!(
                    "大小写冲突：磁盘上已有 {}，请人工统一",
                    collision
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                None,
            );
        }
        if !needs_conflict && self.dest.exists() {
            let actual = hash_file_blocking(&self.dest).ok();
            if actual.is_none()
                || self.expected_local_hash.is_empty()
                || actual.as_deref() != Some(self.expected_local_hash.as_str())
            {
                needs_conflict = true;
            }
        }
        if needs_conflict {
            match quarantine_existing(&self.dest, &self.root, &self.device_name) {
                Ok(path) => conflict_rel = path,
                Err(err) => {
                    self.writer.abort();
                    return (false, err, None);
                }
            }
        }
        if let Err(err) = self.writer.commit(Some(self.mtime_ns)) {
            return (false, err.to_string(), conflict_rel);
        }
        (true, String::new(), conflict_rel)
    }
}

fn hash_file_blocking(path: &Path) -> std::io::Result<String> {
    let cancel = AtomicBool::new(false);
    match crate::hashing::hash_file(path, CHUNK, &cancel) {
        Ok(hash) => Ok(hash),
        Err(HashError::Cancelled) => Err(std::io::Error::other("cancelled")),
        Err(HashError::Io(err)) => Err(err),
    }
}

pub struct SyncSession {
    host: Arc<dyn SyncHost>,
    cfg: SessionConfig,
    pub peer: PeerInfo,
    is_initiator: bool,
    reader: Mutex<Option<FrameReader>>,
    writer: Arc<Mutex<FrameWriter>>,
    waiters: Mutex<HashMap<String, mpsc::SyncSender<WaiterMsg>>>,
    control: Mutex<VecDeque<Value>>,
    control_cv: Condvar,
    pull_sinks: Mutex<HashMap<u32, PullSink>>,
    push_sinks: Mutex<HashMap<u32, IncomingPush>>,
    closed: AtomicBool,
    error: Mutex<Option<String>>,
    next_sid: AtomicU32,
    pub stats: SessionStats,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
    ping_handle: Mutex<Option<JoinHandle<()>>>,
    worker_handles: Mutex<Vec<JoinHandle<()>>>,
}

impl SyncSession {
    pub fn new(
        host: Arc<dyn SyncHost>,
        reader: FrameReader,
        writer: FrameWriter,
        peer: PeerInfo,
        is_initiator: bool,
    ) -> Arc<Self> {
        let cfg = host.session_config();
        Arc::new(Self {
            host,
            cfg,
            peer,
            is_initiator,
            reader: Mutex::new(Some(reader)),
            writer: Arc::new(Mutex::new(writer)),
            waiters: Mutex::new(HashMap::new()),
            control: Mutex::new(VecDeque::new()),
            control_cv: Condvar::new(),
            pull_sinks: Mutex::new(HashMap::new()),
            push_sinks: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            error: Mutex::new(None),
            next_sid: AtomicU32::new(1),
            stats: SessionStats::default(),
            reader_handle: Mutex::new(None),
            ping_handle: Mutex::new(None),
            worker_handles: Mutex::new(Vec::new()),
        })
    }

    // ------------------------------------------------------------------ 基建
    fn start(self: &Arc<Self>) {
        if let Some(reader) = self.reader.lock().unwrap().take() {
            let this = Arc::clone(self);
            let handle = std::thread::Builder::new()
                .name("lansync-session-reader".into())
                .spawn(move || this.reader_loop(reader))
                .ok();
            *self.reader_handle.lock().unwrap() = handle;
        }
        let this = Arc::clone(self);
        let handle = std::thread::Builder::new()
            .name("lansync-session-ping".into())
            .spawn(move || this.ping_loop())
            .ok();
        *self.ping_handle.lock().unwrap() = handle;
    }

    fn spawn_worker<F>(&self, name: &str, job: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let handle = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(job)
            .ok();
        if let Some(handle) = handle {
            self.worker_handles.lock().unwrap().push(handle);
        }
    }

    fn send_json(&self, value: &Value, gz: bool) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        writer.write_json(value, gz).map_err(|e| anyhow!(e))
    }

    fn send_chunk(&self, sid: u32, data: &[u8]) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        writer.write_chunk(sid, data).map_err(|e| anyhow!(e))
    }

    fn flush(&self) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        writer.flush().map_err(|e| anyhow!(e))
    }

    fn next_sid(&self) -> u32 {
        self.next_sid.fetch_add(1, Ordering::Relaxed)
    }

    fn set_error(&self, message: impl Into<String>) {
        let message = message.into();
        let mut error = self.error.lock().unwrap();
        if error.is_none() {
            *error = Some(message);
        }
        self.control_cv.notify_all();
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut waiters = self.waiters.lock().unwrap();
        for (_, tx) in waiters.drain() {
            let _ = tx.send(WaiterMsg::Error("session closed".to_string()));
        }
        drop(waiters);
        self.control_cv.notify_all();
        let mut pull_sinks = self.pull_sinks.lock().unwrap();
        for sink in pull_sinks.values_mut() {
            sink.writer.abort();
        }
        pull_sinks.clear();
        drop(pull_sinks);
        let mut push_sinks = self.push_sinks.lock().unwrap();
        for sink in push_sinks.values_mut() {
            sink.abort();
        }
        push_sinks.clear();
        drop(push_sinks);
        if let Ok(writer) = self.writer.lock() {
            writer.shutdown();
        }
    }

    fn register_waiter(&self, kind: &str, key: &str) -> mpsc::Receiver<WaiterMsg> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.waiters
            .lock()
            .unwrap()
            .insert(format!("{kind}:{key}"), tx);
        rx
    }

    fn resolve(&self, kind: &str, key: &str, value: Value) {
        if let Some(tx) = self
            .waiters
            .lock()
            .unwrap()
            .remove(&format!("{kind}:{key}"))
        {
            let _ = tx.send(WaiterMsg::Value(value));
        }
    }

    fn wait(
        &self,
        kind: &str,
        key: &str,
        timeout: Duration,
        what: &str,
    ) -> Result<Value> {
        let rx = self.register_waiter(kind, key);
        match rx.recv_timeout(timeout) {
            Ok(WaiterMsg::Value(value)) => Ok(value),
            Ok(WaiterMsg::Error(err)) => Err(anyhow!(err)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.waiters
                    .lock()
                    .unwrap()
                    .remove(&format!("{kind}:{key}"));
                Err(anyhow!("{what} 超时"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(anyhow!("{what} 连接已关闭")),
        }
    }

    fn control_message(&self, timeout: Duration) -> Result<Value> {
        if let Some(err) = self.error.lock().unwrap().clone() {
            return Err(anyhow!(err));
        }
        let deadline = Instant::now() + timeout;
        let mut queue = self.control.lock().unwrap();
        loop {
            if let Some(msg) = queue.pop_front() {
                if get_str(&msg, "type") == "error" {
                    return Err(anyhow!(non_empty(
                        &get_str(&msg, "message"),
                        "peer error"
                    )));
                }
                return Ok(msg);
            }
            if self.closed.load(Ordering::SeqCst) {
                return Err(anyhow!("connection closed"));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(anyhow!("等待对端消息超时"));
            }
            let remaining = deadline - now;
            let (next, result) = self
                .control_cv
                .wait_timeout(queue, remaining)
                .map_err(|_| anyhow!("session lock poisoned"))?;
            queue = next;
            if result.timed_out() && queue.is_empty() {
                return Err(anyhow!("等待对端消息超时"));
            }
        }
    }

    // ------------------------------------------------------------------ 读循环
    fn reader_loop(&self, mut reader: FrameReader) {
        loop {
            if self.closed.load(Ordering::SeqCst) {
                break;
            }
            match reader.read_frame() {
                Ok(Frame::Chunk { sid, data }) => {
                    let mut sinks = self.pull_sinks.lock().unwrap();
                    if let Some(sink) = sinks.get_mut(&sid) {
                        if let Err(err) = sink.feed(&data) {
                            self.set_error(format!("写入接收文件失败: {err}"));
                            break;
                        }
                        let received = sink.received;
                        let item_key = sink.item_key.clone();
                        drop(sinks);
                        self.host.items().advance(&item_key, received);
                        continue;
                    }
                    drop(sinks);
                    let mut sinks = self.push_sinks.lock().unwrap();
                    if let Some(sink) = sinks.get_mut(&sid) {
                        if let Err(err) = sink.feed(&data) {
                            self.set_error(format!("写入接收文件失败: {err}"));
                            break;
                        }
                        let received = sink.received;
                        let item_key = sink.item_key.clone();
                        drop(sinks);
                        self.host.items().advance(&item_key, received);
                    }
                }
                Ok(Frame::Json(msg)) => {
                    if !self.dispatch(msg) {
                        break;
                    }
                }
                Err(err) => {
                    if !self.closed.load(Ordering::SeqCst) {
                        self.host.log("WARNING", &format!("对端读取失败：{err}"));
                    }
                    self.set_error(err.to_string());
                    break;
                }
            }
        }
        self.closed.store(true, Ordering::SeqCst);
        self.control_cv.notify_all();
        let mut waiters = self.waiters.lock().unwrap();
        for (_, tx) in waiters.drain() {
            let _ = tx.send(WaiterMsg::Error("connection closed".to_string()));
        }
    }

    fn dispatch(&self, msg: Value) -> bool {
        let kind = get_str(&msg, "type");
        match kind.as_str() {
            "ack" => {
                let sid = get_i64(&msg, "sid") as u32;
                self.resolve("ack", &sid.to_string(), msg);
            }
            "pull_meta" => {
                let sid = get_i64(&msg, "sid") as u32;
                self.resolve("meta", &sid.to_string(), msg);
            }
            "pull_end" => {
                let sid = get_i64(&msg, "sid") as u32;
                self.resolve("pull_done", &sid.to_string(), msg);
            }
            "delete_ack" => {
                let path = get_str(&msg, "path");
                self.resolve("delete", &path, msg);
            }
            "error" => {
                self.set_error(non_empty(&get_str(&msg, "message"), "peer error"));
                self.control.lock().unwrap().push_back(msg);
                self.control_cv.notify_all();
            }
            "ping" => {
                if let Err(err) = self.send_json(&json!({"type": "pong"}), false) {
                    self.set_error(err.to_string());
                    return false;
                }
            }
            "pong" => {}
            "push_open" => {
                if let Err(err) = self.accept_push(&msg) {
                    let sid = get_i64(&msg, "sid") as u32;
                    let _ = self.send_json(
                        &json!({"type": "ack", "sid": sid, "ok": false, "error": err.to_string()}),
                        false,
                    );
                }
            }
            "push_end" => {
                let this = unsafe { self.arc_self() };
                let msg_clone = msg.clone();
                self.spawn_worker("lansync-finish-push", move || {
                    this.finish_push(&msg_clone);
                });
            }
            "pull_open" => {
                let this = unsafe { self.arc_self() };
                let msg_clone = msg.clone();
                self.spawn_worker("lansync-serve-pull", move || {
                    this.serve_pull(&msg_clone);
                });
            }
            "delete" => {
                let this = unsafe { self.arc_self() };
                let msg_clone = msg.clone();
                self.spawn_worker("lansync-remote-delete", move || {
                    this.apply_remote_delete(&msg_clone);
                });
            }
            _ => {
                self.control.lock().unwrap().push_back(msg);
                self.control_cv.notify_all();
            }
        }
        true
    }

    /// 从 &self 取得 Arc<Self>：SyncSession 只通过 Arc 创建，
    /// 生命周期由各线程持有的 Arc 保证。
    unsafe fn arc_self(&self) -> Arc<SyncSession> {
        let ptr = self as *const SyncSession;
        Arc::increment_strong_count(ptr);
        Arc::from_raw(ptr)
    }

    fn ping_loop(&self) {
        while !self.closed.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(20));
            if self.closed.load(Ordering::SeqCst) {
                break;
            }
            if self.send_json(&json!({"type": "ping"}), false).is_err() {
                break;
            }
        }
    }

    // ------------------------------------------------------------------ 授权
    fn shared_folders(&self) -> Vec<FolderConfig> {
        if self.peer.device_id == self.cfg.device_id {
            return Vec::new();
        }
        self.cfg
            .folders
            .iter()
            .filter(|folder| {
                folder.enabled
                    && self.peer.folders.contains(&folder.id)
                    && self.host.peer_allowed(folder, &self.peer.device_id)
            })
            .cloned()
            .collect()
    }

    fn authorized_folder(&self, folder_id: &str) -> Result<FolderConfig> {
        let folder = self
            .cfg
            .folders
            .iter()
            .find(|f| f.id == folder_id)
            .cloned()
            .ok_or_else(|| anyhow!("未知共享文件夹: {folder_id}"))?;
        if !folder.enabled {
            return Err(anyhow!("共享文件夹已停用: {folder_id}"));
        }
        if !self.peer.folders.contains(&folder.id) {
            return Err(anyhow!("对端未声明共享: {folder_id}"));
        }
        if !self.host.peer_allowed(&folder, &self.peer.device_id) {
            return Err(anyhow!("对端不在该文件夹的信任列表: {folder_id}"));
        }
        Ok(folder)
    }

    fn locally_ignored(&self, folder: &FolderConfig, relpath: &str, size: i64) -> bool {
        self.host
            .matcher_for(folder)
            .ignored_path(relpath, size.max(0) as u64)
    }

    // ------------------------------------------------------------------ 发起方
    pub fn run_initiator(self: &Arc<Self>) -> Result<()> {
        self.start();
        let result = (|| -> Result<()> {
            let folders = self.shared_folders();
            for folder in folders {
                self.sync_folder(&folder)?;
                self.stats.folders.fetch_add(1, Ordering::Relaxed);
            }
            let _ = self.send_json(&json!({"type": "bye"}), false);
            Ok(())
        })();
        self.close();
        result
    }

    fn sync_folder(&self, folder: &FolderConfig) -> Result<()> {
        self.host.log(
            "INFO",
            &format!("开始同步 [{}] ↔ {}", folder.name, self.peer.device_name),
        );
        let before = (
            self.stats.pushed.load(Ordering::Relaxed),
            self.stats.pulled.load(Ordering::Relaxed),
            self.stats.deleted.load(Ordering::Relaxed),
            self.stats.conflicts.load(Ordering::Relaxed),
            self.stats.failed.load(Ordering::Relaxed),
        );
        let scan = self.host.ensure_manifest(folder)?;
        let local: HashMap<String, EntryView> = scan
            .manifest
            .iter()
            .map(|(path, entry)| {
                (
                    path.clone(),
                    EntryView {
                        size: entry.size,
                        mtime_ns: entry.mtime_ns,
                        hash: entry.hash.clone(),
                    },
                )
            })
            .collect();
        let mut unknown = scan.excluded.clone();
        unknown.extend(scan.unreadable.iter().cloned());
        let local_tombs: HashMap<String, (i64, String)> = self
            .host
            .store()
            .list_tombstones(&folder.id)?
            .into_iter()
            .map(|(path, tomb)| (path, (tomb.deleted_at_ns, tomb.last_hash)))
            .collect();
        let base = self.host.store().get_base_map(&folder.id, &self.peer.device_id)?;

        self.send_json(
            &json!({"type": "manifest_req", "folder_id": folder.id}),
            false,
        )?;

        let mut remote: HashMap<String, EntryView> = HashMap::new();
        let mut remote_tombs: HashMap<String, (i64, String)> = HashMap::new();
        let mut remote_pending: HashSet<String> = HashSet::new();
        let mut pages = 0i64;
        loop {
            let msg = self.control_message(Duration::from_secs(600))?;
            if get_str(&msg, "type") != "manifest_page" {
                continue;
            }
            if get_str(&msg, "folder_id") != folder.id {
                continue;
            }
            pages += 1;
            if let Some(rows) = msg.get("entries").and_then(|v| v.as_array()) {
                for row in rows {
                    let Some(items) = row.as_array() else {
                        continue;
                    };
                    if items.len() < 4 {
                        continue;
                    }
                    let path = items[0].as_str().unwrap_or("").to_string();
                    if path.is_empty() {
                        continue;
                    }
                    remote.insert(
                        path,
                        EntryView {
                            size: items[1].as_i64().unwrap_or(0),
                            mtime_ns: items[2].as_i64().unwrap_or(0),
                            hash: items[3].as_str().unwrap_or("").to_string(),
                        },
                    );
                }
            }
            if pages == 1 {
                if let Some(rows) = msg.get("tombstones").and_then(|v| v.as_array()) {
                    for row in rows {
                        let Some(items) = row.as_array() else {
                            continue;
                        };
                        if items.len() < 3 {
                            continue;
                        }
                        let path = items[0].as_str().unwrap_or("").to_string();
                        if path.is_empty() {
                            continue;
                        }
                        remote_tombs.insert(
                            path,
                            (
                                items[1].as_i64().unwrap_or(0),
                                items[2].as_str().unwrap_or("").to_string(),
                            ),
                        );
                    }
                }
                remote_pending = get_string_list(&msg, "pending").into_iter().collect();
            }
            let total = get_i64(&msg, "total").max(1);
            if pages >= total {
                break;
            }
        }

        let matcher = self.host.matcher_for(folder);
        remote.retain(|path, entry| !matcher.ignored_path(path, entry.size.max(0) as u64));

        let mut suppress_pull = self.host.pending_deletions(&folder.id);
        suppress_pull.extend(unknown.iter().cloned());
        let mut suppress_push = remote_pending;
        suppress_push.extend(unknown.iter().cloned());
        let (actions, agree) = decide(
            &local,
            &remote,
            &local_tombs,
            &remote_tombs,
            &base,
            now_ns(),
            &suppress_pull,
            &suppress_push,
        );
        if !actions.is_empty() {
            let push_count = actions.iter().filter(|a| a.op == "push").count();
            let pull_count = actions.iter().filter(|a| a.op == "pull").count();
            let delete_count = actions
                .iter()
                .filter(|a| a.op.starts_with("delete"))
                .count();
            self.host.log(
                "INFO",
                &format!(
                    "[{}] 计划 {} 项：推送 {} / 拉取 {} / 删除 {}",
                    folder.name,
                    actions.len(),
                    push_count,
                    pull_count,
                    delete_count
                ),
            );
        }
        self.send_json(
            &json!({"type": "plan", "folder_id": folder.id, "count": actions.len()}),
            false,
        )?;

        if !actions.is_empty() {
            let workers = self.cfg.max_concurrency.clamp(1, 8).min(actions.len());
            let next = AtomicUsize::new(0);
            let actions_ref = &actions;
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        let index = next.fetch_add(1, Ordering::SeqCst);
                        if index >= actions_ref.len() {
                            break;
                        }
                        self.run_action(folder, &actions_ref[index]);
                    });
                }
            });
        }

        self.host
            .store()
            .set_base_map(&folder.id, &agree, &self.peer.device_id)?;
        self.host.store().set_last_sync(&folder.id, None)?;
        self.host.bus().publish(
            json!({"type": "folder_synced", "folder_id": folder.id, "ts": crate::util::now_secs()}),
        );
        self.host.log(
            "INFO",
            &format!(
                "[{}] 完成：↑{} ↓{} 删除{} 冲突{} 失败{}",
                folder.name,
                self.stats.pushed.load(Ordering::Relaxed) - before.0,
                self.stats.pulled.load(Ordering::Relaxed) - before.1,
                self.stats.deleted.load(Ordering::Relaxed) - before.2,
                self.stats.conflicts.load(Ordering::Relaxed) - before.3,
                self.stats.failed.load(Ordering::Relaxed) - before.4
            ),
        );
        Ok(())
    }

    fn run_action(&self, folder: &FolderConfig, action: &Action) {
        let result = match action.op.as_str() {
            "push" => self.push(folder, action),
            "pull" => self.pull(folder, action),
            "delete_local" => self.delete_local(folder, action),
            "delete_remote" => self.delete_remote(folder, action),
            _ => Ok(()),
        };
        if let Err(err) = result {
            self.stats.failed.fetch_add(1, Ordering::Relaxed);
            self.host.log(
                "WARNING",
                &format!(
                    "[{}] {} 失败（{}）: {err}",
                    folder.name, action.op, action.path
                ),
            );
        }
    }

    fn push(&self, folder: &FolderConfig, action: &Action) -> Result<()> {
        let src = safe_join(Path::new(&folder.path), &action.path).map_err(|e| anyhow!(e))?;
        let item_key = self.host.items().begin(
            &folder.id,
            &folder.name,
            &action.path,
            "up",
            &self.peer.device_id,
            &self.peer.device_name,
            action.size,
        );
        let meta = match std::fs::metadata(&src) {
            Ok(meta) => meta,
            Err(err) => {
                self.host.items().fail_status(&item_key, "文件已不存在，下一轮重试", "skipped");
                return Err(anyhow!(err));
            }
        };
        let mtime = crate::scanner::mtime_ns(&meta);
        if meta.len() as i64 != action.size || mtime != action.mtime_ns {
            self.host
                .items()
                .fail_status(&item_key, "文件在扫描后发生变化，等待下一轮", "skipped");
            return Ok(());
        }
        let sid = self.next_sid();
        self.host.items().status(&item_key, "transferring");
        self.send_json(
            &json!({
                "type": "push_open",
                "sid": sid,
                "folder_id": folder.id,
                "path": action.path,
                "size": action.size,
                "mtime_ns": action.mtime_ns,
                "hash": action.hash,
                "conflict": action.conflict,
            }),
            false,
        )?;

        let mut file = std::fs::File::open(&src)?;
        let mut hasher = new_hasher();
        let mut sent: i64 = 0;
        let mut buf = vec![0u8; self.cfg.chunk_size];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            Update::update(&mut hasher, &buf[..n]);
            sent += n as i64;
            self.send_chunk(sid, &buf[..n])?;
            self.host.items().advance(&item_key, sent);
            let boundary = self.cfg.chunk_size as i64 * 4;
            if boundary > 0 && sent % boundary < self.cfg.chunk_size as i64 {
                self.flush()?;
            }
        }
        let digest = hex::encode(hasher.finalize());
        let post = std::fs::metadata(&src)?;
        if digest != action.hash
            || post.len() as i64 != action.size
            || crate::scanner::mtime_ns(&post) != action.mtime_ns
        {
            self.send_json(
                &json!({"type": "push_end", "sid": sid, "hash": "__changed__", "size": sent}),
                false,
            )?;
            self.host.items().fail_status(
                &item_key,
                "文件在传输中变化，等待下一轮",
                "skipped",
            );
            return Ok(());
        }
        self.host.items().status(&item_key, "verifying");
        let waiter = self.register_waiter("ack", &sid.to_string());
        self.send_json(
            &json!({"type": "push_end", "sid": sid, "hash": digest, "size": sent}),
            false,
        )?;
        let ack = match waiter.recv_timeout(Duration::from_secs(180)) {
            Ok(WaiterMsg::Value(value)) => value,
            Ok(WaiterMsg::Error(err)) => {
                self.host.items().fail(&item_key, &err);
                return Err(anyhow!(err));
            }
            Err(_) => {
                self.waiters
                    .lock()
                    .unwrap()
                    .remove(&format!("ack:{sid}"));
                self.host.items().fail(&item_key, "等待对端确认超时");
                return Err(anyhow!("等待对端确认 超时"));
            }
        };
        if !get_bool(&ack, "ok") {
            let error = non_empty(&get_str(&ack, "error"), "对端拒绝");
            self.host.items().fail(&item_key, &error);
            self.stats.failed.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        self.host.store().upsert_file(
            &folder.id,
            &action.path,
            action.size,
            action.mtime_ns,
            &digest,
        )?;
        self.host
            .store()
            .set_base(&folder.id, &action.path, &digest, &self.peer.device_id)?;
        self.host.store().add_history(
            &folder.id,
            &action.path,
            "up",
            "ok",
            action.size,
            &self.peer.device_name,
        )?;
        self.stats.pushed.fetch_add(1, Ordering::Relaxed);
        self.stats.bytes_sent.fetch_add(sent as u64, Ordering::Relaxed);
        let conflict_path = get_str(&ack, "conflict_path");
        if !conflict_path.is_empty() {
            self.stats.conflicts.fetch_add(1, Ordering::Relaxed);
            self.host.bus().publish(json!({
                "type": "log",
                "level": "WARNING",
                "time": crate::util::now_secs(),
                "logger": "lansync.engine",
                "message": format!("冲突：对端保留副本 {conflict_path}（{}）", action.path),
            }));
            self.host.items().finish(
                &item_key,
                "conflict",
                &format!("对端保留冲突副本: {conflict_path}"),
            );
        } else {
            self.host.items().finish(&item_key, "done", "");
        }
        Ok(())
    }

    fn pull(&self, folder: &FolderConfig, action: &Action) -> Result<()> {
        let sid = self.next_sid();
        let dest = safe_join(Path::new(&folder.path), &action.path).map_err(|e| anyhow!(e))?;
        let item_key = self.host.items().begin(
            &folder.id,
            &folder.name,
            &action.path,
            "down",
            &self.peer.device_id,
            &self.peer.device_name,
            action.size,
        );
        let writer = AtomicWriter::new(&dest)?;
        {
            let mut sinks = self.pull_sinks.lock().unwrap();
            sinks.insert(
                sid,
                PullSink {
                    writer,
                    hasher: new_hasher(),
                    received: 0,
                    item_key: item_key.clone(),
                },
            );
        }
        let meta_waiter = self.register_waiter("meta", &sid.to_string());
        let done_waiter = self.register_waiter("pull_done", &sid.to_string());
        if let Err(err) = self.send_json(
            &json!({
                "type": "pull_open",
                "sid": sid,
                "folder_id": folder.id,
                "path": action.path,
            }),
            false,
        ) {
            self.abort_pull(sid);
            self.host.items().fail(&item_key, &err.to_string());
            return Err(err);
        }
        self.host.items().status(&item_key, "transferring");
        let meta = match meta_waiter.recv_timeout(Duration::from_secs(60)) {
            Ok(WaiterMsg::Value(value)) => value,
            Ok(WaiterMsg::Error(err)) => {
                self.abort_pull(sid);
                self.host.items().fail(&item_key, &err);
                return Err(anyhow!(err));
            }
            Err(_) => {
                self.waiters
                    .lock()
                    .unwrap()
                    .remove(&format!("meta:{sid}"));
                self.abort_pull(sid);
                self.host
                    .items()
                    .fail(&item_key, "等待文件元信息 超时");
                return Err(anyhow!("等待文件元信息 超时"));
            }
        };
        if !get_str(&meta, "error").is_empty() {
            let error = get_str(&meta, "error");
            self.abort_pull(sid);
            self.host.items().fail(&item_key, &error);
            return Err(anyhow!(error));
        }
        let meta_size = get_i64(&meta, "size");
        if meta_size != action.size {
            self.abort_pull(sid);
            let msg = format!("文件大小已变化 {meta_size}/{}", action.size);
            self.host.items().fail(&item_key, &msg);
            return Err(anyhow!(msg));
        }
        let mtime_ns = if get_i64(&meta, "mtime_ns") != 0 {
            get_i64(&meta, "mtime_ns")
        } else {
            action.mtime_ns
        };
        self.host.items().set_size(&item_key, meta_size);

        let end = match done_waiter.recv_timeout(Duration::from_secs(900)) {
            Ok(WaiterMsg::Value(value)) => value,
            Ok(WaiterMsg::Error(err)) => {
                self.abort_pull(sid);
                self.host.items().fail(&item_key, &err);
                return Err(anyhow!(err));
            }
            Err(_) => {
                self.waiters
                    .lock()
                    .unwrap()
                    .remove(&format!("pull_done:{sid}"));
                self.abort_pull(sid);
                self.host.items().fail(&item_key, "接收文件 超时");
                return Err(anyhow!("接收文件 超时"));
            }
        };
        let (digest, received, mut sink) = {
            let mut sinks = self.pull_sinks.lock().unwrap();
            match sinks.remove(&sid) {
                Some(sink) => (sink.digest(), sink.received, sink),
                None => {
                    self.host.items().fail(&item_key, "接收流已关闭");
                    return Err(anyhow!("接收流已关闭"));
                }
            }
        };
        if !get_str(&end, "error").is_empty() {
            let error = get_str(&end, "error");
            sink.writer.abort();
            self.host.items().fail(&item_key, &error);
            return Err(anyhow!(error));
        }
        if get_i64(&end, "size") != 0 && get_i64(&end, "size") != received {
            sink.writer.abort();
            self.host
                .items()
                .fail(&item_key, "接收字节数与对端声明不符");
            return Err(anyhow!("接收字节数与对端声明不符"));
        }
        if digest != action.hash {
            sink.writer.abort();
            self.host.items().fail(&item_key, "哈希校验失败");
            return Err(anyhow!("哈希校验失败"));
        }
        self.host.items().status(&item_key, "verifying");

        if let Some(collision) = case_collision(&dest) {
            sink.writer.abort();
            let error = format!(
                "大小写冲突：磁盘上已有 {}，请人工统一",
                collision
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
            self.host.items().fail(&item_key, &error);
            return Err(anyhow!(error));
        }
        let mut need_conflict = action.conflict;
        if !need_conflict && dest.exists() {
            let actual = hash_file_blocking(&dest).ok();
            if actual.is_none()
                || action.prev_hash.is_empty()
                || actual.as_deref() != Some(action.prev_hash.as_str())
            {
                need_conflict = true;
            }
        }
        let conflict_rel = if need_conflict {
            match quarantine_existing(&dest, Path::new(&folder.path), &self.cfg.device_name) {
                Ok(path) => path,
                Err(err) => {
                    sink.writer.abort();
                    self.host.items().fail(&item_key, &err);
                    return Err(anyhow!(err));
                }
            }
        } else {
            None
        };
        if let Err(err) = sink.writer.commit(Some(mtime_ns)) {
            self.host.items().fail(&item_key, &err.to_string());
            return Err(anyhow!(err));
        }

        if let Some(conflict) = &conflict_rel {
            self.stats.conflicts.fetch_add(1, Ordering::Relaxed);
            self.host.store().add_conflict(
                &folder.id,
                &action.path,
                conflict,
                &self.peer.device_id,
            )?;
            let removed = prune_conflicts(
                Path::new(&folder.path),
                &action.path,
                self.cfg.max_conflicts,
            );
            if !removed.is_empty() {
                self.host
                    .store()
                    .remove_conflicts_by_paths(&folder.id, &removed)?;
                self.host.log(
                    "INFO",
                    &format!(
                        "冲突副本超过上限，清理最旧的 {} 个（{}）",
                        removed.len(),
                        action.path
                    ),
                );
            }
            self.host.log(
                "WARNING",
                &format!("冲突：本地副本已保留为 {conflict}（{}）", action.path),
            );
        }
        self.host.store().upsert_file(
            &folder.id,
            &action.path,
            action.size,
            mtime_ns,
            &digest,
        )?;
        self.host
            .store()
            .set_base(&folder.id, &action.path, &digest, &self.peer.device_id)?;
        self.host
            .store()
            .remove_tombstone(&folder.id, &action.path)?;
        self.host.store().add_history(
            &folder.id,
            &action.path,
            "down",
            "ok",
            action.size,
            &self.peer.device_name,
        )?;
        self.stats.pulled.fetch_add(1, Ordering::Relaxed);
        self.stats
            .bytes_received
            .fetch_add(received as u64, Ordering::Relaxed);
        self.host.items().finish(
            &item_key,
            if conflict_rel.is_some() { "conflict" } else { "done" },
            "",
        );
        Ok(())
    }

    fn abort_pull(&self, sid: u32) {
        if let Some(mut sink) = self.pull_sinks.lock().unwrap().remove(&sid) {
            sink.writer.abort();
        }
    }

    fn delete_local(&self, folder: &FolderConfig, action: &Action) -> Result<()> {
        let dest = safe_join(Path::new(&folder.path), &action.path).map_err(|e| anyhow!(e))?;
        let item_key = self.host.items().begin(
            &folder.id,
            &folder.name,
            &action.path,
            "delete",
            &self.peer.device_id,
            &self.peer.device_name,
            action.size,
        );
        let meta = match std::fs::metadata(&dest) {
            Ok(meta) => meta,
            Err(_) => {
                self.host.items().finish(&item_key, "skipped", "");
                return Ok(());
            }
        };
        if meta.len() as i64 != action.size
            || crate::scanner::mtime_ns(&meta) != action.mtime_ns
        {
            self.host
                .items()
                .fail_status(&item_key, "本地文件已变化，跳过删除", "skipped");
            return Ok(());
        }
        if let Some(collision) = case_collision(&dest) {
            self.host.items().fail_status(
                &item_key,
                &format!(
                    "大小写冲突：{}，跳过删除",
                    collision
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                "skipped",
            );
            return Ok(());
        }
        let actual = match hash_file_blocking(&dest) {
            Ok(hash) => hash,
            Err(err) => {
                self.host
                    .items()
                    .fail_status(&item_key, &format!("读取失败: {err}"), "blocked");
                return Ok(());
            }
        };
        if actual != action.hash {
            self.host
                .items()
                .fail_status(&item_key, "本地文件内容已变化，跳过删除", "skipped");
            return Ok(());
        }
        if let Err(err) = self.host.trash().move_to(&folder.id, &action.path, &dest) {
            self.host.items().fail_status(
                &item_key,
                &format!("移入回收区失败，跳过删除: {err}"),
                "blocked",
            );
            return Ok(());
        }
        prune_empty_dirs(Path::new(&folder.path), &dest);
        self.host.store().delete_file(&folder.id, &action.path)?;
        self.host
            .store()
            .add_tombstone(&folder.id, &action.path, &action.hash, None)?;
        self.host.store().add_history(
            &folder.id,
            &action.path,
            "delete",
            "ok",
            action.size,
            &self.peer.device_name,
        )?;
        self.stats.deleted.fetch_add(1, Ordering::Relaxed);
        self.host.items().finish(&item_key, "done", "");
        Ok(())
    }

    fn delete_remote(&self, folder: &FolderConfig, action: &Action) -> Result<()> {
        let item_key = self.host.items().begin(
            &folder.id,
            &folder.name,
            &action.path,
            "delete",
            &self.peer.device_id,
            &self.peer.device_name,
            action.size,
        );
        let waiter = self.register_waiter("delete", &action.path);
        self.send_json(
            &json!({
                "type": "delete",
                "folder_id": folder.id,
                "path": action.path,
                "hash": action.hash,
            }),
            false,
        )?;
        let ack = match waiter.recv_timeout(Duration::from_secs(120)) {
            Ok(WaiterMsg::Value(value)) => value,
            Ok(WaiterMsg::Error(err)) => {
                self.host.items().fail(&item_key, &err);
                return Err(anyhow!(err));
            }
            Err(_) => {
                self.waiters
                    .lock()
                    .unwrap()
                    .remove(&format!("delete:{}", action.path));
                self.host.items().fail(&item_key, "等待删除确认 超时");
                return Err(anyhow!("等待删除确认 超时"));
            }
        };
        if get_bool(&ack, "ok") {
            self.host.store().delete_file(&folder.id, &action.path)?;
            self.host
                .store()
                .add_tombstone(&folder.id, &action.path, &action.hash, None)?;
            self.host.store().add_history(
                &folder.id,
                &action.path,
                "delete",
                "ok",
                action.size,
                &self.peer.device_name,
            )?;
            self.stats.deleted.fetch_add(1, Ordering::Relaxed);
            self.host.items().finish(&item_key, "done", "");
        } else {
            self.host.items().fail_status(
                &item_key,
                &non_empty(&get_str(&ack, "error"), "对端文件已变化"),
                "skipped",
            );
        }
        Ok(())
    }

    // ------------------------------------------------------------------ 响应方
    pub fn run_responder(self: &Arc<Self>) -> Result<()> {
        self.start();
        loop {
            if self.closed.load(Ordering::SeqCst) {
                break;
            }
            let msg = match self.control_message(Duration::from_secs(600)) {
                Ok(msg) => msg,
                Err(_) => break,
            };
            match get_str(&msg, "type").as_str() {
                "bye" => break,
                "manifest_req" => {
                    let this = Arc::clone(self);
                    let folder_id = get_str(&msg, "folder_id");
                    self.spawn_worker("lansync-send-manifest", move || {
                        this.send_manifest(&folder_id);
                    });
                }
                "plan" => {
                    let count = get_i64(&msg, "count").max(
                        msg.get("actions")
                            .and_then(|v| v.as_array())
                            .map(|a| a.len() as i64)
                            .unwrap_or(0),
                    );
                    self.host.log(
                        "INFO",
                        &format!("[{}] 对端计划 {} 项", get_str(&msg, "folder_id"), count),
                    );
                }
                _ => {}
            }
        }
        self.close();
        Ok(())
    }

    fn send_manifest(&self, folder_id: &str) {
        let result = (|| -> Result<()> {
            let folder = self.authorized_folder(folder_id)?;
            let scan = self.host.ensure_manifest(&folder)?;
            let entries: Vec<Value> = scan
                .manifest
                .iter()
                .map(|(path, entry)| json!([path, entry.size, entry.mtime_ns, entry.hash]))
                .collect();
            let tombs: Vec<Value> = self
                .host
                .store()
                .list_tombstones(&folder.id)?
                .values()
                .map(|tomb| json!([tomb.relpath, tomb.deleted_at_ns, tomb.last_hash]))
                .collect();
            let pages = ((entries.len() + MANIFEST_PAGE - 1) / MANIFEST_PAGE).max(1);
            for seq in 0..pages {
                let start = seq * MANIFEST_PAGE;
                let end = ((seq + 1) * MANIFEST_PAGE).min(entries.len());
                let chunk = if start < entries.len() {
                    entries[start..end].to_vec()
                } else {
                    Vec::new()
                };
                let first = seq == 0;
                let pending: Vec<String> = if first {
                    let mut values: Vec<String> =
                        self.host.pending_deletions(&folder.id).into_iter().collect();
                    values.sort();
                    values
                } else {
                    Vec::new()
                };
                self.send_json(
                    &json!({
                        "type": "manifest_page",
                        "folder_id": folder.id,
                        "seq": seq,
                        "total": pages,
                        "entries": chunk,
                        "tombstones": if first { tombs.clone() } else { Vec::<Value>::new() },
                        "pending": pending,
                    }),
                    true,
                )?;
            }
            Ok(())
        })();
        if let Err(err) = result {
            let error = format!("清单生成失败: {err}");
            if let Err(send_err) = self.send_json(
                &json!({"type": "error", "message": error, "folder_id": folder_id}),
                false,
            ) {
                self.host.log("WARNING", &send_err.to_string());
            }
        }
    }

    fn accept_push(&self, msg: &Value) -> Result<()> {
        let sid = get_i64(msg, "sid") as u32;
        let folder = self.authorized_folder(&get_str(msg, "folder_id"))?;
        let relpath = get_str(msg, "path");
        let root = std::path::PathBuf::from(&folder.path);
        let dest = safe_join(&root, &relpath).map_err(|e| anyhow!(e))?;
        let size = get_i64(msg, "size");
        if self.locally_ignored(&folder, &relpath, size) {
            return Err(anyhow!("本机忽略该路径"));
        }
        let record = self.host.store().get_file(&folder.id, &relpath)?;
        let writer = AtomicWriter::new(&dest)?;
        let item_key = self.host.items().begin(
            &folder.id,
            &folder.name,
            &relpath,
            "down",
            &self.peer.device_id,
            &self.peer.device_name,
            size,
        );
        self.host.items().status(&item_key, "transferring");
        self.push_sinks.lock().unwrap().insert(
            sid,
            IncomingPush {
                dest,
                root,
                folder_id: folder.id,
                relpath,
                expected_size: size,
                expected_hash: get_str(msg, "hash"),
                mtime_ns: get_i64(msg, "mtime_ns"),
                conflict: get_bool(msg, "conflict"),
                device_name: self.cfg.device_name.clone(),
                expected_local_hash: record.map(|r| r.hash).unwrap_or_default(),
                writer,
                hasher: new_hasher(),
                received: 0,
                item_key,
            },
        );
        Ok(())
    }

    fn finish_push(&self, msg: &Value) {
        let sid = get_i64(msg, "sid") as u32;
        let sink = self.push_sinks.lock().unwrap().remove(&sid);
        let Some(sink) = sink else {
            let _ = self.send_json(
                &json!({"type": "ack", "sid": sid, "ok": false, "error": "未知流"}),
                false,
            );
            return;
        };
        let declared = get_str(msg, "hash");
        if !declared.is_empty() && declared != sink.expected_hash {
            let mut sink = sink;
            sink.abort();
            self.host.items().fail(&sink.item_key, "源端哈希与声明不一致");
            let _ = self.send_json(
                &json!({"type": "ack", "sid": sid, "ok": false, "error": "hash mismatch"}),
                false,
            );
            return;
        }
        let item_key = sink.item_key.clone();
        let folder_id = sink.folder_id.clone();
        let relpath = sink.relpath.clone();
        let expected_size = sink.expected_size;
        let expected_hash = sink.expected_hash.clone();
        let mtime_ns = sink.mtime_ns;
        let root = sink.root.clone();
        let received = sink.received;
        let (ok, error, conflict_rel) = sink.finalize();
        if ok {
            let store = self.host.store();
            let _ = store.upsert_file(&folder_id, &relpath, expected_size, mtime_ns, &expected_hash);
            let _ = store.set_base(&folder_id, &relpath, &expected_hash, &self.peer.device_id);
            let _ = store.remove_tombstone(&folder_id, &relpath);
            let _ = store.add_history(
                &folder_id,
                &relpath,
                "down",
                "ok",
                expected_size,
                &self.peer.device_name,
            );
            self.stats.pulled.fetch_add(1, Ordering::Relaxed);
            self.stats
                .bytes_received
                .fetch_add(received as u64, Ordering::Relaxed);
            if let Some(conflict) = &conflict_rel {
                self.stats.conflicts.fetch_add(1, Ordering::Relaxed);
                let _ = store.add_conflict(
                    &folder_id,
                    &relpath,
                    conflict,
                    &self.peer.device_id,
                );
                let removed = prune_conflicts(&root, &relpath, self.cfg.max_conflicts);
                if !removed.is_empty() {
                    let _ = store.remove_conflicts_by_paths(&folder_id, &removed);
                    self.host.log(
                        "INFO",
                        &format!(
                            "冲突副本超过上限，清理最旧的 {} 个（{relpath}）",
                            removed.len()
                        ),
                    );
                }
                self.host.log(
                    "WARNING",
                    &format!("冲突：本地副本已保留为 {conflict}（{relpath}）"),
                );
            }
            self.host.items().finish(
                &item_key,
                if conflict_rel.is_some() { "conflict" } else { "done" },
                "",
            );
        } else {
            self.host.items().fail(&item_key, &error);
            self.stats.failed.fetch_add(1, Ordering::Relaxed);
        }
        let _ = self.send_json(
            &json!({
                "type": "ack",
                "sid": sid,
                "ok": ok,
                "error": error,
                "conflict_path": conflict_rel,
            }),
            false,
        );
    }

    fn serve_pull(&self, msg: &Value) {
        let sid = get_i64(msg, "sid") as u32;
        let mut item_key: Option<String> = None;
        let result = (|| -> Result<()> {
            let folder = self.authorized_folder(&get_str(msg, "folder_id"))?;
            let relpath = get_str(msg, "path");
            let src = safe_join(Path::new(&folder.path), &relpath).map_err(|e| anyhow!(e))?;
            let meta = std::fs::metadata(&src)?;
            if self.locally_ignored(&folder, &relpath, meta.len() as i64) {
                self.send_json(
                    &json!({"type": "pull_meta", "sid": sid, "error": "本机忽略该路径"}),
                    false,
                )?;
                return Ok(());
            }
            let key = self.host.items().begin(
                &folder.id,
                &folder.name,
                &relpath,
                "up",
                &self.peer.device_id,
                &self.peer.device_name,
                meta.len() as i64,
            );
            item_key = Some(key.clone());
            self.send_json(
                &json!({
                    "type": "pull_meta",
                    "sid": sid,
                    "size": meta.len() as i64,
                    "mtime_ns": crate::scanner::mtime_ns(&meta),
                }),
                false,
            )?;
            self.host.items().status(&key, "transferring");
            let mut file = std::fs::File::open(&src)?;
            let mut hasher = new_hasher();
            let mut sent: i64 = 0;
            let mut buf = vec![0u8; self.cfg.chunk_size];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                Update::update(&mut hasher, &buf[..n]);
                sent += n as i64;
                self.send_chunk(sid, &buf[..n])?;
                self.host.items().advance(&key, sent);
                let boundary = self.cfg.chunk_size as i64 * 4;
                if boundary > 0 && sent % boundary < self.cfg.chunk_size as i64 {
                    self.flush()?;
                }
            }
            let post = std::fs::metadata(&src)?;
            if post.len() != meta.len()
                || crate::scanner::mtime_ns(&post) != crate::scanner::mtime_ns(&meta)
            {
                self.send_json(
                    &json!({"type": "pull_end", "sid": sid, "error": "文件在传输中变化"}),
                    false,
                )?;
                self.host
                    .items()
                    .fail_status(&key, "文件在传输中变化，等待下一轮", "skipped");
                return Ok(());
            }
            self.send_json(
                &json!({
                    "type": "pull_end",
                    "sid": sid,
                    "size": sent,
                    "hash": hex::encode(hasher.finalize()),
                }),
                false,
            )?;
            self.stats.pushed.fetch_add(1, Ordering::Relaxed);
            self.stats
                .bytes_sent
                .fetch_add(sent as u64, Ordering::Relaxed);
            self.host.items().finish(&key, "done", "");
            Ok(())
        })();
        if let Err(err) = &result {
            if let Some(key) = &item_key {
                self.host.items().fail(key, &err.to_string());
            }
            if err.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                let _ = self.send_json(
                    &json!({"type": "pull_meta", "sid": sid, "error": "文件已不存在"}),
                    false,
                );
            } else {
                let _ = self.send_json(
                    &json!({"type": "pull_end", "sid": sid, "error": err.to_string()}),
                    false,
                );
            }
        }
    }

    fn apply_remote_delete(&self, msg: &Value) {
        let path = get_str(msg, "path");
        let folder_id = get_str(msg, "folder_id");
        let expected_hash = get_str(msg, "hash");
        let result = (|| -> Result<bool> {
            let folder = self.authorized_folder(&folder_id)?;
            let dest = safe_join(Path::new(&folder.path), &path).map_err(|e| anyhow!(e))?;
            if dest.exists() {
                let size = std::fs::metadata(&dest)?.len() as i64;
                if self.locally_ignored(&folder, &path, size) {
                    self.send_delete_ack(&path, false, "本机忽略该路径")?;
                    return Ok(false);
                }
                if let Some(collision) = case_collision(&dest) {
                    self.send_delete_ack(
                        &path,
                        false,
                        &format!(
                            "大小写冲突：{}",
                            collision
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        ),
                    )?;
                    return Ok(false);
                }
                let record = self.host.store().get_file(&folder.id, &path)?;
                if record.is_some_and(|r| r.hash != expected_hash) {
                    self.send_delete_ack(&path, false, "本地文件已变化")?;
                    return Ok(false);
                }
                let actual = match hash_file_blocking(&dest) {
                    Ok(hash) => hash,
                    Err(err) => {
                        self.send_delete_ack(&path, false, &format!("无法读取本地文件: {err}"))?;
                        return Ok(false);
                    }
                };
                if actual != expected_hash {
                    self.send_delete_ack(&path, false, "本地文件内容已变化")?;
                    return Ok(false);
                }
                if let Err(err) = self.host.trash().move_to(&folder.id, &path, &dest) {
                    self.send_delete_ack(&path, false, &format!("移入回收区失败: {err}"))?;
                    return Ok(false);
                }
                prune_empty_dirs(Path::new(&folder.path), &dest);
            }
            self.host.store().delete_file(&folder.id, &path)?;
            self.host
                .store()
                .add_tombstone(&folder.id, &path, &expected_hash, None)?;
            self.host.store().add_history(
                &folder.id,
                &path,
                "delete",
                "ok",
                0,
                &self.peer.device_name,
            )?;
            self.stats.deleted.fetch_add(1, Ordering::Relaxed);
            self.send_delete_ack(&path, true, "")?;
            Ok(true)
        })();
        match result {
            Ok(_) => {}
            Err(err) => {
                let message = err.to_string();
                let _ = self.send_delete_ack(&path, false, &message);
            }
        }
    }

    fn send_delete_ack(&self, path: &str, ok: bool, error: &str) -> Result<()> {
        self.send_json(
            &json!({"type": "delete_ack", "path": path, "ok": ok, "error": error}),
            false,
        )
    }
}

fn non_empty(value: &str, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(size: i64, mtime: i64, hash: &str) -> EntryView {
        EntryView {
            size,
            mtime_ns: mtime,
            hash: hash.to_string(),
        }
    }

    fn base_map(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|(path, hash)| (path.to_string(), hash.to_string()))
            .collect()
    }

    #[test]
    fn identical_files_agree() {
        let mut local = HashMap::new();
        local.insert("a".to_string(), view(1, 10, "h"));
        let mut remote = HashMap::new();
        remote.insert("a".to_string(), view(1, 10, "h"));
        let (actions, agree) = decide(
            &local,
            &remote,
            &HashMap::new(),
            &HashMap::new(),
            &BTreeMap::new(),
            1_000,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert!(actions.is_empty());
        assert_eq!(agree.get("a").unwrap(), "h");
    }

    #[test]
    fn local_change_pushes() {
        let mut local = HashMap::new();
        local.insert("a".to_string(), view(2, 20, "h2"));
        let mut remote = HashMap::new();
        remote.insert("a".to_string(), view(1, 10, "h1"));
        let (actions, _) = decide(
            &local,
            &remote,
            &HashMap::new(),
            &HashMap::new(),
            &base_map(&[("a", "h1")]),
            1_000,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions[0].op, "push");
        assert!(!actions[0].conflict);
    }

    #[test]
    fn remote_change_pulls_with_prev_hash() {
        let mut local = HashMap::new();
        local.insert("a".to_string(), view(1, 10, "h1"));
        let mut remote = HashMap::new();
        remote.insert("a".to_string(), view(2, 20, "h2"));
        let (actions, _) = decide(
            &local,
            &remote,
            &HashMap::new(),
            &HashMap::new(),
            &base_map(&[("a", "h1")]),
            1_000,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions[0].op, "pull");
        assert_eq!(actions[0].prev_hash, "h1");
    }

    #[test]
    fn both_changed_conflict_newer_wins() {
        let mut local = HashMap::new();
        local.insert("a".to_string(), view(2, 20, "local"));
        let mut remote = HashMap::new();
        remote.insert("a".to_string(), view(3, 30, "remote"));
        let (actions, _) = decide(
            &local,
            &remote,
            &HashMap::new(),
            &HashMap::new(),
            &base_map(&[("a", "old")]),
            1_000,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions[0].op, "pull");
        assert!(actions[0].conflict);
    }

    #[test]
    fn remote_delete_only_when_hash_matches() {
        let mut local = HashMap::new();
        local.insert("same".to_string(), view(1, 10, "h1"));
        local.insert("edited".to_string(), view(1, 10, "new"));
        let remote = HashMap::new();
        let mut tombs = HashMap::new();
        tombs.insert("same".to_string(), (1, "h1".to_string()));
        tombs.insert("edited".to_string(), (1, "old".to_string()));
        let (actions, _) = decide(
            &local,
            &remote,
            &HashMap::new(),
            &tombs,
            &BTreeMap::new(),
            1_000,
            &HashSet::new(),
            &HashSet::new(),
        );
        let same = actions.iter().find(|a| a.path == "same").unwrap();
        let edited = actions.iter().find(|a| a.path == "edited").unwrap();
        assert_eq!(same.op, "delete_local");
        assert_eq!(edited.op, "push");
        assert!(edited.conflict);
    }

    #[test]
    fn local_delete_propagates() {
        let local = HashMap::new();
        let mut remote = HashMap::new();
        remote.insert("a".to_string(), view(1, 10, "h1"));
        let mut tombs = HashMap::new();
        tombs.insert("a".to_string(), (1, "h1".to_string()));
        let (actions, _) = decide(
            &local,
            &remote,
            &tombs,
            &HashMap::new(),
            &BTreeMap::new(),
            1_000,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions[0].op, "delete_remote");
    }

    #[test]
    fn suppress_prevents_resurrection() {
        let mut local = HashMap::new();
        local.insert("a".to_string(), view(1, 10, "h1"));
        let remote = HashMap::new();
        let suppress: HashSet<String> = ["a".to_string()].into_iter().collect();
        let (actions, _) = decide(
            &local,
            &remote,
            &HashMap::new(),
            &HashMap::new(),
            &BTreeMap::new(),
            1_000,
            &HashSet::new(),
            &suppress,
        );
        assert!(actions.is_empty());
    }

    #[test]
    fn directory_prefix_suppresses_children() {
        let mut local = HashMap::new();
        local.insert("build/a.txt".to_string(), view(1, 10, "h"));
        let remote = HashMap::new();
        let suppress: HashSet<String> = ["build".to_string()].into_iter().collect();
        let (actions, _) = decide(
            &local,
            &remote,
            &HashMap::new(),
            &HashMap::new(),
            &BTreeMap::new(),
            1_000,
            &HashSet::new(),
            &suppress,
        );
        assert!(actions.is_empty());
    }

    #[test]
    fn bad_clock_prefers_sane_side() {
        let now = 1_000 * 1_000_000_000;
        let local = view(1, now, "h1");
        let remote = view(1, now + CLOCK_SKEW_NS + 1, "h2");
        assert_eq!(choose_winner(&local, &remote, now), "local");
        // 反过来传入时，“胜者”是第二个参数（正常时钟一侧）。
        assert_eq!(choose_winner(&remote, &local, now), "remote");
    }

    #[test]
    fn ties_are_deterministic() {
        let now = 1_000;
        let a = view(1, now, "aaa");
        let b = view(1, now, "bbb");
        assert_eq!(choose_winner(&a, &b, now), "remote");
        assert_eq!(choose_winner(&b, &a, now), "local");
    }
}
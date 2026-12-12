//! 编排器：装配所有部件，持有全局状态，向 UI 提供控制面。
//!
//! 生命周期：start() 先起网络，再在后台做首次扫描；stop() 逆序收敛。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Result};
use regex::Regex;
use serde_json::{json, Value};

use crate::appupdate::{self, ApplyParams};
use crate::config::{Config, FolderConfig};
use crate::dialer::Dialer;
use crate::discovery::DiscoveryService;
use crate::engine::{SessionConfig, SessionStats, SyncHost};
use crate::ignore::{read_ignore_file, IgnoreMatcher};
use crate::logging::{self, Level};
use crate::progress::{EventBus, ItemManager};
use crate::protocol::PeerInfo;
use crate::scanner::{manifest_as_records, mtime_ns, scan_folder, ScanResult};
use crate::server::SyncServer;
use crate::store::Store;
use crate::trash::Trash;
use crate::updater;
use crate::util::{cleanup_stale_temp, now_secs, safe_join};

const ONLINE_WINDOW: f64 = 45.0;
const PEER_PUBLISH_INTERVAL: f64 = 1.5;

/// 可被唤醒的定时等待（扫描循环 / 拨号循环共用）。
pub struct Wake {
    generation: Mutex<u64>,
    cv: Condvar,
    cancelled: AtomicBool,
}

impl Wake {
    pub fn new() -> Self {
        Self {
            generation: Mutex::new(0),
            cv: Condvar::new(),
            cancelled: AtomicBool::new(false),
        }
    }

    pub fn notify(&self) {
        *self.generation.lock().unwrap() += 1;
        self.cv.notify_all();
    }

    /// 停机时调用：即使通知发生在 wait 之前，等待方也能立刻退出。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn wait(&self, timeout: Duration) {
        if self.is_cancelled() {
            return;
        }
        let deadline = std::time::Instant::now() + timeout;
        let mut guard = self.generation.lock().unwrap();
        let start = *guard;
        loop {
            if self.is_cancelled() || *guard != start {
                return;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return;
            }
            let (next, _) = self
                .cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|err| err.into_inner());
            guard = next;
        }
    }

    pub fn wait_secs(&self, seconds: f64) {
        self.wait(Duration::from_secs_f64(seconds.max(0.05)));
    }
}

impl Default for Wake {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug)]
struct PeerRuntime {
    device_id: String,
    name: String,
    address: String,
    port: i64,
    folders: Vec<String>,
    last_seen: f64,
    connected_at: f64,
}

impl PeerRuntime {
    fn online(&self) -> bool {
        now_secs() - self.last_seen.max(self.connected_at) < ONLINE_WINDOW
    }

    fn public(&self) -> Value {
        json!({
            "device_id": self.device_id,
            "name": self.name,
            "address": self.address,
            "port": self.port,
            "folders": self.folders,
            "online": self.online(),
            "last_seen": self.last_seen,
        })
    }
}

#[derive(Clone, Default)]
struct ScanState {
    scanning: bool,
    last_scan: f64,
    last_error: String,
    digest: String,
    files: i64,
    bytes: i64,
    hashed: i64,
    excluded: usize,
    unreadable: usize,
    skipped_symlinks: usize,
    skipped_large: usize,
}

type MatcherKey = (Vec<String>, i64, Option<i64>);

struct State {
    peers: HashMap<String, PeerRuntime>,
    sessions: HashSet<String>,
    peer_errors: HashMap<String, String>,
    scan_state: HashMap<String, ScanState>,
    missing_seen: HashMap<String, HashSet<String>>,
    matcher_cache: HashMap<String, (MatcherKey, IgnoreMatcher)>,
    sync_port: i64,
    started_at: f64,
    last_peers_publish: f64,
    last_folders_publish: f64,
}

pub struct Orchestrator {
    cfg: RwLock<Config>,
    mode: String,
    pub bus: Arc<EventBus>,
    pub store: Store,
    pub items: Arc<ItemManager>,
    pub trash: Trash,
    logs: Arc<Mutex<VecDeque<Value>>>,
    state: Mutex<State>,
    folder_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    stop: Arc<AtomicBool>,
    quit: AtomicBool,
    scan_cancel: AtomicBool,
    wake: Arc<Wake>,
    server: Mutex<Option<SyncServer>>,
    discovery: Mutex<Option<DiscoveryService>>,
    dialer: Mutex<Option<Dialer>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    enable_ui: bool,
    enable_discovery: AtomicBool,
    dial_interval: f64,
    update_info: Mutex<Option<Value>>,
    update_job: Mutex<Option<Value>>,
    last_update_check: Mutex<f64>,
    apply_running: AtomicBool,
}

impl Orchestrator {
    pub fn new(
        cfg: Config,
        mode: &str,
        enable_ui: bool,
        enable_discovery: Option<bool>,
        dial_interval: f64,
    ) -> Result<Arc<Self>> {
        let mut scan_state = HashMap::new();
        let mut folder_locks = HashMap::new();
        for folder in &cfg.folders {
            scan_state.insert(folder.id.clone(), ScanState::default());
            folder_locks.insert(folder.id.clone(), Arc::new(Mutex::new(())));
        }
        let discovery_enabled = enable_discovery.unwrap_or(cfg.discovery_enabled);
        let state_sync_port = cfg.sync_port;
        let store = Store::open(&cfg.db_path())?;
        let mut peers = HashMap::new();
        for peer in store.list_peers()? {
            let short: String = peer.device_id.chars().take(8).collect();
            let display_name = if peer.name.is_empty() {
                short
            } else {
                peer.name.clone()
            };
            peers.insert(
                peer.device_id.clone(),
                PeerRuntime {
                    device_id: peer.device_id,
                    name: display_name,
                    address: peer.address,
                    port: state_sync_port,
                    folders: Vec::new(),
                    last_seen: peer.last_seen,
                    connected_at: 0.0,
                },
            );
        }
        let logs: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
        let bus = Arc::new(EventBus::new());
        {
            let logs = Arc::clone(&logs);
            bus.subscribe(Arc::new(move |event: Value| {
                if event.get("type").and_then(|v| v.as_str()) == Some("log") {
                    let entry = json!({
                        "level": event.get("level").and_then(|v| v.as_str()).unwrap_or("INFO"),
                        "time": event.get("time").and_then(|v| v.as_f64()).unwrap_or_else(now_secs),
                        "logger": event.get("logger").and_then(|v| v.as_str()).unwrap_or("lansync"),
                        "message": event.get("message").and_then(|v| v.as_str()).unwrap_or(""),
                    });
                    let mut queue = logs.lock().unwrap();
                    if queue.len() >= 250 {
                        queue.pop_front();
                    }
                    queue.push_back(entry);
                }
            }));
        }
        let items = Arc::new(ItemManager::new(Arc::clone(&bus)));
        let trash = Trash::new(&cfg.data_dir);
        Ok(Arc::new(Self {
            cfg: RwLock::new(cfg),
            mode: mode.to_string(),
            bus,
            store,
            items,
            trash,
            logs,
            state: Mutex::new(State {
                peers,
                sessions: HashSet::new(),
                peer_errors: HashMap::new(),
                scan_state,
                missing_seen: HashMap::new(),
                matcher_cache: HashMap::new(),
                sync_port: state_sync_port,
                started_at: 0.0,
                last_peers_publish: 0.0,
                last_folders_publish: 0.0,
            }),
            folder_locks: Mutex::new(folder_locks),
            stop: Arc::new(AtomicBool::new(false)),
            quit: AtomicBool::new(false),
            scan_cancel: AtomicBool::new(false),
            wake: Arc::new(Wake::new()),
            server: Mutex::new(None),
            discovery: Mutex::new(None),
            dialer: Mutex::new(None),
            threads: Mutex::new(Vec::new()),
            enable_ui,
            enable_discovery: AtomicBool::new(discovery_enabled),
            dial_interval,
            update_info: Mutex::new(None),
            update_job: Mutex::new(None),
            last_update_check: Mutex::new(0.0),
            apply_running: AtomicBool::new(false),
        }))
    }

    pub fn wake(&self) -> Arc<Wake> {
        Arc::clone(&self.wake)
    }

    pub fn should_quit(&self) -> bool {
        self.quit.load(Ordering::SeqCst)
    }

    pub fn request_quit(&self) {
        self.quit.store(true, Ordering::SeqCst);
        self.wake.notify();
        self.log("INFO", "收到退出请求");
    }

    pub fn data_dir(&self) -> PathBuf {
        self.cfg.read().unwrap().data_dir.clone()
    }

    pub fn ui_enabled(&self) -> bool {
        self.enable_ui
    }

    pub fn ui_token(&self) -> String {
        self.cfg.read().unwrap().ui_token.clone()
    }

    pub fn ui_bind(&self) -> String {
        self.cfg.read().unwrap().ui_bind.clone()
    }

    pub fn ui_port(&self) -> i64 {
        self.cfg.read().unwrap().ui_port
    }

    pub fn sync_port(&self) -> i64 {
        self.cfg.read().unwrap().sync_port
    }

    pub fn public_config(&self) -> Value {
        self.cfg.read().unwrap().public_dict()
    }

    // ------------------------------------------------------------------ 生命周期
    pub fn start(self: &Arc<Self>) -> Result<()> {
        let started = now_secs();
        {
            let mut state = self.state.lock().unwrap();
            state.started_at = started;
        }
        self.log(
            "INFO",
            &format!("LanSync {} 启动（{}）", crate::VERSION, self.mode),
        );

        if let Ok(store) = Ok::<_, anyhow::Error>(&self.store) {
            let cfg = self.cfg.read().unwrap();
            let _ = store.purge_tombstones(cfg.tombstone_days);
            let _ = self.trash.purge(cfg.trash_days);
            let _ = store.trim_history(5000);
        }
        let folders = self.cfg.read().unwrap().folders.clone();
        for folder in &folders {
            let removed = cleanup_stale_temp(Path::new(&folder.path), 24 * 3600);
            if removed > 0 {
                self.log(
                    "INFO",
                    &format!(
                        "[{}] 清理了 {} 个上次中断遗留的临时文件",
                        folder.name, removed
                    ),
                );
            }
        }
        let tmp_dir = self.cfg.read().unwrap().tmp_dir();
        cleanup_stale_temp(&tmp_dir, 24 * 3600);

        let this: Arc<Orchestrator> = Arc::clone(self);
        let host: Arc<dyn SyncHost> = this;
        let server = SyncServer::new(Arc::clone(&host));
        let port = server.start()?;
        {
            let mut state = self.state.lock().unwrap();
            state.sync_port = port;
        }
        *self.server.lock().unwrap() = Some(server);

        if self.enable_discovery.load(Ordering::SeqCst) {
            let mut discovery = DiscoveryService::new();
            if let Err(err) = discovery.start(Arc::clone(&host)) {
                self.log("WARNING", &format!("发现服务不可用（不影响手动对端）: {err}"));
            } else if let Ok(mut slot) = self.discovery.lock() {
                *slot = Some(discovery);
            }
        }

        // 扫描循环
        {
            let this = Arc::clone(self);
            let stop = Arc::clone(&self.stop);
            let wake = Arc::clone(&self.wake);
            let handle = std::thread::Builder::new()
                .name("lansync-scan".into())
                .spawn(move || {
                    while !stop.load(Ordering::SeqCst) && !this.quit.load(Ordering::SeqCst) {
                        this.scan_all();
                        let interval = this.cfg.read().unwrap().scan_interval;
                        wake.wait_secs(interval);
                    }
                })?;
            self.threads.lock().unwrap().push(handle);
        }
        // 进度刷新循环
        {
            let this = Arc::clone(self);
            let stop = Arc::clone(&self.stop);
            let handle = std::thread::Builder::new()
                .name("lansync-ticker".into())
                .spawn(move || {
                    let mut last = 0.0f64;
                    while !stop.load(Ordering::SeqCst) && !this.quit.load(Ordering::SeqCst) {
                        this.items.tick();
                        let now = now_secs();
                        if now - last >= 1.0 {
                            last = now;
                            this.publish_folders(false);
                            this.publish_peers(false);
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    }
                })?;
            self.threads.lock().unwrap().push(handle);
        }
        // 清理循环
        {
            let this = Arc::clone(self);
            let stop = Arc::clone(&self.stop);
            let wake = Arc::clone(&self.wake);
            let handle = std::thread::Builder::new()
                .name("lansync-housekeeping".into())
                .spawn(move || {
                    while !stop.load(Ordering::SeqCst) && !this.quit.load(Ordering::SeqCst) {
                        {
                            let cfg = this.cfg.read().unwrap();
                            let _ = this.store.purge_tombstones(cfg.tombstone_days);
                            let _ = this.trash.purge(cfg.trash_days);
                            let _ = this.store.trim_history(5000);
                        }
                        wake.wait_secs(6.0 * 3600.0);
                    }
                })?;
            self.threads.lock().unwrap().push(handle);
        }
        // 拨号循环
        {
            let dialer = Dialer::new(
                Arc::clone(&host),
                Duration::from_secs_f64(self.dial_interval.max(0.5)),
            );
            dialer.start(Arc::clone(&self.wake));
            *self.dialer.lock().unwrap() = Some(dialer);
        }
        // 更新检查循环（延迟启动，避免和扫描/发现争抢网络）
        {
            let this = Arc::clone(self);
            let stop = Arc::clone(&self.stop);
            let wake = Arc::clone(&self.wake);
            let handle = std::thread::Builder::new()
                .name("lansync-update".into())
                .spawn(move || {
                    wake.wait_secs(6.0);
                    while !stop.load(Ordering::SeqCst) && !this.quit.load(Ordering::SeqCst) {
                        let (enabled, interval) = {
                            let cfg = this.cfg.read().unwrap();
                            (cfg.update_enabled, cfg.update_interval_hours)
                        };
                        let due = {
                            let last = *this.last_update_check.lock().unwrap();
                            now_secs() - last >= interval * 3600.0
                        };
                        if enabled && due {
                            let _ = this.check_update(false);
                        }
                        wake.wait_secs(60.0);
                    }
                })?;
            self.threads.lock().unwrap().push(handle);
        }

        self.wake.notify();
        self.log(
            "INFO",
            &format!(
                "就绪：同步端口 {}，Web 控制台随后启动",
                self.cfg.read().unwrap().sync_port
            ),
        );
        Ok(())
    }

    pub fn stop(self: &Arc<Self>) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        self.scan_cancel.store(true, Ordering::SeqCst);
        self.wake.cancel();
        self.log("INFO", "正在停止：取消后台任务");
        if let Some(dialer) = self.dialer.lock().unwrap().take() {
            dialer.stop();
        }
        let handles: Vec<JoinHandle<()>> = self.threads.lock().unwrap().drain(..).collect();
        for handle in handles {
            let _ = handle.join();
        }
        if let Some(discovery) = self.discovery.lock().unwrap().take() {
            discovery.stop();
        }
        if let Some(server) = self.server.lock().unwrap().take() {
            server.stop();
        }
        self.log("INFO", "LanSync 已停止");
    }

    // ------------------------------------------------------------------ 扫描
    fn folder_lock(&self, folder_id: &str) -> Arc<Mutex<()>> {
        self.folder_locks
            .lock()
            .unwrap()
            .entry(folder_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn matcher_for(&self, folder: &FolderConfig) -> IgnoreMatcher {
        let ignore_file = Path::new(&folder.path).join(".lansyncignore");
        let file_mtime = std::fs::metadata(&ignore_file)
            .ok()
            .map(|meta| mtime_ns(&meta));
        let (patterns, max_size) = {
            let cfg = self.cfg.read().unwrap();
            (cfg.ignore_patterns.clone(), cfg.max_file_size_mb)
        };
        let key: MatcherKey = (patterns.clone(), max_size, file_mtime);
        if let Some((cached_key, matcher)) =
            self.state.lock().unwrap().matcher_cache.get(&folder.id).cloned()
        {
            if cached_key == key {
                return matcher;
            }
        }
        let mut merged = read_ignore_file(&ignore_file);
        merged.extend(patterns);
        let matcher = IgnoreMatcher::new(&merged, max_size);
        self.state
            .lock()
            .unwrap()
            .matcher_cache
            .insert(folder.id.clone(), (key, matcher.clone()));
        matcher
    }

    fn ensure_manifest(&self, folder: &FolderConfig) -> Result<ScanResult> {
        let lock = self.folder_lock(&folder.id);
        let _guard = lock.lock().unwrap();
        {
            let mut state = self.state.lock().unwrap();
            let scan = state.scan_state.entry(folder.id.clone()).or_default();
            scan.scanning = true;
            scan.last_error.clear();
        }
        self.publish_folders(false);
        let matcher = self.matcher_for(folder);
        let result = scan_folder(
            &self.store,
            folder,
            &matcher,
            &self.scan_cancel,
            4,
            None,
        );
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                let mut state = self.state.lock().unwrap();
                let scan = state.scan_state.entry(folder.id.clone()).or_default();
                scan.scanning = false;
                scan.last_error = err.to_string();
                drop(state);
                self.publish_folders(true);
                return Err(err);
            }
        };
        {
            let mut state = self.state.lock().unwrap();
            let previous_digest = state
                .scan_state
                .get(&folder.id)
                .map(|s| s.digest.clone())
                .unwrap_or_default();
            let changed = result.digest != previous_digest;
            let scan = state.scan_state.entry(folder.id.clone()).or_default();
            scan.scanning = false;
            scan.digest = result.digest.clone();
            scan.last_scan = now_secs();
            scan.files = result.files as i64;
            scan.bytes = result.total_bytes;
            scan.hashed = result.hashed as i64;
            scan.excluded = result.excluded.len();
            scan.unreadable = result.unreadable.len();
            scan.skipped_symlinks = result.skipped_symlinks;
            scan.skipped_large = result.skipped_large;
            if !result.errors.is_empty() {
                scan.last_error = format!("{} 个文件读取失败", result.errors.len());
            }
            drop(state);
            if changed {
                self.store
                    .upsert_files(&folder.id, &manifest_as_records(&result.manifest))?;
            }
        }
        self.process_missing(folder, &result);
        if !result.excluded.is_empty()
            || !result.unreadable.is_empty()
            || result.skipped_symlinks > 0
        {
            self.log(
                "INFO",
                &format!(
                    "[{}] 本轮未同步：忽略/超限 {}、读不到 {}、符号链接 {}（这些路径不会被当成删除）",
                    folder.name,
                    result.excluded.len(),
                    result.unreadable.len(),
                    result.skipped_symlinks
                ),
            );
        }
        if let Some((path, error)) = result.errors.first() {
            self.log(
                "WARNING",
                &format!(
                    "[{}] {} 个文件读取失败，首个: {path} — {error}",
                    folder.name,
                    result.errors.len()
                ),
            );
        }
        self.wake.notify();
        self.publish_folders(false);
        Ok(result)
    }

    fn process_missing(&self, folder: &FolderConfig, result: &ScanResult) {
        let previous = self
            .state
            .lock()
            .unwrap()
            .missing_seen
            .get(&folder.id)
            .cloned()
            .unwrap_or_default();
        let missing: HashSet<String> = result.missing.iter().cloned().collect();
        if !missing.is_empty() {
            if let Ok(records) = self.store.list_files(&folder.id) {
                for rel in &missing {
                    if !previous.contains(rel) {
                        continue;
                    }
                    if let Some(record) = records.get(rel) {
                        let _ = self.store.add_tombstone(&folder.id, rel, &record.hash, None);
                        let _ = self.store.add_history(
                            &folder.id,
                            rel,
                            "delete",
                            "local-tombstone",
                            record.size,
                            "本地删除",
                        );
                        self.wake.notify();
                    }
                }
            }
        }
        self.state
            .lock()
            .unwrap()
            .missing_seen
            .insert(folder.id.clone(), missing);
    }

    fn scan_all(&self) {
        let folders = self.cfg.read().unwrap().folders.clone();
        for folder in folders {
            if !folder.enabled
                || self.stop.load(Ordering::SeqCst)
                || self.quit.load(Ordering::SeqCst)
            {
                continue;
            }
            match self.ensure_manifest(&folder) {
                Ok(_) => {}
                Err(err) => {
                    if !self.stop.load(Ordering::SeqCst) {
                        self.log(
                            "WARNING",
                            &format!("[{}] 扫描失败: {err}", folder.name),
                        );
                    }
                }
            }
        }
        self.publish_folders(true);
    }

    fn spawn_scan(&self, folder: FolderConfig) {
        let folder_id = folder.id.clone();
        let this = unsafe { self.arc_self() };
        std::thread::Builder::new()
            .name(format!("lansync-scan-{folder_id}"))
            .spawn(move || {
                let _ = this.ensure_manifest(&folder);
            })
            .ok();
    }

    unsafe fn arc_self(&self) -> Arc<Orchestrator> {
        let ptr = self as *const Orchestrator;
        Arc::increment_strong_count(ptr);
        Arc::from_raw(ptr)
    }

    // ------------------------------------------------------------------ 视图
    fn folder_views(&self) -> Vec<Value> {
        let folders = self.cfg.read().unwrap().folders.clone();
        let activity = self.items.folder_activity();
        let peers: Vec<PeerRuntime> = self
            .state
            .lock()
            .unwrap()
            .peers
            .values()
            .cloned()
            .collect();
        let scan_states: HashMap<String, ScanState> = self
            .state
            .lock()
            .unwrap()
            .scan_state
            .clone();
        let mut out = Vec::new();
        for folder in folders {
            let scan = scan_states.get(&folder.id).cloned().unwrap_or_default();
            let act = activity.get(&folder.id).copied().unwrap_or((0, 0, 0));
            let matched: Vec<&PeerRuntime> = peers
                .iter()
                .filter(|rt| rt.folders.contains(&folder.id) && rt.online())
                .collect();
            let last_sync = self.store.get_last_sync(&folder.id).unwrap_or(0.0);
            let conflicts = self.store.count_conflicts(&folder.id).unwrap_or(0);
            let status = if !scan.last_error.is_empty() {
                "error"
            } else if act.0 > 0 {
                "syncing"
            } else if scan.scanning {
                "scanning"
            } else if !folder.enabled {
                "paused"
            } else if matched.is_empty() {
                "offline"
            } else if last_sync > 0.0 {
                "synced"
            } else {
                "idle"
            };
            out.push(json!({
                "id": folder.id,
                "name": folder.name,
                "path": folder.path,
                "enabled": folder.enabled,
                "peers": folder.peers,
                "status": status,
                "last_sync": last_sync,
                "last_scan": scan.last_scan,
                "files": scan.files,
                "bytes": scan.bytes,
                "pending": act.0,
                "error": scan.last_error,
                "conflicts": conflicts,
                "matched_peers": matched
                    .iter()
                    .map(|rt| json!({"device_id": rt.device_id, "name": rt.name}))
                    .collect::<Vec<_>>(),
            }));
        }
        out
    }

    fn peers_view(&self) -> Vec<Value> {
        let (peers, errors): (Vec<PeerRuntime>, HashMap<String, String>) = {
            let state = self.state.lock().unwrap();
            (state.peers.values().cloned().collect(), state.peer_errors.clone())
        };
        let mut out: Vec<Value> = peers.iter().map(|rt| rt.public()).collect();
        for peer in &mut out {
            let key = format!(
                "{}:{}",
                peer.get("address").and_then(|v| v.as_str()).unwrap_or(""),
                peer.get("port").and_then(|v| v.as_i64()).unwrap_or(0)
            );
            if let Value::Object(map) = peer {
                map.insert(
                    "last_error".into(),
                    errors.get(&key).cloned().unwrap_or_default().into(),
                );
            }
        }
        out.sort_by(|a, b| {
            let online_a = a.get("online").and_then(|v| v.as_bool()).unwrap_or(false);
            let online_b = b.get("online").and_then(|v| v.as_bool()).unwrap_or(false);
            let name_a = a
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let name_b = b
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            (!online_a, name_a).cmp(&(!online_b, name_b))
        });
        let seen: HashSet<(String, i64)> = out
            .iter()
            .map(|peer| {
                (
                    peer.get("address")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    peer.get("port").and_then(|v| v.as_i64()).unwrap_or(0),
                )
            })
            .collect();
        let default_port = self.cfg.read().unwrap().sync_port;
        let manual = self.cfg.read().unwrap().manual_peers.clone();
        for entry in manual {
            let Some((address, port)) = parse_peer_address(&entry, default_port) else {
                continue;
            };
            if seen.contains(&(address.clone(), port)) {
                continue;
            }
            out.push(json!({
                "device_id": "",
                "name": entry,
                "address": address,
                "port": port,
                "folders": [],
                "online": false,
                "last_seen": 0.0,
                "manual": true,
                "last_error": errors.get(&entry).cloned().unwrap_or_default(),
            }));
        }
        out
    }

    pub fn snapshot(&self) -> Value {
        let (device_id, device_name, public_config, sync_port, started_at, sessions) = {
            let cfg = self.cfg.read().unwrap();
            let state = self.state.lock().unwrap();
            let mut sessions: Vec<String> = state.sessions.iter().cloned().collect();
            sessions.sort();
            (
                cfg.device_id.clone(),
                cfg.device_name.clone(),
                cfg.public_dict(),
                cfg.sync_port,
                state.started_at,
                sessions,
            )
        };
        let discovery_failed = self
            .discovery
            .lock()
            .unwrap()
            .as_ref()
            .map(|d| d.failed())
            .unwrap_or(false);
        let conflicts = self
            .store
            .list_conflicts(None, 20)
            .map(|rows| serde_json::to_value(rows).unwrap_or(Value::Array(Vec::new())))
            .unwrap_or(Value::Array(Vec::new()));
        let logs: Vec<Value> = self.logs.lock().unwrap().iter().cloned().collect();
        json!({
            "device": {
                "device_id": device_id,
                "device_name": device_name,
                "version": crate::VERSION,
                "mode": self.mode,
                "started_at": started_at,
            },
            "config": public_config,
            "server": {
                "sync_port": sync_port,
                "discovery": self.enable_discovery.load(Ordering::SeqCst) && !discovery_failed,
            },
            "folders": self.folder_views(),
            "peers": self.peers_view(),
            "stats": self.items.stats(),
            "items": self.items.snapshot(),
            "logs": logs,
            "conflicts": conflicts,
            "update": self.update_info.lock().unwrap().clone().unwrap_or(json!({})),
            "update_job": self.update_job.lock().unwrap().clone().unwrap_or(json!({})),
            "auto_update_supported": false,
            "sessions": sessions,
        })
    }

    fn publish_folders(&self, force: bool) {
        let now = now_secs();
        {
            let mut state = self.state.lock().unwrap();
            if !force && now - state.last_folders_publish < 0.4 {
                return;
            }
            state.last_folders_publish = now;
        }
        let folders = self.folder_views();
        self.bus.publish(json!({"type": "folders", "folders": folders}));
    }

    fn publish_peers(&self, force: bool) {
        let now = now_secs();
        {
            let mut state = self.state.lock().unwrap();
            if !force && now - state.last_peers_publish < PEER_PUBLISH_INTERVAL {
                return;
            }
            state.last_peers_publish = now;
        }
        let peers = self.peers_view();
        self.bus.publish(json!({"type": "peers", "peers": peers}));
    }

    // ------------------------------------------------------------------ 控制 API
    pub fn add_folder(
        self: &Arc<Self>,
        path: &str,
        name: Option<&str>,
        folder_id: Option<&str>,
    ) -> Result<Value> {
        let folder = {
            let mut cfg = self.cfg.write().unwrap();
            let folder = cfg.add_folder(path, name, folder_id)?;
            cfg.save()?;
            folder
        };
        {
            let mut state = self.state.lock().unwrap();
            state
                .scan_state
                .insert(folder.id.clone(), ScanState::default());
            state.missing_seen.remove(&folder.id);
            state.matcher_cache.remove(&folder.id);
        }
        self.folder_locks
            .lock()
            .unwrap()
            .insert(folder.id.clone(), Arc::new(Mutex::new(())));
        self.publish_folders(true);
        self.wake.notify();
        self.announce();
        self.log(
            "INFO",
            &format!("已添加共享文件夹 [{}] {}", folder.name, folder.path),
        );
        let removed = cleanup_stale_temp(Path::new(&folder.path), 24 * 3600);
        if removed > 0 {
            self.log(
                "INFO",
                &format!("[{}] 清理了 {} 个遗留临时文件", folder.name, removed),
            );
        }
        self.spawn_scan(folder.clone());
        Ok(folder.to_value())
    }

    pub fn remove_folder(&self, folder_id: &str) -> bool {
        let removed_folder = {
            let mut cfg = self.cfg.write().unwrap();
            let Some(folder) = cfg.folder(folder_id).cloned() else {
                return false;
            };
            cfg.remove_folder(folder_id);
            let _ = cfg.save();
            folder
        };
        let _ = self.store.forget_folder(folder_id);
        {
            let mut state = self.state.lock().unwrap();
            state.scan_state.remove(folder_id);
            state.missing_seen.remove(folder_id);
            state.matcher_cache.remove(folder_id);
        }
        self.folder_locks.lock().unwrap().remove(folder_id);
        self.publish_folders(true);
        self.wake.notify();
        self.announce();
        self.log(
            "INFO",
            &format!("已移除共享文件夹 [{}]", removed_folder.name),
        );
        true
    }

    pub fn update_folder(&self, folder_id: &str, patch: &Value) -> Result<Value> {
        let folder = {
            let mut cfg = self.cfg.write().unwrap();
            let Some(folder) = cfg.folders.iter_mut().find(|f| f.id == folder_id) else {
                return Err(anyhow!("文件夹不存在"));
            };
            if let Some(name) = patch.get("name").and_then(|v| v.as_str()) {
                let trimmed: String = name.trim().chars().take(60).collect();
                if !trimmed.is_empty() {
                    folder.name = trimmed;
                }
            }
            if let Some(enabled) = patch.get("enabled").and_then(|v| v.as_bool()) {
                folder.enabled = enabled;
            }
            if let Some(peers) = patch.get("peers") {
                let Some(items) = peers.as_array() else {
                    return Err(anyhow!("peers 必须是数组"));
                };
                folder.peers = items
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").to_string())
                    .collect();
            }
            let snapshot = folder.clone();
            cfg.save()?;
            snapshot
        };
        self.publish_folders(true);
        self.wake.notify();
        self.announce();
        Ok(folder.to_value())
    }

    pub fn reorder_folders(&self, ids: &[String]) -> Result<()> {
        let mut cfg = self.cfg.write().unwrap();
        let mut ordered: Vec<FolderConfig> = Vec::new();
        for id in ids {
            if let Some(folder) = cfg.folders.iter().find(|f| &f.id == id) {
                if !ordered.iter().any(|f| &f.id == id) {
                    ordered.push(folder.clone());
                }
            }
        }
        for folder in &cfg.folders {
            if !ordered.iter().any(|f| f.id == folder.id) {
                ordered.push(folder.clone());
            }
        }
        cfg.folders = ordered;
        cfg.save()
    }

    pub fn update_settings(self: &Arc<Self>, patch: &Value) -> Result<Value> {
        let discovery_before = self.enable_discovery.load(Ordering::SeqCst);
        let mut clear_matcher = false;
        {
            let mut cfg = self.cfg.write().unwrap();
            if let Some(value) = patch.get("scan_interval").and_then(|v| v.as_f64()) {
                cfg.scan_interval = value.clamp(1.0, 60.0);
            }
            if let Some(value) = patch.get("max_concurrency").and_then(|v| v.as_i64()) {
                cfg.max_concurrency = value.clamp(1, 8);
            }
            if let Some(value) = patch.get("chunk_size").and_then(|v| v.as_i64()) {
                cfg.chunk_size = value.clamp(16 * 1024, 4 * 1024 * 1024);
            }
            if let Some(secret) = patch.get("cluster_secret").and_then(|v| v.as_str()) {
                let secret = secret.trim();
                if secret.len() < 6 {
                    return Err(anyhow!("集群口令至少 6 个字符"));
                }
                cfg.cluster_secret = secret.to_string();
            }
            if let Some(patterns) = patch.get("ignore_patterns") {
                let Some(items) = patterns.as_array() else {
                    return Err(anyhow!("忽略规则必须是数组"));
                };
                cfg.ignore_patterns = items
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect();
                clear_matcher = true;
            }
            if let Some(value) = patch.get("max_file_size_mb").and_then(|v| v.as_i64()) {
                cfg.max_file_size_mb = value.max(0);
                clear_matcher = true;
            }
            if let Some(value) = patch.get("tombstone_days").and_then(|v| v.as_i64()) {
                cfg.tombstone_days = value.clamp(1, 365);
            }
            if let Some(value) = patch.get("trash_days").and_then(|v| v.as_i64()) {
                cfg.trash_days = value.clamp(1, 365);
            }
            if let Some(value) = patch.get("max_conflicts").and_then(|v| v.as_i64()) {
                cfg.max_conflicts = value.clamp(0, 1000);
            }
            if let Some(value) = patch.get("update_enabled").and_then(|v| v.as_bool()) {
                cfg.update_enabled = value;
            }
            if let Some(repo) = patch.get("update_repo").and_then(|v| v.as_str()) {
                let repo = repo.trim();
                let re = Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$").unwrap();
                if !re.is_match(repo) {
                    return Err(anyhow!("更新仓库格式应为 owner/repo"));
                }
                cfg.update_repo = repo.to_string();
            }
            if let Some(value) = patch
                .get("update_interval_hours")
                .and_then(|v| v.as_f64())
            {
                cfg.update_interval_hours = value.clamp(1.0, 168.0);
            }
            if let Some(value) = patch.get("discovery_enabled").and_then(|v| v.as_bool()) {
                self.enable_discovery.store(value, Ordering::SeqCst);
                cfg.discovery_enabled = value;
            }
            if let Some(peers) = patch.get("manual_peers") {
                let Some(items) = peers.as_array() else {
                    return Err(anyhow!("手动对端必须是数组"));
                };
                cfg.manual_peers = items
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect();
            }
            if let Some(aliases) = patch.get("peer_aliases") {
                let Some(map) = aliases.as_object() else {
                    return Err(anyhow!("设备备注必须是对象"));
                };
                cfg.peer_aliases.clear();
                for (key, value) in map {
                    let key = key.trim();
                    let value = value.as_str().unwrap_or("").trim();
                    if !key.is_empty() && !value.is_empty() {
                        cfg.peer_aliases
                            .insert(key.to_string(), value.to_string());
                    }
                }
            }
            cfg.save()?;
        }
        if clear_matcher {
            self.state.lock().unwrap().matcher_cache.clear();
        }
        self.wake.notify();
        let discovery_after = self.enable_discovery.load(Ordering::SeqCst);
        if discovery_before != discovery_after {
            if let Some(discovery) = self.discovery.lock().unwrap().take() {
                discovery.stop();
            }
            if discovery_after {
                let this: Arc<Orchestrator> = Arc::clone(self);
                let host: Arc<dyn SyncHost> = this;
                let mut discovery = DiscoveryService::new();
                if let Err(err) = discovery.start(host) {
                    self.log("WARNING", &format!("启动发现服务失败: {err}"));
                } else {
                    *self.discovery.lock().unwrap() = Some(discovery);
                }
            }
            self.log(
                "INFO",
                &format!("发现服务已{}", if discovery_after { "启用" } else { "停用" }),
            );
        }
        self.announce();
        self.publish_folders(true);
        Ok(self.cfg.read().unwrap().public_dict())
    }

    pub fn add_manual_peer(&self, entry: &str) -> Result<Vec<String>> {
        let default_port = self.cfg.read().unwrap().sync_port;
        let Some((address, port)) = parse_peer_address(entry, default_port) else {
            return Err(anyhow!("格式应为 IP:端口"));
        };
        let text = format!("{address}:{port}");
        let mut cfg = self.cfg.write().unwrap();
        if !cfg.manual_peers.contains(&text) {
            cfg.manual_peers.push(text);
            cfg.save()?;
        }
        drop(cfg);
        self.wake.notify();
        Ok(self.cfg.read().unwrap().manual_peers.clone())
    }

    pub fn remove_manual_peer(&self, entry: &str) -> Result<Vec<String>> {
        let mut cfg = self.cfg.write().unwrap();
        cfg.manual_peers.retain(|item| item != entry);
        cfg.save()?;
        Ok(cfg.manual_peers.clone())
    }

    pub fn sync_now(&self, folder_id: Option<&str>) {
        if let Some(folder_id) = folder_id {
            if let Some(folder) = self.cfg.read().unwrap().folder(folder_id).cloned() {
                let this = unsafe { self.arc_self() };
                std::thread::spawn(move || {
                    let _ = this.ensure_manifest(&folder);
                });
            }
        }
        {
            let mut state = self.state.lock().unwrap();
            let target = now_secs() - 5.0;
            for peer in state.peers.values_mut() {
                peer.last_seen = peer.last_seen.max(target);
            }
        }
        self.wake.notify();
        self.log(
            "INFO",
            &format!(
                "已请求立即同步{}",
                folder_id.map(|id| format!(" [{id}]")).unwrap_or_default()
            ),
        );
    }

    pub fn resolve_conflict(&self, conflict_id: i64) -> bool {
        self.store.remove_conflict(conflict_id).unwrap_or(false)
    }

    pub fn browse(&self, path: Option<&str>) -> Value {
        let Some(path) = path.filter(|p| !p.is_empty()) else {
            if cfg!(windows) {
                let drives: Vec<String> = ('A'..='Z')
                    .map(|letter| format!("{letter}:\\"))
                    .filter(|drive| Path::new(drive).exists())
                    .collect();
                return json!({"path": "", "parent": null, "dirs": [], "drives": drives});
            }
            let home = home_dir();
            return self.browse(Some(&home.to_string_lossy()));
        };
        let mut target = PathBuf::from(path);
        if let Ok(canonical) = std::fs::canonicalize(&target) {
            target = canonical;
        }
        if !target.is_dir() {
            target = home_dir();
        }
        let mut dirs: Vec<Value> = Vec::new();
        match std::fs::read_dir(&target) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        dirs.push(json!({
                            "name": entry.file_name().to_string_lossy(),
                            "path": path.to_string_lossy(),
                        }));
                    }
                }
            }
            Err(err) => {
                return json!({
                    "path": target.to_string_lossy(),
                    "parent": target.parent().filter(|p| *p != target.as_path()).map(|p| p.to_string_lossy().into_owned()),
                    "dirs": [],
                    "drives": [],
                    "error": format!("无权限访问: {err}"),
                });
            }
        }
        dirs.sort_by(|a, b| {
            a.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase()
                .cmp(
                    &b.get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase(),
                )
        });
        let parent = target
            .parent()
            .filter(|p| *p != target.as_path())
            .map(|p| p.to_string_lossy().into_owned());
        json!({
            "path": target.to_string_lossy(),
            "parent": parent,
            "dirs": dirs,
            "drives": [],
        })
    }

    pub fn reveal(&self, folder_id: &str, relpath: Option<&str>) -> bool {
        let Some(folder) = self.cfg.read().unwrap().folder(folder_id).cloned() else {
            return false;
        };
        let target = match relpath.filter(|p| !p.is_empty()) {
            Some(rel) => match safe_join(Path::new(&folder.path), rel) {
                Ok(path) => path,
                Err(_) => return false,
            },
            None => PathBuf::from(&folder.path),
        };
        let result = if target.is_file() {
            std::process::Command::new("explorer.exe")
                .arg(format!("/select,{}", target.to_string_lossy()))
                .spawn()
        } else {
            std::process::Command::new("explorer.exe")
                .arg(&target)
                .spawn()
        };
        result.is_ok()
    }

    pub fn check_update(&self, force: bool) -> Value {
        let (enabled, repo) = {
            let cfg = self.cfg.read().unwrap();
            (cfg.update_enabled, cfg.update_repo.clone())
        };
        if !force && !enabled {
            return self
                .update_info
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(json!({}));
        }
        let info = updater::check_for_update(&repo, crate::VERSION, force);
        let value = serde_json::to_value(&info).unwrap_or_else(|_| json!({}));
        *self.update_info.lock().unwrap() = Some(value.clone());
        *self.last_update_check.lock().unwrap() = now_secs();
        if info.available {
            self.log(
                "INFO",
                &format!("发现新版本 v{}（当前 v{}）", info.latest, crate::VERSION),
            );
        } else if !info.error.is_empty() {
            self.log("DEBUG", &format!("检查更新失败: {}", info.error));
        }
        self.bus
            .publish(json!({"type": "update", "update": value.clone()}));
        value
    }

    pub fn apply_update(self: &Arc<Self>) -> Result<Value> {
        if self.apply_running.swap(true, Ordering::SeqCst) {
            return Err(anyhow!("更新已在进行中"));
        }
        let info = self
            .update_info
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(json!({}));
        if info.get("available").and_then(|v| v.as_bool()) != Some(true) {
            self.apply_running.store(false, Ordering::SeqCst);
            return Err(anyhow!("当前没有可用的更新"));
        }
        if !updater::can_self_update() {
            self.apply_running.store(false, Ordering::SeqCst);
            return Err(anyhow!(
                "当前是开发/测试运行，无法自动替换程序；请手动下载 Release 中的便携包"
            ));
        }
        let version = info
            .get("latest")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if version.is_empty() {
            self.apply_running.store(false, Ordering::SeqCst);
            return Err(anyhow!("缺少目标版本号"));
        }
        let job = json!({
            "running": true,
            "phase": "正在准备",
            "percent": 2,
            "detail": "",
            "details": [],
            "error": "",
            "version": version,
            "downloaded": 0,
            "total": 0,
        });
        *self.update_job.lock().unwrap() = Some(job.clone());
        self.publish_job();
        let this = Arc::clone(self);
        std::thread::Builder::new()
            .name("lansync-update-apply".into())
            .spawn(move || this.apply_update_worker(version))?;
        Ok(job)
    }

    fn apply_update_worker(&self, version: String) {
        let result = (|| -> Result<()> {
            let (repo, data_dir, mode, ui_port) = {
                let cfg = self.cfg.read().unwrap();
                (
                    cfg.update_repo.clone(),
                    cfg.data_dir.clone(),
                    self.mode.clone(),
                    cfg.ui_port,
                )
            };
            self.job_set("正在查询安装包", 3.0, "正在连接 GitHub 查询版本", true, "");
            let exe_name = updater::current_exe_name();
            let assets = updater::resolve_assets(&repo, &version, &exe_name)?;
            self.job_set(
                "正在下载更新包",
                5.0,
                "✓ 已找到官方安装包",
                true,
                "",
            );
            let update_dir = data_dir.join("update");
            std::fs::create_dir_all(&update_dir)?;
            let exe_dest = update_dir.join(format!("lan-sync-{version}.exe"));
            let this = self;
            let mut progress = |done: u64, total: u64| {
                let percent = if total > 0 {
                    5.0 + (done as f64 / total as f64 * 70.0).min(70.0)
                } else {
                    10.0
                };
                this.job_progress(percent, done, total);
            };
            updater::download(
                &assets.exe.url,
                &exe_dest,
                &assets.exe.digest,
                1024 * 1024,
                true,
                Some(&mut progress),
            )?;
            self.job_set(
                "校验更新包",
                86.0,
                "✓ 更新包 SHA256 校验通过",
                true,
                "",
            );
            let target = std::env::current_exe()?;
            let target_dir = target
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| data_dir.clone());
            let loader_dest = update_dir.join(updater::LOADER_DLL);
            let mut loader_path = None;
            if let Some(loader) = &assets.loader {
                let mut loader_progress = |done: u64, total: u64| {
                    let percent = if total > 0 {
                        86.0 + (done as f64 / total as f64 * 5.0).min(5.0)
                    } else {
                        90.0
                    };
                    this.job_progress(percent, done, total);
                };
                updater::download(
                    &loader.url,
                    &loader_dest,
                    &loader.digest,
                    64 * 1024,
                    false,
                    Some(&mut loader_progress),
                )?;
                loader_path = Some(loader_dest);
            } else if !target_dir.join(updater::LOADER_DLL).exists() {
                return Err(anyhow!(
                    "发布包缺少 WebView2Loader.dll，无法安全升级；请手动安装完整便携包"
                ));
            }
            let name = target
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let sibling = if name == "lan-sync.exe" {
                let path = target_dir.join(updater::LEGACY_EXE);
                if path.exists() {
                    Some(path)
                } else {
                    None
                }
            } else if name == "lansync.exe" {
                Some(target_dir.join(updater::CANONICAL_EXE))
            } else {
                None
            };
            let mut restart_argv: Vec<String> = std::env::args()
                .skip(1)
                .map(|arg| {
                    if arg.contains(' ') {
                        // Start-Process -ArgumentList 用空格拼接；含空格的路径必须自带引号。
                        format!("\"{arg}\"")
                    } else {
                        arg
                    }
                })
                .collect();
            if !restart_argv.iter().any(|arg| arg == "--wait-lock") {
                restart_argv.push("--wait-lock".to_string());
            }
            self.job_set("正在安装更新", 94.0, "正在替换程序并重启", true, "");
            appupdate::schedule(&ApplyParams {
                target: target.clone(),
                new_exe: exe_dest,
                new_loader: loader_path,
                data_dir: data_dir.clone(),
                mode: mode.clone(),
                restart_argv,
                ui_port,
                sibling,
                pid: std::process::id(),
            })?;
            self.job_set(
                "正在重启并替换程序",
                96.0,
                "更新脚本已启动，程序即将重启",
                true,
                "",
            );
            if mode != "service" {
                self.request_quit();
            }
            Ok(())
        })();
        if let Err(err) = result {
            self.apply_running.store(false, Ordering::SeqCst);
            self.log("WARNING", &format!("自动更新失败: {err:#}"));
            self.job_set("更新失败", 100.0, &format!("✗ {err}"), false, &err.to_string());
        }
    }

    fn job_set(
        &self,
        phase: &str,
        percent: f64,
        detail: &str,
        running: bool,
        error: &str,
    ) {
        let mut guard = self.update_job.lock().unwrap();
        let job = guard.get_or_insert_with(|| json!({"details": []}));
        if let Some(object) = job.as_object_mut() {
            object.insert("phase".into(), phase.into());
            object.insert("percent".into(), percent.into());
            object.insert("running".into(), running.into());
            object.insert("detail".into(), detail.into());
            object.insert("error".into(), error.into());
            let details = object
                .entry("details")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .expect("details array");
            if !detail.is_empty() && !details.iter().any(|item| item.as_str() == Some(detail)) {
                details.push(detail.into());
                if details.len() > 80 {
                    details.remove(0);
                }
            }
        }
        let value = job.clone();
        drop(guard);
        self.bus
            .publish(json!({"type": "update_job", "job": value}));
    }

    fn job_progress(&self, percent: f64, downloaded: u64, total: u64) {
        let mut guard = self.update_job.lock().unwrap();
        let job = guard.get_or_insert_with(|| json!({}));
        if let Some(object) = job.as_object_mut() {
            object.insert("percent".into(), percent.into());
            object.insert("downloaded".into(), downloaded.into());
            object.insert("total".into(), total.into());
            object.insert("phase".into(), "正在下载更新包".into());
        }
        let value = job.clone();
        drop(guard);
        self.bus
            .publish(json!({"type": "update_job", "job": value}));
    }

    fn publish_job(&self) {
        let job = self.update_job.lock().unwrap().clone().unwrap_or(json!({}));
        self.bus
            .publish(json!({"type": "update_job", "job": job}));
    }

    pub fn auto_update_supported(&self) -> bool {
        updater::can_self_update()
    }

    fn announce(&self) {
        if let Some(discovery) = self.discovery.lock().unwrap().as_ref() {
            discovery.announce_now();
        }
    }
}

impl SyncHost for Orchestrator {
    fn session_config(&self) -> SessionConfig {
        let cfg = self.cfg.read().unwrap();
        SessionConfig {
            device_id: cfg.device_id.clone(),
            device_name: cfg.device_name.clone(),
            cluster_secret: cfg.cluster_secret.clone(),
            chunk_size: cfg.chunk_size as usize,
            max_concurrency: cfg.max_concurrency as usize,
            max_conflicts: cfg.max_conflicts,
            sync_port: cfg.sync_port,
            multicast_group: cfg.multicast_group.clone(),
            multicast_port: cfg.multicast_port,
            folders: cfg.folders.clone(),
        }
    }

    fn store(&self) -> &Store {
        &self.store
    }

    fn items(&self) -> &ItemManager {
        &self.items
    }

    fn bus(&self) -> &EventBus {
        &self.bus
    }

    fn trash(&self) -> &Trash {
        &self.trash
    }

    fn ensure_manifest(&self, folder: &FolderConfig) -> Result<ScanResult> {
        Orchestrator::ensure_manifest(self, folder)
    }

    fn matcher_for(&self, folder: &FolderConfig) -> IgnoreMatcher {
        Orchestrator::matcher_for(self, folder)
    }

    fn pending_deletions(&self, folder_id: &str) -> HashSet<String> {
        self.state
            .lock()
            .unwrap()
            .missing_seen
            .get(folder_id)
            .cloned()
            .unwrap_or_default()
    }

    fn peer_allowed(&self, folder: &FolderConfig, device_id: &str) -> bool {
        folder.peers.is_empty() || device_id.is_empty() || folder.peers.iter().any(|p| p == device_id)
    }

    fn accept_peer(&self, peer: &PeerInfo, address: &str) -> bool {
        if peer.device_id == self.cfg.read().unwrap().device_id {
            return false;
        }
        self.note_peer(peer, Some(address));
        self.log(
            "INFO",
            &format!("对端已连接：{} ({address})", peer.device_name),
        );
        true
    }

    fn note_peer(&self, peer: &PeerInfo, address: Option<&str>) {
        let device_id = self.cfg.read().unwrap().device_id.clone();
        if peer.device_id == device_id {
            return;
        }
        let now = now_secs();
        let (name, address_text) = {
            let mut state = self.state.lock().unwrap();
            let runtime = state.peers.entry(peer.device_id.clone()).or_insert_with(|| {
                PeerRuntime {
                    device_id: peer.device_id.clone(),
                    name: peer.device_name.clone(),
                    address: peer.address.clone(),
                    port: peer.sync_port,
                    folders: Vec::new(),
                    last_seen: 0.0,
                    connected_at: 0.0,
                }
            });
            if !peer.device_name.is_empty() {
                runtime.name = peer.device_name.clone();
            }
            let candidate = address.or(Some(&peer.address)).unwrap_or("");
            if !candidate.is_empty() {
                runtime.address = candidate.to_string();
            }
            if peer.sync_port > 0 {
                runtime.port = peer.sync_port;
            }
            if !peer.folders.is_empty() {
                runtime.folders = peer.folders.clone();
            }
            runtime.last_seen = now;
            (runtime.name.clone(), runtime.address.clone())
        };
        let _ = self.store.upsert_peer(&peer.device_id, &name, &address_text, None);
        self.wake.notify();
        self.publish_peers(true);
    }

    fn begin_session(&self, device_id: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        if !state.sessions.insert(device_id.to_string()) {
            return false;
        }
        if let Some(peer) = state.peers.get_mut(device_id) {
            peer.connected_at = now_secs();
        }
        drop(state);
        self.publish_peers(true);
        true
    }

    fn end_session(&self, device_id: &str) {
        let mut state = self.state.lock().unwrap();
        state.sessions.remove(device_id);
        if let Some(peer) = state.peers.get_mut(device_id) {
            peer.connected_at = 0.0;
        }
        drop(state);
        self.publish_peers(true);
    }

    fn after_session(&self, peer: &PeerInfo, stats: &SessionStats) {
        let summary = stats.summary();
        if stats.any() {
            self.log(
                "INFO",
                &format!(
                    "与 {} 会话结束：↑{} ↓{} 删除{} 冲突{} 失败{}",
                    peer.device_name,
                    summary["pushed"],
                    summary["pulled"],
                    summary["deleted"],
                    summary["conflicts"],
                    summary["failed"]
                ),
            );
        }
        self.publish_peers(true);
    }

    fn log(&self, level: &str, message: &str) {
        let parsed = match level {
            "DEBUG" => Level::Debug,
            "WARNING" => Level::Warning,
            "ERROR" => Level::Error,
            _ => Level::Info,
        };
        logging::log(parsed, "lansync", message);
        self.bus.publish(json!({
            "type": "log",
            "level": level,
            "time": now_secs(),
            "logger": "lansync",
            "message": message,
        }));
    }

    fn set_sync_port(&self, port: i64) {
        {
            let mut cfg = self.cfg.write().unwrap();
            cfg.sync_port = port;
            let _ = cfg.save();
        }
        self.state.lock().unwrap().sync_port = port;
    }

    fn dial_candidates(&self) -> Vec<(String, i64, Option<String>)> {
        let now = now_secs();
        let default_port = self.cfg.read().unwrap().sync_port;
        let peers: Vec<PeerRuntime> = self
            .state
            .lock()
            .unwrap()
            .peers
            .values()
            .cloned()
            .collect();
        let mut out: Vec<(String, i64, Option<String>)> = Vec::new();
        let mut seen: HashSet<(String, i64)> = HashSet::new();
        for peer in peers {
            if peer.device_id.is_empty() || peer.address.is_empty() {
                continue;
            }
            if now - peer.last_seen > 120.0 && peer.connected_at == 0.0 {
                continue;
            }
            let key = (peer.address.clone(), if peer.port > 0 { peer.port } else { default_port });
            if seen.insert(key.clone()) {
                out.push((key.0, key.1, Some(peer.device_id)));
            }
        }
        for entry in self.cfg.read().unwrap().manual_peers.clone() {
            let Some(parsed) = parse_peer_address(&entry, default_port) else {
                continue;
            };
            if seen.insert(parsed.clone()) {
                out.push((parsed.0, parsed.1, None));
            }
        }
        out
    }

    fn note_peer_error(&self, key: &str, message: &str) {
        let mut state = self.state.lock().unwrap();
        if message.is_empty() {
            state.peer_errors.remove(key);
        } else {
            state.peer_errors.insert(key.to_string(), message.to_string());
        }
    }
}

pub fn parse_peer_address(entry: &str, default_port: i64) -> Option<(String, i64)> {
    let text = entry.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail
            .trim_start_matches(':')
            .trim();
        let port = if port.is_empty() {
            default_port
        } else {
            port.parse::<i64>().ok()?
        };
        return Some((host.to_string(), port));
    }
    if text.matches(':').count() == 1 {
        let (host, port) = text.rsplit_once(':')?;
        return port
            .trim()
            .parse::<i64>()
            .ok()
            .map(|port| (host.trim().to_string(), port));
    }
    Some((text.to_string(), default_port))
}

fn home_dir() -> PathBuf {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_address_parsing() {
        assert_eq!(
            parse_peer_address("192.168.1.8:8788", 8788),
            Some(("192.168.1.8".to_string(), 8788))
        );
        assert_eq!(
            parse_peer_address("host", 8788),
            Some(("host".to_string(), 8788))
        );
        assert_eq!(
            parse_peer_address("[::1]:9000", 8788),
            Some(("::1".to_string(), 9000))
        );
        assert_eq!(parse_peer_address("", 8788), None);
    }
}
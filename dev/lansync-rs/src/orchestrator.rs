//! 编排器：装配所有部件，持有全局状态，向 UI 提供控制面。
//!
//! 生命周期：start() 先起网络，再在后台做首次扫描；stop() 逆序收敛。

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Result};
use regex::Regex;
use serde_json::{json, Value};

use crate::appupdate::{self, ApplyParams};
use crate::config::{Config, FolderConfig, ShareNotice, ShareOffer};
use crate::conn::ConnectionRegistry;
use crate::identity::normalize_folder_id;
use crate::dialer::Dialer;
use crate::discovery::DiscoveryService;
use crate::engine::{SessionConfig, SessionStats, SyncHost};
use crate::ignore::{read_ignore_file, IgnoreMatcher};
use crate::logging::{self, Level};
use crate::pairing::{self, PairRequest};
use crate::progress::{EventBus, ItemManager};
use crate::protocol::{get_str, FrameReader, FrameWriter, PeerInfo, HANDSHAKE_MAX_FRAME};
use crate::scanner::{manifest_as_records, mtime_ns, scan_folder, ScanResult};
use crate::server::SyncServer;
use crate::store::Store;
use crate::task_progress::TaskManager;
use crate::trash::Trash;
use crate::updater;
use crate::util::{cleanup_stale_temp, now_secs, safe_join};

const ONLINE_WINDOW: f64 = 90.0;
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

    /// 带"已见代号"的等待：通知发生在进入 wait 之前（代号已变）时也能立即返回，
    /// 避免扫描刚发现变化就 notify、拨号器随后才进入 60 秒空闲等待而错过通知。
    pub fn wait_since(&self, seen: &mut u64, timeout: Duration) {
        if self.is_cancelled() {
            return;
        }
        let deadline = std::time::Instant::now() + timeout;
        let mut guard = self.generation.lock().unwrap();
        loop {
            if self.is_cancelled() || *guard != *seen {
                *seen = *guard;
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

/// 设备地址来源：局域网组播发现 vs 手动添加（蒲公英等远程组网）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddrSource {
    Discovery,
    Manual,
}

impl AddrSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Discovery => "discovery",
            Self::Manual => "manual",
        }
    }

    #[cfg(test)]
    fn parse(text: &str) -> Self {
        if text == "manual" {
            Self::Manual
        } else {
            Self::Discovery
        }
    }
}

/// 合并同一台设备新旧地址：局域网优先做主地址，远程地址保留为备用。
/// 返回 (主地址, 主端口, 主来源, 备用地址, 备用端口, 备用来源)。
fn merge_peer_address(
    current: Option<(&str, i64, AddrSource)>,
    current_alt: (&str, i64, AddrSource),
    candidate: (&str, i64),
    candidate_source: AddrSource,
) -> (String, i64, AddrSource, String, i64, AddrSource) {
    if candidate.0.is_empty() {
        if let Some((addr, port, source)) = current {
            return (
                addr.to_string(),
                port,
                source,
                current_alt.0.to_string(),
                current_alt.1,
                current_alt.2,
            );
        }
        return (
            String::new(),
            0,
            candidate_source,
            String::new(),
            0,
            candidate_source,
        );
    }
    let Some((addr, port, source)) = current else {
        return (
            candidate.0.to_string(),
            candidate.1,
            candidate_source,
            String::new(),
            0,
            candidate_source,
        );
    };
    if addr == candidate.0 {
        return (
            addr.to_string(),
            if candidate.1 > 0 { candidate.1 } else { port },
            source,
            current_alt.0.to_string(),
            current_alt.1,
            current_alt.2,
        );
    }
    match (source, candidate_source) {
        // 已走局域网，又看到手动添加的远程地址：远程留作备用，不抢主地址。
        (AddrSource::Discovery, AddrSource::Manual) => (
            addr.to_string(),
            port,
            source,
            candidate.0.to_string(),
            candidate.1,
            AddrSource::Manual,
        ),
        // 原先只有远程地址，现在局域网出现了：局域网上位，远程退为备用。
        (AddrSource::Manual, AddrSource::Discovery) => (
            candidate.0.to_string(),
            candidate.1,
            AddrSource::Discovery,
            addr.to_string(),
            port,
            source,
        ),
        // 同类来源换了地址：主地址换成新的，旧地址留作备用。
        _ => {
            let alt = if current_alt.0.is_empty() || current_alt.0 == addr {
                (addr, port, source)
            } else {
                current_alt
            };
            (
                candidate.0.to_string(),
                candidate.1,
                source,
                alt.0.to_string(),
                alt.1,
                alt.2,
            )
        }
    }
}

#[derive(Clone, Debug)]
struct PeerRuntime {
    device_id: String,
    name: String,
    /// 对端在免密发现宣告里广播的 ECDSA 公钥；用于配对请求验签与 ECDH 加密。
    device_pub: String,
    address: String,
    port: i64,
    /// 主地址来源：discovery=局域网组播发现，manual=手动添加（蒲公英等远程组网）。
    address_source: AddrSource,
    /// 备用地址：主地址走局域网时保留的远程地址（或反之），用于主路不通时补连。
    alt_address: String,
    alt_port: i64,
    /// 备用地址来源：与 alt_address 一一对应，不能靠主地址取反推断。
    alt_source: AddrSource,
    folders: Vec<String>,
    /// 最近一次发现/握手看到对端的时间（含未配对的发现线索）。
    last_seen: f64,
    /// 最近一次成功握手或会话活动时间；只有配对成功才更新，发现线索不会算在线。
    connected_at: f64,
    /// 最近一次成功签名握手的时间，用于区分「已发现」与「已配对」。
    handshake_at: f64,
    /// 最近一次握手协商出的协议版本（1 = 仅文件，2 = 含目录清单）。
    protocol: i64,
}

impl PeerRuntime {
    /// 仅按握手/会话活动时间判断在线；发现线索（last_seen）不算在线。
    fn online(&self) -> bool {
        now_secs() - self.connected_at < ONLINE_WINDOW
    }

    fn public(&self, online: bool) -> Value {
        json!({
            "device_id": self.device_id,
            "name": self.name,
            "address": self.address,
            "port": self.port,
            "source": self.address_source.as_str(),
            "remote": self.address_source == AddrSource::Manual,
            "alt_address": self.alt_address,
            "alt_port": self.alt_port,
            "alt_source": if self.alt_address.is_empty() {
                self.address_source.as_str()
            } else {
                self.alt_source.as_str()
            },
            "alt_remote": !self.alt_address.is_empty() && self.alt_source == AddrSource::Manual,
            "folders": self.folders,
            "online": online,
            "paired": self.handshake_at > 0.0,
            "discovered": self.last_seen > 0.0,
            "last_seen": self.last_seen,
            "protocol": self.protocol,
        })
    }
}

#[derive(Clone, Debug)]
struct SentPair {
    request_id: String,
    device_id: String,
    device_name: String,
    created_at: f64,
    /// 对端同步地址与端口：手动地址配对时本机尚未缓存该对端，需用这里的地址写入配置。
    address: String,
    port: i64,
    /// 对端设备公钥（发起时 TCP 直连探测并验签所用公钥的快照），确认帧只能用这把公钥验签。
    device_pub: String,
    /// 原始请求的规范哈希：确认/拒绝帧必须回签它，防跨请求拼接与 TOCTOU 换公钥。
    request_hash: String,
    /// 本机屏幕向用户展示的 6 位配对码（对方需在它的屏幕上输入这串数字）。
    sas: String,
}

/// 对端是否在线：最近握手/会话活动在 90 秒窗口内，**或**当前正与该对端
/// 会话。同步长会话可能超过 90 秒，只看时间窗口会把正在传输的对端显示成
/// 离线，长会话结束后 90 秒内也可能误判为离线。
fn peer_is_online(state: &State, runtime: &PeerRuntime) -> bool {
    runtime.online() || state.sessions.contains(&runtime.device_id)
}

#[derive(Clone, Default)]
struct ScanState {
    scanning: bool,
    last_scan: f64,
    last_error: String,
    /// 上次记录的“忽略/超限/读不到”提示与文件错误摘要。
    /// 内容不变就不重复写日志，避免空闲扫描刷屏。
    last_skip_note: String,
    last_file_errors: String,
    digest: String,
    files: i64,
    bytes: i64,
    hashed: i64,
    excluded: usize,
    unreadable: usize,
    skipped_symlinks: usize,
    skipped_large: usize,
    /// 最近一次本机扫描发现清单变化的时刻（用于界面判断“有改动待同步”，
    /// 避免最后一次同步时间还在、实际尚未把改动推给对端时显示“已同步”）。
    changed_at: f64,
}

type MatcherKey = (Vec<String>, i64, Option<i64>);

/// 配对确认在途占位守卫：作用域结束（无论成功、失败还是提前 return）自动释放占位。
struct PairInflightGuard<'a> {
    state: &'a Mutex<State>,
    id: String,
}

impl Drop for PairInflightGuard<'_> {
    fn drop(&mut self) {
        self.state.lock().unwrap().pair_inflight.remove(&self.id);
    }
}

struct State {
    peers: HashMap<String, PeerRuntime>,
    sessions: HashSet<String>,
    peer_errors: HashMap<String, String>,
    /// 其他设备发来的待确认配对请求（secret 仅在内存中，API 不返回）。
    pair_requests: Vec<PairRequest>,
    /// 本机已发出、等待对方点「确定」的配对请求。
    sent_pair_requests: Vec<SentPair>,
    /// 已受理过的 request_id → 受理时间，防重放。
    seen_pair_requests: HashMap<String, f64>,
    /// 正在确认中的配对 request_id：锁内原子占位，防同一请求被双击/并发帧确认两次。
    pair_inflight: HashSet<String>,
    /// 安全类告警节流（key → 上次记录时间），防伪造包刷爆日志。
    security_notice_at: HashMap<String, f64>,
    scan_state: HashMap<String, ScanState>,
    missing_seen: HashMap<String, HashSet<String>>,
    missing_dirs_seen: HashMap<String, HashSet<String>>,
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
    /// 一次性耗时任务的进度（检查更新/扫描/清空回收区/导出/导入）。
    pub tasks: Arc<TaskManager>,
    pub trash: Trash,
    logs: Arc<Mutex<VecDeque<Value>>>,
    state: Mutex<State>,
    folder_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// 正在同步的文件夹占位。多台设备同时连本机时，同一文件夹只允许一个
    /// 会话执行动作，其余会话跳过并在下个拨号周期重试，避免基于过期快照
    /// 重复产生冲突副本。
    folder_sessions: Mutex<HashSet<String>>,
    /// 活跃 TCP 连接注册表：停机时统一 shutdown，避免退出被会话读超时拖住。
    connections: Arc<ConnectionRegistry>,
    stop: Arc<AtomicBool>,
    quit: AtomicBool,
    scan_cancel: AtomicBool,
    /// 本轮扫描是否发现清单变化；扫描循环据此决定是否降频。
    scan_changed: AtomicBool,
    wake: Arc<Wake>,
    server: Mutex<Option<SyncServer>>,
    discovery: Mutex<Option<DiscoveryService>>,
    /// 串行化发现服务的停止与重启：避免两个并发配对确认交错覆盖 `self.discovery` 留下孤儿线程。
    discovery_restart_lock: Mutex<()>,
    dialer: Mutex<Option<Dialer>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// 按需触发的扫描/立即同步线程（spawn_scan、sync_now）：停机时要等它们结束，
    /// 否则 stop() 打印「已停止」后仍可能有线程在写 state.db。
    scan_threads: Mutex<Vec<JoinHandle<()>>>,
    enable_ui: bool,
    enable_discovery: AtomicBool,
    dial_interval: f64,
    update_info: Mutex<Option<Value>>,
    update_job: Mutex<Option<Value>>,
    last_update_check: Mutex<f64>,
    update_check_running: AtomicBool,
    apply_running: AtomicBool,
    /// 握手摘要缓存：未认证连接也会请求各文件夹 digest/分桶摘要，缓存后
    /// 重复连接不再全表扫描 SQLite；任何台账写入都会清空对应文件夹的缓存。
    digest_cache: Mutex<HashMap<String, String>>,
    bucket_digest_cache: Mutex<HashMap<String, HashMap<String, String>>>,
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
        let manual_peers = cfg.manual_peers.clone();
        let paired_peers = cfg.peer_keys.clone();
        let store = Store::open(&cfg.db_path())?;
        let mut peers = HashMap::new();
        for peer in store.list_peers()? {
            let paired = paired_peers.contains_key(&peer.device_id);
            let short: String = peer.device_id.chars().take(8).collect();
            let display_name = if peer.name.is_empty() {
                short
            } else {
                peer.name.clone()
            };
            let addr = peer.address;
            let prt = if peer.sync_port > 0 {
                peer.sync_port
            } else {
                state_sync_port
            };
            let source = if manual_peers.iter().any(|m| {
                parse_peer_address(m, state_sync_port)
                    .map(|(a, p)| a == addr && p == prt)
                    .unwrap_or(false)
            }) {
                AddrSource::Manual
            } else {
                AddrSource::Discovery
            };
            peers.insert(
                peer.device_id.clone(),
                PeerRuntime {
                    device_id: peer.device_id,
                    name: display_name,
                    device_pub: String::new(),
                    address: addr,
                    port: prt,
                    address_source: source,
                    alt_address: String::new(),
                    alt_port: 0,
                    alt_source: AddrSource::Discovery,
                    folders: Vec::new(),
                    last_seen: peer.last_seen,
                    connected_at: 0.0,
                    // 已配对设备（公钥已绑定）重启后仍要主动回连；
                    // 仅发现过的陌生设备保持 0，等组播或人工配对。
                    handshake_at: if paired {
                        peer.last_seen.max(1.0)
                    } else {
                        0.0
                    },
                    // 磁盘只记录对端身份，不知道版本；等首次握手后刷新。
                    protocol: crate::protocol::PROTOCOL_VERSION,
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
        let tasks = Arc::new(TaskManager::new(Arc::clone(&bus)));
        let trash = Trash::new(&cfg.data_dir);
        Ok(Arc::new(Self {
            cfg: RwLock::new(cfg),
            mode: mode.to_string(),
            bus,
            store,
            items,
            tasks,
            trash,
            logs,
            state: Mutex::new(State {
                peers,
                sessions: HashSet::new(),
                peer_errors: HashMap::new(),
                pair_requests: Vec::new(),
                sent_pair_requests: Vec::new(),
                seen_pair_requests: HashMap::new(),
                pair_inflight: HashSet::new(),
                security_notice_at: HashMap::new(),
                scan_state,
                missing_seen: HashMap::new(),
                missing_dirs_seen: HashMap::new(),
                matcher_cache: HashMap::new(),
                sync_port: state_sync_port,
                started_at: 0.0,
                last_peers_publish: 0.0,
                last_folders_publish: 0.0,
            }),
            folder_locks: Mutex::new(folder_locks),
            folder_sessions: Mutex::new(HashSet::new()),
            connections: Arc::new(ConnectionRegistry::new()),
            stop: Arc::new(AtomicBool::new(false)),
            quit: AtomicBool::new(false),
            scan_cancel: AtomicBool::new(false),
            scan_changed: AtomicBool::new(false),
            wake: Arc::new(Wake::new()),
            server: Mutex::new(None),
            discovery: Mutex::new(None),
            discovery_restart_lock: Mutex::new(()),
            dialer: Mutex::new(None),
            threads: Mutex::new(Vec::new()),
            scan_threads: Mutex::new(Vec::new()),
            enable_ui,
            enable_discovery: AtomicBool::new(discovery_enabled),
            dial_interval,
            update_info: Mutex::new(None),
            update_job: Mutex::new(None),
            last_update_check: Mutex::new(0.0),
            update_check_running: AtomicBool::new(false),
            apply_running: AtomicBool::new(false),
            digest_cache: Mutex::new(HashMap::new()),
            bucket_digest_cache: Mutex::new(HashMap::new()),
        }))
    }

    pub fn wake(&self) -> Arc<Wake> {
        Arc::clone(&self.wake)
    }

    pub fn should_quit(&self) -> bool {
        self.quit.load(Ordering::SeqCst)
    }

    /// 核心是否已停止（stop() 置位）；与 should_quit 不同，stop() 不置 quit。
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    pub fn request_quit(&self) {
        self.quit.store(true, Ordering::SeqCst);
        self.wake.notify();
        // 有内嵌窗口时必须给主窗口投 WM_CLOSE：只置位退出标志的话，窗口
        // 消息循环永远不会醒，程序看起来“没反应”，更新脚本也等不到旧进程
        // 退出。无窗口模式返回 false，由 wait_headless 轮询退出标志收尾。
        crate::window::request_quit();
        self.log("INFO", "收到退出请求");
    }

    pub fn data_dir(&self) -> PathBuf {
        self.cfg.read().unwrap().data_dir.clone()
    }

    pub fn ui_enabled(&self) -> bool {
        self.enable_ui
    }

    pub fn device_id(&self) -> String {
        self.cfg.read().unwrap().device_id.clone()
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

    /// 导出详细日志到程序目录 `data\exports\`，返回生成的文件路径。
    pub fn export_log(&self) -> Result<String> {
        let task_id = self.tasks.begin("导出运行日志", "正在收集日志");
        let result = (|| -> Result<String> {
        let (data_dir, log_dir) = {
            let cfg = self.cfg.read().unwrap();
            (cfg.data_dir.clone(), cfg.log_dir())
        };
        let exports_dir = data_dir.join("exports");
        std::fs::create_dir_all(&exports_dir)?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let mut path = exports_dir.join(format!("lansync-log-{stamp}.txt"));
        let mut index = 1;
        while path.exists() {
            path = exports_dir.join(format!("lansync-log-{stamp}-{index}.txt"));
            index += 1;
        }
        // 按时间顺序拼接轮转备份（.3 最旧、.1 最新）和当前日志，避免导出的
        // 报告只剩最后一小段而看不到出错前的上下文。
        let mut content = String::new();
        for name in ["lansync.log.3", "lansync.log.2", "lansync.log.1", "lansync.log"] {
            if let Ok(text) = std::fs::read_to_string(log_dir.join(name)) {
                if !text.trim().is_empty() {
                    if !content.is_empty() && !content.ends_with('\n') {
                        content.push('\n');
                    }
                    content.push_str(&text);
                }
            }
        }
        if content.trim().is_empty() {
            // 日志文件还不可用时，退回导出界面环形缓冲里的活动日志。
            let logs = self.logs.lock().unwrap();
            content = logs
                .iter()
                .map(|entry| {
                    format!(
                        "{} {:<7} {}\n",
                        entry.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        entry.get("level").and_then(|v| v.as_str()).unwrap_or("INFO"),
                        entry.get("message").and_then(|v| v.as_str()).unwrap_or("")
                    )
                })
                .collect::<String>();
        }
        self.tasks.set(
            &task_id,
            "正在写入导出文件",
            85.0,
            &format!("共 {} 字节", content.len()),
        );
        std::fs::write(&path, content.as_bytes())?;
        Ok(path.to_string_lossy().into_owned())
        })();
        match &result {
            Ok(_) => self.tasks.finish(&task_id, ""),
            Err(err) => self.tasks.finish(&task_id, &err.to_string()),
        }
        result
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
            let _ = store.purge_dir_tombstones(cfg.tombstone_days);
            let _ = store.purge_revived(1);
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
        let resume_dir = tmp_dir.join("resume");
        let _ = crate::resume::cleanup_old(&resume_dir, Duration::from_secs(7 * 24 * 3600));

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
            let discovery = DiscoveryService::new();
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
                // 扫描循环：有变化时按设置的间隔跑，连续多轮无变化逐步降频，
// 空闲时不再每 10 秒遍历整棵目录树（文件多时磁盘/CPU 占用明显）。
                .spawn(move || {
                    let mut idle_rounds = 0u32;
                    let mut wake_seen: u64 = 0;
                    while !stop.load(Ordering::SeqCst) && !this.quit.load(Ordering::SeqCst) {
                        let changed = this.scan_all();
                        let base = this.cfg.read().unwrap().scan_interval;
                        let wait = if changed {
                            idle_rounds = 0;
                            base
                        } else {
                            idle_rounds = idle_rounds.saturating_add(1).min(3);
                            // 有 watcher 事件驱动后，空闲兜底扫描放到 60 秒；
                            // 文件真的变化会立刻唤醒，不再靠轮询发现。
                            if idle_rounds >= 3 {
                                // 生产：事件驱动 + 60 秒兜底；testbed 保持 5 秒，
                                // 让自检的“空闲检查/手动放回”场景能及时观察。
                                if this.mode == "testbed" {
                                    5.0
                                } else {
                                    60.0
                                }
                            } else {
                                (base * (1.0 + 0.5 * idle_rounds as f64)).min(20.0)
                            }
                        };
                        wake.wait_since(&mut wake_seen, Duration::from_secs_f64(wait.max(0.05)));
                    }
                })?;
            self.threads.lock().unwrap().push(handle);
        }
        // 文件变化监听（事件驱动）：有变化立即唤醒扫描循环，空闲时阻塞等待。
        {
            let this = Arc::clone(self);
            let wake = Arc::clone(&self.wake);
            let stop = Arc::clone(&self.stop);
            let handle = crate::watcher::spawn(
                move || {
                    this.cfg
                        .read()
                        .unwrap()
                        .folders
                        .iter()
                        .filter(|folder| folder.enabled)
                        .map(|folder| crate::watcher::WatchTarget {
                            id: folder.id.clone(),
                            path: PathBuf::from(&folder.path),
                        })
                        .collect()
                },
                wake,
                stop,
            );
            self.threads.lock().unwrap().push(handle);
        }
        // 统一调度循环：进度(1s) / 列表推送(10s) / 更新检查(60s) / 清理(6h)。
        // 只保留这一个定时线程；空闲每秒一次轻量 tick，不再额外唤醒其它线程。
        {
            let this = Arc::clone(self);
            let stop = Arc::clone(&self.stop);
            let handle = std::thread::Builder::new()
                .name("lansync-ticker".into())
                .spawn(move || {
                    let mut tick: u64 = 0;
                    while !stop.load(Ordering::SeqCst) && !this.quit.load(Ordering::SeqCst) {
                        this.items.tick();
                        this.tasks.tick();
                        // 10 秒推一次即可：文件夹/设备列表变化不频繁；有新状态变化时
                        // publish_* 会被动作直接触发，避免高频全量推送。
                        if tick % 10 == 0 {
                            this.publish_folders(false);
                            this.publish_peers(false);
                        }
                        // 启动 10 秒后第一次检查更新，之后每 60 秒看一次是否到期。
                        if tick >= 10 && (tick - 10) % 60 == 0 {
                            let (enabled, interval) = {
                                let cfg = this.cfg.read().unwrap();
                                (cfg.update_enabled, cfg.update_interval_hours)
                            };
                            let due = {
                                let last = *this.last_update_check.lock().unwrap();
                                now_secs() - last >= interval * 3600.0
                            };
                            if enabled && due {
                                // 更新检查走网络（多代理/多源重试最长可拖到几十秒），
                                // 不能占着调度线程：否则进度刷新、列表推送和清理都会停摆。
                                if !this.update_check_running.swap(true, Ordering::SeqCst) {
                                    let checker = Arc::clone(&this);
                                    let spawned = std::thread::Builder::new()
                                        .name("lansync-update-check".into())
                                        .spawn(move || {
                                            let _ = checker.check_update(false);
                                            checker.update_check_running.store(false, Ordering::SeqCst);
                                        });
                                    if spawned.is_err() {
                                        this.update_check_running.store(false, Ordering::SeqCst);
                                    }
                                }
                            }
                        }
                        // 启动 5 秒后做一次清理，之后每 6 小时一次。
                        if tick >= 5 && (tick - 5) % (6 * 3600) == 0 {
                            {
                                let cfg = this.cfg.read().unwrap();
                                let _ = this.store.purge_tombstones(cfg.tombstone_days);
                                let _ = this.store.purge_dir_tombstones(cfg.tombstone_days);
                                let _ = this.store.purge_revived(1);
                                let _ = this.trash.purge(cfg.trash_days);
                                let _ = this.store.trim_history(5000);
                                // 顺带清理更新目录里已完成/遗留的旧脚本与下载临时包（缓存有上限）。
                                crate::appupdate::cleanup_stale_updates(&cfg.data_dir);
                            }
                        }
                        tick = tick.wrapping_add(1);
                        std::thread::sleep(Duration::from_millis(1000));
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
        // 先关闭所有已建立的连接：阻塞在 read/write（最长 240 秒读超时）上的
        // 握手与会话线程会立刻返回，退出不再被进行中的同步拖住。
        self.connections.shutdown_all();
        self.log("INFO", "正在停止：取消后台任务");
        if let Some(dialer) = self.dialer.lock().unwrap().take() {
            dialer.stop();
        }
        let handles: Vec<JoinHandle<()>> = self.threads.lock().unwrap().drain(..).collect();
        for handle in handles {
            let _ = handle.join();
        }
        let scan_handles: Vec<JoinHandle<()>> = self.scan_threads.lock().unwrap().drain(..).collect();
        for handle in scan_handles {
            let _ = handle.join();
        }
        {
            let _guard = self.discovery_restart_lock.lock().unwrap();
            if let Some(discovery) = self.discovery.lock().unwrap().take() {
                discovery.stop();
            }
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
            // last_error 保留到本轮扫描结束：比较新旧错误文本，只在变化时记日志。
        }
        self.publish_folders(false);
        let matcher = self.matcher_for(folder);
        // 后台例行扫描每天/每几秒都会跑，不弹右下角任务卡片：
        // 否则 5670 文件的目录每扫一次就冒一张「扫描/枚举文件」卡片，反复打扰用户。
        // 用户主动触发的耗时操作仍走 TaskManager 实时进度。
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
                let message = err.to_string();
                let should_log = {
                    let mut state = self.state.lock().unwrap();
                    let scan = state.scan_state.entry(folder.id.clone()).or_default();
                    scan.scanning = false;
                    let changed = scan.last_error != message;
                    scan.last_error = message.clone();
                    changed
                };
                self.publish_folders(true);
                if should_log && !self.stop.load(Ordering::SeqCst) {
                    self.log("WARNING", &format!("[{}] 扫描失败: {message}", folder.name));
                }
                return Err(err);
            }
        };
        let skip_note = if !result.excluded.is_empty()
            || !result.unreadable.is_empty()
            || result.skipped_symlinks > 0
        {
            format!(
                "[{}] 本轮未同步：忽略/超限 {}、读不到 {}、符号链接 {}（这些路径不会被当成删除）",
                folder.name,
                result.excluded.len(),
                result.unreadable.len(),
                result.skipped_symlinks
            )
        } else {
            String::new()
        };
        let error_note = match result.errors.first() {
            Some((path, error)) => format!(
                "[{}] {} 个文件读取失败，首个: {path} — {error}",
                folder.name,
                result.errors.len()
            ),
            None => String::new(),
        };
        let (changed, skip_changed, error_changed) = {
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
            if changed {
                scan.changed_at = now_secs();
            }
            scan.last_error = if result.errors.is_empty() {
                String::new()
            } else {
                format!("{} 个文件读取失败", result.errors.len())
            };
            let skip_changed = scan.last_skip_note != skip_note;
            scan.last_skip_note = skip_note.clone();
            let error_changed = scan.last_file_errors != error_note;
            scan.last_file_errors = error_note.clone();
            drop(state);
            if changed {
                self.scan_changed.store(true, Ordering::Relaxed);
                self.store
                    .upsert_files(&folder.id, &manifest_as_records(&result.manifest))?;
                // 只清握手摘要；扫描摘要刚在上面更新，不能再清，否则下一轮
                // 会误判“有变化”并反复唤醒拨号器。
                self.invalidate_digest_caches(&folder.id);
            }
            (changed, skip_changed, error_changed)
        };
        self.process_missing(folder, &result);
        self.process_missing_dirs(folder, &result);
        if skip_changed && !skip_note.is_empty() {
            self.log("INFO", &skip_note);
        }
        if error_changed && !error_note.is_empty() {
            self.log("WARNING", &error_note);
        }
        // 只有本地清单真的变化才叫醒拨号器。以前每轮扫描都 notify，
        // 会把拨号器 5 秒的节奏打断成扫描间隔（3 秒），两台都在线时
        // 变成不停空转同步、活动日志刷屏。
        if changed {
            self.wake.notify();
        }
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
                        self.invalidate_digest_caches(&folder.id);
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

    /// 目录台账（协议 v2）：
    /// - 本轮存在的目录写进台账，并清掉同名墓碑（目录又活了）；
    /// - 连续两轮缺失的目录才落墓碑并移出台账，避免扫描抖动误删对端目录。
    fn process_missing_dirs(&self, folder: &FolderConfig, result: &ScanResult) {
        let current: BTreeSet<String> = result.dirs.keys().cloned().collect();
        if let Err(err) = self.store.upsert_dirs(&folder.id, &current) {
            self.log("WARNING", &format!("[{}] 目录台账写入失败: {err}", folder.name));
        } else {
            self.invalidate_digest_caches(&folder.id);
        }
        if let Ok(tombs) = self.store.list_dir_tombstones(&folder.id) {
            for rel in &current {
                if tombs.contains_key(rel) {
                    let _ = self.store.remove_dir_tombstone(&folder.id, rel);
                    self.invalidate_digest_caches(&folder.id);
                }
            }
        }

        let previous = self
            .state
            .lock()
            .unwrap()
            .missing_dirs_seen
            .get(&folder.id)
            .cloned()
            .unwrap_or_default();
        let missing: HashSet<String> = result.missing_dirs.iter().cloned().collect();
        for rel in &missing {
            if !previous.contains(rel) {
                continue;
            }
            let _ = self.store.add_dir_tombstone(&folder.id, rel, None);
            let _ = self.store.delete_dir(&folder.id, rel);
            self.invalidate_digest_caches(&folder.id);
            let _ = self.store.add_history(
                &folder.id,
                rel,
                "delete",
                "local-tombstone",
                0,
                "本地删除目录",
            );
            self.wake.notify();
            self.log(
                "INFO",
                &format!("[{}] 目录已删除：{rel}", folder.name),
            );
        }
        self.state
            .lock()
            .unwrap()
            .missing_dirs_seen
            .insert(folder.id.clone(), missing);
    }

    fn scan_all(&self) -> bool {
        let folders = self.cfg.read().unwrap().folders.clone();
        for folder in folders {
            if !folder.enabled
                || self.stop.load(Ordering::SeqCst)
                || self.quit.load(Ordering::SeqCst)
            {
                continue;
            }
            // 同步会话正在处理该文件夹时跳过后台扫描：避免扫描快照与
            // 会话写入/删除交错，等 end_folder_session 唤醒后再扫。
            if self.folder_session_active(&folder.id) {
                continue;
            }
            // 错误是否记录由 ensure_manifest 按“错误文本变化”判断，
            // 避免同一个扫描错误每轮重复刷 WARNING。
            let _ = self.ensure_manifest(&folder);
        }
        self.publish_folders(false);
        self.scan_changed.swap(false, Ordering::Relaxed)
    }

    fn track_scan_thread(&self, handle: std::io::Result<JoinHandle<()>>) {
        if let Ok(handle) = handle {
            let mut threads = self.scan_threads.lock().unwrap();
            // 只保留未结束的线程句柄，避免长期运行时列表无限增长。
            threads.retain(|h| !h.is_finished());
            threads.push(handle);
        }
    }

    fn spawn_scan(&self, folder: FolderConfig) {
        if self.stop.load(Ordering::SeqCst) {
            return;
        }
        let folder_id = folder.id.clone();
        // SAFETY: Orchestrator 只由 Arc::new 创建，调用期间强计数必然 > 0。
        let this = unsafe { self.arc_self() };
        let handle = std::thread::Builder::new()
            .name(format!("lansync-scan-{folder_id}"))
            .spawn(move || {
                if this.folder_session_active(&folder_id) {
                    this.wake.notify();
                    return;
                }
                let _ = this.ensure_manifest(&folder);
            });
        self.track_scan_thread(handle);
    }

    /// 从 &self 取得 Arc<Self>：Orchestrator 只通过 Arc::new 创建，
    /// 生命周期由持有者及各工作线程的 Arc 保证。
    /// # Safety
    /// 调用方必须保证 self 指向一个由 Arc 分配且强计数大于 0 的对象。
    unsafe fn arc_self(&self) -> Arc<Orchestrator> {
        let ptr = self as *const Orchestrator;
        Arc::increment_strong_count(ptr);
        Arc::from_raw(ptr)
    }

    // ------------------------------------------------------------------ 视图
    fn folder_views(&self) -> Vec<Value> {
        let folders = self.cfg.read().unwrap().folders.clone();
        let activity = self.items.folder_activity();
        let (peers, sessions): (Vec<PeerRuntime>, HashSet<String>) = {
            let st = self.state.lock().unwrap();
            (
                st.peers.values().cloned().collect(),
                st.sessions.clone(),
            )
        };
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
                .filter(|rt| {
                    rt.folders.contains(&folder.id)
                        && (rt.online() || sessions.contains(&rt.device_id))
                        && folder.allows(&rt.device_id)
                })
                .collect();
            // 已授权设备全量（含离线），界面据此显示“已授权给谁”，避免已授权但离线时
            // 误显示“暂无授权设备”。
            let authorized_peers: Vec<Value> = folder
                .peers
                .iter()
                .map(|id| {
                    let rt = peers.iter().find(|rt| &rt.device_id == id);
                    json!({
                        "device_id": id,
                        "name": rt.map(|r| r.name.clone()).unwrap_or_default(),
                        "online": rt
                            .map(|r| r.online() || sessions.contains(&r.device_id))
                            .unwrap_or(false),
                    })
                })
                .collect();
            let last_sync = self.store.get_last_sync(&folder.id).unwrap_or(0.0);
            let conflicts = self.store.count_conflicts(&folder.id).unwrap_or(0);
            let status = if !folder.enabled {
                // 暂停状态优先于错误/扫描态：已暂停的文件夹不应一直显示红色报错。
                "paused"
            } else if !scan.last_error.is_empty() {
                "error"
            } else if act.0 > 0 {
                "syncing"
            } else if scan.scanning && scan.last_scan == 0.0 {
                // 常规后台扫描每几秒一次，若每次都报 scanning，界面状态会
                // 反复在「扫描中 / 待同步」之间闪。只有首次建立索引时才
                // 展示扫描态，之后扫描静默进行，状态保持稳定。
                "scanning"
            } else if folder.peers.is_empty() {
                // 还没授权任何设备：显示“空闲”而不是“离线”（离线意味着有设备但连不上）。
                "idle"
            } else if matched.is_empty() {
                "offline"
            } else if scan.changed_at > last_sync + 0.0005 {
                // 本机扫描发现过改动，但最近一次成功同步还在改动之前（或从未同步过）：
                // 不能显示“已同步”，否则对端还没收到文件时用户会误以为已经同步完。
                "pending"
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
                "pending_peers": folder.pending,
                "status": status,
                "last_sync": last_sync,
                "last_scan": scan.last_scan,
                "files": scan.files,
                "bytes": scan.bytes,
                "pending": act.0,
                "error": scan.last_error,
                "conflicts": conflicts,
                "authorized_peers": authorized_peers,
                "matched_peers": matched
                    .iter()
                    .map(|rt| json!({"device_id": rt.device_id, "name": rt.name}))
                    .collect::<Vec<_>>(),
            }));
        }
        out
    }

    fn peers_view(&self) -> Vec<Value> {
        let default_port = self.cfg.read().unwrap().sync_port;
        let (peers, errors, sessions): (Vec<PeerRuntime>, HashMap<String, String>, HashSet<String>) = {
            let state = self.state.lock().unwrap();
            (
                state.peers.values().cloned().collect(),
                state.peer_errors.clone(),
                state.sessions.clone(),
            )
        };
        // 同一地址只显示一台：设备重装/改名会留下旧 device_id，启动时全部捞出来
        // 会显示成好几行。优先保留已配对、最近活跃的那一台，其余旧影子不再刷屏。
        let mut best: HashMap<(String, i64), PeerRuntime> = HashMap::new();
        for rt in peers {
            let key = (rt.address.clone(), if rt.port > 0 { rt.port } else { default_port });
            let replace = match best.get(&key) {
                None => true,
                Some(cur) => {
                    // 同一地址优先保留在线、最近活跃的设备：重装/换 ID 后新设备即使
                    // 还没握手，也会顶掉长期离线的旧影子，避免旧设备把新设备整行隐藏。
                    let rank = |p: &PeerRuntime| {
                        (
                            p.online() || sessions.contains(&p.device_id),
                            p.last_seen,
                            p.handshake_at > 0.0,
                        )
                    };
                    rank(&rt) > rank(cur)
                }
            };
            if replace {
                best.insert(key, rt);
            }
        }
        let peers: Vec<PeerRuntime> = best.into_values().collect();
        let mut alt_keys: HashSet<(String, i64)> = HashSet::new();
        for rt in &peers {
            if !rt.alt_address.is_empty() {
                alt_keys.insert((
                    rt.alt_address.clone(),
                    if rt.alt_port > 0 { rt.alt_port } else { default_port },
                ));
            }
        }
        let mut out: Vec<Value> = peers
            .iter()
            .map(|rt| rt.public(rt.online() || sessions.contains(&rt.device_id)))
            .collect();
        for peer in &mut out {
            let port = peer.get("port").and_then(|v| v.as_i64()).unwrap_or(0);
            let key = format!(
                "{}:{}",
                peer.get("address").and_then(|v| v.as_str()).unwrap_or(""),
                if port > 0 { port } else { default_port }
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
            .chain(alt_keys.into_iter())
            .collect();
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
                "name": "手动设备",
                "address": entry,
                "port": port,
                "source": "manual",
                "remote": true,
                "alt_address": "",
                "alt_port": 0,
                "alt_source": "manual",
                "alt_remote": false,
                "folders": [],
                "online": false,
                "paired": false,
                "discovered": false,
                "last_seen": 0.0,
                "manual": true,
                "last_error": errors.get(&entry).cloned().unwrap_or_default(),
            }));
        }
        out
    }

    /// 待确认的配对请求视图：绝不返回解密出的 secret。
    fn pair_requests_view(&self) -> Vec<Value> {
        let now = now_secs();
        let state = self.state.lock().unwrap();
        state
            .pair_requests
            .iter()
            .filter(|r| now - r.created_at <= pairing::PAIR_REQUEST_TTL)
            .map(|r| {
                json!({
                    "request_id": r.request_id,
                    "device_id": r.device_id,
                    "device_name": r.device_name,
                    "address": r.address,
                    "created_at": r.created_at,
                })
            })
            .collect()
    }

    fn sent_pair_requests_view(&self) -> Vec<Value> {
        let now = now_secs();
        let state = self.state.lock().unwrap();
        state
            .sent_pair_requests
            .iter()
            .filter(|r| now - r.created_at <= pairing::PAIR_REQUEST_TTL)
            .map(|r| {
                json!({
                    "request_id": r.request_id,
                    "device_id": r.device_id,
                    "device_name": r.device_name,
                    "address": r.address,
                    "port": r.port,
                    "created_at": r.created_at,
                    "sas": r.sas,
                })
            })
            .collect()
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
            .unwrap_or(true);
        let conflicts = self
            .store
            .list_conflicts(None, 20)
            .map(|rows| serde_json::to_value(rows).unwrap_or(Value::Array(Vec::new())))
            .unwrap_or(Value::Array(Vec::new()));
        let conflict_total = self.store.count_all_conflicts().unwrap_or(0);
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
            "share_offers": self.share_offers(),
            "peers": self.peers_view(),
            "pair_requests": self.pair_requests_view(),
            "sent_pair_requests": self.sent_pair_requests_view(),
            "stats": self.items.stats(),
            "items": self.items.snapshot(),
            "tasks": self.tasks.snapshot(),
            "logs": logs,
            "conflicts": conflicts,
            "conflict_total": conflict_total,
            "update": self.update_info.lock().unwrap().clone().unwrap_or(json!({})),
            "update_job": self.update_job.lock().unwrap().clone().unwrap_or(json!({})),
            "auto_update_supported": self.auto_update_supported(),
            "sessions": sessions,
            "log_file": logging::log_file()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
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
            let backup = cfg.folders.clone();
            let folder = cfg.add_folder(path, name, folder_id)?;
            if let Err(err) = cfg.save() {
                // 保存失败时回滚内存里的配置，避免出现“返回错误但界面已多出文件夹”。
                cfg.folders = backup;
                return Err(err);
            }
            folder
        };
        {
            let mut state = self.state.lock().unwrap();
            state
                .scan_state
                .insert(folder.id.clone(), ScanState::default());
            state.missing_seen.remove(&folder.id);
            state.missing_dirs_seen.remove(&folder.id);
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

    /// 拖入路径过滤：只接受现有目录，非目录/不存在的路径计入 skipped。
    pub fn classify_dropped_paths(paths: &[String]) -> (Vec<String>, usize) {
        let mut dirs = Vec::new();
        let mut skipped = 0usize;
        for path in paths {
            if std::path::Path::new(path).is_dir() {
                dirs.push(path.clone());
            } else {
                skipped += 1;
            }
        }
        (dirs, skipped)
    }

    /// 主窗口拖入文件夹：目录逐个添加为共享文件夹。
    /// 返回 (成功数, 错误列表, 跳过数)。
    pub fn add_dropped_paths(self: &Arc<Self>, paths: &[String]) -> (usize, Vec<String>, usize) {
        let (dirs, skipped) = Self::classify_dropped_paths(paths);
        let mut added = 0usize;
        let mut errors = Vec::new();
        for path in dirs {
            match self.add_folder(&path, None, None) {
                Ok(_) => added += 1,
                Err(err) => errors.push(format!("{path}: {err}")),
            }
        }
        (added, errors, skipped)
    }

    pub fn remove_folder(&self, folder_id: &str) -> bool {
        let removed_folder = {
            let mut cfg = self.cfg.write().unwrap();
            let backup = cfg.folders.clone();
            let Some(folder) = cfg.folder(folder_id).cloned() else {
                return false;
            };
            cfg.remove_folder(folder_id);
            if let Err(err) = cfg.save() {
                // 配置没写成功时不能删同步台账：否则磁盘上文件夹还在、台账已清空，
                // 下次启动会把它当新目录重新扫描并向对端传播一批删除。
                cfg.folders = backup;
                drop(cfg);
                self.log(
                    "ERROR",
                    &format!("移除文件夹失败：无法保存配置（{err}）"),
                );
                return false;
            }
            folder
        };
        let _ = self.store.forget_folder(folder_id);
        {
            let mut state = self.state.lock().unwrap();
            state.scan_state.remove(folder_id);
            state.missing_seen.remove(folder_id);
            state.missing_dirs_seen.remove(folder_id);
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
            let backup = cfg.clone();
            let mut cleared: Vec<String> = Vec::new();
            let mut notices: Vec<(String, String)> = Vec::new();
            let snapshot = {
                let Some(folder) = cfg.folders.iter_mut().find(|f| f.id == folder_id) else {
                    return Err(anyhow!("文件夹不存在"));
                };
                if let Some(name) = patch.get("name") {
                    let Some(name) = name.as_str() else {
                        return Err(anyhow!("name 必须是字符串"));
                    };
                    let trimmed: String = name.trim().chars().take(60).collect();
                    if !trimmed.is_empty() {
                        folder.name = trimmed;
                    }
                }
                if let Some(enabled) = patch.get("enabled") {
                    let Some(enabled) = enabled.as_bool() else {
                        return Err(anyhow!("enabled 必须是布尔值"));
                    };
                    folder.enabled = enabled;
                }
                if let Some(peers) = patch.get("peers") {
                    let Some(items) = peers.as_array() else {
                        return Err(anyhow!("peers 必须是数组"));
                    };
                    let mut desired: Vec<String> = Vec::new();
                    for item in items {
                        let id = item.as_str().unwrap_or("").trim();
                        if !id.is_empty() && !desired.iter().any(|seen| seen == id) {
                            desired.push(id.to_string());
                        }
                    }
                    // 已授权的设备：保留或撤销。
                    let old_peers = std::mem::take(&mut folder.peers);
                    for id in old_peers {
                        if desired.iter().any(|keep| keep == &id) {
                            folder.peers.push(id);
                        } else {
                            notices.push((id, "revoke".to_string()));
                        }
                    }
                    // 待接受的设备：保留或撤回邀请。
                    let old_pending = std::mem::take(&mut folder.pending);
                    for id in old_pending {
                        if desired.iter().any(|keep| keep == &id) {
                            if !folder.peers.iter().any(|peer| peer == &id) {
                                folder.pending.push(id);
                            }
                        } else {
                            notices.push((id, "revoke".to_string()));
                        }
                    }
                    // 新勾选的设备：进入待接受，等对方确认后才授权。
                    for id in desired {
                        if folder.peers.iter().any(|peer| peer == &id)
                            || folder.pending.iter().any(|peer| peer == &id)
                        {
                            continue;
                        }
                        folder.pending.push(id.clone());
                        cleared.push(id);
                    }
                }
                folder.clone()
            };
            for peer in cleared {
                cfg.share_notices
                    .retain(|notice| !(notice.folder_id == folder_id && notice.peer_id == peer));
            }
            for (peer, kind) in notices {
                add_share_notice(&mut cfg, folder_id, &peer, &kind);
            }
            if let Err(err) = cfg.save() {
                *cfg = backup;
                return Err(err);
            }
            snapshot
        };
        self.publish_folders(true);
        self.publish_shares();
        self.wake.notify();
        self.announce();
        Ok(folder.to_value())
    }

    pub fn share_offers(&self) -> Vec<Value> {
        // 邀请列表顺带带上邀请方在线状态（从 peers 运行时读取），界面可显示
        // 「在线/离线」，方便用户判断对方是否还在等我处理。
        let online_ids: std::collections::HashSet<String> = {
            let state = self.state.lock().unwrap();
            state
                .peers
                .values()
                .filter(|rt| peer_is_online(&state, rt))
                .map(|rt| rt.device_id.clone())
                .collect()
        };
        let cfg = self.cfg.read().unwrap();
        cfg.share_offers
            .iter()
            .map(|offer| {
                let existing = cfg.folder(&offer.folder_id).map(|folder| {
                    json!({"path": folder.path, "name": folder.name})
                });
                json!({
                    "folder_id": offer.folder_id,
                    "name": offer.name,
                    "peer_id": offer.peer_id,
                    "peer_name": offer.peer_name,
                    "peer_online": online_ids.contains(&offer.peer_id),
                    "created_at": offer.created_at,
                    "existing": existing,
                })
            })
            .collect()
    }

    /// 接受共享邀请。本机已有同标识文件夹时直接复用；没有时按指定路径创建。
    pub fn accept_share(
        &self,
        folder_id: &str,
        peer_id: &str,
        path: Option<&str>,
        name: Option<&str>,
    ) -> Result<Value> {
        let offer = {
            let cfg = self.cfg.read().unwrap();
            cfg.share_offers
                .iter()
                .find(|offer| offer.folder_id == folder_id && offer.peer_id == peer_id)
                .cloned()
                .ok_or_else(|| anyhow!("共享邀请不存在或已处理"))?
        };
        if normalize_folder_id(folder_id) != folder_id {
            return Err(anyhow!("共享标识不合法: {folder_id}"));
        }
        let display_name = name
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.chars().take(60).collect::<String>())
            .unwrap_or_else(|| {
                if offer.name.is_empty() {
                    folder_id.to_string()
                } else {
                    offer.name.clone()
                }
            });
        let folder = {
            let mut cfg = self.cfg.write().unwrap();
            let backup = cfg.clone();
            if cfg.folder(folder_id).is_none() {
                let path = match path
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    Some(value) => value.to_string(),
                    None => {
                        // 未指定保存位置时用数据目录同级的 shared\<文件夹名>（不能放数据目录内，
                        // 配置校验禁止共享目录与数据目录互相包含），自动建好目录开箱即用。
                        let safe: String = display_name
                            .chars()
                            .map(|c| {
                                if "<>:\"/\\|?*".contains(c) || c.is_control() {
                                    '_'
                                } else {
                                    c
                                }
                            })
                            .collect();
                        let leaf = if safe.trim().is_empty() {
                            folder_id.to_string()
                        } else {
                            safe.trim().to_string()
                        };
                        let base = cfg
                            .data_dir
                            .parent()
                            .map(|p| p.to_path_buf())
                            .unwrap_or_else(|| cfg.data_dir.clone());
                        let dir = base.join("shared").join(leaf);
                        if let Err(err) = std::fs::create_dir_all(&dir) {
                            return Err(anyhow!(
                                "无法创建保存目录 {}：{err}",
                                dir.display()
                            ));
                        }
                        dir.to_string_lossy().into_owned()
                    }
                };
                cfg.add_folder(&path, Some(&display_name), Some(folder_id))?;
            }
            let folder = cfg
                .folder_mut(folder_id)
                .ok_or_else(|| anyhow!("文件夹创建失败"))?;
            if !folder.peers.iter().any(|peer| peer == peer_id) {
                folder.peers.push(peer_id.to_string());
            }
            folder.pending.retain(|peer| peer != peer_id);
            let snapshot = folder.clone();
            cfg.share_offers
                .retain(|offer| !(offer.folder_id == folder_id && offer.peer_id == peer_id));
            add_share_notice(&mut cfg, folder_id, peer_id, "accept");
            if let Err(err) = cfg.save() {
                *cfg = backup;
                return Err(err);
            }
            snapshot
        };
        self.log(
            "INFO",
            &format!("已接受 {} 的共享邀请：[{}]", peer_id, folder.name),
        );
        self.publish_folders(true);
        self.publish_shares();
        self.wake.notify();
        self.announce();
        self.spawn_scan(folder.clone());
        Ok(folder.to_value())
    }

    pub fn reject_share(&self, folder_id: &str, peer_id: &str) -> Result<()> {
        let mut cfg = self.cfg.write().unwrap();
        let backup = cfg.clone();
        let before = cfg.share_offers.len();
        cfg.share_offers
            .retain(|offer| !(offer.folder_id == folder_id && offer.peer_id == peer_id));
        if cfg.share_offers.len() == before {
            return Err(anyhow!("共享邀请不存在或已处理"));
        }
        add_share_notice(&mut cfg, folder_id, peer_id, "reject");
        if let Err(err) = cfg.save() {
            *cfg = backup;
            return Err(err);
        }
        drop(cfg);
        self.publish_shares();
        Ok(())
    }

    fn publish_shares(&self) {
        self.bus.publish(json!({
            "type": "shares",
            "offers": self.share_offers(),
        }));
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
        let discovery_after;
        {
            let mut cfg = self.cfg.write().unwrap();
            // 先在副本上应用全部补丁并校验，任何字段非法都不改动内存里的当前配置。
            let mut next = cfg.clone();
            if let Some(name) = patch.get("device_name").and_then(|v| v.as_str()) {
                let name = name.trim();
                if !name.is_empty() {
                    // 与启动加载走同一套清洗：非法文件名字符/控制字符在保存时
                    // 就替换掉，而不是重启后才悄悄变样。
                    next.device_name =
                        crate::identity::sanitize_device_name(name).chars().take(32).collect();
                }
            }
            if let Some(value) = patch.get("scan_interval").and_then(|v| v.as_f64()) {
                next.scan_interval = value.clamp(1.0, 60.0);
            }
            if let Some(value) = patch.get("max_concurrency").and_then(|v| v.as_i64()) {
                next.max_concurrency = value.clamp(1, 8);
            }
            if let Some(value) = patch.get("chunk_size").and_then(|v| v.as_i64()) {
                next.chunk_size = value.clamp(16 * 1024, 4 * 1024 * 1024);
            }
            if let Some(secret) = patch.get("cluster_secret").and_then(|v| v.as_str()) {
                let secret = secret.trim();
                if secret.chars().count() < 6 {
                    return Err(anyhow!("集群口令至少 6 个字符"));
                }
                next.cluster_secret = secret.to_string();
            }
            if let Some(patterns) = patch.get("ignore_patterns") {
                let Some(items) = patterns.as_array() else {
                    return Err(anyhow!("忽略规则必须是数组"));
                };
                next.ignore_patterns = items
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect();
                clear_matcher = true;
            }
            if let Some(value) = patch.get("max_file_size_mb").and_then(|v| v.as_i64()) {
                next.max_file_size_mb = value.clamp(0, 1_048_576);
                clear_matcher = true;
            }
            if let Some(value) = patch.get("tombstone_days").and_then(|v| v.as_i64()) {
                next.tombstone_days = value.clamp(1, 3650);
            }
            if let Some(value) = patch.get("trash_days").and_then(|v| v.as_i64()) {
                next.trash_days = value.clamp(1, 3650);
            }
            if let Some(value) = patch.get("max_conflicts").and_then(|v| v.as_i64()) {
                next.max_conflicts = value.clamp(1, 1000);
            }
            if let Some(value) = patch.get("update_enabled").and_then(|v| v.as_bool()) {
                next.update_enabled = value;
            }
            if let Some(value) = patch.get("theme") {
                match value.as_str() {
                    Some(text) => next.theme = crate::config::normalize_theme(text).to_string(),
                    None => return Err(anyhow!("theme 必须是字符串")),
                }
            }
            if let Some(repo) = patch.get("update_repo").and_then(|v| v.as_str()) {
                let repo = repo.trim();
                let re = Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$").unwrap();
                if !re.is_match(repo) {
                    return Err(anyhow!("更新仓库格式应为 owner/repo"));
                }
                next.update_repo = repo.to_string();
            }
            if let Some(value) = patch
                .get("update_interval_hours")
                .and_then(|v| v.as_f64())
            {
                next.update_interval_hours = value.clamp(1.0, 168.0);
            }
            if let Some(value) = patch.get("discovery_enabled").and_then(|v| v.as_bool()) {
                next.discovery_enabled = value;
            }
            if let Some(peers) = patch.get("manual_peers") {
                let Some(items) = peers.as_array() else {
                    return Err(anyhow!("手动对端必须是数组"));
                };
                next.manual_peers = items
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect();
            }
            if let Some(aliases) = patch.get("peer_aliases") {
                let Some(map) = aliases.as_object() else {
                    return Err(anyhow!("设备备注必须是对象"));
                };
                next.peer_aliases.clear();
                for (key, value) in map {
                    let key = key.trim();
                    let value = value.as_str().unwrap_or("").trim();
                    if !key.is_empty() && !value.is_empty() {
                        next.peer_aliases
                            .insert(key.to_string(), value.to_string());
                    }
                }
            }
            // 轻量模式开关（关窗销毁 WebView2 释放常驻内存）。存 extra 以兼容
            // 旧配置格式；缺省视为开启，只有显式 false 才关闭。
            if let Some(value) = patch.get("lightweight_mode").and_then(|v| v.as_bool()) {
                next.extra.insert(
                    "lightweight_mode".to_string(),
                    serde_json::Value::Bool(value),
                );
            }
            next.save()?;
            discovery_after = next.discovery_enabled;
            *cfg = next;
        }
        // 主题不在这里直接改 UI：原生窗口在下一次 refresh 时读取 config.theme
        // 并在 UI 线程应用，避免 Web API 的后台线程删除 GDI 画刷。
        self.enable_discovery
            .store(discovery_after, Ordering::SeqCst);
        if clear_matcher {
            self.state.lock().unwrap().matcher_cache.clear();
        }
        self.wake.notify();
        if discovery_before != discovery_after {
            self.restart_discovery_service("设置变更切换发现服务");
            self.log(
                "INFO",
                &format!("发现服务已{}", if discovery_after { "启用" } else { "停用" }),
            );
        }
        self.announce();
        self.publish_folders(true);
        Ok(self.cfg.read().unwrap().public_dict())
    }

    /// 从旧版（1.x）或另一份安装导出的 `config.json` 导入设置。
    /// 保留本机数据目录、界面绑定/令牌与同步端口；其余用户配置按文件覆盖。
    pub fn import_config_file(self: &Arc<Self>, path: &Path) -> Result<Value> {
        let task_id = self.tasks.begin("导入旧配置", "正在读取文件");
        let result = (|| -> Result<Value> {
        if std::fs::metadata(path)
            .map(|meta| meta.len() > 4 * 1024 * 1024)
            .unwrap_or(false)
        {
            return Err(anyhow!("配置文件过大（超过 4MB），已拒绝导入"));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|err| anyhow!("读取配置文件失败：{err}"))?;
        self.tasks.set(&task_id, "正在解析配置", 30.0, "配置文件已读取");
        let value: Value = serde_json::from_str(&text)
            .map_err(|err| anyhow!("配置不是合法 JSON：{err}"))?;
        self.tasks.set(&task_id, "正在校验配置", 55.0, "JSON 解析完成");
        let obj = value
            .as_object()
            .ok_or_else(|| anyhow!("配置必须是 JSON 对象"))?;
        if ![
            "cluster_secret",
            "device_id",
            "folders",
            "ignore_patterns",
            "sync_port",
        ]
        .iter()
        .any(|key| obj.contains_key(*key))
        {
            return Err(anyhow!("不是 LanSync 配置文件（缺少必要字段）"));
        }
        let data_dir = self.data_dir();
        // 旧版（重构前）配置没有设备身份密钥：协议已升级为 signed-v2，
        // 旧设备授权与邀请在新版里不可用，导入时只保留文件夹/设备名等
        // 用户配置，丢弃旧的对端授权与共享邀请，避免界面出现永久“等待设备”。
        let legacy_format = !obj.contains_key("device_key") && !obj.contains_key("peer_keys");
        let mut imported = Config::from_value(&value, &data_dir)
            .map_err(|err| anyhow!("解析配置失败：{err}"))?;
        if imported.cluster_secret.trim().chars().count() < 6 {
            return Err(anyhow!("配置里的配对码无效（至少 6 个字符）"));
        }
        if legacy_format {
            for folder in &mut imported.folders {
                folder.peers.clear();
                folder.pending.clear();
            }
            imported.share_offers.clear();
            imported.share_notices.clear();
            imported.peer_aliases.clear();
        }
        imported.ensure_identity();
        fn path_within(child: &str, parent: &str) -> bool {
            if child == parent {
                return true;
            }
            let parent = parent.trim_end_matches(['\\', '/']);
            child.starts_with(parent)
                && matches!(child.as_bytes().get(parent.len()), Some(b'\\' | b'/'))
        }
        let data_resolved_lower = crate::util::resolve_path(&data_dir)
            .to_string_lossy()
            .to_ascii_lowercase();
        let mut seen_ids = HashSet::new();
        let mut seen_paths: Vec<(String, String)> = Vec::new();
        for folder in &mut imported.folders {
            if folder.id.is_empty() || folder.path.trim().is_empty() {
                return Err(anyhow!("配置里有文件夹缺少 id 或路径"));
            }
            crate::util::validate_windows_relpath(&folder.id)
                .map_err(|err| anyhow!("配置里的文件夹标识不合法：{err}"))?;
            if folder.id.contains('/') || folder.id.contains('\\') {
                return Err(anyhow!("配置里的文件夹标识不合法：{}", folder.id));
            }
            // 与「接受共享邀请」保持同一判定：未规范化的标识（大写/空格/中文等）
            // 导入后永远收不到对端邀请，直接拒绝并提示用户修正。
            if normalize_folder_id(&folder.id) != folder.id {
                return Err(anyhow!(
                    "配置里的文件夹标识不规范（应为小写字母、数字、点、下划线或连字符）：{}",
                    folder.id
                ));
            }
            // Windows 文件系统与回收区目录大小写不敏感，仅大小写不同的 id 会互相覆盖。
            if !seen_ids.insert(folder.id.to_lowercase()) {
                return Err(anyhow!("配置里有重复的文件夹 id：{}", folder.id));
            }
            let path = Path::new(&folder.path);
            if !path.is_absolute() {
                return Err(anyhow!("配置里的文件夹路径必须是绝对路径：{}", folder.path));
            }
            let resolved = crate::util::resolve_path(path);
            let resolved_lower = resolved.to_string_lossy().to_ascii_lowercase();
            if path_within(&resolved_lower, &data_resolved_lower)
                || path_within(&data_resolved_lower, &resolved_lower)
            {
                return Err(anyhow!(
                    "配置里的文件夹不能包含数据目录或位于数据目录内：{}",
                    folder.path
                ));
            }
            for (prev_lower, prev_display) in &seen_paths {
                if path_within(&resolved_lower, prev_lower)
                    || path_within(prev_lower, &resolved_lower)
                {
                    return Err(anyhow!(
                        "配置里的文件夹路径重叠：{} 与 {}",
                        prev_display,
                        folder.path
                    ));
                }
            }
            seen_paths.push((resolved_lower, folder.path.clone()));
            // 与「添加共享文件夹」一致：路径存在时写入规范化后的绝对路径。
            if resolved.exists() {
                folder.path = resolved.to_string_lossy().into_owned();
            }
        }
        imported.migrate_defaults();
        imported.version = crate::config::CONFIG_VERSION;
        let discovery_before = self.enable_discovery.load(Ordering::SeqCst);
        let old_paths: HashMap<String, String> = {
            let cfg = self.cfg.read().unwrap();
            cfg.folders
                .iter()
                .map(|folder| {
                    (
                        folder.id.clone(),
                        crate::util::resolve_path(Path::new(&folder.path))
                            .to_string_lossy()
                            .to_ascii_lowercase(),
                    )
                })
                .collect()
        };
        let new_folders = {
            let mut cfg = self.cfg.write().unwrap();
            imported.data_dir = data_dir;
            imported.ui_token = cfg.ui_token.clone();
            imported.ui_bind = cfg.ui_bind.clone();
            imported.ui_port = cfg.ui_port;
            imported.sync_port = cfg.sync_port;
            // 主题是本机界面偏好，不随导入的旧配置（可能没有该字段）重置。
            imported.theme = cfg.theme.clone();
            // 自动更新仓库是本机安全配置，不能被导入的配置改走（否则可被
            // 指向第三方仓库并下发恶意更新）。
            imported.update_repo = cfg.update_repo.clone();
            // 本机设备身份（device_id + 私钥）与已绑定对端公钥不随配置导入而更换：
            // device_id 和私钥必须成对保留，否则会拿本机私钥冒用别人的 device_id，
            // 已授权对端按公钥绑定校验时会全部拒绝本机连接。
            if !cfg.device_id.is_empty() {
                imported.device_id = cfg.device_id.clone();
            }
            if !cfg.device_key.is_empty() {
                imported.device_key = cfg.device_key.clone();
            }
            imported.peer_keys = cfg.peer_keys.clone();
            *cfg = imported;
            cfg.ensure_identity();
            cfg.save()?;
            cfg.folders.clone()
        };
        // 导入后配置里已不存在的旧文件夹：连同它们的台账一起清掉，避免以后
        // 重新添加同一 id 时继承旧文件记录和墓碑。
        for old_id in old_paths.keys() {
            if !new_folders.iter().any(|folder| &folder.id == old_id) {
                let _ = self.store.forget_folder(old_id);
            }
        }
        // 同 id 但路径变了（或全新 id）时清掉旧台账，避免新目录扫描把旧台账
        // 当成“全部被删”而向对端传播成批墓碑。
        for folder in &new_folders {
            let new_path = crate::util::resolve_path(Path::new(&folder.path))
                .to_string_lossy()
                .to_ascii_lowercase();
            if old_paths.get(&folder.id).map(|p| p != &new_path).unwrap_or(true) {
                let _ = self.store.forget_folder(&folder.id);
            }
        }
        {
            let mut state = self.state.lock().unwrap();
            state.matcher_cache.clear();
            state.scan_state.clear();
            state.missing_seen.clear();
            state.missing_dirs_seen.clear();
            for peer in state.peers.values_mut() {
                peer.last_seen = 0.0;
            }
        }
        let discovery_after = self.cfg.read().unwrap().discovery_enabled;
        self.enable_discovery.store(discovery_after, Ordering::SeqCst);
        if discovery_before != discovery_after {
            self.restart_discovery_service("导入配置切换发现服务");
            self.log(
                "INFO",
                &format!("发现服务已{}", if discovery_after { "启用" } else { "停用" }),
            );
        }
        let (folders, name) = {
            let cfg = self.cfg.read().unwrap();
            (cfg.folders.len(), cfg.device_name.clone())
        };
        self.log(
            "INFO",
            &format!("已导入配置：{name}，{folders} 个共享文件夹"),
        );
        self.tasks.set(&task_id, "正在应用配置", 80.0, "正在写入并重启同步服务");
        self.announce();
        self.publish_folders(true);
        self.wake.notify();
        Ok(json!({ "folders": folders, "device_name": name }))
        })();
        match &result {
            Ok(_) => self.tasks.finish(&task_id, ""),
            Err(err) => self.tasks.finish(&task_id, &err.to_string()),
        }
        result
    }

    pub fn add_manual_peer(&self, entry: &str) -> Result<Vec<String>> {
        let default_port = self.cfg.read().unwrap().sync_port;
        let Some((address, port)) = parse_peer_address(entry, default_port) else {
            return Err(anyhow!("格式应为 IP:端口"));
        };
        let text = format_peer_address(&address, port);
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
        let default_port = self.cfg.read().unwrap().sync_port;
        let parsed = parse_peer_address(entry, default_port);
        let matches_addr = |addr: &str, port: i64| -> bool {
            parsed
                .as_ref()
                .map(|(a, p)| !addr.is_empty() && addr == *a && (port <= 0 || port == *p))
                .unwrap_or(false)
        };
        let mut primary_ids: Vec<String> = Vec::new();
        {
            let mut state = self.state.lock().unwrap();
            let ids: Vec<String> = state.peers.keys().cloned().collect();
            for id in ids {
                if let Some(rt) = state.peers.get_mut(&id) {
                    if rt.address_source == AddrSource::Manual && matches_addr(&rt.address, rt.port) {
                        primary_ids.push(id.clone());
                    } else if matches_addr(&rt.alt_address, rt.alt_port) {
                        // 落在备用地址上的手动地址：清掉 alt_address/alt_port，
                        // 否则界面删了它拨号器仍继续拨这个地址。
                        rt.alt_address.clear();
                        rt.alt_port = 0;
                    }
                }
            }
        }
        {
            let mut cfg = self.cfg.write().unwrap();
            cfg.manual_peers.retain(|item| {
                let item_matches = match (parse_peer_address(item, default_port), parsed.as_ref()) {
                    (Some((ia, ip)), Some((pa, pp))) => ia == *pa && ip == *pp,
                    _ => false,
                };
                item != entry && !item_matches
            });
            cfg.save()?;
        }
        // 主地址为手动来源的对端：移除其运行时/绑定/授权，避免删了地址仍在自动重连。
        for id in primary_ids {
            let _ = self.remove_peer_inner(&id, true);
        }
        self.publish_peers(true);
        let peers = self.cfg.read().unwrap().manual_peers.clone();
        Ok(peers)
    }

    /// 移除一台已发现/已绑定设备：清运行时、持久化记录、公钥绑定与文件夹授权。
    /// 用于重装软件后旧公钥冲突（无法再握手）或用户想彻底忘掉某台设备。
    pub fn remove_peer(&self, device_id: &str) -> Result<()> {
        self.remove_peer_inner(device_id, false)
    }

    fn remove_peer_inner(&self, device_id: &str, only_manual_source: bool) -> Result<()> {
        if device_id.trim().is_empty() {
            return Err(anyhow!("缺少设备标识"));
        }
        let default_port = self.cfg.read().unwrap().sync_port;
        let mut manual_entry: Option<String> = None;
        {
            let mut state = self.state.lock().unwrap();
            let rt = state.peers.get(device_id).cloned();
            if let Some(rt) = rt {
                if only_manual_source && rt.address_source != AddrSource::Manual {
                    return Ok(());
                }
                let key = format!(
                    "{}:{}",
                    rt.address,
                    if rt.port > 0 { rt.port } else { default_port }
                );
                state.peer_errors.remove(&key);
                state.peers.remove(device_id);
                if rt.address_source == AddrSource::Manual && !rt.address.is_empty() {
                    let port = if rt.port > 0 { rt.port } else { default_port };
                    manual_entry = Some(format_peer_address(&rt.address, port));
                }
            }
            state.pair_requests.retain(|r| r.device_id != device_id);
            state.sent_pair_requests.retain(|r| r.device_id != device_id);
        }
        let _ = self.store.remove_peer(device_id);
        {
            let mut cfg = self.cfg.write().unwrap();
            let mut changed = false;
            if cfg.peer_keys.remove(device_id).is_some() {
                changed = true;
            }
            if let Some(entry) = &manual_entry {
                let before = cfg.manual_peers.len();
                cfg.manual_peers.retain(|item| item != entry);
                if cfg.manual_peers.len() != before {
                    changed = true;
                }
            }
            for folder in &mut cfg.folders {
                let before = folder.peers.len() + folder.pending.len();
                folder.peers.retain(|p| p != device_id);
                folder.pending.retain(|p| p != device_id);
                if folder.peers.len() + folder.pending.len() != before {
                    changed = true;
                }
            }
            if changed {
                cfg.save()?;
            }
        }
        self.publish_peers(true);
        self.publish_folders(true);
        Ok(())
    }

    /// 向指定对端同步端口发一帧配对消息并读取回执。
    fn send_pair_frame(&self, address: &str, port: i64, frame: &Value) -> Result<Value> {
        let stream = crate::server::connect_with_timeout(address, port, Duration::from_secs(4))?;
        let _guard = self.register_connection(&stream);
        let read_stream = stream.try_clone()?;
        let mut reader = FrameReader::new(read_stream)?;
        reader.set_read_timeout(Some(Duration::from_secs(8)))?;
        reader.set_max_frame(HANDSHAKE_MAX_FRAME);
        let mut writer = FrameWriter::new(stream)?;
        writer.write_json(frame, false)?;
        Ok(reader.read_json()?)
    }

    /// 配对成功后写入群组口令（发起方传自己原口令，口令不变；接收方加入发起方群组），
    /// 把对端地址与公钥记进身份表/内存运行时并立刻重启发现服务。
    /// 这里绝不写 manual_peers：那份列表专放用户手动添加的远程地址，
    /// 把局域网配对地址塞进去会让局域网设备重启后被误标成「远程」。
    /// 串行化重启/关闭发现服务：同一时刻只有一个线程能停旧实例并写入新实例，
    /// 防止交错覆盖导致某个已启动的 DiscoveryService 失去引用（虽有 Drop 兜底，但会造成重启抖动）。
    fn restart_discovery_service(&self, reason: &str) {
        let _guard = self.discovery_restart_lock.lock().unwrap();
        if let Some(discovery) = self.discovery.lock().unwrap().take() {
            discovery.stop();
        }
        let want = self.enable_discovery.load(Ordering::SeqCst);
        if want && !self.is_stopped() {
            let host: Arc<dyn SyncHost> = unsafe { self.arc_self() };
            let discovery = DiscoveryService::new();
            match discovery.start(host) {
                Ok(()) => {
                    discovery.announce_now();
                    *self.discovery.lock().unwrap() = Some(discovery);
                }
                Err(err) => self.log("WARNING", &format!("{reason}：重启发现服务失败：{err}")),
            }
        }
    }

    fn check_pinned_readonly(&self, device_id: &str, device_pub: &str) -> Result<(), String> {
        let pubkey = device_pub.trim().to_lowercase();
        if pubkey.is_empty() {
            return Err("对端没有提供设备身份公钥".to_string());
        }
        let cfg = self.cfg.read().unwrap();
        if let Some(pinned) = cfg.peer_keys.get(device_id) {
            if !pinned.eq_ignore_ascii_case(&pubkey) {
                return Err("身份公钥与已绑定记录不一致".to_string());
            }
        }
        Ok(())
    }

    fn apply_pair_secret(
        &self,
        secret: &str,
        peer_id: &str,
        address: &str,
        port: i64,
        peer_name: &str,
        device_pub: &str,
    ) -> Result<()> {
        let pubkey = device_pub.trim().to_lowercase();
        let bind_key = !peer_id.is_empty() && !pubkey.is_empty();
        {
            // 口令与公钥绑定在同一次持锁内一起修改、只做一次落盘：失败整体回滚，
            // 绝不出现“新口令已落盘生效、对端公钥却未绑定”的部分提交状态。
            let mut cfg = self.cfg.write().unwrap();
            let old_secret = cfg.cluster_secret.clone();
            let old_key = if bind_key {
                cfg.peer_keys.insert(peer_id.to_string(), pubkey.clone())
            } else {
                None
            };
            cfg.cluster_secret = secret.to_string();
            if let Err(err) = cfg.save() {
                cfg.cluster_secret = old_secret;
                if bind_key {
                    match old_key {
                        Some(prev) => {
                            cfg.peer_keys.insert(peer_id.to_string(), prev);
                        }
                        None => {
                            cfg.peer_keys.remove(peer_id);
                        }
                    }
                }
                return Err(err);
            }
        }
        let now = now_secs();
        let default_port = self.cfg.read().unwrap().sync_port;
        let actual_port = if port > 0 { port } else { default_port };
        if !address.is_empty() && !peer_id.is_empty() {
            let _ = self.store.upsert_peer(peer_id, peer_name, address, actual_port, None);
            // 配对成功后立刻把对端写入内存运行时并标记已握手：否则 dial_candidates
            // 会因 handshake_at<=0 跳过它，纯局域网一键配对后双方永远不连接。
            let mut state = self.state.lock().unwrap();
            let rt = state.peers.entry(peer_id.to_string()).or_insert_with(|| PeerRuntime {
                device_id: peer_id.to_string(),
                name: peer_name.to_string(),
                device_pub: String::new(),
                address: String::new(),
                port: actual_port,
                address_source: AddrSource::Discovery,
                alt_address: String::new(),
                alt_port: 0,
                alt_source: AddrSource::Discovery,
                folders: Vec::new(),
                last_seen: 0.0,
                connected_at: 0.0,
                handshake_at: 0.0,
                protocol: crate::protocol::PROTOCOL_VERSION,
            });
            if rt.name.is_empty() {
                rt.name = peer_name.to_string();
            }
            if rt.address.is_empty() {
                rt.address = address.to_string();
            }
            if rt.port <= 0 {
                rt.port = actual_port;
            }
            if !pubkey.is_empty() {
                rt.device_pub = pubkey.clone();
            }
            rt.handshake_at = now;
            rt.last_seen = now;
        }
        if self.enable_discovery.load(Ordering::SeqCst) {
            self.restart_discovery_service("配对成功后更新发现口令");
        }
        self.wake.notify();
        self.publish_peers(true);
        self.publish_folders(true);
        self.log("INFO", &format!("配对成功：{peer_name}"));
        self.bus.publish(json!({"type": "paired", "device_name": peer_name}));
        Ok(())
    }

    /// 安全告警节流：同一 key 5 分钟内最多记一条 WARNING，防伪造包刷日志。
    fn should_log_security(&self, key: &str) -> bool {
        let now = now_secs();
        let mut state = self.state.lock().unwrap();
        state.security_notice_at.retain(|_, at| now - *at < 3600.0);
        if state.security_notice_at.len() >= 256 {
            state.security_notice_at.clear();
        }
        let due = state
            .security_notice_at
            .get(key)
            .map(|at| now - *at >= 300.0)
            .unwrap_or(true);
        if due {
            state.security_notice_at.insert(key.to_string(), now);
        }
        due
    }

    /// A 点「配对」：直连核验公钥后，把本机所在群组的口令加密发给对方并显示 6 位配对码。
    pub fn request_pair(self: &Arc<Self>, device_id: &str) -> Result<Value> {
        self.request_pair_at(device_id, None)
    }

    /// 始终通过 TCP `PAIR_HELLO` 向目标地址直连核验公钥，绝不只信 UDP 发现缓存；
    /// 已钉扎或已记录的公钥与直连结果不符时拒绝配对，并提示用「移除」清理旧记录。
    pub fn request_pair_at(
        self: &Arc<Self>,
        device_id: &str,
        address_hint: Option<&str>,
    ) -> Result<Value> {
        let (cached_addr, cached_port, cached_pub, cached_name, pinned_pub, default_port) = {
            let cfg = self.cfg.read().unwrap();
            let pinned = cfg.peer_keys.get(device_id).cloned().unwrap_or_default();
            let state = self.state.lock().unwrap();
            let rt = state.peers.get(device_id);
            (
                rt.map(|r| r.address.clone()).unwrap_or_default(),
                rt.map(|r| r.port).unwrap_or(0),
                rt.map(|r| r.device_pub.clone()).unwrap_or_default(),
                rt.map(|r| r.name.clone()).unwrap_or_default(),
                pinned,
                cfg.sync_port,
            )
        };
        let (addr, prt) = if let Some(hint) = address_hint.map(str::trim).filter(|h| !h.is_empty()) {
            parse_peer_address(hint, default_port)
                .ok_or_else(|| anyhow!("对端地址格式应为 IP 或 IP:端口"))?
        } else if !cached_addr.is_empty() {
            (
                cached_addr.clone(),
                if cached_port > 0 { cached_port } else { default_port },
            )
        } else {
            return Err(anyhow!("尚未发现该设备，请稍候再试或手动添加对端 IP"));
        };
        let reply = self
            .send_pair_frame(
                &addr,
                prt,
                &json!({"type": pairing::PAIR_HELLO, "pv": pairing::PAIR_PROTOCOL}),
            )
            .map_err(|err| anyhow!("无法连接对端 {addr}:{prt} 核验身份：{err}"))?;
        if get_str(&reply, "type") != pairing::PAIR_HELLO_ACK {
            return Err(anyhow!("对端未返回身份信息，请确认对方 LanSync 正在运行并已升级"));
        }
        if reply.get("pv").and_then(|v| v.as_i64()) != Some(pairing::PAIR_PROTOCOL) {
            return Err(anyhow!("对端版本过旧，一键配对需双方升级到同一版本"));
        }
        let remote_id = get_str(&reply, "device_id");
        let remote_pub = get_str(&reply, "pub").trim().to_lowercase();
        let remote_name = get_str(&reply, "device_name");
        if remote_id.is_empty()
            || remote_pub.is_empty()
            || crate::device_key::ecdh_public_from_ecdsa_public_hex(&remote_pub).is_err()
        {
            return Err(anyhow!("对端身份信息或公钥无效"));
        }
        if !device_id.is_empty() && remote_id != device_id {
            return Err(anyhow!(
                "该地址上的设备与所选设备身份不一致（地址可能已被其他设备占用），请刷新后重试"
            ));
        }
        if !pinned_pub.is_empty() && !pinned_pub.eq_ignore_ascii_case(&remote_pub) {
            return Err(anyhow!(
                "对方公钥与已绑定身份不一致，已拒绝配对；如对方确实重置过数据，请先点「移除」再重新配对"
            ));
        }
        if pinned_pub.is_empty()
            && !cached_pub.is_empty()
            && !cached_pub.eq_ignore_ascii_case(&remote_pub)
        {
            return Err(anyhow!(
                "对方公钥与之前记录不一致，为防止冒充已暂停配对；如对方刚重置过数据，请先点「移除」再重试"
            ));
        }
        let remote_port = reply
            .get("sync_port")
            .and_then(|v| v.as_i64())
            .filter(|p| (1..=65535).contains(p))
            .unwrap_or(prt);
        self.request_pair_with_identity(
            remote_id,
            addr,
            remote_port,
            remote_pub,
            if !remote_name.is_empty() {
                remote_name
            } else if !cached_name.is_empty() {
                cached_name
            } else {
                "对端设备".to_string()
            },
        )
    }

    /// 把 A 当前所在的群组口令发给新设备 B（口令本身不变，避免顶掉 A 的已有设备）。
    fn request_pair_with_identity(
        self: &Arc<Self>,
        peer_id: String,
        address: String,
        port: i64,
        device_pub: String,
        name: String,
    ) -> Result<Value> {
        let secret = {
            let mut cfg = self.cfg.write().unwrap();
            if cfg.cluster_secret.is_empty() {
                cfg.ensure_identity();
                cfg.save()?;
            }
            cfg.cluster_secret.clone()
        };
        let frame = pairing::build_request(&self.session_config(), &peer_id, &device_pub, &secret)
            .map_err(|err| anyhow!(err))?;
        let request_id = get_str(&frame, "request_id").to_string();
        let request_hash = pairing::request_hash(&frame);
        let sas = pairing::sas_from_hash(&request_hash);
        {
            let mut state = self.state.lock().unwrap();
            let now = now_secs();
            state
                .sent_pair_requests
                .retain(|r| now - r.created_at <= pairing::PAIR_REQUEST_TTL);
            // 15 秒内的连点合并成同一请求（防连弹卡片）；超过 15 秒用户再次点「配对」
            // 视为主动重发（例如旧请求已被对方作废/忽略但通知丢失），换新码重新发。
            if !peer_id.is_empty() {
                let recent_existing = state
                    .sent_pair_requests
                    .iter()
                    .find(|r| r.device_id == peer_id && now - r.created_at < 15.0)
                    .map(|r| (r.request_id.clone(), r.device_name.clone(), r.sas.clone()));
                if let Some((rid, dname, esas)) = recent_existing {
                    return Ok(json!({
                        "ok": true,
                        "request_id": rid,
                        "device_name": dname,
                        "sas": esas,
                        "already_sent": true,
                    }));
                }
                state
                    .sent_pair_requests
                    .retain(|r| r.device_id != peer_id || now - r.created_at < 15.0);
            }
            if state.sent_pair_requests.len() >= 32 {
                return Err(anyhow!("等待对方确认的配对请求过多，请稍候再试"));
            }
            state.sent_pair_requests.push(SentPair {
                request_id: request_id.clone(),
                device_id: peer_id,
                device_name: name.clone(),
                created_at: now,
                address: address.clone(),
                port,
                device_pub: device_pub.to_lowercase(),
                request_hash,
                sas: sas.clone(),
            });
        }
        let this = Arc::clone(self);
        let tid_for_thread = request_id.clone();
        let name_for_thread = name.clone();
        std::thread::Builder::new()
            .name("lansync-pair-request".into())
            .spawn(move || match this.send_pair_frame(&address, port, &frame) {
                Ok(reply) => {
                    let kind = get_str(&reply, "type");
                    if kind == pairing::PAIR_ACCEPT {
                        this.on_pair_accept(&reply, &address);
                    } else if kind == pairing::PAIR_REJECT {
                        this.state.lock().unwrap().sent_pair_requests.retain(|r| {
                            r.request_id != tid_for_thread
                        });
                        // 同步响应是对端服务器对本机刚发出请求的直接答复（含版本不符等明确原因）。
                        let reason = get_str(&reply, "message");
                        let message = if reason.is_empty() {
                            "对方未同意配对".to_string()
                        } else {
                            reason.to_string()
                        };
                        this.log("WARNING", &format!("{name_for_thread} 配对未完成：{message}"));
                        this.bus.publish(json!({
                            "type": "pair_rejected",
                            "device_name": name_for_thread,
                            "message": message,
                        }));
                    }
                }
                Err(err) => {
                    this.state.lock().unwrap().sent_pair_requests.retain(|r| {
                        r.request_id != tid_for_thread
                    });
                    this.log("WARNING", &format!("发送配对请求失败（{name_for_thread}）：{err}"));
                    this.bus.publish(json!({
                        "type": "pair_rejected",
                        "device_name": name_for_thread,
                        "message": format!("发送配对请求失败：{err}"),
                    }));
                }
            })?;
        self.bus.publish(json!({
            "type": "pair_request_sent",
            "request_id": request_id,
            "device_name": name,
            "sas": sas,
        }));
        Ok(json!({"ok": true, "request_id": request_id, "device_name": name, "sas": sas}))
    }

    /// B 输入 A 屏幕上的 6 位配对码并点「确定」：服务端核对码与原始请求绑定一致后，
    /// 先回签确认帧给 A 并等 `pair_ack`，再把 B 的群组口令切到 A 的群组口令并写入对端身份。
    pub fn accept_pair(self: &Arc<Self>, request_id: &str, code: &str) -> Result<Value> {
        let req = {
            let mut state = self.state.lock().unwrap();
            let now = now_secs();
            state
                .pair_requests
                .retain(|r| now - r.created_at <= pairing::PAIR_REQUEST_TTL);
            let pos = state
                .pair_requests
                .iter()
                .position(|r| r.request_id == request_id)
                .ok_or_else(|| anyhow!("配对请求不存在或已过期"))?;
            // 在途确认（正等待对方回 pair_ack）期间禁止并发错码计数作废，防止请求已被作废但稍后 pair_ack 仍改口令。
            if state.pair_inflight.contains(request_id) {
                return Err(anyhow!("该配对请求正在确认中，请勿重复操作或输入其他验证码"));
            }
            if !crate::protocol::constant_time_eq(code.trim(), &state.pair_requests[pos].sas) {
                state.pair_requests[pos].attempts += 1;
                let attempts = state.pair_requests[pos].attempts;
                if attempts >= pairing::PAIR_CODE_MAX_ATTEMPTS {
                    let removed = state.pair_requests.remove(pos);
                    drop(state);
                    self.log(
                        "WARNING",
                        &format!(
                            "配对验证码连续错误已达 {} 次，作废来自 {} 的配对请求",
                            pairing::PAIR_CODE_MAX_ATTEMPTS, removed.address
                        ),
                    );
                    // 同时给 A 发签名拒绝帧，让 A 立刻清掉等待中的作废码，不必空等 5 分钟。
                    if let Ok(rej_frame) = pairing::build_reject(
                        &self.session_config(),
                        &removed.request_id,
                        &removed.request_hash,
                        &removed.device_id,
                        "配对码错误次数过多，本次请求已作废，请重新发起",
                    ) {
                        let this = Arc::clone(self);
                        let rej_addr = removed.address.clone();
                        let rej_port = removed.sync_port;
                        let _ = std::thread::Builder::new()
                            .name("lansync-pair-lockout".into())
                            .spawn(move || {
                                if (1..=65535).contains(&rej_port)
                                    && rej_addr.parse::<std::net::IpAddr>().is_ok()
                                {
                                    let _ = this.send_pair_frame(&rej_addr, rej_port, &rej_frame);
                                }
                            });
                    }
                    self.publish_peers(true);
                    return Err(anyhow!(
                        "配对码错误次数过多，本次请求已作废，请对方重新发起配对"
                    ));
                }
                let left = pairing::PAIR_CODE_MAX_ATTEMPTS - attempts;
                return Err(anyhow!(
                    "配对码不正确，请核对对方屏幕上的 6 位数字（还可尝试 {left} 次）"
                ));
            }
            if !state.pair_inflight.insert(request_id.to_string()) {
                return Err(anyhow!("该配对请求正在确认中，请勿重复点击"));
            }
            state.pair_requests[pos].clone()
        };
        let _inflight_guard = PairInflightGuard {
            state: &self.state,
            id: request_id.to_string(),
        };
        if req.address.parse::<std::net::IpAddr>().is_err()
            || !(1..=65535).contains(&req.sync_port)
        {
            return Err(anyhow!("配对请求的回传地址或端口无效，未修改本机配置"));
        }
        let frame = pairing::build_accept(
            &self.session_config(),
            &req.request_id,
            &req.request_hash,
            &req.device_id,
        )
        .map_err(|err| anyhow!(err))?;
        let reply = self
            .send_pair_frame(&req.address, req.sync_port, &frame)
            .map_err(|err| {
                anyhow!(
                    "无法回传配对确认给 {}（{}）：{err}；未修改本机配置，请稍后重试",
                    req.device_name,
                    req.address
                )
            })?;
        if get_str(&reply, "type") != "pair_ack" {
            let msg = get_str(&reply, "message");
            return Err(anyhow!(
                "对方未接受配对确认{}；本机配置未改动",
                if msg.is_empty() {
                    String::new()
                } else {
                    format!("：{msg}")
                }
            ));
        }
        self.apply_pair_secret(
            &req.secret,
            &req.device_id,
            &req.address,
            req.sync_port,
            &req.device_name,
            &req.device_pub,
        )?;
        {
            let mut state = self.state.lock().unwrap();
            state.pair_requests.retain(|r| r.request_id != req.request_id);
        }
        self.publish_peers(true);
        Ok(json!({"ok": true, "device_name": req.device_name}))
    }

    /// B 点「忽略」：丢弃待确认请求并发送签名拒绝帧通知 A（A 验签后才清除等待）。
    pub fn reject_pair(self: &Arc<Self>, request_id: &str) -> Result<Value> {
        let req = {
            let mut state = self.state.lock().unwrap();
            let pos = state
                .pair_requests
                .iter()
                .position(|r| r.request_id == request_id)
                .ok_or_else(|| anyhow!("配对请求不存在或已过期"))?;
            // 在途确认期间不能忽略删除请求：否则界面已显示忽略，但在途确认收到 pair_ack 后仍会改本机口令。
            if state.pair_inflight.contains(request_id) {
                return Err(anyhow!("该配对请求正在确认中，请稍候再试"));
            }
            state.pair_requests.remove(pos)
        };
        let frame = pairing::build_reject(
            &self.session_config(),
            request_id,
            &req.request_hash,
            &req.device_id,
            "对方未同意配对",
        )
        .map_err(|err| anyhow!(err))?;
        let address = req.address;
        let port = req.sync_port;
        let this = Arc::clone(self);
        std::thread::Builder::new()
            .name("lansync-pair-reject".into())
            .spawn(move || {
                if (1..=65535).contains(&port) && address.parse::<std::net::IpAddr>().is_ok() {
                    let _ = this.send_pair_frame(&address, port, &frame);
                }
            })?;
        self.publish_peers(true);
        Ok(json!({"ok": true}))
    }

    pub fn sync_now(&self, folder_id: Option<&str>) {
        if self.stop.load(Ordering::SeqCst) {
            return;
        }
        if let Some(folder_id) = folder_id {
            if let Some(folder) = self.cfg.read().unwrap().folder(folder_id).cloned() {
                // SAFETY: Orchestrator 只由 Arc::new 创建，调用期间强计数必然 > 0。
                let this = unsafe { self.arc_self() };
                let handle = std::thread::Builder::new()
                    .name("lansync-sync-now".into())
                    .spawn(move || {
                        if this.folder_session_active(&folder.id) {
                            this.wake.notify();
                            return;
                        }
                        let _ = this.ensure_manifest(&folder);
                    });
                self.track_scan_thread(handle);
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

    /// 回收区条目（带文件夹名，供界面展示）。
    pub fn list_trash(&self) -> Value {
        let folders: HashMap<String, (String, String)> = self
            .cfg
            .read()
            .unwrap()
            .folders
            .iter()
            .map(|folder| {
                (
                    folder.id.clone(),
                    (folder.name.clone(), folder.path.clone()),
                )
            })
            .collect();
        let rows: Vec<Value> = self
            .trash
            .list()
            .into_iter()
            .map(|entry| {
                let (name, path) = folders
                    .get(&entry.folder_id)
                    .cloned()
                    .unwrap_or_else(|| (String::new(), String::new()));
                json!({
                    "folder_id": entry.folder_id,
                    "folder_name": name,
                    "folder_path": path,
                    "stamp": entry.stamp,
                    "relpath": entry.relpath,
                    "size": entry.size,
                    "deleted_at": entry.deleted_at,
                })
            })
            .collect();
        Value::Array(rows)
    }

    /// 把回收区文件恢复到原路径，并把它标记为“用户恢复”：
    /// 清掉旧墓碑、开启保护窗口，下一次同步推回对端。
    pub fn restore_trash(&self, folder_id: &str, stamp: &str, relpath: &str) -> Result<Value> {
        let folder = self
            .cfg
            .read()
            .unwrap()
            .folder(folder_id)
            .cloned()
            .ok_or_else(|| anyhow!("文件夹不存在或已从共享列表移除"))?;
        let dest = self
            .trash
            .restore(folder_id, stamp, relpath, Path::new(&folder.path))
            .map_err(|err| anyhow!(err))?;
        let size = std::fs::metadata(&dest).map(|m| m.len() as i64).unwrap_or(0);
        self.store.remove_tombstone(&folder.id, relpath)?;
        self.store.mark_revived(&folder.id, relpath)?;
        self.store
            .add_history(&folder.id, relpath, "restore", "ok", size, "回收区")?;
        self.log("INFO", &format!("从回收区恢复：{}", dest.display()));
        self.sync_now(Some(&folder.id));
        Ok(json!({ "path": dest.to_string_lossy() }))
    }

    /// 永久删除回收区里的单个文件（不进系统回收站），并记一条历史。
    pub fn delete_trash(&self, folder_id: &str, stamp: &str, relpath: &str) -> Result<Value> {
        let before: HashSet<String> = self
            .trash
            .list()
            .into_iter()
            .filter(|entry| entry.folder_id == folder_id && entry.relpath == relpath)
            .map(|entry| entry.relpath)
            .collect();
        self.trash
            .delete_entry(folder_id, stamp, relpath)
            .map_err(|err| anyhow!(err))?;
        if !before.is_empty() {
            let _ = self
                .store
                .add_history(folder_id, relpath, "delete", "ok", 0, "回收区永久删除");
        }
        self.log("INFO", &format!("回收区永久删除：{relpath}"));
        Ok(json!({ "relpath": relpath }))
    }

    /// 清空整个回收区，返回永久删除的文件数。
    pub fn clear_trash(&self) -> Value {
        let task_id = self.tasks.begin("清空回收区", "正在统计条目");
        let tasks = Arc::clone(&self.tasks);
        let tid = task_id.clone();
        let on_progress = move |done: usize, total: usize| {
            let pct = if total > 0 {
                done as f64 * 100.0 / total as f64
            } else {
                0.0
            };
            tasks.set(
                &tid,
                "正在永久删除文件",
                pct,
                &format!("已删除 {done}/{total} 个文件"),
            );
        };
        let removed = self.trash.clear_with(Some(&on_progress));
        self.tasks.finish(&task_id, "");
        self.log("INFO", &format!("回收区已清空，永久删除 {removed} 个文件"));
        json!({ "removed": removed })
    }

    /// 检查共享文件夹内某个相对路径当前是否真实存在（用于界面按钮启用判断）。
    pub fn folder_entry_exists(&self, folder_id: &str, relpath: &str) -> bool {
        let Some(folder) = self.cfg.read().unwrap().folder(folder_id).cloned() else {
            return false;
        };
        match safe_join(Path::new(&folder.path), relpath) {
            Ok(path) => path.exists(),
            Err(_) => false,
        }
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
        // 目标已被删除/移走时不能直接调 explorer：spawn explorer 本身几乎总是
        // 成功，界面会误报“已打开”，实际弹出一个无关的“此电脑/文档”窗口。
        if !target.exists() {
            return false;
        }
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
        self.check_update_with(force, None)
    }

    /// 带过程通知的检查更新：设置面板用它把「正在连哪个通道」实时显示出来。
    pub fn check_update_with(
        &self,
        force: bool,
        notify: Option<updater::CheckNotifier>,
    ) -> Value {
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
        let info = updater::check_for_update_with(&repo, crate::VERSION, force, notify);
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
        if let Err(err) = std::thread::Builder::new()
            .name("lansync-update-apply".into())
            .spawn(move || {
                // worker 内若发生 panic（release 为 unwind），必须落一个失败终态，
                // 否则 update_job 永远停在 running=true、apply_running 永远占位。
                let worker = Arc::clone(&this);
                let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    worker.apply_update_worker(version);
                }))
                .is_err();
                if failed {
                    this.apply_running.store(false, Ordering::SeqCst);
                    this.job_set(
                        "更新失败",
                        100.0,
                        "✗ 更新过程异常终止",
                        false,
                        "更新过程出现内部错误，请重试或查看日志",
                    );
                }
            })
        {
            self.apply_running.store(false, Ordering::SeqCst);
            self.job_set(
                "更新失败",
                100.0,
                "✗ 启动更新线程失败",
                false,
                &err.to_string(),
            );
            return Err(anyhow!("启动更新线程失败：{err}"));
        }
        Ok(job)
    }

    fn apply_update_worker(self: &Arc<Self>, version: String) {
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
            let prefer_gitee = self
                .update_info
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|info| info.get("channel").and_then(|c| c.as_str()))
                .map(|channel| channel.starts_with("gitee"))
                .unwrap_or(false);
            self.job_set(
                "正在查询安装包",
                3.0,
                if prefer_gitee {
                    "正在通过 Gitee 国内镜像解析安装包"
                } else {
                    "正在查询更新版本（GitHub 优先，Gitee 备用）"
                },
                true,
                "",
            );
            let exe_name = updater::current_exe_name();
            let notify_host = self;
            let resolve_notify = |msg: &str| {
                let phase = msg
                    .trim_start_matches("▸ ")
                    .trim_start_matches("✓ ")
                    .trim_start_matches("✗ ");
                notify_host.job_note(phase, msg);
            };
            let assets = updater::resolve_assets_with_preference(
                &repo,
                &version,
                &exe_name,
                prefer_gitee,
                Some(&resolve_notify),
            )?;
            self.job_set(
                "正在下载更新包",
                5.0,
                "✓ 已找到官方安装包，正在测试下载通道",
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
                    // 没有总长时不能停在固定 10%：按已下载量渐进，
                    // 至少让进度条随字节增长动起来。
                    5.0 + (done as f64 / (1024.0 * 1024.0) * 5.0).min(70.0)
                };
                this.job_progress(percent, done, total);
            };
            let mut notify = |msg: &str| {
                let phase = msg
                    .trim_start_matches("▸ ")
                    .trim_start_matches("✓ ")
                    .trim_start_matches("✗ ");
                this.job_note(phase, msg);
            };
            updater::download(
                &assets.exe.url,
                &exe_dest,
                &assets.exe.digest,
                1024 * 1024,
                true,
                assets.exe.size,
                Some(&mut progress),
                Some(&mut notify),
            )?;
            // WebView2 版发布包含 WebView2Loader.dll，一并下载并在替换 exe 时一起更新。
            let loader_dest = if let Some(loader) = &assets.loader {
                let dest = update_dir.join(format!("WebView2Loader-{version}.dll"));
                updater::download(
                    &loader.url,
                    &dest,
                    &loader.digest,
                    1024,
                    true,
                    loader.size,
                    None,
                    Some(&mut notify),
                )?;
                Some(dest)
            } else {
                None
            };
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
            // 重启参数里的 --data-dir 改成绝对路径：更新脚本用 Start-Process
            // 重启时的当前目录不一定与本次启动相同，相对路径会解析到别的目录。
            let mut restart_argv: Vec<String> = std::env::args().skip(1).collect();
            let mut index = 0;
            while index + 1 < restart_argv.len() {
                if restart_argv[index] == "--data-dir" {
                    restart_argv[index + 1] = data_dir.to_string_lossy().into_owned();
                }
                index += 1;
            }
            let restart_argv: Vec<String> = restart_argv
                .into_iter()
                .map(|arg| {
                    if arg.contains(' ') {
                        // Start-Process -ArgumentList 用空格拼接；含空格的路径必须自带引号。
                        format!("\"{arg}\"")
                    } else {
                        arg
                    }
                })
                .collect();
            let mut restart_argv = restart_argv;
            if !restart_argv.iter().any(|arg| arg == "--wait-lock") {
                restart_argv.push("--wait-lock".to_string());
            }
            let device_id = self.cfg.read().unwrap().device_id.clone();
            self.job_set("正在安装更新", 94.0, "正在替换程序并重启", true, "");
            appupdate::schedule(&ApplyParams {
                target: target.clone(),
                new_exe: exe_dest,
                new_loader: loader_dest,
                data_dir: data_dir.clone(),
                mode: mode.clone(),
                restart_argv,
                ui_port,
                sibling,
                pid: std::process::id(),
                version: version.clone(),
                device_id,
                wait_seconds: 90,
            })?;
            let me = Arc::clone(self);
            let watch_dir = data_dir.clone();
            let _ = std::thread::Builder::new()
                .name("lansync-update-watch".into())
                .spawn(move || {
                    // 正常情况下本进程马上退出，这个线程随进程一起结束。
                    // 只有旧进程因某种原因没能退出、脚本超时取消时，本进程还在跑：
                    // 轮询脚本落盘的终态，把界面从「96% 进行中」恢复成可重试的失败态。
                    for _ in 0..240 {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                        if me.stop.load(Ordering::SeqCst) {
                            return;
                        }
                        let Some(status) = appupdate::read_status(&watch_dir) else {
                            continue;
                        };
                        if status.get("done").and_then(|v| v.as_bool()) != Some(true) {
                            // 替换脚本在等旧进程退出期间会写 96/97/98 中间状态；
                            // 读出来更新阶段说明，别让界面一直停在「正在重启并替换程序」。
                            let phase = status
                                .get("phase")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let detail = status
                                .get("detail")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if !phase.is_empty() {
                                me.job_note(phase, detail);
                            }
                            continue;
                        }
                        if status.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                            return;
                        }
                        let detail = status
                            .get("detail")
                            .and_then(|v| v.as_str())
                            .unwrap_or("更新脚本已退出，但旧程序没有退出")
                            .to_string();
                        me.apply_running.store(false, Ordering::SeqCst);
                        me.job_set("更新失败", 100.0, &format!("✗ {detail}"), false, &detail);
                        return;
                    }
                });
            self.job_set(
                "正在重启并替换程序",
                96.0,
                "更新脚本已启动，程序即将重启",
                // 脚本后续的替换/重启结果由重启后的实例读取 apply-status.json
                // 并通过启动提示告知用户；这里不能提前把 ok 置真。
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

    /// 只更新阶段说明与明细，不改百分比和已下载量。
    ///
    /// 测速、换源这类阶段没有字节进度；复用 `job_set` 会把已经走到的进度条
    /// 又拉回 5%。这里只追加提示，让界面能实时看到「正在测哪个通道」。
    fn job_note(&self, phase: &str, detail: &str) {
        let mut guard = self.update_job.lock().unwrap();
        let job = guard.get_or_insert_with(|| json!({"details": []}));
        if let Some(object) = job.as_object_mut() {
            if !phase.is_empty() {
                object.insert("phase".into(), phase.into());
            }
            if !detail.is_empty() {
                object.insert("detail".into(), detail.into());
                let details = object
                    .entry("details")
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .expect("details array");
                if !details.iter().any(|item| item.as_str() == Some(detail)) {
                    details.push(detail.into());
                    if details.len() > 80 {
                        details.remove(0);
                    }
                }
            }
        }
        let value = job.clone();
        drop(guard);
        self.bus
            .publish(json!({"type": "update_job", "job": value}));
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
            // 前端按 job.ok 判断「已替换完成」；以前从不写这个字段，导致成功提示永不出现。
            object.insert("ok".into(), (!running && error.is_empty()).into());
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
            // phase 由 job_note 设置成具体通道（例如“正在从 GitHub 直连下载”），
            // 这里不再覆盖，否则界面看不出来当前在走哪条通道。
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

    /// 只拷贝更新任务状态，供更新面板 500ms 轮询使用（不构造整份快照）。
    pub fn update_job_snapshot(&self) -> Value {
        self.update_job.lock().unwrap().clone().unwrap_or(Value::Null)
    }

    /// 把上一次更新脚本写入 `apply-status.json` 的终态放进当前进程的 `update_job`，
    /// 让重启后的界面（含服务模式经 API/浏览器访问时）真正展示结果与失败原因。
    pub fn restore_last_update_result(&self, phase: &str, detail: &str, ok: bool) {
        let title = if phase.is_empty() { "自动更新" } else { phase };
        let details = if detail.is_empty() {
            json!([])
        } else {
            json!([detail])
        };
        let job = json!({
            "phase": format!("上次更新：{title}"),
            "percent": 100.0,
            "running": false,
            "done": true,
            "ok": ok,
            "error": if ok { String::new() } else { detail.to_string() },
            "detail": detail,
            "details": details,
            "restored_result": true,
        });
        *self.update_job.lock().unwrap() = Some(job.clone());
        self.bus
            .publish(json!({"type": "update_job", "job": job}));
    }

    /// 只拷贝最近一次检查更新的结果。
    pub fn update_info_snapshot(&self) -> Value {
        self.update_info.lock().unwrap().clone().unwrap_or(json!({}))
    }

    /// 清握手摘要缓存（不碰扫描摘要）：扫描循环自己的台账写入用它即可，
    /// 否则会把自己的扫描摘要也清掉，下一轮误判“有变化”并反复唤醒拨号器。
    fn invalidate_digest_caches(&self, folder_id: &str) {
        self.digest_cache.lock().unwrap().remove(folder_id);
        self.bucket_digest_cache.lock().unwrap().remove(folder_id);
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
            device_key: cfg.device_key.clone(),
            cluster_secret: cfg.cluster_secret.clone(),
            chunk_size: cfg.chunk_size as usize,
            max_concurrency: cfg.max_concurrency as usize,
            max_conflicts: cfg.max_conflicts,
            sync_port: cfg.sync_port,
            multicast_group: cfg.multicast_group.clone(),
            multicast_port: cfg.multicast_port,
            folders: cfg.folders.clone(),
            data_dir: cfg.data_dir.clone(),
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

    fn mark_folder_synced(&self, folder_id: &str) -> Result<()> {
        // 先比较「上一次同步时间」：只有本机扫描变化晚于它，才说明有一轮同步写盘
        // 没被扫描摘要吸收（否则会话结束后的补扫会把同步写盘误判成「待同步」）。
        let prev_sync = self.store.get_last_sync(folder_id).unwrap_or(0.0);
        let need_refresh = self
            .state
            .lock()
            .unwrap()
            .scan_state
            .get(folder_id)
            .map(|scan| scan.changed_at > prev_sync)
            .unwrap_or(false);
        self.store.set_last_sync(folder_id, None)?;
        if need_refresh {
            let folder = self
                .cfg
                .read()
                .unwrap()
                .folders
                .iter()
                .find(|f| f.id == folder_id)
                .cloned();
            if let Some(folder) = folder {
                if let Ok(scan) = Orchestrator::ensure_manifest(self, &folder) {
                    let mut state = self.state.lock().unwrap();
                    let entry = state.scan_state.entry(folder_id.to_string()).or_default();
                    entry.digest = scan.digest;
                    entry.changed_at = 0.0;
                }
            }
        }
        self.publish_folders(true);
        Ok(())
    }

    fn note_peer_connected(&self, device_id: &str) {
        let now = now_secs();
        {
            let mut state = self.state.lock().unwrap();
            if let Some(runtime) = state.peers.get_mut(device_id) {
                runtime.connected_at = now;
                runtime.handshake_at = now;
            }
        }
        self.publish_peers(true);
    }

    fn folder_digest(&self, folder_id: &str) -> Result<String> {
        // 握手在未认证前就会调用它；重复连接不应每次都做全表扫描。
        if let Some(cached) = self
            .digest_cache
            .lock()
            .unwrap()
            .get(folder_id)
            .cloned()
        {
            return Ok(cached);
        }
        let digest = self.store.folder_digest(folder_id)?;
        let mut cache = self.digest_cache.lock().unwrap();
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(folder_id.to_string(), digest.clone());
        Ok(digest)
    }

    fn bucket_digests(&self, folder_id: &str) -> Result<HashMap<String, String>> {
        if let Some(cached) = self
            .bucket_digest_cache
            .lock()
            .unwrap()
            .get(folder_id)
            .cloned()
        {
            return Ok(cached);
        }
        let digests = self.store.folder_bucket_digests(folder_id)?;
        let mut cache = self.bucket_digest_cache.lock().unwrap();
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(folder_id.to_string(), digests.clone());
        Ok(digests)
    }

    fn invalidate_scan_digest(&self, folder_id: &str) {
        self.digest_cache.lock().unwrap().remove(folder_id);
        self.bucket_digest_cache.lock().unwrap().remove(folder_id);
        if let Some(scan) = self.state.lock().unwrap().scan_state.get_mut(folder_id) {
            scan.digest.clear();
        }
    }

    fn matcher_for(&self, folder: &FolderConfig) -> IgnoreMatcher {
        Orchestrator::matcher_for(self, folder)
    }

    fn pending_deletions(&self, folder_id: &str) -> HashSet<String> {
        // 文件与目录共用一份“待删抑制”集合：两类路径不会同名，
        // 合并后既能防止文件复活，也能防止刚删的空目录被对端推回来。
        let state = self.state.lock().unwrap();
        let mut out = state
            .missing_seen
            .get(folder_id)
            .cloned()
            .unwrap_or_default();
        if let Some(dirs) = state.missing_dirs_seen.get(folder_id) {
            out.extend(dirs.iter().cloned());
        }
        out
    }

    fn peer_allowed(&self, folder: &FolderConfig, device_id: &str) -> bool {
        // 默认拒绝：只有用户显式勾选并已被对方接受的设备才能同步。
        folder.allows(device_id)
    }

    fn register_connection(
        &self,
        stream: &std::net::TcpStream,
    ) -> Option<crate::conn::ConnectionGuard> {
        let id = self.connections.register(stream)?;
        Some(crate::conn::ConnectionGuard::new(
            Arc::clone(&self.connections),
            Some(id),
        ))
    }

    fn verify_peer_identity(&self, device_id: &str, device_pub: &str) -> Result<(), String> {
        let pubkey = device_pub.trim().to_lowercase();
        if pubkey.is_empty() {
            return Err("对端没有提供设备身份公钥".to_string());
        }
        if device_id.is_empty() || device_id.len() > 64 {
            return Err("对端设备标识无效".to_string());
        }
        let mut cfg = self.cfg.write().unwrap();
        if let Some(pinned) = cfg.peer_keys.get(device_id) {
            if !pinned.eq_ignore_ascii_case(&pubkey) {
                return Err(format!(
                    "设备 {device_id} 的身份公钥与已授权记录不一致（可能有人冒充该设备），已拒绝"
                ));
            }
            return Ok(());
        }
        // 未绑定公钥：只有本机已经显式授权/邀请过的设备才自动绑定（迁移旧配置
        // 或首次升级后的第一次合法握手）；陌生设备不写入绑定表。
        let authorized = cfg
            .folders
            .iter()
            .any(|folder| folder.peers.iter().any(|id| id == device_id) || folder.pending.iter().any(|id| id == device_id));
        if authorized {
            cfg.peer_keys.insert(device_id.to_string(), pubkey);
            if let Err(err) = cfg.save() {
                cfg.peer_keys.remove(device_id);
                return Err(format!("保存设备身份绑定失败：{err}"));
            }
            drop(cfg);
            self.log(
                "INFO",
                &format!("已绑定已授权设备的身份公钥：{device_id}"),
            );
        }
        Ok(())
    }

    fn check_pinned_identity(&self, device_id: &str, device_pub: &str) -> Result<(), String> {
        self.check_pinned_readonly(device_id, device_pub)
    }

    fn folder_session_active(&self, folder_id: &str) -> bool {
        self.folder_sessions
            .lock()
            .unwrap()
            .contains(folder_id)
    }

    fn begin_folder_session(&self, folder_id: &str) -> bool {
        self.folder_sessions
            .lock()
            .unwrap()
            .insert(folder_id.to_string())
    }

    fn end_folder_session(&self, folder_id: &str) {
        self.folder_sessions.lock().unwrap().remove(folder_id);
        // 会话结束后补一次扫描机会：会话期间扫描线程会跳过该文件夹，
        // 这里唤醒扫描循环，让磁盘上的新变化尽快反映到台账。
        self.wake.notify();
    }

    fn share_messages_for(&self, peer: &PeerInfo) -> Vec<Value> {
        if !peer.supports_share() {
            return Vec::new();
        }
        let cfg = self.cfg.read().unwrap();
        let mut out = Vec::new();
        for folder in &cfg.folders {
            if folder.pending.iter().any(|id| id == &peer.device_id) {
                out.push(json!({
                    "type": "share_offer",
                    "folder_id": folder.id,
                    "name": folder.name,
                }));
            }
        }
        for notice in &cfg.share_notices {
            if notice.peer_id != peer.device_id {
                continue;
            }
            let kind = match notice.kind.as_str() {
                "accept" => "share_accept",
                "reject" => "share_reject",
                _ => "share_revoke",
            };
            out.push(json!({"type": kind, "folder_id": notice.folder_id}));
        }
        out
    }

    fn clear_share_notices_sent(&self, peer_id: &str, messages: &[Value]) {
        // 只删除本次确实发送过的通知，发送期间用户新产生/变更的通知不能被一起清掉。
        let mut should_remove: HashSet<(String, String)> = HashSet::new();
        for message in messages {
            let kind = match message.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "share_accept" => "accept",
                "share_reject" => "reject",
                "share_revoke" => "revoke",
                _ => continue,
            };
            let folder_id = message
                .get("folder_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !folder_id.is_empty() {
                should_remove.insert((folder_id.to_string(), kind.to_string()));
            }
        }
        let mut cfg = self.cfg.write().unwrap();
        let before = cfg.share_notices.len();
        cfg.share_notices.retain(|notice| {
            notice.peer_id != peer_id
                || !should_remove
                    .contains(&(notice.folder_id.clone(), notice.kind.clone()))
        });
        if cfg.share_notices.len() != before {
            let _ = cfg.save();
        }
    }

    fn clear_share_notices(&self, peer_id: &str) {
        let mut cfg = self.cfg.write().unwrap();
        let before = cfg.share_notices.len();
        cfg.share_notices.retain(|notice| notice.peer_id != peer_id);
        if cfg.share_notices.len() != before {
            let _ = cfg.save();
        }
    }

    fn on_share_offer(&self, folder_id: &str, name: &str, device_id: &str, device_name: &str) {
        if folder_id.is_empty() || device_id.is_empty() || device_id == self.cfg.read().unwrap().device_id {
            return;
        }
        let already_allowed = self
            .cfg
            .read()
            .unwrap()
            .folder(folder_id)
            .is_some_and(|folder| folder.allows(device_id));
        if already_allowed {
            // 已经接受过：回一条 accept，让对方停止重发邀请。
            // 对方可能反复广播邀请，通知已存在时不再重复写盘。
            let mut cfg = self.cfg.write().unwrap();
            let exists = cfg.share_notices.iter().any(|notice| {
                notice.folder_id == folder_id
                    && notice.peer_id == device_id
                    && notice.kind == "accept"
            });
            if exists {
                return;
            }
            add_share_notice(&mut cfg, folder_id, device_id, "accept");
            let _ = cfg.save();
            return;
        }
        // 刚拒绝/撤销、通知还没送达时，对方可能又发来邀请；不要再弹一次。
        let suppressed = {
            let cfg = self.cfg.read().unwrap();
            cfg.share_notices.iter().any(|notice| {
                notice.folder_id == folder_id
                    && notice.peer_id == device_id
                    && matches!(notice.kind.as_str(), "reject" | "revoke")
            })
        };
        if suppressed {
            return;
        }
        let mut cfg = self.cfg.write().unwrap();
        let offer_name: String = name.chars().take(60).collect();
        let offer_peer_name: String = device_name.chars().take(60).collect();
        let unchanged = cfg.share_offers.iter().any(|offer| {
            offer.folder_id == folder_id
                && offer.peer_id == device_id
                && offer.name == offer_name
                && offer.peer_name == offer_peer_name
        });
        if unchanged {
            // 同一条待处理邀请反复到达：不重复写配置、不重复刷日志。
            return;
        }
        cfg.share_offers
            .retain(|offer| !(offer.folder_id == folder_id && offer.peer_id == device_id));
        if cfg.share_offers.len() >= 64 {
            cfg.share_offers.remove(0);
        }
        cfg.share_offers.push(ShareOffer {
            folder_id: folder_id.to_string(),
            name: offer_name,
            peer_id: device_id.to_string(),
            peer_name: offer_peer_name,
            created_at: now_secs(),
        });
        let _ = cfg.save();
        drop(cfg);
        self.log(
            "INFO",
            &format!("收到共享邀请：{device_name} 想共享文件夹 {name}（{folder_id}）"),
        );
        self.publish_shares();
    }

    fn on_share_accept(&self, folder_id: &str, device_id: &str) {
        let mut changed = false;
        {
            let mut cfg = self.cfg.write().unwrap();
            if let Some(folder) = cfg.folder_mut(folder_id) {
                // 只认本机确实发出过的邀请，避免对端主动 accept 把自己塞进白名单。
                if !folder.confirm_invite(device_id) {
                    return;
                }
                let _ = cfg.save();
                changed = true;
            }
        }
        if changed {
            self.log(
                "INFO",
                &format!("[{}] 对端已接受共享邀请：{device_id}", folder_id),
            );
            self.publish_folders(true);
            self.wake.notify();
        }
    }

    fn on_share_reject(&self, folder_id: &str, device_id: &str) {
        let mut changed = false;
        {
            let mut cfg = self.cfg.write().unwrap();
            if let Some(folder) = cfg.folder_mut(folder_id) {
                let before = folder.pending.len();
                folder.pending.retain(|peer| peer != device_id);
                changed = folder.pending.len() != before;
                if changed {
                    let _ = cfg.save();
                }
            }
        }
        if changed {
            self.log(
                "INFO",
                &format!("[{}] 对端拒绝共享邀请：{device_id}", folder_id),
            );
            self.publish_folders(true);
        }
    }

    fn on_share_revoke(&self, folder_id: &str, device_id: &str) {
        let mut cfg = self.cfg.write().unwrap();
        let mut changed = false;
        if let Some(folder) = cfg.folder_mut(folder_id) {
            let before = folder.peers.len() + folder.pending.len();
            folder.peers.retain(|peer| peer != device_id);
            folder.pending.retain(|peer| peer != device_id);
            changed = folder.peers.len() + folder.pending.len() != before;
        }
        let before_offers = cfg.share_offers.len();
        cfg.share_offers
            .retain(|offer| !(offer.folder_id == folder_id && offer.peer_id == device_id));
        changed |= cfg.share_offers.len() != before_offers;
        if changed {
            let _ = cfg.save();
        }
        drop(cfg);
        if changed {
            self.log(
                "INFO",
                &format!("[{}] 对端撤销了共享：{device_id}", folder_id),
            );
            self.publish_folders(true);
        }
    }

    fn promote_pending_peer(&self, peer: &PeerInfo) {
        let mut changed = false;
        {
            let mut cfg = self.cfg.write().unwrap();
            for folder in &mut cfg.folders {
                if folder.pending.iter().any(|id| id == &peer.device_id) {
                    folder.pending.retain(|id| id != &peer.device_id);
                    if !folder.peers.iter().any(|id| id == &peer.device_id) {
                        folder.peers.push(peer.device_id.clone());
                    }
                    changed = true;
                }
            }
            if changed {
                let _ = cfg.save();
            }
        }
        if changed {
            self.log(
                "INFO",
                &format!(
                    "对端 {} 不支持共享确认，已按旧协议直接授权",
                    peer.device_name
                ),
            );
            self.publish_folders(true);
        }
    }

    fn accept_peer(&self, peer: &PeerInfo, address: &str) -> bool {
        if peer.device_id == self.cfg.read().unwrap().device_id {
            return false;
        }
        // 每次拨号握手都会进入这里（约 5 秒一次），只在“离线→在线”时记一条，
        // 避免空闲时日志面板被“对端已连接”刷屏。
        let was_online = {
            let state = self.state.lock().unwrap();
            state
                .peers
                .get(&peer.device_id)
                .map(|runtime| peer_is_online(&state, runtime))
                .unwrap_or(false)
        };
        self.note_peer(peer, Some(address));
        {
            let now = now_secs();
            let mut state = self.state.lock().unwrap();
            if let Some(runtime) = state.peers.get_mut(&peer.device_id) {
                runtime.connected_at = now;
                runtime.handshake_at = now;
            }
        }
        if !was_online {
            self.log(
                "INFO",
                &format!("对端已连接：{} ({address})", peer.device_name),
            );
        }
        // 握手成功后清掉该来源 IP 上配对/协商阶段残留的旧错误，避免界面仍显示过时的红色报错。
        {
            let ip = address.split(':').next().unwrap_or(address).to_string();
            self.state
                .lock()
                .unwrap()
                .peer_errors
                .retain(|k, _| !k.starts_with(&format!("{ip}:")));
        }
        true
    }

    fn note_peer(&self, peer: &PeerInfo, address: Option<&str>) {
        let (device_id, default_port, manual_peers, pinned_pub) = {
            let cfg = self.cfg.read().unwrap();
            (
                cfg.device_id.clone(),
                cfg.sync_port,
                cfg.manual_peers.clone(),
                cfg.peer_keys.get(&peer.device_id).cloned().unwrap_or_default(),
            )
        };
        if peer.device_id == device_id {
            return;
        }
        let incoming_pub = {
            let raw = peer.device_pub.trim().to_lowercase();
            if raw.is_empty()
                || crate::device_key::ecdh_public_from_ecdsa_public_hex(&raw).is_err()
            {
                String::new()
            } else {
                raw
            }
        };
        let pinned_norm = pinned_pub.to_lowercase();
        let now = now_secs();
        let raw = address.or(Some(&peer.address)).unwrap_or("");
        let sync_port = if (1..=65535).contains(&peer.sync_port) {
            peer.sync_port
        } else {
            default_port
        };
        let (candidate, candidate_port) = match parse_peer_address(raw, sync_port) {
            Some((a, p)) => (a, p),
            None => (raw.to_string(), sync_port),
        };
        // 组播/广播发现只可能来自局域网；TCP 连接才按 manual_peers 判断是否为
        // 手动添加的远程地址。不能仅凭「IP 是否出现在 manual_peers」反推来源：
        // 旧版本配对曾把局域网地址写进 manual_peers，那样会永久误标「远程」。
        let candidate_source = if peer.from_discovery {
            AddrSource::Discovery
        } else if manual_peers.iter().any(|m| {
            parse_peer_address(m, default_port)
                .map(|(a, p)| a == candidate && (p == candidate_port || peer.sync_port <= 0))
                .unwrap_or(false)
        }) {
            AddrSource::Manual
        } else {
            AddrSource::Discovery
        };
        let (name, address_text, port, changed, pubkey_conflict) = {
            let mut state = self.state.lock().unwrap();
            let existed = state.peers.contains_key(&peer.device_id);
            let runtime = state.peers.entry(peer.device_id.clone()).or_insert_with(|| PeerRuntime {
                device_id: peer.device_id.clone(),
                name: peer.device_name.clone(),
                device_pub: incoming_pub.clone(),
                address: String::new(),
                port: 0,
                address_source: AddrSource::Discovery,
                alt_address: String::new(),
                alt_port: 0,
                alt_source: AddrSource::Discovery,
                folders: Vec::new(),
                last_seen: 0.0,
                connected_at: 0.0,
                handshake_at: 0.0,
                protocol: peer.protocol,
            });
            let mut changed = !existed;
            // 已绑定公钥（peer_keys）与首次已记录公钥（TOFU）都不允许被未签名的发现包
            // 静默换掉：LS3 虽无签名，但绝不许把已知 device_id 的公钥覆盖成攻击者公钥。
            // 「缺公钥即冲突」只针对免密明文发现包（LS3：from_discovery && !folders_known）；
            // LS2 加密发现包已用群组口令 AEAD 认证且本来就不含 pub 字段，绝不能因缺 pub 误判冒充、
            // 更不能吞掉它携带的 folders 列表更新或刷假安全告警。
            let known_pub = if !pinned_norm.is_empty() {
                pinned_norm.as_str()
            } else {
                runtime.device_pub.as_str()
            };
            let is_plain_discovery = peer.from_discovery && !peer.folders_known;
            let pubkey_conflict = !known_pub.is_empty()
                && ((!incoming_pub.is_empty()
                    && !known_pub.eq_ignore_ascii_case(&incoming_pub))
                    || (is_plain_discovery && incoming_pub.is_empty()));
            if pubkey_conflict {
                runtime.last_seen = now;
                (runtime.name.clone(), runtime.address.clone(), runtime.port, false, true)
            } else {
                if !pinned_norm.is_empty() {
                    if runtime.device_pub != pinned_norm {
                        runtime.device_pub = pinned_norm.clone();
                        changed = true;
                    }
                } else if !incoming_pub.is_empty() && runtime.device_pub.is_empty() {
                    runtime.device_pub = incoming_pub.clone();
                    changed = true;
                }
                if !peer.device_name.is_empty() && runtime.name != peer.device_name {
                    runtime.name = peer.device_name.clone();
                    changed = true;
                }
                // 同地址时 merge 会保留旧来源；历史 manual_peers 里遗留的局域网地址
                // 一旦收到组播包，就在这里纠正回「局域网」。
                let effective_source = if peer.from_discovery {
                    AddrSource::Discovery
                } else {
                    candidate_source
                };
                let (addr, p, mut source, alt, alt_p, alt_source) = merge_peer_address(
                    if runtime.address.is_empty() {
                        None
                    } else {
                        Some((runtime.address.as_str(), runtime.port, runtime.address_source))
                    },
                    (
                        runtime.alt_address.as_str(),
                        runtime.alt_port,
                        runtime.alt_source,
                    ),
                    (&candidate, candidate_port),
                    effective_source,
                );
                if peer.from_discovery && addr == candidate {
                    source = AddrSource::Discovery;
                }
                if runtime.address != addr
                    || runtime.port != p
                    || runtime.address_source != source
                    || runtime.alt_address != alt
                    || runtime.alt_port != alt_p
                    || runtime.alt_source != alt_source
                {
                    runtime.address = addr;
                    runtime.port = p;
                    runtime.address_source = source;
                    runtime.alt_address = alt;
                    runtime.alt_port = alt_p;
                    runtime.alt_source = alt_source;
                    changed = true;
                }
                // 免密轻量发现包不带 folders，不能据此清空已握手的共享文件夹列表
                // （否则同步照常进行，文件夹状态却会误判成「离线」）。
                // 真正确认对端撤下共享的是带 folders 的 TCP 握手或 LS2 加密发现包。
                if peer.folders_known && runtime.folders != peer.folders {
                    runtime.folders = peer.folders.clone();
                    changed = true;
                }
                // 发现报文里的版本只是线索（写死为 1），绝不能覆盖握手下
                // 协商出的更高版本；只允许向上升级。
                if peer.protocol > runtime.protocol {
                    runtime.protocol = peer.protocol;
                    changed = true;
                }
                runtime.last_seen = now;
                (
                    runtime.name.clone(),
                    runtime.address.clone(),
                    runtime.port,
                    changed,
                    false,
                )
            }
        };
        if pubkey_conflict {
            if self.should_log_security(&format!("pubkey-conflict:{}", peer.device_id)) {
                self.log(
                    "WARNING",
                    &format!(
                        "收到与已记录公钥不同的同名设备广播（来自 {candidate}），已忽略其公钥与地址更新以防冒充"
                    ),
                );
            }
            return;
        }
        // 只有新对端/地址/文件夹/公钥发生变化时才写库、叫醒扫描拨号并节流广播视图：
        // 否则每个心跳发现包都无条件写 SQLite 并 force 广播全量 peer 列表会造成无谓 IO 与 SSE 放大。
        if changed {
            let _ = self.store.upsert_peer(
                &peer.device_id,
                &name,
                &address_text,
                port,
                None,
            );
            self.wake.notify();
            self.publish_peers(false);
        }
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
            // 记为“最近一次会话活动时间”而不是清零：结束后的 ONLINE_WINDOW
            // 内仍显示在线，避免长会话一结束就闪成离线等下一轮握手。
            peer.connected_at = now_secs();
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
        let default_port = self.cfg.read().unwrap().sync_port;
        let peers: Vec<PeerRuntime> = self
            .state
            .lock()
            .unwrap()
            .peers
            .values()
            .cloned()
            .collect();
        let mut out: Vec<(bool, (String, i64, Option<String>))> = Vec::new();
        let mut seen: HashSet<(String, i64)> = HashSet::new();
        for peer in peers {
            if peer.device_id.is_empty() || peer.address.is_empty() {
                continue;
            }
            // 免密发现到的陌生设备只是「配对候选」：在用户点确定、首次签名握手成功前
            // 不主动拨号，避免配对码尚未协商时两侧反复握手失败刷日志。
            if peer.handshake_at <= 0.0 {
                continue;
            }
            // 已知对端即使超过 120 秒没握手也要继续拨号：发现被禁用/被防火墙
            // 拦掉时，握手是唯一会刷新 last_seen 的途径，按 last_seen 跳过会让
            // 重启或断网 >120 秒后的对端永远不再重连。重试节奏交给拨号器的
            // 5 秒→指数退避（最长 60 秒），不在这里永久排除。
            let primary = (
                peer.address.clone(),
                if peer.port > 0 { peer.port } else { default_port },
            );
            if seen.insert(primary.clone()) {
                out.push((
                    peer.address_source == AddrSource::Discovery,
                    (primary.0, primary.1, Some(peer.device_id.clone())),
                ));
            }
            // 备用地址（远程组网或局域网另一路）在主路不通时补连：局域网优先，但不丢远程。
            if !peer.alt_address.is_empty() {
                let alt = (
                    peer.alt_address.clone(),
                    if peer.alt_port > 0 { peer.alt_port } else { default_port },
                );
                if seen.insert(alt.clone()) {
                    out.push((
                        peer.alt_source == AddrSource::Discovery,
                        (alt.0, alt.1, Some(peer.device_id.clone())),
                    ));
                }
            }
        }
        for entry in self.cfg.read().unwrap().manual_peers.clone() {
            let Some(parsed) = parse_peer_address(&entry, default_port) else {
                continue;
            };
            if seen.insert(parsed.clone()) {
                out.push((false, (parsed.0, parsed.1, None)));
            }
        }
        // 局域网候选一律排在手动远程地址之前；同组内保持稳定顺序。
        out.sort_by_key(|(lan, _)| !*lan);
        out.into_iter().map(|(_, item)| item).collect()
    }

    fn note_peer_error(&self, key: &str, message: &str) {
        let mut state = self.state.lock().unwrap();
        if message.is_empty() {
            state.peer_errors.remove(key);
        } else {
            state.peer_errors.insert(key.to_string(), message.to_string());
        }
    }

    fn on_pair_request(&self, frame: &Value, address: &str) -> bool {
        let peer_id = get_str(frame, "device_id");
        let pinned = self
            .cfg
            .read()
            .unwrap()
            .peer_keys
            .get(&peer_id)
            .cloned()
            .filter(|p| !p.is_empty());
        let pub_hex = if let Some(pubkey) = pinned {
            // 已绑定过公钥的设备必须用绑定公钥验签，不允许请求帧自带公钥兜底。
            pubkey
        } else {
            let state = self.state.lock().unwrap();
            state
                .peers
                .get(&peer_id)
                .map(|r| r.device_pub.clone())
                .unwrap_or_default()
        };
        let req = match pairing::parse_request(frame, &self.session_config(), &pub_hex, address) {
            Ok(req) => req,
            Err(err) => {
                self.log("WARNING", &format!("拒绝无效配对请求（{address}）：{err}"));
                return false;
            }
        };
        let now = now_secs();
        {
            let mut state = self.state.lock().unwrap();
            state
                .seen_pair_requests
                .retain(|_, at| now - *at <= pairing::PAIR_REQUEST_TTL);
            while state.seen_pair_requests.len() >= 512 {
                let oldest = state
                    .seen_pair_requests
                    .iter()
                    .min_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                    .map(|(k, _)| k.clone());
                match oldest {
                    Some(key) => {
                        state.seen_pair_requests.remove(&key);
                    }
                    None => break,
                }
            }
            if state.seen_pair_requests.contains_key(&req.request_id) {
                return false;
            }
            state
                .pair_requests
                .retain(|r| now - r.created_at <= pairing::PAIR_REQUEST_TTL);
            if let Some(pos) = state
                .pair_requests
                .iter()
                .position(|r| r.device_id == req.device_id)
            {
                if !state.pair_requests[pos].device_pub.eq_ignore_ascii_case(&req.device_pub) {
                    logging::warn(
                        "lansync.pairing",
                        &format!(
                            "拒绝同一设备 ID 携带不同公钥的并发配对请求（来自 {address}），防止顶掉待确认卡片"
                        ),
                    );
                    return false;
                }
                // 同一公钥再次发来新请求（如发起方重启后重试）：原位替换旧卡片，
                // 不占新名额，同时防止 10 条队列被同一设备刷屏塞满。
                state.pair_requests[pos] = req.clone();
            } else {
                if state.pair_requests.len() >= 10 {
                    logging::warn(
                        "lansync.pairing",
                        &format!("待确认配对请求已达 10 条上限，忽略来自 {address} 的新请求"),
                    );
                    return false;
                }
                state.pair_requests.push(req.clone());
            }
            state
                .seen_pair_requests
                .insert(req.request_id.clone(), now);
        }
        self.bus.publish(json!({"type": "pair_request"}));
        true
    }

    fn on_pair_accept(&self, frame: &Value, address: &str) -> bool {
        let request_id = get_str(frame, "request_id");
        let (sent, inflight_guard) = {
            let mut state = self.state.lock().unwrap();
            let now = now_secs();
            state
                .sent_pair_requests
                .retain(|r| now - r.created_at <= pairing::PAIR_REQUEST_TTL);
            let Some(sent) = state
                .sent_pair_requests
                .iter()
                .find(|r| r.request_id == request_id)
                .cloned()
            else {
                return false;
            };
            if !state.pair_inflight.insert(request_id.to_string()) {
                return false;
            }
            (
                sent,
                PairInflightGuard {
                    state: &self.state,
                    id: request_id.to_string(),
                },
            )
        };
        let _ = &inflight_guard;
        let local_id = self.cfg.read().unwrap().device_id.clone();
        // 验签公钥只用发起时存入 SentPair 的快照公钥（sent.device_pub），
        // 绝不重读可被广播/会话改写的 state.peers.device_pub，也绝不回退帧内 pub。
        match pairing::parse_accept(
            frame,
            &sent.request_id,
            &sent.request_hash,
            &sent.device_id,
            &local_id,
            &sent.device_pub,
        ) {
            Ok((id, name)) => {
                let peer_address = if sent.address.is_empty() {
                    address.to_string()
                } else {
                    sent.address.clone()
                };
                let mut port = sent.port;
                if port <= 0 {
                    port = self.cfg.read().unwrap().sync_port;
                }
                // A 的群组口令保持不变：把 A 原口令再写一次（幂等），避免换口令顶掉其他设备。
                let local_secret = self.cfg.read().unwrap().cluster_secret.clone();
                if let Err(err) = self.apply_pair_secret(
                    &local_secret,
                    &id,
                    &peer_address,
                    port,
                    &name,
                    &sent.device_pub,
                ) {
                    self.log("WARNING", &format!("应用配对结果失败：{err}"));
                    return false;
                }
                // 写盘与应用全部成功后再移除待确认请求：若中途失败保留它，
                // 对方修好原因后重试确认仍能成功。
                self.state
                    .lock()
                    .unwrap()
                    .sent_pair_requests
                    .retain(|r| r.request_id != sent.request_id);
                true
            }
            Err(err) => {
                self.log("WARNING", &format!("拒绝无效配对确认：{err}"));
                false
            }
        }
    }

    /// 对端点「忽略」：签名与 request_hash 验证通过后才清理等待请求；伪造拒绝直接忽略。
    fn on_pair_reject(&self, frame: &Value, _address: &str) -> bool {
        let request_id = get_str(frame, "request_id");
        let sent = {
            let mut state = self.state.lock().unwrap();
            let now = now_secs();
            state
                .sent_pair_requests
                .retain(|r| now - r.created_at <= pairing::PAIR_REQUEST_TTL);
            state
                .sent_pair_requests
                .iter()
                .find(|r| r.request_id == request_id)
                .cloned()
        };
        let Some(sent) = sent else {
            return false;
        };
        let local_id = self.cfg.read().unwrap().device_id.clone();
        if let Err(err) = pairing::parse_reject(
            frame,
            &sent.request_id,
            &sent.request_hash,
            &sent.device_id,
            &local_id,
            &sent.device_pub,
        ) {
            self.log("DEBUG", &format!("忽略无效或伪造的配对拒绝帧：{err}"));
            return false;
        }
        self.state
            .lock()
            .unwrap()
            .sent_pair_requests
            .retain(|r| r.request_id != request_id);
        let name = if sent.device_name.is_empty() {
            sent.device_id.clone()
        } else {
            sent.device_name.clone()
        };
        self.log("WARNING", &format!("对方未同意配对：{name}"));
        let reason = get_str(frame, "reason");
        let message = if reason.is_empty() {
            "对方未同意配对".to_string()
        } else {
            reason
        };
        self.bus.publish(json!({
            "type": "pair_rejected",
            "device_name": name,
            "message": message,
        }));
        true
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
        if !(1..=65535).contains(&port) || host.trim().is_empty() {
            return None;
        }
        return Some((host.trim().to_string(), port));
    }
    if text.matches(':').count() == 1 {
        let (host, port) = text.rsplit_once(':')?;
        let host = host.trim();
        if host.is_empty() {
            return None;
        }
        let port = port.trim().parse::<i64>().ok()?;
        if !(1..=65535).contains(&port) {
            return None;
        }
        return Some((host.to_string(), port));
    }
    if text.is_empty() || !(1..=65535).contains(&default_port) {
        return None;
    }
    Some((text.to_string(), default_port))
}

/// 手动对端条目展示/保存格式：IPv6 地址必须带方括号，否则再解析时会被当成 host:port。
pub fn format_peer_address(host: &str, port: i64) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn add_share_notice(cfg: &mut Config, folder_id: &str, peer_id: &str, kind: &str) {
    // 同一 (文件夹, 设备) 只保留最新一条通知，避免 accept/reject 交错。
    cfg.share_notices
        .retain(|notice| !(notice.folder_id == folder_id && notice.peer_id == peer_id));
    if cfg.share_notices.len() >= 128 {
        cfg.share_notices.remove(0);
    }
    cfg.share_notices.push(ShareNotice {
        folder_id: folder_id.to_string(),
        peer_id: peer_id.to_string(),
        kind: kind.to_string(),
    });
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
    fn merge_peer_address_prefers_lan_and_keeps_remote_backup() {
        assert_eq!(AddrSource::parse("manual"), AddrSource::Manual);
        assert_eq!(AddrSource::parse("discovery"), AddrSource::Discovery);
        // 新设备：远程地址（蒲公英）先到
        let (addr, port, source, alt, alt_port, alt_source) = merge_peer_address(
            None,
            ("", 0, AddrSource::Manual),
            ("10.26.0.5", 8788),
            AddrSource::Manual,
        );
        assert_eq!(addr, "10.26.0.5");
        assert_eq!(source, AddrSource::Manual);
        assert!(alt.is_empty());
        // 局域网地址出现：局域网上位，远程退为备用
        let (addr, port, source, alt, alt_port, alt_source) = merge_peer_address(
            Some((&addr, port, source)),
            (&alt, alt_port, alt_source),
            ("192.168.1.20", 8788),
            AddrSource::Discovery,
        );
        assert_eq!(addr, "192.168.1.20");
        assert_eq!(source, AddrSource::Discovery);
        assert_eq!(alt, "10.26.0.5");
        assert_eq!(alt_source, AddrSource::Manual);
        // 远程地址再来：不抢主地址，只保留为备用
        let (addr2, _, source2, alt2, _, alt_source2) = merge_peer_address(
            Some((&addr, port, source)),
            (&alt, alt_port, alt_source),
            ("10.26.0.5", 8788),
            AddrSource::Manual,
        );
        assert_eq!(addr2, "192.168.1.20");
        assert_eq!(source2, AddrSource::Discovery);
        assert_eq!(alt2, "10.26.0.5");
        assert_eq!(alt_source2, AddrSource::Manual);
    }

    #[test]
    fn peers_view_deduplicates_stale_ids_and_marks_remote() {
        let dir = crate::testutil::test_dir("peers-view-dedupe");
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut cfg = Config::new(data.clone());
        cfg.ensure_identity();
        cfg.manual_peers = vec!["10.26.0.5:8788".into()];
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        {
            let mut state = host.state.lock().unwrap();
            // 同一台电脑重装后留下的两个旧 device_id：地址相同、名字相同
            for (id, seen) in [("old-a", 100.0), ("old-b", 200.0)] {
                state.peers.insert(
                    id.to_string(),
                    PeerRuntime {
                        device_id: id.to_string(),
                        name: "MATEBOOK".to_string(),
                        device_pub: String::new(),
                        address: "192.168.1.43".to_string(),
                        port: 8788,
                        address_source: AddrSource::Discovery,
                        alt_address: String::new(),
                        alt_port: 0,
                        alt_source: AddrSource::Discovery,
                        folders: Vec::new(),
                        last_seen: seen,
                        connected_at: 0.0,
                        handshake_at: 0.0,
                        protocol: 1,
                    },
                );
            }
            // 远程设备：主地址是蒲公英 IP
            state.peers.insert(
                "remote-1".to_string(),
                PeerRuntime {
                    device_id: "remote-1".to_string(),
                    name: "远程电脑".to_string(),
                    device_pub: String::new(),
                    address: "10.26.0.5".to_string(),
                    port: 8788,
                    address_source: AddrSource::Manual,
                    alt_address: String::new(),
                    alt_port: 0,
                    alt_source: AddrSource::Manual,
                    folders: Vec::new(),
                    last_seen: 300.0,
                    connected_at: 0.0,
                    handshake_at: 0.0,
                    protocol: 1,
                },
            );
        }
        let view = host.peers_view();
        let same: Vec<&Value> = view
            .iter()
            .filter(|p| p["address"].as_str() == Some("192.168.1.43"))
            .collect();
        assert_eq!(same.len(), 1, "同一地址只显示一行");
        let remote: Vec<&Value> = view
            .iter()
            .filter(|p| p["device_id"].as_str() == Some("remote-1"))
            .collect();
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0]["remote"], true, "手动地址标注为远程");
        assert_eq!(remote[0]["source"], "manual");
        let manual_rows: Vec<&Value> = view.iter().filter(|p| p["manual"] == true).collect();
        assert!(manual_rows.is_empty(), "手动地址已关联设备时不应再显示重复行");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_settings_failure_is_atomic() {
        let dir = crate::testutil::test_dir("settings-atomic");
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut cfg = Config::new(data.clone());
        cfg.ensure_identity();
        cfg.device_name = "before".to_string();
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let err = host
            .update_settings(&json!({
                "device_name": "after",
                "cluster_secret": "123",
            }))
            .unwrap_err();
        assert!(err.to_string().contains("至少 6"), "{err}");
        assert_eq!(host.snapshot()["config"]["device_name"], "before");
        let err = host
            .update_settings(&json!({"theme": 1}))
            .unwrap_err();
        assert!(err.to_string().contains("theme"), "{err}");
        let disk = Config::load(&data).unwrap();
        assert_eq!(disk.device_name, "before");
        assert_eq!(disk.theme, "system");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn theme_setting_persists_and_normalizes() {
        let dir = crate::testutil::test_dir("settings-theme");
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut cfg = Config::new(data.clone());
        cfg.ensure_identity();
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        host.update_settings(&json!({"theme": "dark"})).unwrap();
        assert_eq!(host.snapshot()["config"]["theme"], "dark");
        assert_eq!(Config::load(&data).unwrap().theme, "dark");
        // 未知值统一回退到跟随系统。
        host.update_settings(&json!({"theme": "blue"})).unwrap();
        assert_eq!(host.snapshot()["config"]["theme"], "system");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_scan_does_not_wake_dialer() {
        // 回归：以前 ensure_manifest 每轮结束都 wake.notify()，空闲扫描
        // 也会把拨号器从 5 秒等待里叫醒，导致空转同步与日志刷屏。
        let dir = crate::testutil::test_dir("idle-scan-wake");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        cfg.add_folder(shared.to_str().unwrap(), None, None).unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let folder = host.cfg.read().unwrap().folders[0].clone();

        host.ensure_manifest(&folder).unwrap();
        let before = *host.wake.generation.lock().unwrap();
        host.ensure_manifest(&folder).unwrap();
        let unchanged = *host.wake.generation.lock().unwrap();
        assert_eq!(before, unchanged, "空闲扫描不应唤醒拨号器");

        std::fs::write(shared.join("new.txt"), b"new\n").unwrap();
        host.ensure_manifest(&folder).unwrap();
        let changed = *host.wake.generation.lock().unwrap();
        assert!(changed > unchanged, "清单变化时应唤醒拨号器");
    }

    #[test]
    fn classify_dropped_paths_keeps_dirs_and_skips_other_items() {
        let dir = crate::testutil::test_dir("drop-paths");
        let folder = dir.join("folder");
        let file = dir.join("file.txt");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&file, b"x").unwrap();
        let paths: Vec<String> = vec![
            folder.to_string_lossy().into_owned(),
            file.to_string_lossy().into_owned(),
            dir.join("missing").to_string_lossy().into_owned(),
        ];
        let (dirs, skipped) = Orchestrator::classify_dropped_paths(&paths);
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0], folder.to_string_lossy());
        assert_eq!(skipped, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_config_file_merges_legacy_config_and_rejects_bad_files() {
        let dir = crate::testutil::test_dir("config-import");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        cfg.ui_token = "keep-token".into();
        cfg.device_name = "old".into();
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let local_key = host.cfg.read().unwrap().device_key.clone();
        let local_id = host.cfg.read().unwrap().device_id.clone();
        assert!(!local_key.is_empty(), "本机应已生成设备身份私钥");
        let legacy = dir.join("legacy-config.json");
        std::fs::write(
            &legacy,
            serde_json::to_string(&json!({
                "version": 1,
                "device_id": "d".repeat(32),
                "device_name": "旧电脑",
                "cluster_secret": "secret123",
                "folders": [{
                    "id": "f1",
                    "path": shared.to_string_lossy(),
                    "name": "旧共享",
                    "enabled": true,
                    "peers": ["p1"],
                    "pending": []
                }],
                "ignore_patterns": ["*.bak"],
                "scan_interval": 3.0,
                "ui_token": "from-legacy",
                "device_key": "legacy-key-should-not-be-imported",
                "peer_keys": {"p1": "legacy-peer-key"},
            }))
            .unwrap(),
        )
        .unwrap();
        let result = host.import_config_file(&legacy).unwrap();
        assert_eq!(result["folders"], 1);
        {
            let cfg = host.cfg.read().unwrap();
            assert_eq!(cfg.device_name, "旧电脑");
            assert_eq!(cfg.cluster_secret, "secret123");
            assert_eq!(cfg.ui_token, "keep-token", "本机界面令牌不应被覆盖");
            assert_eq!(cfg.device_key, local_key, "导入旧配置不应更换本机设备密钥");
            assert_eq!(cfg.device_id, local_id, "device_id 必须与本机私钥保持成对，不应被旧配置覆盖");
            assert!(
                !cfg.peer_keys.contains_key("p1"),
                "旧配置里的对端公钥不应覆盖本机绑定表"
            );
            assert_eq!(cfg.ignore_patterns, vec!["*.bak".to_string()]);
            assert_eq!(cfg.theme, "system", "导入配置不应覆盖本机主题");
            assert_eq!(cfg.update_repo, "realiven/lan-sync", "导入配置不应改走其它更新仓库");
            assert_eq!(cfg.folders[0].id, "f1");
            assert_eq!(cfg.scan_interval, 10.0, "旧版 3 秒默认值应迁移到 10 秒");
        }
        let bad = dir.join("bad.json");
        std::fs::write(&bad, r#"{"hello":"world"}"#).unwrap();
        assert!(host.import_config_file(&bad).is_err());
        let missing_secret = dir.join("missing-secret.json");
        std::fs::write(&missing_secret, r#"{"device_id":"x","cluster_secret":"123"}"#).unwrap();
        assert!(host.import_config_file(&missing_secret).is_err());
        let duplicate = dir.join("dup.json");
        std::fs::write(
            &duplicate,
            serde_json::to_string(&json!({
                "cluster_secret": "secret123",
                "folders": [
                    {"id": "dup", "path": shared.to_string_lossy()},
                    {"id": "dup", "path": shared.to_string_lossy()},
                ],
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(host.import_config_file(&duplicate).is_err());
        // 路径重叠/嵌套与仅大小写不同的 id 也会造成重复台账和回收区冲突，必须拒绝。
        let nested = shared.join("child");
        std::fs::create_dir_all(&nested).unwrap();
        let overlap = dir.join("overlap.json");
        std::fs::write(
            &overlap,
            serde_json::to_string(&json!({
                "cluster_secret": "secret123",
                "folders": [
                    {"id": "parent", "path": shared.to_string_lossy()},
                    {"id": "child", "path": nested.to_string_lossy()},
                ],
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(host.import_config_file(&overlap).is_err());
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let case_dup = dir.join("case-dup.json");
        std::fs::write(
            &case_dup,
            serde_json::to_string(&json!({
                "cluster_secret": "secret123",
                "folders": [
                    {"id": "SameId", "path": shared.to_string_lossy()},
                    {"id": "sameid", "path": other.to_string_lossy()},
                ],
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(host.import_config_file(&case_dup).is_err());
        // 导入失败不应破坏当前配置
        assert_eq!(host.cfg.read().unwrap().device_name, "旧电脑");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_legacy_config_drops_old_device_authorizations() {
        let dir = crate::testutil::test_dir("config-import-legacy");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let legacy = dir.join("legacy.json");
        std::fs::write(
            &legacy,
            serde_json::to_string(&json!({
                "version": 1,
                "device_id": "e".repeat(32),
                "device_name": "旧电脑",
                "cluster_secret": "secret123",
                "folders": [{
                    "id": "f1",
                    "path": shared.to_string_lossy(),
                    "name": "旧共享",
                    "enabled": true,
                    "peers": ["old-peer"],
                    "pending": ["pending-peer"]
                }],
                "share_offers": [{"folder_id": "f1", "name": "旧邀请",
                                  "peer_id": "old-peer", "peer_name": "旧设备"}],
                "peer_aliases": {"old-peer": "旧设备"},
            }))
            .unwrap(),
        )
        .unwrap();
        host.import_config_file(&legacy).unwrap();
        let cfg = host.cfg.read().unwrap();
        assert_eq!(cfg.folders[0].name, "旧共享");
        assert!(cfg.folders[0].peers.is_empty(), "旧设备授权不应带入新版");
        assert!(cfg.folders[0].pending.is_empty());
        assert!(cfg.share_offers.is_empty());
        assert!(cfg.peer_aliases.is_empty());
        drop(cfg);
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    #[test]
    fn peer_identity_pin_rejects_impersonation() {
        let dir = crate::testutil::test_dir("peer-identity-pin");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let data = dir.join("data");
        let mut cfg = Config::new(data.clone());
        cfg.ensure_identity();
        let folder = cfg.add_folder(shared.to_str().unwrap(), None, None).unwrap();
        cfg.folder_mut(&folder.id).unwrap().peers = vec!["device-b".to_string()];
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let key_a = crate::device_key::generate_private_hex().unwrap();
        let pub_a = crate::device_key::public_hex_from_private(&key_a).unwrap();
        let key_b = crate::device_key::generate_private_hex().unwrap();
        let pub_b = crate::device_key::public_hex_from_private(&key_b).unwrap();
        // 已授权设备首次握手：绑定公钥。
        assert!(host.verify_peer_identity("device-b", &pub_a).is_ok());
        assert_eq!(
            host.cfg.read().unwrap().peer_keys.get("device-b").map(String::as_str),
            Some(pub_a.as_str())
        );
        // 同为 device-b 但拿另一把私钥（冒充者）必须被拒绝。
        let err = host.verify_peer_identity("device-b", &pub_b).unwrap_err();
        assert!(err.contains("不一致"), "{err}");
        // 绑定关系已落盘。
        let disk = Config::load(&data).unwrap();
        assert_eq!(
            disk.peer_keys.get("device-b").map(String::as_str),
            Some(pub_a.as_str())
        );
        // 未授权陌生设备不会被自动写入绑定表。
        assert!(host.verify_peer_identity("stranger", &pub_b).is_ok());
        assert!(!host.cfg.read().unwrap().peer_keys.contains_key("stranger"));
        // 设备身份私钥不能通过 Web API 视图泄露。
        assert!(host.snapshot()["config"].get("device_key").is_none());
        assert!(host.snapshot()["config"].get("peer_keys").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_skips_folders_with_active_sync_session() {
        let dir = crate::testutil::test_dir("scan-skip-active");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        let folder = cfg.add_folder(shared.to_str().unwrap(), None, None).unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        assert!(host.begin_folder_session(&folder.id), "首次抢占应成功");
        std::fs::write(shared.join("new.txt"), b"new\n").unwrap();
        host.scan_changed.store(false, Ordering::Relaxed);
        assert!(!host.scan_all(), "会话占用期间扫描应跳过该文件夹");
        host.end_folder_session(&folder.id);
        assert!(host.scan_all(), "会话结束后扫描应补上变化");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_is_not_blocked_by_stalled_handshake() {
        use std::net::TcpListener;
        use std::time::Instant;
        let dir = crate::testutil::test_dir("stop-cancel-stalled");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let stall_port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let done_thread = Arc::clone(&done);
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let stalled = std::thread::spawn(move || {
            let (stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let _ = accepted_tx.send(());
            // 模拟卡死的对端：收到 hello 后既不回复也不关闭连接。
            for _ in 0..100 {
                if done_thread.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            drop(stream);
        });
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        cfg.add_folder(shared.to_str().unwrap(), None, None).unwrap();
        cfg.manual_peers
            .push(format!("127.0.0.1:{stall_port}"));
        let host = Orchestrator::new(cfg, "test", false, Some(false), 0.5).unwrap();
        host.start().unwrap();
        accepted_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("拨号器应在 3 秒内连上卡死对端");
        std::thread::sleep(Duration::from_millis(150));
        let started = Instant::now();
        host.stop();
        let elapsed = started.elapsed();
        done.store(true, Ordering::SeqCst);
        let _ = stalled.join();
        assert!(
            elapsed < Duration::from_secs(2),
            "对端握手卡死时停机不应被拖住，实际 {elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovery_keeps_folders_and_corrects_lan_source() {
        let dir = crate::testutil::test_dir("discovery-source");
        let data = dir.join("data");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let mut cfg = Config::new(data.clone());
        cfg.ensure_identity();
        cfg.add_folder(shared.to_str().unwrap(), None, None).unwrap();
        // 模拟旧版本配对把局域网地址写进了 manual_peers
        cfg.manual_peers = vec!["192.168.1.20:8788".into()];
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();

        let info = |from_discovery: bool, folders_known: bool, folders: Vec<String>| PeerInfo {
            device_id: "peer-a".into(),
            device_name: "A".into(),
            device_pub: String::new(),
            address: "192.168.1.20".into(),
            sync_port: 8788,
            folders,
            digests: HashMap::new(),
            bucket_digests: HashMap::new(),
            protocol: crate::protocol::PROTOCOL_VERSION,
            from_discovery,
            folders_known,
        };
        // 先 TCP 握手：来源被旧 manual_peers 误判为远程，但拿到共享列表
        host.note_peer(&info(false, true, vec!["f1".into()]), Some("192.168.1.20"));
        // 再收到 LS3 免密轻量发现包：不带 folders，但确实来自局域网组播
        host.note_peer(&info(true, false, Vec::new()), Some("192.168.1.20"));
        let view = host.peers_view();
        let p = view.iter().find(|x| x["device_id"] == "peer-a").unwrap();
        assert_eq!(p["remote"], false, "组播发现应纠正为局域网");
        assert_eq!(p["source"], "discovery");
        assert_eq!(
            p["folders"],
            serde_json::json!(["f1"]),
            "轻量发现包不能清空共享文件夹列表"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manual_peer_view_marks_remote_and_pair_keeps_manual_peers_clean() {
        let dir = crate::testutil::test_dir("manual-remote-view");
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut cfg = Config::new(data.clone());
        cfg.ensure_identity();
        cfg.manual_peers = vec!["10.26.0.5:8788".into()];
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let view = host.peers_view();
        let manual = view.iter().find(|x| x["device_id"] == "").unwrap();
        assert_eq!(manual["remote"], true, "手动添加的远程对端必须标远程");
        assert_eq!(manual["source"], "manual");

        host.apply_pair_secret("new-secret", "peer-b", "192.168.1.20", 8788, "B", "AABBCC")
            .unwrap();
        assert_eq!(
            host.cfg.read().unwrap().manual_peers,
            vec!["10.26.0.5:8788".to_string()],
            "配对不得把局域网地址写进手动远程列表"
        );
        assert_eq!(
            host.store.get_peer("peer-b").unwrap().unwrap().address,
            "192.168.1.20"
        );
        assert_eq!(
            host.cfg.read().unwrap().peer_keys.get("peer-b").map(String::as_str),
            Some("aabbcc"),
            "配对成功后应写入设备公钥绑定"
        );
        // 配对后立即成为可拨号的已握手对端，否则纯局域网配对后双方永远不连接。
        let view = host.peers_view();
        let peer = view.iter().find(|x| x["device_id"] == "peer-b").unwrap();
        assert_eq!(peer["paired"], true, "配对后界面应显示已配对");
        let state = host.state.lock().unwrap();
        let rt = state.peers.get("peer-b").expect("配对后应写入内存运行时");
        assert!(rt.handshake_at > 0.0, "配对后 handshake_at 必须大于 0 才会被拨号器选中");
        assert_eq!(rt.device_pub, "aabbcc");
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mark_folder_synced_clears_stale_changed_at() {
        let dir = crate::testutil::test_dir("mark-folder-synced");
        let data = dir.join("data");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let mut cfg = Config::new(data.clone());
        cfg.ensure_identity();
        cfg.add_folder(shared.to_str().unwrap(), None, None).unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let folder = host.cfg.read().unwrap().folders[0].clone();
        let now = now_secs();
        host.store
            .set_last_sync(&folder.id, Some(now - 10.0))
            .unwrap();
        {
            let mut state = host.state.lock().unwrap();
            let scan = state.scan_state.entry(folder.id.clone()).or_default();
            scan.changed_at = now - 1.0;
            scan.digest = "stale".into();
        }
        host.mark_folder_synced(&folder.id).unwrap();
        let view = host.folder_views();
        let f = view.iter().find(|x| x["id"] == folder.id).unwrap();
        assert!(f["last_sync"].as_f64().unwrap() >= now - 1.0);
        assert_eq!(
            host.state.lock().unwrap().scan_state[&folder.id].changed_at,
            0.0,
            "同步写盘造成的扫描变化必须清零，不能永远停在待同步"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_test_host(tag: &str) -> (std::path::PathBuf, std::sync::Arc<Orchestrator>) {
        let dir = crate::testutil::test_dir(tag);
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        cfg.discovery_enabled = false;
        cfg.sync_port = crate::util::free_tcp_port().unwrap() as i64;
        cfg.add_folder(dir.join("shared").to_str().unwrap(), None, None)
            .unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        (dir, host)
    }

    #[test]
    fn discovery_cannot_overwrite_known_pubkey_or_redirect_address() {
        let (dir, host) = make_test_host("pubkey-no-overwrite");
        let priv1 = crate::device_key::generate_private_hex().unwrap();
        let pub1 = crate::device_key::public_hex_from_private(&priv1).unwrap();
        let priv2 = crate::device_key::generate_private_hex().unwrap();
        let pub2 = crate::device_key::public_hex_from_private(&priv2).unwrap();
        let base = PeerInfo {
            device_id: "peer-stable".into(),
            device_name: "真设备".into(),
            device_pub: pub1.clone(),
            address: "192.168.1.50".into(),
            sync_port: 18788,
            folders: Vec::new(),
            digests: HashMap::new(),
            bucket_digests: HashMap::new(),
            protocol: crate::protocol::PROTOCOL_VERSION,
            from_discovery: true,
            folders_known: false,
        };
        host.note_peer(&base, Some("192.168.1.50"));
        // 伪造 LS3：同 device_id、不同公钥、来源 IP 不同 → 公钥与主地址都必须保持原样。
        let mut spoof = base.clone();
        spoof.device_pub = pub2.clone();
        spoof.device_name = "冒充设备".into();
        spoof.address = "192.168.1.99".into();
        host.note_peer(&spoof, Some("192.168.1.99"));
        {
            let state = host.state.lock().unwrap();
            let rt = state.peers.get("peer-stable").unwrap();
            assert_eq!(rt.device_pub, pub1, "未绑定公钥也不得被后续广播覆盖");
            assert_eq!(rt.address, "192.168.1.50", "冲突公钥广播不得改走主地址");
            assert_eq!(rt.name, "真设备");
        }
        // 无效公钥字符串也不写入运行时缓存。
        let mut bad = base.clone();
        bad.device_id = "peer-bad-pub".into();
        bad.device_pub = "not-a-valid-key".into();
        host.note_peer(&bad, Some("192.168.1.60"));
        assert!(
            host.state.lock().unwrap().peers["peer-bad-pub"].device_pub.is_empty(),
            "非法公钥不得进入 device_pub"
        );
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_snapshots_never_expose_incoming_sas_or_secret() {
        let (dir, host) = make_test_host("pair-snapshot-leak");
        {
            let mut state = host.state.lock().unwrap();
            state.pair_requests.push(crate::pairing::PairRequest {
                request_id: "req-in-1".into(),
                device_id: "peer-in".into(),
                device_name: "发起方".into(),
                secret: "top-secret-cluster-pass".into(),
                created_at: now_secs(),
                address: "127.0.0.1".into(),
                sync_port: 18788,
                device_pub: "ab".into(),
                request_hash: "hash-in".into(),
                sas: "482916".into(),
                attempts: 0,
            });
            state.sent_pair_requests.push(SentPair {
                request_id: "req-out-1".into(),
                device_id: "peer-out".into(),
                device_name: "接收方".into(),
                created_at: now_secs(),
                address: "127.0.0.1".into(),
                port: 18789,
                device_pub: "cd".into(),
                request_hash: "hash-out".into(),
                sas: "739104".into(),
            });
        }
        let snap = host.snapshot();
        let incoming = &snap["pair_requests"][0];
        assert!(incoming.get("sas").is_none(), "B 端待确认列表绝不返回 6 位答案码");
        assert!(incoming.get("secret").is_none(), "绝不返回群组口令");
        assert!(incoming.get("request_hash").is_none());
        let raw = serde_json::to_string(&snap).unwrap();
        assert!(!raw.contains("top-secret-cluster-pass"));
        // 6 位纯数字不做全 JSON 子串搜索（可能随机撞上 created_at 小数位造成 flaky），
        // 严格断言结构字段不存在即可。
        assert!(incoming.get("sas").is_none() && incoming.get("secret").is_none());
        assert_eq!(snap["sent_pair_requests"][0]["sas"], "739104");
        assert_eq!(
            snap["sent_pair_requests"][0]["port"],
            18789,
            "sent_pair_requests 必须带 port 供手动行按 IP:端口 匹配"
        );
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_pair_requests_resist_same_id_pubkey_swap() {
        let (dir, host) = make_test_host("pair-queue-swap");
        let host_id = host.cfg.read().unwrap().device_id.clone();
        let host_pub = crate::device_key::public_hex_from_private(&host.cfg.read().unwrap().device_key).unwrap();
        let make_attacker_session = |id: &str| {
            let mut s = host.session_config();
            s.device_id = id.to_string();
            s.device_name = "同名设备".into();
            s.device_key = crate::device_key::generate_private_hex().unwrap();
            s
        };
        let s1 = make_attacker_session("same-victim-id");
        let s2 = make_attacker_session("same-victim-id");
        let f1 = pairing::build_request(&s1, &host_id, &host_pub, "secret-pass-1").unwrap();
        let f2 = pairing::build_request(&s2, &host_id, &host_pub, "secret-pass-2").unwrap();
        assert!(host.on_pair_request(&f1, "127.0.0.1"), "首个合法签名请求应入队");
        assert!(
            !host.on_pair_request(&f2, "127.0.0.1"),
            "同 device_id 换公钥的并发请求必须被拒绝，不能顶掉第一张卡片"
        );
        // 同一公钥的新请求（如发起方重启重试）原位替换，不挤占队列名额。
        let f1_new = pairing::build_request(&s1, &host_id, &host_pub, "secret-pass-1").unwrap();
        assert!(host.on_pair_request(&f1_new, "127.0.0.1"));
        {
            let state = host.state.lock().unwrap();
            assert_eq!(state.pair_requests.len(), 1);
            assert_eq!(
                state.pair_requests[0].request_id,
                get_str(&f1_new, "request_id")
            );
            assert_ne!(state.pair_requests[0].device_pub, "");
        }
        // 旧 request_id 重放必须被拒绝。
        assert!(!host.on_pair_request(&f1, "127.0.0.1"), "重放旧请求编号应拒绝");
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_accept_uses_sent_pubkey_and_reject_requires_signature() {
        let (dir, host) = make_test_host("pair-toctou-and-forgery");
        let local_id = host.cfg.read().unwrap().device_id.clone();
        let a_secret = host.cfg.read().unwrap().cluster_secret.clone();

        let b_priv = crate::device_key::generate_private_hex().unwrap();
        let b_pub = crate::device_key::public_hex_from_private(&b_priv).unwrap();
        let c_priv = crate::device_key::generate_private_hex().unwrap();
        let c_pub = crate::device_key::public_hex_from_private(&c_priv).unwrap();
        let att_priv = crate::device_key::generate_private_hex().unwrap();
        let att_pub = crate::device_key::public_hex_from_private(&att_priv).unwrap();

        let mut b_sess = host.session_config();
        b_sess.device_id = "peer-b-real".into();
        b_sess.device_key = b_priv.clone();
        let mut c_sess = host.session_config();
        c_sess.device_id = "peer-c-real".into();
        c_sess.device_key = c_priv.clone();
        let mut att_sess = host.session_config();
        att_sess.device_id = "peer-c-real".into();
        att_sess.device_key = att_priv.clone();

        // 场景 1：B→A 的请求以 b_pub 发起；随后 state.peers 里的公钥被污染成攻击者 att_pub。
        let req_b = pairing::build_request(&host.session_config(), "peer-b-real", &b_pub, &a_secret).unwrap();
        let rid_b = get_str(&req_b, "request_id");
        let rh_b = pairing::request_hash(&req_b);
        {
            let mut state = host.state.lock().unwrap();
            state.sent_pair_requests.push(SentPair {
                request_id: rid_b.clone(),
                device_id: "peer-b-real".into(),
                device_name: "B".into(),
                created_at: now_secs(),
                address: "127.0.0.1".into(),
                port: 18788,
                device_pub: b_pub.clone(),
                request_hash: rh_b.clone(),
                sas: pairing::sas_from_hash(&rh_b),
            });
            state.peers.insert(
                "peer-b-real".into(),
                PeerRuntime {
                    device_id: "peer-b-real".into(),
                    name: "B".into(),
                    device_pub: att_pub.clone(),
                    address: "127.0.0.1".into(),
                    port: 18788,
                    address_source: AddrSource::Discovery,
                    alt_address: String::new(),
                    alt_port: 0,
                    alt_source: AddrSource::Discovery,
                    folders: Vec::new(),
                    last_seen: now_secs(),
                    connected_at: 0.0,
                    handshake_at: 0.0,
                    protocol: crate::protocol::PROTOCOL_VERSION,
                },
            );
        }
        let accept_b = pairing::build_accept(&b_sess, &rid_b, &rh_b, &local_id).unwrap();
        assert!(
            host.on_pair_accept(&accept_b, "127.0.0.1"),
            "真 B 用真私钥回签必须成功（不能被 state.peers 里被污染的公钥带偏）"
        );
        assert_eq!(
            host.cfg.read().unwrap().peer_keys.get("peer-b-real").map(String::as_str),
            Some(b_pub.as_str()),
            "钉扎的必须是真 B 的公钥而不是被污染的内存公钥"
        );
        assert_eq!(
            host.cfg.read().unwrap().cluster_secret,
            a_secret,
            "A 发起配对后自身群组口令必须保持不变"
        );

        // 场景 2：攻击者用自己的私钥签确认帧（含 `pub`=att_pub），不得通过 `sent.device_pub` 校验，
        // 且不得把合法待确认请求删掉。
        let req_c = pairing::build_request(&host.session_config(), "peer-c-real", &c_pub, &a_secret).unwrap();
        let rid_c = get_str(&req_c, "request_id");
        let rh_c = pairing::request_hash(&req_c);
        host.state.lock().unwrap().sent_pair_requests.push(SentPair {
            request_id: rid_c.clone(),
            device_id: "peer-c-real".into(),
            device_name: "C".into(),
            created_at: now_secs(),
            address: "127.0.0.1".into(),
            port: 18789,
            device_pub: c_pub.clone(),
            request_hash: rh_c.clone(),
            sas: pairing::sas_from_hash(&rh_c),
        });
        let forged_accept = pairing::build_accept(&att_sess, &rid_c, &rh_c, &local_id).unwrap();
        assert!(
            !host.on_pair_accept(&forged_accept, "127.0.0.1"),
            "攻击者公钥不在 sent 快照里，确认帧必须验签失败"
        );
        assert!(!host.cfg.read().unwrap().peer_keys.contains_key("peer-c-real"));
        assert!(
            host.state.lock().unwrap().sent_pair_requests.iter().any(|r| r.request_id == rid_c),
            "伪造确认失败不得删除合法待确认请求"
        );

        // 场景 3：无签名/攻击者签名的 pair_reject 不能清等待；真 C 签名的拒绝帧才生效。
        let bare_rej = json!({"type": pairing::PAIR_REJECT, "request_id": rid_c});
        assert!(!host.on_pair_reject(&bare_rej, "127.0.0.1"));
        let attacker_rej = pairing::build_reject(&att_sess, &rid_c, &rh_c, &local_id, "假拒绝").unwrap();
        assert!(
            !host.on_pair_reject(&attacker_rej, "127.0.0.1"),
            "攻击者私钥签的拒绝帧同样必须拒绝"
        );
        assert!(host.state.lock().unwrap().sent_pair_requests.iter().any(|r| r.request_id == rid_c));
        let real_rej = pairing::build_reject(&c_sess, &rid_c, &rh_c, &local_id, "对方未同意配对").unwrap();
        assert!(host.on_pair_reject(&real_rej, "127.0.0.1"), "真 C 私钥签名的拒绝帧生效");
        assert!(!host.state.lock().unwrap().sent_pair_requests.iter().any(|r| r.request_id == rid_c));

        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn new_test_host(name: &str) -> (PathBuf, Arc<Orchestrator>) {
        let dir = crate::testutil::test_dir(name);
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut cfg = Config::new(data.clone());
        cfg.ensure_identity();
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        (dir, host)
    }

    #[test]
    fn expired_sent_pair_is_ignored_and_pruned() {
        let (dir, host) = new_test_host("sent-pair-ttl");
        let old_id = "expired-req-1".to_string();
        host.state.lock().unwrap().sent_pair_requests.push(SentPair {
            request_id: old_id.clone(),
            device_id: "peer-old".into(),
            device_name: "旧对端".into(),
            created_at: now_secs() - pairing::PAIR_REQUEST_TTL - 60.0,
            address: "127.0.0.1".into(),
            port: 18788,
            device_pub: "ab".repeat(32),
            request_hash: "00".repeat(32),
            sas: "123456".into(),
        });
        // 视图已隐藏过期请求；状态消费同样必须忽略并清理它。
        let frame = json!({"type": pairing::PAIR_REJECT, "request_id": old_id});
        assert!(!host.on_pair_reject(&frame, "127.0.0.1"));
        assert!(host.state.lock().unwrap().sent_pair_requests.is_empty(), "过期条目应被顺手清掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_inflight_guard_blocks_duplicate_and_releases() {
        let (dir, host) = new_test_host("pair-inflight");
        let state = &host.state;
        assert!(state.lock().unwrap().pair_inflight.insert("req-x".to_string()));
        assert!(
            !state.lock().unwrap().pair_inflight.insert("req-x".to_string()),
            "同一 request_id 已在确认中时第二次占位必须失败"
        );
        // 模拟第一条路径提前返回 Err：守卫 Drop 释放占位，后续重试仍可占位。
        {
            let _g1 = PairInflightGuard { state, id: "req-x".to_string() };
        }
        assert!(state.lock().unwrap().pair_inflight.is_empty(), "守卫释放必须移除占位");
        assert!(state.lock().unwrap().pair_inflight.insert("req-x".to_string()), "失败后允许重试");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(windows)]
    fn apply_pair_secret_rolls_back_secret_and_key_together_on_save_failure() {
        let (dir, host) = new_test_host("pair-atomic-rollback");
        let old_secret = host.cfg.read().unwrap().cluster_secret.clone();
        let path = host.cfg.read().unwrap().config_path();
        let mut perm = std::fs::metadata(&path).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&path, perm).unwrap();

        let res = host.apply_pair_secret("brand-new-secret", "peer-new", "127.0.0.1", 18788, "新设备", "AABBCC");
        // 恢复权限便于清理（无论断言是否触发）。
        let mut perm2 = std::fs::metadata(&path).unwrap().permissions();
        perm2.set_readonly(false);
        let _ = std::fs::set_permissions(&path, perm2);

        assert!(res.is_err(), "config.json 只读导致保存失败时必须返回 Err");
        let cfg = host.cfg.read().unwrap();
        assert_eq!(cfg.cluster_secret, old_secret, "保存失败必须回滚内存 cluster_secret");
        assert!(!cfg.peer_keys.contains_key("peer-new"), "保存失败必须回滚内存 peer_keys");
        drop(cfg);
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_manual_peer_clears_alt_address_and_portless_entry() {
        let (dir, host) = new_test_host("remove-manual-alt");
        {
            let mut cfg = host.cfg.write().unwrap();
            cfg.sync_port = 8788;
            cfg.manual_peers = vec!["10.26.0.5:8788".to_string()];
            cfg.save().unwrap();
        }
        {
            let mut state = host.state.lock().unwrap();
            state.peers.insert("p1".to_string(), PeerRuntime {
                device_id: "p1".into(),
                name: "混合对端".into(),
                device_pub: String::new(),
                address: "192.168.1.20".into(),
                port: 8788,
                address_source: AddrSource::Discovery,
                alt_address: "10.26.0.5".into(),
                alt_port: 8788,
                alt_source: AddrSource::Manual,
                folders: Vec::new(),
                last_seen: now_secs(),
                connected_at: 0.0,
                handshake_at: now_secs(),
                protocol: crate::protocol::PROTOCOL_VERSION,
            });
        }
        // 用户不带端口删除手动地址，也要清掉库存带端口的 manual_peers 与 rt.alt_address。
        let peers = host.remove_manual_peer("10.26.0.5").unwrap();
        assert!(peers.is_empty(), "manual_peers 中对应条目必须被移除：{peers:?}");
        let state = host.state.lock().unwrap();
        let rt = state.peers.get("p1").expect("手动备用地址移除不应误删整个对端");
        assert_eq!(rt.alt_address, "");
        assert_eq!(rt.address, "192.168.1.20");
        drop(state);
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn fix_ls2_encrypted_discovery_updates_folders_without_conflict() {
        let (dir, host) = new_test_host("fix-ls2");
        let priv1 = crate::device_key::generate_private_hex().unwrap();
        let pub1 = crate::device_key::public_hex_from_private(&priv1).unwrap();
        host.cfg.write().unwrap().peer_keys.insert("peer-ls2-ok".into(), pub1.clone());
        let peer = "peer-ls2-ok";
        host.note_peer(&PeerInfo {
            device_id: peer.into(), device_name: "旧名字".into(), device_pub: pub1.clone(),
            address: "192.168.1.10".into(), sync_port: 18788, folders: vec!["f1".into()],
            digests: HashMap::new(), bucket_digests: HashMap::new(),
            protocol: crate::protocol::PROTOCOL_VERSION, from_discovery: true, folders_known: false,
        }, Some("192.168.1.10"));
        host.state.lock().unwrap().peers.get_mut(peer).unwrap().folders = vec!["f1".into()];

        host.note_peer(&PeerInfo {
            device_id: peer.into(), device_name: "新名字".into(), device_pub: String::new(),
            address: "192.168.1.11".into(), sync_port: 18790, folders: vec!["f2-new".into()],
            digests: HashMap::new(), bucket_digests: HashMap::new(),
            protocol: crate::protocol::PROTOCOL_VERSION, from_discovery: true, folders_known: true,
        }, Some("192.168.1.11"));
        {
            let st = host.state.lock().unwrap();
            let rt = st.peers.get(peer).unwrap();
            assert_eq!(rt.folders, vec!["f2-new".to_string()], "LS2 携带的 folders 更新必须生效");
            assert_eq!(rt.name, "新名字");
            assert_eq!(rt.device_pub, pub1, "LS2 不含 pub 不得把已绑定公钥清空或覆盖");
        }
        // 对照：LS3 明文缺公钥包仍受防护拦截。
        host.note_peer(&PeerInfo {
            device_id: peer.into(), device_name: "攻击者改名".into(), device_pub: String::new(),
            address: "192.168.1.99".into(), sync_port: 9999, folders: Vec::new(),
            digests: HashMap::new(), bucket_digests: HashMap::new(),
            protocol: crate::protocol::PROTOCOL_VERSION, from_discovery: true, folders_known: false,
        }, Some("192.168.1.99"));
        {
            let st = host.state.lock().unwrap();
            let rt = st.peers.get(peer).unwrap();
            assert_eq!(rt.name, "新名字", "LS3 明文缺公钥包不得改写已记录设备名称");
            assert_eq!(rt.port, 18790, "LS3 明文缺公钥包不得改写端口");
        }
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fix_pair_inflight_blocks_reject_and_wrong_code_during_inflight() {
        let (dir, host) = new_test_host("fix-inflight");
        let mk = |req_id: &str, attempts: u32| {
            let port = crate::util::free_tcp_port().unwrap() as i64;
            pairing::PairRequest {
                request_id: req_id.into(), device_id: "peer-x".into(), device_name: "X".into(),
                secret: "s".into(), created_at: now_secs(), address: "127.0.0.1".into(),
                sync_port: port, device_pub: "ab".repeat(32), request_hash: "00".repeat(32),
                sas: "123456".into(), attempts,
            }
        };
        host.state.lock().unwrap().pair_requests.push(mk("in-r1", 0));
        host.state.lock().unwrap().pair_inflight.insert("in-r1".into());
        assert!(host.reject_pair("in-r1").is_err(), "在途确认期间忽略必须拒绝");
        assert!(host.state.lock().unwrap().pair_requests.iter().any(|r| r.request_id == "in-r1"));
        assert!(host.accept_pair("in-r1", "123456").is_err());
        assert!(host.state.lock().unwrap().pair_requests.iter().any(|r| r.request_id == "in-r1"));
        host.state.lock().unwrap().pair_requests.push(mk("in-r2", pairing::PAIR_CODE_MAX_ATTEMPTS - 1));
        host.state.lock().unwrap().pair_inflight.insert("in-r2".into());
        assert!(host.accept_pair("in-r2", "000000").is_err());
        {
            let st = host.state.lock().unwrap();
            let r = st.pair_requests.iter().find(|r| r.request_id == "in-r2").unwrap();
            assert_eq!(r.attempts, pairing::PAIR_CODE_MAX_ATTEMPTS - 1, "在途期间错码不得累加作废");
        }
        host.state.lock().unwrap().pair_inflight.remove("in-r1");
        assert!(host.reject_pair("in-r1").is_ok(), "确认结束释放后正常忽略应恢复可用");
        assert!(!host.state.lock().unwrap().pair_requests.iter().any(|r| r.request_id == "in-r1"));
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

}

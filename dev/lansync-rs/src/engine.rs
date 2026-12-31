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
use std::io::{Read, Seek, SeekFrom};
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
use crate::pool::WorkerPool;
use crate::protocol::{
    get_bool, get_i64, get_str, get_string_list, Frame, FrameReader, FrameWriter, PeerInfo,
};
use crate::progress::ItemManager;
use crate::scanner::ScanResult;
use crate::store::Store;
use crate::transfer::{quarantine_existing, AtomicWriter};
use crate::trash::Trash;
use crate::util::{case_collision, prune_conflicts, safe_join, now_ns};

pub const MANIFEST_PAGE: usize = 1500;
pub const CONFLICT_WINDOW_NS: i64 = 2 * 1024 * 1024 * 1024; // 2 秒
pub const CLOCK_SKEW_NS: i64 = 300 * 1024 * 1024 * 1024; // 5 分钟
/// 用户恢复文件后的保护窗口：这段时间内拒绝对端基于旧墓碑的删除请求，
/// 直到对端收到文件并清掉自己的墓碑。
pub const REVIVED_WINDOW_NS: i64 = 600 * 1024 * 1024 * 1024; // 10 分钟

/// 续传协商（块哈希/块计划）等待时长：固定 60 秒在大文件/慢盘上必然超时，
/// 按 10MiB/s 的保守下限随文件大小放宽，最长 15 分钟。
fn resume_timeout_for_size(size: i64) -> Duration {
    let extra = (size.max(0) as u64) / (10 * 1024 * 1024);
    Duration::from_secs(60u64.saturating_add(extra).min(900))
}

/// 大文件整文件接收/收尾组装确认超时：固定 180s/900s 在慢盘大文件（复制+全量哈希+fsync）
/// 上会误杀健康传输。按 2MiB/s 保守吞吐随文件大小放宽，保底 base_secs、封顶 1 小时。
fn finalize_timeout_for_size(size: i64, base_secs: u64) -> Duration {
    let extra = (size.max(0) as u64) / (2 * 1024 * 1024);
    Duration::from_secs(base_secs.max(extra.saturating_add(120)).min(3600))
}

/// 路径是否命中本轮扫描的排除集合（含被忽略/超限/符号链接目录的子路径）。
fn is_excluded_tree(excluded: &std::collections::HashSet<String>, path: &str) -> bool {
    if excluded.contains(path) {
        return true;
    }
    excluded.iter().any(|ex| {
        path.strip_prefix(ex.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// `pull` 在正式收流前的清理守卫：任何提前 return 都清掉已注册的本地 waiter；
/// 若已收到对端 `pull_plan`（对端已注册 `pullneed` waiter 正阻塞等 `pull_need`），
/// 还通知对端取消本次块请求，避免对端 worker 被白白挂起最长十几分钟。
struct PullSetupGuard<'a> {
    session: &'a SyncSession,
    sid: u32,
    cancel_remote: bool,
}

impl Drop for PullSetupGuard<'_> {
    fn drop(&mut self) {
        {
            let mut waiters = self.session.waiters.lock().unwrap();
            for kind in ["meta", "plan", "pull_done"] {
                waiters.remove(&format!("{kind}:{}", self.sid));
            }
        }
        if self.cancel_remote {
            let _ = self.session.send_json(
                &json!({"type": "pull_need", "sid": self.sid, "cancel": true}),
                false,
            );
        }
    }
}

/// 对端以“本机忽略/超限”拒绝推送后的抑制时长：期间本地文件 hash 未变就不再
/// 重复推送（避免两端规则不对称时 5 秒一轮的 push→拒绝→WARNING 死循环）。
const PUSH_SKIP_RETRY_SECS: f64 = 3600.0;

/// 对端在 push_open 阶段以本地忽略/超限规则拒绝该路径的提示。
fn peer_push_skip_reason(error: &str) -> Option<&str> {
    let trimmed = error.trim();
    if trimmed.contains("本机忽略该路径") {
        Some(trimmed)
    } else {
        None
    }
}

/// 进度条目守卫：持有点在函数返回（含 `?` 提前返回）时仍处于活动状态则标记失败。
struct ItemGuard<'a> {
    items: &'a ItemManager,
    key: String,
    armed: bool,
}

impl<'a> ItemGuard<'a> {
    fn new(items: &'a ItemManager, key: &str) -> Self {
        Self {
            items,
            key: key.to_string(),
            armed: true,
        }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ItemGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.items.fail_if_active(&self.key, "传输中断");
        }
    }
}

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
    /// 该文件是删除后重新出现的（用户恢复）；推送成功后要开启复活保护。
    pub revived: bool,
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
            "revived": self.revived,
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
    /// 本机设备身份私钥（用于握手 transcript 签名）。
    pub device_key: String,
    pub cluster_secret: String,
    pub chunk_size: usize,
    pub max_concurrency: usize,
    pub max_conflicts: i64,
    pub sync_port: i64,
    pub multicast_group: String,
    pub multicast_port: i64,
    pub folders: Vec<FolderConfig>,
    /// 本机数据目录：断点续传文件保存在 `<data_dir>/tmp/resume`。
    pub data_dir: std::path::PathBuf,
}

/// 引擎与编排器之间的接口，保持会话逻辑可独立测试。
pub trait SyncHost: Send + Sync {
    fn session_config(&self) -> SessionConfig;
    fn store(&self) -> &Store;
    fn items(&self) -> &ItemManager;
    fn bus(&self) -> &crate::progress::EventBus;
    fn trash(&self) -> &Trash;
    fn ensure_manifest(&self, folder: &FolderConfig) -> Result<ScanResult>;
    /// 一轮同步成功结束后记录最近同步时间，并把本机扫描摘要刷新到同步后的磁盘状态。
    /// 否则会话结束后的补扫会把「同步写盘」误判成「本机有新改动」，让界面一直停在「待同步」。
    fn mark_folder_synced(&self, folder_id: &str) -> Result<()>;
    /// 仅刷新握手成功时间（用于方向裁决被丢弃的反向连接，使两侧在线状态对称）。
    fn note_peer_connected(&self, device_id: &str);
    /// 文件夹状态摘要（文件台账 + 墓碑 + 目录存在性）：握手时交换，
    /// 相同则跳过整轮清单交换。
    fn folder_digest(&self, folder_id: &str) -> Result<String>;
    /// v5：分桶状态摘要（桶号 → 摘要），用于只拉取变化桶的清单。
    fn bucket_digests(&self, folder_id: &str) -> Result<HashMap<String, String>>;
    /// 会话直接改动台账（如应用远端删除）后让扫描摘要缓存失效，
    /// 保证文件被立刻放回时下一次扫描会重新落库。
    fn invalidate_scan_digest(&self, folder_id: &str);
    fn matcher_for(&self, folder: &FolderConfig) -> crate::ignore::IgnoreMatcher;
    fn pending_deletions(&self, folder_id: &str) -> HashSet<String>;
    fn peer_allowed(&self, folder: &FolderConfig, device_id: &str) -> bool;
    /// 登记活跃连接（停机时统一 shutdown），返回的守卫在会话结束时注销。
    fn register_connection(
        &self,
        stream: &std::net::TcpStream,
    ) -> Option<crate::conn::ConnectionGuard>;
    /// 校验/绑定设备身份公钥（防用 cluster_secret 冒充已授权的 device_id）。
    fn verify_peer_identity(&self, device_id: &str, device_pub: &str) -> Result<(), String>;
    /// 只读核对已钉扎公钥（不触发 TOFU 写入绑定表）：供方向分流即将丢弃的反向连接
    /// 在 `note_peer`/`note_peer_connected` 前确认没有冒充已授权设备。
    fn check_pinned_identity(&self, device_id: &str, device_pub: &str) -> Result<(), String> {
        self.verify_peer_identity(device_id, device_pub)
    }
    /// 该文件夹是否正被同步会话占用（扫描线程据此跳过，避免与同步并发写台账）。
    fn folder_session_active(&self, folder_id: &str) -> bool;
    fn accept_peer(&self, peer: &PeerInfo, address: &str) -> bool;
    fn note_peer(&self, peer: &PeerInfo, address: Option<&str>);
    fn begin_session(&self, device_id: &str) -> bool;
    fn end_session(&self, device_id: &str);
    /// 抢占某个文件夹的同步会话权。多对端同时同步时，只有抢到的一方
    /// 执行动作，另一方跳过本轮，避免两边基于过期快照各写一遍。
    fn begin_folder_session(&self, folder_id: &str) -> bool;
    fn end_folder_session(&self, folder_id: &str);
    /// 收集要发给该对端的共享邀请/通知（协议 v4）。
    fn share_messages_for(&self, peer: &PeerInfo) -> Vec<Value>;
    /// 发送成功后清除该对端的待发通知。
    fn clear_share_notices(&self, peer_id: &str);
    /// 只清除本次会话已发送的那几条通知，避免发送期间新增通知被误删。
    fn clear_share_notices_sent(&self, peer_id: &str, messages: &[Value]);
    fn on_share_offer(&self, folder_id: &str, name: &str, device_id: &str, device_name: &str);
    fn on_share_accept(&self, folder_id: &str, device_id: &str);
    fn on_share_reject(&self, folder_id: &str, device_id: &str);
    fn on_share_revoke(&self, folder_id: &str, device_id: &str);
    /// 旧协议对端不支持邀请流程：把待接受直接视为已接受。
    fn promote_pending_peer(&self, peer: &PeerInfo);
    fn after_session(&self, peer: &PeerInfo, stats: &SessionStats);
    fn log(&self, level: &str, message: &str);
    fn set_sync_port(&self, port: i64);
    fn dial_candidates(&self) -> Vec<(String, i64, Option<String>)>;
    fn note_peer_error(&self, key: &str, message: &str);
    /// 收到免密配对请求（已由服务端按帧类型分流）：验签并解密后暂存待用户确认。
    fn on_pair_request(&self, frame: &Value, address: &str) -> bool;
    /// 收到配对确认帧：验签后把协商出的配对码写入配置。
    fn on_pair_accept(&self, frame: &Value, address: &str) -> bool;
    /// 收到对方「忽略」配对请求的回执：验签通过后才清理等待中的请求并返回 true。
    fn on_pair_reject(&self, frame: &Value, address: &str) -> bool;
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
    decide_with_recovered(
        local,
        remote,
        local_tombs,
        remote_tombs,
        base,
        now_ns,
        suppress_pull,
        suppress_push,
        &HashSet::new(),
        &HashSet::new(),
    )
}

/// `recovered`：磁盘上有、台账里没有的路径（删除后重新出现，如用户从回收区
/// 恢复）。这些路径不会被对端墓碑要求再次删除，而是作为新版本推回去。
/// `remote_unseen`：对端清单里声明“本地台账没有”的路径，同样视为对端
/// 重新出现的文件，本机应拉取而不是继续传播删除。
pub fn decide_with_recovered(
    local: &HashMap<String, EntryView>,
    remote: &HashMap<String, EntryView>,
    local_tombs: &HashMap<String, (i64, String)>,
    remote_tombs: &HashMap<String, (i64, String)>,
    base: &BTreeMap<String, String>,
    now_ns: i64,
    suppress_pull: &HashSet<String>,
    suppress_push: &HashSet<String>,
    recovered: &HashSet<String>,
    remote_unseen: &HashSet<String>,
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
                        ..Default::default()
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
                        ..Default::default()
                    });
                }
            }
            (Some(l), None) => {
                if let Some((_, tomb_hash)) = remote_tombs.get(path) {
                    // 本地文件在删除之后重新出现（用户从回收区恢复、或手动放回）：
                    // 用户意图优先，推给对端并让其清掉旧墓碑，不能再次删除。
                    let recovered_here = recovered.contains(path);
                    let unchanged = !recovered_here
                        && (&l.hash == tomb_hash
                            || b.is_some_and(|base_hash| &l.hash == base_hash));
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
                            conflict: !recovered_here,
                            revived: recovered_here,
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
                if let Some((deleted_at, tomb_hash)) = local_tombs.get(path) {
                    // 远端文件是恢复/重新写入的新版本（时间更新，或对端清单
                    // 明确标注“台账里没有”）：接受它并清掉本机墓碑；
                    // 只有真正的旧内容才继续传播删除。
                    let same_content = &r.hash == tomb_hash
                        || b.is_some_and(|base_hash| &r.hash == base_hash);
                    let revived_remote = remote_unseen.contains(path)
                        || r.mtime_ns > *deleted_at + CONFLICT_WINDOW_NS;
                    let unchanged = same_content && !revived_remote;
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

/// 对端请求删除依据的是“恢复之前的旧墓碑”吗？
/// 没有 deleted_at 的旧对端按旧指令处理（保护优先）。
fn stale_delete_request(request_deleted_at: Option<i64>, revived_at: i64) -> bool {
    // 恢复之后对端重新发起的删除（deleted_at 晚于 revived_at）必须照常生效；
    // 若在这里加 CLOCK_SKEW_NS 容差，恢复后 5 分钟内的正常删除都会被误判成旧请求。
    request_deleted_at.map_or(true, |deleted_at| deleted_at <= revived_at)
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

/// 目录裁决（协议 v2）。
///
/// 目录没有内容，用「墓碑 + 只删空目录」保证安全：
/// - 双方都有 → 不动；
/// - 远端有、本地没有：本机有该目录的墓碑（本机删过）→ 对端目录若比墓碑
///   更新则视为“重建后应当保留”，否则请求对端删除；无墓碑 → 建本地空目录；
/// - 本地有、远端没有：远端有墓碑 → 本机尝试删空目录（非空则保留，文件
///   同步会把内容推回去）；无墓碑 → 请求对端创建；
/// - 删除动作永远只调用非递归 remove_dir，非空目录无论哪一侧都不会被删。
///
/// 返回顺序：先建（浅→深），后删（深→浅），保证执行时父目录可用。
pub fn decide_dirs(
    local_dirs: &BTreeMap<String, i64>,
    remote_dirs: &BTreeMap<String, i64>,
    local_tombs: &HashMap<String, i64>,
    remote_tombs: &HashMap<String, i64>,
    suppress_pull: &HashSet<String>,
    suppress_push: &HashSet<String>,
) -> Vec<Action> {
    let mut actions = Vec::new();
    let mut paths: BTreeSet<&String> = local_dirs.keys().collect();
    paths.extend(remote_dirs.keys());
    for path in paths {
        let local = local_dirs.get(path);
        let remote = remote_dirs.get(path);
        match (local, remote) {
            (Some(_), Some(_)) => {}
            (None, Some(remote_mtime)) => {
                if let Some(tomb) = local_tombs.get(path) {
                    // 对端目录明显晚于本机墓碑 → 对端删除后又重建，保留对端版本。
                    // 这是跨主机时间戳比较：墓碑由本机打上（含删除后的第二次扫描
                    // 时间），对端目录 mtime 来自对端时钟，必须按 CLOCK_SKEW_NS
                    // 的允许对时误差比较，不能用 2 秒的冲突窗口。
                    if *remote_mtime > tomb.saturating_add(CLOCK_SKEW_NS) {
                        actions.push(Action {
                            op: "mkdir_local".into(),
                            path: path.clone(),
                            ..Default::default()
                        });
                    } else {
                        actions.push(Action {
                            op: "rmdir_remote".into(),
                            path: path.clone(),
                            ..Default::default()
                        });
                    }
                } else if !blocked(path, suppress_pull) {
                    actions.push(Action {
                        op: "mkdir_local".into(),
                        path: path.clone(),
                        ..Default::default()
                    });
                }
            }
            (Some(local_mtime), None) => {
                if let Some(tomb) = remote_tombs.get(path) {
                    // 本地目录明显晚于墓碑 → 用户删除后又重建，保留并推回对端。
                    // 否则尝试删空目录（执行层非递归 remove_dir，非空自动保留）。
                    // 同上是跨主机 mtime 比较，按 CLOCK_SKEW_NS 容忍对时误差。
                    if *local_mtime > tomb.saturating_add(CLOCK_SKEW_NS) {
                        actions.push(Action {
                            op: "mkdir_remote".into(),
                            path: path.clone(),
                            ..Default::default()
                        });
                    } else {
                        actions.push(Action {
                            op: "rmdir_local".into(),
                            path: path.clone(),
                            ..Default::default()
                        });
                    }
                } else if !blocked(path, suppress_push) {
                    actions.push(Action {
                        op: "mkdir_remote".into(),
                        path: path.clone(),
                        ..Default::default()
                    });
                }
            }
            (None, None) => {}
        }
    }
    // 先建（浅→深），后删（深→浅）。
    actions.sort_by(|a, b| {
        let depth = |p: &str| p.matches('/').count();
        let create = |op: &str| op.starts_with("mkdir");
        match (create(&a.op), create(&b.op)) {
            (true, true) => depth(&a.path).cmp(&depth(&b.path)),
            (false, false) => depth(&b.path).cmp(&depth(&a.path)),
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
        }
    });
    actions
}

enum WaiterMsg {
    Value(Value),
    Error(String),
}

enum SinkMode {
    Atomic {
        writer: AtomicWriter,
        hasher: Hasher,
    },
    Resume(crate::resume::PartialFile),
}

struct PullSink {
    mode: SinkMode,
    /// 进度字节（包含本地已复用的断点块）。
    received: i64,
    /// 本次会话线路收到字节。
    net_received: i64,
    item_key: String,
}

impl PullSink {
    fn feed(&mut self, data: &[u8]) -> std::io::Result<i64> {
        match &mut self.mode {
            SinkMode::Atomic { writer, hasher } => {
                writer.write(data)?;
                Update::update(hasher, data);
            }
            SinkMode::Resume(partial) => partial.write_chunk(data)?,
        }
        self.received += data.len() as i64;
        self.net_received += data.len() as i64;
        Ok(self.received)
    }

    /// 连接关闭：原子写临时文件删除，断点文件保留供下次续传。
    fn keep_partial(&mut self) {
        match &mut self.mode {
            SinkMode::Atomic { writer, .. } => writer.abort(),
            SinkMode::Resume(partial) => partial.keep(),
        }
    }
}

enum PushMode {
    Atomic {
        writer: AtomicWriter,
        hasher: Hasher,
    },
    Resume(crate::resume::PartialFile),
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
    mode: PushMode,
    /// 进度字节（包含本地已复用的断点块）。
    received: i64,
    /// 本地复用的断点字节数：统计网络接收量时要扣掉。
    base_received: i64,
    item_key: String,
}

impl IncomingPush {
    fn feed(&mut self, data: &[u8]) -> std::io::Result<i64> {
        match &mut self.mode {
            PushMode::Atomic { writer, hasher } => {
                writer.write(data)?;
                Update::update(hasher, data);
            }
            PushMode::Resume(partial) => partial.write_chunk(data)?,
        }
        self.received += data.len() as i64;
        Ok(self.received)
    }

    /// 连接中断/收尾：原子临时文件丢弃，断点文件保留。
    fn abort(&mut self) {
        match &mut self.mode {
            PushMode::Atomic { writer, .. } => writer.abort(),
            PushMode::Resume(partial) => partial.keep(),
        }
    }

    /// 返回 (ok, error, conflict_path)。
    fn finalize(self) -> (bool, String, Option<String>) {
        let Self {
            dest,
            root,
            expected_size,
            expected_hash,
            mtime_ns,
            conflict,
            device_name,
            expected_local_hash,
            mode,
            received,
            ..
        } = self;
        if received != expected_size {
            match mode {
                PushMode::Atomic { mut writer, .. } => writer.abort(),
                PushMode::Resume(mut partial) => partial.keep(),
            }
            return (
                false,
                format!("size mismatch {received}/{expected_size}"),
                None,
            );
        }
        let mut pending_partial: Option<crate::resume::PartialFile> = None;
        let mut writer = match mode {
            PushMode::Atomic { mut writer, hasher } => {
                let digest = hex::encode(hasher.finalize());
                if digest != expected_hash {
                    writer.abort();
                    return (false, "hash mismatch".to_string(), None);
                }
                writer
            }
            PushMode::Resume(mut partial) => {
                if !partial.is_complete() {
                    partial.keep();
                    return (false, "断点块未收齐".to_string(), None);
                }
                let mut writer = match AtomicWriter::new(&dest) {
                    Ok(writer) => writer,
                    Err(err) => {
                        partial.keep();
                        return (false, err.to_string(), None);
                    }
                };
                if let Err(err) = partial.copy_into(&mut writer) {
                    writer.abort();
                    let detail = err.to_string();
                    if detail.contains("哈希校验失败") {
                        partial.discard();
                        return (false, "hash mismatch".to_string(), None);
                    }
                    partial.keep();
                    return (false, detail, None);
                }
                pending_partial = Some(partial);
                writer
            }
        };
        let mut conflict_rel = None;
        let mut needs_conflict = conflict;
        if let Some(collision) = case_collision(&dest) {
            writer.abort();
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
        if !needs_conflict && dest.exists() {
            let actual = hash_file_blocking(&dest).ok();
            if actual.is_none()
                || expected_local_hash.is_empty()
                || actual.as_deref() != Some(expected_local_hash.as_str())
            {
                needs_conflict = true;
            }
        }
        if needs_conflict {
            match quarantine_existing(&dest, &root, &device_name) {
                Ok(path) => conflict_rel = path,
                Err(err) => {
                    writer.abort();
                    return (false, err, None);
                }
            }
        }
        if let Err(err) = writer.commit(Some(mtime_ns)) {
            return (false, err.to_string(), conflict_rel);
        }
        if let Some(mut partial) = pending_partial {
            partial.discard();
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

/// 会话期间占住文件夹的 RAII 守卫：任何返回路径（含出错）都会释放。
struct FolderSessionGuard<'a> {
    host: &'a dyn SyncHost,
    folder_id: &'a str,
}

impl Drop for FolderSessionGuard<'_> {
    fn drop(&mut self) {
        self.host.end_folder_session(self.folder_id);
    }
}

pub struct SyncSession {
    host: Arc<dyn SyncHost>,
    cfg: SessionConfig,
    pub peer: PeerInfo,
    /// 本端是否为拨号方；当前未参与裁决，保留用于诊断与后续分块差分。
    #[allow(dead_code)]
    is_initiator: bool,
    reader: Mutex<Option<FrameReader>>,
    writer: Arc<Mutex<FrameWriter>>,
    waiters: Mutex<HashMap<String, mpsc::SyncSender<WaiterMsg>>>,
    control: Mutex<VecDeque<Value>>,
    control_cv: Condvar,
    pull_sinks: Mutex<HashMap<u32, PullSink>>,
    push_sinks: Mutex<HashMap<u32, IncomingPush>>,
    closed: AtomicBool,
    /// 收尾只执行一次。与 `closed` 分开：读循环遇到断连会先把 closed
    /// 置 true，收尾仍必须跑完（尤其是释放文件夹会话占位）。
    cleaned: AtomicBool,
    /// 对端已发来 `bye`：之后的读取 EOF 属于正常收尾，不应记成错误。
    graceful: AtomicBool,
    error: Mutex<Option<String>>,
    /// 最近一次收到非心跳业务帧（文件块、ack、业务 JSON，不含 ping/pong）的时间：
    /// 响应方 600s 空闲看门狗只认它，防止对端业务假死但心跳线程仍发 ping 时永久占住文件夹锁。
    last_business_activity: Mutex<Instant>,
    /// 对端 pullneed waiter 尚未注册（scan_blocks 期间）时早到的取消帧：暂存后在注册时立即交付，
    /// 容量有界（≤256），防止早到的 cancel 被 resolve 直接丢弃导致对端白等。
    early_cancels: Mutex<HashMap<String, Value>>,
    next_sid: AtomicU32,
    /// 本会话作为响应方占住的文件夹（会话结束时统一释放）。
    held_folders: Mutex<HashSet<String>>,
    /// 本会话作为响应方参与同步的文件夹：收到 `bye` 后据此更新
    /// “最近同步”，让被动接收的一方界面也能显示“已同步”。
    seen_folders: Mutex<HashSet<String>>,
    /// 响应方本轮有动作失败的文件夹：不写入“最近同步”。
    failed_folders: Mutex<HashSet<String>>,
    pub stats: SessionStats,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
    ping_handle: Mutex<Option<JoinHandle<()>>>,
    /// 固定工作线程池：不再为每条 push/pull/delete 消息新建线程。
    workers: WorkerPool,
    /// 控制类短任务（删除/目录/收尾/清单）独立线程池，避免排在大文件传输后面。
    control_workers: WorkerPool,
}

/// 帧是否代表真实业务活动（文件块、ack 或业务 JSON），心跳 ping/pong 不算业务活动。
fn is_business_frame(frame: &Frame) -> bool {
    match frame {
        Frame::Chunk { .. } => true,
        Frame::Json(msg) => {
            let kind = get_str(msg, "type");
            kind != "ping" && kind != "pong"
        }
    }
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
        // 流式 worker 池要接得住「对端发起方 max_concurrency 最高 8」的并发
        // pull_open/push_open：对端并发数不受本机 cfg 控制，另一方配置默认 3
        // 时旧公式只有 6 个 worker，超出的 pull_open 会排在长传输后面直到 60s
        // 元数据超时。因此池大小 = max_concurrency + 8 的余量（9..16）。
        let workers = WorkerPool::new(
            "lansync-worker",
            ((cfg.max_concurrency as usize).clamp(1, 8) + 8).clamp(9, 16),
        );
        let control_workers = WorkerPool::new("lansync-control", 4);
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
            cleaned: AtomicBool::new(false),
            graceful: AtomicBool::new(false),
            error: Mutex::new(None),
            last_business_activity: Mutex::new(Instant::now()),
            early_cancels: Mutex::new(HashMap::new()),
            next_sid: AtomicU32::new(1),
            held_folders: Mutex::new(HashSet::new()),
            seen_folders: Mutex::new(HashSet::new()),
            failed_folders: Mutex::new(HashSet::new()),
            stats: SessionStats::default(),
            reader_handle: Mutex::new(None),
            ping_handle: Mutex::new(None),
            workers,
            control_workers,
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

    fn spawn_worker<F>(&self, _name: &str, job: F)
    where
        F: FnOnce() + Send + 'static,
    {
        // 固定线程池：高并发小文件时不再反复创建/销毁线程。
        self.workers.spawn(job);
    }

    fn spawn_control<F>(&self, job: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.control_workers.spawn(job);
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
        // 读循环可能在断连时已经把 closed 置 true；这里改用 cleaned
        // 做「只收尾一次」的判断，保证文件夹占位一定会被释放。
        if self.cleaned.swap(true, Ordering::SeqCst) {
            return;
        }
        self.closed.store(true, Ordering::SeqCst);
        self.control_cv.notify_all();
        let held: Vec<String> = self
            .held_folders
            .lock()
            .unwrap()
            .drain()
            .collect();
        for folder_id in held {
            self.host.end_folder_session(&folder_id);
        }
        let mut waiters = self.waiters.lock().unwrap();
        for (_, tx) in waiters.drain() {
            let _ = tx.send(WaiterMsg::Error("session closed".to_string()));
        }
        drop(waiters);
        self.control_cv.notify_all();
        let mut pull_sinks = self.pull_sinks.lock().unwrap();
        for sink in pull_sinks.values_mut() {
            sink.keep_partial();
            self.host
                .items()
                .fail(&sink.item_key, "会话已关闭，接收中断，下一轮重试");
        }
        pull_sinks.clear();
        drop(pull_sinks);
        let mut push_sinks = self.push_sinks.lock().unwrap();
        for sink in push_sinks.values_mut() {
            sink.abort();
            self.host
                .items()
                .fail(&sink.item_key, "会话已关闭，发送中断，下一轮重试");
        }
        push_sinks.clear();
        drop(push_sinks);
        if let Ok(writer) = self.writer.lock() {
            writer.shutdown();
        }
    }

    fn register_waiter(&self, kind: &str, key: &str) -> mpsc::Receiver<WaiterMsg> {
        let (tx, rx) = mpsc::sync_channel(1);
        // 锁顺序固定为 waiters -> early_cancels（与 resolve 一致）：
        // 同一把 waiters 互斥锁下完成「查早到取消 + 注册」，与 resolve 严格互斥无穿插窗口。
        let mut waiters = self.waiters.lock().unwrap();
        if kind == "pullneed" {
            if let Some(value) = self.early_cancels.lock().unwrap().remove(key) {
                let _ = tx.send(WaiterMsg::Value(value));
                drop(waiters);
                return rx;
            }
        }
        waiters.insert(format!("{kind}:{key}"), tx);
        drop(waiters);
        rx
    }

    fn resolve(&self, kind: &str, key: &str, value: Value) {
        // 持锁贯穿「查 waiter -> 无则暂存早到取消」，与 register_waiter 的「注册 -> 再查暂存」互斥闭环。
        let mut waiters = self.waiters.lock().unwrap();
        if let Some(tx) = waiters.remove(&format!("{kind}:{key}")) {
            let _ = tx.send(WaiterMsg::Value(value));
        } else if kind == "pullneed" && get_bool(&value, "cancel") {
            let mut early = self.early_cancels.lock().unwrap();
            if early.len() >= 256 {
                if let Some(oldest_key) = early.keys().next().cloned() {
                    early.remove(&oldest_key);
                }
            }
            early.insert(key.to_string(), value);
        }
    }

    #[allow(dead_code)]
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
    fn reader_loop(self: &Arc<Self>, mut reader: FrameReader) {
        loop {
            if self.closed.load(Ordering::SeqCst) {
                break;
            }
            let frame_res = reader.read_frame();
            if frame_res.is_ok() {
                // 业务活动时间只被非心跳帧（文件块、ack、业务 JSON）刷新（见 is_business_frame）。
                let is_business = frame_res.as_ref().map(is_business_frame).unwrap_or(false);
                if is_business {
                    *self.last_business_activity.lock().unwrap() = Instant::now();
                }
            }
            match frame_res {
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
                    let graceful = self.graceful.load(Ordering::SeqCst)
                        || self.closed.load(Ordering::SeqCst);
                    if graceful {
                        // 正常 bye / 主动关闭后的 EOF 不是故障。之前这里
                        // 每轮轮询都记一条 WARNING 并把会话标记为出错，
                        // 日志被刷屏、界面状态也跟着抖。
                        if cfg!(debug_assertions) {
                            self.host.log("DEBUG", &format!("对端会话结束：{err}"));
                        }
                    } else {
                        self.host.log("WARNING", &format!("对端读取失败：{err}"));
                        self.set_error(err.to_string());
                    }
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

    fn dispatch(self: &Arc<Self>, msg: Value) -> bool {
        let kind = get_str(&msg, "type");
        match kind.as_str() {
            "ack" => {
                let sid = get_i64(&msg, "sid") as u32;
                self.resolve("ack", &sid.to_string(), msg.clone());
                // 接收方在 push_open 阶段拒绝时只回 ack；让等待块协商的一方也能收到错误。
                self.resolve("need", &sid.to_string(), msg);
            }
            "push_need" => {
                let sid = get_i64(&msg, "sid") as u32;
                self.resolve("need", &sid.to_string(), msg);
            }
            "pull_plan" => {
                let sid = get_i64(&msg, "sid") as u32;
                self.resolve("plan", &sid.to_string(), msg);
            }
            "pull_need" => {
                let sid = get_i64(&msg, "sid") as u32;
                self.resolve("pullneed", &sid.to_string(), msg);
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
            "mkdir_ack" => {
                let path = get_str(&msg, "path");
                self.resolve("mkdir", &path, msg);
            }
            "rmdir_ack" => {
                let path = get_str(&msg, "path");
                self.resolve("rmdir", &path, msg);
            }
            "error" => {
                // 不写入会话级 `self.error`：否则一条单文件夹的 error（如对端某盘临时掉线）
                // 会让后续所有文件夹的 control_message 永久立刻报错。放进 control 队列由
                // 当前等待它的那个文件夹消费一次（control_message 遇到 error 帧自然返回 Err）。
                self.control.lock().unwrap().push_back(msg);
                self.control_cv.notify_all();
            }
            "share_offer" => {
                self.host.on_share_offer(
                    &get_str(&msg, "folder_id"),
                    &get_str(&msg, "name"),
                    &self.peer.device_id,
                    &self.peer.device_name,
                );
            }
            "share_accept" => {
                self.host
                    .on_share_accept(&get_str(&msg, "folder_id"), &self.peer.device_id);
            }
            "share_reject" => {
                self.host
                    .on_share_reject(&get_str(&msg, "folder_id"), &self.peer.device_id);
            }
            "share_revoke" => {
                self.host
                    .on_share_revoke(&get_str(&msg, "folder_id"), &self.peer.device_id);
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
                    let path = get_str(&msg, "path");
                    // 响应方本地动作失败（忽略规则不一致/超限/写文件失败等）：
                    // 该文件夹不能在本会话结束时被记成“最近同步”。
                    let folder_id = get_str(&msg, "folder_id");
                    if !folder_id.is_empty() {
                        self.failed_folders.lock().unwrap().insert(folder_id);
                    }
                    self.host.log(
                        "WARNING",
                        &format!("接收文件失败（{path}）: {err}"),
                    );
                    let _ = self.send_json(
                        &json!({"type": "ack", "sid": sid, "ok": false, "error": err.to_string()}),
                        false,
                    );
                }
            }
            "push_end" => {
                let this = Arc::clone(self);
                let msg_clone = msg.clone();
                self.spawn_control(move || {
                    this.finish_push(&msg_clone);
                });
            }
            "pull_open" => {
                let this = Arc::clone(self);
                let msg_clone = msg.clone();
                self.spawn_worker("lansync-serve-pull", move || {
                    this.serve_pull(&msg_clone);
                });
            }
            "delete" => {
                let this = Arc::clone(self);
                let msg_clone = msg.clone();
                self.spawn_control(move || {
                    this.apply_remote_delete(&msg_clone);
                });
            }
            "mkdir" => {
                let this = Arc::clone(self);
                let msg_clone = msg.clone();
                self.spawn_control(move || {
                    this.apply_remote_mkdir(&msg_clone);
                });
            }
            "rmdir" => {
                let this = Arc::clone(self);
                let msg_clone = msg.clone();
                self.spawn_control(move || {
                    this.apply_remote_rmdir(&msg_clone);
                });
            }
            "bye" => {
                // 发起方正常收尾；随后读线程拿到 EOF 时按正常结束处理。
                self.graceful.store(true, Ordering::SeqCst);
                self.control.lock().unwrap().push_back(msg);
                self.control_cv.notify_all();
            }
            _ => {
                self.control.lock().unwrap().push_back(msg);
                self.control_cv.notify_all();
            }
        }
        true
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
        // 每次动作取最新配置，暂停/移除/撤销授权立即生效，不用等重连。
        let live = self.host.session_config();
        if self.peer.device_id == live.device_id {
            return Vec::new();
        }
        live.folders
            .iter()
            .filter(|folder| {
                folder.enabled
                    && self.peer.folders.contains(&folder.id)
                    && folder.allows(&self.peer.device_id)
            })
            .cloned()
            .collect()
    }

    fn authorized_folder(&self, folder_id: &str) -> Result<FolderConfig> {
        let live = self.host.session_config();
        let folder = live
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
        if !folder.allows(&self.peer.device_id) {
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
            self.flush_share_messages()?;
            if self.peer.supports_share() {
                // 让响应方先把它的共享消息发完；否则快速 bye 可能把它刚发的
                // 接受/拒绝丢掉。
                self.send_json(&json!({"type": "share_hello"}), false)?;
                if let Err(err) = self.wait_share_sync(Duration::from_secs(10)) {
                    self.host
                        .log("WARNING", &format!("等待共享状态同步失败：{err}"));
                }
            }
            let initial_folders = self.shared_folders();
            let mut skipped_folders: Vec<String> = Vec::new();
            for initial in initial_folders {
                if self.closed.load(Ordering::SeqCst) {
                    break;
                }
                // 每个文件夹开始前重新读实时配置：会话中途「暂停/取消勾选授权/移除文件夹」立即生效。
                let Some(folder) = self
                    .shared_folders()
                    .into_iter()
                    .find(|f| f.id == initial.id)
                else {
                    skipped_folders.push(initial.id.clone());
                    continue;
                };
                // 摘要一致说明双方台账完全相同，跳过整套清单交换；
                // 有变化的一方会先更新台账/墓碑，摘要随之变化。
                if let Some(remote) = self.peer.digests.get(&folder.id) {
                    if self
                        .host
                        .folder_digest(&folder.id)
                        .map(|local| &local == remote)
                        .unwrap_or(false)
                    {
                        // 摘要一致说明双方当前内容相同：若本机还没有该对端的 base 基线
                        //（新装/导入/重建库），补建基线，避免之后单边修改被误判为冲突。
                        let _ = self.ensure_base_baseline(&folder.id);
                        let _ = self.host.mark_folder_synced(&folder.id);
                        self.host.log(
                            "DEBUG",
                            &format!(
                                "[{}] 空闲检查：无变化（↔ {}）",
                                folder.name, self.peer.device_name
                            ),
                        );
                        continue;
                    }
                }
                match self.sync_folder(&folder) {
                    Ok(true) => {
                        self.stats.folders.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(false) => {
                        // 本地另一个会话正占用该文件夹而跳过：告诉响应方别把该文件夹标成已同步。
                        skipped_folders.push(folder.id.clone());
                    }
                    Err(err) => {
                        // 整条连接已断开或会话已出错：不能吞成「跳过本文件夹」后返回 Ok，
                        // 否则后续文件夹根本没同步，dialer 却不会记 note_peer_error。
                        if self.closed.load(Ordering::SeqCst)
                            || self.error.lock().unwrap().is_some()
                        {
                            return Err(err);
                        }
                        // 单个文件夹故障（如移动盘掉线、对端该目录不可用）只跳过本文件夹，
                        // 继续同步其余健康文件夹，不能因一个盘故障拖死该对端全部同步。
                        skipped_folders.push(folder.id.clone());
                        self.host.log(
                            "WARNING",
                            &format!(
                                "[{}] 本轮同步未完成（跳过此文件夹，继续其余文件夹 ↔ {}）：{err}",
                                folder.name, self.peer.device_name
                            ),
                        );
                    }
                }
            }
            if !self.closed.load(Ordering::SeqCst) {
                let _ = self.send_json(
                    &json!({"type": "bye", "skipped_folders": skipped_folders}),
                    false,
                );
            }
            Ok(())
        })();
        self.close();
        result
    }

    /// 会话开始时把待发的共享邀请/通知推给对端。
    ///
    /// 邀请在对方接受前每个会话都会重发（幂等）；接受/拒绝/撤销通知
    /// 发送成功后从本地队列清除。
    fn flush_share_messages(&self) -> Result<()> {
        if !self.peer.supports_share() {
            // 旧协议没有邀请流程，按旧语义直接放行本地待接受设备。
            self.host.promote_pending_peer(&self.peer);
            return Ok(());
        }
        let messages = self.host.share_messages_for(&self.peer);
        if messages.is_empty() {
            return Ok(());
        }
        for message in &messages {
            self.send_json(message, false)?;
        }
        self.host
            .clear_share_notices_sent(&self.peer.device_id, &messages);
        Ok(())
    }

    /// 等待响应方把共享消息发完（share_done）。
    ///
    /// 读线程按顺序处理帧：响应方先发的 accept/reject 会先于 share_done
    /// 被应用，因此收到 share_done 时共享状态已经一致。
    fn wait_share_sync(&self, timeout: Duration) -> Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!("等待共享状态同步超时"));
            }
            let message = self.control_message(remaining)?;
            if get_str(&message, "type") == "share_done" {
                return Ok(());
            }
        }
    }

    /// 双方摘要一致时补建/校正本机对当前对端的 base 基线（只补缺失/变化的文件）。
    fn ensure_base_baseline(&self, folder_id: &str) -> Result<()> {
        let base = self
            .host
            .store()
            .get_base_map(folder_id, &self.peer.device_id)?;
        let files = self.host.store().list_files(folder_id)?;
        let mut desired = std::collections::BTreeMap::new();
        for (path, record) in files {
            desired.insert(path, record.hash);
        }
        if desired
            .iter()
            .any(|(path, hash)| base.get(path) != Some(hash))
        {
            self.host
                .store()
                .set_base_map(folder_id, &desired, &self.peer.device_id)?;
        }
        Ok(())
    }

    /// 抢占文件夹会话权后再执行；抢不到说明另一个对端正在同步同一文件夹，
    /// 本轮直接跳过（下个拨号周期重来），避免并发写同一目录。
    /// 返回 Ok(true) 表示执行了同步，Ok(false) 表示因本地锁占用/实时已取消授权而跳过。
    fn sync_folder(&self, folder: &FolderConfig) -> Result<bool> {
        if !self.host.begin_folder_session(&folder.id) {
            self.host.log(
                "INFO",
                &format!(
                    "[{}] 该文件夹正与另一台设备同步，本次跳过（↔ {}）",
                    folder.name, self.peer.device_name
                ),
            );
            return Ok(false);
        }
        let _guard = FolderSessionGuard {
            host: self.host.as_ref(),
            folder_id: &folder.id,
        };
        // 抢到锁后再核对一次实时授权/启用状态：排队等锁期间用户可能已暂停或移除。
        let Some(live_folder) = self
            .shared_folders()
            .into_iter()
            .find(|f| f.id == folder.id)
        else {
            return Ok(false);
        };
        self.sync_folder_inner(&live_folder)?;
        Ok(true)
    }

    fn sync_folder_inner(&self, folder: &FolderConfig) -> Result<()> {
        // 空闲时拨号器每 5 秒都会走一轮完整会话。开始/结束日志只在
        // 真有动作时升为 INFO，其余写 DEBUG（活动日志默认不显示），
        // 避免界面日志被“↑0 ↓0”刷屏。
        self.host.log(
            "DEBUG",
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
        // 磁盘上有、台账里没有的文件 = 删除后重新出现（回收区恢复/手动放回）。
        // 台账里仍有记录的旧文件不在此列，删除意图继续对它们生效。
        let known: HashSet<String> = self
            .host
            .store()
            .list_files(&folder.id)?
            .into_keys()
            .collect();
        let mut recovered: HashSet<String> = local
            .keys()
            .filter(|path| !known.contains(*path) || local_tombs.contains_key(*path))
            .cloned()
            .collect();
        // 保护窗口内的复活路径同样按“重新出现”处理：多设备转发恢复文件时，
        // 中间设备也要用它挡住第三台设备的旧墓碑。
        recovered.extend(self.host.store().list_revived(&folder.id, REVIVED_WINDOW_NS)?);

        // v5：先按桶摘要对比，只请求变化桶的清单；未变化桶按本机台账补齐。
        let mut bucket_filter: Option<HashSet<String>> = None;
        if self.peer.supports_v5() {
            if let (Ok(local_buckets), Some(remote_buckets)) = (
                self.host.bucket_digests(&folder.id),
                self.peer.bucket_digests.get(&folder.id),
            ) {
                let mut changed: HashSet<String> = local_buckets
                    .iter()
                    .filter(|(id, digest)| remote_buckets.get(*id) != Some(*digest))
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in remote_buckets.keys() {
                    if !local_buckets.contains_key(id) {
                        changed.insert(id.clone());
                    }
                }
                if changed.is_empty() {
                    let _ = self.ensure_base_baseline(&folder.id);
                    let _ = self.host.store().set_last_sync(&folder.id, None);
                    self.host.log(
                        "DEBUG",
                        &format!(
                            "[{}] 空闲检查：无变化（↔ {}）",
                            folder.name, self.peer.device_name
                        ),
                    );
                    return Ok(());
                }
                bucket_filter = Some(changed);
            }
        }
        let mut manifest_req = json!({"type": "manifest_req", "folder_id": folder.id});
        if let Some(filter) = &bucket_filter {
            let mut buckets: Vec<String> = filter.iter().cloned().collect();
            buckets.sort();
            manifest_req["buckets"] = json!(buckets);
        }
        self.send_json(&manifest_req, false)?;

        let mut remote: HashMap<String, EntryView> = HashMap::new();
        let mut remote_unseen: HashSet<String> = HashSet::new();
        let mut remote_tombs: HashMap<String, (i64, String)> = HashMap::new();
        let mut remote_pending: HashSet<String> = HashSet::new();
        let mut remote_dirs: BTreeMap<String, i64> = BTreeMap::new();
        let mut remote_dir_tombs: HashMap<String, i64> = HashMap::new();
        let dirs_supported = self.peer.supports_dirs();
        let mut pages = 0i64;
        loop {
            let msg = self.control_message(Duration::from_secs(600))?;
            let kind = get_str(&msg, "type");
            if kind == "folder_busy" {
                if get_str(&msg, "folder_id") == folder.id {
                    self.host.log(
                        "INFO",
                        &format!("[{}] 对端正在同步同一文件夹，本次跳过", folder.name),
                    );
                    return Ok(());
                }
                continue;
            }
            if kind != "manifest_page" {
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
                    // 协议扩展：第 5 项表示对端台账里是否有这个文件。
                    // 旧对端只有 4 项，按“已见过”处理，行为不变。
                    let unseen = items.len() >= 5 && items[4].as_bool() == Some(false);
                    remote.insert(
                        path.clone(),
                        EntryView {
                            size: items[1].as_i64().unwrap_or(0),
                            mtime_ns: items[2].as_i64().unwrap_or(0),
                            hash: items[3].as_str().unwrap_or("").to_string(),
                        },
                    );
                    if unseen {
                        remote_unseen.insert(path);
                    }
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
                if dirs_supported {
                    if let Some(rows) = msg.get("dirs").and_then(|v| v.as_array()) {
                        for row in rows {
                            let Some(items) = row.as_array() else {
                                continue;
                            };
                            if items.len() < 2 {
                                continue;
                            }
                            let path = items[0].as_str().unwrap_or("").to_string();
                            if path.is_empty() {
                                continue;
                            }
                            remote_dirs.insert(path, items[1].as_i64().unwrap_or(0));
                        }
                    }
                    if let Some(rows) = msg.get("dir_tombstones").and_then(|v| v.as_array()) {
                        for row in rows {
                            let Some(items) = row.as_array() else {
                                continue;
                            };
                            if items.len() < 2 {
                                continue;
                            }
                            let path = items[0].as_str().unwrap_or("").to_string();
                            if path.is_empty() {
                                continue;
                            }
                            remote_dir_tombs.insert(path, items[1].as_i64().unwrap_or(0));
                        }
                    }
                }
            }
            let total = get_i64(&msg, "total").max(1);
            if pages >= total {
                break;
            }
        }

        if let Some(filter) = &bucket_filter {
            let fill = |path: &str| !filter.contains(&crate::store::bucket_of(path));
            for (path, entry) in &scan.manifest {
                if fill(path) && !remote.contains_key(path) {
                    remote.insert(
                        path.clone(),
                        EntryView {
                            size: entry.size,
                            mtime_ns: entry.mtime_ns,
                            hash: entry.hash.clone(),
                        },
                    );
                }
            }
            for (path, tomb) in &local_tombs {
                if fill(path) && !remote_tombs.contains_key(path) {
                    remote_tombs.insert(path.clone(), tomb.clone());
                }
            }
            if dirs_supported {
                for (path, mtime) in &scan.dirs {
                    if fill(path) && !remote_dirs.contains_key(path) {
                        remote_dirs.insert(path.clone(), *mtime);
                    }
                }
                let local_dir_tombs = self
                    .host
                    .store()
                    .list_dir_tombstones(&folder.id)
                    .unwrap_or_default();
                for (path, deleted_at) in &local_dir_tombs {
                    if fill(path) && !remote_dir_tombs.contains_key(path) {
                        remote_dir_tombs.insert(path.clone(), *deleted_at);
                    }
                }
            }
        }

        let matcher = self.host.matcher_for(folder);
        remote.retain(|path, entry| !matcher.ignored_path(path, entry.size.max(0) as u64));
        // 对端传来的文件墓碑同样按本机忽略规则过滤（P0-23：忽略规则不对称时，
        // 对端遗留的旧墓碑绝不能绕过忽略规则删掉本机文件）。
        remote_tombs.retain(|path, _| !matcher.ignored_path(path, 0));

        // 复活保护修正：`recovered` 里的“保护窗口内复活”路径，只有在远端墓碑是
        // 恢复之前发出的旧删除（deleted_at ≤ revived_at + 钟差）时才算“用户恢复了
        // 文件、挡住旧墓碑”。若对端墓碑明显晚于本机恢复时刻，那是对端在恢复之后
        // 发起的新删除 → 从 recovered 移除，交回常规三方裁决（内容一致就随删除，
        // 本地改过则按冲突推回），10 分钟窗口不再把之后的新删除一律驳回。
        if !recovered.is_empty() && !remote_tombs.is_empty() {
            let revived_in_window = self
                .host
                .store()
                .list_revived(&folder.id, REVIVED_WINDOW_NS)
                .unwrap_or_default();
            let mut stale_recovery = Vec::new();
            for path in recovered.iter() {
                let Some((remote_deleted_at, _)) = remote_tombs.get(path) else {
                    continue;
                };
                if !revived_in_window.contains(path) {
                    // 没有恢复时间记录（本地新出现/无台账）：保持原有的保护语义。
                    continue;
                }
                let revived_at = self
                    .host
                    .store()
                    .revived_at(&folder.id, path)
                    .ok()
                    .flatten()
                    .unwrap_or(0);
                if !stale_delete_request(Some(*remote_deleted_at), revived_at) {
                    stale_recovery.push(path.clone());
                }
            }
            for path in stale_recovery {
                recovered.remove(&path);
            }
        }

        let mut suppress_pull = self.host.pending_deletions(&folder.id);
        suppress_pull.extend(unknown.iter().cloned());
        let mut suppress_push = remote_pending;
        suppress_push.extend(unknown.iter().cloned());
        // 对端曾以本机忽略/超限拒绝过的路径：本地内容 hash 未变且未到重试间隔时
        // 不再重复推送；文件被修改或间隔到了自动解除，重新尝试一次。
        let peer_skips = self.host.store().push_skips(&folder.id).unwrap_or_default();
        let skip_now = crate::util::now_secs();
        for (path, (skipped_hash, skipped_at)) in peer_skips {
            let same_content = local
                .get(&path)
                .is_some_and(|entry| entry.hash == skipped_hash);
            let fresh = skip_now - skipped_at < PUSH_SKIP_RETRY_SECS;
            if same_content && fresh {
                suppress_push.insert(path);
            } else {
                let _ = self.host.store().clear_push_skip(&folder.id, &path);
            }
        }
        let (actions, agree) = decide_with_recovered(
            &local,
            &remote,
            &local_tombs,
            &remote_tombs,
            &base,
            now_ns(),
            &suppress_pull,
            &suppress_push,
            &recovered,
            &remote_unseen,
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
        // v2：文件动作已完成，此时再判空目录最准确——本轮刚被删空的目录
        // 可以在同一会话内完成对端的目录删除，不必多等一轮。
        if dirs_supported {
            let local_dir_tombs = self
                .host
                .store()
                .list_dir_tombstones(&folder.id)
                .unwrap_or_default();
            // scan.dirs 是会话开始时的快照；文件动作可能刚删空并剪掉了目录，
            // 这里重新 stat 一遍，避免把已不存在的目录当成“仍在本地”。
            let live_dirs: BTreeMap<String, i64> = scan
                .dirs
                .iter()
                .filter_map(|(rel, _)| {
                    let meta = std::fs::metadata(std::path::Path::new(&folder.path).join(rel)).ok()?;
                    if meta.is_dir() {
                        Some((rel.clone(), crate::scanner::mtime_ns(&meta)))
                    } else {
                        None
                    }
                })
                .collect();
            remote_dirs.retain(|path, _| !matcher.ignored_dir_path(path));
            remote_dir_tombs.retain(|path, _| !matcher.ignored_dir_path(path));
            let dir_actions = decide_dirs(
                &live_dirs,
                &remote_dirs,
                &local_dir_tombs,
                &remote_dir_tombs,
                &suppress_pull,
                &suppress_push,
            );
            let created = dir_actions.iter().filter(|a| a.op.starts_with("mkdir")).count();
            let removed = dir_actions.len() - created;
            if !dir_actions.is_empty() {
                self.host.log(
                    "INFO",
                    &format!(
                        "[{}] 目录计划 {} 项：创建 {} / 删除 {}",
                        folder.name,
                        dir_actions.len(),
                        created,
                        removed
                    ),
                );
            }
            for action in &dir_actions {
                self.run_dir_action(folder, action);
            }
        }

        // 本机还残留墓碑、但磁盘上文件已恢复且两端内容一致：清掉旧墓碑并进入
        // 保护窗口，否则双方摘要/清单会一直把它当成待删除文件。
        for path in local_tombs.keys() {
            let deleting = actions.iter().any(|a| &a.path == path && a.op.starts_with("delete"));
            if deleting || !scan.manifest.contains_key(path) {
                continue;
            }
            if self
                .host
                .store()
                .get_tombstone(&folder.id, path)
                .ok()
                .flatten()
                .is_some()
            {
                let _ = self.host.store().remove_tombstone(&folder.id, path);
                let _ = self.host.store().mark_revived(&folder.id, path);
            }
        }
        self.host
            .store()
            .set_base_map(&folder.id, &agree, &self.peer.device_id)?;
        let delta = (
            self.stats.pushed.load(Ordering::Relaxed) - before.0,
            self.stats.pulled.load(Ordering::Relaxed) - before.1,
            self.stats.deleted.load(Ordering::Relaxed) - before.2,
            self.stats.conflicts.load(Ordering::Relaxed) - before.3,
            self.stats.failed.load(Ordering::Relaxed) - before.4,
        );
        // 有动作失败时不更新“最近同步”，界面不会把失败的一轮显示成绿色已同步。
        if delta.4 == 0 {
            self.host.mark_folder_synced(&folder.id)?;
            self.host.bus().publish(
                json!({"type": "folder_synced", "folder_id": folder.id, "ts": crate::util::now_secs()}),
            );
        }
        let active = delta.0 + delta.1 + delta.2 + delta.3 + delta.4 > 0;
        if active {
            self.host.log(
                "INFO",
                &format!(
                    "[{}] 完成：↑{} ↓{} 删除{} 冲突{} 失败{}",
                    folder.name, delta.0, delta.1, delta.2, delta.3, delta.4
                ),
            );
        } else {
            self.host.log(
                "DEBUG",
                &format!(
                    "[{}] 空闲检查：无变化（↔ {}）",
                    folder.name, self.peer.device_name
                ),
            );
        }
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

    /// v2 目录动作：只创建/删除空目录；失败一律降级为跳过，不计入失败统计。
    ///
    /// 墓碑维护：
    /// - 本机建了目录 → 清掉本地目录墓碑（目录又活了）；
    /// - 本机删了目录 → 写本地目录墓碑（防止对端下轮推回来）。
    fn run_dir_action(&self, folder: &FolderConfig, action: &Action) {
        let root = std::path::Path::new(&folder.path);
        let dest = match safe_join(root, &action.path) {
            Ok(path) => path,
            Err(err) => {
                self.host.log(
                    "WARNING",
                    &format!("[{}] 目录路径不安全，跳过 {}: {err}", folder.name, action.path),
                );
                return;
            }
        };
        match action.op.as_str() {
            "mkdir_local" => {
                if dest.is_dir() {
                    let _ = self.host.store().remove_dir_tombstone(&folder.id, &action.path);
                    return;
                }
                if dest.exists() {
                    return;
                }
                match std::fs::create_dir_all(&dest) {
                    Ok(()) => {
                        let _ = self.host.store().remove_dir_tombstone(&folder.id, &action.path);
                        self.host.log(
                            "DEBUG",
                            &format!("[{}] 创建目录 {}", folder.name, action.path),
                        );
                    }
                    Err(err) => self.host.log(
                        "WARNING",
                        &format!("[{}] 创建目录失败（{}）: {err}", folder.name, action.path),
                    ),
                }
            }
            "rmdir_local" => {
                if !dest.is_dir() {
                    return;
                }
                // 只删空目录：非空说明有对端尚未处理的数据，绝不动。
                match std::fs::remove_dir(&dest) {
                    Ok(()) => {
                        let _ = self
                            .host
                            .store()
                            .add_dir_tombstone(&folder.id, &action.path, None);
                        self.host.log(
                            "DEBUG",
                            &format!("[{}] 删除空目录 {}", folder.name, action.path),
                        );
                    }
                    Err(err) => self.host.log(
                        "DEBUG",
                        &format!(
                            "[{}] 目录非空或正被占用，保留 {}（{err}）",
                            folder.name, action.path
                        ),
                    ),
                }
            }
            "mkdir_remote" => {
                let ack = self
                    .request_dir(folder, "mkdir", &action.path, Duration::from_secs(60));
                match ack {
                    Ok(true) => {
                        let _ = self.host.store().remove_dir_tombstone(&folder.id, &action.path);
                        self.host.log(
                            "DEBUG",
                            &format!("[{}] 对端创建目录 {}", folder.name, action.path),
                        );
                    }
                    Ok(false) => self.host.log(
                        "DEBUG",
                        &format!("[{}] 对端拒绝创建目录（可能已存在）: {}", folder.name, action.path),
                    ),
                    Err(err) => self.host.log(
                        "WARNING",
                        &format!("[{}] 请求对端创建目录失败（{}）: {err}", folder.name, action.path),
                    ),
                }
            }
            "rmdir_remote" => {
                let ack = self
                    .request_dir(folder, "rmdir", &action.path, Duration::from_secs(60));
                match ack {
                    Ok(true) => {
                        let _ = self
                            .host
                            .store()
                            .add_dir_tombstone(&folder.id, &action.path, None);
                        self.host.log(
                            "DEBUG",
                            &format!("[{}] 对端删除空目录 {}", folder.name, action.path),
                        );
                    }
                    Ok(false) => self.host.log(
                        "DEBUG",
                        &format!(
                            "[{}] 对端目录非空或不存在，保留 {}",
                            folder.name, action.path
                        ),
                    ),
                    Err(err) => self.host.log(
                        "WARNING",
                        &format!("[{}] 请求对端删除目录失败（{}）: {err}", folder.name, action.path),
                    ),
                }
            }
            _ => {}
        }
    }

    /// 发送目录请求并等待 ack，返回是否成功。
    fn request_dir(
        &self,
        folder: &FolderConfig,
        op: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<bool> {
        let waiter = self.register_waiter(op, path);
        let kind = op.to_string();
        self.send_json(
            &json!({
                "type": kind,
                "folder_id": folder.id,
                "path": path,
            }),
            false,
        )?;
        match waiter.recv_timeout(timeout) {
            Ok(WaiterMsg::Value(value)) => Ok(get_bool(&value, "ok")),
            Ok(WaiterMsg::Error(err)) => Err(anyhow!(err)),
            Err(_) => {
                self.waiters
                    .lock()
                    .unwrap()
                    .remove(&format!("{op}:{path}"));
                Err(anyhow!("等待目录操作确认 超时"))
            }
        }
    }

    /// 对端在 push_open 阶段因本地忽略/超限规则拒绝接收：不是网络故障，重试
    /// 也不会成功。记入推送抑制，条目标为 skipped、不计失败，避免死循环。
    fn note_peer_push_skip(
        &self,
        folder: &FolderConfig,
        action: &Action,
        item_key: &str,
        error: &str,
    ) -> bool {
        let Some(reason) = peer_push_skip_reason(error) else {
            return false;
        };
        let _ = self.host.store().add_push_skip(
            &folder.id,
            &action.path,
            &action.hash,
            reason,
        );
        self.host.items().fail_status(
            item_key,
            "对端规则忽略/超限该路径，已跳过（本地修改或稍后重试）",
            "skipped",
        );
        self.host.log(
            "INFO",
            &format!(
                "[{}] 对端忽略/超限该路径，已跳过推送：{}（{reason}）",
                folder.name, action.path
            ),
        );
        true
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
        let _guard = ItemGuard::new(self.host.items(), &item_key);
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
        // 提前注册最终 ack 等待者：对端在 push_open 阶段就可能立刻拒绝并回 ack(false)，
        // 若等 push_end 才注册会丢失这条拒绝，白传整份文件再等 180s 超时。
        let ack_waiter = self.register_waiter("ack", &sid.to_string());
        self.host.items().status(&item_key, "transferring");
        let resume = self.peer.supports_v5() && action.size >= crate::resume::MIN_RESUME_SIZE;
        let digest: String;
        let mut sent: i64 = 0;
        if resume {
            let (blocks, whole) = match crate::resume::scan_blocks(&src) {
                Ok(value) => value,
                Err(err) => {
                    self.host
                        .items()
                        .fail_status(&item_key, "读取文件失败，等待下一轮", "skipped");
                    return Err(anyhow!(err));
                }
            };
            let post = match std::fs::metadata(&src) {
                Ok(post) => post,
                Err(err) => {
                    self.host
                        .items()
                        .fail_status(&item_key, "文件已不存在，下一轮重试", "skipped");
                    return Err(anyhow!(err));
                }
            };
            if whole != action.hash
                || post.len() as i64 != action.size
                || crate::scanner::mtime_ns(&post) != action.mtime_ns
            {
                self.host
                    .items()
                    .fail_status(&item_key, "文件在扫描后发生变化，等待下一轮", "skipped");
                return Ok(());
            }
            let waiter = self.register_waiter("need", &sid.to_string());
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
                    "block_size": crate::resume::BLOCK_SIZE,
                    "blocks": blocks,
                }),
                false,
            )?;
            let need_deadline = std::time::Instant::now() + resume_timeout_for_size(action.size);
            let need_msg = loop {
                if let Ok(early) = ack_waiter.try_recv() {
                    let err = match early {
                        WaiterMsg::Value(value) => {
                            non_empty(&get_str(&value, "error"), "对端拒绝")
                        }
                        WaiterMsg::Error(err) => err,
                    };
                    self.waiters.lock().unwrap().remove(&format!("need:{sid}"));
                    if self.note_peer_push_skip(folder, action, &item_key, &err) {
                        return Ok(());
                    }
                    self.host.items().fail(&item_key, &err);
                    return Err(anyhow!(err));
                }
                let remaining = need_deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    self.waiters.lock().unwrap().remove(&format!("need:{sid}"));
                    self.host.items().fail(&item_key, "等待对端块协商超时");
                    return Err(anyhow!("等待对端块协商超时"));
                }
                match waiter.recv_timeout(remaining.min(Duration::from_millis(100))) {
                    Ok(WaiterMsg::Value(value)) => break value,
                    Ok(WaiterMsg::Error(err)) => {
                        self.host.items().fail(&item_key, &err);
                        return Err(anyhow!(err));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        self.host.items().fail(&item_key, "等待对端块协商中断");
                        return Err(anyhow!("等待对端块协商中断"));
                    }
                }
            };
            if get_str(&need_msg, "type") == "ack" && !get_bool(&need_msg, "ok") {
                let error = non_empty(&get_str(&need_msg, "error"), "对端拒绝");
                if self.note_peer_push_skip(folder, action, &item_key, &error) {
                    return Ok(());
                }
                self.host.items().fail(&item_key, &error);
                self.host.log(
                    "WARNING",
                    &format!("[{}] 推送失败（{}）: {error}", folder.name, action.path),
                );
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            let mut need: Vec<usize> = need_msg
                .get("need")
                .and_then(|v| v.as_array())
                .map(|rows| {
                    rows.iter()
                        .filter_map(|v| v.as_u64().map(|n| n as usize))
                        .collect()
                })
                .unwrap_or_default();
            need.sort_unstable();
            need.dedup();
            if need.iter().any(|&idx| idx >= blocks.len()) {
                self.host.items().fail(&item_key, "对端请求了无效块");
                return Err(anyhow!("对端请求了无效块"));
            }
            // 对端已经有的块跳过不传，进度从复用字节开始。
            let reused: i64 = action.size
                - need
                    .iter()
                    .map(|&idx| crate::resume::block_len(action.size, idx) as i64)
                    .sum::<i64>();
            let mut progress = reused;
            if reused > 0 {
                self.host.items().advance(&item_key, progress);
            }
            let mut file = std::fs::File::open(&src)?;
            let mut buf = vec![0u8; self.cfg.chunk_size.max(4096)];
            for idx in need {
                file.seek(SeekFrom::Start(
                    idx as u64 * crate::resume::BLOCK_SIZE as u64,
                ))?;
                let mut left = crate::resume::block_len(action.size, idx);
                while left > 0 {
                    let want = left.min(buf.len());
                    let n = file.read(&mut buf[..want])?;
                    if n == 0 {
                        self.host.items().fail(&item_key, "读取文件提前结束");
                        return Err(anyhow!("读取文件提前结束"));
                    }
                    self.send_chunk(sid, &buf[..n])?;
                    sent += n as i64;
                    progress += n as i64;
                    left -= n;
                    self.host.items().advance(&item_key, progress);
                }
                self.flush()?;
            }
            let post = std::fs::metadata(&src)?;
            if post.len() as i64 != action.size
                || crate::scanner::mtime_ns(&post) != action.mtime_ns
            {
                self.send_json(
                    &json!({
                        "type": "push_end",
                        "sid": sid,
                        "hash": "__changed__",
                        "size": action.size,
                    }),
                    false,
                )?;
                self.host
                    .items()
                    .fail_status(&item_key, "文件在传输中变化，等待下一轮", "skipped");
                return Ok(());
            }
            digest = whole;
        } else {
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
            let mut buf = vec![0u8; self.cfg.chunk_size];
            loop {
                if let Ok(early) = ack_waiter.try_recv() {
                    let err = match early {
                        WaiterMsg::Value(value) => {
                            non_empty(&get_str(&value, "error"), "对端拒绝")
                        }
                        WaiterMsg::Error(err) => err,
                    };
                    if self.note_peer_push_skip(folder, action, &item_key, &err) {
                        return Ok(());
                    }
                    self.host.items().fail(&item_key, &err);
                    return Err(anyhow!(err));
                }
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
            digest = hex::encode(hasher.finalize());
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
        }
        self.host.items().status(&item_key, "verifying");
        self.send_json(
            &json!({"type": "push_end", "sid": sid, "hash": digest, "size": action.size}),
            false,
        )?;
        // 大文件在慢盘上的全量组装/哈希/排队收尾可能远超固定 180s：按大小放宽，防误杀健康收尾。
        let ack = match ack_waiter.recv_timeout(finalize_timeout_for_size(action.size, 180)) {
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
            if self.note_peer_push_skip(folder, action, &item_key, &error) {
                return Ok(());
            }
            self.host.items().fail(&item_key, &error);
            self.host.log(
                "WARNING",
                &format!("[{}] 推送失败（{}）: {error}", folder.name, action.path),
            );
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
        // 推回去的是一个“已删除/刚恢复”的文件：清掉本地墓碑，并开启
        // 保护窗口，防止对端在收到文件前仍按旧墓碑要求删除。
        let had_tombstone = self.host.store().get_tombstone(&folder.id, &action.path)?.is_some();
        if action.revived || had_tombstone {
            self.host.store().remove_tombstone(&folder.id, &action.path)?;
            // 只在“用户恢复后首次推回”（或上一次保护窗口已过期）时开启新的
            // 保护窗口；重复推送不再把 revived_at 刷新成当前时间（否则 10 分钟
            // 窗口会被无限续期，对端之后的合法删除永远被拒绝）。
            let stale_marker = match self.host.store().revived_at(&folder.id, &action.path)? {
                None => true,
                Some(ts) => now_ns() - ts > REVIVED_WINDOW_NS,
            };
            if action.revived && stale_marker {
                self.host.store().mark_revived(&folder.id, &action.path)?;
            }
            self.host
                .log("INFO", &format!("已恢复并重新同步：{}", action.path));
        }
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

    fn resume_root(&self) -> std::path::PathBuf {
        self.cfg.data_dir.join("tmp").join("resume")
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
        let _guard = ItemGuard::new(self.host.items(), &item_key);
        let resume = self.peer.supports_v5() && action.size >= crate::resume::MIN_RESUME_SIZE;
        let meta_waiter = self.register_waiter("meta", &sid.to_string());
        let done_waiter = self.register_waiter("pull_done", &sid.to_string());
        let mut setup_guard = PullSetupGuard {
            session: self,
            sid,
            cancel_remote: false,
        };
        let mtime_ns;
        if resume {
            let plan_waiter = self.register_waiter("plan", &sid.to_string());
            if let Err(err) = self.send_json(
                &json!({
                    "type": "pull_open",
                    "sid": sid,
                    "folder_id": folder.id,
                    "path": action.path,
                    "resume": true,
                    "hash": action.hash,
                }),
                false,
            ) {
                self.host.items().fail(&item_key, &err.to_string());
                return Err(err);
            }
            // pull_open 一旦发出就对对端 worker 生效：从 meta/plan 等待阶段起任何提前失败
            // 都必须在 guard drop 时通知对端取消（早到取消由对端 early_cancels 暂存后送达，不会丢）。
            setup_guard.cancel_remote = true;
            self.host.items().status(&item_key, "transferring");
            let meta = match self.wait_pull_msg(&meta_waiter, "meta", sid, 60) {
                Ok(value) => value,
                Err(err) => {
                    if let Some(msg) = err {
                        self.host.items().fail(&item_key, &msg);
                    }
                    return Err(anyhow!("等待文件元信息失败"));
                }
            };
            if !get_str(&meta, "error").is_empty() {
                let error = get_str(&meta, "error");
                self.host.items().fail(&item_key, &error);
                return Err(anyhow!(error));
            }
            let meta_size = get_i64(&meta, "size");
            if meta_size != action.size {
                let msg = format!("文件大小已变化 {meta_size}/{}", action.size);
                self.host.items().fail(&item_key, &msg);
                return Err(anyhow!(msg));
            }
            let plan_timeout = resume_timeout_for_size(action.size).as_secs();
            let plan = match self.wait_pull_msg(&plan_waiter, "plan", sid, plan_timeout) {
                Ok(value) => value,
                Err(err) => {
                    if let Some(msg) = err {
                        self.host.items().fail(&item_key, &msg);
                    }
                    return Err(anyhow!("等待块计划失败"));
                }
            };
            // 收到 pull_plan 说明对端已注册 pullneed waiter 正在等我们的 pull_need：
            // 此后任何准备失败都必须通知对端取消并清本地 waiter。
            setup_guard.cancel_remote = true;
            if !get_str(&plan, "error").is_empty() {
                let error = get_str(&plan, "error");
                self.host.items().fail(&item_key, &error);
                return Err(anyhow!(error));
            }
            if get_i64(&plan, "size") != action.size
                || get_i64(&plan, "block_size") != crate::resume::BLOCK_SIZE as i64
            {
                let msg = "对端块计划与文件大小不一致".to_string();
                self.host.items().fail(&item_key, &msg);
                return Err(anyhow!(msg));
            }
            let blocks: Vec<String> = plan
                .get("blocks")
                .and_then(|v| v.as_array())
                .map(|rows| {
                    rows.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            if blocks.len() != crate::resume::block_count(action.size) || action.hash.is_empty() {
                let msg = "对端块列表无效".to_string();
                self.host.items().fail(&item_key, &msg);
                return Err(anyhow!(msg));
            }
            let partial = match crate::resume::PartialFile::prepare(
                &self.resume_root(),
                &folder.id,
                &action.path,
                &action.hash,
                action.size,
                &blocks,
            ) {
                Ok(partial) => partial,
                Err(err) => {
                    self.host
                        .items()
                        .fail(&item_key, &format!("准备断点文件失败: {err}"));
                    return Err(anyhow!(err));
                }
            };
            let base = partial.progress_base();
            let need = partial.need().to_vec();
            self.pull_sinks.lock().unwrap().insert(
                sid,
                PullSink {
                    mode: SinkMode::Resume(partial),
                    received: base,
                    net_received: 0,
                    item_key: item_key.clone(),
                },
            );
            if base > 0 {
                self.host.items().advance(&item_key, base);
            }
            if let Err(err) = self.send_json(
                &json!({"type": "pull_need", "sid": sid, "need": need}),
                false,
            ) {
                self.abort_pull(sid);
                self.host.items().fail(&item_key, &err.to_string());
                return Err(err);
            }
            mtime_ns = if get_i64(&meta, "mtime_ns") != 0 {
                get_i64(&meta, "mtime_ns")
            } else {
                action.mtime_ns
            };
            self.host.items().set_size(&item_key, meta_size);
        } else {
            let writer = AtomicWriter::new(&dest)?;
            self.pull_sinks.lock().unwrap().insert(
                sid,
                PullSink {
                    mode: SinkMode::Atomic {
                        writer,
                        hasher: new_hasher(),
                    },
                    received: 0,
                    net_received: 0,
                    item_key: item_key.clone(),
                },
            );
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
            let meta = match self.wait_pull_msg(&meta_waiter, "meta", sid, 60) {
                Ok(value) => value,
                Err(err) => {
                    self.abort_pull(sid);
                    if let Some(msg) = err {
                        self.host.items().fail(&item_key, &msg);
                    }
                    return Err(anyhow!("等待文件元信息失败"));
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
            mtime_ns = if get_i64(&meta, "mtime_ns") != 0 {
                get_i64(&meta, "mtime_ns")
            } else {
                action.mtime_ns
            };
            self.host.items().set_size(&item_key, meta_size);
        }
        // 正式进入收流阶段后由 finish_pull 自己管理超时/中断与保留断点，守卫只清残余 map 项。
        setup_guard.cancel_remote = false;
        self.finish_pull(folder, action, &item_key, sid, done_waiter, mtime_ns)
    }

    fn wait_pull_msg(
        &self,
        waiter: &mpsc::Receiver<WaiterMsg>,
        kind: &str,
        sid: u32,
        secs: u64,
    ) -> std::result::Result<Value, Option<String>> {
        match waiter.recv_timeout(Duration::from_secs(secs)) {
            Ok(WaiterMsg::Value(value)) => Ok(value),
            Ok(WaiterMsg::Error(err)) => Err(Some(err)),
            Err(_) => {
                self.waiters
                    .lock()
                    .unwrap()
                    .remove(&format!("{kind}:{sid}"));
                Err(Some(format!("等待对端响应超时（{kind}）")))
            }
        }
    }

    fn finish_pull(
        &self,
        folder: &FolderConfig,
        action: &Action,
        item_key: &str,
        sid: u32,
        done_waiter: mpsc::Receiver<WaiterMsg>,
        mtime_ns: i64,
    ) -> Result<()> {
        let dest = safe_join(Path::new(&folder.path), &action.path).map_err(|e| anyhow!(e))?;
        let end = match done_waiter.recv_timeout(finalize_timeout_for_size(action.size, 900)) {
            Ok(WaiterMsg::Value(value)) => value,
            Ok(WaiterMsg::Error(err)) => {
                self.abort_pull(sid);
                self.host.items().fail(item_key, &err);
                return Err(anyhow!(err));
            }
            Err(_) => {
                self.waiters
                    .lock()
                    .unwrap()
                    .remove(&format!("pull_done:{sid}"));
                self.abort_pull(sid);
                self.host.items().fail(item_key, "接收文件 超时");
                return Err(anyhow!("接收文件 超时"));
            }
        };
        let sink = match self.pull_sinks.lock().unwrap().remove(&sid) {
            Some(sink) => sink,
            None => {
                self.host.items().fail(item_key, "接收流已关闭");
                return Err(anyhow!("接收流已关闭"));
            }
        };
        let PullSink {
            mode,
            received: total_received,
            net_received,
            ..
        } = sink;
        if !get_str(&end, "error").is_empty() {
            let error = get_str(&end, "error");
            let mut sink = PullSink {
                mode,
                received: total_received,
                net_received,
                item_key: item_key.to_string(),
            };
            sink.keep_partial();
            self.host.items().fail(item_key, &error);
            return Err(anyhow!(error));
        }
        if get_i64(&end, "size") != 0 && get_i64(&end, "size") != total_received {
            let mut sink = PullSink {
                mode,
                received: total_received,
                net_received,
                item_key: item_key.to_string(),
            };
            sink.keep_partial();
            self.host
                .items()
                .fail(item_key, "接收字节数与对端声明不符");
            return Err(anyhow!("接收字节数与对端声明不符"));
        }
        let digest;
        // 断点文件要等原子提交成功后才删除：磁盘满、目标被占用、大小写冲突等
        // 提交前错误都保留已下载的断点，下次不必重新传整个文件。
        let mut resume_partial: Option<crate::resume::PartialFile> = None;
        let mut writer = match mode {
            SinkMode::Atomic { mut writer, hasher } => {
                let value = hex::encode(hasher.finalize());
                if value != action.hash {
                    writer.abort();
                    self.host.items().fail(item_key, "哈希校验失败");
                    return Err(anyhow!("哈希校验失败"));
                }
                digest = value;
                writer
            }
            SinkMode::Resume(mut partial) => {
                if !get_str(&end, "hash").is_empty() && get_str(&end, "hash") != action.hash {
                    partial.discard();
                    self.host.items().fail(item_key, "哈希校验失败");
                    return Err(anyhow!("哈希校验失败"));
                }
                if total_received != action.size || !partial.is_complete() {
                    partial.keep();
                    self.host
                        .items()
                        .fail(item_key, "接收字节数与文件大小不符");
                    return Err(anyhow!("接收字节数与文件大小不符"));
                }
                let mut writer = match AtomicWriter::new(&dest) {
                    Ok(writer) => writer,
                    Err(err) => {
                        partial.keep();
                        self.host
                            .items()
                            .fail(item_key, &format!("创建临时文件失败: {err}"));
                        return Err(anyhow!(err));
                    }
                };
                if let Err(err) = partial.copy_into(&mut writer) {
                    writer.abort();
                    let detail = err.to_string();
                    if detail.contains("哈希校验失败") {
                        partial.discard();
                        self.host.items().fail(item_key, "哈希校验失败");
                        return Err(anyhow!("哈希校验失败"));
                    }
                    partial.keep();
                    self.host
                        .items()
                        .fail(item_key, &format!("组装断点文件失败: {detail}"));
                    return Err(anyhow!(err));
                }
                digest = action.hash.clone();
                resume_partial = Some(partial);
                writer
            }
        };
        self.host.items().status(item_key, "verifying");

        if let Some(collision) = case_collision(&dest) {
            writer.abort();
            let error = format!(
                "大小写冲突：磁盘上已有 {}，请人工统一",
                collision
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
            self.host.items().fail(item_key, &error);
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
                    writer.abort();
                    self.host.items().fail(item_key, &err);
                    return Err(anyhow!(err));
                }
            }
        } else {
            None
        };
        if let Err(err) = writer.commit(Some(mtime_ns)) {
            self.host.items().fail(item_key, &err.to_string());
            return Err(anyhow!(err));
        }
        if let Some(mut partial) = resume_partial.take() {
            partial.discard();
        }

        if let Some(conflict) = &conflict_rel {
            self.stats.conflicts.fetch_add(1, Ordering::Relaxed);
            self.host.store().add_conflict(
                &folder.id,
                &action.path,
                conflict,
                &self.peer.device_id,
            )?;
            let registered: std::collections::HashSet<String> = self
                .host
                .store()
                .conflict_paths(&folder.id, &action.path)
                .unwrap_or_default()
                .into_iter()
                .collect();
            let removed = prune_conflicts(
                Path::new(&folder.path),
                &action.path,
                self.cfg.max_conflicts,
                &registered,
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
        // 拉回来的是一个本机也删过的文件：清墓碑并进入保护窗口，
        // 防止其他设备继续按旧墓碑要求删除。
        if self
            .host
            .store()
            .get_tombstone(&folder.id, &action.path)?
            .is_some()
        {
            self.host.store().remove_tombstone(&folder.id, &action.path)?;
            self.host.store().mark_revived(&folder.id, &action.path)?;
        }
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
            .fetch_add(net_received as u64, Ordering::Relaxed);
        self.host.items().finish(
            item_key,
            if conflict_rel.is_some() { "conflict" } else { "done" },
            "",
        );
        Ok(())
    }

    fn abort_pull(&self, sid: u32) {
        if let Some(mut sink) = self.pull_sinks.lock().unwrap().remove(&sid) {
            sink.keep_partial();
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
        let _guard = ItemGuard::new(self.host.items(), &item_key);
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
        let _guard = ItemGuard::new(self.host.items(), &item_key);
        let waiter = self.register_waiter("delete", &action.path);
        // 带上这次删除的落墓碑时间：对端据此区分“旧的删除意图”和
        // “用户恢复之后又发起的删除”。旧对端没有该字段，按旧行为处理。
        let deleted_at = self
            .host
            .store()
            .get_tombstone(&folder.id, &action.path)?
            .map(|tomb| tomb.deleted_at_ns)
            .unwrap_or_else(now_ns);
        self.send_json(
            &json!({
                "type": "delete",
                "folder_id": folder.id,
                "path": action.path,
                "hash": action.hash,
                "deleted_at": deleted_at,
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
            self.host.store().add_tombstone(
                &folder.id,
                &action.path,
                &action.hash,
                Some(deleted_at),
            )?;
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
    /// 响应方收到 `bye` 后，对本轮所有共享且授权的文件夹记为「最近同步」。
    ///
    /// 不能只遍历 `seen_folders`：双方摘要一致时发起方会跳过 manifest_req/plan，
    /// 响应方 seen_folders 为空，若因此不写 last_sync，界面会永远停在「待同步」。
    fn record_synced_folders(&self) {
        let failed = self.failed_folders.lock().unwrap().clone();
        for folder in self.shared_folders() {
            if failed.contains(&folder.id) {
                continue;
            }
            if let Err(err) = self.host.mark_folder_synced(&folder.id) {
                if cfg!(debug_assertions) {
                    self.host
                        .log("DEBUG", &format!("记录最近同步失败（{}）：{err}", folder.id));
                }
            }
        }
        self.seen_folders.lock().unwrap().clear();
    }

    pub fn run_responder(self: &Arc<Self>) -> Result<()> {
        self.start();
        if !self.peer.supports_share() {
            // 旧协议没有邀请流程，按旧语义直接放行本地待接受设备。
            self.host.promote_pending_peer(&self.peer);
        }
        'responder: loop {
            if self.closed.load(Ordering::SeqCst) {
                break;
            }
            let msg = loop {
                if self.closed.load(Ordering::SeqCst) {
                    break 'responder;
                }
                match self.control_message(Duration::from_secs(30)) {
                    Ok(msg) => break msg,
                    Err(err) => {
                        // control 队列只装清单/计划类消息，文件块、ack、心跳都不进它：
                        // 长传输期间由文件块/ack 刷新 last_business_activity 续活；
                        // 纯心跳 ping/pong 不刷新它，因此对端业务假死满 600s 仍会收尾释放文件夹锁。
                        let idle_secs = self
                            .last_business_activity
                            .lock()
                            .unwrap()
                            .elapsed()
                            .as_secs();
                        let fatal = self.closed.load(Ordering::SeqCst)
                            || self.error.lock().unwrap().is_some()
                            || idle_secs >= 600;
                        if fatal {
                            self.host.log("DEBUG", &format!("响应方会话收尾：{err}"));
                            break 'responder;
                        }
                    }
                }
            };
            match get_str(&msg, "type").as_str() {
                "bye" => {
                    // 会话正常结束：响应方也更新「最近同步」，否则界面会
                    // 一直显示“待同步”（发起方才有机会写 last_sync）。
                    // 发起方明确上报跳过的文件夹（本地抢锁失败/本地扫描失败）不能误标已同步。
                    if let Some(rows) = msg.get("skipped_folders").and_then(|v| v.as_array()) {
                        let mut failed = self.failed_folders.lock().unwrap();
                        for v in rows.iter().filter_map(|x| x.as_str()) {
                            if !v.is_empty() {
                                failed.insert(v.to_string());
                            }
                        }
                    }
                    self.record_synced_folders();
                    break;
                }
                "share_hello" => {
                    // 发起方会等 share_done；先把本地待发的共享消息全部发出。
                    if let Err(err) = self.flush_share_messages() {
                        self.host
                            .log("WARNING", &format!("发送共享邀请失败：{err}"));
                    }
                    let _ = self.send_json(&json!({"type": "share_done"}), false);
                }
                "manifest_req" => {
                    let folder_id = get_str(&msg, "folder_id");
                    // 先校验当前实时授权，再抢文件夹会话锁：未授权/已暂停/已移除的
                    // folder_id 不能占用会话槽位，避免被用来阻塞合法同步。
                    if let Err(err) = self.authorized_folder(&folder_id) {
                        let _ = self.send_json(
                            &json!({"type": "error", "message": err.to_string(), "folder_id": folder_id}),
                            false,
                        );
                        continue;
                    }
                    if !folder_id.is_empty() {
                        self.seen_folders.lock().unwrap().insert(folder_id.clone());
                    }
                    // v3 起启用文件夹级会话互斥：同一文件夹可能同时被另一
                    // 台设备同步（本机既可能是发起方也可能是响应方）。抢不到
                    // 会话权就明确告诉对端跳过，而不是基于互相踩踏的状态硬跑。
                    // 旧对端不认识 folder_busy，继续走原来的并行路径。
                    if self.peer.supports_folder_sessions() {
                        let already_held = self
                            .held_folders
                            .lock()
                            .unwrap()
                            .contains(&folder_id);
                        if !already_held {
                            if !self.host.begin_folder_session(&folder_id) {
                                // 文件夹被另一台设备占用而跳过：记为失败，收尾时不能把
                                // 它误记为「已同步」。
                                self.failed_folders
                                    .lock()
                                    .unwrap()
                                    .insert(folder_id.clone());
                                let _ = self.send_json(
                                    &json!({"type": "folder_busy", "folder_id": folder_id}),
                                    false,
                                );
                                continue;
                            }
                            self.held_folders
                                .lock()
                                .unwrap()
                                .insert(folder_id.clone());
                        }
                    }
                    let filter: Option<HashSet<String>> = msg
                        .get("buckets")
                        .and_then(|v| v.as_array())
                        .map(|rows| {
                            rows.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect()
                        });
                    let this = Arc::clone(self);
                    self.spawn_control(move || {
                        this.send_manifest(&folder_id, filter);
                    });
                }
                "plan" => {
                    let folder_id = get_str(&msg, "folder_id");
                    if !folder_id.is_empty() {
                        self.seen_folders.lock().unwrap().insert(folder_id.clone());
                    }
                    let count = get_i64(&msg, "count").max(
                        msg.get("actions")
                            .and_then(|v| v.as_array())
                            .map(|a| a.len() as i64)
                            .unwrap_or(0),
                    );
                    // 空闲时每个拨号周期都会收到“计划 0 项”，不记日志；只在
                    // 真有同步动作时记录，避免活动日志每 5 秒重复刷屏。
                    if count > 0 {
                        self.host.log(
                            "INFO",
                            &format!("[{}] 对端计划 {} 项", get_str(&msg, "folder_id"), count),
                        );
                    }
                }
                _ => {}
            }
        }
        self.close();
        Ok(())
    }

    fn send_manifest(&self, folder_id: &str, buckets: Option<HashSet<String>>) {
        let result = (|| -> Result<()> {
            let folder = self.authorized_folder(folder_id)?;
            let scan = self.host.ensure_manifest(&folder)?;
            let known: HashSet<String> = self
                .host
                .store()
                .list_files(&folder.id)?
                .into_keys()
                .collect();
            let allow = |path: &str| match &buckets {
                Some(set) => set.contains(&crate::store::bucket_of(path)),
                None => true,
            };
            let mut entries: Vec<Value> = Vec::with_capacity(scan.manifest.len());
            let mut cleared: HashSet<String> = HashSet::new();
            let local_tombs = self.host.store().list_tombstones(&folder.id)?;
            for (path, entry) in &scan.manifest {
                // 已有墓碑又出现在磁盘上 = 用户恢复/手动放回：即使扫描
                // 已把文件写回台账，也要告诉对端“这是重新出现的文件”，
                // 让对端拉取而不是继续按旧墓碑删除。
                let seen = known.contains(path) && !local_tombs.contains_key(path);
                if allow(path) {
                    entries.push(json!([path, entry.size, entry.mtime_ns, entry.hash, seen]));
                }
                if !seen {
                    // 文件在删除之后重新出现（回收区恢复/手动放回）：清掉
                    // 本机旧墓碑、开启保护窗口，并让对端知道它应当拉取
                    // 而不是继续删除。未请求的桶也照常维护台账。
                    if local_tombs.contains_key(path) {
                        let _ = self.host.store().mark_revived(&folder.id, path);
                        let _ = self.host.store().remove_tombstone(&folder.id, path);
                        cleared.insert(path.clone());
                    }
                }
            }
            // P0-23 规则变更不删除：本机已忽略/超限/按规则排除的路径，旧墓碑一律不外发，
            // 避免对端不忽略该路径时把我们因忽略而隐藏的旧墓碑当成删除指令。
            let matcher = self.host.matcher_for(&folder);
            let tomb_allowed = |tomb: &crate::store::Tombstone| -> bool {
                allow(&tomb.relpath)
                    && !matcher.ignored_path(&tomb.relpath, tomb.size.max(0) as u64)
                    && !is_excluded_tree(&scan.excluded, &tomb.relpath)
            };
            let tombs: Vec<Value> = local_tombs
                .values()
                .filter(|tomb| !cleared.contains(&tomb.relpath) && tomb_allowed(tomb))
                .map(|tomb| json!([tomb.relpath, tomb.deleted_at_ns, tomb.last_hash]))
                .collect();
            let pages = ((entries.len() + MANIFEST_PAGE - 1) / MANIFEST_PAGE).max(1);
            // v2：只有对端也支持目录清单时才发送 dirs，老对端不会看到。
            let send_dirs = self.peer.supports_dirs();
            let dirs: Vec<Value> = if send_dirs {
                scan.dirs
                    .iter()
                    .filter(|(path, _)| allow(path))
                    .map(|(path, mtime)| json!([path, mtime]))
                    .collect()
            } else {
                Vec::new()
            };
            let dir_tombs: Vec<Value> = if send_dirs {
                self.host
                    .store()
                    .list_dir_tombstones(&folder.id)?
                    .into_iter()
                    .filter(|(path, _)| {
                        allow(path)
                            && !matcher.ignored_dir_path(path)
                            && !is_excluded_tree(&scan.excluded, path)
                    })
                    .map(|(path, deleted_at)| json!([path, deleted_at]))
                    .collect()
            } else {
                Vec::new()
            };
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
                        "dirs": if first { dirs.clone() } else { Vec::<Value>::new() },
                        "dir_tombstones": if first { dir_tombs.clone() } else { Vec::<Value>::new() },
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
        let item_key = self.host.items().begin(
            &folder.id,
            &folder.name,
            &relpath,
            "down",
            &self.peer.device_id,
            &self.peer.device_name,
            size,
        );
        let mut guard = ItemGuard::new(self.host.items(), &item_key);
        self.host.items().status(&item_key, "transferring");
        let blocks: Option<Vec<String>> = msg.get("blocks").and_then(|v| v.as_array()).map(|rows| {
            rows.iter()
                .map(|v| v.as_str().unwrap_or("").to_string())
                .collect()
        });
        let use_resume = self.peer.supports_v5() && size >= crate::resume::MIN_RESUME_SIZE && blocks.is_some();
        let (mode, received) = if use_resume {
            let blocks = blocks.unwrap_or_default();
            if blocks.len() != crate::resume::block_count(size) {
                return Err(anyhow!("块数量与文件大小不匹配"));
            }
            let expected_hash = get_str(msg, "hash");
            let partial = crate::resume::PartialFile::prepare(
                &self.resume_root(),
                &folder.id,
                &relpath,
                &expected_hash,
                size,
                &blocks,
            )?;
            let need = partial.need().to_vec();
            let base = partial.progress_base();
            self.send_json(
                &json!({"type": "push_need", "sid": sid, "need": need}),
                false,
            )?;
            if base > 0 {
                self.host.items().advance(&item_key, base);
            }
            (PushMode::Resume(partial), base)
        } else {
            let writer = AtomicWriter::new(&dest).map_err(|err| {
                anyhow!(
                    "无法写入共享目录（可能是只读或没有写权限）: {err}"
                )
            })?;
            (
                PushMode::Atomic {
                    writer,
                    hasher: new_hasher(),
                },
                0,
            )
        };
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
                base_received: if use_resume { received } else { 0 },
                mode,
                received,
                item_key,
            },
        );
        guard.disarm();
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
        let net_received = (received - sink.base_received).max(0);
        let (mut ok, mut error, conflict_rel) = sink.finalize();
        if ok {
            let store = self.host.store();
            let stored = (|| -> Result<()> {
                store.upsert_file(&folder_id, &relpath, expected_size, mtime_ns, &expected_hash)?;
                store.set_base(&folder_id, &relpath, &expected_hash, &self.peer.device_id)?;
                // 恢复标记与冲突登记都属于同步结果的一部分：失败时不能 ack 成功，
                // 否则会留下“文件在盘上、台账没登记”的不一致（冲突副本不在 UI/清理集合里）。
                if store.get_tombstone(&folder_id, &relpath)?.is_some() {
                    store.mark_revived(&folder_id, &relpath)?;
                }
                store.remove_tombstone(&folder_id, &relpath)?;
                if let Some(conflict) = &conflict_rel {
                    store.add_conflict(
                        &folder_id,
                        &relpath,
                        conflict,
                        &self.peer.device_id,
                    )?;
                }
                store.add_history(
                    &folder_id,
                    &relpath,
                    "down",
                    "ok",
                    expected_size,
                    &self.peer.device_name,
                )?;
                Ok(())
            })();
            if let Err(err) = stored {
                // 台账写入失败时绝不能 ack 成功：否则文件在磁盘上、台账里没有，
                // 下一轮会被当成不存在或被当成“新文件”。
                ok = false;
                error = format!("写入同步台账失败: {err}");
            }
        }
        if ok {
            let store = self.host.store();
            self.stats.pulled.fetch_add(1, Ordering::Relaxed);
            self.stats
                .bytes_received
                .fetch_add(net_received as u64, Ordering::Relaxed);
            if let Some(conflict) = &conflict_rel {
                self.stats.conflicts.fetch_add(1, Ordering::Relaxed);
                let registered: std::collections::HashSet<String> = store
                    .conflict_paths(&folder_id, &relpath)
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                let removed = prune_conflicts(
                    &root,
                    &relpath,
                    self.cfg.max_conflicts,
                    &registered,
                );
                if !removed.is_empty() {
                    match store.remove_conflicts_by_paths(&folder_id, &removed) {
                        Ok(_) => self.host.log(
                            "INFO",
                            &format!(
                                "冲突副本超过上限，清理最旧的 {} 个（{relpath}）",
                                removed.len()
                            ),
                        ),
                        Err(err) => self.host.log(
                            "ERROR",
                            &format!(
                                "冲突副本已清理 {} 个但移除台账登记失败（{relpath}）：{err}",
                                removed.len()
                            ),
                        ),
                    }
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
            self.failed_folders.lock().unwrap().insert(folder_id.clone());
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
        // 协议阶段：决定出错时回复哪种消息；发错类型会让拉取方等到自己的
        // 固定超时（60 秒或 15 分钟）才失败，还显示成超时而不是真实原因。
        let mut phase = "meta";
        let result = (|| -> Result<()> {
            let folder = self.authorized_folder(&get_str(msg, "folder_id"))?;
            let relpath = get_str(msg, "path");
            let src = safe_join(Path::new(&folder.path), &relpath).map_err(|e| anyhow!(e))?;
            let meta = std::fs::metadata(&src)?;
            if self.locally_ignored(&folder, &relpath, meta.len() as i64) {
                self.failed_folders
                    .lock()
                    .unwrap()
                    .insert(folder.id.clone());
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
            let size = meta.len() as i64;
            let resume = get_bool(msg, "resume")
                && self.peer.supports_v5()
                && size >= crate::resume::MIN_RESUME_SIZE;
            phase = if resume { "plan" } else { "end" };
            let sent;
            let digest;
            if resume {
                let (blocks, whole) = crate::resume::scan_blocks(&src)?;
                let post = std::fs::metadata(&src)?;
                if post.len() != meta.len()
                    || crate::scanner::mtime_ns(&post) != crate::scanner::mtime_ns(&meta)
                {
                    self.failed_folders
                        .lock()
                        .unwrap()
                        .insert(folder.id.clone());
                    self.send_json(
                        &json!({"type": "pull_plan", "sid": sid, "error": "文件在传输中变化"}),
                        false,
                    )?;
                    self.host
                        .items()
                        .fail_status(&key, "文件在传输中变化，等待下一轮", "skipped");
                    return Ok(());
                }
                let waiter = self.register_waiter("pullneed", &sid.to_string());
                self.send_json(
                    &json!({
                        "type": "pull_plan",
                        "sid": sid,
                        "block_size": crate::resume::BLOCK_SIZE,
                        "size": size,
                        "blocks": blocks,
                    }),
                    false,
                )?;
                phase = "end";
                let need_msg = match waiter.recv_timeout(resume_timeout_for_size(size)) {
                    Ok(WaiterMsg::Value(value)) => value,
                    Ok(WaiterMsg::Error(err)) => return Err(anyhow!(err)),
                    Err(_) => {
                        self.waiters
                            .lock()
                            .unwrap()
                            .remove(&format!("pullneed:{sid}"));
                        return Err(anyhow!("等待对端块请求超时"));
                    }
                };
                if get_bool(&need_msg, "cancel") {
                    // 对端主动取消属于正常跳过而非同步故障：不记入 failed_folders、不写失败项、
                    // 不向外发错误 pull_end，避免 bye 时本文件夹被误判未同步。
                    self.host
                        .items()
                        .fail_status(&key, "对端取消了本次拉取", "skipped");
                    return Ok(());
                }
                if get_str(&need_msg, "type") == "ack" && !get_bool(&need_msg, "ok") {
                    return Err(anyhow!(non_empty(&get_str(&need_msg, "error"), "对端拒绝")));
                }
                let mut need: Vec<usize> = need_msg
                    .get("need")
                    .and_then(|v| v.as_array())
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|v| v.as_u64().map(|n| n as usize))
                            .collect()
                    })
                    .unwrap_or_default();
                need.sort_unstable();
                need.dedup();
                if need.iter().any(|&idx| idx >= blocks.len()) {
                    return Err(anyhow!("对端请求了无效块"));
                }
                let reused: i64 = size
                    - need
                        .iter()
                        .map(|&idx| crate::resume::block_len(size, idx) as i64)
                        .sum::<i64>();
                let mut progress = reused;
                if reused > 0 {
                    self.host.items().advance(&key, progress);
                }
                let mut file = std::fs::File::open(&src)?;
                let mut buf = vec![0u8; self.cfg.chunk_size.max(4096)];
                let mut sent_mut = 0i64;
                for idx in need {
                    file.seek(SeekFrom::Start(
                        idx as u64 * crate::resume::BLOCK_SIZE as u64,
                    ))?;
                    let mut left = crate::resume::block_len(size, idx);
                    while left > 0 {
                        let want = left.min(buf.len());
                        let n = file.read(&mut buf[..want])?;
                        if n == 0 {
                            return Err(anyhow!("读取文件提前结束"));
                        }
                        self.send_chunk(sid, &buf[..n])?;
                        sent_mut += n as i64;
                        progress += n as i64;
                        left -= n;
                        self.host.items().advance(&key, progress);
                    }
                    self.flush()?;
                }
                sent = sent_mut;
                digest = whole;
            } else {
                let mut file = std::fs::File::open(&src)?;
                let mut hasher = new_hasher();
                let mut sent_mut = 0i64;
                let mut buf = vec![0u8; self.cfg.chunk_size];
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    Update::update(&mut hasher, &buf[..n]);
                    sent_mut += n as i64;
                    self.send_chunk(sid, &buf[..n])?;
                    self.host.items().advance(&key, sent_mut);
                    let boundary = self.cfg.chunk_size as i64 * 4;
                    if boundary > 0 && sent_mut % boundary < self.cfg.chunk_size as i64 {
                        self.flush()?;
                    }
                }
                sent = sent_mut;
                digest = hex::encode(hasher.finalize());
            }
            let post = std::fs::metadata(&src)?;
            if post.len() != meta.len()
                || crate::scanner::mtime_ns(&post) != crate::scanner::mtime_ns(&meta)
            {
                self.failed_folders
                    .lock()
                    .unwrap()
                    .insert(folder.id.clone());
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
                    "size": if resume { size } else { sent },
                    "hash": digest,
                }),
                false,
            )?;
            let _ = self.host.store().add_history(
                &folder.id,
                &relpath,
                "up",
                "ok",
                sent,
                &self.peer.device_name,
            );
            self.stats.pushed.fetch_add(1, Ordering::Relaxed);
            self.stats
                .bytes_sent
                .fetch_add(sent as u64, Ordering::Relaxed);
            self.host.items().finish(&key, "done", "");
            Ok(())
        })();
        if let Err(err) = &result {
            let folder_id = get_str(msg, "folder_id");
            if !folder_id.is_empty() {
                self.failed_folders.lock().unwrap().insert(folder_id);
            }
            if let Some(key) = &item_key {
                self.host.items().fail(key, &err.to_string());
            }
            let detail = if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                "文件已不存在".to_string()
            } else {
                err.to_string()
            };
            let reply_type = match phase {
                "meta" => "pull_meta",
                "plan" => "pull_plan",
                _ => "pull_end",
            };
            let _ = self.send_json(
                &json!({"type": reply_type, "sid": sid, "error": detail}),
                false,
            );
        }
    }

    fn apply_remote_delete(&self, msg: &Value) {
        let path = get_str(msg, "path");
        let folder_id = get_str(msg, "folder_id");
        let expected_hash = get_str(msg, "hash");
        let request_deleted_at = msg.get("deleted_at").and_then(|v| v.as_i64());
        let result = (|| -> Result<bool> {
            let folder = self.authorized_folder(&folder_id)?;
            if !Path::new(&folder.path).is_dir() {
                // 共享根目录暂时不可用（移动盘拔出/网络盘断开/目录被改名）时
                // 不能当作“文件已不存在”确认删除，否则台账删除后文件还会复活。
                self.send_delete_ack(&path, false, "共享文件夹不可用")?;
                return Ok(false);
            }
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
                // 用户刚恢复的文件：只有在保护窗口内、且对端拿的是“恢复之前
                // 的旧墓碑”时才拒绝；恢复之后对端重新发起的删除照常执行。
                if let Some(revived_at) = self.host.store().revived_at(&folder.id, &path)? {
                    let fresh = now_ns() - revived_at <= REVIVED_WINDOW_NS;
                    let stale_request = stale_delete_request(request_deleted_at, revived_at);
                    if fresh && stale_request {
                        self.send_delete_ack(&path, false, "本地文件刚恢复，保留本地版本")?;
                        return Ok(false);
                    }
                }
                // 磁盘上有、台账里没有 = 删除后重新出现，同样保留。
                if record.is_none() {
                    self.send_delete_ack(&path, false, "本地文件刚恢复，保留本地版本")?;
                    return Ok(false);
                }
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
            }
            self.host.store().delete_file(&folder.id, &path)?;
            self.host.store().add_tombstone(
                &folder.id,
                &path,
                &expected_hash,
                Some(request_deleted_at.unwrap_or_else(now_ns)),
            )?;
            self.host.invalidate_scan_digest(&folder.id);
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

    fn send_dir_ack(&self, kind: &str, path: &str, ok: bool, error: &str) -> Result<()> {
        self.send_json(
            &json!({"type": format!("{kind}_ack"), "path": path, "ok": ok, "error": error}),
            false,
        )
    }

    /// 对端请求创建目录。幂等：已存在即成功。
    fn apply_remote_mkdir(&self, msg: &Value) {
        let path = get_str(msg, "path");
        let folder_id = get_str(msg, "folder_id");
        let result = (|| -> Result<bool> {
            let folder = self.authorized_folder(&folder_id)?;
            if self.host.matcher_for(&folder).ignored_dir_path(&path) {
                self.send_dir_ack("mkdir", &path, false, "本机忽略该目录")?;
                return Ok(false);
            }
            let dest = safe_join(Path::new(&folder.path), &path).map_err(|e| anyhow!(e))?;
            if dest.is_dir() {
                self.send_dir_ack("mkdir", &path, true, "")?;
                return Ok(true);
            }
            if dest.exists() {
                self.send_dir_ack("mkdir", &path, false, "同名路径已存在且不是目录")?;
                return Ok(false);
            }
            match std::fs::create_dir_all(&dest) {
                Ok(()) => {
                    self.host.store().remove_dir_tombstone(&folder.id, &path)?;
                    self.host.log(
                        "DEBUG",
                        &format!("[{}] 响应创建目录 {}", folder.name, path),
                    );
                    self.send_dir_ack("mkdir", &path, true, "")?;
                    Ok(true)
                }
                Err(err) => {
                    self.send_dir_ack("mkdir", &path, false, &err.to_string())?;
                    Ok(false)
                }
            }
        })();
        if let Err(err) = result {
            let message = err.to_string();
            let _ = self.send_dir_ack("mkdir", &path, false, &message);
        }
    }

    /// 对端请求删除目录：只删空目录，任何失败都原样回报，不递归。
    fn apply_remote_rmdir(&self, msg: &Value) {
        let path = get_str(msg, "path");
        let folder_id = get_str(msg, "folder_id");
        let result = (|| -> Result<bool> {
            let folder = self.authorized_folder(&folder_id)?;
            if self.host.matcher_for(&folder).ignored_dir_path(&path) {
                self.send_dir_ack("rmdir", &path, false, "本机忽略该目录")?;
                return Ok(false);
            }
            let dest = safe_join(Path::new(&folder.path), &path).map_err(|e| anyhow!(e))?;
            if !dest.is_dir() {
                // 已经不存在：视为成功，避免对端反复重试。
                self.send_dir_ack("rmdir", &path, true, "")?;
                return Ok(true);
            }
            match std::fs::remove_dir(&dest) {
                Ok(()) => {
                    self.host.store().delete_dir(&folder.id, &path)?;
                    self.host.store().add_dir_tombstone(&folder.id, &path, None)?;
                    self.host.log(
                        "DEBUG",
                        &format!("[{}] 响应删除空目录 {}", folder.name, path),
                    );
                    self.send_dir_ack("rmdir", &path, true, "")?;
                    Ok(true)
                }
                Err(err) => {
                    // 非空/占用都保留，绝不对目录做递归删除。
                    self.send_dir_ack("rmdir", &path, false, &format!("目录非空或正被占用: {err}"))?;
                    Ok(false)
                }
            }
        })();
        if let Err(err) = result {
            let message = err.to_string();
            let _ = self.send_dir_ack("rmdir", &path, false, &message);
        }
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
    fn recovered_file_pushes_instead_of_being_deleted_again() {
        let mut local = HashMap::new();
        local.insert("a".to_string(), view(1, 10, "h1"));
        let remote = HashMap::new();
        let mut tombs = HashMap::new();
        tombs.insert("a".to_string(), (1, "h1".to_string()));
        let recovered: HashSet<String> = ["a".to_string()].into_iter().collect();
        let (actions, _) = decide_with_recovered(
            &local,
            &remote,
            &HashMap::new(),
            &tombs,
            &BTreeMap::new(),
            1_000,
            &HashSet::new(),
            &HashSet::new(),
            &recovered,
            &HashSet::new(),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].op, "push");
        assert!(!actions[0].conflict);
        assert!(actions[0].revived);
    }

    #[test]
    fn remote_reappeared_file_is_pulled_instead_of_deleted() {
        let local = HashMap::new();
        let tomb_at = 10_000_000_000_000_i64;
        let mut remote = HashMap::new();
        // 内容与墓碑一致、时间戳甚至更旧，但对端清单声明“台账里没有”。
        remote.insert("a".to_string(), view(1, tomb_at - 5, "h1"));
        let mut tombs = HashMap::new();
        tombs.insert("a".to_string(), (tomb_at, "h1".to_string()));
        let unseen: HashSet<String> = ["a".to_string()].into_iter().collect();
        let (actions, _) = decide_with_recovered(
            &local,
            &remote,
            &tombs,
            &HashMap::new(),
            &BTreeMap::new(),
            1_000,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &unseen,
        );
        assert_eq!(actions[0].op, "pull");
    }

    #[test]
    fn stale_delete_request_distinguishes_old_and_new_intent() {
        assert!(stale_delete_request(None, 100));
        assert!(stale_delete_request(Some(100), 100));
        assert!(stale_delete_request(Some(99), 100));
        // 恢复之后重新发起的删除（deleted_at 晚于 revived_at）必须照常生效，
        // 不能再按 CLOCK_SKEW_NS 放宽——否则恢复后几分钟内的正常删除都会被拒。
        assert!(!stale_delete_request(Some(101), 100));
        assert!(!stale_delete_request(Some(100 + CLOCK_SKEW_NS), 100));
    }

    #[test]
    fn revived_remote_file_newer_than_tombstone_is_pulled() {
        let local = HashMap::new();
        let tomb_at = 10_000_000_000_000_i64;
        let mut remote = HashMap::new();
        remote.insert(
            "a".to_string(),
            view(1, tomb_at + CLOCK_SKEW_NS + 1, "h1"),
        );
        let mut tombs = HashMap::new();
        tombs.insert("a".to_string(), (tomb_at, "h1".to_string()));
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
        assert_eq!(actions[0].op, "pull");

        // 同样的内容、旧时间戳：仍按删除意图传播删除。
        let mut old_remote = HashMap::new();
        old_remote.insert("a".to_string(), view(1, tomb_at - 1, "h1"));
        let (actions, _) = decide(
            &local,
            &old_remote,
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

    fn dir_set(items: &[&str]) -> BTreeMap<String, i64> {
        items.iter().map(|s| (s.to_string(), 1_000)).collect()
    }

    fn dir_tombs(items: &[(&str, i64)]) -> HashMap<String, i64> {
        items
            .iter()
            .map(|(path, ts)| (path.to_string(), *ts))
            .collect()
    }

    #[test]
    fn mkdir_local_for_new_remote_dirs() {
        let local = dir_set(&["keep"]);
        let remote = dir_set(&["keep", "new", "new/sub"]);
        let actions = decide_dirs(
            &local,
            &remote,
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions.len(), 2);
        assert!(actions.iter().all(|a| a.op == "mkdir_local"));
        let paths: Vec<&str> = actions.iter().map(|a| a.path.as_str()).collect();
        assert_eq!(paths, vec!["new", "new/sub"], "父目录必须先于子目录");
    }

    #[test]
    fn mkdir_remote_for_local_only_dirs() {
        let local = dir_set(&["new", "new/sub"]);
        let remote = dir_set(&[]);
        let actions = decide_dirs(
            &local,
            &remote,
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions.len(), 2);
        assert!(actions.iter().all(|a| a.op == "mkdir_remote"));
        let paths: Vec<&str> = actions.iter().map(|a| a.path.as_str()).collect();
        assert_eq!(paths, vec!["new", "new/sub"]);
    }

    #[test]
    fn tombstone_only_affects_the_tombstoned_path() {
        let local = dir_set(&["keep", "full"]);
        let remote = dir_set(&["keep"]);
        // 远端有 full 的墓碑；keep 不受影响（双方都有），full 尝试删但执行层
        // 的非递归 remove_dir 会保护非空目录。
        let remote_tombs = dir_tombs(&[("full", 1_000)]);
        let actions = decide_dirs(
            &local,
            &remote,
            &HashMap::new(),
            &remote_tombs,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].path, "full");
        assert_eq!(actions[0].op, "rmdir_local");
    }

    #[test]
    fn rmdir_local_for_empty_old_dir_with_remote_tombstone() {
        let local = dir_set(&["gone"]);
        let remote = dir_set(&[]);
        let remote_tombs = dir_tombs(&[("gone", 2_000)]);
        let actions = decide_dirs(
            &local,
            &remote,
            &HashMap::new(),
            &remote_tombs,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].op, "rmdir_local");
    }

    #[test]
    fn non_empty_dir_is_protected_by_non_recursive_rmdir() {
        // 裁决层对墓碑一律尝试 rmdir_local；执行层用非递归 remove_dir，
        // 非空目录会失败并保留，随后文件同步把内容推回对端。
        let local = dir_set(&["full"]);
        let remote = dir_set(&[]);
        let remote_tombs = dir_tombs(&[("full", 1_000)]);
        let actions = decide_dirs(
            &local,
            &remote,
            &HashMap::new(),
            &remote_tombs,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].op, "rmdir_local");
        assert!(
            actions.iter().all(|a| !a.op.contains("recursive")),
            "绝不产生递归删除动作"
        );
    }

    #[test]
    fn rmdir_remote_for_dir_locally_deleted() {
        // 本机有 gone 的墓碑、远端仍有该目录 → 请求对端删除。
        let local = dir_set(&[]);
        let remote = dir_set(&["gone"]);
        let local_tombs = dir_tombs(&[("gone", 5_000)]);
        let actions = decide_dirs(
            &local,
            &remote,
            &local_tombs,
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].op, "rmdir_remote");
    }

    #[test]
    fn remote_recreated_dir_survives_local_tombstone() {
        // 远端目录明显晚于本机墓碑 → 对端删除后又重建，应保留。
        let local = dir_set(&[]);
        let mut remote = BTreeMap::new();
        remote.insert("recreated".to_string(), 10_000_000_000_000);
        let local_tombs = dir_tombs(&[("recreated", 1_000)]);
        let actions = decide_dirs(
            &local,
            &remote,
            &local_tombs,
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].op, "mkdir_local");
    }

    #[test]
    fn rmdir_deepest_first() {
        let local = dir_set(&["gone", "gone/sub", "gone/sub/deep"]);
        let remote = dir_set(&[]);
        let remote_tombs = dir_tombs(&[("gone", 2_000), ("gone/sub", 2_000), ("gone/sub/deep", 2_000)]);
        let actions = decide_dirs(
            &local,
            &remote,
            &HashMap::new(),
            &remote_tombs,
            &HashSet::new(),
            &HashSet::new(),
        );
        let paths: Vec<&str> = actions.iter().map(|a| a.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["gone/sub/deep", "gone/sub", "gone"],
            "删目录必须从深到浅"
        );
    }

    #[test]
    fn no_dir_actions_when_both_sides_equal() {
        let dirs = dir_set(&["a", "a/b"]);
        let actions = decide_dirs(
            &dirs,
            &dirs,
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
        );
        assert!(actions.is_empty());
    }

    #[test]
    fn suppression_prevents_dir_recreation() {
        let local = dir_set(&[]);
        let remote = dir_set(&["pending-del"]);
        let suppress: HashSet<String> = ["pending-del".to_string()].into_iter().collect();
        let actions = decide_dirs(
            &local,
            &remote,
            &HashMap::new(),
            &HashMap::new(),
            &suppress,
            &HashSet::new(),
        );
        assert!(
            actions.iter().all(|a| a.op != "mkdir_local"),
            "本地正在删除的目录不能被拉回来"
        );
    }

    #[test]
    fn finalize_timeout_scales_with_file_size() {
        assert_eq!(finalize_timeout_for_size(1024, 180).as_secs(), 180);
        assert_eq!(finalize_timeout_for_size(10 * 1024 * 1024, 900).as_secs(), 900);
        assert_eq!(
            finalize_timeout_for_size(8 * 1024 * 1024 * 1024, 180).as_secs(),
            3600
        );
        assert_eq!(
            finalize_timeout_for_size(1024 * 1024 * 1024, 180).as_secs(),
            632
        );
    }

    #[test]
    fn excluded_tree_and_tomb_ignore_filter_protect_p0_23() {
        let excluded: HashSet<String> = ["build".to_string(), "big.bin".to_string()].into_iter().collect();
        assert!(is_excluded_tree(&excluded, "big.bin"));
        assert!(is_excluded_tree(&excluded, "build/a.tmp"));
        assert!(!is_excluded_tree(&excluded, "build2/a.tmp"));
        assert!(!is_excluded_tree(&excluded, "normal.txt"));

        let matcher = crate::ignore::IgnoreMatcher::new(&["*.tmp".to_string(), "cache/".to_string()], 0);
        assert!(matcher.ignored_path("a.tmp", 0));
        assert!(matcher.ignored_path("cache/x.bin", 0));
        assert!(!matcher.ignored_path("normal.txt", 0));
        assert!(matcher.ignored_dir_path("cache"));
        assert!(!matcher.ignored_dir_path("src"));
    }


    #[test]
    fn fix_business_activity_ignores_ping_pong() {
        assert!(!is_business_frame(&Frame::Json(json!({"type": "ping"}))));
        assert!(!is_business_frame(&Frame::Json(json!({"type": "pong"}))));
        assert!(is_business_frame(&Frame::Json(json!({"type": "manifest_req", "folder_id": "f"}))));
        assert!(is_business_frame(&Frame::Json(json!({"type": "pull_need"}))));
        assert!(is_business_frame(&Frame::Chunk { sid: 3, data: vec![1, 2, 3] }));
    }

    #[test]
    fn fix_early_pull_cancel_delivered_to_late_waiter() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let c1 = std::net::TcpStream::connect(addr).unwrap();
        let (s1, _) = listener.accept().unwrap();
        let _keep_c1 = c1;
        let reader = crate::protocol::FrameReader::new(s1.try_clone().unwrap()).unwrap();
        let writer = crate::protocol::FrameWriter::new(s1).unwrap();

        let dir = crate::testutil::test_dir("engine-early-cancel");
        let mut cfg = crate::config::Config::new(dir.join("data"));
        cfg.ensure_identity();
        cfg.discovery_enabled = false;
        cfg.sync_port = crate::util::free_tcp_port().unwrap() as i64;
        let orch = crate::orchestrator::Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let host: Arc<dyn SyncHost> = orch as Arc<dyn SyncHost>;
        let peer = PeerInfo {
            device_id: "peer-e".into(), device_name: "P".into(), device_pub: String::new(),
            address: "127.0.0.1".into(), sync_port: 8788, folders: Vec::new(),
            digests: HashMap::new(), bucket_digests: HashMap::new(), protocol: crate::protocol::PROTOCOL_MAX,
            from_discovery: false, folders_known: false,
        };
        let session = SyncSession::new(host, reader, writer, peer, true);

        session.resolve("pullneed", "77", json!({"type": "pull_need", "sid": 77, "cancel": true}));
        assert_eq!(session.early_cancels.lock().unwrap().len(), 1, "早到 cancel 应被暂存而非丢弃");
        let rx = session.register_waiter("pullneed", "77");
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(WaiterMsg::Value(v)) => assert!(get_bool(&v, "cancel")),
            _ => panic!("迟注册的 pullneed waiter 应收到早到取消"),
        }
        assert!(session.early_cancels.lock().unwrap().is_empty(), "早到取消应被消费清空");
        session.resolve("pullneed", "78", json!({"type": "pull_need", "sid": 78, "need": [0]}));
        assert!(session.early_cancels.lock().unwrap().is_empty());
        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

}

//! 拨号器：发现/手动对端 → 建连 → 发起一次完整会话。
//!
//! 失败不做指数长退避：每个周期（默认 5s）重试一次。局域网里对端上线
//! 是秒级事件，长退避反而让同步显得“卡住”。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::engine::{SyncHost, SyncSession};
use crate::protocol::{client_handshake, FrameReader, FrameWriter, HandshakeParams, ProtocolError};
use crate::server::connect_with_timeout;
use crate::util::now_secs;

pub struct Dialer {
    host: Arc<dyn SyncHost>,
    interval: Duration,
    stop: Arc<AtomicBool>,
    retry_floor: f64,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Dialer {
    pub fn new(host: Arc<dyn SyncHost>, interval: Duration) -> Self {
        Self {
            host,
            interval,
            stop: Arc::new(AtomicBool::new(false)),
            retry_floor: 2.0,
            handle: Mutex::new(None),
        }
    }

    pub fn start(&self, wake: Arc<crate::orchestrator::Wake>) {
        let host = Arc::clone(&self.host);
        let stop = Arc::clone(&self.stop);
        let interval = self.interval;
        let retry_floor = self.retry_floor;
        // 内部状态移到线程里；Dialer 自身只保留生命周期。
        let busy = Arc::new(Mutex::new(HashSet::new()));
        let last_attempt = Arc::new(Mutex::new(HashMap::new()));
        let handle = std::thread::Builder::new()
            .name("lansync-dialer".into())
            .spawn(move || {
                let base = interval.as_secs_f64().max(0.2);
                let mut idle_rounds = 0u32;
                let mut wake_seen: u64 = 0;
                while !stop.load(Ordering::SeqCst) {
                    let (active, skipped) =
                        run_round(&host, &busy, &last_attempt, retry_floor);
                    // 空闲时指数退避（5s → 10s → 20s 封顶），有实际同步或
                    // 本地清单变化（wake 提前唤醒）时立刻回到 5 秒节奏。
                    // 局域网里长时间没有任何变化时，没必要每 5 秒握手 + 全量对账。
                    // 因 retry_floor 节流被跳过时不能进入长退避：此时通常刚有文件
                    // 变化被唤醒，只需等节流窗口过去（1s 后再试）就能把变更推出去。
                    let wait = if skipped {
                        1.0
                    } else if active {
                        idle_rounds = 0;
                        base
                    } else {
                        idle_rounds = idle_rounds.saturating_add(1).min(4);
                        (base * (1u32 << idle_rounds) as f64).min(60.0)
                    };
                    wake.wait_since(&mut wake_seen, Duration::from_secs_f64(wait));
                }
            })
            .ok();
        *self.handle.lock().unwrap() = handle;
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

fn run_round(
    host: &Arc<dyn SyncHost>,
    busy: &Arc<Mutex<HashSet<String>>>,
    last_attempt: &Arc<Mutex<HashMap<String, f64>>>,
    retry_floor: f64,
) -> (bool, bool) {
    let now = now_secs();
    let mut skipped = false;
    {
        // 对端地址可能变化；超过 1 小时的尝试记录及时清掉，长跑不积累。
        let mut attempts = last_attempt.lock().unwrap();
        attempts.retain(|_, at| now - *at < 3600.0);
    }
    let cfg = host.session_config();
    let mut jobs = Vec::new();
    for (address, port, known_id) in host.dial_candidates() {
        if known_id.as_deref() == Some(cfg.device_id.as_str()) {
            continue;
        }
        if known_id
            .as_deref()
            .is_some_and(|id| cfg.device_id.as_str() > id)
        {
            continue; // 由对端发起，避免双主
        }
        let key = format!("{address}:{port}");
        {
            let busy = busy.lock().unwrap();
            if busy.contains(&key) {
                continue;
            }
        }
        {
            let attempts = last_attempt.lock().unwrap();
            if now - attempts.get(&key).copied().unwrap_or(0.0) < retry_floor {
                skipped = true;
                continue;
            }
        }
        last_attempt.lock().unwrap().insert(key.clone(), now);
        let host = Arc::clone(host);
        let busy = Arc::clone(busy);
        jobs.push(std::thread::spawn(move || {
            dial(&host, &address, port, &key, &busy)
        }));
    }
    let mut active = false;
    for job in jobs {
        active |= job.join().unwrap_or(false);
    }
    (active, skipped)
}

fn dial(
    host: &Arc<dyn SyncHost>,
    address: &str,
    port: i64,
    key: &str,
    busy: &Arc<Mutex<HashSet<String>>>,
) -> bool {
    busy.lock().unwrap().insert(key.to_string());
    struct BusyGuard<'a> {
        busy: &'a Arc<Mutex<HashSet<String>>>,
        key: String,
    }
    impl Drop for BusyGuard<'_> {
        fn drop(&mut self) {
            if let Ok(mut busy) = self.busy.lock() {
                busy.remove(&self.key);
            }
        }
    }
    let _busy_guard = BusyGuard {
        busy,
        key: key.to_string(),
    };
    let mut active = false;
    let cfg = host.session_config();
    let result = (|| -> Result<(), ProtocolError> {
        let stream = connect_with_timeout(address, port, Duration::from_secs(5))
            .map_err(ProtocolError::Io)?;
        // 登记连接：停机时统一 shutdown，避免等待对端读超时拖住 dialer.stop()。
        let _conn_guard = host.register_connection(&stream);
        let read_stream = stream.try_clone().map_err(ProtocolError::Io)?;
        let mut reader = FrameReader::new(read_stream)?;
        if let Some(token) = _conn_guard.as_ref().and_then(|guard| guard.cancel_token()) {
            reader.set_cancel_token(token);
        }
        let mut writer = FrameWriter::new(stream)?;
        let digests: HashMap<String, String> = cfg
            .folders
            .iter()
            .filter_map(|folder| {
                host.folder_digest(&folder.id)
                    .ok()
                    .map(|digest| (folder.id.clone(), digest))
            })
            .collect();
        let bucket_digests: HashMap<String, HashMap<String, String>> = cfg
            .folders
            .iter()
            .filter_map(|folder| {
                host.bucket_digests(&folder.id)
                    .ok()
                    .filter(|buckets| !buckets.is_empty())
                    .map(|buckets| (folder.id.clone(), buckets))
            })
            .collect();
        let peer = client_handshake(
            &mut reader,
            &mut writer,
            HandshakeParams {
                secret: &cfg.cluster_secret,
                device_id: &cfg.device_id,
                device_name: &cfg.device_name,
                device_key: &cfg.device_key,
                folders: &cfg.folders,
                digests: &digests,
                bucket_digests: &bucket_digests,
                sync_port: cfg.sync_port,
                address,
            },
        )?;
        host.verify_peer_identity(&peer.device_id, &peer.device_pub)
            .map_err(ProtocolError::Auth)?;
        if cfg.device_id.as_str() > peer.device_id.as_str() {
            // 对端才是合法发起方；本次连接作废，等它来连。
            // 但仍要记下对端地址：如果本机只有手动对端、对端并不认识我们，
            // 记录下来后对方服务器也会在拒绝方向时记录本机地址并主动回连。
            host.note_peer(&peer, Some(address));
            host.note_peer_connected(&peer.device_id);
            return Ok(());
        }
        host.accept_peer(&peer, address);
        host.note_peer_error(key, "");
        if !host.begin_session(&peer.device_id) {
            // 对端正在同步：下一轮尽快重试，不要退避。
            active = true;
            return Ok(());
        }
        let session = SyncSession::new(Arc::clone(host), reader, writer, peer.clone(), true);
        let started = Instant::now();
        let run_result = session.run_initiator();
        active = session.stats.any();
        host.after_session(&peer, &session.stats);
        host.end_session(&peer.device_id);
        if let Err(err) = run_result {
            host.log(
                "DEBUG",
                &format!(
                    "与 {key} 同步未完成（{:.1}s），稍后重试: {err}",
                    started.elapsed().as_secs_f64()
                ),
            );
            host.note_peer_error(key, &format!("连接失败：{err}"));
        }
        Ok(())
    })();
    if let Err(err) = result {
        match &err {
            ProtocolError::Auth(message) | ProtocolError::Protocol(message) => {
                host.log("WARNING", &format!("与 {key} 握手失败: {message}"));
                host.note_peer_error(key, &format!("握手失败：{message}"));
            }
            other => {
                host.log("DEBUG", &format!("与 {key} 连接失败: {other}"));
                host.note_peer_error(key, &format!("连接失败：{other}"));
            }
        }
    }
    active
}
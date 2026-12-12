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
    busy: Mutex<HashSet<String>>,
    last_attempt: Mutex<HashMap<String, f64>>,
    retry_floor: f64,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Dialer {
    pub fn new(host: Arc<dyn SyncHost>, interval: Duration) -> Self {
        Self {
            host,
            interval,
            stop: Arc::new(AtomicBool::new(false)),
            busy: Mutex::new(HashSet::new()),
            last_attempt: Mutex::new(HashMap::new()),
            retry_floor: 2.0,
            handle: Mutex::new(None),
        }
    }

    pub fn start(&self, wake: Arc<crate::orchestrator::Wake>) {
        let host = Arc::clone(&self.host);
        let stop = Arc::clone(&self.stop);
        let interval = self.interval;
        let retry_floor = self.retry_floor;
        let busy = Arc::new(Mutex::new(HashSet::new()));
        let last_attempt = Arc::new(Mutex::new(HashMap::new()));
        // 把内部状态移到线程里；Dialer 自身只保留生命周期。
        {
            let mut b = self.busy.lock().unwrap();
            b.clear();
        }
        {
            let mut l = self.last_attempt.lock().unwrap();
            l.clear();
        }
        let handle = std::thread::Builder::new()
            .name("lansync-dialer".into())
            .spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    run_round(&host, &busy, &last_attempt, retry_floor);
                    wake.wait(interval);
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
) {
    let now = now_secs();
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
                continue;
            }
        }
        last_attempt.lock().unwrap().insert(key.clone(), now);
        let host = Arc::clone(host);
        let busy = Arc::clone(busy);
        jobs.push(std::thread::spawn(move || {
            dial(&host, &address, port, &key, &busy);
        }));
    }
    for job in jobs {
        let _ = job.join();
    }
}

fn dial(
    host: &Arc<dyn SyncHost>,
    address: &str,
    port: i64,
    key: &str,
    busy: &Arc<Mutex<HashSet<String>>>,
) {
    busy.lock().unwrap().insert(key.to_string());
    let cfg = host.session_config();
    let result = (|| -> Result<(), ProtocolError> {
        let stream = connect_with_timeout(address, port, Duration::from_secs(5))
            .map_err(ProtocolError::Io)?;
        let read_stream = stream.try_clone().map_err(ProtocolError::Io)?;
        let mut reader = FrameReader::new(read_stream)?;
        let mut writer = FrameWriter::new(stream)?;
        let peer = client_handshake(
            &mut reader,
            &mut writer,
            HandshakeParams {
                secret: &cfg.cluster_secret,
                device_id: &cfg.device_id,
                device_name: &cfg.device_name,
                folders: &cfg.folders,
                sync_port: cfg.sync_port,
                address,
            },
        )?;
        if cfg.device_id.as_str() > peer.device_id.as_str() {
            // 对端才是合法发起方；本次连接作废，等它来连。
            return Ok(());
        }
        host.note_peer(&peer, Some(address));
        host.note_peer_error(key, "");
        if !host.begin_session(&peer.device_id) {
            return Ok(());
        }
        let session = SyncSession::new(Arc::clone(host), reader, writer, peer.clone(), true);
        let started = Instant::now();
        let run_result = session.run_initiator();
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
    busy.lock().unwrap().remove(key);
}
//! TCP 同步服务端。
//!
//! 监听 0.0.0.0，握手后按确定性方向只接受「应由对端发起」的连接，
//! 然后交给 SyncSession 以响应方角色运行。

use std::collections::HashMap;
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Result};

use crate::engine::{SyncHost, SyncSession};
use crate::pairing::{build_hello_ack, build_received, PAIR_ACCEPT, PAIR_HELLO, PAIR_REJECT, PAIR_REQUEST};
use crate::protocol::{
    get_str, server_handshake_with_first, FrameReader, FrameWriter, HandshakeParams,
    ProtocolError, HANDSHAKE_MAX_FRAME, HANDSHAKE_TIMEOUT,
};

/// 同时处理的同步连接上限（正常局域网设备远小于该值，留足余量）。
const MAX_CONCURRENT_CONNECTIONS: usize = 32;
/// 单个来源 IP 的连接上限：防止一台主机占满全部 32 个槽位。
const MAX_CONNECTIONS_PER_IP: usize = 8;

/// 连接槽位 RAII 守卫：无论线程正常结束、提前返回还是 panic 都会归还计数。
struct ConnSlot {
    active: Arc<AtomicUsize>,
    per_ip: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: Option<IpAddr>,
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
        if let Some(ip) = self.ip {
            let mut map = self.per_ip.lock().unwrap();
            if let Some(count) = map.get_mut(&ip) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    map.remove(&ip);
                }
            }
        }
    }
}

pub struct SyncServer {
    host: Arc<dyn SyncHost>,
    port: AtomicI64,
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl SyncServer {
    pub fn new(host: Arc<dyn SyncHost>) -> Self {
        Self {
            host,
            port: AtomicI64::new(0),
            stop: Arc::new(AtomicBool::new(false)),
            handle: Mutex::new(None),
        }
    }

    pub fn port(&self) -> i64 {
        self.port.load(Ordering::Relaxed)
    }

    pub fn start(&self) -> Result<i64> {
        let cfg = self.host.session_config();
        let base = cfg.sync_port;
        let mut listener = None;
        let mut last_error = String::new();
        for offset in 0..12 {
            let port = base + offset;
            if port > 65535 {
                break;
            }
            match TcpListener::bind(("0.0.0.0", port as u16)) {
                Ok(bound) => {
                    listener = Some((bound, port));
                    break;
                }
                Err(err) => last_error = err.to_string(),
            }
        }
        let Some((listener, port)) = listener else {
            return Err(anyhow!("无法绑定同步端口: {last_error}"));
        };
        listener.set_nonblocking(true)?;
        self.port.store(port, Ordering::Relaxed);
        if port != base {
            self.host.set_sync_port(port);
            self.host.log(
                "WARNING",
                &format!("同步端口 {base} 被占用，改用 {port}"),
            );
        }
        self.host
            .log("INFO", &format!("同步服务监听 0.0.0.0:{port}"));

        let host = Arc::clone(&self.host);
        let stop = Arc::clone(&self.stop);
        let handle = std::thread::Builder::new()
            .name("lansync-server".into())
            .spawn(move || {
                // 未认证连接的并发上限：防止局域网恶意/异常客户端通过大量连接耗尽线程和内存。
                let active = Arc::new(AtomicUsize::new(0));
                let rejected = Arc::new(AtomicUsize::new(0));
                let per_ip: Arc<Mutex<HashMap<IpAddr, usize>>> =
                    Arc::new(Mutex::new(HashMap::new()));
                // 每来源 IP 的握手失败日志节流时间戳：重复失败每分钟最多记一条 WARNING。
                let recent_failures: Arc<Mutex<HashMap<IpAddr, std::time::Instant>>> =
                    Arc::new(Mutex::new(HashMap::new()));
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, addr)) => {
                            // Windows 上 accept 会继承监听 socket 的非阻塞模式，
                            // 不设回阻塞会让后续 read 立即返回 WSAEWOULDBLOCK。
                            let _ = stream.set_nonblocking(false);
                            let ip = addr.ip();
                            let mut admitted = false;
                            if active.load(Ordering::SeqCst) < MAX_CONCURRENT_CONNECTIONS {
                                let mut map = per_ip.lock().unwrap();
                                let count = map.entry(ip).or_insert(0);
                                if *count < MAX_CONNECTIONS_PER_IP {
                                    *count += 1;
                                    admitted = true;
                                }
                            }
                            if !admitted {
                                let n = rejected.fetch_add(1, Ordering::Relaxed) + 1;
                                if n == 1 || n % 100 == 0 {
                                    host.log(
                                        "WARNING",
                                        &format!(
                                            "同步连接已达上限（总 {MAX_CONCURRENT_CONNECTIONS} / 单 IP {MAX_CONNECTIONS_PER_IP}），暂时拒绝来自 {} 的连接（累计 {n} 次）",
                                            ip
                                        ),
                                    );
                                }
                                drop(stream);
                                continue;
                            }
                            active.fetch_add(1, Ordering::SeqCst);
                            let host = Arc::clone(&host);
                            let address = ip.to_string();
                            let slot = ConnSlot {
                                active: Arc::clone(&active),
                                per_ip: Arc::clone(&per_ip),
                                ip: Some(ip),
                            };
                            let failures = Arc::clone(&recent_failures);
                            if std::thread::Builder::new()
                                .name("lansync-conn".into())
                                .spawn(move || {
                                    let _slot = slot;
                                    handle_connection(host, stream, address, failures);
                                })
                                .is_err()
                            {
                                // spawn 失败时闭包（连同 slot）已被丢弃，计数自动归还。
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(120));
                        }
                        Err(err) => {
                            host.log("WARNING", &format!("接受连接失败: {err}"));
                            std::thread::sleep(Duration::from_millis(300));
                        }
                    }
                }
            })
            .map_err(|err| anyhow!("启动同步服务线程失败：{err}"))?;
        *self.handle.lock().unwrap() = Some(handle);
        Ok(port)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

/// 未认证连接失败做每 IP 节流：扫描/暴力尝试不再每个连接刷一条 WARNING 日志。
fn log_handshake_failure(
    host: &Arc<dyn SyncHost>,
    address: &str,
    recent_failures: &Arc<Mutex<HashMap<IpAddr, std::time::Instant>>>,
    message: &str,
) {
    let ip_key = address.parse::<IpAddr>().ok();
    let should_log = {
        let mut map = recent_failures.lock().unwrap();
        match ip_key.and_then(|ip| map.get(&ip).copied()) {
            Some(last) if last.elapsed() < Duration::from_secs(60) => false,
            _ => {
                if let Some(ip) = ip_key {
                    map.insert(ip, std::time::Instant::now());
                }
                if map.len() > 256 {
                    map.retain(|_, at| at.elapsed() < Duration::from_secs(600));
                }
                true
            }
        }
    };
    if should_log {
        host.log(
            "WARNING",
            &format!("拒绝来自 {} 的连接: {message}", if address.is_empty() { "?" } else { address }),
        );
    }
}

fn handle_connection(
    host: Arc<dyn SyncHost>,
    stream: TcpStream,
    address: String,
    recent_failures: Arc<Mutex<HashMap<IpAddr, std::time::Instant>>>,
) {
    // 登记连接：进程停机时通过注册表 shutdown，阻塞中的握手/会话立即退出。
    let _conn_guard = host.register_connection(&stream);
    let cfg = host.session_config();
    let read_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(err) => {
            host.log("WARNING", &format!("复制连接句柄失败: {err}"));
            return;
        }
    };
    let mut reader = match FrameReader::new(read_stream) {
        Ok(reader) => reader,
        Err(err) => {
            host.log("WARNING", &format!("初始化读取器失败: {err}"));
            return;
        }
    };
    if let Some(token) = _conn_guard.as_ref().and_then(|guard| guard.cancel_token()) {
        reader.set_cancel_token(token);
    }
    let mut writer = match FrameWriter::new(stream) {
        Ok(writer) => writer,
        Err(err) => {
            host.log("WARNING", &format!("初始化写入器失败: {err}"));
            return;
        }
    };
    // 先读首帧分流：配对请求/确认不进入常规同步握手（也不需要计算目录摘要），
    // 其余帧原样交给 server_handshake_with_first。
    let _ = reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    reader.set_max_frame(HANDSHAKE_MAX_FRAME);
    let first_frame = match reader.read_json() {
        Ok(value) => value,
        Err(err) => {
            log_handshake_failure(&host, &address, &recent_failures, &err.to_string());
            return;
        }
    };
    let first_type = get_str(&first_frame, "type");
    if first_type == PAIR_HELLO {
        let reply = build_hello_ack(&cfg)
            .unwrap_or_else(|_| serde_json::json!({"type": "pair_reject", "message": "本机身份不可用"}));
        let _ = writer.write_json(&reply, false);
        return;
    }
    if first_type == PAIR_REQUEST {
        let ok = host.on_pair_request(&first_frame, &address);
        let reply = if ok {
            build_received(&get_str(&first_frame, "request_id"))
        } else {
            serde_json::json!({"type": PAIR_REJECT, "message": "配对请求无效或已过期"})
        };
        let _ = writer.write_json(&reply, false);
        return;
    }
    if first_type == PAIR_ACCEPT {
        let ok = host.on_pair_accept(&first_frame, &address);
        let reply = if ok {
            serde_json::json!({"type": "pair_ack"})
        } else {
            serde_json::json!({"type": PAIR_REJECT, "message": "配对确认无效或已过期"})
        };
        let _ = writer.write_json(&reply, false);
        return;
    }
    if first_type == PAIR_REJECT {
        // 对方点了「忽略」：清理本机等待中的配对请求并通知界面，不再干等 TTL。
        let ok = host.on_pair_reject(&first_frame, &address);
        let reply = if ok {
            serde_json::json!({"type": "pair_reject_ack", "ok": true})
        } else {
            serde_json::json!({"type": "pair_reject_ack", "ok": false})
        };
        let _ = writer.write_json(&reply, false);
        return;
    }
    let digests: HashMap<String, String> = cfg
        .folders
        .iter()
        .filter(|folder| folder.enabled)
        .filter_map(|folder| {
            host.folder_digest(&folder.id)
                .ok()
                .map(|digest| (folder.id.clone(), digest))
        })
        .collect();
    let bucket_digests: HashMap<String, HashMap<String, String>> = cfg
        .folders
        .iter()
        .filter(|folder| folder.enabled)
        .filter_map(|folder| {
            host.bucket_digests(&folder.id)
                .ok()
                .filter(|buckets| !buckets.is_empty())
                .map(|buckets| (folder.id.clone(), buckets))
        })
        .collect();
    let peer = match server_handshake_with_first(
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
            address: &address,
        },
        Some(first_frame),
    ) {
        Ok(peer) => peer,
        Err(err) => {
            let message = match err {
                ProtocolError::Auth(msg) | ProtocolError::Protocol(msg) => msg,
                other => other.to_string(),
            };
            log_handshake_failure(&host, &address, &recent_failures, &message);
            return;
        }
    };

    // 确定性方向：只有 device_id 较小的一侧担任 initiator。
    // 先判方向再绑公钥：被丢弃的反向连接不应写入 peer_keys 绑定表。
    // 同时记录对端地址，这样只有单边手动对端时，本机下一轮会主动回连。
    if peer.device_id > cfg.device_id {
        // 方向分支虽不写入新 TOFU 绑定，但绝不能让持口令冒充已钉扎设备的人改写
        // 受害设备的地址/名称/在线状态并落盘（与拨号侧先核验身份的顺序对齐）。
        if let Err(message) = host.check_pinned_identity(&peer.device_id, &peer.device_pub) {
            host.log("WARNING", &format!("反向连接设备身份核验未过：{message}"));
            return;
        }
        host.note_peer(&peer, Some(&address));
        // 握手已成功，只是按约定方向由本机回连；刷新在线时间，避免大 ID 一侧
        // 在回连途中被显示成离线、而小 ID 一侧显示在线。
        host.note_peer_connected(&peer.device_id);
        host.log(
            "INFO",
            &format!("对端 {} 发起了连接，按约定方向由本机回连", peer.device_name),
        );
        return;
    }

    if let Err(message) = host.verify_peer_identity(&peer.device_id, &peer.device_pub) {
        host.log("WARNING", &format!("拒绝对端设备身份：{message}"));
        return;
    }
    if !host.accept_peer(&peer, &address) {
        return;
    }
    if !host.begin_session(&peer.device_id) {
        return;
    }
    // RAII 释放会话占位：即使会话线程中途 panic 也不会让该设备永久无法再连接。
    struct SessionEndGuard {
        host: Arc<dyn SyncHost>,
        peer_id: String,
    }
    impl Drop for SessionEndGuard {
        fn drop(&mut self) {
            self.host.end_session(&self.peer_id);
        }
    }
    let _session_guard = SessionEndGuard {
        host: Arc::clone(&host),
        peer_id: peer.device_id.clone(),
    };
    let session = SyncSession::new(Arc::clone(&host), reader, writer, peer.clone(), false);
    let result = session.run_responder();
    if let Err(err) = result {
        host.log(
            "WARNING",
            &format!("响应会话异常（{}）：{err}", peer.device_name),
        );
    }
}

pub fn connect_with_timeout(
    address: &str,
    port: i64,
    timeout: Duration,
) -> std::io::Result<TcpStream> {
    use std::net::{SocketAddr, ToSocketAddrs};
    if !(1..=65535).contains(&port) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("端口无效: {port}"),
        ));
    }
    let deadline = std::time::Instant::now() + timeout;
    let addrs: Vec<SocketAddr> = if let Ok(ip) = address.parse::<std::net::IpAddr>() {
        vec![SocketAddr::new(ip, port as u16)]
    } else {
        // 域名解析放到独立线程并按同一超时预算等待，避免 DNS 阻塞把整个拨号卡死。
        let target = format!("{address}:{port}");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("lansync-resolve".into())
            .spawn(move || {
                let result = target
                    .to_socket_addrs()
                    .map(|it| it.collect::<Vec<SocketAddr>>());
                let _ = tx.send(result);
            })?;
        match rx.recv_timeout(timeout) {
            Ok(Ok(list)) => list,
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("解析地址超时: {address}"),
                ))
            }
        }
    };
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("无法解析地址: {address}:{port}"),
        ));
    }
    // 依次尝试所有解析结果（例如 IPv6 + IPv4 双栈），每个都在剩余预算内连接。
    let mut last_err = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "连接超时")
    }))
}

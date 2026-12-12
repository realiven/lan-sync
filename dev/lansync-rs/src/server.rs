//! TCP 同步服务端。
//!
//! 监听 0.0.0.0，握手后按确定性方向只接受「应由对端发起」的连接，
//! 然后交给 SyncSession 以响应方角色运行。

use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Result};

use crate::engine::{SyncHost, SyncSession};
use crate::protocol::{
    server_handshake, FrameReader, FrameWriter, HandshakeParams, ProtocolError,
};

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
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, addr)) => {
                            // Windows 上 accept 会继承监听 socket 的非阻塞模式，
                            // 不设回阻塞会让后续 read 立即返回 WSAEWOULDBLOCK。
                            let _ = stream.set_nonblocking(false);
                            let host = Arc::clone(&host);
                            let address = addr.ip().to_string();
                            std::thread::Builder::new()
                                .name("lansync-conn".into())
                                .spawn(move || handle_connection(host, stream, address))
                                .ok();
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
            .ok();
        *self.handle.lock().unwrap() = handle;
        Ok(port)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(host: Arc<dyn SyncHost>, stream: TcpStream, address: String) {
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
    let mut writer = match FrameWriter::new(stream) {
        Ok(writer) => writer,
        Err(err) => {
            host.log("WARNING", &format!("初始化写入器失败: {err}"));
            return;
        }
    };
    let peer = match server_handshake(
        &mut reader,
        &mut writer,
        HandshakeParams {
            secret: &cfg.cluster_secret,
            device_id: &cfg.device_id,
            device_name: &cfg.device_name,
            folders: &cfg.folders,
            sync_port: cfg.sync_port,
            address: &address,
        },
    ) {
        Ok(peer) => peer,
        Err(err) => {
            let message = match err {
                ProtocolError::Auth(msg) | ProtocolError::Protocol(msg) => msg,
                other => other.to_string(),
            };
            host.log(
                "WARNING",
                &format!("拒绝来自 {} 的连接: {message}", if address.is_empty() { "?" } else { &address }),
            );
            return;
        }
    };

    // 确定性方向：只有 device_id 较小的一侧担任 initiator。
    if peer.device_id > cfg.device_id {
        host.log(
            "INFO",
            &format!("忽略对端 {} 发起的重复连接（应由本机发起）", peer.device_name),
        );
        return;
    }
    if !host.accept_peer(&peer, &address) {
        return;
    }
    if !host.begin_session(&peer.device_id) {
        return;
    }
    let session = SyncSession::new(Arc::clone(&host), reader, writer, peer.clone(), false);
    let result = session.run_responder();
    if let Err(err) = result {
        host.log(
            "WARNING",
            &format!("响应会话异常（{}）：{err}", peer.device_name),
        );
    }
    host.end_session(&peer.device_id);
}

pub fn connect_with_timeout(
    address: &str,
    port: i64,
    timeout: Duration,
) -> std::io::Result<TcpStream> {
    use std::net::{SocketAddr, ToSocketAddrs};
    let target = format!("{address}:{port}");
    let mut addrs = target.to_socket_addrs()?;
    let Some(addr) = addrs.next() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("无法解析地址: {target}"),
        ));
    };
    TcpStream::connect_timeout(&SocketAddr::from(addr), timeout)
}
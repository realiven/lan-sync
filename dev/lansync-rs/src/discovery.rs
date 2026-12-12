//! UDP 组播发现（附广播兜底）。
//!
//! 用线程 + 阻塞 socket，而不是事件循环：Windows 上组播选项差异较多，
//! 线程模型更容易做“绑定失败就降级为仅手动对端”的确定性处理。

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use socket2::{Domain, Protocol, Socket, Type};

use crate::engine::SyncHost;
use crate::protocol::{get_str, get_string_list, PeerInfo};
use crate::util::now_secs;

const MAGIC: &str = "lansync/1";

pub struct DiscoveryService {
    stop: Arc<AtomicBool>,
    announce: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl DiscoveryService {
    pub fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            announce: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            handle: Mutex::new(None),
        }
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    pub fn announce_now(&self) {
        self.announce.store(true, Ordering::SeqCst);
    }

    pub fn start(&self, host: Arc<dyn SyncHost>) -> Result<()> {
        let cfg = host.session_config();
        let group: Ipv4Addr = cfg
            .multicast_group
            .parse()
            .map_err(|_| anyhow!("组播地址无效: {}", cfg.multicast_group))?;
        let port = cfg.multicast_port;
        if !(1..=65535).contains(&port) {
            return Err(anyhow!("发现端口无效: {port}"));
        }

        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port as u16)).into())?;
        if let Err(err) = socket.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED) {
            host.log(
                "WARNING",
                &format!("加入组播组失败，仅使用广播发现: {err}"),
            );
        }
        let _ = socket.set_multicast_ttl_v4(2);
        let _ = socket.set_multicast_loop_v4(true);
        socket.set_broadcast(true)?;
        let udp: UdpSocket = socket.into();
        udp.set_read_timeout(Some(Duration::from_millis(500)))?;

        let stop = Arc::clone(&self.stop);
        let announce = Arc::clone(&self.announce);
        let failed = Arc::clone(&self.failed);
        let host_for_thread = Arc::clone(&host);
        let handle = std::thread::Builder::new()
            .name("lansync-discovery".into())
            .spawn(move || {
                host.log(
                    "INFO",
                    &format!("发现服务已启动：组播 {}:{}", group, port),
                );
                let mut known: HashSet<String> = HashSet::new();
                let mut last_sent = 0.0f64;
                while !stop.load(Ordering::SeqCst) {
                    let now = now_secs();
                    let should_announce =
                        announce.swap(false, Ordering::SeqCst) || now - last_sent >= 5.0;
                    if should_announce {
                        let payload = payload(&host_for_thread);
                        if let Err(err) = udp.send_to(&payload, (group, port as u16)) {
                            host.log("DEBUG", &format!("发送组播失败: {err}"));
                        }
                        let _ = udp.send_to(
                            &payload,
                            (Ipv4Addr::BROADCAST, port as u16),
                        );
                        last_sent = now;
                    }
                    let mut buf = [0u8; 65535];
                    match udp.recv_from(&mut buf) {
                        Ok((size, addr)) => {
                            if let Some((device_id, peer)) =
                                parse_announce(&buf[..size], &addr, &host_for_thread)
                            {
                                host_for_thread.note_peer(&peer, Some(&addr.ip().to_string()));
                                if known.insert(device_id) {
                                    // 单播回执，加速双向发现（有些交换机不转发未知组播）。
                                    let reply = payload(&host_for_thread);
                                    let _ = udp.send_to(
                                        &reply,
                                        (addr.ip(), port as u16),
                                    );
                                }
                            }
                        }
                        Err(err)
                            if err.kind() == std::io::ErrorKind::WouldBlock
                                || err.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            continue;
                        }
                        Err(err) => {
                            if stop.load(Ordering::SeqCst) {
                                break;
                            }
                            host.log("DEBUG", &format!("接收发现包失败: {err}"));
                        }
                    }
                }
                failed.store(false, Ordering::SeqCst);
            })
            .ok();
        *self.handle.lock().unwrap() = handle;
        Ok(())
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

impl Default for DiscoveryService {
    fn default() -> Self {
        Self::new()
    }
}

fn payload(host: &Arc<dyn SyncHost>) -> Vec<u8> {
    let cfg = host.session_config();
    let folders: Vec<String> = cfg
        .folders
        .iter()
        .filter(|f| f.enabled)
        .map(|f| f.id.clone())
        .collect();
    serde_json::to_vec(&json!({
        "magic": MAGIC,
        "device_id": cfg.device_id,
        "device_name": cfg.device_name,
        "port": cfg.sync_port,
        "folders": folders,
        "ts": now_secs(),
    }))
    .unwrap_or_default()
}

fn parse_announce(
    data: &[u8],
    addr: &SocketAddr,
    host: &Arc<dyn SyncHost>,
) -> Option<(String, PeerInfo)> {
    let info: Value = serde_json::from_slice(data).ok()?;
    if get_str(&info, "magic") != MAGIC {
        return None;
    }
    let device_id = get_str(&info, "device_id");
    let cfg = host.session_config();
    if device_id.is_empty() || device_id == cfg.device_id {
        return None;
    }
    let peer = PeerInfo {
        device_id: device_id.clone(),
        device_name: {
            let name = get_str(&info, "device_name");
            if name.is_empty() {
                "peer".to_string()
            } else {
                name
            }
        },
        address: addr.ip().to_string(),
        sync_port: info
            .get("port")
            .and_then(|v| v.as_i64())
            .unwrap_or(cfg.sync_port),
        folders: get_string_list(&info, "folders"),
    };
    Some((device_id, peer))
}
//! UDP 组播发现（附广播兜底）。
//!
//! 用线程 + 阻塞 socket，而不是事件循环：Windows 上组播选项差异较多，
//! 线程模型更容易做“绑定失败就降级为仅手动对端”的确定性处理。

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use serde_json::{json, Value};
use sha2::Sha256;
use socket2::{Domain, Protocol, Socket, Type};

use crate::engine::SyncHost;
use crate::identity::random_bytes;
use crate::protocol::{get_str, get_string_list, PeerInfo};
use crate::util::now_secs;

const MAGIC: &str = "lansync/1";
/// 加密发现报文的线格式前缀：LS2 + 12 字节随机 nonce + ChaCha20-Poly1305 密文。
const WIRE_MAGIC: &[u8; 3] = b"LS2";
/// 免密轻量发现报文：LS3 + 12 字节随机 nonce + JSON。
/// 只携带设备身份与公钥（用于配对请求验签），不广播文件夹清单/配对码，
/// 让同一局域网的两台新设备无需事先填同一个配对码就能互相看见。
const WIRE_MAGIC_PLAIN: &[u8; 3] = b"LS3";
const WIRE_NONCE_LEN: usize = 12;
const DISCOVERY_AAD: &[u8] = b"lansync-discovery-v2";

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
        udp.set_read_timeout(Some(Duration::from_millis(1000)))?;

        let stop = Arc::clone(&self.stop);
        let announce = Arc::clone(&self.announce);
        let host_for_thread = Arc::clone(&host);
        self.failed.store(false, Ordering::SeqCst);
        let handle = std::thread::Builder::new()
            .name("lansync-discovery".into())
            .spawn(move || {
                host.log(
                    "INFO",
                    &format!("发现服务已启动：组播 {}:{}", group, port),
                );
                // 每个设备最近一次单播回执时间：对端重启后重新发 announce 也能及时回应，
                // 同时保留节流避免每个包都回；过期条目定期清理。
                let mut replied: HashMap<String, f64> = HashMap::new();
                // 发现包 nonce → (来源 IP, 首次见到时间)：同一报文从别的 IP 重放直接丢弃。
                let mut seen_nonces: HashMap<[u8; 12], (std::net::IpAddr, f64)> = HashMap::new();
                let mut last_sent = 0.0f64;
                while !stop.load(Ordering::SeqCst) {
                    let now = now_secs();
                    // 空闲发现不再每 5 秒组播刷网：新设备上线会立即广播，
                    // 60 秒心跳足以覆盖丢包/迟启动，收到 announce 仍有单播回执。
                    let should_announce =
                        announce.swap(false, Ordering::SeqCst) || now - last_sent >= 60.0;
                    if should_announce {
                        // LS2 加密包：同配对码设备可解密（含文件夹清单，兼容旧版）；
                        // LS3 轻量包：免配对码即可发现设备，只带设备名与公钥。
                        let mut sent = false;
                        if let Some(payload) = payload(&host_for_thread) {
                            if let Err(err) = udp.send_to(&payload, (group, port as u16)) {
                                host.log("DEBUG", &format!("发送组播失败: {err}"));
                            } else {
                                sent = true;
                            }
                            if let Err(err) = udp.send_to(
                                &payload,
                                (Ipv4Addr::BROADCAST, port as u16),
                            ) {
                                host.log("DEBUG", &format!("发送广播失败: {err}"));
                            } else {
                                sent = true;
                            }
                        }
                        if let Some(plain) = plain_payload(&host_for_thread) {
                            if let Err(err) = udp.send_to(&plain, (group, port as u16)) {
                                host.log("DEBUG", &format!("发送轻量组播失败: {err}"));
                            } else {
                                sent = true;
                            }
                            if let Err(err) = udp.send_to(
                                &plain,
                                (Ipv4Addr::BROADCAST, port as u16),
                            ) {
                                host.log("DEBUG", &format!("发送轻量广播失败: {err}"));
                            } else {
                                sent = true;
                            }
                        }
                        if !sent {
                            host.log("DEBUG", "发送发现广播失败");
                        }
                        last_sent = now;
                    }
                    let mut buf = [0u8; 65535];
                    match udp.recv_from(&mut buf) {
                        Ok((size, addr)) => {
                            let data = &buf[..size];
                            let nonce_opt = packet_nonce(data);
                            // 先只读查重（不插入）：只有合法解析通过的报文才记入 seen_nonces。
                            // 否则局域网内任何人发 31 字节伪造包就能免口令灌满 nonce 表并触发持续清理排序。
                            let replay = nonce_opt.is_some_and(|nonce| {
                                match seen_nonces.get(&nonce) {
                                    Some((first_ip, at)) => {
                                        now_secs() - *at <= 330.0 && *first_ip != addr.ip()
                                    }
                                    None => false,
                                }
                            });
                            if !replay {
                                if let Some((device_id, peer)) =
                                    parse_announce(data, &addr, &host_for_thread)
                                {
                                    if let Some(nonce) = nonce_opt {
                                        seen_nonces.entry(nonce).or_insert((addr.ip(), now_secs()));
                                    }
                                    host_for_thread.note_peer(&peer, Some(&addr.ip().to_string()));
                                    let now2 = now_secs();
                                    let due = replied
                                        .get(&device_id)
                                        .map(|last| now2 - *last >= 5.0)
                                        .unwrap_or(true);
                                    if due {
                                        replied.insert(device_id.clone(), now2);
                                        // 单播回执，加速双向发现（有些交换机不转发未知组播）。
                                        let mut replied_ok = false;
                                        if let Some(reply) = payload(&host_for_thread) {
                                            replied_ok = udp
                                                .send_to(&reply, (addr.ip(), port as u16))
                                                .is_ok();
                                        }
                                        if let Some(plain) = plain_payload(&host_for_thread) {
                                            replied_ok |= udp
                                                .send_to(&plain, (addr.ip(), port as u16))
                                                .is_ok();
                                        }
                                        if !replied_ok {
                                            host.log("DEBUG", "发送发现回执失败");
                                        }
                                    }
                                }
                            }
                            if seen_nonces.len() > 2048 {
                                let now2 = now_secs();
                                seen_nonces.retain(|_, (_, at)| now2 - *at <= 330.0);
                            }
                            if seen_nonces.len() > 8192 {
                                // TTL 内仍有大量随机 nonce 时硬截断防内存膨胀：触发线 8192、回缩目标 6144，
                                // 留出 2048 个余量，避免停在 8193 边界每来一个包就全量排序一次。
                                cap_by_age(&mut seen_nonces, 6144, |(_, at)| *at);
                            }
                            if replied.len() > 256 {
                                let now2 = now_secs();
                                replied.retain(|_, at| now2 - *at <= 3600.0);
                                cap_by_age(&mut replied, 2048, |at| *at);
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
            })
            .map_err(|err| {
                self.failed.store(true, Ordering::SeqCst);
                anyhow!("启动发现线程失败：{err}")
            })?;
        *self.handle.lock().unwrap() = Some(handle);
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

impl Drop for DiscoveryService {
    fn drop(&mut self) {
        // 兜底：即使调用方忘记显式 stop 就被覆盖/释放（如并发重启竞态），
        // 也必须置停止位并回收线程，绝不留下永久持有 UDP 端口的孤儿线程。
        self.stop();
    }
}

fn cap_by_age<K: std::hash::Hash + Eq + Clone, V, F: Fn(&V) -> f64>(
    map: &mut HashMap<K, V>,
    max: usize,
    ts_of: F,
) {
    if map.len() <= max {
        return;
    }
    let mut items: Vec<(K, f64)> = map.iter().map(|(k, v)| (k.clone(), ts_of(v))).collect();
    items.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let remove_n = map.len() - max;
    for (k, _) in items.into_iter().take(remove_n) {
        map.remove(&k);
    }
}

/// 校验发现报文的身份与端口字段，返回 (device_id, 合法端口)；异常字段直接丢包。
fn validated_identity(info: &Value, local_id: &str, default_port: i64) -> Option<(String, i64)> {
    let device_id = get_str(info, "device_id");
    if device_id.is_empty()
        || device_id.len() > 64
        || device_id == local_id
        || device_id.chars().any(|c| c.is_control())
    {
        return None;
    }
    let sync_port = match info.get("port").and_then(|v| v.as_i64()) {
        Some(p) if (1..=65535).contains(&p) => p,
        Some(_) => return None,
        None => default_port,
    };
    if !(1..=65535).contains(&sync_port) {
        return None;
    }
    Some((device_id, sync_port))
}

fn discovery_key(secret: &str) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(b"lansync-discovery-v1"), secret.as_bytes());
    let mut key = [0u8; 32];
    hk.expand(DISCOVERY_AAD, &mut key)
        .expect("hkdf expand 32 bytes");
    key
}

/// 发现报文加密+认证：局域网被动嗅探看不到 device_id/文件夹清单，伪造报文无法解密。
fn seal_announce(secret: &str, info: &Value) -> Option<Vec<u8>> {
    let plain = serde_json::to_vec(info).ok()?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&discovery_key(secret)));
    let nonce = random_bytes(WIRE_NONCE_LEN);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &plain,
                aad: DISCOVERY_AAD,
            },
        )
        .ok()?;
    let mut out = Vec::with_capacity(WIRE_MAGIC.len() + WIRE_NONCE_LEN + ciphertext.len());
    out.extend_from_slice(WIRE_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Some(out)
}

fn open_announce(secret: &str, data: &[u8]) -> Option<Value> {
    let header = WIRE_MAGIC.len() + WIRE_NONCE_LEN;
    if data.len() < header + 16 || &data[..WIRE_MAGIC.len()] != WIRE_MAGIC {
        return None;
    }
    let nonce = &data[WIRE_MAGIC.len()..header];
    let ciphertext = &data[header..];
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&discovery_key(secret)));
    let plain = cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: DISCOVERY_AAD,
            },
        )
        .ok()?;
    serde_json::from_slice(&plain).ok()
}

/// 提取 LS2/LS3 报文的 12 字节 nonce，用于同一报文跨 IP 重放检测。
fn packet_nonce(data: &[u8]) -> Option<[u8; 12]> {
    let magic = if data.starts_with(WIRE_MAGIC) {
        WIRE_MAGIC
    } else if data.starts_with(WIRE_MAGIC_PLAIN) {
        WIRE_MAGIC_PLAIN
    } else {
        return None;
    };
    let header = magic.len() + WIRE_NONCE_LEN;
    if data.len() < header + 16 {
        return None;
    }
    let mut nonce = [0u8; WIRE_NONCE_LEN];
    nonce.copy_from_slice(&data[magic.len()..header]);
    Some(nonce)
}

fn open_plain_announce(data: &[u8]) -> Option<Value> {
    let header = WIRE_MAGIC_PLAIN.len() + WIRE_NONCE_LEN;
    if data.len() < header + 16 || &data[..WIRE_MAGIC_PLAIN.len()] != WIRE_MAGIC_PLAIN {
        return None;
    }
    serde_json::from_slice(&data[header..]).ok()
}

fn payload(host: &Arc<dyn SyncHost>) -> Option<Vec<u8>> {
    let cfg = host.session_config();
    let folders: Vec<String> = cfg
        .folders
        .iter()
        .filter(|f| f.enabled)
        .map(|f| f.id.clone())
        .collect();
    let info = json!({
        "magic": MAGIC,
        "device_id": cfg.device_id,
        "device_name": cfg.device_name,
        "port": cfg.sync_port,
        "folders": folders,
        "ts": now_secs(),
    });
    seal_announce(&cfg.cluster_secret, &info)
}

/// 免密轻量宣告：只含设备名/ID/端口/公钥/时间，不泄漏文件夹清单与配对码。
fn plain_payload(host: &Arc<dyn SyncHost>) -> Option<Vec<u8>> {
    let cfg = host.session_config();
    let pub_hex = crate::device_key::public_hex_from_private(&cfg.device_key).unwrap_or_default();
    let info = json!({
        "magic": MAGIC,
        "device_id": cfg.device_id,
        "device_name": cfg.device_name,
        "port": cfg.sync_port,
        "pub": pub_hex,
        "ts": now_secs(),
    });
    let plain = serde_json::to_vec(&info).ok()?;
    let nonce = random_bytes(WIRE_NONCE_LEN);
    let mut out = Vec::with_capacity(WIRE_MAGIC_PLAIN.len() + WIRE_NONCE_LEN + plain.len());
    out.extend_from_slice(WIRE_MAGIC_PLAIN);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&plain);
    Some(out)
}

fn ts_is_fresh(info: &Value, now: f64) -> bool {
    info.get("ts")
        .and_then(|v| v.as_f64())
        .is_some_and(|ts| (now - ts).abs() <= 300.0)
}

fn parse_announce(
    data: &[u8],
    addr: &SocketAddr,
    host: &Arc<dyn SyncHost>,
) -> Option<(String, PeerInfo)> {
    let cfg = host.session_config();
    let info = if data.starts_with(WIRE_MAGIC) {
        open_announce(&cfg.cluster_secret, data)?
    } else if data.starts_with(WIRE_MAGIC_PLAIN) {
        open_plain_announce(data)?
    } else {
        return None;
    };
    if get_str(&info, "magic") != MAGIC {
        return None;
    }
    // 拒绝过期的重放报文（容忍 5 分钟时钟偏差）。
    if !ts_is_fresh(&info, now_secs()) {
        return None;
    }
    let (device_id, sync_port) = validated_identity(&info, &cfg.device_id, cfg.sync_port)?;
    let peer = PeerInfo {
        device_id: device_id.clone(),
        device_name: crate::protocol::clean_remote_text(&get_str(&info, "device_name"), "peer", 64),
        // LS3 携带的公钥供配对请求验签；真正身份绑定仍在 TCP 握手签名校验后完成。
        device_pub: get_str(&info, "pub").to_lowercase(),
        address: addr.ip().to_string(),
        sync_port,
        folders: get_string_list(&info, "folders"),
        digests: HashMap::new(),
        bucket_digests: HashMap::new(),
        // 发现报文只是“线索”，真正版本以 TCP 握手协商为准。
        protocol: crate::protocol::PROTOCOL_VERSION,
        from_discovery: true,
        // LS2 加密包带文件夹列表；LS3 免密轻量包不带，不能拿空列表覆盖已知共享。
        folders_known: data.starts_with(WIRE_MAGIC),
    };
    Some((device_id, peer))
}
#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
            "magic": MAGIC,
            "device_id": "abc123",
            "device_name": "客厅电脑",
            "port": 18788,
            "folders": ["shared"],
            "ts": 1700000000.0,
        })
    }

    #[test]
    fn announce_is_encrypted_and_roundtrips() {
        let sealed = seal_announce("cluster-secret", &sample()).expect("加密发现报文");
        assert_eq!(&sealed[..3], WIRE_MAGIC);
        assert!(
            !sealed.windows(9).any(|w| w == b"device_id"),
            "报文里不能出现明文 device_id 字段名"
        );
        assert!(
            !sealed.windows(6).any(|w| w == b"abc123"),
            "报文里不能出现明文设备标识"
        );
        let opened = open_announce("cluster-secret", &sealed).expect("同口令可解密");
        assert_eq!(get_str(&opened, "device_id"), "abc123");
        assert_eq!(get_str(&opened, "device_name"), "客厅电脑");
        assert_eq!(opened.get("port").and_then(|v| v.as_i64()), Some(18788));
    }

    #[test]
    fn announce_rejects_wrong_secret_tamper_and_legacy_plaintext() {
        let sealed = seal_announce("cluster-secret", &sample()).unwrap();
        assert!(open_announce("other-secret", &sealed).is_none(), "错误口令必须无法解密");
        let mut tampered = sealed.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(open_announce("cluster-secret", &tampered).is_none(), "篡改必须被认证拒绝");
        let mut changed_nonce = sealed.clone();
        changed_nonce[4] ^= 0x80;
        assert!(open_announce("cluster-secret", &changed_nonce).is_none(), "改动 nonce 必须失败");
        let plain = serde_json::to_vec(&sample()).unwrap();
        assert!(open_announce("cluster-secret", &plain).is_none(), "旧版明文发现报文应被忽略");
        assert!(open_announce("cluster-secret", &sealed[..10]).is_none(), "截断报文不应崩溃");
        // 每次加密使用随机 nonce，同一内容密文不同。
        let sealed2 = seal_announce("cluster-secret", &sample()).unwrap();
        assert_ne!(sealed, sealed2);
    }

    #[test]
    fn stale_or_missing_timestamp_announce_is_rejected() {
        let now = 1_800_000_000.0;
        let mut info = sample();
        info["ts"] = json!(now - 10.0);
        assert!(ts_is_fresh(&info, now));
        info["ts"] = json!(now - 301.0);
        assert!(!ts_is_fresh(&info, now), "过旧报文应视为重放拒绝");
        info["ts"] = json!(now + 301.0);
        assert!(!ts_is_fresh(&info, now), "异常未来时间也应拒绝");
        info.as_object_mut().unwrap().remove("ts");
        assert!(!ts_is_fresh(&info, now), "缺少时间戳的报文应拒绝");
    }

    #[test]
    fn plain_announce_carries_identity_without_secret_or_folders() {
        let mut info = sample();
        info.as_object_mut().unwrap().remove("folders");
        info["pub"] = json!("00112233445566778899");
        let plain = serde_json::to_vec(&info).unwrap();
        let nonce = random_bytes(WIRE_NONCE_LEN);
        let mut packet = Vec::new();
        packet.extend_from_slice(WIRE_MAGIC_PLAIN);
        packet.extend_from_slice(&nonce);
        packet.extend_from_slice(&plain);
        assert_eq!(packet_nonce(&packet).as_ref().map(|n| n.as_slice()), Some(nonce.as_slice()));
        assert!(open_announce("cluster-secret", &packet).is_none(), "LS3 不能被 LS2 解密路径接受");
        let opened = open_plain_announce(&packet).expect("LS3 可免密解析");
        assert_eq!(get_str(&opened, "device_id"), "abc123");
        assert_eq!(get_str(&opened, "pub"), "00112233445566778899");
        assert!(opened.get("folders").is_none(), "轻量宣告不得泄漏文件夹清单");
        assert!(opened.get("cluster_secret").is_none(), "轻量宣告不得泄漏配对码");
        assert!(open_plain_announce(&packet[..10]).is_none(), "截断报文不应崩溃");
        assert!(open_plain_announce(&serde_json::to_vec(&info).unwrap()).is_none());
    }

    #[test]
    fn announce_field_bounds_and_map_caps() {
        let mut info = json!({"device_id": "peer-1", "port": 18788});
        assert_eq!(validated_identity(&info, "local", 18788), Some(("peer-1".to_string(), 18788)));
        info["port"] = json!(0);
        assert!(validated_identity(&info, "local", 18788).is_none(), "端口 0 必须拒绝");
        info["port"] = json!(70000);
        assert!(validated_identity(&info, "local", 18788).is_none(), "超过 65535 的端口必须拒绝");
        info["port"] = json!(18788);
        info["device_id"] = json!("x".repeat(65));
        assert!(validated_identity(&info, "local", 18788).is_none(), "超长 device_id 必须拒绝");
        info["device_id"] = json!("local");
        assert!(validated_identity(&info, "local", 18788).is_none(), "本机 device_id 必须忽略");

        let mut m: HashMap<u32, f64> = (0..100).map(|i| (i, i as f64)).collect();
        cap_by_age(&mut m, 20, |v| *v);
        assert_eq!(m.len(), 20);
        assert!(m.contains_key(&99) && !m.contains_key(&0), "应保留最新条目、淘汰最旧条目");
    }


    #[test]
    fn fix_cap_by_age_leaves_headroom_to_avoid_per_packet_sort() {
        // 模拟发现循环的「触发阈值 8192 / 回缩目标 6144」调用规则：连续注入 20000 个新 nonce，
        // 全排序截断次数应约等于 (20000 - 8192) / 2048 ≈ 6 次，而不是旧实现的 11808 次。
        let mut sim: std::collections::HashMap<u64, f64> = (0..8192u64).map(|i| (i, i as f64)).collect();
        let mut trims = 0usize;
        for k in 10000u64..30000u64 {
            sim.insert(k, k as f64);
            if sim.len() > 8192 {
                cap_by_age(&mut sim, 6144, |v| *v);
                trims += 1;
            }
            assert!(sim.len() <= 8192, "任何时刻容量不得突破硬上限 8192");
        }
        assert!(trims <= 12, "20000 次注入只应触发约 6 次排序（留 2048 余量），实际 {trims} 次");
    }

}

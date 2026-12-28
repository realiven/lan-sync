//! 免配对码一键配对（v2：多机组群 + 6 位验证码防中间人）。
//!
//! 流程：A 发起配对 → 直连 TCP 探测 B 的公钥（不信任可被覆盖的 UDP 公钥缓存）→
//! 用 B 的 ECDH 公钥协商一次性密钥，加密「A 所在的群组口令」（不重新生成口令，
//! 避免把 A 已有设备顶下线）→ A 设备私钥签名请求 → 双方各自算出同一个 6 位配对码：
//! A 屏幕显示该码，B 必须输入 A 屏幕上的 6 位码且与本机请求算出的码一致才放行 →
//! B 回签绑定 `request_hash` 的确认帧 → A 只用发起时保存的 `sent.device_pub` 验签。
//!
//! 安全不变量：
//! - `request_hash` 覆盖 `request_id`、双方设备 ID、设备公钥、`ephem_pub`、密文、nonce、端口、pv；
//!   中继/替换公钥都会改变 `request_hash` 与 6 位码，B 输入不一致即无法通过服务端校验。
//! - `PAIR_ACCEPT` / `PAIR_REJECT` 必须带 `request_hash` 与 `to_device_id` 并由对端设备私钥签名，
//!   验签公钥绝不回退到帧内自带 `pub`。
//! - 配对码/群组口令全程不在局域网明文出现，也绝不写入日志或 HTTP API。

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::device_key::{
    ecdh_private_from_ecdsa_private_hex, ecdh_public_from_ecdsa_public_hex, ecdh_raw_secret,
    generate_ephemeral_ecdh, sign_hex, verify_hex,
};
use crate::engine::SessionConfig;
use crate::identity::random_bytes;
use crate::protocol::{constant_time_eq, get_str};
use crate::util::now_secs;

pub const PAIR_REQUEST: &str = "pair_request";
pub const PAIR_RECEIVED: &str = "pair_received";
pub const PAIR_ACCEPT: &str = "pair_accept";
pub const PAIR_REJECT: &str = "pair_reject";
/// 手动地址一键配对前的身份探测（蒲公英等虚拟局域网通常不通组播，无法靠广播发现公钥）。
pub const PAIR_HELLO: &str = "pair_hello";
pub const PAIR_HELLO_ACK: &str = "pair_hello_ack";
/// 待确认配对请求的有效期（秒），过期自动忽略，防重放。
pub const PAIR_REQUEST_TTL: f64 = 300.0;
/// 一键配对协议版本：v2 引入 `pv`、`request_hash`、6 位验证码校验与签名拒绝帧。
/// 旧版无 `pv` 的配对帧直接拒绝，提示两端升级到同一版本（不静默降级）。
pub const PAIR_PROTOCOL: i64 = 2;
/// B 端验证码最多试错次数，超过即作废请求，防在线穷举 6 位数字。
pub const PAIR_CODE_MAX_ATTEMPTS: u32 = 5;
const PAIR_KDF_INFO: &[u8] = b"lansync-pairing-v1";
const PAIR_AAD: &[u8] = b"lansync-pairing-frame-v1";

#[derive(Clone, Debug)]
pub struct PairRequest {
    pub request_id: String,
    pub device_id: String,
    pub device_name: String,
    /// 仅 B 端用私钥解密后存在于内存中；绝不写入日志或 API 响应。
    pub secret: String,
    pub created_at: f64,
    pub address: String,
    /// 发起方的同步端口，方便确认方回传签名确认帧。
    pub sync_port: i64,
    /// 发起方设备公钥（已通过请求签名校验），配对成功后写入身份绑定表。
    pub device_pub: String,
    /// 已验签请求的规范哈希（确认/拒绝帧必须回签它）。
    pub request_hash: String,
    /// 由 `request_hash` 派生的 6 位验证码：仅 B 内存用于核对用户输入，绝不下发 API。
    pub sas: String,
    /// B 端已输入错误次数（达到 `PAIR_CODE_MAX_ATTEMPTS` 作废请求）。
    pub attempts: u32,
}

fn derive_pair_key(raw_secret: &[u8], request_id: &str, a_id: &str, b_id: &str) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(PAIR_KDF_INFO), raw_secret);
    let mut info = Vec::new();
    info.extend_from_slice(request_id.as_bytes());
    info.push(b'|');
    info.extend_from_slice(a_id.as_bytes());
    info.push(b'|');
    info.extend_from_slice(b_id.as_bytes());
    let mut key = [0u8; 32];
    hk.expand(&info, &mut key).expect("hkdf expand 32 bytes");
    key
}

fn request_signing_bytes(frame: &Value) -> Vec<u8> {
    serde_json::to_vec(&json!([
        PAIR_REQUEST,
        get_str(frame, "request_id"),
        get_str(frame, "device_id"),
        get_str(frame, "device_name"),
        frame.get("ts"),
        get_str(frame, "ephem_pub"),
        get_str(frame, "ciphertext"),
        get_str(frame, "nonce"),
        frame.get("sync_port"),
        get_str(frame, "pub"),
        frame.get("pv"),
    ]))
    .unwrap_or_default()
}

/// 请求承诺哈希：SHA-256(被签名的全部请求字段)。
pub fn request_hash(frame: &Value) -> String {
    hex::encode(Sha256::digest(request_signing_bytes(frame)))
}

/// 由请求哈希派生 6 位数字验证码（两端看到同一请求时结果完全相同）。
pub fn sas_from_hash(request_hash: &str) -> String {
    let mut input = b"lansync-pair-sas-v2|".to_vec();
    input.extend_from_slice(request_hash.as_bytes());
    let digest = Sha256::digest(&input);
    let n = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{n:06}")
}

pub fn sas_for_request(frame: &Value) -> String {
    sas_from_hash(&request_hash(frame))
}

/// 签名帧时间戳一律用整数秒：serde_json 未开 float_roundtrip 时，浮点秒经 JSON 解析再序列化
/// 可能差 1 ULP 改变十进制文本，导致 `request_signing_bytes` 签名原文不一致而随机验签失败。
fn pair_ts() -> i64 {
    now_secs() as i64
}

fn accept_signing_bytes(frame: &Value) -> Vec<u8> {
    serde_json::to_vec(&json!([
        PAIR_ACCEPT,
        frame.get("pv"),
        get_str(frame, "request_id"),
        get_str(frame, "device_id"),
        get_str(frame, "device_name"),
        frame.get("ts"),
        get_str(frame, "pub"),
        get_str(frame, "request_hash"),
        get_str(frame, "to_device_id"),
    ]))
    .unwrap_or_default()
}

fn reject_signing_bytes(frame: &Value) -> Vec<u8> {
    serde_json::to_vec(&json!([
        PAIR_REJECT,
        frame.get("pv"),
        get_str(frame, "request_id"),
        get_str(frame, "device_id"),
        get_str(frame, "device_name"),
        get_str(frame, "to_device_id"),
        get_str(frame, "request_hash"),
        frame.get("ts"),
        get_str(frame, "pub"),
        get_str(frame, "reason"),
    ]))
    .unwrap_or_default()
}

/// 校验 `pv == PAIR_PROTOCOL` 与 `ts` 在有效期内。
fn check_version_and_time(frame: &Value, label: &str) -> Result<(), String> {
    if frame.get("pv").and_then(|v| v.as_i64()) != Some(PAIR_PROTOCOL) {
        return Err(format!("{label}协议版本不一致，请双方升级到同一版本"));
    }
    let ts = frame.get("ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if (now_secs() - ts).abs() > PAIR_REQUEST_TTL {
        return Err(format!("{label}已过期"));
    }
    Ok(())
}

/// 严格核对确认/拒绝帧的公共绑定字段；验签公钥必须是调用方已知的对端公钥，绝不回退。
#[allow(clippy::too_many_arguments)]
fn verify_bound_reply(
    frame: &Value,
    signing_bytes: &[u8],
    expected_type: &str,
    label: &str,
    expected_request_id: &str,
    expected_request_hash: &str,
    expected_peer_id: &str,
    expected_local_id: &str,
    peer_ecdsa_pub: &str,
) -> Result<String, String> {
    if get_str(frame, "type") != expected_type {
        return Err(format!("不是{label}帧"));
    }
    check_version_and_time(frame, label)?;
    if !constant_time_eq(&get_str(frame, "request_id"), expected_request_id)
        || expected_request_hash.is_empty()
        || !constant_time_eq(&get_str(frame, "request_hash"), expected_request_hash)
    {
        return Err(format!("{label}与原始配对请求不匹配"));
    }
    let peer_id = get_str(frame, "device_id");
    let peer_name = get_str(frame, "device_name");
    let sig = get_str(frame, "sig");
    if peer_id != expected_peer_id
        || peer_id.is_empty()
        || get_str(frame, "to_device_id") != expected_local_id
        || sig.is_empty()
    {
        return Err(format!("{label}设备身份或接收方不匹配"));
    }
    if peer_ecdsa_pub.trim().is_empty() {
        return Err(format!("缺少发起时记录的{label}对端公钥，拒绝验签"));
    }
    let frame_pub = get_str(frame, "pub");
    if frame_pub.is_empty() || !frame_pub.eq_ignore_ascii_case(peer_ecdsa_pub) {
        return Err(format!("{label}公钥与发起时记录不一致"));
    }
    if !verify_hex(peer_ecdsa_pub, signing_bytes, &sig) {
        return Err(format!("{label}签名校验失败"));
    }
    Ok(peer_name.to_string())
}

/// 回应 pair_hello：只公开设备身份与公钥，不涉及配对码或共享文件夹。
pub fn build_hello_ack(local: &SessionConfig) -> Result<Value, String> {
    let pub_hex = crate::device_key::public_hex_from_private(&local.device_key)?;
    Ok(json!({
        "type": PAIR_HELLO_ACK,
        "pv": PAIR_PROTOCOL,
        "device_id": local.device_id,
        "device_name": local.device_name,
        "pub": pub_hex,
        "sync_port": local.sync_port,
    }))
}

/// A 构造配对请求帧：群组口令经 ECDH 协商出的密钥加密，并附设备签名。
pub fn build_request(
    local: &SessionConfig,
    peer_id: &str,
    peer_ecdsa_pub: &str,
    secret: &str,
) -> Result<Value, String> {
    if peer_ecdsa_pub.is_empty() {
        return Err("对方尚未提供设备公钥，请稍候或先确认网络连接".to_string());
    }
    let b_ecdh_pub = ecdh_public_from_ecdsa_public_hex(peer_ecdsa_pub)?;
    let (ephem_priv, ephem_pub) = generate_ephemeral_ecdh()?;
    let raw = ecdh_raw_secret(&ephem_priv, &hex::encode(&b_ecdh_pub))?;
    let request_id = hex::encode(random_bytes(16));
    let key = derive_pair_key(&raw, &request_id, &local.device_id, peer_id);
    let nonce = random_bytes(12);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let mut aad = PAIR_AAD.to_vec();
    aad.extend_from_slice(request_id.as_bytes());
    aad.extend_from_slice(local.device_id.as_bytes());
    aad.extend_from_slice(peer_id.as_bytes());
    aad.extend_from_slice(ephem_pub.as_bytes());
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: secret.as_bytes(),
                aad: &aad,
            },
        )
        .map_err(|_| "加密配对码失败".to_string())?;
    let local_pub = crate::device_key::public_hex_from_private(&local.device_key)?;
    let mut frame = json!({
        "type": PAIR_REQUEST,
        "pv": PAIR_PROTOCOL,
        "request_id": request_id,
        "device_id": local.device_id,
        "device_name": local.device_name,
        "pub": local_pub,
        "ephem_pub": ephem_pub,
        "ciphertext": hex::encode(ciphertext),
        "nonce": hex::encode(nonce),
        "sync_port": local.sync_port,
        "ts": pair_ts(),
    });
    let sig = sign_hex(&local.device_key, &request_signing_bytes(&frame))?;
    if let Some(obj) = frame.as_object_mut() {
        obj.insert("sig".to_string(), json!(sig));
    }
    Ok(frame)
}

/// B 校验请求签名与时效，并用自己的静态私钥解开群组口令。
pub fn parse_request(
    frame: &Value,
    local: &SessionConfig,
    peer_ecdsa_pub: &str,
    address: &str,
) -> Result<PairRequest, String> {
    if get_str(frame, "type") != PAIR_REQUEST {
        return Err("不是配对请求".to_string());
    }
    check_version_and_time(frame, "配对请求")?;
    let request_id = get_str(frame, "request_id");
    let peer_id = get_str(frame, "device_id");
    let peer_name = get_str(frame, "device_name");
    let ephem_pub = get_str(frame, "ephem_pub");
    let ciphertext_hex = get_str(frame, "ciphertext");
    let nonce_hex = get_str(frame, "nonce");
    let sig = get_str(frame, "sig");
    if request_id.is_empty()
        || peer_id.is_empty()
        || peer_id == local.device_id
        || ephem_pub.is_empty()
        || ciphertext_hex.is_empty()
        || nonce_hex.is_empty()
        || sig.is_empty()
    {
        return Err("配对请求字段不完整".to_string());
    }
    let ts = frame.get("ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let frame_pub = get_str(frame, "pub");
    let verify_pub = if peer_ecdsa_pub.is_empty() {
        // 完全无缓存时的首次直连：签名证明对方持有 frame.pub 对应私钥，
        // 最终是否放行仍取决于 B 端用户输入 A 屏幕上的 6 位验证码（与公钥绑定）。
        frame_pub.as_str()
    } else if !frame_pub.is_empty() && !frame_pub.eq_ignore_ascii_case(peer_ecdsa_pub) {
        return Err("配对请求公钥与已记录公钥不一致".to_string());
    } else {
        peer_ecdsa_pub
    };
    if verify_pub.is_empty() || !verify_hex(verify_pub, &request_signing_bytes(frame), &sig) {
        return Err("配对请求签名校验失败".to_string());
    }
    let b_ecdh_priv = ecdh_private_from_ecdsa_private_hex(&local.device_key)?;
    let raw = ecdh_raw_secret(&b_ecdh_priv, &ephem_pub)?;
    let key = derive_pair_key(&raw, &request_id, &peer_id, &local.device_id);
    let ciphertext = hex::decode(ciphertext_hex).map_err(|_| "配对载荷格式无效".to_string())?;
    let nonce = hex::decode(nonce_hex).map_err(|_| "配对随机数格式无效".to_string())?;
    if nonce.len() != 12 {
        return Err("配对随机数长度无效".to_string());
    }
    let mut aad = PAIR_AAD.to_vec();
    aad.extend_from_slice(request_id.as_bytes());
    aad.extend_from_slice(peer_id.as_bytes());
    aad.extend_from_slice(local.device_id.as_bytes());
    aad.extend_from_slice(ephem_pub.as_bytes());
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| "配对载荷解密失败（公钥不匹配或报文被篡改）".to_string())?;
    let secret = String::from_utf8(plain).map_err(|_| "配对码编码无效".to_string())?;
    if !(6..=64).contains(&secret.len()) {
        return Err("配对码长度无效".to_string());
    }
    let sync_port = frame.get("sync_port").and_then(|v| v.as_i64()).unwrap_or(0);
    if !(1..=65535).contains(&sync_port) {
        return Err("配对请求同步端口无效".to_string());
    }
    let rhash = request_hash(frame);
    let sas = sas_from_hash(&rhash);
    Ok(PairRequest {
        request_id,
        device_id: peer_id,
        device_name: if peer_name.is_empty() {
            "peer".to_string()
        } else {
            peer_name
        },
        secret,
        created_at: ts,
        address: address.to_string(),
        sync_port,
        device_pub: verify_pub.to_lowercase(),
        request_hash: rhash,
        sas,
        attempts: 0,
    })
}

/// 已收到配对请求时给 A 的轻量回执（不表示已同意）。
pub fn build_received(request_id: &str) -> Value {
    json!({"type": PAIR_RECEIVED, "request_id": request_id})
}

/// B 验证码通过后回给 A 的签名确认帧（绑定 `request_hash` 与接收方 A 的 `device_id`）。
pub fn build_accept(
    local: &SessionConfig,
    request_id: &str,
    request_hash: &str,
    to_device_id: &str,
) -> Result<Value, String> {
    let local_pub = crate::device_key::public_hex_from_private(&local.device_key)?;
    let mut frame = json!({
        "type": PAIR_ACCEPT,
        "pv": PAIR_PROTOCOL,
        "request_id": request_id,
        "device_id": local.device_id,
        "device_name": local.device_name,
        "pub": local_pub,
        "ts": pair_ts(),
        "request_hash": request_hash,
        "to_device_id": to_device_id,
    });
    let sig = sign_hex(&local.device_key, &accept_signing_bytes(&frame))?;
    if let Some(obj) = frame.as_object_mut() {
        obj.insert("sig".to_string(), json!(sig));
    }
    Ok(frame)
}

/// A 校验 B 的确认帧签名；`peer_ecdsa_pub` 必须传发起时存入 `SentPair` 的公钥。
#[allow(clippy::too_many_arguments)]
pub fn parse_accept(
    frame: &Value,
    expected_request_id: &str,
    expected_request_hash: &str,
    expected_peer_id: &str,
    expected_local_id: &str,
    peer_ecdsa_pub: &str,
) -> Result<(String, String), String> {
    let bytes = accept_signing_bytes(frame);
    let name = verify_bound_reply(
        frame,
        &bytes,
        PAIR_ACCEPT,
        "配对确认",
        expected_request_id,
        expected_request_hash,
        expected_peer_id,
        expected_local_id,
        peer_ecdsa_pub,
    )?;
    Ok((get_str(frame, "device_id"), name))
}

/// B 点「忽略」后发给 A 的签名拒绝帧（防伪造 `pair_reject` 打断等待中的配对）。
pub fn build_reject(
    local: &SessionConfig,
    request_id: &str,
    request_hash: &str,
    to_device_id: &str,
    reason: &str,
) -> Result<Value, String> {
    let local_pub = crate::device_key::public_hex_from_private(&local.device_key)?;
    let mut frame = json!({
        "type": PAIR_REJECT,
        "pv": PAIR_PROTOCOL,
        "request_id": request_id,
        "device_id": local.device_id,
        "device_name": local.device_name,
        "pub": local_pub,
        "ts": pair_ts(),
        "request_hash": request_hash,
        "to_device_id": to_device_id,
        "reason": if reason.is_empty() { "对方未同意配对" } else { reason },
    });
    let sig = sign_hex(&local.device_key, &reject_signing_bytes(&frame))?;
    if let Some(obj) = frame.as_object_mut() {
        obj.insert("sig".to_string(), json!(sig));
    }
    Ok(frame)
}

#[allow(clippy::too_many_arguments)]
pub fn parse_reject(
    frame: &Value,
    expected_request_id: &str,
    expected_request_hash: &str,
    expected_peer_id: &str,
    expected_local_id: &str,
    peer_ecdsa_pub: &str,
) -> Result<String, String> {
    let bytes = reject_signing_bytes(frame);
    verify_bound_reply(
        frame,
        &bytes,
        PAIR_REJECT,
        "配对拒绝",
        expected_request_id,
        expected_request_hash,
        expected_peer_id,
        expected_local_id,
        peer_ecdsa_pub,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::new_cluster_secret;

    fn cfg(id: &str, name: &str) -> (SessionConfig, String) {
        let private = crate::device_key::generate_private_hex().expect("生成设备私钥");
        let public = crate::device_key::public_hex_from_private(&private).expect("导出设备公钥");
        let cfg = SessionConfig {
            device_id: id.to_string(),
            device_name: name.to_string(),
            device_key: private,
            cluster_secret: new_cluster_secret(),
            chunk_size: 64 * 1024,
            max_concurrency: 2,
            max_conflicts: 10,
            sync_port: 8788,
            multicast_group: "239.255.77.87".to_string(),
            multicast_port: 8789,
            folders: Vec::new(),
            data_dir: std::env::temp_dir(),
        };
        (cfg, public)
    }

    #[test]
    fn hello_ack_exposes_identity_only_and_version() {
        let (b, b_pub) = cfg("device-b", "B 电脑");
        let ack = build_hello_ack(&b).expect("构造身份回应");
        assert_eq!(get_str(&ack, "type"), PAIR_HELLO_ACK);
        assert_eq!(ack.get("pv").and_then(|v| v.as_i64()), Some(PAIR_PROTOCOL));
        assert_eq!(get_str(&ack, "device_id"), b.device_id);
        assert_eq!(get_str(&ack, "pub"), b_pub);
        let raw = serde_json::to_string(&ack).unwrap();
        assert!(!raw.contains(&b.cluster_secret), "身份回应不得泄漏配对码");
        assert!(!raw.contains("folders"), "身份回应不得泄漏共享文件夹");
    }

    #[test]
    fn request_encrypts_secret_and_accept_is_strictly_bound() {
        let (a, a_pub) = cfg("device-a", "A 电脑");
        let (b, b_pub) = cfg("device-b", "B 电脑");
        let secret = "MySecret123";
        let frame = build_request(&a, &b.device_id, &b_pub, secret).expect("构造请求");
        let raw = serde_json::to_string(&frame).unwrap();
        assert!(!raw.contains(secret), "配对码不得明文出现在请求帧中");
        assert_eq!(get_str(&frame, "type"), PAIR_REQUEST);
        let parsed = parse_request(&frame, &b, &a_pub, "192.168.1.10").expect("B 解密请求");
        assert_eq!(parsed.secret, secret);
        assert_eq!(parsed.device_id, a.device_id);
        assert_eq!(parsed.device_name, "A 电脑");
        assert_eq!(parsed.device_pub, a_pub, "配对请求应带出已验签的发起方公钥");
        assert_eq!(parsed.request_hash, request_hash(&frame));
        assert_eq!(parsed.sas, sas_for_request(&frame));
        assert_eq!(parsed.sas.len(), 6);
        assert!(parsed.sas.bytes().all(|b| b.is_ascii_digit()));
        // 换一台设备无法解密
        let (c, c_pub) = cfg("device-c", "C 电脑");
        assert!(parse_request(&frame, &c, &a_pub, "192.168.1.10").is_err());
        // 篡改字段必须验签失败
        let mut tampered = frame.clone();
        tampered["device_name"] = json!("伪造者");
        assert!(parse_request(&tampered, &b, &a_pub, "192.168.1.10").is_err());
        // 错误公钥验签失败
        assert!(parse_request(&frame, &b, &c_pub, "192.168.1.10").is_err());

        // pv 被改动或删除必须拒绝（版本不一致或签名不符）。
        let mut old_pv = frame.clone();
        old_pv["pv"] = json!(1);
        assert!(parse_request(&old_pv, &b, &a_pub, "192.168.1.10").is_err());
        let mut no_pv = frame.clone();
        no_pv.as_object_mut().unwrap().remove("pv");
        assert!(parse_request(&no_pv, &b, &a_pub, "192.168.1.10").is_err());

        let accept = build_accept(&b, &parsed.request_id, &parsed.request_hash, &a.device_id)
            .expect("B 回签确认");
        let (aid, aname) = parse_accept(
            &accept,
            &parsed.request_id,
            &parsed.request_hash,
            &b.device_id,
            &a.device_id,
            &b_pub,
        )
        .expect("A 校验确认");
        assert_eq!(aid, b.device_id);
        assert_eq!(aname, "B 电脑");
        // 无 sent 公钥绝不兜底；哈希、对端 ID、接收方 ID 不符一律拒绝。
        assert!(parse_accept(
            &accept, &parsed.request_id, &parsed.request_hash, &b.device_id, &a.device_id, ""
        )
        .is_err());
        assert!(parse_accept(
            &accept, &parsed.request_id, "deadbeef", &b.device_id, &a.device_id, &b_pub
        )
        .is_err());
        assert!(parse_accept(
            &accept, &parsed.request_id, &parsed.request_hash, "peer-x", &a.device_id, &b_pub
        )
        .is_err());
        assert!(parse_accept(
            &accept, &parsed.request_id, &parsed.request_hash, &b.device_id, "peer-other", &b_pub
        )
        .is_err());
        assert!(parse_accept(
            &accept, "wrong-id", &parsed.request_hash, &b.device_id, &a.device_id, &b_pub
        )
        .is_err());
        assert!(parse_accept(
            &accept, &parsed.request_id, &parsed.request_hash, &b.device_id, &a.device_id, &c_pub
        )
        .is_err());
        // 请求公钥兜底仅允许 B 校验请求本身，确认帧永不兜底。
        let parsed_fallback = parse_request(&frame, &b, "", "192.168.1.10").expect("帧内公钥兜底");
        assert_eq!(parsed_fallback.secret, secret);
        assert_eq!(parsed_fallback.device_pub, a_pub, "兜底验签时也应记录帧内公钥");
        assert!(parse_request(&frame, &b, &c_pub, "192.168.1.10").is_err());
    }

    #[test]
    fn signed_reject_and_sas_binding() {
        let (a, a_pub) = cfg("device-a", "A 电脑");
        let (b, b_pub) = cfg("device-b", "B 电脑");
        let f1 = build_request(&a, &b.device_id, &b_pub, "secret-one").unwrap();
        let f2 = build_request(&a, &b.device_id, &b_pub, "secret-one").unwrap();
        assert_ne!(
            request_hash(&f1),
            request_hash(&f2),
            "每次请求的临时密钥/nonce 不同，request_hash 必须不同"
        );
        let h1 = request_hash(&f1);
        assert_ne!(
            sas_from_hash(&h1),
            sas_from_hash(&format!("{:0>64}", "1"))
        );

        let rid = get_str(&f1, "request_id");
        let rej = build_reject(&b, &rid, &h1, &a.device_id, "对方未同意配对").unwrap();
        let name = parse_reject(
            &rej, &rid, &h1, &b.device_id, &a.device_id, &b_pub,
        )
        .expect("合法拒绝帧验签通过");
        assert_eq!(name, "B 电脑");
        assert!(parse_reject(
            &rej, &rid, &h1, &b.device_id, &a.device_id, ""
        )
        .is_err());
        assert!(parse_reject(
            &rej, &rid, &h1, &b.device_id, &a.device_id, &a_pub
        )
        .is_err());
        assert!(parse_reject(
            &rej, &rid, "bad-hash", &b.device_id, &a.device_id, &b_pub
        )
        .is_err());
        assert!(parse_reject(
            &rej, &rid, &h1, &b.device_id, "other-id", &b_pub
        )
        .is_err());
        // 篡改拒绝原因也会破坏签名。
        let mut tampered_reason = rej.clone();
        tampered_reason["reason"] = json!("配对码错误次数过多");
        assert!(parse_reject(
            &tampered_reason, &rid, &h1, &b.device_id, &a.device_id, &b_pub
        )
        .is_err());
        let forged = build_reject(&a, &rid, &h1, &a.device_id, "伪造拒绝").unwrap();
        assert!(parse_reject(
            &forged, &rid, &h1, &b.device_id, &a.device_id, &b_pub
        )
        .is_err());
    }

    #[test]
    fn signed_pairing_frames_survive_json_wire_roundtrip() {
        // 模拟真实 TCP：serde_json::to_vec 写出后再 from_slice 解析（未开 float_roundtrip 的默认解析器），
        // 三种签名帧在 200 次往返下验签与哈希必须 100% 稳定，且 ts 必须是整数类型。
        for i in 0..200 {
            let (a, a_pub) = cfg(&format!("roundtrip-a-{i}"), &format!("A{i}"));
            let (b, b_pub) = cfg(&format!("roundtrip-b-{i}"), &format!("B{i}"));
            let req = build_request(&a, &b.device_id, &b_pub, &format!("secret-{i:04}")).unwrap();
            assert!(req.get("ts").and_then(|v| v.as_i64()).is_some(), "请求 ts 必须为整数");
            let req_wire = serde_json::from_slice::<Value>(&serde_json::to_vec(&req).unwrap()).unwrap();
            let parsed = parse_request(&req_wire, &b, &a_pub, "127.0.0.1")
                .unwrap_or_else(|e| panic!("第 {i} 次请求 JSON 往返后验签失败：{e}"));
            assert_eq!(parsed.request_hash, request_hash(&req_wire));

            let acc = build_accept(&b, &parsed.request_id, &parsed.request_hash, &a.device_id).unwrap();
            assert!(acc.get("ts").and_then(|v| v.as_i64()).is_some(), "确认 ts 必须为整数");
            let acc_wire = serde_json::from_slice::<Value>(&serde_json::to_vec(&acc).unwrap()).unwrap();
            parse_accept(
                &acc_wire, &parsed.request_id, &parsed.request_hash, &b.device_id, &a.device_id, &b_pub,
            )
            .unwrap_or_else(|e| panic!("第 {i} 次确认 JSON 往返后验签失败：{e}"));

            let rej = build_reject(&b, &parsed.request_id, &parsed.request_hash, &a.device_id, "测试原因").unwrap();
            assert!(rej.get("ts").and_then(|v| v.as_i64()).is_some(), "拒绝 ts 必须为整数");
            let rej_wire = serde_json::from_slice::<Value>(&serde_json::to_vec(&rej).unwrap()).unwrap();
            parse_reject(
                &rej_wire, &parsed.request_id, &parsed.request_hash, &b.device_id, &a.device_id, &b_pub,
            )
            .unwrap_or_else(|e| panic!("第 {i} 次拒绝 JSON 往返后验签失败：{e}"));
        }
    }
}

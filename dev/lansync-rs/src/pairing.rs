//! 免配对码一键配对（安全版）。
//!
//! 流程：A 通过免密轻量发现看到 B → A 点「配对」→ 用 B 的 ECDSA 公钥对应的
//! ECDH 公钥做一次性密钥协商，并用 ChaCha20-Poly1305 加密新生成的配对码，
//! 再由 A 的设备私钥对整个请求签名 → B 界面显示「A 请求配对」→ B 点「确定」后
//! 才能用 B 的私钥解开配对码并写入配置，同时回签一条确认帧给 A。
//!
//! 配对码全程不在局域网明文出现，嗅探者即使抓到完整帧也无法解密；
//! 双方必须由设备私钥签名，且必须有一方人工点「确定」才会生效。

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use serde_json::{json, Value};
use sha2::Sha256;

use crate::device_key::{
    ecdh_private_from_ecdsa_private_hex, ecdh_public_from_ecdsa_public_hex, ecdh_raw_secret,
    generate_ephemeral_ecdh, sign_hex, verify_hex,
};
use crate::engine::SessionConfig;
use crate::identity::random_bytes;
use crate::protocol::get_str;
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
    ]))
    .unwrap_or_default()
}

fn accept_signing_bytes(frame: &Value) -> Vec<u8> {
    serde_json::to_vec(&json!([
        PAIR_ACCEPT,
        get_str(frame, "request_id"),
        get_str(frame, "device_id"),
        get_str(frame, "device_name"),
        frame.get("ts"),
        get_str(frame, "pub"),
    ]))
    .unwrap_or_default()
}

/// 回应 pair_hello：只公开设备身份与公钥，不涉及配对码或共享文件夹。
pub fn build_hello_ack(local: &SessionConfig) -> Result<Value, String> {
    let pub_hex = crate::device_key::public_hex_from_private(&local.device_key)?;
    Ok(json!({
        "type": PAIR_HELLO_ACK,
        "device_id": local.device_id,
        "device_name": local.device_name,
        "pub": pub_hex,
        "sync_port": local.sync_port,
    }))
}

/// A 构造配对请求帧：secret 经 ECDH 协商出的密钥加密，并附设备签名。
pub fn build_request(
    local: &SessionConfig,
    peer_id: &str,
    peer_ecdsa_pub: &str,
    secret: &str,
) -> Result<Value, String> {
    if peer_ecdsa_pub.is_empty() {
        return Err("对方尚未广播设备公钥，请稍候或先刷新设备列表".to_string());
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
        "request_id": request_id,
        "device_id": local.device_id,
        "device_name": local.device_name,
        "pub": local_pub,
        "ephem_pub": ephem_pub,
        "ciphertext": hex::encode(ciphertext),
        "nonce": hex::encode(nonce),
        "sync_port": local.sync_port,
        "ts": now_secs(),
    });
    let sig = sign_hex(&local.device_key, &request_signing_bytes(&frame))?;
    if let Some(obj) = frame.as_object_mut() {
        obj.insert("sig".to_string(), json!(sig));
    }
    Ok(frame)
}

/// B 校验请求签名与时效，并用自己的静态私钥解开配对码。
pub fn parse_request(
    frame: &Value,
    local: &SessionConfig,
    peer_ecdsa_pub: &str,
    address: &str,
) -> Result<PairRequest, String> {
    if get_str(frame, "type") != PAIR_REQUEST {
        return Err("不是配对请求".to_string());
    }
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
    if (now_secs() - ts).abs() > PAIR_REQUEST_TTL {
        return Err("配对请求已过期".to_string());
    }
    let frame_pub = get_str(frame, "pub");
    let verify_pub = if peer_ecdsa_pub.is_empty() {
        // 发现广播丢失/迟到的兜底：用请求自带公钥验签，仍须对方人工点「确定」。
        frame_pub.as_str()
    } else if !frame_pub.is_empty() && frame_pub != peer_ecdsa_pub {
        return Err("配对请求公钥与发现记录不一致".to_string());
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
        sync_port: frame.get("sync_port").and_then(|v| v.as_i64()).unwrap_or(0),
        device_pub: verify_pub.to_string(),
    })
}

/// 已收到配对请求时给 A 的轻量回执（不表示已同意）。
pub fn build_received(request_id: &str) -> Value {
    json!({"type": PAIR_RECEIVED, "request_id": request_id})
}

/// B 点「确定」后回给 A 的签名确认帧。
pub fn build_accept(local: &SessionConfig, request_id: &str) -> Result<Value, String> {
    let local_pub = crate::device_key::public_hex_from_private(&local.device_key)?;
    let mut frame = json!({
        "type": PAIR_ACCEPT,
        "request_id": request_id,
        "device_id": local.device_id,
        "device_name": local.device_name,
        "pub": local_pub,
        "ts": now_secs(),
    });
    let sig = sign_hex(&local.device_key, &accept_signing_bytes(&frame))?;
    if let Some(obj) = frame.as_object_mut() {
        obj.insert("sig".to_string(), json!(sig));
    }
    Ok(frame)
}

/// A 校验 B 的确认帧签名，确认对方确实点过「确定」。
pub fn parse_accept(
    frame: &Value,
    expected_request_id: &str,
    peer_ecdsa_pub: &str,
) -> Result<(String, String), String> {
    if get_str(frame, "type") != PAIR_ACCEPT {
        return Err("不是配对确认帧".to_string());
    }
    if get_str(frame, "request_id") != expected_request_id {
        return Err("配对确认的请求编号不匹配".to_string());
    }
    let peer_id = get_str(frame, "device_id");
    let peer_name = get_str(frame, "device_name");
    let sig = get_str(frame, "sig");
    if peer_id.is_empty() || sig.is_empty() {
        return Err("配对确认字段不完整".to_string());
    }
    let ts = frame.get("ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if (now_secs() - ts).abs() > PAIR_REQUEST_TTL {
        return Err("配对确认已过期".to_string());
    }
    let frame_pub = get_str(frame, "pub");
    let verify_pub = if peer_ecdsa_pub.is_empty() {
        frame_pub.as_str()
    } else if !frame_pub.is_empty() && frame_pub != peer_ecdsa_pub {
        return Err("配对确认公钥与发现记录不一致".to_string());
    } else {
        peer_ecdsa_pub
    };
    if verify_pub.is_empty() || !verify_hex(verify_pub, &accept_signing_bytes(frame), &sig) {
        return Err("配对确认签名校验失败".to_string());
    }
    Ok((peer_id, peer_name))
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
    fn hello_ack_exposes_identity_only() {
        let (b, b_pub) = cfg("device-b", "B 电脑");
        let ack = build_hello_ack(&b).expect("构造身份回应");
        assert_eq!(get_str(&ack, "type"), PAIR_HELLO_ACK);
        assert_eq!(get_str(&ack, "device_id"), b.device_id);
        assert_eq!(get_str(&ack, "pub"), b_pub);
        let raw = serde_json::to_string(&ack).unwrap();
        assert!(!raw.contains(&b.cluster_secret), "身份回应不得泄漏配对码");
        assert!(!raw.contains("folders"), "身份回应不得泄漏共享文件夹");
    }

    #[test]
    fn request_encrypts_secret_and_accept_is_signed() {
        let (a, _a_pub) = cfg("device-a", "A 电脑");
        let (b, b_pub) = cfg("device-b", "B 电脑");
        let secret = "MySecret123";
        let frame = build_request(&a, &b.device_id, &b_pub, secret).expect("构造请求");
        let raw = serde_json::to_string(&frame).unwrap();
        assert!(!raw.contains(secret), "配对码不得明文出现在请求帧中");
        assert_eq!(get_str(&frame, "type"), PAIR_REQUEST);
        let parsed = parse_request(&frame, &b, &_a_pub, "192.168.1.10").expect("B 解密请求");
        assert_eq!(parsed.secret, secret);
        assert_eq!(parsed.device_id, a.device_id);
        assert_eq!(parsed.device_name, "A 电脑");
        assert_eq!(parsed.device_pub, _a_pub, "配对请求应带出已验签的发起方公钥");
        // 换一台设备无法解密
        let (c, _c_pub) = cfg("device-c", "C 电脑");
        assert!(parse_request(&frame, &c, &_a_pub, "192.168.1.10").is_err());
        // 篡改字段必须验签失败
        let mut tampered = frame.clone();
        if let Some(obj) = tampered.as_object_mut() {
            obj.insert("device_name".to_string(), json!("伪造者"));
        }
        assert!(parse_request(&tampered, &b, &_a_pub, "192.168.1.10").is_err());
        // 错误公钥验签失败
        assert!(parse_request(&frame, &b, &_c_pub, "192.168.1.10").is_err());

        let accept = build_accept(&b, &parsed.request_id).expect("B 回签确认");
        let (aid, aname) = parse_accept(&accept, &parsed.request_id, &b_pub).expect("A 校验确认");
        assert_eq!(aid, b.device_id);
        assert_eq!(aname, "B 电脑");
        assert!(parse_accept(&accept, "wrong-id", &b_pub).is_err());
        // 发现广播丢失时，用帧内自带公钥兜底验签；公钥不一致则拒绝。
        let parsed_fallback = parse_request(&frame, &b, "", "192.168.1.10").expect("帧内公钥兜底");
        assert_eq!(parsed_fallback.secret, secret);
        assert_eq!(parsed_fallback.device_pub, _a_pub, "兜底验签时也应记录帧内公钥");
        assert!(parse_request(&frame, &b, &_c_pub, "192.168.1.10").is_err());
        let (_, _) = parse_accept(&accept, &parsed.request_id, "").expect("确认帧公钥兜底");
    }
}

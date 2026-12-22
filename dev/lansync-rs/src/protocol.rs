//! 线协议：长度前缀帧 + gzip JSON + 签名握手（transcript HMAC + 每设备 ECDSA P-256）。
//!
//! 帧头 9 字节：payload 长度(4) | 类型(1) | 流号(4)。流号让多个文件的
//! 分块在同一 TCP 连接上复用，避免为并发单独建连。字节级保持稳定。

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::FolderConfig;
use crate::crypto::SessionCipher;
use crate::identity::random_bytes;

/// 线协议基础版本。握手入口永远声明这个值：v1 老节点只认它，
/// 新节点通过 `protocol_max` / `protocols` 字段协商出更高的会话版本。
pub const PROTOCOL_VERSION: i64 = 1;
/// 本实现支持的最高会话版本。
/// v2 增加目录清单（空目录同步、目录删除传播）；
/// v3 增加 `folder_busy` 协商（同一文件夹会话级互斥）；
/// v4 增加共享邀请/接受/拒绝/撤销消息；
/// v5 增加清单分桶摘要与大文件块级续传/差分协商。
pub const PROTOCOL_MAX: i64 = 5;
/// 会话版本达到该值时启用目录清单。
pub const PROTOCOL_DIRS: i64 = 2;
/// 会话版本达到该值时，响应方会用 `folder_busy` 拒绝并发同步同一文件夹。
pub const PROTOCOL_FOLDER_SESSIONS: i64 = 3;
/// 会话版本达到该值时，支持共享邀请与接受流程。
pub const PROTOCOL_SHARE: i64 = 4;
/// 会话版本达到该值时，支持分桶摘要与块级续传/差分。
pub const PROTOCOL_V5: i64 = 5;
pub const KIND_JSON: u8 = 1;
pub const KIND_CHUNK: u8 = 2;
pub const KIND_JSON_GZ: u8 = 3;
pub const MAX_FRAME: usize = 128 * 1024 * 1024;
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
pub const READ_TIMEOUT: Duration = Duration::from_secs(240);
/// 握手阶段（未认证）JSON 帧上限：hello/challenge/auth/welcome 只含少量元数据。
pub const HANDSHAKE_MAX_FRAME: usize = 4 * 1024 * 1024;

#[derive(Debug)]
pub enum ProtocolError {
    Io(io::Error),
    Closed,
    FrameTooLarge(u32),
    Malformed(String),
    Auth(String),
    Protocol(String),
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtocolError::Io(err) => write!(f, "{err}"),
            ProtocolError::Closed => write!(f, "connection closed"),
            ProtocolError::FrameTooLarge(size) => write!(f, "frame too large: {size}"),
            ProtocolError::Malformed(msg) => write!(f, "malformed frame: {msg}"),
            ProtocolError::Auth(msg) => write!(f, "{msg}"),
            ProtocolError::Protocol(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

impl From<io::Error> for ProtocolError {
    fn from(err: io::Error) -> Self {
        ProtocolError::Io(err)
    }
}

#[derive(Debug)]
pub enum Frame {
    Json(Value),
    Chunk { sid: u32, data: Vec<u8> },
}

#[derive(Clone, Debug)]
pub struct PeerInfo {
    pub device_id: String,
    pub device_name: String,
    /// 对端设备身份公钥（ECDSA P-256 blob 十六进制），握手时已用其校验签名。
    pub device_pub: String,
    pub address: String,
    pub sync_port: i64,
    pub folders: Vec<String>,
    /// 对端每个共享文件夹的状态摘要；相同表示无需交换清单。
    pub digests: HashMap<String, String>,
    /// v5：每个文件夹按路径哈希分桶后的摘要；只拉取变化桶的清单。
    pub bucket_digests: HashMap<String, HashMap<String, String>>,
    /// 双方协商出的会话版本：1 = 只同步文件，2 = 额外同步目录清单。
    pub protocol: i64,
    /// true 表示线索来自 UDP 组播/广播发现（局域网），而非 TCP 握手。
    pub from_discovery: bool,
    /// true 表示 folders 字段可信；免密轻量发现包不带 folders，不能据此清空已知列表。
    pub folders_known: bool,
}

impl PeerInfo {
    /// 该对端会话是否支持目录清单。
    pub fn supports_dirs(&self) -> bool {
        self.protocol >= PROTOCOL_DIRS
    }

    /// 该对端是否支持文件夹级会话互斥协议。
    pub fn supports_folder_sessions(&self) -> bool {
        self.protocol >= PROTOCOL_FOLDER_SESSIONS
    }

    /// 该对端是否支持共享邀请与接受流程。
    pub fn supports_share(&self) -> bool {
        self.protocol >= PROTOCOL_SHARE
    }

    /// 该对端是否支持分桶摘要与块级续传/差分（协议 v5）。
    pub fn supports_v5(&self) -> bool {
        self.protocol >= PROTOCOL_V5
    }
}

/// 协商会话版本：取双方最高版本中的较小者，且不低于 1。
///
/// 老节点不看 `protocol_max`，只会回 `protocol: 1`，于是自然降级到 1。
pub fn negotiate_version(peer_max: i64) -> i64 {
    let peer_max = peer_max.max(PROTOCOL_VERSION);
    peer_max.min(PROTOCOL_MAX).max(PROTOCOL_VERSION)
}

pub struct FrameReader {
    inner: BufReader<TcpStream>,
    cipher: Option<SessionCipher>,
    max_frame: usize,
    deadline: Option<Instant>,
    /// 停机取消令牌：设置后读循环用短轮询超时检查，及时退出而不等读超时。
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    read_timeout: Duration,
}

impl FrameReader {
    pub fn new(stream: TcpStream) -> ProtocolResult<Self> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        Ok(Self {
            inner: BufReader::new(stream),
            cipher: None,
            max_frame: MAX_FRAME,
            deadline: None,
            cancel: None,
            read_timeout: READ_TIMEOUT,
        })
    }

    pub fn set_cancel_token(&mut self, token: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.cancel = Some(token);
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|token| token.load(std::sync::atomic::Ordering::SeqCst))
    }

    pub fn set_max_frame(&mut self, limit: usize) {
        self.max_frame = limit.max(1024);
    }

    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn apply_deadline(&self) -> ProtocolResult<()> {
        if let Some(deadline) = self.deadline {
            let now = Instant::now();
            if now >= deadline {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "handshake deadline exceeded",
                )));
            }
            let mut remain = (deadline - now).max(Duration::from_millis(1));
            if self.cancel.is_some() {
                remain = remain.min(Duration::from_millis(200));
            }
            self.inner
                .get_ref()
                .set_read_timeout(Some(remain))
                .map_err(ProtocolError::Io)?;
        } else if self.cancel.is_some() {
            let poll = self.read_timeout.min(Duration::from_millis(200));
            self.inner
                .get_ref()
                .set_read_timeout(Some(poll))
                .map_err(ProtocolError::Io)?;
        }
        Ok(())
    }

    fn read_exact_cancellable(&mut self, buf: &mut [u8]) -> ProtocolResult<()> {
        let started = Instant::now();
        let mut offset = 0usize;
        while offset < buf.len() {
            if self.is_cancelled() {
                return Err(ProtocolError::Closed);
            }
            self.apply_deadline()?;
            match self.inner.read(&mut buf[offset..]) {
                Ok(0) => return Err(ProtocolError::Closed),
                Ok(read) => offset += read,
                Err(err)
                    if err.kind() == io::ErrorKind::Interrupted =>
                {
                    continue;
                }
                Err(err)
                    if err.kind() == io::ErrorKind::TimedOut
                        || err.kind() == io::ErrorKind::WouldBlock =>
                {
                    if self.is_cancelled() {
                        return Err(ProtocolError::Closed);
                    }
                    // 挂取消令牌时读超时被压到 200ms 轮询：只要握手截止时间
                    // （或普通会话的读超时）还没到，就继续等待，不能把一次
                    // 轮询超时当成对端失败。
                    if let Some(deadline) = self.deadline {
                        if Instant::now() < deadline {
                            continue;
                        }
                    } else if self.cancel.is_some()
                        && started.elapsed() < self.read_timeout
                    {
                        continue;
                    }
                    return Err(ProtocolError::Io(err));
                }
                Err(err) => return Err(ProtocolError::Io(err)),
            }
        }
        Ok(())
    }

    pub fn enable_cipher(&mut self, cipher: SessionCipher) {
        self.cipher = Some(cipher);
    }

    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        if let Some(timeout) = timeout {
            self.read_timeout = timeout;
        }
        self.inner.get_ref().set_read_timeout(timeout)
    }

    pub fn peer_address(&self) -> String {
        self.inner
            .get_ref()
            .peer_addr()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_default()
    }

    pub fn read_frame(&mut self) -> ProtocolResult<Frame> {
        self.apply_deadline()?;
        let mut header = [0u8; 9];
        self.read_exact_cancellable(&mut header)?;
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let kind = header[4];
        let sid = u32::from_be_bytes([header[5], header[6], header[7], header[8]]);
        if length as usize > self.max_frame {
            return Err(ProtocolError::FrameTooLarge(length));
        }
        // 不按声明长度一次性预分配（未认证对端可声明 128MB 却一个字节都不发）；
        // 只按实际到达的数据分块增长，减少空连接造成的内存放大。
        let mut payload: Vec<u8> = Vec::with_capacity((length as usize).min(64 * 1024));
        let mut remaining = length as usize;
        while remaining > 0 {
            let chunk = remaining.min(64 * 1024);
            let start = payload.len();
            payload.resize(start + chunk, 0);
            self.read_exact_cancellable(&mut payload[start..])?;
            remaining -= chunk;
        }
        if let Some(cipher) = &mut self.cipher {
            // 把 9 字节明文帧头当作 AAD 认证，防止 kind/sid 被篡改。
            payload = cipher
                .decrypt_aad(&payload, &header)
                .map_err(ProtocolError::Protocol)?;
        }
        if kind == KIND_CHUNK {
            return Ok(Frame::Chunk { sid, data: payload });
        }
        if kind == KIND_JSON_GZ {
            payload = gunzip_limited(&payload, self.max_frame)?;
        }
        let value: Value = serde_json::from_slice(&payload)
            .map_err(|err| ProtocolError::Malformed(err.to_string()))?;
        if !value.is_object() {
            return Err(ProtocolError::Malformed(
                "json frame must be an object".to_string(),
            ));
        }
        Ok(Frame::Json(value))
    }

    /// 便捷读取：只接受 JSON 帧，chunk 视为协议错误。
    pub fn read_json(&mut self) -> ProtocolResult<Value> {
        match self.read_frame()? {
            Frame::Json(value) => Ok(value),
            Frame::Chunk { .. } => Err(ProtocolError::Malformed(
                "unexpected chunk during handshake".to_string(),
            )),
        }
    }

    pub fn shutdown(&self) {
        let _ = self.inner.get_ref().shutdown(std::net::Shutdown::Both);
    }
}

pub struct FrameWriter {
    inner: BufWriter<TcpStream>,
    cipher: Option<SessionCipher>,
}

impl FrameWriter {
    pub fn new(stream: TcpStream) -> ProtocolResult<Self> {
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        Ok(Self {
            inner: BufWriter::new(stream),
            cipher: None,
        })
    }

    pub fn enable_cipher(&mut self, cipher: SessionCipher) {
        self.cipher = Some(cipher);
    }

    /// 握手阶段把写超时收紧到握手期限，避免大 challenge 写入卡满 60 秒。
    pub fn set_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.inner.get_ref().set_write_timeout(Some(timeout))?;
        Ok(())
    }

    pub fn write_json(&mut self, value: &Value, gz: bool) -> io::Result<()> {
        let data = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        let (kind, payload) = if gz && data.len() > 512 {
            match gzip(&data) {
                Ok(compressed) => (KIND_JSON_GZ, compressed),
                Err(_) => (KIND_JSON, data),
            }
        } else {
            (KIND_JSON, data)
        };
        let (header, payload) = match &mut self.cipher {
            Some(cipher) => {
                let header = build_header(payload.len() + CIPHER_TAG_LEN, kind, 0);
                let ct = cipher
                    .encrypt_aad(&payload, &header)
                    .map_err(|err| io::Error::new(io::ErrorKind::Other, err))?;
                (header, ct)
            }
            None => (build_header(payload.len(), kind, 0), payload),
        };
        self.inner.write_all(&header)?;
        self.inner.write_all(&payload)?;
        self.inner.flush()
    }

    pub fn write_chunk(&mut self, sid: u32, payload: &[u8]) -> io::Result<()> {
        match &mut self.cipher {
            Some(cipher) => {
                let header = build_header(payload.len() + CIPHER_TAG_LEN, KIND_CHUNK, sid);
                let ct = cipher
                    .encrypt_aad(payload, &header)
                    .map_err(|err| io::Error::new(io::ErrorKind::Other, err))?;
                self.inner.write_all(&header)?;
                self.inner.write_all(&ct)
            }
            None => {
                let header = build_header(payload.len(), KIND_CHUNK, sid);
                self.inner.write_all(&header)?;
                self.inner.write_all(payload)
            }
        }
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    pub fn shutdown(&self) {
        let _ = self.inner.get_ref().shutdown(std::net::Shutdown::Both);
    }
}

/// ChaCha20-Poly1305 认证标签长度；帧头里的长度是“密文长度” = 明文长度 + 该值。
const CIPHER_TAG_LEN: usize = 16;

/// 构造 9 字节帧头（4 字节长度 + 1 字节 kind + 4 字节 sid）。
fn build_header(length: usize, kind: u8, sid: u32) -> [u8; 9] {
    let len = length as u32;
    let mut header = [0u8; 9];
    header[..4].copy_from_slice(&len.to_be_bytes());
    header[4] = kind;
    header[5..].copy_from_slice(&sid.to_be_bytes());
    header
}

fn gzip(data: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(5));
    encoder.write_all(data)?;
    encoder.finish()
}

fn gunzip_limited(data: &[u8], limit: usize) -> ProtocolResult<Vec<u8>> {
    let decoder = GzDecoder::new(data);
    let mut limited = decoder.take(limit as u64 + 1);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|err| ProtocolError::Malformed(err.to_string()))?;
    if out.len() > limit {
        return Err(ProtocolError::Malformed(
            "decompressed frame too large".to_string(),
        ));
    }
    Ok(out)
}

type ProtocolResult<T> = Result<T, ProtocolError>;

/// HMAC-SHA256(secret, "context|payload") 的十六进制摘要。
fn hmac_hex(secret: &str, context: &str, payload: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key length");
    mac.update(context.as_bytes());
    mac.update(b"|");
    mac.update(payload.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// 规范化 JSON：serde_json 默认 Map 为 BTreeMap，键按字典序输出，两端一致。
fn canonical_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// 握手 transcript 阶段 1：绑定完整 hello 与 challenge 核心字段
/// （含 protocol_max/folders/digests/bucket_digests/device_pub/sync_port）。
fn transcript_stage1(hello: &Value, challenge_core: &Value) -> String {
    let hello_hash = sha256_hex(format!("hello|{}", canonical_json(hello)).as_bytes());
    sha256_hex(format!("challenge|{}|{}", hello_hash, canonical_json(challenge_core)).as_bytes())
}

fn transcript_stage2(stage1: &str) -> String {
    sha256_hex(format!("auth|{stage1}").as_bytes())
}

fn local_public_hex(device_key: &str) -> ProtocolResult<String> {
    if device_key.is_empty() {
        return Err(ProtocolError::Auth(
            "本机缺少设备身份密钥，无法完成签名握手".to_string(),
        ));
    }
    crate::device_key::public_hex_from_private(device_key)
        .map_err(|err| ProtocolError::Auth(format!("本机设备身份密钥无效：{err}")))
}

/// 会话密钥派生使用的 transcript 上下文（stage2）。
pub fn session_context(stage2: &str) -> String {
    stage2.to_string()
}

pub fn constant_time_eq(left: &str, right: &str) -> bool {
    let a = left.as_bytes();
    let b = right.as_bytes();
    // 长度不同也走同样成本的比较，避免时间侧信道泄露长度信息。
    let mut diff: usize = a.len() ^ b.len();
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = *a.get(i).unwrap_or(&0) as usize;
        let y = *b.get(i).unwrap_or(&0) as usize;
        diff |= x ^ y;
    }
    diff == 0
}

pub fn folder_ids(folders: &[FolderConfig]) -> Vec<Value> {
    folders
        .iter()
        .filter(|f| f.enabled)
        .map(|f| Value::String(f.id.clone()))
        .collect()
}

pub fn get_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

pub fn get_i64(value: &Value, key: &str) -> i64 {
    match value.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

pub fn get_bool(value: &Value, key: &str) -> bool {
    match value.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => !s.is_empty() && s != "0" && !s.eq_ignore_ascii_case("false"),
        _ => false,
    }
}

pub fn get_string_list(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}

pub fn new_nonce() -> String {
    hex::encode(random_bytes(16))
}

/// 远端传来的文本（握手错误原因、设备名等）进入日志/界面/状态前必须截断并去掉控制字符，
/// 防止对端用超长字符串或换行伪造日志、撑爆事件流。
pub fn clean_remote_text(raw: &str, fallback: &str, limit: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control())
        .take(limit)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

pub struct HandshakeParams<'a> {
    pub secret: &'a str,
    pub device_id: &'a str,
    pub device_name: &'a str,
    /// 本机设备身份私钥（ECDSA P-256 blob 十六进制）。
    pub device_key: &'a str,
    pub folders: &'a [FolderConfig],
    /// 各共享文件夹状态摘要（folder_id → digest），用于跳过无变化的清单交换。
    pub digests: &'a HashMap<String, String>,
    /// v5：各文件夹分桶摘要（folder_id → 桶 → 摘要）。
    pub bucket_digests: &'a HashMap<String, HashMap<String, String>>,
    pub sync_port: i64,
    pub address: &'a str,
}

pub fn client_handshake(
    reader: &mut FrameReader,
    writer: &mut FrameWriter,
    params: HandshakeParams<'_>,
) -> ProtocolResult<PeerInfo> {
    reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    reader.set_max_frame(HANDSHAKE_MAX_FRAME);
    reader.set_deadline(Some(Instant::now() + HANDSHAKE_TIMEOUT));
    writer.set_write_timeout(HANDSHAKE_TIMEOUT)?;
    let client_nonce = new_nonce();
    let client_pub = local_public_hex(params.device_key)?;
    let hello = json!({
        "type": "hello",
        "auth": "signed-v2",
        "protocol": PROTOCOL_VERSION,
        "protocol_max": PROTOCOL_MAX,
        "device_id": params.device_id,
        "device_name": params.device_name,
        "device_pub": client_pub,
        "nonce": client_nonce,
        "folders": folder_ids(params.folders),
        "digests": params.digests,
        "bucket_digests": params.bucket_digests,
        "sync_port": params.sync_port,
    });
    writer.write_json(&hello, false)?;

    let challenge = reader.read_json()?;
    let kind = get_str(&challenge, "type");
    if kind == "error" {
        return Err(ProtocolError::Auth(clean_remote_text(
            &get_str(&challenge, "message"),
            "对端拒绝了握手",
            200,
        )));
    }
    if kind != "challenge" {
        return Err(ProtocolError::Protocol(format!(
            "unexpected handshake message: {}",
            clean_remote_text(&kind, "?", 32)
        )));
    }
    if get_i64(&challenge, "protocol") != PROTOCOL_VERSION {
        return Err(ProtocolError::Protocol(
            "protocol version mismatch".to_string(),
        ));
    }
    if get_str(&challenge, "auth") != "signed-v2" {
        return Err(ProtocolError::Auth(
            "对端协议过旧或不支持签名握手，请升级两端到同一版本".to_string(),
        ));
    }
    let peer_max = get_i64(&challenge, "protocol_max");
    // signed-v2 握手是 1.0.x 引入的，必然支持共享邀请（v4+）；不允许声称
    // protocol_max<4 把自己伪装成旧协议来绕过共享授权流程。
    let session_version = negotiate_version(peer_max).max(PROTOCOL_SHARE);
    let peer_id = get_str(&challenge, "device_id");
    let peer_pub = get_str(&challenge, "device_pub").to_lowercase();
    if peer_id.is_empty() || peer_id == params.device_id || peer_pub.is_empty() {
        return Err(ProtocolError::Protocol("invalid peer identity".to_string()));
    }
    // challenge 核心字段 = 去掉 MAC/签名后的对象；任何能力字段被篡改都会改变 transcript。
    let mut challenge_core = challenge.clone();
    if let Some(obj) = challenge_core.as_object_mut() {
        obj.remove("server_mac");
        obj.remove("server_sig");
    }
    let stage1 = transcript_stage1(&hello, &challenge_core);
    let expected = hmac_hex(params.secret, "server-mac-v2", &stage1);
    if !constant_time_eq(&expected, &get_str(&challenge, "server_mac")) {
        return Err(ProtocolError::Auth("集群口令不一致".to_string()));
    }
    if !crate::device_key::verify_hex(
        &peer_pub,
        stage1.as_bytes(),
        &get_str(&challenge, "server_sig"),
    ) {
        return Err(ProtocolError::Auth(
            "对端设备身份签名校验失败".to_string(),
        ));
    }
    let stage2 = transcript_stage2(&stage1);
    let client_sig = crate::device_key::sign_hex(params.device_key, stage2.as_bytes())
        .map_err(ProtocolError::Auth)?;
    writer.write_json(
        &json!({
            "type": "auth",
            "auth": "signed-v2",
            "client_mac": hmac_hex(params.secret, "client-mac-v2", &stage2),
            "client_sig": client_sig,
        }),
        false,
    )?;
    let welcome = reader.read_json()?;
    if get_str(&welcome, "type") == "error" {
        return Err(ProtocolError::Auth(clean_remote_text(
            &get_str(&welcome, "message"),
            "authentication failed",
            200,
        )));
    }
    if get_str(&welcome, "type") != "welcome" {
        return Err(ProtocolError::Protocol(format!(
            "unexpected handshake message: {}",
            clean_remote_text(&get_str(&welcome, "type"), "?", 32)
        )));
    }
    if get_str(&welcome, "device_id") != peer_id
        || get_str(&welcome, "auth") != "signed-v2"
        || !constant_time_eq(
            &hmac_hex(params.secret, "welcome-mac-v2", &stage2),
            &get_str(&welcome, "welcome_mac"),
        )
    {
        return Err(ProtocolError::Auth(
            "握手完成确认校验失败".to_string(),
        ));
    }
    reader.set_deadline(None);
    reader.set_max_frame(MAX_FRAME);
    reader.set_read_timeout(Some(READ_TIMEOUT))?;
    writer.set_write_timeout(Duration::from_secs(60))?;
    let server_nonce = get_str(&challenge, "nonce");
    let context = session_context(&stage2);
    reader.enable_cipher(SessionCipher::derive_with_context(
        params.secret,
        &client_nonce,
        &server_nonce,
        true,
        &context,
    ));
    writer.enable_cipher(SessionCipher::derive_with_context(
        params.secret,
        &client_nonce,
        &server_nonce,
        true,
        &context,
    ));
    Ok(PeerInfo {
        device_id: peer_id,
        device_name: clean_remote_text(&get_str(&challenge, "device_name"), "peer", 64),
        device_pub: peer_pub,
        address: params.address.to_string(),
        sync_port: get_i64(&challenge, "sync_port"),
        folders: get_string_list(&challenge, "folders"),
        digests: digest_map(&challenge),
        bucket_digests: bucket_digest_map(&challenge),
        protocol: session_version,
        from_discovery: false,
        folders_known: true,
    })
}

pub fn server_handshake(
    reader: &mut FrameReader,
    writer: &mut FrameWriter,
    params: HandshakeParams<'_>,
) -> ProtocolResult<PeerInfo> {
    server_handshake_with_first(reader, writer, params, None)
}

/// 与 server_handshake 相同，但允许调用方先读入首帧并分流（配对请求 vs 常规同步握手）。
pub fn server_handshake_with_first(
    reader: &mut FrameReader,
    writer: &mut FrameWriter,
    params: HandshakeParams<'_>,
    first_frame: Option<Value>,
) -> ProtocolResult<PeerInfo> {
    reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    reader.set_max_frame(HANDSHAKE_MAX_FRAME);
    reader.set_deadline(Some(Instant::now() + HANDSHAKE_TIMEOUT));
    writer.set_write_timeout(HANDSHAKE_TIMEOUT)?;
    let hello = match first_frame {
        Some(value) => value,
        None => reader.read_json()?,
    };
    if get_str(&hello, "type") != "hello" {
        let _ = writer.write_json(&json!({"type": "error", "message": "expected hello"}), false);
        return Err(ProtocolError::Protocol("expected hello".to_string()));
    }
    if get_i64(&hello, "protocol") != PROTOCOL_VERSION {
        let _ = writer.write_json(
            &json!({"type": "error", "message": "protocol mismatch"}),
            false,
        );
        return Err(ProtocolError::Protocol(
            "protocol version mismatch".to_string(),
        ));
    }
    if get_str(&hello, "auth") != "signed-v2" {
        let _ = writer.write_json(
            &json!({"type": "error", "message": "legacy handshake not supported"}),
            false,
        );
        return Err(ProtocolError::Auth(
            "对端协议过旧或不支持签名握手，请升级两端到同一版本".to_string(),
        ));
    }
    let peer_max = get_i64(&hello, "protocol_max");
    // 同客户端：signed-v2 对端一律按 v4+ 处理，堵住伪造低版本绕过共享邀请。
    let session_version = negotiate_version(peer_max).max(PROTOCOL_SHARE);
    let peer_id = get_str(&hello, "device_id");
    let client_nonce = get_str(&hello, "nonce");
    let client_pub = get_str(&hello, "device_pub").to_lowercase();
    if peer_id.is_empty()
        || peer_id == params.device_id
        || client_nonce.is_empty()
        || client_pub.is_empty()
    {
        let _ = writer.write_json(
            &json!({"type": "error", "message": "invalid identity"}),
            false,
        );
        return Err(ProtocolError::Protocol("invalid peer identity".to_string()));
    }
    let server_pub = local_public_hex(params.device_key)?;
    let server_nonce = new_nonce();
    let challenge_core = json!({
        "type": "challenge",
        "auth": "signed-v2",
        "protocol": PROTOCOL_VERSION,
        "protocol_max": PROTOCOL_MAX,
        "nonce": server_nonce,
        "device_id": params.device_id,
        "device_name": params.device_name,
        "device_pub": server_pub,
        "folders": folder_ids(params.folders),
        "digests": params.digests,
        "bucket_digests": params.bucket_digests,
        "sync_port": params.sync_port,
    });
    let stage1 = transcript_stage1(&hello, &challenge_core);
    let server_sig = crate::device_key::sign_hex(params.device_key, stage1.as_bytes())
        .map_err(ProtocolError::Auth)?;
    let mut challenge = challenge_core;
    if let Some(obj) = challenge.as_object_mut() {
        obj.insert(
            "server_mac".into(),
            Value::String(hmac_hex(params.secret, "server-mac-v2", &stage1)),
        );
        obj.insert("server_sig".into(), Value::String(server_sig));
    }
    writer.write_json(&challenge, false)?;
    let stage2 = transcript_stage2(&stage1);
    let auth = match reader.read_json() {
        Ok(value) => value,
        Err(ProtocolError::Io(err))
            if err.kind() == io::ErrorKind::TimedOut
                || err.kind() == io::ErrorKind::WouldBlock =>
        {
            return Err(ProtocolError::Auth("authentication timeout".to_string()));
        }
        Err(ProtocolError::Closed) => {
            return Err(ProtocolError::Auth("authentication timeout".to_string()));
        }
        Err(err) => return Err(err),
    };
    if get_str(&auth, "type") != "auth" {
        let _ = writer.write_json(&json!({"type": "error", "message": "expected auth"}), false);
        return Err(ProtocolError::Protocol("expected auth".to_string()));
    }
    let expected = hmac_hex(params.secret, "client-mac-v2", &stage2);
    if !constant_time_eq(&expected, &get_str(&auth, "client_mac")) {
        let _ = writer.write_json(
            &json!({"type": "error", "message": "bad credentials"}),
            false,
        );
        return Err(ProtocolError::Auth("集群口令不一致".to_string()));
    }
    if get_str(&auth, "auth") != "signed-v2"
        || !crate::device_key::verify_hex(
            &client_pub,
            stage2.as_bytes(),
            &get_str(&auth, "client_sig"),
        )
    {
        let _ = writer.write_json(
            &json!({"type": "error", "message": "bad device signature"}),
            false,
        );
        return Err(ProtocolError::Auth(
            "对端设备身份签名校验失败".to_string(),
        ));
    }
    writer.write_json(
        &json!({
            "type": "welcome",
            "auth": "signed-v2",
            "protocol": PROTOCOL_VERSION,
            "protocol_max": PROTOCOL_MAX,
            "device_id": params.device_id,
            "welcome_mac": hmac_hex(params.secret, "welcome-mac-v2", &stage2),
        }),
        false,
    )?;
    reader.set_deadline(None);
    reader.set_max_frame(MAX_FRAME);
    reader.set_read_timeout(Some(READ_TIMEOUT))?;
    writer.set_write_timeout(Duration::from_secs(60))?;
    let context = session_context(&stage2);
    reader.enable_cipher(SessionCipher::derive_with_context(
        params.secret,
        &client_nonce,
        &server_nonce,
        false,
        &context,
    ));
    writer.enable_cipher(SessionCipher::derive_with_context(
        params.secret,
        &client_nonce,
        &server_nonce,
        false,
        &context,
    ));
    Ok(PeerInfo {
        device_id: peer_id,
        device_name: clean_remote_text(&get_str(&hello, "device_name"), "peer", 64),
        device_pub: client_pub,
        address: params.address.to_string(),
        sync_port: get_i64(&hello, "sync_port"),
        folders: get_string_list(&hello, "folders"),
        digests: digest_map(&hello),
        bucket_digests: bucket_digest_map(&hello),
        protocol: session_version,
        from_discovery: false,
        folders_known: true,
    })
}

fn bucket_digest_map(value: &Value) -> HashMap<String, HashMap<String, String>> {
    value
        .get("bucket_digests")
        .and_then(|folders| folders.as_object())
        .map(|folders| {
            folders
                .iter()
                .filter_map(|(folder_id, buckets)| {
                    let map = buckets.as_object()?;
                    let parsed: HashMap<String, String> = map
                        .iter()
                        .filter_map(|(bucket, digest)| {
                            digest
                                .as_str()
                                .map(|digest| (bucket.clone(), digest.to_string()))
                        })
                        .collect();
                    if parsed.is_empty() {
                        None
                    } else {
                        Some((folder_id.clone(), parsed))
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn digest_map(value: &Value) -> HashMap<String, String> {
    value
        .get("digests")
        .and_then(|digests| digests.as_object())
        .map(|map| {
            map.iter()
                .filter_map(|(folder_id, digest)| {
                    digest
                        .as_str()
                        .map(|digest| (folder_id.clone(), digest.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn hmac_matches_known_vector() {
        assert_eq!(
            hmac_hex("secret", "server-mac-v2", "abc"),
            "8a082292ea24a95c9c48dfbd1c4d371aed955efa79503234f7b335c8775efa85"
        );
    }

    #[test]
    fn clean_remote_text_strips_control_and_truncates() {
        // 对端可用换行伪造日志行：控制字符必须去掉。
        assert_eq!(clean_remote_text("ok\r\nINFO 伪造", "fallback", 64), "okINFO 伪造");
        assert_eq!(clean_remote_text("  \t\n ", "fallback", 64), "fallback");
        assert_eq!(clean_remote_text("abcdef", "fallback", 3), "abc");
        // 中文按字符截断，不产生半个 UTF-8。
        assert_eq!(clean_remote_text("中文设备名", "fallback", 2), "中文");
        assert_eq!(clean_remote_text("", "未知", 10), "未知");
    }

    #[test]
    fn frame_roundtrip_and_gzip() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = FrameReader::new(stream).unwrap();
            let a = reader.read_json().unwrap();
            let b = reader.read_json().unwrap();
            let c = match reader.read_frame().unwrap() {
                Frame::Chunk { sid, data } => (sid, data),
                _ => panic!("expected chunk"),
            };
            (a, b, c)
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut writer = FrameWriter::new(stream).unwrap();
        writer
            .write_json(&json!({"type":"a","text":"中文"}), false)
            .unwrap();
        let big = "x".repeat(2000);
        writer
            .write_json(&json!({"type":"b","text":big}), true)
            .unwrap();
        writer.write_chunk(7, b"hello").unwrap();
        writer.flush().unwrap();
        let (a, b, c) = handle.join().unwrap();
        assert_eq!(get_str(&a, "text"), "中文");
        assert_eq!(get_str(&b, "text").len(), 2000);
        assert_eq!(c.0, 7);
        assert_eq!(c.1, b"hello");
    }

    #[test]
    fn encrypted_frame_roundtrip() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = FrameReader::new(stream).unwrap();
            reader.enable_cipher(SessionCipher::derive("secret123", "na", "nb", false));
            let a = reader.read_json().unwrap();
            let chunk = match reader.read_frame().unwrap() {
                Frame::Chunk { sid, data } => (sid, data),
                _ => panic!("expected chunk"),
            };
            (a, chunk)
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut writer = FrameWriter::new(stream).unwrap();
        writer.enable_cipher(SessionCipher::derive("secret123", "na", "nb", true));
        writer.write_json(&json!({"type":"secret","v":42}), false).unwrap();
        writer.write_chunk(9, b"chunkdata").unwrap();
        writer.flush().unwrap();
        let (a, chunk) = handle.join().unwrap();
        assert_eq!(a["v"].as_i64(), Some(42));
        assert_eq!(chunk.0, 9);
        assert_eq!(chunk.1, b"chunkdata");
    }

    #[test]
    fn encrypted_frame_header_tamper_is_rejected() {
        // 帧头（长度/kind/sid）纳入 AAD 后，中间人翻转 kind 必须导致解密失败，
        // 不能被静默接受。
        use std::io::Write;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = FrameReader::new(stream).unwrap();
            reader.enable_cipher(SessionCipher::derive("secret123", "na", "nb", false));
            reader.read_frame().is_err()
        });
        let mut cipher = SessionCipher::derive("secret123", "na", "nb", true);
        let payload = serde_json::to_vec(&json!({"type":"x"})).unwrap();
        let header = build_header(payload.len() + CIPHER_TAG_LEN, KIND_JSON, 0);
        let ct = cipher.encrypt_aad(&payload, &header).unwrap();
        let mut frame = Vec::new();
        frame.extend_from_slice(&header);
        frame.extend_from_slice(&ct);
        frame[4] ^= 0xff; // 篡改 kind 字节
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(&frame).unwrap();
        stream.flush().unwrap();
        assert!(server.join().unwrap(), "篡改帧头后必须解密失败");
    }

    #[test]
    fn garbage_frame_is_rejected() {
        use std::io::Write;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0u8; 9];
            header[..4].copy_from_slice(&10u32.to_be_bytes());
            header[4] = KIND_JSON;
            stream.write_all(&header).unwrap();
            stream.write_all(b"not json!!").unwrap();
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream).unwrap();
        assert!(reader.read_frame().is_err(), "垃圾帧必须报错而不是 panic");
        server.join().unwrap();
    }

    #[test]
    fn oversized_frame_is_rejected_before_payload() {
        use std::io::Write;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0u8; 9];
            header[..4].copy_from_slice(&u32::MAX.to_be_bytes());
            header[4] = KIND_JSON;
            stream.write_all(&header).unwrap();
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream).unwrap();
        match reader.read_frame() {
            Err(ProtocolError::FrameTooLarge(size)) => assert_eq!(size, u32::MAX),
            other => panic!("应拒绝超大帧，实际 {other:?}"),
        }
        server.join().unwrap();
    }

    #[test]
    fn handshake_reader_rejects_oversized_frame() {
        use std::io::Write;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0u8; 9];
            let too_big = (HANDSHAKE_MAX_FRAME + 1) as u32;
            header[..4].copy_from_slice(&too_big.to_be_bytes());
            header[4] = KIND_JSON;
            stream.write_all(&header).unwrap();
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream).unwrap();
        reader.set_max_frame(HANDSHAKE_MAX_FRAME);
        match reader.read_frame() {
            Err(ProtocolError::FrameTooLarge(size)) => {
                assert_eq!(size, (HANDSHAKE_MAX_FRAME + 1) as u32)
            }
            other => panic!("应拒绝超大握手帧，实际 {other:?}"),
        }
        server.join().unwrap();
    }

    #[test]
    fn handshake_rejects_wrong_secret() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let folders = vec![FolderConfig {
            id: "shared".to_string(),
            path: "C:\\tmp".to_string(),
            name: "shared".to_string(),
            enabled: true,
            peers: Vec::new(),
            pending: Vec::new(),
        }];
        let server_folders = folders.clone();
        let server_key = crate::device_key::generate_private_hex().unwrap();
        let client_key = crate::device_key::generate_private_hex().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, addr) = listener.accept().unwrap();
            let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
            let mut writer = FrameWriter::new(stream).unwrap();
            server_handshake(
                &mut reader,
                &mut writer,
                HandshakeParams {
                    secret: "server-secret",
                    device_id: "server",
                    device_name: "srv",
                    device_key: &server_key,
                    folders: &server_folders,
                    digests: &HashMap::new(),
                    bucket_digests: &HashMap::new(),
                    sync_port: 8788,
                    address: &addr.ip().to_string(),
                },
            )
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
        let mut writer = FrameWriter::new(stream).unwrap();
        let result = client_handshake(
            &mut reader,
            &mut writer,
            HandshakeParams {
                secret: "client-secret",
                device_id: "client",
                device_name: "cli",
                device_key: &client_key,
                folders: &folders,
                digests: &HashMap::new(),
                bucket_digests: &HashMap::new(),
                sync_port: 8789,
                address: "127.0.0.1",
            },
        );
        assert!(result.is_err(), "错误配对码必须握手失败");
        // 服务端同样应拒绝（具体错误类型取决于竞态：认证失败或连接关闭）。
        let server_result = server.join().unwrap();
        assert!(server_result.is_err(), "服务端必须拒绝错误配对码");
    }

    #[test]
    fn handshake_between_two_peers() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let folders = vec![FolderConfig {
            id: "shared".to_string(),
            path: "C:\\tmp".to_string(),
            name: "shared".to_string(),
            enabled: true,
            peers: Vec::new(),
            pending: Vec::new(),
        }];
        let server_folders = folders.clone();
        let digests: HashMap<String, String> =
            [("shared".to_string(), "abcdef".to_string())]
                .into_iter()
                .collect();
        let server_digests = digests.clone();
        let server_key = crate::device_key::generate_private_hex().unwrap();
        let server_pub_expected =
            crate::device_key::public_hex_from_private(&server_key).unwrap();
        let client_key = crate::device_key::generate_private_hex().unwrap();
        let client_pub_expected =
            crate::device_key::public_hex_from_private(&client_key).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, addr) = listener.accept().unwrap();
            let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
            let mut writer = FrameWriter::new(stream).unwrap();
            server_handshake(
                &mut reader,
                &mut writer,
                HandshakeParams {
                    secret: "secret",
                    device_id: "server",
                    device_name: "srv",
                    device_key: &server_key,
                    folders: &server_folders,
                    digests: &server_digests,
                    bucket_digests: &HashMap::new(),
                    sync_port: 8788,
                    address: &addr.ip().to_string(),
                },
            )
            .unwrap()
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
        let mut writer = FrameWriter::new(stream).unwrap();
        let peer = client_handshake(
            &mut reader,
            &mut writer,
            HandshakeParams {
                secret: "secret",
                device_id: "client",
                device_name: "cli",
                device_key: &client_key,
                folders: &folders,
                digests: &digests,
                bucket_digests: &HashMap::new(),
                sync_port: 8789,
                address: "127.0.0.1",
            },
        )
        .unwrap();
        assert_eq!(peer.device_id, "server");
        assert_eq!(peer.device_pub, server_pub_expected);
        assert_eq!(peer.folders, vec!["shared".to_string()]);
        assert_eq!(
            peer.digests.get("shared").map(String::as_str),
            Some("abcdef"),
            "对端摘要应随握手交换"
        );
        assert_eq!(
            peer.protocol, PROTOCOL_MAX,
            "两个新版本节点应协商到双方最高版本"
        );
        assert!(peer.supports_dirs());
        assert!(peer.supports_folder_sessions());
        let server_peer = server.join().unwrap();
        assert_eq!(server_peer.device_id, "client");
        assert_eq!(server_peer.device_pub, client_pub_expected);
    }

    #[test]
    fn handshake_survives_slow_peer_with_cancel_polling() {
        // 回归：挂取消令牌后读超时被压到 200ms 轮询；真实网络里对端
        // 回包稍慢（这里 450ms）不能被误判成握手失败。
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_key = crate::device_key::generate_private_hex().unwrap();
        let client_key = crate::device_key::generate_private_hex().unwrap();
        let server_folders: Vec<FolderConfig> = Vec::new();
        let client_folders: Vec<FolderConfig> = Vec::new();
        let server = std::thread::spawn(move || {
            let (stream, addr) = listener.accept().unwrap();
            // 模拟慢对端：先等 450ms 再开始握手应答。
            std::thread::sleep(Duration::from_millis(450));
            let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
            let mut writer = FrameWriter::new(stream).unwrap();
            server_handshake(
                &mut reader,
                &mut writer,
                HandshakeParams {
                    secret: "secret",
                    device_id: "server",
                    device_name: "srv",
                    device_key: &server_key,
                    folders: &server_folders,
                    digests: &HashMap::new(),
                    bucket_digests: &HashMap::new(),
                    sync_port: 8788,
                    address: &addr.ip().to_string(),
                },
            )
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
        reader.set_cancel_token(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let mut writer = FrameWriter::new(stream).unwrap();
        let peer = client_handshake(
            &mut reader,
            &mut writer,
            HandshakeParams {
                secret: "secret",
                device_id: "client",
                device_name: "cli",
                device_key: &client_key,
                folders: &client_folders,
                digests: &HashMap::new(),
                bucket_digests: &HashMap::new(),
                sync_port: 8789,
                address: "127.0.0.1",
            },
        )
        .expect("慢对端在握手截止时间内必须成功");
        assert_eq!(peer.device_id, "server");
        server.join().unwrap().expect("服务端握手应成功");
    }
    #[test]
    fn legacy_unsigned_handshake_is_rejected() {
        // 旧版不签名握手（无 auth/device_pub/server_sig）必须被拒绝，降级不能静默。
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
            let mut writer = FrameWriter::new(stream).unwrap();
            let _hello = reader.read_json().unwrap();
            let _ = writer.write_json(
                &json!({
                    "type": "challenge",
                    "protocol": 1,
                    "nonce": "legacy-nonce",
                    "server_mac": "deadbeef",
                    "device_id": "old-server",
                    "device_name": "old",
                    "folders": ["shared"],
                    "sync_port": 8788,
                }),
                false,
            );
        });
        let folders = vec![FolderConfig {
            id: "shared".to_string(),
            path: "C:\\tmp".to_string(),
            name: "shared".to_string(),
            enabled: true,
            peers: Vec::new(),
            pending: Vec::new(),
        }];
        let client_key = crate::device_key::generate_private_hex().unwrap();
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
        let mut writer = FrameWriter::new(stream).unwrap();
        let result = client_handshake(
            &mut reader,
            &mut writer,
            HandshakeParams {
                secret: "secret",
                device_id: "client",
                device_name: "cli",
                device_key: &client_key,
                folders: &folders,
                digests: &HashMap::new(),
                bucket_digests: &HashMap::new(),
                sync_port: 8789,
                address: "127.0.0.1",
            },
        );
        assert!(result.is_err(), "旧版未签名握手必须被拒绝");
        server.join().unwrap();
    }

    #[test]
    fn handshake_rejects_tampered_capability_fields() {
        // 中间人篡改 challenge 里的能力字段（如 folders/sync_port）必须导致校验失败。
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_key = crate::device_key::generate_private_hex().unwrap();
        let server_pub = crate::device_key::public_hex_from_private(&server_key).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
            let mut writer = FrameWriter::new(stream).unwrap();
            let hello = reader.read_json().unwrap();
            let challenge_core = json!({
                "type": "challenge",
                "auth": "signed-v2",
                "protocol": PROTOCOL_VERSION,
                "protocol_max": PROTOCOL_MAX,
                "nonce": "server-nonce",
                "device_id": "server",
                "device_name": "srv",
                "device_pub": server_pub,
                "folders": ["shared"],
                "digests": {},
                "bucket_digests": {},
                "sync_port": 8788,
            });
            let stage1 = transcript_stage1(&hello, &challenge_core);
            let sig = crate::device_key::sign_hex(&server_key, stage1.as_bytes()).unwrap();
            let mut tampered = challenge_core.clone();
            tampered["folders"] = json!(["evil"]);
            tampered["server_mac"] =
                Value::String(hmac_hex("secret", "server-mac-v2", &stage1));
            tampered["server_sig"] = Value::String(sig);
            let _ = writer.write_json(&tampered, false);
        });
        let folders = vec![FolderConfig {
            id: "shared".to_string(),
            path: "C:\\tmp".to_string(),
            name: "shared".to_string(),
            enabled: true,
            peers: Vec::new(),
            pending: Vec::new(),
        }];
        let client_key = crate::device_key::generate_private_hex().unwrap();
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
        let mut writer = FrameWriter::new(stream).unwrap();
        let result = client_handshake(
            &mut reader,
            &mut writer,
            HandshakeParams {
                secret: "secret",
                device_id: "client",
                device_name: "cli",
                device_key: &client_key,
                folders: &folders,
                digests: &HashMap::new(),
                bucket_digests: &HashMap::new(),
                sync_port: 8789,
                address: "127.0.0.1",
            },
        );
        assert!(result.is_err(), "篡改握手能力字段必须被拒绝");
        server.join().unwrap();
    }

    #[test]
    fn negotiate_version_prefers_common_max() {
        assert_eq!(negotiate_version(PROTOCOL_MAX), PROTOCOL_MAX);
        assert_eq!(negotiate_version(99), PROTOCOL_MAX);
        assert_eq!(negotiate_version(0), PROTOCOL_VERSION);
        assert_eq!(negotiate_version(1), PROTOCOL_VERSION);
    }

    #[test]
    fn old_peer_falls_back_to_v1() {
        // v1 老节点不返回 protocol_max（get_i64 得到 0）。
        let version = negotiate_version(0);
        assert_eq!(version, 1);
        let peer = PeerInfo {
            device_id: "old".to_string(),
            device_name: "old".to_string(),
            device_pub: String::new(),
            address: "127.0.0.1".to_string(),
            sync_port: 8788,
            folders: vec!["shared".to_string()],
            digests: HashMap::new(),
            bucket_digests: HashMap::new(),
            protocol: version,
            from_discovery: false,
            folders_known: true,
        };
        assert!(!peer.supports_dirs(), "v1 对端不能启用目录同步");
        assert!(
            !peer.supports_folder_sessions(),
            "v1 对端不能启用文件夹会话互斥"
        );
    }

    #[test]
    fn folder_sessions_require_v3() {
        let peer_at = |protocol: i64| PeerInfo {
            device_id: "peer".to_string(),
            device_name: "peer".to_string(),
            device_pub: String::new(),
            address: "127.0.0.1".to_string(),
            sync_port: 8788,
            folders: vec!["shared".to_string()],
            digests: HashMap::new(),
            bucket_digests: HashMap::new(),
            protocol,
            from_discovery: false,
            folders_known: true,
        };
        assert!(peer_at(2).supports_dirs());
        assert!(
            !peer_at(2).supports_folder_sessions(),
            "v2 对端仍走旧的并行同步路径，不能收到 folder_busy"
        );
        assert!(peer_at(3).supports_dirs());
        assert!(peer_at(3).supports_folder_sessions());
        assert!(!peer_at(4).supports_v5(), "v4 对端不做分桶摘要与块续传");
        assert!(peer_at(5).supports_v5());
    }

    #[test]
    fn handshake_carries_protocol_negotiation_fields() {
        // 直接检查序列化出的字段是否符合“老节点入口 + 新能力声明”的约定。
        let hello = json!({
            "type": "hello",
            "protocol": PROTOCOL_VERSION,
            "protocol_max": PROTOCOL_MAX,
        });
        assert_eq!(get_i64(&hello, "protocol"), 1);
        assert_eq!(get_i64(&hello, "protocol_max"), PROTOCOL_MAX);
        assert_eq!(
            negotiate_version(get_i64(&hello, "protocol_max")),
            PROTOCOL_MAX
        );
    }

    #[test]
    fn server_rejects_legacy_unsigned_hello() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_key = crate::device_key::generate_private_hex().unwrap();
        let folders: Vec<FolderConfig> = Vec::new();
        let server = std::thread::spawn(move || {
            let (stream, addr) = listener.accept().unwrap();
            let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
            let mut writer = FrameWriter::new(stream).unwrap();
            server_handshake(
                &mut reader,
                &mut writer,
                HandshakeParams {
                    secret: "secret",
                    device_id: "server",
                    device_name: "srv",
                    device_key: &server_key,
                    folders: &folders,
                    digests: &HashMap::new(),
                    bucket_digests: &HashMap::new(),
                    sync_port: 8788,
                    address: &addr.ip().to_string(),
                },
            )
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
        let mut writer = FrameWriter::new(stream).unwrap();
        writer
            .write_json(
                &json!({
                    "type": "hello",
                    "protocol": 1,
                    "protocol_max": PROTOCOL_MAX,
                    "device_id": "legacy-client",
                    "device_name": "legacy",
                    "nonce": "nonce-legacy",
                    "folders": [],
                    "sync_port": 8789,
                }),
                false,
            )
            .unwrap();
        let reply = reader.read_json().unwrap();
        assert_eq!(get_str(&reply, "type"), "error");
        assert!(
            get_str(&reply, "message").contains("legacy"),
            "旧版未签名 hello 应收到明确拒绝：{reply}"
        );
        match server.join().unwrap() {
            Err(ProtocolError::Auth(message)) => {
                assert!(message.contains("签名握手"), "{message}")
            }
            other => panic!("旧版未签名握手必须被服务端拒绝，实际 {other:?}"),
        }
    }

    #[test]
    fn server_rejects_bad_client_signature_even_with_valid_hmac() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_key = crate::device_key::generate_private_hex().unwrap();
        let claimed_key = crate::device_key::generate_private_hex().unwrap();
        let claimed_pub = crate::device_key::public_hex_from_private(&claimed_key).unwrap();
        let wrong_key = crate::device_key::generate_private_hex().unwrap();
        let folders: Vec<FolderConfig> = Vec::new();
        let server = std::thread::spawn(move || {
            let (stream, addr) = listener.accept().unwrap();
            let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
            let mut writer = FrameWriter::new(stream).unwrap();
            server_handshake(
                &mut reader,
                &mut writer,
                HandshakeParams {
                    secret: "secret",
                    device_id: "server",
                    device_name: "srv",
                    device_key: &server_key,
                    folders: &folders,
                    digests: &HashMap::new(),
                    bucket_digests: &HashMap::new(),
                    sync_port: 8788,
                    address: &addr.ip().to_string(),
                },
            )
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = FrameReader::new(stream.try_clone().unwrap()).unwrap();
        let mut writer = FrameWriter::new(stream).unwrap();
        let hello = json!({
            "type": "hello",
            "auth": "signed-v2",
            "protocol": PROTOCOL_VERSION,
            "protocol_max": PROTOCOL_MAX,
            "device_id": "impostor",
            "device_name": "impostor",
            "device_pub": claimed_pub,
            "nonce": "client-nonce",
            "folders": [],
            "digests": {},
            "bucket_digests": {},
            "sync_port": 8789,
        });
        writer.write_json(&hello, false).unwrap();
        let challenge = reader.read_json().unwrap();
        let mut core = challenge.clone();
        if let Some(obj) = core.as_object_mut() {
            obj.remove("server_mac");
            obj.remove("server_sig");
        }
        let stage1 = transcript_stage1(&hello, &core);
        let stage2 = transcript_stage2(&stage1);
        let bad_sig = crate::device_key::sign_hex(&wrong_key, stage2.as_bytes()).unwrap();
        writer
            .write_json(
                &json!({
                    "type": "auth",
                    "auth": "signed-v2",
                    "client_mac": hmac_hex("secret", "client-mac-v2", &stage2),
                    "client_sig": bad_sig,
                }),
                false,
            )
            .unwrap();
        let reply = reader.read_json().unwrap();
        assert_eq!(get_str(&reply, "type"), "error");
        assert!(get_str(&reply, "message").contains("signature"), "{reply}");
        match server.join().unwrap() {
            Err(ProtocolError::Auth(message)) => {
                assert!(message.contains("签名校验失败"), "{message}")
            }
            other => panic!("客户端签名错误必须被服务端拒绝，实际 {other:?}"),
        }
    }

    #[test]
    fn constant_time_eq_handles_different_lengths() {
        assert!(constant_time_eq("secret", "secret"));
        assert!(!constant_time_eq("secret", "secre"));
        assert!(!constant_time_eq("secret", "secret2"));
        assert!(!constant_time_eq("", "a"));
        assert!(constant_time_eq("", ""));
    }
}

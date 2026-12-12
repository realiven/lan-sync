//! 线协议：长度前缀帧 + gzip JSON + HMAC-SHA256 双向挑战应答。
//!
//! 帧头 9 字节：payload 长度(4) | 类型(1) | 流号(4)。流号让多个文件的
//! 分块在同一 TCP 连接上复用，避免为并发单独建连。字节级与 Python 版一致。

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

use crate::config::FolderConfig;
use crate::identity::random_bytes;

pub const PROTOCOL_VERSION: i64 = 1;
pub const KIND_JSON: u8 = 1;
pub const KIND_CHUNK: u8 = 2;
pub const KIND_JSON_GZ: u8 = 3;
pub const MAX_FRAME: usize = 128 * 1024 * 1024;
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
pub const READ_TIMEOUT: Duration = Duration::from_secs(240);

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
    pub address: String,
    pub sync_port: i64,
    pub folders: Vec<String>,
}

pub struct FrameReader {
    inner: BufReader<TcpStream>,
}

impl FrameReader {
    pub fn new(stream: TcpStream) -> ProtocolResult<Self> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        Ok(Self {
            inner: BufReader::new(stream),
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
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
        let mut header = [0u8; 9];
        self.inner.read_exact(&mut header).map_err(|err| {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                ProtocolError::Closed
            } else {
                ProtocolError::Io(err)
            }
        })?;
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let kind = header[4];
        let sid = u32::from_be_bytes([header[5], header[6], header[7], header[8]]);
        if length as usize > MAX_FRAME {
            return Err(ProtocolError::FrameTooLarge(length));
        }
        let mut payload = vec![0u8; length as usize];
        if length > 0 {
            self.inner.read_exact(&mut payload)?;
        }
        if kind == KIND_CHUNK {
            return Ok(Frame::Chunk { sid, data: payload });
        }
        if kind == KIND_JSON_GZ {
            payload = gunzip_limited(&payload)?;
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
}

impl FrameWriter {
    pub fn new(stream: TcpStream) -> ProtocolResult<Self> {
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        Ok(Self {
            inner: BufWriter::new(stream),
        })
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
        self.write_header(payload.len(), kind, 0)?;
        self.inner.write_all(&payload)?;
        self.inner.flush()
    }

    pub fn write_chunk(&mut self, sid: u32, payload: &[u8]) -> io::Result<()> {
        self.write_header(payload.len(), KIND_CHUNK, sid)?;
        self.inner.write_all(payload)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    pub fn shutdown(&self) {
        let _ = self.inner.get_ref().shutdown(std::net::Shutdown::Both);
    }

    fn write_header(&mut self, length: usize, kind: u8, sid: u32) -> io::Result<()> {
        let len = length as u32;
        let mut header = [0u8; 9];
        header[..4].copy_from_slice(&len.to_be_bytes());
        header[4] = kind;
        header[5..].copy_from_slice(&sid.to_be_bytes());
        self.inner.write_all(&header)
    }
}

fn gzip(data: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(5));
    encoder.write_all(data)?;
    encoder.finish()
}

fn gunzip_limited(data: &[u8]) -> ProtocolResult<Vec<u8>> {
    let decoder = GzDecoder::new(data);
    let mut limited = decoder.take(MAX_FRAME as u64 + 1);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|err| ProtocolError::Malformed(err.to_string()))?;
    if out.len() > MAX_FRAME {
        return Err(ProtocolError::Malformed(
            "decompressed frame too large".to_string(),
        ));
    }
    Ok(out)
}

type ProtocolResult<T> = Result<T, ProtocolError>;

/// HMAC-SHA256(secret, "first:second:device_id") 的十六进制摘要。
pub fn proof(secret: &str, first: &str, second: &str, device_id: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key length");
    mac.update(format!("{first}:{second}:{device_id}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn constant_time_eq(left: &str, right: &str) -> bool {
    let a = left.as_bytes();
    let b = right.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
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

pub struct HandshakeParams<'a> {
    pub secret: &'a str,
    pub device_id: &'a str,
    pub device_name: &'a str,
    pub folders: &'a [FolderConfig],
    pub sync_port: i64,
    pub address: &'a str,
}

pub fn client_handshake(
    reader: &mut FrameReader,
    writer: &mut FrameWriter,
    params: HandshakeParams<'_>,
) -> ProtocolResult<PeerInfo> {
    reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let client_nonce = new_nonce();
    writer.write_json(
        &json!({
            "type": "hello",
            "protocol": PROTOCOL_VERSION,
            "device_id": params.device_id,
            "device_name": params.device_name,
            "nonce": client_nonce,
            "folders": folder_ids(params.folders),
            "sync_port": params.sync_port,
        }),
        false,
    )?;

    let challenge = reader.read_json()?;
    let kind = get_str(&challenge, "type");
    if kind == "error" {
        return Err(ProtocolError::Auth(
            non_empty(&get_str(&challenge, "message"), "peer rejected"),
        ));
    }
    if kind != "challenge" {
        return Err(ProtocolError::Protocol(format!(
            "unexpected handshake message: {kind}"
        )));
    }
    if get_i64(&challenge, "protocol") != PROTOCOL_VERSION {
        return Err(ProtocolError::Protocol(
            "protocol version mismatch".to_string(),
        ));
    }
    let peer_id = get_str(&challenge, "device_id");
    let peer_nonce = get_str(&challenge, "nonce");
    if peer_id.is_empty() || peer_id == params.device_id {
        return Err(ProtocolError::Protocol("invalid peer identity".to_string()));
    }
    let expected = proof(params.secret, &client_nonce, &peer_nonce, &peer_id);
    if !constant_time_eq(&expected, &get_str(&challenge, "server_mac")) {
        return Err(ProtocolError::Auth("集群口令不一致".to_string()));
    }
    writer.write_json(
        &json!({
            "type": "auth",
            "client_mac": proof(params.secret, &peer_nonce, &client_nonce, params.device_id),
        }),
        false,
    )?;
    let welcome = reader.read_json()?;
    if get_str(&welcome, "type") == "error" {
        return Err(ProtocolError::Auth(non_empty(
            &get_str(&welcome, "message"),
            "authentication failed",
        )));
    }
    if get_str(&welcome, "type") != "welcome" {
        return Err(ProtocolError::Protocol(format!(
            "unexpected handshake message: {}",
            get_str(&welcome, "type")
        )));
    }
    if get_str(&welcome, "device_id") != peer_id {
        return Err(ProtocolError::Auth(
            "peer identity changed during handshake".to_string(),
        ));
    }
    reader.set_read_timeout(Some(READ_TIMEOUT))?;
    Ok(PeerInfo {
        device_id: peer_id,
        device_name: non_empty(&get_str(&challenge, "device_name"), "peer"),
        address: params.address.to_string(),
        sync_port: get_i64(&challenge, "sync_port"),
        folders: get_string_list(&challenge, "folders"),
    })
}

pub fn server_handshake(
    reader: &mut FrameReader,
    writer: &mut FrameWriter,
    params: HandshakeParams<'_>,
) -> ProtocolResult<PeerInfo> {
    reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let hello = reader.read_json()?;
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
    let peer_id = get_str(&hello, "device_id");
    let client_nonce = get_str(&hello, "nonce");
    if peer_id.is_empty() || peer_id == params.device_id || client_nonce.is_empty() {
        let _ = writer.write_json(
            &json!({"type": "error", "message": "invalid identity"}),
            false,
        );
        return Err(ProtocolError::Protocol("invalid peer identity".to_string()));
    }
    let server_nonce = new_nonce();
    writer.write_json(
        &json!({
            "type": "challenge",
            "protocol": PROTOCOL_VERSION,
            "nonce": server_nonce,
            "server_mac": proof(params.secret, &client_nonce, &server_nonce, params.device_id),
            "device_id": params.device_id,
            "device_name": params.device_name,
            "folders": folder_ids(params.folders),
            "sync_port": params.sync_port,
        }),
        false,
    )?;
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
    let expected = proof(params.secret, &server_nonce, &client_nonce, &peer_id);
    if !constant_time_eq(&expected, &get_str(&auth, "client_mac")) {
        let _ = writer.write_json(
            &json!({"type": "error", "message": "bad credentials"}),
            false,
        );
        return Err(ProtocolError::Auth("集群口令不一致".to_string()));
    }
    writer.write_json(
        &json!({
            "type": "welcome",
            "device_id": params.device_id,
            "device_name": params.device_name,
            "folders": folder_ids(params.folders),
            "sync_port": params.sync_port,
        }),
        false,
    )?;
    reader.set_read_timeout(Some(READ_TIMEOUT))?;
    Ok(PeerInfo {
        device_id: peer_id,
        device_name: non_empty(&get_str(&hello, "device_name"), "peer"),
        address: params.address.to_string(),
        sync_port: get_i64(&hello, "sync_port"),
        folders: get_string_list(&hello, "folders"),
    })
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
    use std::net::TcpListener;

    #[test]
    fn hmac_matches_python() {
        assert_eq!(
            proof("secret", "a", "b", "device-1"),
            "6589b471ca6c41e042f86b9cfcb0f04c6674c1420277e69b449899bd69e7bd5f"
        );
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
    fn handshake_rejects_wrong_secret() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let folders = vec![FolderConfig {
            id: "shared".to_string(),
            path: "C:\\tmp".to_string(),
            name: "shared".to_string(),
            enabled: true,
            peers: Vec::new(),
        }];
        let server_folders = folders.clone();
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
                    folders: &server_folders,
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
                folders: &folders,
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
        }];
        let server_folders = folders.clone();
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
                    folders: &server_folders,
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
                folders: &folders,
                sync_port: 8789,
                address: "127.0.0.1",
            },
        )
        .unwrap();
        assert_eq!(peer.device_id, "server");
        assert_eq!(peer.folders, vec!["shared".to_string()]);
        assert_eq!(server.join().unwrap().device_id, "client");
    }
}
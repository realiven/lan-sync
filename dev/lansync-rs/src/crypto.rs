//! 会话加密：ChaCha20-Poly1305 AEAD。
//!
//! 握手完成（transcript 经 HMAC + 设备签名校验）后，双方用
//! cluster_secret + 两个随机 nonce + 握手 transcript 上下文经 HKDF-SHA256
//! 派生收发两把会话密钥，之后所有控制消息和文件块都逐帧加密，计数器 nonce 防重放。

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;

pub struct SessionCipher {
    tx: ChaCha20Poly1305,
    rx: ChaCha20Poly1305,
    tx_counter: u64,
    rx_counter: u64,
}

impl SessionCipher {
    /// 派生方向密钥：is_client=true 时 tx = client→server，rx = server→client。
    pub fn derive(secret: &str, client_nonce: &str, server_nonce: &str, is_client: bool) -> Self {
        Self::derive_with_context(secret, client_nonce, server_nonce, is_client, "")
    }

    /// 带握手 transcript 上下文的派生：会话密钥与会话双方身份/能力绑定。
    pub fn derive_with_context(
        secret: &str,
        client_nonce: &str,
        server_nonce: &str,
        is_client: bool,
        context: &str,
    ) -> Self {
        let hk = Hkdf::<Sha256>::new(Some(b"lansync-session-v1"), secret.as_bytes());
        let mut info = Vec::with_capacity(client_nonce.len() + server_nonce.len() + context.len() + 2);
        info.extend_from_slice(client_nonce.as_bytes());
        info.push(b'|');
        info.extend_from_slice(server_nonce.as_bytes());
        if !context.is_empty() {
            info.push(b'|');
            info.extend_from_slice(context.as_bytes());
        }
        let mut okm = [0u8; 64];
        hk.expand(&info, &mut okm).expect("hkdf expand 64 bytes");
        let c2s = ChaCha20Poly1305::new(Key::from_slice(&okm[..32]));
        let s2c = ChaCha20Poly1305::new(Key::from_slice(&okm[32..]));
        let (tx, rx) = if is_client { (c2s, s2c) } else { (s2c, c2s) };
        Self {
            tx,
            rx,
            tx_counter: 0,
            rx_counter: 0,
        }
    }

    fn make_nonce(counter: u64) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        nonce
    }

    pub fn encrypt(&mut self, data: &[u8]) -> Result<Vec<u8>, String> {
        let nonce = Self::make_nonce(self.tx_counter);
        self.tx_counter = self.tx_counter.checked_add(1).ok_or("nonce exhausted")?;
        self.tx
            .encrypt(Nonce::from_slice(&nonce), data)
            .map_err(|_| "encrypt failed".to_string())
    }

    pub fn decrypt(&mut self, data: &[u8]) -> Result<Vec<u8>, String> {
        let nonce = Self::make_nonce(self.rx_counter);
        self.rx_counter = self.rx_counter.checked_add(1).ok_or("nonce exhausted")?;
        self.rx
            .decrypt(Nonce::from_slice(&nonce), data)
            .map_err(|_| "decrypt failed".to_string())
    }

    /// 带附加认证数据（AAD）的加密：用于把明文帧头（长度/kind/sid）纳入认证，
    /// 防止中间人翻转 kind 或改写流号而不被发现。counter 语义与不带 AAD 版本一致。
    pub fn encrypt_aad(&mut self, data: &[u8], aad: &[u8]) -> Result<Vec<u8>, String> {
        use chacha20poly1305::aead::Payload;
        let nonce = Self::make_nonce(self.tx_counter);
        self.tx_counter = self.tx_counter.checked_add(1).ok_or("nonce exhausted")?;
        self.tx
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: data, aad })
            .map_err(|_| "encrypt failed".to_string())
    }

    pub fn decrypt_aad(&mut self, data: &[u8], aad: &[u8]) -> Result<Vec<u8>, String> {
        use chacha20poly1305::aead::Payload;
        let nonce = Self::make_nonce(self.rx_counter);
        self.rx_counter = self.rx_counter.checked_add(1).ok_or("nonce exhausted")?;
        self.rx
            .decrypt(Nonce::from_slice(&nonce), Payload { msg: data, aad })
            .map_err(|_| "decrypt failed".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_server_roundtrip_and_direction() {
        let mut client = SessionCipher::derive("secret123", "nonce-a", "nonce-b", true);
        let mut server = SessionCipher::derive("secret123", "nonce-a", "nonce-b", false);
        for index in 0..5 {
            let plain = format!("message-{index}").into_bytes();
            let cipher = client.encrypt(&plain).unwrap();
            assert_ne!(cipher, plain);
            assert_eq!(server.decrypt(&cipher).unwrap(), plain);
        }
        let plain = b"server-to-client".to_vec();
        let cipher = server.encrypt(&plain).unwrap();
        assert_eq!(client.decrypt(&cipher).unwrap(), plain);
    }

    #[test]
    fn tamper_and_wrong_secret_are_rejected() {
        let mut client = SessionCipher::derive("secret123", "a", "b", true);
        let mut server = SessionCipher::derive("secret123", "a", "b", false);
        let mut cipher = client.encrypt(b"payload").unwrap();
        cipher[0] ^= 0x01;
        assert!(server.decrypt(&cipher).is_err());

        let mut client2 = SessionCipher::derive("secret123", "a", "b", true);
        let mut wrong = SessionCipher::derive("secret456", "a", "b", false);
        let cipher = client2.encrypt(b"payload").unwrap();
        assert!(wrong.decrypt(&cipher).is_err());
    }

    #[test]
    fn nonce_counter_rejects_replay_and_reorder() {
        let mut client = SessionCipher::derive("secret123", "a", "b", true);
        let mut server = SessionCipher::derive("secret123", "a", "b", false);
        let first = client.encrypt(b"one").unwrap();
        let second = client.encrypt(b"two").unwrap();
        // 顺序错乱（用第二个先解）必须失败；计数器是逐帧递增的。
        assert!(server.decrypt(&second).is_err());
        let mut server2 = SessionCipher::derive("secret123", "a", "b", false);
        let first2 = client.encrypt(b"three").unwrap();
        assert!(server2.decrypt(&first2).is_err());
        let _ = (first, second);
    }
}
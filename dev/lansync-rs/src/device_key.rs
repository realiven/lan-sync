//! 每设备独立身份密钥（ECDSA P-256，Windows CNG / bcrypt.dll）。
//!
//! 集群口令是对称的：知道口令的设备可以自称任意 device_id。引入设备私钥后，
//! 握手 transcript 由本机私钥签名，对端校验公钥；一旦用户授权了某台设备，
//! 就把它的 device_id 与公钥绑定，之后声称同一 device_id 但拿不出对应私钥的
//! 连接会被拒绝。私钥只保存在本机 config.json，绝不出现在 API/日志中。

#[cfg(windows)]
mod imp {
    use sha2::{Digest, Sha256};
    use windows_sys::Win32::Security::Cryptography::{
        BCryptDeriveKey, BCryptDestroySecret, BCryptExportKey, BCryptFinalizeKeyPair,
        BCryptGenerateKeyPair, BCryptImportKeyPair, BCryptOpenAlgorithmProvider,
        BCryptSecretAgreement, BCryptSignHash, BCryptVerifySignature, BCRYPT_ALG_HANDLE,
        BCRYPT_ECCPRIVATE_BLOB, BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDH_PRIVATE_P256_MAGIC,
        BCRYPT_ECDH_P256_ALGORITHM, BCRYPT_ECDH_PUBLIC_P256_MAGIC,
        BCRYPT_ECDSA_PRIVATE_P256_MAGIC, BCRYPT_ECDSA_PUBLIC_P256_MAGIC,
        BCRYPT_ECDSA_P256_ALGORITHM, BCRYPT_KDF_RAW_SECRET, BCRYPT_KEY_HANDLE,
        BCRYPT_SECRET_HANDLE,
    };

    const BLOB_HEADER: usize = 8;
    const KEY_LEN: usize = 32;
    const PRIVATE_BLOB_LEN: usize = BLOB_HEADER + KEY_LEN * 3; // magic+cbKey + X + Y + d
    const PUBLIC_BLOB_LEN: usize = BLOB_HEADER + KEY_LEN * 2; // magic+cbKey + X + Y
    const SIG_LEN: usize = 64;

    fn ok(status: i32) -> Result<(), String> {
        if status >= 0 {
            Ok(())
        } else {
            Err(format!("CNG 调用失败（NTSTATUS 0x{:08X}）", status as u32))
        }
    }

    fn open_alg() -> Result<BCRYPT_ALG_HANDLE, String> {
        open_alg_with(BCRYPT_ECDSA_P256_ALGORITHM)
    }

    fn open_alg_with(algorithm: windows_sys::core::PCWSTR) -> Result<BCRYPT_ALG_HANDLE, String> {
        let mut alg: BCRYPT_ALG_HANDLE = std::ptr::null_mut();
        let status = unsafe {
            BCryptOpenAlgorithmProvider(&mut alg, algorithm, std::ptr::null(), 0)
        };
        ok(status)?;
        Ok(alg)
    }

    fn close_alg(alg: BCRYPT_ALG_HANDLE) {
        if !alg.is_null() {
            unsafe { windows_sys::Win32::Security::Cryptography::BCryptCloseAlgorithmProvider(alg, 0) };
        }
    }

    fn destroy_key(key: BCRYPT_KEY_HANDLE) {
        if !key.is_null() {
            unsafe { windows_sys::Win32::Security::Cryptography::BCryptDestroyKey(key) };
        }
    }

    fn import_private(alg: BCRYPT_ALG_HANDLE, blob: &[u8]) -> Result<BCRYPT_KEY_HANDLE, String> {
        let mut key: BCRYPT_KEY_HANDLE = std::ptr::null_mut();
        let status = unsafe {
            BCryptImportKeyPair(
                alg,
                std::ptr::null_mut(),
                BCRYPT_ECCPRIVATE_BLOB,
                &mut key,
                blob.as_ptr(),
                blob.len() as u32,
                0,
            )
        };
        ok(status)?;
        Ok(key)
    }

    fn import_public(alg: BCRYPT_ALG_HANDLE, blob: &[u8]) -> Result<BCRYPT_KEY_HANDLE, String> {
        let mut key: BCRYPT_KEY_HANDLE = std::ptr::null_mut();
        let status = unsafe {
            BCryptImportKeyPair(
                alg,
                std::ptr::null_mut(),
                BCRYPT_ECCPUBLIC_BLOB,
                &mut key,
                blob.as_ptr(),
                blob.len() as u32,
                0,
            )
        };
        ok(status)?;
        Ok(key)
    }

    pub fn generate_private_hex() -> Result<String, String> {
        let alg = open_alg()?;
        let result = (|| -> Result<String, String> {
            let mut key: BCRYPT_KEY_HANDLE = std::ptr::null_mut();
            ok(unsafe { BCryptGenerateKeyPair(alg, &mut key, 256, 0) })?;
            let mut blob = vec![0u8; PRIVATE_BLOB_LEN];
            let mut written = 0u32;
            let status = unsafe {
                BCryptFinalizeKeyPair(key, 0)
            };
            if let Err(err) = ok(status) {
                destroy_key(key);
                return Err(err);
            }
            let status = unsafe {
                BCryptExportKey(
                    key,
                    std::ptr::null_mut(),
                    BCRYPT_ECCPRIVATE_BLOB,
                    blob.as_mut_ptr(),
                    blob.len() as u32,
                    &mut written,
                    0,
                )
            };
            destroy_key(key);
            ok(status)?;
            if written as usize != PRIVATE_BLOB_LEN {
                return Err("导出私钥长度异常".to_string());
            }
            validate_private_blob(&blob)?;
            Ok(hex::encode(blob))
        })();
        close_alg(alg);
        result
    }

    fn validate_private_blob(blob: &[u8]) -> Result<(), String> {
        if blob.len() != PRIVATE_BLOB_LEN {
            return Err("私钥长度无效".to_string());
        }
        let magic = u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]);
        let cb_key = u32::from_le_bytes([blob[4], blob[5], blob[6], blob[7]]);
        if magic != BCRYPT_ECDSA_PRIVATE_P256_MAGIC || cb_key as usize != KEY_LEN {
            return Err("私钥格式无效".to_string());
        }
        Ok(())
    }

    pub fn public_blob_from_private_hex(private_hex: &str) -> Result<Vec<u8>, String> {
        let blob = hex::decode(private_hex).map_err(|_| "私钥不是有效十六进制".to_string())?;
        validate_private_blob(&blob)?;
        let mut public = Vec::with_capacity(PUBLIC_BLOB_LEN);
        public.extend_from_slice(&BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
        public.extend_from_slice(&(KEY_LEN as u32).to_le_bytes());
        public.extend_from_slice(&blob[BLOB_HEADER..BLOB_HEADER + KEY_LEN * 2]);
        Ok(public)
    }

    pub fn sign_hex(private_hex: &str, message: &[u8]) -> Result<String, String> {
        let blob = hex::decode(private_hex).map_err(|_| "私钥不是有效十六进制".to_string())?;
        validate_private_blob(&blob)?;
        let alg = open_alg()?;
        let result = (|| -> Result<String, String> {
            let key = import_private(alg, &blob)?;
            let digest: [u8; 32] = Sha256::digest(message).into();
            let mut sig = [0u8; SIG_LEN];
            let mut written = 0u32;
            let status = unsafe {
                BCryptSignHash(
                    key,
                    std::ptr::null(),
                    digest.as_ptr(),
                    digest.len() as u32,
                    sig.as_mut_ptr(),
                    sig.len() as u32,
                    &mut written,
                    0,
                )
            };
            destroy_key(key);
            ok(status)?;
            if written as usize != SIG_LEN {
                return Err("签名长度异常".to_string());
            }
            Ok(hex::encode(sig))
        })();
        close_alg(alg);
        result
    }

    pub fn verify_hex(public_hex: &str, message: &[u8], signature_hex: &str) -> bool {
        let public = match hex::decode(public_hex) {
            Ok(blob) => blob,
            Err(_) => return false,
        };
        let signature = match hex::decode(signature_hex) {
            Ok(sig) => sig,
            Err(_) => return false,
        };
        if public.len() != PUBLIC_BLOB_LEN || signature.len() != SIG_LEN {
            return false;
        }
        let magic = u32::from_le_bytes([public[0], public[1], public[2], public[3]]);
        let cb_key = u32::from_le_bytes([public[4], public[5], public[6], public[7]]);
        if magic != BCRYPT_ECDSA_PUBLIC_P256_MAGIC || cb_key as usize != KEY_LEN {
            return false;
        }
        let Ok(alg) = open_alg() else {
            return false;
        };
        let result = (|| -> Result<bool, String> {
            let key = import_public(alg, &public)?;
            let digest: [u8; 32] = Sha256::digest(message).into();
            let status = unsafe {
                BCryptVerifySignature(
                    key,
                    std::ptr::null(),
                    digest.as_ptr(),
                    digest.len() as u32,
                    signature.as_ptr(),
                    signature.len() as u32,
                    0,
                )
            };
            destroy_key(key);
            Ok(status >= 0)
        })();
        close_alg(alg);
        result.unwrap_or(false)
    }

    fn destroy_secret(secret: BCRYPT_SECRET_HANDLE) {
        if !secret.is_null() {
            unsafe { BCryptDestroySecret(secret) };
        }
    }

    fn ecdh_private_blob_from_ecdsa_private_hex(private_hex: &str) -> Result<Vec<u8>, String> {
        let blob = hex::decode(private_hex).map_err(|_| "私钥不是有效十六进制".to_string())?;
        if blob.len() != PRIVATE_BLOB_LEN {
            return Err("私钥长度无效".to_string());
        }
        let cb_key = u32::from_le_bytes([blob[4], blob[5], blob[6], blob[7]]);
        if cb_key as usize != KEY_LEN {
            return Err("私钥格式无效".to_string());
        }
        let mut out = Vec::with_capacity(PRIVATE_BLOB_LEN);
        out.extend_from_slice(&BCRYPT_ECDH_PRIVATE_P256_MAGIC.to_le_bytes());
        out.extend_from_slice(&blob[4..]);
        Ok(out)
    }

    /// 从 ECDSA P-256 私钥导出等价的 ECDH P-256 私钥 blob（仅 magic 不同）。
    pub fn ecdh_private_from_ecdsa_private_hex(private_hex: &str) -> Result<String, String> {
        ecdh_private_blob_from_ecdsa_private_hex(private_hex).map(hex::encode)
    }

    /// 从 ECDSA P-256 公钥 blob 派生对应的 ECDH P-256 公钥 blob（X/Y 不变，只换 magic）。
    pub fn ecdh_public_from_ecdsa_public_hex(public_hex: &str) -> Result<Vec<u8>, String> {
        let blob = hex::decode(public_hex).map_err(|_| "公钥不是有效十六进制".to_string())?;
        if blob.len() != PUBLIC_BLOB_LEN {
            return Err("公钥长度无效".to_string());
        }
        let magic = u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]);
        let cb_key = u32::from_le_bytes([blob[4], blob[5], blob[6], blob[7]]);
        if magic != BCRYPT_ECDSA_PUBLIC_P256_MAGIC || cb_key as usize != KEY_LEN {
            return Err("公钥格式无效".to_string());
        }
        let mut out = Vec::with_capacity(PUBLIC_BLOB_LEN);
        out.extend_from_slice(&BCRYPT_ECDH_PUBLIC_P256_MAGIC.to_le_bytes());
        out.extend_from_slice(&blob[4..]);
        Ok(out)
    }

    /// 生成一次性 ECDH P-256 密钥对，用于配对请求的临时密钥协商。
    pub fn generate_ephemeral_ecdh() -> Result<(String, String), String> {
        let alg = open_alg_with(BCRYPT_ECDH_P256_ALGORITHM)?;
        let result = (|| -> Result<(String, String), String> {
            let mut key: BCRYPT_KEY_HANDLE = std::ptr::null_mut();
            ok(unsafe { BCryptGenerateKeyPair(alg, &mut key, 256, 0) })?;
            ok(unsafe { BCryptFinalizeKeyPair(key, 0) })?;
            let mut priv_blob = vec![0u8; PRIVATE_BLOB_LEN];
            let mut pub_blob = vec![0u8; PUBLIC_BLOB_LEN];
            let mut written = 0u32;
            let status = unsafe {
                BCryptExportKey(
                    key,
                    std::ptr::null_mut(),
                    BCRYPT_ECCPRIVATE_BLOB,
                    priv_blob.as_mut_ptr(),
                    priv_blob.len() as u32,
                    &mut written,
                    0,
                )
            };
            if let Err(err) = ok(status) {
                destroy_key(key);
                return Err(err);
            }
            if written as usize != PRIVATE_BLOB_LEN {
                destroy_key(key);
                return Err("导出临时私钥长度异常".to_string());
            }
            let status = unsafe {
                BCryptExportKey(
                    key,
                    std::ptr::null_mut(),
                    BCRYPT_ECCPUBLIC_BLOB,
                    pub_blob.as_mut_ptr(),
                    pub_blob.len() as u32,
                    &mut written,
                    0,
                )
            };
            destroy_key(key);
            ok(status)?;
            if written as usize != PUBLIC_BLOB_LEN {
                return Err("导出临时公钥长度异常".to_string());
            }
            Ok((hex::encode(priv_blob), hex::encode(pub_blob)))
        })();
        close_alg(alg);
        result
    }

    /// ECDH 协商：己方 ECDH 私钥 hex + 对方 ECDH 公钥 hex → 32 字节原始共享密钥。
    /// 上层再用 HKDF-SHA256 派生 AEAD 密钥，配对码绝不以明文出现在网络中。
    pub fn ecdh_raw_secret(private_hex: &str, peer_public_hex: &str) -> Result<[u8; 32], String> {
        let priv_blob = ecdh_private_blob_from_ecdsa_private_hex(private_hex)?;
        let pub_blob = hex::decode(peer_public_hex).map_err(|_| "对方公钥不是有效十六进制".to_string())?;
        if pub_blob.len() != PUBLIC_BLOB_LEN {
            return Err("对方公钥长度无效".to_string());
        }
        let magic = u32::from_le_bytes([pub_blob[0], pub_blob[1], pub_blob[2], pub_blob[3]]);
        let cb_key = u32::from_le_bytes([pub_blob[4], pub_blob[5], pub_blob[6], pub_blob[7]]);
        if magic != BCRYPT_ECDH_PUBLIC_P256_MAGIC || cb_key as usize != KEY_LEN {
            return Err("对方公钥格式无效".to_string());
        }
        let alg = open_alg_with(BCRYPT_ECDH_P256_ALGORITHM)?;
        let result = (|| -> Result<[u8; 32], String> {
            let priv_key = import_private(alg, &priv_blob)?;
            let pub_key = import_public(alg, &pub_blob)?;
            let mut secret: BCRYPT_SECRET_HANDLE = std::ptr::null_mut();
            let status = unsafe {
                BCryptSecretAgreement(priv_key, pub_key, &mut secret, 0)
            };
            destroy_key(priv_key);
            destroy_key(pub_key);
            ok(status)?;
            let mut out = [0u8; 32];
            let mut written = 0u32;
            let status = unsafe {
                BCryptDeriveKey(
                    secret,
                    BCRYPT_KDF_RAW_SECRET,
                    std::ptr::null(),
                    out.as_mut_ptr(),
                    out.len() as u32,
                    &mut written,
                    0,
                )
            };
            destroy_secret(secret);
            ok(status)?;
            if written as usize != out.len() {
                return Err("协商出的共享密钥长度异常".to_string());
            }
            Ok(out)
        })();
        close_alg(alg);
        result
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn generate_private_hex() -> Result<String, String> {
        Err("设备身份密钥仅支持 Windows CNG".to_string())
    }
    pub fn public_blob_from_private_hex(_private_hex: &str) -> Result<Vec<u8>, String> {
        Err("设备身份密钥仅支持 Windows CNG".to_string())
    }
    pub fn sign_hex(_private_hex: &str, _message: &[u8]) -> Result<String, String> {
        Err("设备身份密钥仅支持 Windows CNG".to_string())
    }
    pub fn verify_hex(_public_hex: &str, _message: &[u8], _signature_hex: &str) -> bool {
        false
    }
    pub fn ecdh_public_from_ecdsa_public_hex(_public_hex: &str) -> Result<Vec<u8>, String> {
        Err("设备身份密钥仅支持 Windows CNG".to_string())
    }
    pub fn ecdh_private_from_ecdsa_private_hex(_private_hex: &str) -> Result<String, String> {
        Err("设备身份密钥仅支持 Windows CNG".to_string())
    }
    pub fn generate_ephemeral_ecdh() -> Result<(String, String), String> {
        Err("设备身份密钥仅支持 Windows CNG".to_string())
    }
    pub fn ecdh_raw_secret(_private_hex: &str, _peer_public_hex: &str) -> Result<[u8; 32], String> {
        Err("设备身份密钥仅支持 Windows CNG".to_string())
    }
}

pub use imp::{
    ecdh_private_from_ecdsa_private_hex, ecdh_public_from_ecdsa_public_hex, ecdh_raw_secret,
    generate_ephemeral_ecdh, generate_private_hex, public_blob_from_private_hex, sign_hex,
    verify_hex,
};

pub fn public_hex_from_private(private_hex: &str) -> Result<String, String> {
    public_blob_from_private_hex(private_hex).map(hex::encode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cng_sign_and_verify_roundtrip() {
        let private = generate_private_hex().expect("生成设备私钥");
        let public = public_hex_from_private(&private).expect("导出公钥");
        assert_eq!(private.len(), 208, "私钥 blob 应为 104 字节");
        assert_eq!(public.len(), 144, "公钥 blob 应为 72 字节");
        let msg = b"lansync-transcript-test";
        let sig = sign_hex(&private, msg).expect("签名");
        assert!(verify_hex(&public, msg, &sig), "正确签名应通过校验");
        assert!(!verify_hex(&public, b"tampered-message", &sig), "篡改消息必须失败");
        let other_private = generate_private_hex().unwrap();
        let other_public = public_hex_from_private(&other_private).unwrap();
        assert!(!verify_hex(&other_public, msg, &sig), "换公钥必须失败");
        assert!(!verify_hex(&public, msg, "00"), "畸形签名必须失败");
        assert!(!verify_hex("zz", msg, &sig), "畸形公钥必须失败");
    }

    #[cfg(windows)]
    #[test]
    fn ecdh_static_and_ephemeral_agree() {
        let b_priv = generate_private_hex().expect("生成 B 私钥");
        let b_ecdsa_pub = public_hex_from_private(&b_priv).expect("导出 B 公钥");
        let b_ecdh_pub = ecdh_public_from_ecdsa_public_hex(&b_ecdsa_pub).expect("转换 ECDH 公钥");
        let (a_ephem_priv, a_ephem_pub) = generate_ephemeral_ecdh().expect("生成临时 ECDH 密钥");
        let a_secret = ecdh_raw_secret(&a_ephem_priv, &hex::encode(&b_ecdh_pub)).expect("A 侧协商");
        let b_secret = ecdh_raw_secret(&b_priv, &a_ephem_pub).expect("B 侧协商");
        assert_eq!(a_secret, b_secret, "两端 ECDH 必须得到同一个共享密钥");
        assert!(ecdh_raw_secret(&b_priv, "zz").is_err(), "畸形公钥应拒绝");
    }
}

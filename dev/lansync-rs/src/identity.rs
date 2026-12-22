//! 设备身份与共享标识的生成规则。
//!
//! 身份必须重启后保持稳定：device_id 持久化在 config.json，不依赖网卡 MAC。

use std::path::Path;

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    if getrandom::getrandom(&mut buf).is_ok() {
        return buf;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        };
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                buf.len().min(u32::MAX as usize) as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status == 0 {
            return buf;
        }
    }
    // 随机数用于配对码、界面令牌、nonce 与会话密钥；系统 CSPRNG 失败时
    // 绝不能退回时间/地址混合的可预测序列，直接终止并留下日志。
    eprintln!("LanSync: 系统安全随机数不可用，已终止运行以保护密钥安全");
    std::process::abort();
}

/// 读取 Windows 安装的 MachineGuid：普通用户只读，重装 LanSync 不会变。
#[cfg(windows)]
fn machine_guid() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ,
    };
    let sub: Vec<u16> = r"SOFTWARE\Microsoft\Cryptography"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc != 0 {
        return None;
    }
    let name: Vec<u16> = "MachineGuid"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut ty: u32 = 0;
    let mut size: u32 = 0;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            name.as_ptr(),
            std::ptr::null(),
            &mut ty,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if rc != 0 || ty != REG_SZ || size == 0 || size > 1024 {
        unsafe { RegCloseKey(hkey) };
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            name.as_ptr(),
            std::ptr::null(),
            &mut ty,
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if rc != 0 {
        return None;
    }
    let words: Vec<u16> = buf
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|&c| c != 0)
        .collect();
    let guid = String::from_utf16_lossy(&words);
    if guid.trim().is_empty() {
        None
    } else {
        Some(guid.trim().to_string())
    }
}

/// 设备 ID：同一台电脑重装软件也保持不变，方便管理、配对与列表识别。
/// 由 Windows MachineGuid 经固定域名的 BLAKE2b 派生，不把 MachineGuid 原文写入配置。
/// 读不到机器标识（非 Windows / 权限受限）时回退到随机数。
pub fn new_device_id() -> String {
    #[cfg(windows)]
    {
        if let Some(guid) = machine_guid() {
            let full = crate::hashing::hash_bytes(format!("lansync-device-id-v1|{guid}").as_bytes());
            return full[..32].to_string();
        }
    }
    hex::encode(random_bytes(16))
}

/// URL-safe Base64（无填充）。
pub fn base64_urlsafe(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((data.len() * 4 + 2) / 3);
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | data[i + 2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        out.push(ALPHABET[n as usize & 63] as char);
        i += 3;
    }
    match data.len() - i {
        1 => {
            let n = (data[i] as u32) << 16;
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        }
        2 => {
            let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8);
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        _ => {}
    }
    out
}

/// 12 个字符足够手抄输入；HMAC-SHA256 的强度由密钥熵决定。
pub fn new_cluster_secret() -> String {
    base64_urlsafe(&random_bytes(9))
}

pub fn new_ui_token() -> String {
    base64_urlsafe(&random_bytes(18))
}

pub fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "device".to_string())
}

/// 设备名会进入冲突文件名，必须剔除路径分隔符与控制字符。
pub fn sanitize_device_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.trim().chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || (ch as u32) < 0x20
        {
            out.push('-');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(|c| c == ' ' || c == '.' || c == '-');
    let result: String = trimmed.chars().take(40).collect();
    if result.is_empty() {
        "device".to_string()
    } else {
        result
    }
}

fn slugify(text: &str, limit: usize) -> String {
    let lowered = text.to_lowercase();
    let mut out = String::new();
    let mut last_dash = false;
    for ch in lowered.chars() {
        let keep = ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-');
        if keep {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.' || c == '_');
    trimmed.chars().take(limit).collect()
}

/// 由目录名推导同步标识；两台机器对同名目录会得到同一个标识。
pub fn default_folder_id(path: &str) -> String {
    let base = Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "folder".to_string());
    let slug = slugify(&base, 48);
    if slug.is_empty() || !base.is_ascii() {
        // slugify 只保留 ASCII，含中文/emoji 的目录名会丢信息（「项目 A」和
        // 「方案 A」都坍缩成 "a"）。改用完整名称（小写）的短哈希：同名目录
        // 跨设备仍得到同一标识，不同名目录不再撞车；纯 ASCII 目录保持旧 slug。
        let digest = crate::hashing::hash_bytes(base.to_lowercase().as_bytes());
        format!("folder-{}", digest.chars().take(10).collect::<String>())
    } else {
        slug
    }
}

pub fn normalize_folder_id(raw: &str) -> String {
    slugify(raw.trim(), 64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn device_id_is_stable_across_reinstall() {
        // 读不到 MachineGuid 的环境（例如精简系统）跳过稳定断言，只校验格式。
        if machine_guid().is_none() {
            let id = new_device_id();
            assert_eq!(id.len(), 32);
            return;
        }
        // 模拟重装软件：新的 Config 会重新生成 device_id，仍应与原来一致。
        let dir = crate::testutil::test_dir("device-id-stable");
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut cfg = crate::config::Config::new(data.clone());
        cfg.ensure_identity();
        let first = cfg.device_id.clone();
        let mut fresh = crate::config::Config::new(data.clone());
        fresh.ensure_identity();
        assert_eq!(fresh.device_id, first);
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_lengths_match_python() {
        // token_urlsafe(9) -> 12 chars, token_urlsafe(18) -> 24 chars
        assert_eq!(new_cluster_secret().len(), 12);
        assert_eq!(new_ui_token().len(), 24);
    }

    #[test]
    fn folder_id_slugging() {
        let mixed_a = default_folder_id(r"C:\Work\项目 A");
        let mixed_b = default_folder_id(r"C:\Work\方案 A");
        assert_ne!(mixed_a, "a");
        assert_ne!(mixed_a, mixed_b, "含中文的目录名不能塌缩成同一个 ASCII slug");
        assert!(mixed_a.starts_with("folder-"), "{mixed_a}");
        assert_eq!(mixed_a, default_folder_id(r"D:\Elsewhere\项目 A"));
        assert_eq!(default_folder_id(r"C:\Work\My Folder"), "my-folder");
        assert_eq!(normalize_folder_id("  ../Weird  Name! "), "weird-name");
        // 不同盘/不同路径的同名目录得到同一个标识（跨设备自动配对）。
        assert_eq!(
            default_folder_id(r"C:\one\project"),
            default_folder_id(r"D:\two\project")
        );
    }

    #[test]
    fn cjk_only_folder_names_stay_distinct() {
        // 纯中文目录名不再退化成同一个 "folder"，也不再与英文目录撞车。
        let a = default_folder_id(r"C:\工作\项目");
        let b = default_folder_id(r"C:\工作\文档");
        assert_ne!(a, b);
        assert!(a.starts_with("folder-"), "{a}");
        assert_eq!(a.len(), "folder-".len() + 10);
        // 跨设备同名目录必须仍然自动配对。
        assert_eq!(default_folder_id(r"C:\工作\项目"), default_folder_id(r"E:\别的\项目"));
        // 大小写不敏感，和 slug 分支的口径一致。
        assert_eq!(default_folder_id(r"C:\x\Project"), default_folder_id(r"D:\y\project"));
    }

    #[test]
    fn device_name_is_sanitized() {
        assert_eq!(sanitize_device_name("PC<1>"), "PC-1");
        assert_eq!(sanitize_device_name("  ...  "), "device");
    }
}
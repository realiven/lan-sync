//! 自动更新：检查 GitHub Release、选择资产、下载并校验。
//!
//! 只做「检查 + 下载 + 校验」；替换与重启由 `appupdate` 生成的 PowerShell
//! 脚本在独立进程里完成，避免运行中的 exe 自替换。

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const CANONICAL_EXE: &str = "lan-sync.exe";
pub const LEGACY_EXE: &str = "LanSync.exe";
pub const LOADER_DLL: &str = "WebView2Loader.dll";

const CACHE_TTL: f64 = 120.0;
const LOCAL_PROXY_PORTS: &[u16] = &[7877, 7890, 7891, 1080, 10808, 2080];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub available: bool,
    pub url: String,
    pub notes: String,
    pub published_at: String,
    pub asset_url: String,
    pub asset_name: String,
    pub checked_at: f64,
    pub error: String,
    pub reachable: bool,
    pub configured: bool,
    pub channel: String,
}

struct CacheEntry {
    at: f64,
    info: UpdateInfo,
}

static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn repo_is_valid(repo: &str) -> bool {
    Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
        .map(|re| re.is_match(repo))
        .unwrap_or(false)
}

pub fn parse_version(text: &str) -> Vec<u64> {
    let raw = text.trim().trim_start_matches(['v', 'V']);
    let head: String = raw
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let mut parts: Vec<u64> = head
        .split('.')
        .filter_map(|part| part.parse::<u64>().ok())
        .collect();
    if parts.is_empty() {
        parts.push(0);
    }
    parts
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    let mut a = parse_version(latest);
    let mut b = parse_version(current);
    let width = a.len().max(b.len());
    a.resize(width, 0);
    b.resize(width, 0);
    a > b
}

pub fn current_exe_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| CANONICAL_EXE.to_string())
}

fn exe_name_candidates(preferred: &str) -> Vec<String> {
    let mut names = Vec::new();
    let known = [
        CANONICAL_EXE.to_ascii_lowercase(),
        LEGACY_EXE.to_ascii_lowercase(),
    ];
    if known.contains(&preferred.to_ascii_lowercase()) {
        names.push(preferred.to_string());
    }
    for name in [CANONICAL_EXE, LEGACY_EXE] {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            names.push(name.to_string());
        }
    }
    names
}

fn proxy_candidates() -> Vec<Option<String>> {
    let mut out = vec![None];
    for port in LOCAL_PROXY_PORTS {
        out.push(Some(format!("http://127.0.0.1:{port}")));
    }
    out
}

fn agent(proxy: Option<&str>, timeout: Duration) -> Result<ureq::Agent> {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(6))
        .timeout(timeout)
        .user_agent("LanSync");
    // ureq 的 native-tls 只是适配器，必须显式注入连接器，否则 HTTPS 会报
    // “no TLS backend is configured”。
    let connector = ureq::native_tls::TlsConnector::new()?;
    builder = builder.tls_connector(std::sync::Arc::new(connector));
    if let Some(proxy) = proxy {
        let proxy = ureq::Proxy::new(proxy)?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build())
}

fn http_text(url: &str, timeout: Duration) -> Result<(String, String)> {
    let mut last = String::new();
    for proxy in proxy_candidates() {
        let result = (|| -> Result<(String, String)> {
            let agent = agent(proxy.as_deref(), timeout)?;
            let response = agent
                .get(url)
                .set("Accept", "application/vnd.github+json")
                .call()
                .map_err(|err| anyhow!(err.to_string()))?;
            let final_url = response.get_url().to_string();
            let text = response
                .into_string()
                .map_err(|err| anyhow!(err.to_string()))?;
            Ok((text, final_url))
        })();
        match result {
            Ok(value) => return Ok(value),
            Err(err) => {
                eprintln!("[updater] {url} via {:?} failed: {err}", proxy);
                last = err.to_string();
            }
        }
    }
    Err(anyhow!(last))
}

fn fetch_release(repo: &str, timeout: Duration) -> Result<(serde_json::Value, String)> {
    let api = format!("https://api.github.com/repos/{repo}/releases/latest");
    if let Ok((text, _)) = http_text(&api, timeout) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if value.get("tag_name").and_then(|v| v.as_str()).is_some() {
                return Ok((value, "api".to_string()));
            }
        }
    }
    // 跟随 /releases/latest 重定向，从最终 URL 提取 tag（不受 API 限流）。
    let latest = format!("https://github.com/{repo}/releases/latest");
    let (_, final_url) = http_text(&latest, timeout)?;
    let tag = final_url
        .split("/releases/tag/")
        .nth(1)
        .map(|tail| tail.split(['?', '#', '/']).next().unwrap_or("").to_string())
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| anyhow!("无法解析最新版本号"))?;
    Ok((
        serde_json::json!({
            "tag_name": tag,
            "html_url": final_url,
            "body": "",
            "assets": [],
        }),
        "redirect".to_string(),
    ))
}

pub fn check_for_update(repo: &str, current: &str, fresh: bool) -> UpdateInfo {
    let mut info = UpdateInfo {
        current: current.to_string(),
        checked_at: crate::util::now_secs(),
        configured: true,
        ..Default::default()
    };
    if !repo_is_valid(repo) {
        info.configured = false;
        info.error = "尚未配置更新仓库（请在设置中填写 owner/repo）".to_string();
        return info;
    }
    if !fresh {
        if let Some(entry) = cache().lock().unwrap().get(repo) {
            if crate::util::now_secs() - entry.at < CACHE_TTL {
                return entry.info.clone();
            }
        }
    }
    match fetch_release(repo, Duration::from_secs(10)) {
        Ok((data, channel)) => {
            let tag = data
                .get("tag_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            info.latest = tag.trim_start_matches(['v', 'V']).to_string();
            info.available = is_newer(&tag, current);
            info.url = safe_url(data.get("html_url").and_then(|v| v.as_str()).unwrap_or(""));
            info.notes = data
                .get("body")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .take(8000)
                .collect();
            info.published_at = data
                .get("published_at")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            info.channel = channel;
            info.reachable = true;
            if let Some(assets) = data.get("assets").and_then(|v| v.as_array()) {
                let preferred = exe_name_candidates(&current_exe_name());
                for want in &preferred {
                    if let Some(asset) = assets.iter().find(|asset| {
                        asset
                            .get("name")
                            .and_then(|v| v.as_str())
                            .is_some_and(|name| name.eq_ignore_ascii_case(want))
                    }) {
                        info.asset_name = asset
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        info.asset_url = safe_url(
                            asset
                                .get("browser_download_url")
                                .and_then(|v| v.as_str())
                                .unwrap_or(""),
                        );
                        break;
                    }
                }
            }
        }
        Err(err) => {
            info.error = friendly_error(&err.to_string());
        }
    }
    cache().lock().unwrap().insert(
        repo.to_string(),
        CacheEntry {
            at: crate::util::now_secs(),
            info: info.clone(),
        },
    );
    info
}

pub fn clear_cache() {
    cache().lock().unwrap().clear();
}

fn friendly_error(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("404") || lower.contains("not found") {
        "检查更新失败：没有找到该仓库的 Release".to_string()
    } else if lower.contains("403") || lower.contains("rate limit") {
        "检查更新失败：GitHub 访问受限（稍后重试）".to_string()
    } else if lower.contains("timeout") || lower.contains("timed out") {
        "检查更新失败：网络超时".to_string()
    } else {
        "检查更新失败：网络不可用或代理未开启".to_string()
    }
}

fn safe_url(url: &str) -> String {
    if url.starts_with("https://github.com/")
        || url.starts_with("https://api.github.com/")
        || url.starts_with("https://objects.githubusercontent.com/")
        || url.starts_with("https://github-releases.githubusercontent.com/")
        || url.starts_with("https://release-assets.githubusercontent.com/")
    {
        url.to_string()
    } else {
        String::new()
    }
}

pub fn is_download_host(url: &str) -> bool {
    if !url.starts_with("https://") {
        return false;
    }
    let host = url
        .trim_start_matches("https://")
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        host.as_str(),
        "github.com"
            | "objects.githubusercontent.com"
            | "github-releases.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    )
}

pub fn parse_checksums(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let digest = parts[0].trim().to_ascii_lowercase();
        if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let name = parts[parts.len() - 1]
            .trim()
            .trim_start_matches('*')
            .to_string();
        out.insert(name.to_ascii_lowercase(), digest);
    }
    out
}

pub fn fetch_checksums(repo: &str, version: &str) -> HashMap<String, String> {
    let url = format!("https://github.com/{repo}/releases/download/v{version}/SHA256SUMS.txt");
    if !is_download_host(&url) {
        return HashMap::new();
    }
    match http_text(&url, Duration::from_secs(8)) {
        Ok((text, _)) => parse_checksums(&text),
        Err(_) => HashMap::new(),
    }
}

#[derive(Clone, Debug)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub digest: String,
}

#[derive(Clone, Debug)]
pub struct ResolvedAssets {
    pub version: String,
    pub exe: Asset,
    pub loader: Option<Asset>,
}

pub fn resolve_assets(repo: &str, version: &str, exe_name: &str) -> Result<ResolvedAssets> {
    let preferred = exe_name_candidates(exe_name);
    let checksums = fetch_checksums(repo, version);
    if let Ok((data, _)) = fetch_release(repo, Duration::from_secs(10)) {
        let tag = data
            .get("tag_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim_start_matches(['v', 'V'])
            .to_string();
        if tag.eq_ignore_ascii_case(version.trim_start_matches(['v', 'V'])) {
            let assets = data
                .get("assets")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let find = |wanted: &str| -> Option<Asset> {
                assets.iter().find_map(|asset| {
                    let name = asset.get("name").and_then(|v| v.as_str())?;
                    if !name.eq_ignore_ascii_case(wanted) {
                        return None;
                    }
                    let url = safe_url(
                        asset
                            .get("browser_download_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or(""),
                    );
                    if url.is_empty() {
                        return None;
                    }
                    let mut digest = asset
                        .get("digest")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if let Some(rest) = digest.strip_prefix("sha256:") {
                        digest = rest.to_string();
                    }
                    if digest.len() != 64 {
                        digest = checksums
                            .get(&name.to_ascii_lowercase())
                            .cloned()
                            .unwrap_or_default();
                    }
                    Some(Asset {
                        name: name.to_string(),
                        url,
                        digest,
                    })
                })
            };
            let exe = preferred
                .iter()
                .find_map(|name| find(name))
                .or_else(|| {
                    assets.iter().find_map(|asset| {
                        let name = asset.get("name").and_then(|v| v.as_str())?;
                        if !name.to_ascii_lowercase().ends_with(".exe") {
                            return None;
                        }
                        let url = safe_url(
                            asset
                                .get("browser_download_url")
                                .and_then(|v| v.as_str())
                                .unwrap_or(""),
                        );
                        if url.is_empty() {
                            return None;
                        }
                        Some(Asset {
                            name: name.to_string(),
                            url,
                            digest: checksums
                                .get(&name.to_ascii_lowercase())
                                .cloned()
                                .unwrap_or_default(),
                        })
                    })
                });
            if let Some(exe) = exe {
                return Ok(ResolvedAssets {
                    version: version.to_string(),
                    exe,
                    loader: find(LOADER_DLL),
                });
            }
        }
    }
    // 约定地址兜底。
    for name in preferred {
        let url = format!("https://github.com/{repo}/releases/download/v{version}/{name}");
        if is_download_host(&url) {
            return Ok(ResolvedAssets {
                version: version.to_string(),
                exe: Asset {
                    name: name.clone(),
                    url,
                    digest: checksums
                        .get(&name.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or_default(),
                },
                loader: Some(Asset {
                    name: LOADER_DLL.to_string(),
                    url: format!(
                        "https://github.com/{repo}/releases/download/v{version}/{LOADER_DLL}"
                    ),
                    digest: checksums
                        .get(&LOADER_DLL.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or_default(),
                }),
            });
        }
    }
    Err(anyhow!("找不到对应版本的安装包"))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn download(
    url: &str,
    dest: &Path,
    expected_sha256: &str,
    min_size: u64,
    require_mz: bool,
    mut progress: Option<&mut dyn FnMut(u64, u64)>,
) -> Result<String> {
    if !is_download_host(url) {
        return Err(anyhow!("下载地址不是受信任的 GitHub 域名"));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let part = dest.with_extension("part");
    let _ = fs::remove_file(&part);
    let mut last = String::new();
    for proxy in proxy_candidates() {
        let result = (|| -> Result<String> {
            let agent = agent(proxy.as_deref(), Duration::from_secs(180))?;
            let response = agent
                .get(url)
                .call()
                .map_err(|err| anyhow!(err.to_string()))?;
            let total = response
                .header("Content-Length")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let mut reader = response.into_reader();
            let mut file = fs::File::create(&part)?;
            let mut hasher = Sha256::new();
            let mut done = 0u64;
            let mut buffer = vec![0u8; 256 * 1024];
            let mut last_report = Instant::now();
            loop {
                let n = reader.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                file.write_all(&buffer[..n])?;
                hasher.update(&buffer[..n]);
                done += n as u64;
                if let Some(callback) = progress.as_mut() {
                    if last_report.elapsed() > Duration::from_millis(150) {
                        callback(done, total);
                        last_report = Instant::now();
                    }
                }
            }
            file.sync_all()?;
            drop(file);
            if done < min_size {
                return Err(anyhow!("下载体积异常，可能拿到了错误页"));
            }
            if require_mz {
                let head = fs::read(&part)?;
                if head.len() < 2 || &head[..2] != b"MZ" {
                    return Err(anyhow!("下载内容不是有效的 Windows 程序"));
                }
            }
            let actual = hex::encode(hasher.finalize());
            if !expected_sha256.is_empty() && actual != expected_sha256.to_ascii_lowercase() {
                return Err(anyhow!("SHA256 校验失败，更新包可能被篡改或损坏"));
            }
            fs::rename(&part, dest)?;
            Ok(actual)
        })();
        match result {
            Ok(digest) => return Ok(digest),
            Err(err) => {
                last = err.to_string();
                let _ = fs::remove_file(&part);
            }
        }
    }
    Err(anyhow!("{last}"))
}

pub fn can_self_update() -> bool {
    #[cfg(debug_assertions)]
    {
        return false;
    }
    #[cfg(not(debug_assertions))]
    {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let name = exe
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if name != CANONICAL_EXE.to_ascii_lowercase()
            && name != LEGACY_EXE.to_ascii_lowercase()
        {
            return false;
        }
        let text = exe.to_string_lossy().to_ascii_lowercase();
        !(text.contains(".runtime") || name.contains("test") || name.contains("-dev"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("v1.6.3", "1.6.2"));
        assert!(is_newer("2.0.0", "1.99.99"));
        assert!(!is_newer("1.6.2", "1.6.2"));
        assert!(!is_newer("v1.6.1", "1.6.2"));
        assert!(is_newer("1.6.10", "1.6.9"));
    }

    #[test]
    fn checksums_parse() {
        let text = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  lan-sync.exe\n\
                    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *LanSync.exe\n\
                    bad  x.exe\n";
        let map = parse_checksums(text);
        assert!(map.contains_key("lan-sync.exe"));
        assert!(map.contains_key("lansync.exe"));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn download_hosts() {
        assert!(is_download_host(
            "https://github.com/realiven/lan-sync/releases/download/v2.0.0/lan-sync.exe"
        ));
        assert!(!is_download_host("https://evil.example.com/x.exe"));
        assert!(!is_download_host("http://github.com/x"));
    }

    #[test]
    fn debug_build_cannot_self_update() {
        assert!(!can_self_update());
    }
}
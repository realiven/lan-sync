//! 自动更新：检查 GitHub Release、选择资产、下载并校验。
//!
//! 只做「检查 + 下载 + 校验」；替换与重启由 `appupdate` 生成的 PowerShell
//! 脚本在独立进程里完成，避免运行中的 exe 自替换。

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

use anyhow::{anyhow, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const CANONICAL_EXE: &str = "lan-sync.exe";
pub const LEGACY_EXE: &str = "LanSync.exe";

/// 检查更新过程的状态通知：后台检查线程写，设置面板定时读取并显示。
pub type CheckNotifier = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

const CACHE_TTL: f64 = 120.0;
/// 只探测本机常见 **HTTP/混合** 代理端口。SOCKS 专用端口（1080/10808/7891 等）
/// 不是 HTTP 代理，TCP 能连上不代表能当 HTTP 代理用，放进来会被 curl 误用而失败。
/// 这只是常见端口候选清单，且必须 TCP 探测真的连上才会使用，不绑定任何特定电脑。
const LOCAL_PROXY_PORTS: &[u16] = &[7877, 7890, 10809, 8080, 8888];

/// 公共 GitHub 加速镜像。镜像可能被第三方投毒，因此只有拿到官方 SHA256
/// 时才启用，并且下载完成后必须校验一致。
const MIRRORS: [(&str, &str); 3] = [
    ("ghfast", "https://ghfast.top/"),
    ("gh-proxy", "https://gh-proxy.com/"),
    ("ghproxy.net", "https://ghproxy.net/"),
];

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

/// 版本号/标签是否可安全用于文件名与 URL 路径（禁止反斜杠、斜杠、冒号、`..`、空格等）。
pub fn valid_version_label(version: &str) -> bool {
    let text = version.trim().trim_start_matches(['v', 'V']);
    !text.is_empty()
        && text.len() <= 64
        && !text.contains("..")
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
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

/// 规范化代理地址：`127.0.0.1:7890`、`http=...;https=...`（Windows 系统代理
/// 常见写法）都转成 `http://host:port`；只有 `socks=` 条目时转成 curl 认识的
/// `socks5h://host:port`。拿不到可用代理时返回 None。
fn normalize_proxy_server(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let mut chosen: Option<&str> = None;
    let mut socks: Option<&str> = None;
    if raw.contains('=') {
        for part in raw.split([';', ' ']) {
            let part = part.trim();
            let Some((scheme, value)) = part.split_once('=') else {
                continue;
            };
            if scheme.eq_ignore_ascii_case("https") {
                chosen = Some(value.trim());
                break;
            }
            if scheme.eq_ignore_ascii_case("http") && chosen.is_none() {
                chosen = Some(value.trim());
            }
            if scheme.eq_ignore_ascii_case("socks") && socks.is_none() {
                socks = Some(value.trim());
            }
        }
    } else {
        chosen = Some(raw);
    }
    if let Some(value) = chosen.map(str::trim).filter(|v| !v.is_empty()) {
        if value.contains("://") {
            return Some(value.to_string());
        }
        return Some(format!("http://{value}"));
    }
    // 没有 HTTP/HTTPS 代理条目时才回退到 socks=：交给 curl 的 socks5h
    // （DNS 也走代理解析）。
    let value = socks?.trim();
    if value.is_empty() {
        return None;
    }
    if value.contains("://") {
        Some(value.to_string())
    } else {
        Some(format!("socks5h://{value}"))
    }
}

/// 读取 Windows 系统代理（设置里那个）。程序内 HTTP 客户端不会自动读系统代理：
/// 用户只在系统设置里开了代理时，浏览器能上网、更新却一直超时。
#[cfg(windows)]
fn system_proxy() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_SZ,
    };
    let sub: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc != 0 {
        return None;
    }

    let read_str = |name: &str| -> Option<String> {
        let n: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut ty: u32 = 0;
        let mut size: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                n.as_ptr(),
                std::ptr::null(),
                &mut ty,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc != 0 || ty != REG_SZ || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                n.as_ptr(),
                std::ptr::null(),
                &mut ty,
                buf.as_mut_ptr(),
                &mut size,
            )
        };
        if rc != 0 {
            return None;
        }
        let u16s: Vec<u16> = buf
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|&c| c != 0)
            .collect();
        Some(String::from_utf16_lossy(&u16s))
    };

    let enabled = {
        let n: Vec<u16> = "ProxyEnable".encode_utf16().chain(std::iter::once(0)).collect();
        let mut ty: u32 = 0;
        let mut val: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                n.as_ptr(),
                std::ptr::null(),
                &mut ty,
                &mut val as *mut u32 as *mut u8,
                &mut size,
            )
        };
        rc == 0 && ty == REG_DWORD && val != 0
    };
    let server = read_str("ProxyServer");
    unsafe { RegCloseKey(hkey) };
    if !enabled {
        return None;
    }
    normalize_proxy_server(server.as_deref()?)
}

#[cfg(not(windows))]
fn system_proxy() -> Option<String> {
    None
}

fn env_proxy() -> Option<String> {
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// 探测本机常见代理端口（Clash/V2Ray 等）。有些用户代理软件开着、但没开
/// “系统代理”，程序读不到系统代理，直连又慢，这里直接探测端口兜底。
fn local_proxy_candidates(already: &[String]) -> Vec<String> {
    use std::net::{SocketAddr, TcpStream};
    let mut out = Vec::new();
    for port in LOCAL_PROXY_PORTS {
        let proxy = format!("http://127.0.0.1:{port}");
        if already.iter().any(|p| p.eq_ignore_ascii_case(&proxy)) {
            continue;
        }
        let Ok(addr) = format!("127.0.0.1:{port}").parse::<SocketAddr>() else {
            continue;
        };
        if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
            out.push(proxy);
            if out.len() >= 2 {
                break;
            }
        }
    }
    out
}

/// 候选代理顺序：环境变量 → 系统代理 → 本机探测到的代理端口；None（直连）永远在前。
fn proxy_candidates() -> Vec<Option<String>> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(env) = env_proxy() {
        if let Some(normalized) = normalize_proxy_server(&env) {
            candidates.push(normalized);
        }
    }
    if let Some(sys) = system_proxy() {
        candidates.push(sys);
    }
    for proxy in local_proxy_candidates(&candidates) {
        candidates.push(proxy);
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<Option<String>> = vec![None];
    for proxy in candidates {
        let key = proxy.to_ascii_lowercase();
        if !seen.iter().any(|p| p == &key) {
            seen.push(key);
            out.push(Some(proxy));
        }
    }
    out
}

/// 用系统自带 `curl.exe` 发 HTTP 请求。
///
/// 内置 ureq 在部分 Windows 网络环境（跨境丢包、HTTP/2、系统代理）会
/// 一直超时；同一台机器上的 curl 却能正常下载（ITM 更新器已验证），所以
/// 更新链路统一走 curl：系统证书、系统代理、重定向和 HTTP/2 都由它处理。
fn push_proxy_args(args: &mut Vec<String>, proxy: Option<&str>) {
    if let Some(proxy) = proxy {
        args.push("--proxy".into());
        args.push(proxy.to_string());
    } else {
        args.push("--noproxy".into());
        args.push("*".into());
    }
}

/// 只负责拼 curl 参数，便于纯函数单测「直连不被环境变量代理劫持」。
fn curl_args(url: &str, proxy: Option<&str>, max_secs: u64) -> Vec<String> {
    let mut args: Vec<String> = vec![
        // -f：HTTP 4xx/5xx 必须让 curl 以非零码退出，否则 404 页面会被当成功正文，
        // friendly_error 里的 404/403 分支永远不会命中。
        "-fsSL".into(),
        "--proto".into(),
        "=https".into(),
        "--proto-redir".into(),
        "=https".into(),
        "--max-redirs".into(),
        "5".into(),
        "--connect-timeout".into(),
        "6".into(),
        "--max-time".into(),
        max_secs.max(1).to_string(),
        "-H".into(),
        "Accept: application/vnd.github+json".into(),
        "-H".into(),
        "User-Agent: LanSync-updater".into(),
        // 正文之后追加最终地址，用来解析 /releases/latest 的重定向。
        "-w".into(),
        "\n__LANSYNC_URL__%{url_effective}".into(),
    ];
    push_proxy_args(&mut args, proxy);
    args.push(url.to_string());
    args
}

fn curl_get(url: &str, proxy: Option<&str>, max_secs: u64) -> Result<(String, String)> {
    let args = curl_args(url, proxy, max_secs);
    let mut cmd = std::process::Command::new(crate::util::system_tool("curl.exe", "curl"));
    cmd.args(&args);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd
        .output()
        .map_err(|err| anyhow!("调用系统 curl 失败：{err}"))?;
    if !out.status.success() {
        let code = out.status.code().unwrap_or(-1);
        let stderr = String::from_utf8_lossy(&out.stderr);
        // 不把可能带账号密码的代理地址写进错误文本。
        return Err(anyhow!(
            "请求失败（curl 退出码 {code}）：{}",
            mask_proxy_text(stderr.trim())
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    match text.rsplit_once("\n__LANSYNC_URL__") {
        Some((body, final_url)) => Ok((body.to_string(), final_url.trim().to_string())),
        None => Ok((text.to_string(), String::new())),
    }
}

fn http_get_once(url: &str, proxy: Option<&str>, timeout: Duration) -> Result<(String, String)> {
    curl_get(url, proxy, timeout.as_secs())
}

fn http_text(url: &str, timeout: Duration) -> Result<(String, String)> {
    let mut last = String::new();
    for proxy in proxy_candidates() {
        match http_get_once(url, proxy.as_deref(), timeout) {
            Ok(value) => return Ok(value),
            Err(err) => {
                let message = err.to_string();
                eprintln!(
                    "[updater] {url} via {} failed: {message}",
                    proxy
                        .as_deref()
                        .map(mask_proxy)
                        .unwrap_or_else(|| "直连".to_string())
                );
                // 404/403 是服务端明确答复，换代理重试没有意义，直接返回保留状态码。
                if message.contains("HTTP") || message.contains("404") || message.contains("403") {
                    return Err(anyhow!(message));
                }
                last = message;
            }
        }
    }
    Err(anyhow!(last))
}

/// 隐藏代理 URL 里的密码：`http://user:pass@host:port` → `http://user:***@host:port`。
fn mask_proxy(proxy: &str) -> String {
    if let Some((scheme, rest)) = proxy.split_once("://") {
        if let Some((userinfo, host)) = rest.rsplit_once('@') {
            let user = userinfo.split(':').next().unwrap_or("");
            return format!("{scheme}://{user}:***@{host}");
        }
    }
    proxy.to_string()
}

fn mask_proxy_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        out.push_str(&rest[..pos + 3]);
        rest = &rest[pos + 3..];
        let end = rest
            .find(|ch: char| ch.is_whitespace() || ch == '\'' || ch == '"')
            .unwrap_or(rest.len());
        out.push_str(&mask_proxy(&format!("x://{}", &rest[..end]))[4..]);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// 元数据（版本、资产 URL、SHA256）只信任官方 HTTPS 端点；
/// 第三方镜像只能在拿到官方 digest 后作为传输通道下载二进制。
fn fetch_release_once(
    repo: &str,
    timeout: Duration,
    notify: Option<&CheckNotifier>,
) -> Result<(serde_json::Value, String)> {
    let note = |msg: &str| {
        if let Some(n) = notify {
            n(msg);
        }
    };
    let api = format!("https://api.github.com/repos/{repo}/releases/latest");
    note("▸ 正在连接 GitHub API（直连优先）…");
    if let Ok((text, _)) = http_text(&api, timeout) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if value
                .get("tag_name")
                .and_then(|v| v.as_str())
                .is_some_and(valid_version_label)
            {
                note("✓ 已获取最新版本信息");
                return Ok((value, "api".to_string()));
            }
        }
    }
    note("▸ API 未返回有效版本，正在试 releases/latest 重定向…");
    // 官方 /releases/latest 重定向兜底（仍只走 github.com，不经过第三方镜像）。
    let latest = format!("https://github.com/{repo}/releases/latest");
    let Ok((text, final_url)) = http_text(&latest, timeout) else {
        return Err(anyhow!("无法解析最新版本号"));
    };
    let from_url = final_url
        .split("/releases/tag/")
        .nth(1)
        .map(|tail| tail.split(['?', '#', '/']).next().unwrap_or("").to_string());
    let from_html = text
        .split("/releases/tag/")
        .nth(1)
        .map(|tail| {
            tail.split(['?', '#', '/', '"', '\'', '<', ' '])
                .next()
                .unwrap_or("")
                .to_string()
        });
    let tag = from_url
        .filter(|tag| valid_version_label(tag))
        .or_else(|| from_html.filter(|tag| valid_version_label(tag)));
    if let Some(tag) = tag {
        note("✓ 已获取最新版本信息");
        return Ok((
            serde_json::json!({
                "tag_name": tag,
                "html_url": final_url,
                "body": "",
                "assets": [],
            }),
            "redirect".to_string(),
        ));
    }
    Err(anyhow!("无法解析最新版本号"))
}

/// 按 ITM 旧版更新器的做法整轮重试：每轮先 API 再 releases/latest 重定向，
/// 两轮之间等 900ms 给网络/代理一个恢复窗口。瞬时抖动时单次失败并不代表
/// 真的连不上，老版本靠这一轮重试长期稳定更新。
fn fetch_release(
    repo: &str,
    timeout: Duration,
    notify: Option<&CheckNotifier>,
) -> Result<(serde_json::Value, String)> {
    let mut last_error = String::new();
    for attempt in 0..2 {
        if attempt > 0 {
            if let Some(n) = notify {
                n("▸ 第 2 轮尝试（等待网络恢复后重试）…");
            }
            std::thread::sleep(Duration::from_millis(900));
        }
        match fetch_release_once(repo, timeout, notify) {
            Ok(value) => return Ok(value),
            Err(err) => last_error = err.to_string(),
        }
    }
    if let Some(n) = notify {
        n("✗ 所有通道都失败，检查更新未完成");
    }
    Err(anyhow!(last_error))
}

pub fn check_for_update(repo: &str, current: &str, fresh: bool) -> UpdateInfo {
    check_for_update_with(repo, current, fresh, None)
}

/// 带过程通知的检查更新：后台检查线程把每一步写进 `notify`，设置面板定时读取显示。
pub fn check_for_update_with(
    repo: &str,
    current: &str,
    fresh: bool,
    notify: Option<CheckNotifier>,
) -> UpdateInfo {
    let mut info = UpdateInfo {
        current: current.to_string(),
        checked_at: crate::util::now_secs(),
        configured: true,
        ..Default::default()
    };
    if !repo_is_valid(repo) {
        info.configured = false;
        info.error = "更新仓库配置无效（请编辑程序目录 data\\config.json 的 update_repo，格式 owner/repo）".to_string();
        return info;
    }
    if !fresh {
        if let Some(entry) = cache().lock().unwrap().get(repo) {
            let now = crate::util::now_secs();
            // 失败结果只短暂缓存（15 秒），网络恢复后能尽快重试；成功缓存 120 秒。
            // 时钟回拨（now < entry.at）时视为过期，避免永久命中旧结果。
            let ttl = if entry.info.error.is_empty() { CACHE_TTL } else { 15.0 };
            if now >= entry.at && now - entry.at < ttl {
                return entry.info.clone();
            }
        }
    }
    match fetch_release(repo, Duration::from_secs(10), notify.as_ref()) {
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
        "检查更新失败：网络超时（已尝试直连和代理）".to_string()
    } else {
        "检查更新失败：网络不可用（已尝试直连和代理）".to_string()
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

/// 资产 URL 必须位于受信任下载主机；github.com 上还必须属于该仓库的 releases 路径。
fn asset_url_for_repo(repo: &str, raw: &str) -> String {
    let url = safe_url(raw);
    if url.is_empty() {
        return String::new();
    }
    if url.starts_with("https://github.com/")
        && !url.starts_with(&format!("https://github.com/{repo}/releases/"))
    {
        return String::new();
    }
    url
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
    /// GitHub API 报告的字节数；约定地址兜底时为 0（进度只显示已下载量）。
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct ResolvedAssets {
    pub version: String,
    pub exe: Asset,
    /// WebView2 窗口需要的 loader DLL（可选：旧版原生界面 release 没有该资产）。
    pub loader: Option<Asset>,
}

/// 发布包里 WebView2 loader DLL 的资产名。
pub const LOADER_DLL: &str = "WebView2Loader.dll";

pub fn resolve_assets(repo: &str, version: &str, exe_name: &str) -> Result<ResolvedAssets> {
    if !valid_version_label(version) {
        return Err(anyhow!("版本号不合法，已拒绝更新：{version}"));
    }
    if !repo_is_valid(repo) {
        return Err(anyhow!("更新仓库格式不合法：{repo}"));
    }
    let preferred = exe_name_candidates(exe_name);
    let checksums = fetch_checksums(repo, version);
    if let Ok((data, _)) = fetch_release(repo, Duration::from_secs(10), None) {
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
                    let url = asset_url_for_repo(
                        repo,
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
                        size: asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    })
                })
            };
            let exe = preferred
                .iter()
                .find_map(|name| find(name))
                .or_else(|| {
                    assets.iter().find_map(|asset| {
                        let name = asset.get("name").and_then(|v| v.as_str())?;
                        let lower = name.to_ascii_lowercase();
                        // 只接受 LanSync 自己的 exe，避免 Release 里别的工具 exe 被误选。
                        if !lower.ends_with(".exe")
                            || !(lower.contains("lan-sync") || lower.contains("lansync"))
                        {
                            return None;
                        }
                        // 兜底分支同样要求 URL 属于该仓库的 releases 路径，
                        // 不能只校验域名（避免接受 github.com 上任意路径的资产）。
                        let url = asset_url_for_repo(
                            repo,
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
                            size: asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                        })
                    })
                });
            if let Some(exe) = exe {
                if !valid_digest(&exe.digest) {
                    return Err(anyhow!(
                        "发布包缺少官方 SHA256 校验值，已拒绝自动更新（请手动下载发布页文件）"
                    ));
                }
                // WebView2 版发布包含 WebView2Loader.dll；有校验值才一起更新。
                let loader = find(LOADER_DLL).filter(|a| valid_digest(&a.digest));
                return Ok(ResolvedAssets {
                    version: version.to_string(),
                    exe,
                    loader,
                });
            }
        }
    }
    // 约定地址兜底：首选名缺校验值时继续试下一个候选名（例如 lan-sync.exe 缺失
    // 但 LanSync.exe 有 SHA256），全部候选都缺才报拒绝原因。
    let mut found_without_digest = false;
    for name in preferred {
        let url = format!("https://github.com/{repo}/releases/download/v{version}/{name}");
        if !is_download_host(&url) {
            continue;
        }
        let digest = checksums
            .get(&name.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
        if !valid_digest(&digest) {
            found_without_digest = true;
            continue;
        }
        let loader = {
            let url = format!("https://github.com/{repo}/releases/download/v{version}/{LOADER_DLL}");
            let digest = checksums
                .get(&LOADER_DLL.to_ascii_lowercase())
                .cloned()
                .unwrap_or_default();
            if is_download_host(&url) && valid_digest(&digest) {
                Some(Asset {
                    name: LOADER_DLL.to_string(),
                    url,
                    digest,
                    size: 0,
                })
            } else {
                None
            }
        };
        return Ok(ResolvedAssets {
            version: version.to_string(),
            exe: Asset {
                name: name.clone(),
                url,
                digest,
                size: 0,
            },
            loader,
        });
    }
    if found_without_digest {
        return Err(anyhow!(
            "发布包缺少官方 SHA256 校验值，已拒绝自动更新（请手动下载发布页文件）"
        ));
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

/// 一个可用的下载通道：直连/自己的代理走 GitHub 原地址；镜像走公共加速前缀。
#[derive(Clone, Debug)]
struct DownloadSource {
    label: String,
    url: String,
    proxy: Option<String>,
    trusted: bool,
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit())
}

/// 整理候选下载源：直连 → 环境变量代理 → 系统代理 → 本机探测到的代理端口 → 公共镜像。
/// 镜像只在拿到官方 SHA256 且目标是 github.com 时启用，避免第三方投毒。
fn download_sources(
    url: &str,
    expected_sha256: &str,
    proxies: &[Option<String>],
) -> Vec<DownloadSource> {
    let mut out = Vec::new();
    for proxy in proxies {
        out.push(DownloadSource {
            label: match proxy {
                None => "GitHub 直连".to_string(),
                Some(p) => format!("代理 {}", mask_proxy(p)),
            },
            url: url.to_string(),
            proxy: proxy.clone(),
            trusted: true,
        });
    }
    if valid_digest(expected_sha256) && url.starts_with("https://github.com/") {
        for (name, prefix) in MIRRORS {
            out.push(DownloadSource {
                label: format!("镜像 {name}"),
                url: format!("{prefix}{url}"),
                proxy: None,
                trusted: false,
            });
        }
    }
    out
}

/// 下载前读取前 64KB 估算速度（字节/秒）；失败返回 None。
fn probe_source(src: &DownloadSource) -> Option<f64> {
    let mut speed = probe_source_once(src, false);
    if speed.is_none() && src.trusted {
        // 跨境丢包时 HTTP/2 多路复用有时反而更差，可信通道再用 1.1 试一次。
        speed = probe_source_once(src, true);
    }
    if speed.is_none() {
        eprintln!("[updater] 探测通道 {} 失败", src.label);
    }
    speed
}

fn probe_source_once(src: &DownloadSource, http1: bool) -> Option<f64> {
    let mut args: Vec<String> = vec![
        "-sSL".into(),
        "--proto".into(),
        "=https".into(),
        "--proto-redir".into(),
        "=https".into(),
        "--max-redirs".into(),
        "5".into(),
        "-o".into(),
        if cfg!(windows) { "NUL".into() } else { "/dev/null".into() },
        "-r".into(),
        "0-65535".into(),
        "--connect-timeout".into(),
        "4".into(),
        "--max-time".into(),
        "6".into(),
        "-w".into(),
        "%{http_code} %{speed_download} %{size_download}".into(),
    ];
    if http1 {
        args.push("--http1.1".into());
    }
    // 「直连」和「镜像」的 proxy 为 None，必须显式 --noproxy '*' 绕开残留环境变量，
    // 否则 curl 会把它们偷偷送到未开的本地代理端口，导致所有下载通道一起失败。
    push_proxy_args(&mut args, src.proxy.as_deref());
    args.push(src.url.clone());
    let mut cmd = std::process::Command::new(crate::util::system_tool("curl.exe", "curl"));
    cmd.args(&args);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut it = text.split_whitespace();
    let code: u16 = it.next()?.parse().ok()?;
    let speed: f64 = it.next()?.parse().ok()?;
    let size: u64 = it.next()?.parse().ok()?;
    if (code == 200 || code == 206) && size >= 16_384 && speed > 0.0 {
        Some(speed)
    } else {
        None
    }
}

/// 并行测速并按速度排序；不可用的源排在最后（仍会尝试，兜底探测不支持 Range 的镜像）。
/// 返回每个源及其测速结果，供界面逐条显示“哪个通道多快/失败”。
fn rank_sources(sources: Vec<DownloadSource>) -> Vec<(DownloadSource, Option<f64>)> {
    let mut results: Vec<(DownloadSource, Option<f64>)> = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = sources
            .into_iter()
            .map(|src| {
                scope.spawn(move || {
                    let speed = probe_source(&src);
                    (src, speed)
                })
            })
            .collect();
        for handle in handles {
            if let Ok(result) = handle.join() {
                results.push(result);
            }
        }
    });
    results.sort_by(|a, b| {
        // 可信通道（直连/自己的代理）速度接近时优先，减少把整包交给第三方镜像。
        let score = |entry: &(DownloadSource, Option<f64>)| match entry.1 {
            Some(speed) => {
                let weight = if entry.0.trusted { 1.4 } else { 1.0 };
                speed * weight
            }
            None => -1.0,
        };
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results
}

fn fmt_speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1024.0 * 1024.0 {
        format!("{:.1} MB/s", bytes_per_sec / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB/s", bytes_per_sec / 1024.0)
    }
}

const DOWNLOAD_ATTEMPTS: u32 = 2;

/// 从单个源下载完整文件；失败自动重试（换源/重试都从头下，不跨源续传）。
#[allow(clippy::too_many_arguments)]
fn download_from_source(
    src: &DownloadSource,
    dest: &Path,
    expected_sha256: &str,
    min_size: u64,
    require_mz: bool,
    total_hint: u64,
    progress: &mut Option<&mut dyn FnMut(u64, u64)>,
) -> Result<String> {
    let part = dest.with_extension("part");
    let mut last_err = String::new();
    for attempt in 0..DOWNLOAD_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        let _ = fs::remove_file(&part);
        let mut args: Vec<String> = vec![
            "-fSL".into(),
            "--proto".into(),
            "=https".into(),
            "--proto-redir".into(),
            "=https".into(),
            "--max-redirs".into(),
            "5".into(),
            "--connect-timeout".into(),
            "8".into(),
            // 参数与 ITM 更新器完全一致：单通道最长 10 分钟；
            // 低于 16KB/s 持续 10 秒才放弃这个源，慢但能下的源不会
            // 被按平均速度误杀（旧版是 10 秒窗口算平均，误判更多）。
            "--max-time".into(),
            "600".into(),
            "--speed-limit".into(),
            "16384".into(),
            "--speed-time".into(),
            "10".into(),
            "-H".into(),
            "User-Agent: LanSync-updater".into(),
            "-o".into(),
            part.to_string_lossy().into_owned(),
        ];
        // 同上：直连/镜像通道显式 --noproxy '*'，只让带代理的候选走 --proxy。
        push_proxy_args(&mut args, src.proxy.as_deref());
        args.push(src.url.clone());
        let mut cmd = std::process::Command::new(crate::util::system_tool("curl.exe", "curl"));
        cmd.args(&args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                last_err = format!("调用系统 curl 失败：{err}");
                continue;
            }
        };
        // curl 自己写文件，这里轮询文件大小上报进度；界面不再长时间停在
        // “已找到安装包 5%”而不知道到底有没有在下载。
        let mut last_report = Instant::now();
        let mut last_bytes = 0u64;
        let mut wait_err = String::new();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    let done = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
                    if done != last_bytes
                        && (last_report.elapsed() >= Duration::from_millis(150)
                            || done.saturating_sub(last_bytes) >= 128 * 1024)
                    {
                        if let Some(callback) = progress.as_mut() {
                            callback(done, total_hint);
                        }
                        last_bytes = done;
                        last_report = Instant::now();
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(err) => {
                    let _ = child.kill();
                    wait_err = format!("等待下载进程失败：{err}");
                    break;
                }
            }
        }
        if !wait_err.is_empty() {
            last_err = wait_err;
            let _ = fs::remove_file(&part);
            continue;
        }
        match child.wait_with_output() {
            Ok(out) if out.status.success() => {
                let done = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
                if let Some(callback) = progress.as_mut() {
                    callback(done, if total_hint > 0 { total_hint } else { done });
                }
                if done < min_size {
                    last_err = "下载体积异常，可能拿到了错误页".into();
                    let _ = fs::remove_file(&part);
                    continue;
                }
                if require_mz {
                    let mut head = [0u8; 2];
                    let mut file = fs::File::open(&part)?;
                    let n = file.read(&mut head)?;
                    if n < 2 || &head != b"MZ" {
                        last_err = "下载内容不是有效的 Windows 程序".into();
                        let _ = fs::remove_file(&part);
                        continue;
                    }
                }
                let actual = sha256_file(&part)?;
                if !valid_digest(expected_sha256)
                    || actual != expected_sha256.to_ascii_lowercase()
                {
                    last_err = "SHA256 校验失败，更新包可能被篡改或损坏".into();
                    let _ = fs::remove_file(&part);
                    continue;
                }
                fs::rename(&part, dest)?;
                return Ok(actual);
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                last_err = if stderr.is_empty() {
                    "curl 下载失败".to_string()
                } else {
                    stderr
                };
                let _ = fs::remove_file(&part);
            }
            Err(err) => {
                last_err = format!("读取下载进程输出失败：{err}");
                let _ = fs::remove_file(&part);
            }
        }
    }
    Err(anyhow!(last_err))
}

pub fn download(
    url: &str,
    dest: &Path,
    expected_sha256: &str,
    min_size: u64,
    require_mz: bool,
    total_hint: u64,
    mut progress: Option<&mut dyn FnMut(u64, u64)>,
    mut notify: Option<&mut dyn FnMut(&str)>,
) -> Result<String> {
    if !is_download_host(url) {
        return Err(anyhow!("下载地址不是受信任的 GitHub 域名"));
    }
    // 失败关闭：没有官方 64 位十六进制 SHA256 就拒绝下载安装包。
    if !valid_digest(expected_sha256) {
        return Err(anyhow!(
            "缺少有效的官方 SHA256 校验值，已拒绝下载更新包"
        ));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let ranked = rank_sources(download_sources(url, expected_sha256, &proxy_candidates()));
    let total = ranked.len();
    if let Some(cb) = notify.as_mut() {
        cb(&format!("▸ 正在测试下载通道（共 {total} 个）"));
    }
    for (src, speed) in &ranked {
        let desc = match speed {
            Some(speed) => format!("▸ {}：{}", src.label, fmt_speed(*speed)),
            None => format!("▸ {}：测速失败，稍后仍会尝试", src.label),
        };
        if let Some(cb) = notify.as_mut() {
            cb(&desc);
        }
    }
    let mut last = String::new();
    let mut tried: Vec<String> = Vec::new();
    for (src, _) in &ranked {
        tried.push(src.label.clone());
        if !src.trusted && !valid_digest(expected_sha256) {
            last = format!("{}：镜像下载缺少官方 SHA256，已拒绝", src.label);
            if let Some(cb) = notify.as_mut() {
                cb(&format!("✗ {last}"));
            }
            continue;
        }
        if let Some(cb) = notify.as_mut() {
            cb(&format!("▸ 正在从{}下载", src.label));
        }
        match download_from_source(
            src,
            dest,
            expected_sha256,
            min_size,
            require_mz,
            total_hint,
            &mut progress,
        ) {
            Ok(digest) => {
                if let Some(cb) = notify.as_mut() {
                    cb(&format!("✓ {}：下载完成并通过 SHA256 校验", src.label));
                }
                return Ok(digest);
            }
            Err(err) => {
                eprintln!("[updater] 下载通道 {} 失败: {err}", src.label);
                if let Some(cb) = notify.as_mut() {
                    cb(&format!("✗ {}：{err}", src.label));
                }
                last = format!("{}：{err}", src.label);
            }
        }
    }
    Err(anyhow!(
        "所有下载通道都失败（已尝试 {}）：{last}",
        tried.join("、")
    ))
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
        // 开发/测试产物一律不自更新：.runtime 测试副本、名字含 test/-dev 的副本，
        // 以及构建目录 target/dist（install/shortcut 已排除这两处，这里补齐）。
        !(text.contains(".runtime")
            || name.contains("test")
            || name.contains("-dev")
            || text.contains("\\target\\")
            || text.contains("/target/")
            || text.contains("\\dist\\")
            || text.contains("/dist/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curl_direct_ignores_environment_proxy() {
        let direct = curl_args("https://api.github.com/repos/x/y", None, 10);
        assert!(direct.iter().any(|a| a == "--noproxy"));
        assert!(direct.iter().any(|a| a == "*"));
        assert!(!direct.iter().any(|a| a == "--proxy"));
        let via_proxy = curl_args(
            "https://api.github.com/repos/x/y",
            Some("http://127.0.0.1:12345"),
            10,
        );
        assert!(via_proxy.iter().any(|a| a == "--proxy"));
        assert!(via_proxy.iter().any(|a| a == "http://127.0.0.1:12345"));
        assert!(!via_proxy.iter().any(|a| a == "--noproxy"));
    }

    #[test]
    fn all_download_paths_ignore_environment_proxy_when_direct() {
        // 回归：检查更新、并行测速、整包下载三处共用 push_proxy_args，
        // 直连/镜像通道（proxy=None）必须显式 --noproxy '*' 绕开残留环境变量，
        // 否则 curl 继承任意失效的 HTTPS_PROXY 时全部通道一起失败。
        let mut direct = Vec::new();
        push_proxy_args(&mut direct, None);
        assert_eq!(
            direct.iter().map(String::as_str).collect::<Vec<_>>(),
            ["--noproxy", "*"]
        );

        let mut via_proxy = Vec::new();
        push_proxy_args(&mut via_proxy, Some("http://127.0.0.1:12345"));
        assert_eq!(
            via_proxy.iter().map(String::as_str).collect::<Vec<_>>(),
            ["--proxy", "http://127.0.0.1:12345"]
        );
    }

    #[test]
    fn friendly_error_does_not_blame_proxy() {
        for err in [
            "curl: (7) Failed to connect to 127.0.0.1 port 12345",
            "请求失败（curl 退出码 6）：Could not resolve host",
            "unexpected failure",
        ] {
            let text = friendly_error(err);
            assert!(!text.contains("代理未开启"), "{text}");
            assert!(text.contains("已尝试直连和代理"), "{text}");
        }
        assert!(friendly_error("404 Not Found").contains("没有找到"));
        assert!(friendly_error("403 rate limit").contains("访问受限"));
        assert!(friendly_error("timeout").contains("网络超时"));
    }

    #[test]
    fn version_compare() {
        assert!(is_newer("v1.2.3", "1.2.2"));
        assert!(is_newer("1.2.10", "1.2.9"));
        assert!(!is_newer("1.2.2", "1.2.2"));
        assert!(!is_newer("v1.2.1", "1.2.2"));
        assert!(is_newer("1.2.10", "1.2.9"));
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
            "https://github.com/realiven/lan-sync/releases/download/v1.0.0/lan-sync.exe"
        ));
        assert!(!is_download_host("https://evil.example.com/x.exe"));
        assert!(!is_download_host("http://github.com/x"));
    }

    #[test]
    fn proxy_server_normalization() {
        assert_eq!(
            normalize_proxy_server("127.0.0.1:12345").as_deref(),
            Some("http://127.0.0.1:12345")
        );
        assert_eq!(
            normalize_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891").as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(
            normalize_proxy_server("https=127.0.0.1:7891;http=127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(
            normalize_proxy_server("http://127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(normalize_proxy_server(""), None);
        // 只有 socks= 条目时转成 curl 的 socks5h://，不再直接丢掉。
        assert_eq!(
            normalize_proxy_server("socks=127.0.0.1:1080").as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
        // 有 HTTP/HTTPS 条目时优先用 HTTP 代理，socks 只作兜底。
        assert_eq!(
            normalize_proxy_server("http=127.0.0.1:7890;socks=127.0.0.1:1080").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        // 探测列表不能把 SOCKS 专用端口（1080/10808/7891）当 HTTP 代理。
        assert!(!LOCAL_PROXY_PORTS.contains(&1080));
        assert!(!LOCAL_PROXY_PORTS.contains(&10808));
        assert!(!LOCAL_PROXY_PORTS.contains(&7891));
    }

    #[test]
    fn download_sources_need_official_digest_for_mirrors() {
        let proxies = vec![None, Some("http://127.0.0.1:12345".to_string())];
        let url = "https://github.com/realiven/lan-sync/releases/download/v1.0.1/lan-sync.exe";
        let no_digest = download_sources(url, "", &proxies);
        assert_eq!(no_digest.len(), 2);
        assert!(no_digest
            .iter()
            .all(|src| src.trusted && !src.label.starts_with("镜像")));
        let digest = "a".repeat(64);
        let with_digest = download_sources(url, &digest, &proxies);
        assert_eq!(with_digest.len(), 2 + MIRRORS.len());
        let mirrors: Vec<_> = with_digest.iter().filter(|src| !src.trusted).collect();
        assert_eq!(mirrors.len(), MIRRORS.len());
        for mirror in mirrors {
            assert!(mirror.url.ends_with(url));
            assert!(mirror.url.starts_with("https://"));
            assert!(mirror.proxy.is_none());
        }
        let other = download_sources("https://objects.githubusercontent.com/x", &digest, &proxies);
        assert_eq!(other.len(), 2);
    }

    #[test]
    fn digest_validation() {
        assert!(valid_digest(&"a".repeat(64)));
        assert!(!valid_digest("abc"));
        assert!(!valid_digest(&"z".repeat(64)));
    }

    #[test]
    fn version_labels_reject_path_and_invalid_chars() {
        assert!(valid_version_label("1.2.3"));
        assert!(valid_version_label("v1.0.0-rc1"));
        assert!(valid_version_label("1.2.3+meta"));
        assert!(!valid_version_label(""));
        assert!(!valid_version_label(".."));
        assert!(!valid_version_label(r"9.9.9\..\..\evil"));
        assert!(!valid_version_label("1.0/2"));
        assert!(!valid_version_label("1.0 beta"));
        assert!(!valid_version_label(&"1".repeat(65)));
    }

    #[test]
    fn download_rejects_missing_digest_without_network() {
        let dir = crate::testutil::test_dir("updater-no-digest");
        let dest = dir.join("lan-sync-test.exe");
        let url = "https://github.com/realiven/lan-sync/releases/download/v1.0.0/lan-sync.exe";
        let err = download(url, &dest, "", 1024, true, 0, None, None)
            .expect_err("缺少 SHA256 必须拒绝下载");
        assert!(err.to_string().contains("SHA256"), "{err}");
        let err = download(url, &dest, "xyz", 1024, true, 0, None, None)
            .expect_err("非法 SHA256 必须拒绝下载");
        assert!(err.to_string().contains("SHA256"), "{err}");
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_build_cannot_self_update() {
        assert!(!can_self_update());
    }

    #[test]
    fn system_curl_is_available() {
        let out = std::process::Command::new(crate::util::system_tool("curl.exe", "curl"))
            .arg("--version")
            .output()
            .expect("系统 curl.exe 不可用");
        assert!(out.status.success());
    }

    /// 真实网络验证：解析 v1.0.3 资产并用系统 curl 下载 exe，核对 SHA256。
    /// 手动跑：
    ///   cargo test updater::tests::downloads_real_release -- --ignored --nocapture
    #[test]
    #[ignore = "需要真实网络"]
    fn downloads_real_release() {
        let repo = "realiven/lan-sync";
        let version = "1.0.3";
        let assets = resolve_assets(repo, version, "lan-sync.exe").expect("解析资产失败");
        assert!(assets.exe.size > 1024 * 1024);
        assert!(valid_digest(&assets.exe.digest));
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/tmp/updater-download");
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join(format!("lan-sync-{version}.exe"));
        let mut reports = 0usize;
        let mut last_total = 0u64;
        let mut cb = |done: u64, total: u64| {
            reports += 1;
            last_total = total;
            assert!(total == 0 || done <= total);
        };
        let mut notes: Vec<String> = Vec::new();
        let mut nb = |msg: &str| notes.push(msg.to_string());
        let digest = download(
            &assets.exe.url,
            &dest,
            &assets.exe.digest,
            1024 * 1024,
            true,
            assets.exe.size,
            Some(&mut cb),
            Some(&mut nb),
        )
        .expect("下载失败");
        assert_eq!(digest, assets.exe.digest.to_ascii_lowercase());
        assert_eq!(last_total, assets.exe.size);
        assert!(reports > 0, "下载进度回调一次都没触发");
        assert!(
            notes.iter().any(|n| n.contains("下载完成")),
            "没有下载完成的明细提示"
        );
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), assets.exe.size);
        let _ = std::fs::remove_file(&dest);
    }

    /// 真实网络验证：检查更新的每一步都会通过 notify 上报给设置面板。
    /// 手动跑：
    ///   cargo test updater::tests::check_update_notifies_steps -- --ignored --nocapture
    #[test]
    #[ignore = "需要真实网络"]
    fn check_update_notifies_steps() {
        use std::sync::Arc;
        let messages = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&messages);
        let info = check_for_update_with(
            "realiven/lan-sync",
            "1.0.4",
            true,
            Some(Arc::new(move |msg: &str| {
                sink.lock().unwrap().push(msg.to_string());
            })),
        );
        assert!(info.error.is_empty(), "检查更新失败：{}", info.error);
        assert_eq!(info.latest, "1.0.4");
        let log = messages.lock().unwrap();
        assert!(
            log.iter().any(|m| m.contains("GitHub API")),
            "没有上报「正在连接 GitHub API」：{log:?}"
        );
        assert!(
            log.iter().any(|m| m.contains("已获取最新版本信息")),
            "没有上报「已获取最新版本信息」：{log:?}"
        );
    }
}
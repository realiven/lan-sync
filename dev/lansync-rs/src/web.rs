//! 本地 HTTP 控制台：API + SSE + 静态资源 + 令牌鉴权。
//!
//! 路由、事件名与响应形状保持稳定，前端资源零改动。

use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::assets;
use crate::orchestrator::Orchestrator;
use crate::protocol::constant_time_eq;

type ShowWindow = Arc<dyn Fn() + Send + Sync>;
/// 本机 HTTP 同时处理的请求上限。
const MAX_HTTP_CONNECTIONS: usize = 32;
/// SSE 长连接单独配额：不占用普通请求槽，避免多个标签页把 API 槽占满。
const MAX_SSE_CONNECTIONS: usize = 8;
/// 更新检查是同步网络调用（最长约 10 秒），单独配额避免占满普通请求槽。
const MAX_UPDATE_CONNECTIONS: usize = 2;
/// 请求体上限：与 read_body 一致为 1MB。
const MAX_HTTP_BODY_BYTES: u64 = 1_048_576;
/// 前置 TCP 防护层：头部长度/行数/超时与原始连接配额（在 tiny_http 解析前强制生效）。
const MAX_GUARD_HEADER_BYTES: usize = 16 * 1024;
const MAX_GUARD_HEADER_LINES: usize = 100;
const MAX_GUARD_LINE_BYTES: usize = 8 * 1024;
const MAX_RAW_TCP_CLIENTS: usize = 64;
const GUARD_HEADER_DEADLINE: Duration = Duration::from_secs(10);
// 保活 ping 同时承担「发现下游已断开并释放 SSE 名额」职责：前端没有注册 ping 事件监听，
// 2 秒一次本机回环小帧不会被页面处理，但能让上游在关闭上游连接后下一次写立即报错释放配额。
const SSE_PING_INTERVAL_SECS: u64 = 2;

/// 请求线程计数槽：线程池槽位在线程退出（包括 panic）时必定归还。
struct ActiveSlot(Arc<AtomicUsize>);
impl Drop for ActiveSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 把 Host 头拆成（主机部分, 可选端口）；拒绝 `host:abc`、空主机等畸形值。
fn split_host_port(value: &str) -> Option<(&str, Option<&str>)> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.starts_with('[') {
        let end = value.find(']')?;
        let host = &value[..=end];
        let tail = &value[end + 1..];
        if tail.is_empty() {
            return Some((host, None));
        }
        let port = tail.strip_prefix(':')?;
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return Some((host, Some(port)));
    }
    match value.rsplit_once(':') {
        Some((host, port)) => {
            if host.is_empty() || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((host, Some(port)))
        }
        None => Some((value, None)),
    }
}

fn is_loopback_hostname(host: &str) -> bool {
    host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "[::1]"
}

/// 回环监听的 Host 头必须精确是回环主机（可带合法端口），不能是 `127.0.0.1.evil.com`。
fn host_header_allowed(host_hdr: &str) -> bool {
    let Some((host, port)) = split_host_port(host_hdr) else {
        return false;
    };
    if !is_loopback_hostname(host) {
        return false;
    }
    match port {
        Some(port) => port.parse::<u16>().map(|value| value > 0).unwrap_or(false),
        None => true,
    }
}

/// Origin 必须与 Host 头同主机同端口（用于非回环绑定时的 CSRF 校验）。
fn origin_matches_host(origin: &str, host_hdr: &str) -> bool {
    let origin = origin.trim();
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let Some((origin_host, origin_port)) = split_host_port(rest) else {
        return false;
    };
    let Some((host_host, host_port)) = split_host_port(host_hdr) else {
        return false;
    };
    host_host.eq_ignore_ascii_case(origin_host) && origin_port == host_port
}

/// 回环监听的 Origin 必须是同主机、同端口（按 Host 头端口比较）的 http 页面；
/// 防止其他本机端口上的网页借同站 Cookie 发跨端口请求。
fn origin_allowed(origin: &str, host_hdr: &str) -> bool {
    let origin = origin.trim();
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let Some((origin_host, _)) = split_host_port(rest) else {
        return false;
    };
    if !is_loopback_hostname(origin_host) {
        return false;
    }
    origin_matches_host(origin, host_hdr)
}

pub struct WebUI {
    /// 内部 tiny_http Server（监听随机回环端口，只接收前置 TCP 防护层放行后的合法请求）。
    server: Mutex<Option<Arc<Server>>>,
    port: i64,
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
    guard_handle: Mutex<Option<JoinHandle<()>>>,
    show_window: Arc<Mutex<Option<ShowWindow>>>,
    active: Arc<AtomicUsize>,
    sse_active: Arc<AtomicUsize>,
    update_active: Arc<AtomicUsize>,
}

impl WebUI {
    pub fn start(host: Arc<Orchestrator>) -> Result<Arc<Self>> {
        let bind = host.ui_bind();
        let bind = if bind.is_empty() {
            "127.0.0.1".to_string()
        } else {
            bind
        };
        let base = host.ui_port();
        let sync_port = host.sync_port();
        let mut listener = None;
        let mut last_error = String::new();
        for offset in 0..12 {
            let port = base + offset;
            if port < 1 || port > 65535 {
                break;
            }
            // BUG-01 修正：界面端口回退绝不复用同步端口。
            if port == sync_port {
                continue;
            }
            // IPv6 回环地址（::1）需要方括号，否则 "::1:8787" 无法解析。
            let addr = if bind.contains(':') {
                format!("[{bind}]:{port}")
            } else {
                format!("{bind}:{port}")
            };
            match TcpListener::bind(&addr) {
                Ok(tcp) => {
                    listener = Some((tcp, port));
                    break;
                }
                Err(err) => last_error = err.to_string(),
            }
        }
        let Some((pub_listener, port)) = listener else {
            return Err(anyhow!("无法绑定界面端口: {last_error}"));
        };
        // tiny_http 0.12 对 Content-Length > 1024 的请求在丢弃未读 body 时会分配 vec![0; 剩余字节]
        // 并无读超时阻塞读取；头部行读取也不限长、无超时。因此把对外端口交给前置 TCP 防护层，
        // tiny_http 只监听 127.0.0.1 随机内部端口，只接收前置层已限长/限时/限量放行的请求。
        let internal_listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|err| anyhow!("无法绑定内部 HTTP 端口: {err}"))?;
        let internal_port = internal_listener
            .local_addr()
            .map_err(|err| anyhow!("读取内部 HTTP 端口失败: {err}"))?
            .port();
        let server = Server::from_listener(internal_listener, None)
            .map_err(|err| anyhow!("启动内部 HTTP 服务失败: {err}"))?;
        if port != base {
            crate::logging::warn(
                "lansync.web",
                &format!("界面端口 {base} 被占用，改用 {port}（不写回配置）"),
            );
        }
        let server = Arc::new(server);
        let stop = Arc::new(AtomicBool::new(false));
        let show_window: Arc<Mutex<Option<ShowWindow>>> = Arc::new(Mutex::new(None));
        let active = Arc::new(AtomicUsize::new(0));
        let sse_active = Arc::new(AtomicUsize::new(0));
        let update_active = Arc::new(AtomicUsize::new(0));
        let ui = Arc::new(Self {
            server: Mutex::new(Some(Arc::clone(&server))),
            port,
            stop: Arc::clone(&stop),
            handle: Mutex::new(None),
            guard_handle: Mutex::new(None),
            show_window: Arc::clone(&show_window),
            active: Arc::clone(&active),
            sse_active: Arc::clone(&sse_active),
            update_active: Arc::clone(&update_active),
        });

        let loop_stop = Arc::clone(&stop);
        let loop_host = Arc::clone(&host);
        let loop_server = Arc::clone(&server);
        let loop_active = Arc::clone(&active);
        let loop_sse_active = Arc::clone(&sse_active);
        let loop_update_active = Arc::clone(&update_active);
        let handle = match std::thread::Builder::new()
            .name("lansync-http".into())
            .spawn(move || {
                while !loop_stop.load(Ordering::SeqCst) {
                    match loop_server.recv_timeout(Duration::from_millis(250)) {
                        Ok(Some(request)) => {
                            // SSE 长连接 / 更新检查（同步网络最长 10 秒）单独配额，不占普通请求槽。
                            let req_path = request.url().split('?').next().unwrap_or("");
                            let (counter, limit) = if req_path == "/api/events" {
                                (Arc::clone(&loop_sse_active), MAX_SSE_CONNECTIONS)
                            } else if req_path == "/api/update/check" {
                                (Arc::clone(&loop_update_active), MAX_UPDATE_CONNECTIONS)
                            } else {
                                (Arc::clone(&loop_active), MAX_HTTP_CONNECTIONS)
                            };
                            if counter.fetch_add(1, Ordering::SeqCst) >= limit {
                                counter.fetch_sub(1, Ordering::SeqCst);
                                // 显式返回明确限流/繁忙状态码；直接 drop 会让 tiny_http 回 500，
                                // 误导客户端以为服务端内部错误并做更激进的退避重连。
                                let status = if req_path == "/api/events" { 429 } else { 503 };
                                let text = if status == 429 {
                                    "Too Many Requests: event stream limit reached\n"
                                } else {
                                    "Service Unavailable: server busy\n"
                                };
                                let _ = request.respond(
                                    tiny_http::Response::from_string(text)
                                        .with_status_code(tiny_http::StatusCode(status)),
                                );
                                continue;
                            }
                            let host = Arc::clone(&loop_host);
                            let show = Arc::clone(&show_window);
                            let stop_for_conn = Arc::clone(&loop_stop);
                            let counter_for_conn = Arc::clone(&counter);
                            if std::thread::Builder::new()
                                .name("lansync-http-conn".into())
                                .spawn(move || {
                                    let _slot = ActiveSlot(counter_for_conn);
                                    let handled = std::panic::catch_unwind(
                                        std::panic::AssertUnwindSafe(|| {
                                            handle_request(host, show, stop_for_conn, request);
                                        }),
                                    );
                                    if handled.is_err() {
                                        crate::logging::error(
                                            "lansync.web",
                                            "HTTP 请求处理发生异常，已忽略该请求",
                                        );
                                    }
                                })
                                .is_err()
                            {
                                counter.fetch_sub(1, Ordering::SeqCst);
                            }
                        }
                        Ok(None) => continue,
                        Err(err) => {
                            if loop_stop.load(Ordering::SeqCst) {
                                break;
                            }
                            // 单次 accept 错误不应让整个 HTTP 服务永久退出。
                            crate::logging::warn(
                                "lansync.web",
                                &format!("HTTP 接受请求失败: {err}"),
                            );
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            }) {
            Ok(handle) => handle,
            Err(err) => {
                stop.store(true, Ordering::SeqCst);
                return Err(anyhow!("无法启动 HTTP 服务线程: {err}"));
            }
        };
        *ui.handle.lock().unwrap() = Some(handle);

        // 对外监听器由前置防护线程独占持有（不做 try_clone：Windows 下 try_clone
        // 不会保留非阻塞模式，会让 accept 永久阻塞）。stop 置标志后守护循环 ≤20ms 退出
        // 并 drop 监听器，保证 stop() 返回时对外端口已关闭。
        let g_stop = Arc::clone(&stop);
        let g_handle = std::thread::Builder::new()
            .name("lansync-http-guard".into())
            .spawn(move || guard_accept_loop(pub_listener, internal_port, g_stop))
            .map_err(|err| anyhow!("无法启动 HTTP 防护线程: {err}"))?;
        *ui.guard_handle.lock().unwrap() = Some(g_handle);
        Ok(ui)
    }

    pub fn port(&self) -> i64 {
        self.port
    }

    pub fn set_show_window(&self, callback: ShowWindow) {
        *self.show_window.lock().unwrap() = Some(callback);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.guard_handle.lock().unwrap().take() {
            let _ = handle.join();
        }
        let server = self.server.lock().unwrap().take();
        if let Some(server) = &server {
            server.unblock();
        }
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
        // 等连接线程退出（最多 3 秒），避免 handler 在 stop 返回后继续改配置。
        let deadline = Instant::now() + Duration::from_secs(3);
        while (self.active.load(Ordering::SeqCst) > 0
            || self.sse_active.load(Ordering::SeqCst) > 0
            || self.update_active.load(Ordering::SeqCst) > 0)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        // 此时分发线程（及其 local Arc<Server>）已退出，drop 最后一个 Arc 会关闭内部监听 socket。
        drop(server);
    }
}

impl Drop for WebUI {
    fn drop(&mut self) {
        // 幂等兜底：显式 stop() 调用后再次进入这里几乎零成本；若调用方遗漏或测试提前 panic，
        // 也能保证关闭监听与线程，不残留后台服务。
        self.stop();
    }
}

/// 前置 TCP 防护层主循环：非阻塞 accept + 原始连接配额限制（在 tiny_http 解析前生效）。
fn guard_accept_loop(listener: TcpListener, internal_port: u16, stop: Arc<AtomicBool>) {
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    let active = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((client, _)) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if active.load(Ordering::SeqCst) >= MAX_RAW_TCP_CLIENTS {
                    let mut c = client;
                    send_guard_status(&mut c, 503, "Service Unavailable");
                    let _ = c.shutdown(Shutdown::Write);
                    continue;
                }
                active.fetch_add(1, Ordering::SeqCst);
                // 线程创建失败时闭包会被 drop，捕获的 ActiveSlot 自动归还计数。
                let slot = ActiveSlot(Arc::clone(&active));
                let stop_for_conn = Arc::clone(&stop);
                let _ = std::thread::Builder::new()
                    .name("lansync-http-guard-conn".into())
                    .spawn(move || {
                        let _slot = slot;
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            handle_guard_client(client, internal_port, &stop_for_conn);
                        }));
                    });
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn send_guard_status(w: &mut impl Write, code: u16, reason: &str) {
    let body = format!("{code} {reason}\n");
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = w.write_all(head.as_bytes());
    let _ = w.write_all(body.as_bytes());
    let _ = w.flush();
}

/// 校验请求行/头部并把上游 `Connection` 统一改写为 `close`。
/// 返回 `(转发给 tiny_http 的头部字节, 请求体字节数, 客户端是否请求 100-continue)`。
fn validate_and_rewrite_headers(
    raw: &[u8],
) -> std::result::Result<(Vec<u8>, u64, bool), (u16, &'static str)> {
    let text = std::str::from_utf8(raw).map_err(|_| (400u16, "Bad Request"))?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || !target.starts_with('/')
        || parts.next().is_some()
        || !(version == "HTTP/1.1" || version == "HTTP/1.0")
        || request_line.chars().any(|c| c.is_control() || !c.is_ascii())
    {
        return Err((400, "Bad Request"));
    }
    let mut out = String::new();
    out.push_str(request_line);
    out.push_str("\r\n");
    let mut cl_values: Vec<&str> = Vec::new();
    let mut expects_continue = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if line.starts_with(' ') || line.starts_with('\t') || !line.is_ascii() {
            return Err((400, "Bad Request"));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err((400, "Bad Request"));
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err((400, "Bad Request"));
        }
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "transfer-encoding" => {
                // 本机 JSON API 客户端均使用 Content-Length；拒绝 chunked 请求体，
                // 避免代理层无法按精确字节数截断转发导致分块帧边界错乱。
                return Err((501, "Not Implemented"));
            }
            "content-length" => {
                let v = value.trim();
                if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                    return Err((400, "Bad Request"));
                }
                cl_values.push(v);
                out.push_str(name);
                out.push_str(": ");
                out.push_str(v);
                out.push_str("\r\n");
            }
            "connection" | "proxy-connection" => {
                if value.to_ascii_lowercase().contains("upgrade") {
                    return Err((400, "Bad Request"));
                }
                // 丢弃客户端 Connection，统一在末尾写 Connection: close。
            }
            "expect" => {
                // Expect: 100-continue 由前置层直接答复给客户端，绝不转发给 tiny_http：
                // 否则前置层等 body、上游等业务读 body 时才发 100，严格客户端会与上游互等死锁，
                // 后续还会把上游的 100 临时响应当作最终响应头把 200 拼在 body 位置。
                if value.trim().eq_ignore_ascii_case("100-continue") {
                    expects_continue = true;
                } else {
                    return Err((417, "Expectation Failed"));
                }
            }
            _ => {
                out.push_str(line);
                out.push_str("\r\n");
            }
        }
    }
    let mut content_length: u64 = 0;
    if !cl_values.is_empty() {
        if cl_values.iter().any(|v| *v != cl_values[0]) {
            return Err((400, "Bad Request"));
        }
        content_length = cl_values[0]
            .parse::<u64>()
            .map_err(|_| (400, "Bad Request"))?;
        if content_length > MAX_HTTP_BODY_BYTES {
            return Err((413, "Payload Too Large"));
        }
    }
    out.push_str("Connection: close\r\n\r\n");
    Ok((out.into_bytes(), content_length, expects_continue))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 非阻塞 peek 探测对端是否已关闭/重置连接（peek 不取走任何字节，随后恢复阻塞模式供继续写）。
fn peer_closed(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    let result = stream.peek(&mut byte);
    let _ = stream.set_nonblocking(false);
    match result {
        Ok(0) => true, // EOF：对端关闭写方向
        Ok(_) => false, // 管道里还有未读字节，不消费也不视为断开
        Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => false,
        Err(_) => true, // ConnectionReset 等错误视为已断开
    }
}

fn handle_guard_client(mut client: TcpStream, internal_port: u16, stop: &AtomicBool) {
    // Windows 上非阻塞 TcpListener::accept() 出来的 socket 会继承非阻塞模式，
    // 不恢复阻塞就会在读半包/写响应时立即拿到 WouldBlock 并误关连接（客户端 0 字节收到 RST）。
    let _ = client.set_nonblocking(false);
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = client.set_write_timeout(Some(Duration::from_secs(30)));
    let started = Instant::now();
    let mut raw_headers: Vec<u8> = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    // 按块读取直到收到完整 \r\n\r\n：每次 read 前把读超时设为「剩余总期限」，
    // 每块到达立即检查行长/头总长。绝不用 read_until 死等换行（否则每 2s 滴 1 字节的慢滴能无限绕过总期限）。
    let header_end = loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let remaining = GUARD_HEADER_DEADLINE.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return;
        }
        let _ = client.set_read_timeout(Some(remaining));
        match client.read(&mut tmp) {
            Ok(0) => return, // 客户端提前断开
            Ok(n) => {
                raw_headers.extend_from_slice(&tmp[..n]);
                let newline_count = raw_headers.iter().filter(|b| **b == b'\n').count();
                let tail_line_len = match raw_headers.iter().rposition(|b| *b == b'\n') {
                    Some(idx) => raw_headers.len() - 1 - idx,
                    None => raw_headers.len(),
                };
                if raw_headers.len() > MAX_GUARD_HEADER_BYTES
                    || newline_count > MAX_GUARD_HEADER_LINES
                    || tail_line_len > MAX_GUARD_LINE_BYTES
                {
                    send_guard_status(&mut client, 431, "Request Header Fields Too Large");
                    let _ = client.shutdown(Shutdown::Write);
                    return;
                }
                if let Some(pos) = find_subslice(&raw_headers, b"\r\n\r\n") {
                    break pos + 4;
                }
            }
            Err(_) => return, // 剩余期限用尽（慢滴超时）或 IO 错误：立即释放连接与名额
        }
    };
    let (fwd_headers, content_length, expects_continue) =
        match validate_and_rewrite_headers(&raw_headers[..header_end]) {
            Ok(v) => v,
            Err((code, reason)) => {
                send_guard_status(&mut client, code, reason);
                let _ = client.shutdown(Shutdown::Write);
                return;
            }
        };
    // Expect: 100-continue 已在上游头部中剥离：由代理立即回标准 100 给客户端，上游不会再发 100。
    if expects_continue
        && content_length > 0
        && (client
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .and_then(|_| client.flush())
            .is_err())
    {
        return;
    }
    let Ok(upstream) = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], internal_port)),
        Duration::from_secs(3),
    ) else {
        return;
    };
    let _ = upstream.set_nonblocking(false);
    let _ = upstream.set_nodelay(true);
    let _ = upstream.set_write_timeout(Some(Duration::from_secs(15)));
    let Ok(mut up_write) = upstream.try_clone() else {
        return;
    };
    // 预读进 raw_headers 尾部的字节是客户端随请求头发来的 body 开头：必须先转这部分再读 socket，
    // 且严格按 content_length 截断，绝不把多读的管道字节发给上游。
    let body_prefix = &raw_headers[header_end..];
    let prefix_len = (body_prefix.len() as u64).min(content_length) as usize;
    let write_result = (|| -> io::Result<u64> {
        up_write.write_all(&fwd_headers)?;
        if prefix_len > 0 {
            up_write.write_all(&body_prefix[..prefix_len])?;
        }
        let mut copied = prefix_len as u64;
        up_write.flush()?;
        if content_length > copied {
            let mut remaining = content_length - copied;
            let mut body_buf = [0u8; 16384];
            while remaining > 0 {
                let want = remaining.min(body_buf.len() as u64) as usize;
                let n = client.read(&mut body_buf[..want])?;
                if n == 0 {
                    break;
                }
                up_write.write_all(&body_buf[..n])?;
                copied += n as u64;
                remaining -= n as u64;
            }
        }
        up_write.flush()?;
        Ok(copied)
    })();
    match write_result {
        Ok(copied) if copied == content_length => {
            let _ = up_write.shutdown(Shutdown::Write);
        }
        _ => {
            let _ = upstream.shutdown(Shutdown::Both);
            return;
        }
    }
    drop(up_write);

    // 读上游响应头阶段给足响应时间（慢接口/大查询可能数秒才出结果）；跳过任何上游 1xx 临时响应块。
    let _ = upstream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut up_reader = io::BufReader::with_capacity(8192, upstream);
    let mut line_buf = Vec::with_capacity(256);
    let mut head_buf = Vec::new();
    loop {
        head_buf.clear();
        let mut status_line = Vec::with_capacity(64);
        if up_reader.read_until(b'\n', &mut status_line).unwrap_or(0) == 0 {
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
        head_buf.extend_from_slice(&status_line);
        let is_informational = status_line.starts_with(b"HTTP/1.1 1") || status_line.starts_with(b"HTTP/1.0 1");
        let mut has_conn_header = false;
        loop {
            line_buf.clear();
            match up_reader.read_until(b'\n', &mut line_buf) {
                Ok(0) | Err(_) => {
                    let _ = client.shutdown(Shutdown::Both);
                    return;
                }
                Ok(_) => {}
            }
            if line_buf == b"\r\n" || line_buf == b"\n" {
                break;
            }
            if line_buf.len() > 8192 || head_buf.len() > 65536 {
                let _ = client.shutdown(Shutdown::Both);
                return;
            }
            if line_buf.len() >= 11 && line_buf[..11].eq_ignore_ascii_case(b"connection:") {
                has_conn_header = true;
            }
            head_buf.extend_from_slice(&line_buf);
        }
        head_buf.extend_from_slice(if has_conn_header {
            b"\r\n"
        } else {
            b"Connection: close\r\n\r\n"
        });
        if is_informational {
            // 1xx 临时响应块不发给客户端，继续等真正的最终响应。
            continue;
        }
        break;
    }
    if client.write_all(&head_buf).is_err() || client.flush().is_err() {
        let _ = client.shutdown(Shutdown::Write);
        return;
    }
    // 转发响应体：上游 500ms 无数据时醒来检查客户端是否已断开（用于客户端关掉 SSE 后及时释放上游配额）。
    let _ = up_reader.get_ref().set_read_timeout(Some(Duration::from_millis(500)));
    let mut buf = [0u8; 16384];
    loop {
        if stop.load(Ordering::SeqCst) || peer_closed(&client) {
            break;
        }
        match up_reader.read(&mut buf) {
            Ok(0) => break, // 上游正常 EOF
            Ok(n) => {
                if client.write_all(&buf[..n]).is_err() || client.flush().is_err() {
                    break;
                }
            }
            Err(ref err)
                if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    // 只关闭写方向（SD_SEND 发完 FIN）后释放句柄：若用 Shutdown::Both 同时关闭读方向，
    // Windows Winsock 会把随后到达的客户端 ACK/FIN 当成异常并回 RST，冲掉刚发的 401/200 响应。
    let _ = client.shutdown(Shutdown::Write);
}

struct ParsedUrl {
    path: String,
    query: HashMap<String, Vec<String>>,
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(value) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_url(raw: &str) -> ParsedUrl {
    let (path, query_text) = raw.split_once('?').unwrap_or((raw, ""));
    let mut query: HashMap<String, Vec<String>> = HashMap::new();
    for pair in query_text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        query
            .entry(percent_decode(key))
            .or_default()
            .push(percent_decode(value));
    }
    ParsedUrl {
        path: percent_decode(path),
        query,
    }
}

fn header_value(request: &Request, name: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str().to_string())
}

fn cookie_token(request: &Request) -> Option<String> {
    let cookie = header_value(request, "Cookie")?;
    for part in cookie.split(';') {
        if let Some((name, value)) = part.trim().split_once('=') {
            if name == "lansync_token" {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// 收集所有可能的令牌来源；任一匹配即通过鉴权。
/// 不能让 URL 里一个错误的 ?t= 覆盖掉有效的 Cookie（否则误 401）。
fn supplied_tokens(request: &Request, query: &HashMap<String, Vec<String>>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(value) = query.get("t").and_then(|values| values.first()) {
        if !value.is_empty() {
            out.push(value.clone());
        }
    }
    if let Some(value) = header_value(request, "X-LanSync-Token") {
        if !value.is_empty() {
            out.push(value);
        }
    }
    if let Some(value) = cookie_token(request) {
        if !value.is_empty() {
            out.push(value);
        }
    }
    out
}

fn authenticated(host: &Orchestrator, request: &Request, query: &HashMap<String, Vec<String>>) -> bool {
    let expected = host.ui_token();
    supplied_tokens(request, query)
        .iter()
        .any(|supplied| constant_time_eq(supplied, &expected))
}

fn make_header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("ascii header")
}

fn respond_json(
    request: Request,
    code: u16,
    payload: &Value,
    cookie: Option<&str>,
) {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::from_data(body)
        .with_status_code(StatusCode(code))
        .with_header(make_header("Content-Type", "application/json; charset=utf-8"))
        .with_header(make_header("Cache-Control", "no-store"))
        .with_header(make_header("X-Content-Type-Options", "nosniff"));
    if let Some(cookie) = cookie {
        response.add_header(make_header("Set-Cookie", cookie));
    }
    let _ = request.respond(response);
}

fn respond_text(request: Request, code: u16, text: &str, content_type: &str) {
    let response = Response::from_string(text)
        .with_status_code(StatusCode(code))
        .with_header(make_header("Content-Type", content_type))
        .with_header(make_header("Cache-Control", "no-store"))
        .with_header(make_header("X-Content-Type-Options", "nosniff"));
    let _ = request.respond(response);
}

fn respond_html(request: Request, code: u16, html: &str, cookie: Option<&str>) {
    let mut response = Response::from_string(html)
        .with_status_code(StatusCode(code))
        .with_header(make_header("Content-Type", "text/html; charset=utf-8"))
        .with_header(make_header("Cache-Control", "no-store"))
        .with_header(make_header("X-Content-Type-Options", "nosniff"));
    if let Some(cookie) = cookie {
        response.add_header(make_header("Set-Cookie", cookie));
    }
    let _ = request.respond(response);
}

const STATUS_PAGE: &str = r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>LanSync 状态页</title>
<style>
body{margin:0;background:#f5f6f8;color:#111827;font:14px/1.6 "Microsoft YaHei",system-ui,sans-serif}
main{max-width:860px;margin:32px auto;padding:0 16px}h1{font-size:20px;margin:0 0 4px}
.sub{color:#6b7280;font-size:12px;margin-bottom:18px}.card{background:#fff;border:1px solid #e5e7eb;border-radius:10px;padding:14px 16px;margin-bottom:12px}
.row{display:flex;justify-content:space-between;gap:12px;padding:4px 0;border-bottom:1px solid #f3f4f6}.row:last-child{border-bottom:0}
.muted{color:#6b7280}.pill{display:inline-block;padding:0 8px;border-radius:999px;background:#eff6ff;color:#2563eb;font-size:12px}
button{border:1px solid #2563eb;background:#2563eb;color:#fff;border-radius:8px;padding:6px 14px;cursor:pointer;margin-right:8px}
button.ghost{background:#fff;color:#2563eb}.bar{height:4px;background:#e5e7eb;border-radius:2px;margin-top:6px}.bar>i{display:block;height:4px;background:#2563eb;border-radius:2px}
</style></head><body><main>
<h1>LanSync</h1><div class="sub" id="sub">正在读取状态…</div>
<div class="card"><div class="row"><span>设备</span><span id="dev">-</span></div><div class="row"><span>连接</span><span id="online">-</span></div><div class="row"><span>共享文件夹</span><span id="folders">-</span></div><div class="row"><span>冲突 / 失败</span><span id="bad">-</span></div></div>
<div class="card"><div id="list" class="muted">加载中…</div></div>
<div class="card"><button onclick="act('/api/sync')">立即同步</button><button class="ghost" onclick="act('/api/window/show')">显示窗口</button><span class="muted" id="msg"></span></div>
</main><script>
const $=id=>document.getElementById(id);
async function act(path){try{let r=await fetch(path,{method:'POST'});let j=await r.json();$('msg').textContent=j.ok?'已发送':'操作失败';}catch(e){$('msg').textContent='请求失败';}load();}
async function load(){try{let r=await fetch('/api/state',{cache:'no-store'});if(!r.ok){$('sub').textContent='会话已失效，请重新打开启动器中的地址。';return;}let s=(await r.json()).state;let d=s.device||{};let p=s.peers||[];let f=s.folders||[];let st=s.stats||{};let c=st.counts||{};
$('sub').textContent='版本 v'+(d.version||'')+' · 本页面为浏览器回退视图，完整操作请使用桌面窗口';
$('dev').textContent=d.device_name||'本机';$('online').textContent=p.filter(x=>x.online).length+' / '+p.length+' 台在线';
$('folders').textContent=f.length+' 个';$('bad').textContent=(c.conflict||0)+' / '+(c.failed||0);
let list=$('list');list.textContent='';
if(!f.length){list.textContent='还没有共享文件夹。';}else{for(const x of f){let row=document.createElement('div');row.className='row';let n=document.createElement('span');n.textContent=(x.name||'?')+' · '+(x.enabled===false?'已暂停':'启用');let m=document.createElement('span');m.className='pill';m.textContent=(x.status||'idle')+' · '+(x.files||0)+' 个文件';row.append(n,m);list.append(row);}}
let a=st.active||0;if(a>0){let b=document.createElement('div');b.className='bar';let i=document.createElement('i');i.style.width=Math.max(0,Math.min(100,st.percent||0))+'%';b.append(i);list.append(b);}
}catch(e){$('sub').textContent='无法连接 LanSync 服务。';}}
load();setInterval(load,2000);
</script></body></html>"#;

fn respond_bytes(
    request: Request,
    code: u16,
    bytes: Vec<u8>,
    content_type: &str,
    cache: &str,
) {
    let response = Response::from_data(bytes)
        .with_status_code(StatusCode(code))
        .with_header(make_header("Content-Type", content_type))
        .with_header(make_header("Cache-Control", cache))
        .with_header(make_header("X-Content-Type-Options", "nosniff"));
    let _ = request.respond(response);
}

fn read_body(request: &mut Request) -> Result<Value> {
    if let Some(raw) = header_value(request, "Content-Length") {
        if raw.trim().parse::<u64>().map(|len| len > 1_048_576).unwrap_or(false) {
            return Err(anyhow!("请求体过大"));
        }
    }
    let mut text = String::new();
    request
        .as_reader()
        .take(1_048_576)
        .read_to_string(&mut text)
        .map_err(|err| anyhow!(err))?;
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text).map_err(|err| anyhow!("请求体不是合法 JSON: {err}"))
}

fn handle_request(
    host: Arc<Orchestrator>,
    show_window: Arc<Mutex<Option<ShowWindow>>>,
    stop: Arc<AtomicBool>,
    mut request: Request,
) {
    let method = request.method().clone();
    let raw_url = request.url().to_string();
    let ParsedUrl { path, query } = parse_url(&raw_url);

    // Host 头必须指向本机回环地址（ui_bind 为回环时），防御 DNS rebinding；
    // 跨站 Origin 的写请求直接拒绝（CSRF 纵深防护）。
    let bind = host.ui_bind();
    let loopback_bind = bind.is_empty() || bind == "127.0.0.1" || bind == "localhost" || bind == "::1";
    if loopback_bind {
        let host_hdr = header_value(&request, "Host").unwrap_or_default();
        if !host_header_allowed(&host_hdr) {
            respond_text(request, 421, "misdirected request", "text/plain; charset=utf-8");
            return;
        }
        if let Some(origin) = header_value(&request, "Origin") {
            if !origin_allowed(&origin, &host_hdr) {
                respond_text(request, 403, "cross-origin request rejected", "text/plain; charset=utf-8");
                return;
            }
        }
    } else if let Some(origin) = header_value(&request, "Origin") {
        // 非回环绑定（LAN 访问）时 Host 可以是 LAN 地址，但跨站 Origin 仍必须拒绝。
        let host_hdr = header_value(&request, "Host").unwrap_or_default();
        if !origin_matches_host(&origin, &host_hdr) {
            respond_text(request, 403, "cross-origin request rejected", "text/plain; charset=utf-8");
            return;
        }
    }
    if method == Method::Get && path == "/favicon.ico" {
        respond_bytes(
            request,
            200,
            assets::ICON_ICO.to_vec(),
            "image/x-icon",
            "public, max-age=86400",
        );
        return;
    }
    // 无令牌实例身份探针：仅供本机第二实例唤回前确认端口属于同一数据目录的 LanSync，
    // 不返回任何密钥/令牌/文件信息。
    if method == Method::Get && path == "/api/hello" {
        let loopback = request
            .remote_addr()
            .map(|addr| addr.ip().is_loopback())
            .unwrap_or(false);
        if !loopback {
            respond_json(request, 404, &json!({"ok": false, "error": "not found"}), None);
            return;
        }
        respond_json(
            request,
            200,
            &json!({
                "ok": true,
                "app": "LanSync",
                "version": crate::VERSION,
                "device_id": host.device_id(),
                // 同机不同数据目录的 device_id 相同，提供 pid 供本机更新脚本精确核对进程身份。
                "pid": std::process::id(),
            }),
            None,
        );
        return;
    }
    if !authenticated(&host, &request, &query) {
        // 401 时清掉可能已失效的 Cookie，避免令牌轮换后浏览器陷入永久 401。
        let response = Response::from_string(
            "<!doctype html><meta charset='utf-8'><title>LanSync</title>\
             <body style='font-family:system-ui;background:#0f1115;color:#e6e8ee;padding:40px'>\
             <h2>需要访问令牌</h2><p>请通过启动器打开的地址访问，或改为 \
             <code>http://127.0.0.1:端口/?t=你的令牌</code>。</p></body>",
        )
        .with_status_code(StatusCode(401))
        .with_header(make_header("Content-Type", "text/html; charset=utf-8"))
        .with_header(make_header("Cache-Control", "no-store"))
        .with_header(make_header("X-Content-Type-Options", "nosniff"))
        .with_header(make_header("Set-Cookie", "lansync_token=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict"));
        let _ = request.respond(response);
        return;
    }

    // 只有 URL 里的 t 与真实令牌一致时才用它下发 Cookie，避免错误 t 覆盖有效 Cookie。
    let cookie = query
        .get("t")
        .and_then(|values| values.first())
        .filter(|value| !value.is_empty() && constant_time_eq(value, &host.ui_token()))
        .map(|token| format!("lansync_token={token}; Path=/; HttpOnly; SameSite=Strict"));

    if method == Method::Get && path == "/" {
        // WebView2 主界面（浏览器回退时同样可用，功能一致）。
        respond_html(request, 200, crate::assets::INDEX_HTML, cookie.as_deref());
        return;
    }
    if method == Method::Get && path == "/fallback" {
        // 极简浏览器回退视图：WebView2 不可用、又不想用完整前端时的兜底。
        respond_html(request, 200, STATUS_PAGE, cookie.as_deref());
        return;
    }
    if method == Method::Get && path == "/app.js" {
        respond_text(request, 200, crate::assets::APP_JS, "application/javascript; charset=utf-8");
        return;
    }
    if method == Method::Get && path == "/style.css" {
        respond_text(request, 200, crate::assets::STYLE_CSS, "text/css; charset=utf-8");
        return;
    }
    if method == Method::Get && path == "/logo.png" {
        respond_bytes(
            request,
            200,
            crate::assets::ICON_PNG.to_vec(),
            "image/png",
            "public, max-age=86400",
        );
        return;
    }

    if method == Method::Get && path == "/api/events" {
        serve_events(host, stop, request);
        return;
    }

    if method == Method::Get && path == "/api/state" {
        respond_json(request, 200, &json!({"ok": true, "state": host.snapshot()}), cookie.as_deref());
        return;
    }
    if method == Method::Get && path == "/api/browse" {
        let target = query.get("path").and_then(|v| v.first()).cloned();
        respond_json(
            request,
            200,
            &json!({"ok": true, "listing": host.browse(target.as_deref())}),
            cookie.as_deref(),
        );
        return;
    }
    if method == Method::Get && path == "/api/conflicts" {
        let folder = query
            .get("folder_id")
            .and_then(|v| v.first())
            .filter(|s| !s.is_empty())
            .cloned();
        let limit = query
            .get("limit")
            .and_then(|v| v.first())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(100)
            .clamp(1, 5000);
        let offset = query
            .get("offset")
            .and_then(|v| v.first())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            .max(0);
        match (
            host.store
                .list_conflicts_page(folder.as_deref(), limit, offset),
            host.store.count_conflicts_filtered(folder.as_deref()),
        ) {
            (Ok(rows), Ok(total)) => {
                let rows = serde_json::to_value(rows).unwrap_or(Value::Array(Vec::new()));
                respond_json(
                    request,
                    200,
                    &json!({"ok": true, "conflicts": rows, "total": total, "limit": limit, "offset": offset}),
                    cookie.as_deref(),
                );
            }
            (Err(err), _) | (_, Err(err)) => respond_json(
                request,
                500,
                &json!({"ok": false, "error": format!("读取冲突列表失败: {err}")}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    if method == Method::Get && path == "/api/history" {
        let limit = query
            .get("limit")
            .and_then(|v| v.first())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(300)
            .clamp(1, 5000);
        let offset = query
            .get("offset")
            .and_then(|v| v.first())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            .max(0);
        match host.store.recent_history_page(limit, offset) {
            Ok(rows) => {
                let rows = serde_json::to_value(rows).unwrap_or(Value::Array(Vec::new()));
                let total = host.store.count_history().unwrap_or(0);
                respond_json(
                    request,
                    200,
                    &json!({"ok": true, "records": rows, "total": total}),
                    cookie.as_deref(),
                );
            }
            Err(err) => respond_json(
                request,
                500,
                &json!({"ok": false, "error": format!("读取同步记录失败: {err}")}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    if method == Method::Get && path == "/api/trash" {
        respond_json(
            request,
            200,
            &json!({"ok": true, "entries": host.list_trash()}),
            cookie.as_deref(),
        );
        return;
    }

    if method == Method::Post && path == "/api/trash/restore" {
        let body = match read_body(&mut request) { Ok(v) => v, Err(err) => { respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref()); return; } };
        let folder_id = body.get("folder_id").and_then(|v| v.as_str()).unwrap_or("");
        let stamp = body.get("stamp").and_then(|v| v.as_str()).unwrap_or("");
        let relpath = body.get("relpath").and_then(|v| v.as_str()).unwrap_or("");
        if folder_id.is_empty() || stamp.is_empty() || relpath.is_empty() {
            respond_json(request, 400, &json!({"ok": false, "error": "缺少 folder_id/stamp/relpath"}), cookie.as_deref());
            return;
        }
        match host.restore_trash(folder_id, stamp, relpath) {
            Ok(result) => respond_json(request, 200, &json!({"ok": true, "restored": result}), cookie.as_deref()),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    if method == Method::Post && path == "/api/trash/delete" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let folder_id = body.get("folder_id").and_then(|v| v.as_str()).unwrap_or("");
        let stamp = body.get("stamp").and_then(|v| v.as_str()).unwrap_or("");
        let relpath = body.get("relpath").and_then(|v| v.as_str()).unwrap_or("");
        if folder_id.is_empty() || stamp.is_empty() || relpath.is_empty() {
            respond_json(request, 400, &json!({"ok": false, "error": "缺少 folder_id/stamp/relpath"}), cookie.as_deref());
            return;
        }
        match host.delete_trash(folder_id, stamp, relpath) {
            Ok(result) => respond_json(
                request,
                200,
                &json!({"ok": true, "deleted": result}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    if method == Method::Post && path == "/api/trash/clear" {
        let result = host.clear_trash();
        respond_json(
            request,
            200,
            &json!({"ok": true, "removed": result.get("removed").cloned().unwrap_or(json!(0))}),
            cookie.as_deref(),
        );
        return;
    }

    if method == Method::Get && path == "/api/shares" {
        respond_json(
            request,
            200,
            &json!({"ok": true, "offers": host.share_offers()}),
            cookie.as_deref(),
        );
        return;
    }

    if method == Method::Post && path == "/api/shares/accept" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let folder_id = body.get("folder_id").and_then(|v| v.as_str()).unwrap_or("");
        let peer_id = body.get("peer_id").and_then(|v| v.as_str()).unwrap_or("");
        let path_value = body.get("path").and_then(|v| v.as_str());
        let name = body.get("name").and_then(|v| v.as_str());
        match host.accept_share(folder_id, peer_id, path_value, name) {
            Ok(folder) => respond_json(
                request,
                200,
                &json!({"ok": true, "folder": folder}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    if method == Method::Post && path == "/api/shares/reject" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let folder_id = body.get("folder_id").and_then(|v| v.as_str()).unwrap_or("");
        let peer_id = body.get("peer_id").and_then(|v| v.as_str()).unwrap_or("");
        match host.reject_share(folder_id, peer_id) {
            Ok(()) => respond_json(request, 200, &json!({"ok": true}), cookie.as_deref()),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    if method == Method::Post && path == "/api/folders/order" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let Some(ids) = body.get("ids").and_then(|v| v.as_array()) else {
            respond_json(request, 400, &json!({"ok": false, "error": "ids 必须是数组"}), cookie.as_deref());
            return;
        };
        // 非字符串元素不能静默转空串（否则排序看似成功实际未生效）。
        if ids.iter().any(|v| !v.is_string()) {
            respond_json(request, 400, &json!({"ok": false, "error": "ids 必须全是字符串"}), cookie.as_deref());
            return;
        }
        let ids: Vec<String> = ids
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        match host.reorder_folders(&ids) {
            Ok(()) => respond_json(request, 200, &json!({"ok": true}), cookie.as_deref()),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    if method == Method::Post && path == "/api/folders" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let path_value = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let name = body.get("name").and_then(|v| v.as_str());
        let folder_id = body.get("id").and_then(|v| v.as_str());
        match host.add_folder(path_value, name, folder_id) {
            Ok(folder) => respond_json(
                request,
                200,
                &json!({"ok": true, "folder": folder}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    if let Some(rest) = path.strip_prefix("/api/folders/") {
        let rest = rest.trim_matches('/');
        let (folder_id, action) = match rest.split_once('/') {
            Some((id, action)) => (id, action),
            None => (rest, ""),
        };
        if method == Method::Delete && action.is_empty() {
            let ok = host.remove_folder(folder_id);
            respond_json(
                request,
                if ok { 200 } else { 404 },
                &json!({"ok": ok}),
                cookie.as_deref(),
            );
            return;
        }
        if method == Method::Patch && action.is_empty() {
            let body = match read_body(&mut request) {
                Ok(v) => v,
                Err(err) => {
                    respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                    return;
                }
            };
            match host.update_folder(folder_id, &body) {
                Ok(folder) => respond_json(
                    request,
                    200,
                    &json!({"ok": true, "folder": folder}),
                    cookie.as_deref(),
                ),
                Err(err) => respond_json(
                    request,
                    400,
                    &json!({"ok": false, "error": err.to_string()}),
                    cookie.as_deref(),
                ),
            }
            return;
        }
        if method == Method::Post && action == "sync" {
            // 校验文件夹存在，避免对不存在的 id 返回虚假成功。
            let cfg = host.public_config();
            let exists = cfg
                .get("folders")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().any(|f| f.get("id").and_then(|v| v.as_str()) == Some(folder_id)))
                .unwrap_or(false);
            if !exists {
                respond_json(request, 404, &json!({"ok": false, "error": "文件夹不存在"}), cookie.as_deref());
                return;
            }
            host.sync_now(Some(folder_id));
            respond_json(request, 200, &json!({"ok": true}), cookie.as_deref());
            return;
        }
    }

    if method == Method::Post && path == "/api/update/check" {
        // 检查更新可能走多个网络通道、最长 10 秒。开始前就建任务并发 SSE 事件，
        // 让界面立刻出现进度条；每个通道步骤经 notifier 实时写进明细。
        let task_id = host.tasks.begin("检查更新", "正在连接更新源");
        let tasks = Arc::clone(&host.tasks);
        let tid = task_id.clone();
        let notifier: crate::updater::CheckNotifier = Arc::new(move |msg: &str| {
            tasks.note(&tid, msg);
        });
        let info = host.check_update_with(true, Some(notifier));
        let err = info
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        host.tasks.finish(&task_id, &err);
        respond_json(request, 200, &json!({"ok": true, "update": info}), cookie.as_deref());
        return;
    }
    if method == Method::Post && path == "/api/logs/export" {
        match host.export_log() {
            Ok(path) => respond_json(
                request,
                200,
                &json!({"ok": true, "path": path}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }
    if method == Method::Post && path == "/api/update/apply" {
        match host.apply_update() {
            Ok(job) => respond_json(
                request,
                200,
                &json!({"ok": true, "job": job}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }
    if method == Method::Post && path == "/api/quit" {
        // request_quit 会同时置退出标志并给原生主窗口投 WM_CLOSE；
        // 无窗口模式由主循环轮询退出标志收尾。
        host.request_quit();
        respond_json(request, 200, &json!({"ok": true}), cookie.as_deref());
        return;
    }
    if method == Method::Post && path == "/api/window/show" {
        let callback = show_window.lock().unwrap().clone();
        let ok = if let Some(callback) = callback {
            callback();
            true
        } else {
            crate::window::request_show()
        };
        respond_json(request, 200, &json!({"ok": ok}), cookie.as_deref());
        return;
    }
    if method == Method::Post && path == "/api/shortcut" {
        match crate::shortcut::create_with_icon(&host.data_dir()) {
            Ok(path) => respond_json(
                request,
                200,
                &json!({"ok": true, "path": path.to_string_lossy()}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }
    if method == Method::Post && path == "/api/sync" {
        host.sync_now(None);
        respond_json(request, 200, &json!({"ok": true}), cookie.as_deref());
        return;
    }
    if method == Method::Post && path == "/api/reveal" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let folder_id = body.get("folder_id").and_then(|v| v.as_str()).unwrap_or("");
        let relpath = body.get("relpath").and_then(|v| v.as_str());
        let ok = host.reveal(folder_id, relpath);
        respond_json(request, 200, &json!({"ok": ok}), cookie.as_deref());
        return;
    }
    if method == Method::Post && path == "/api/conflicts/resolve" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let mut resolved = 0usize;
        if let Some(ids) = body.get("ids").and_then(|v| v.as_array()) {
            for id in ids {
                if let Some(id) = id.as_i64() {
                    if host.resolve_conflict(id) { resolved += 1; }
                }
            }
        } else if let Some(id) = body.get("id").and_then(|v| v.as_i64()) {
            if host.resolve_conflict(id) { resolved += 1; }
        }
        // 没有任何冲突被真正处理时不要虚假成功（误导用户"已标记处理"）。
        respond_json(
            request,
            if resolved > 0 { 200 } else { 400 },
            &json!({
                "ok": resolved > 0,
                "resolved": resolved,
                "error": if resolved > 0 { "" } else { "冲突已不存在或已处理" }
            }),
            cookie.as_deref(),
        );
        return;
    }
    if method == Method::Post && path == "/api/settings" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        match host.update_settings(&body) {
            Ok(config) => respond_json(
                request,
                200,
                &json!({"ok": true, "config": config}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }
    if method == Method::Post && path == "/api/config/import" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let path = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
        if path.is_empty() {
            respond_json(
                request,
                400,
                &json!({"ok": false, "error": "缺少配置路径"}),
                cookie.as_deref(),
            );
            return;
        }
        match host.import_config_file(std::path::Path::new(path)) {
            Ok(result) => respond_json(
                request,
                200,
                &json!({"ok": true, "imported": result, "config": host.public_config()}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }
    if method == Method::Post && path == "/api/peers" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let address = body.get("address").and_then(|v| v.as_str()).unwrap_or("");
        match host.add_manual_peer(address) {
            Ok(peers) => respond_json(
                request,
                200,
                &json!({"ok": true, "manual_peers": peers}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }
    if method == Method::Delete && path == "/api/peers" {
        let device_id = query
            .get("device_id")
            .and_then(|v| v.first())
            .cloned()
            .unwrap_or_default();
        if !device_id.trim().is_empty() {
            // 移除已发现/已绑定设备（重装后旧公钥冲突时解绑，或彻底忘掉某台设备）。
            match host.remove_peer(&device_id) {
                Ok(()) => respond_json(
                    request,
                    200,
                    &json!({"ok": true, "removed": device_id}),
                    cookie.as_deref(),
                ),
                Err(err) => respond_json(
                    request,
                    400,
                    &json!({"ok": false, "error": err.to_string()}),
                    cookie.as_deref(),
                ),
            }
            return;
        }
        let entry = query.get("entry").and_then(|v| v.first()).cloned().unwrap_or_default();
        if entry.trim().is_empty() {
            respond_json(request, 400, &json!({"ok": false, "error": "缺少 entry 参数"}), cookie.as_deref());
            return;
        }
        match host.remove_manual_peer(&entry) {
            Ok(peers) => respond_json(
                request,
                200,
                &json!({"ok": true, "manual_peers": peers}),
                cookie.as_deref(),
            ),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    // 一键配对：A 发起并显示 6 位配对码 → B 输入该码且点确定 → B 加入 A 所在的同步群组。
    if method == Method::Post && path == "/api/pair/request" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let device_id = body.get("device_id").and_then(|v| v.as_str()).unwrap_or("");
        let address = body.get("address").and_then(|v| v.as_str());
        match host.request_pair_at(device_id, address) {
            Ok(result) => respond_json(request, 200, &result, cookie.as_deref()),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }
    if method == Method::Post && path == "/api/pair/accept" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let request_id = body.get("request_id").and_then(|v| v.as_str()).unwrap_or("");
        let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
        match host.accept_pair(request_id, code) {
            Ok(result) => respond_json(request, 200, &result, cookie.as_deref()),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }
    if method == Method::Post && path == "/api/pair/reject" {
        let body = match read_body(&mut request) {
            Ok(v) => v,
            Err(err) => {
                respond_json(request, 400, &json!({"ok": false, "error": err.to_string()}), cookie.as_deref());
                return;
            }
        };
        let request_id = body.get("request_id").and_then(|v| v.as_str()).unwrap_or("");
        match host.reject_pair(request_id) {
            Ok(result) => respond_json(request, 200, &result, cookie.as_deref()),
            Err(err) => respond_json(
                request,
                400,
                &json!({"ok": false, "error": err.to_string()}),
                cookie.as_deref(),
            ),
        }
        return;
    }

    respond_json(
        request,
        404,
        &json!({"ok": false, "error": "not found"}),
        cookie.as_deref(),
    );
}

/// 从已编码的 SSE 帧里提取 task 事件的 task.id（非 task 事件或解析失败返回 None）。
fn sse_task_id(frame: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(frame).ok()?;
    if !text.lines().any(|line| line.trim() == "event: task") {
        return None;
    }
    let data_line = text.lines().find(|line| line.starts_with("data:"))?;
    let value: Value = serde_json::from_str(data_line[5..].trim()).ok()?;
    value
        .get("task")
        .and_then(|t| t.get("id"))
        .and_then(|id| id.as_str())
        .map(|s| s.to_string())
}

fn serve_events(host: Arc<Orchestrator>, stop: Arc<AtomicBool>, request: Request) {
    use std::io::Write;

    // 先订阅事件总线再发送响应头与 hello：保证客户端收到 hello 时订阅已生效，
    // 不会在 hello 发出与订阅注册之间的窗口漏掉紧接着发生的状态变更。
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(800);
    // 队列满时往同一个有界队列 try_send overflow 也会因 Full 失败（旧实现的问题）：
    // 改用独立原子标志位，由消费循环在主循环里清掉积压并可靠写出 overflow 事件。
    let overflowed = Arc::new(AtomicBool::new(false));
    let overflow_cb = Arc::clone(&overflowed);
    let bus = Arc::clone(&host.bus);
    let subscription = bus.subscribe(Arc::new(move |event: Value| {
        let raw_kind = event
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("message");
        // 清洗事件名：只保留字母/数字/下划线/连字符，防止 \n 注入额外 SSE 字段。
        let kind: String = raw_kind
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .collect();
        let data = serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_string());
        if tx
            .try_send(format!("event: {kind}\ndata: {data}\n\n").into_bytes())
            .is_err()
        {
            overflow_cb.store(true, Ordering::SeqCst);
        }
    }));

    // tiny_http 会等正文结束才 flush 响应头，SSE 必须直接接管连接。
    let mut writer = request.into_writer();
    let headers = "HTTP/1.1 200 OK\r\n\
        Content-Type: text/event-stream; charset=utf-8\r\n\
        Cache-Control: no-cache\r\n\
        Connection: close\r\n\
        X-Accel-Buffering: no\r\n\
        \r\n";
    if writer.write_all(headers.as_bytes()).is_err() {
        bus.unsubscribe(subscription);
        return;
    }
    let _ = writer.write_all(b"event: hello\ndata: {}\n\n");
    if writer.flush().is_err() {
        bus.unsubscribe(subscription);
        return;
    }
    let mut last_ping = Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if overflowed.swap(false, Ordering::SeqCst) {
            // 队列里积压的旧快照事件可丢弃让前端全量重拉，但 task 进度事件不能只靠快照恢复
            // （前端对已有任务只认 SSE task 更新）：按任务 id 保留每个任务在积压里的最后一条状态，
            // 清完普通事件后先发 overflow 再补发这些最新任务状态，确保终态 done/failed 绝不丢失。
            let mut latest_tasks: std::collections::BTreeMap<String, Vec<u8>> =
                std::collections::BTreeMap::new();
            while let Ok(data) = rx.try_recv() {
                if let Some(id) = sse_task_id(&data) {
                    latest_tasks.insert(id, data);
                }
            }
            if writer.write_all(b"event: overflow\ndata: {}\n\n").is_err() || writer.flush().is_err()
            {
                break;
            }
            let mut tasks_ok = true;
            for (_, data) in latest_tasks {
                if writer.write_all(&data).is_err() || writer.flush().is_err() {
                    tasks_ok = false;
                    break;
                }
            }
            if !tasks_ok {
                break;
            }
            last_ping = Instant::now();
        }
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(data) => {
                if writer.write_all(&data).is_err() {
                    break;
                }
                if writer.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last_ping.elapsed() < Duration::from_secs(SSE_PING_INTERVAL_SECS) {
                    continue;
                }
                last_ping = Instant::now();
                // 用真实事件而不是注释保活：EventSource 不把 `: comment` 交给页面，
                // 前端看门狗会误判连接已死并反复重连、全量重拉。
                if writer.write_all(b"event: ping
data: {}

").is_err() {
                    break;
                }
                if writer.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    bus.unsubscribe(subscription);
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn stop_closes_listening_socket() {
        let dir = crate::testutil::test_dir("web-stop-listener");
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        cfg.ui_port = crate::util::free_tcp_port().unwrap() as i64;
        cfg.sync_port = crate::util::free_tcp_port().unwrap() as i64;
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let web = WebUI::start(Arc::clone(&host)).unwrap();
        let port = web.port() as u16;
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
            "启动后端口应可连接"
        );
        web.stop();
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut closed = false;
        for _ in 0..40 {
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_err() {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(closed, "stop 后界面端口必须释放（监听 socket 已关闭）");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_header_must_be_exact_loopback_host() {
        assert!(host_header_allowed("127.0.0.1:8787"));
        assert!(host_header_allowed("localhost:8787"));
        assert!(host_header_allowed("[::1]:8787"));
        assert!(host_header_allowed("127.0.0.1"));
        // 前缀看似回环、实际是外部域名的 Host 必须拒绝。
        assert!(!host_header_allowed("127.0.0.1.evil.com"));
        assert!(!host_header_allowed("localhost.evil.com:8787"));
        assert!(!host_header_allowed("[::1].evil.com:8787"));
        assert!(!host_header_allowed("127.0.0.1:abc"));
        assert!(!host_header_allowed(""));
    }

    #[test]
    fn origin_must_match_loopback_host_and_port() {
        assert!(origin_allowed("http://127.0.0.1:8787", "127.0.0.1:8787"));
        assert!(origin_allowed("http://localhost:8787", "localhost:8787"));
        assert!(origin_allowed("http://[::1]:8787", "[::1]:8787"));
        // 外部域名伪装、其它本机端口、非 http 来源都不允许。
        assert!(!origin_allowed("http://127.0.0.1.evil.com:8787", "127.0.0.1:8787"));
        assert!(!origin_allowed("http://localhost.evil.com", "localhost:8787"));
        assert!(!origin_allowed("http://127.0.0.1:9999", "127.0.0.1:8787"));
        assert!(!origin_allowed("https://127.0.0.1:8787", "127.0.0.1:8787"));
        assert!(!origin_allowed("null", "127.0.0.1:8787"));
    }

    #[test]
    fn header_validator_blocks_oversize_smuggling_and_upgrade() {
        let ok = b"POST /api/sync?x=1 HTTP/1.1\r\nHost: 127.0.0.1:8787\r\nConnection: keep-alive\r\nContent-Length: 12\r\n\r\n";
        let (bytes, len, expects_continue) = validate_and_rewrite_headers(ok).expect("合法请求应通过");
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(len, 12);
        assert!(!expects_continue);
        assert!(text.contains("Connection: close\r\n"));
        assert!(!text.contains("keep-alive"));
        assert!(text.contains("Host: 127.0.0.1:8787\r\n"));

        assert_eq!(
            validate_and_rewrite_headers(b"GET / HTTP/1.1\r\nContent-Length: 100000000000\r\n\r\n")
                .unwrap_err()
                .0,
            413
        );
        assert_eq!(
            validate_and_rewrite_headers(
                b"POST / HTTP/1.1\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n"
            )
            .unwrap_err()
            .0,
            400
        );
        assert_eq!(
            validate_and_rewrite_headers(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap_err()
                .0,
            501
        );
        assert_eq!(
            validate_and_rewrite_headers(b"GET / HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
                .unwrap_err()
                .0,
            400
        );
        assert_eq!(
            validate_and_rewrite_headers(b"POST http://evil.example/x HTTP/1.1\r\n\r\n")
                .unwrap_err()
                .0,
            400
        );
    }

    fn read_http_until(stream: &mut std::net::TcpStream, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while Instant::now() < deadline {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&out).into_owned();
                    if text.contains(needle) {
                        return text;
                    }
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    continue
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn ureq_status(res: std::result::Result<ureq::Response, ureq::Error>) -> u16 {
        match res {
            Ok(r) => r.status(),
            Err(ureq::Error::Status(code, _)) => code,
            Err(e) => panic!("请求发生连接错误：{e}"),
        }
    }

    #[test]
    fn http_guard_blocks_giant_bodies_and_preserves_auth_and_sse() {
        let dir = crate::testutil::test_dir("web-guard-e2e");
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        let token = cfg.ui_token.clone();
        cfg.ui_port = crate::util::free_tcp_port().unwrap() as i64;
        cfg.sync_port = crate::util::free_tcp_port().unwrap() as i64;
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let web = WebUI::start(Arc::clone(&host)).unwrap();
        let port = web.port() as u16;
        let base = format!("http://127.0.0.1:{port}");
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();
        // 1) /api/hello 正常且带 pid；鉴权 401 / 200 正常。
        let hello: Value = agent
            .get(&format!("{base}/api/hello"))
            .call()
            .expect("hello 应成功")
            .into_json()
            .unwrap();
        assert_eq!(hello["app"], "LanSync");
        assert!(hello["pid"].as_u64().unwrap_or(0) > 0);
        assert_eq!(ureq_status(agent.get(&format!("{base}/api/state")).call()), 401);
        assert_eq!(
            ureq_status(agent.get(&format!("{base}/api/state?t={token}")).call()),
            200
        );
        // 连续多轮非 keep-alive 401/200（防 Winsock 关连接发 RST 冲掉响应的回归）。
        for _ in 0..20 {
            assert_eq!(
                ureq_status(
                    agent
                        .get(&format!("{base}/api/state"))
                        .set("Connection", "close")
                        .call()
                ),
                401
            );
            assert_eq!(
                ureq_status(
                    agent
                        .get(&format!("{base}/api/state?t={token}"))
                        .set("Connection", "close")
                        .call()
                ),
                200
            );
        }
        // 2) 100GB Content-Length 不发 body：防护层立即 413 拒绝并断开，绝不进入 tiny_http 分配。
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        write!(
            s,
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 100000000000\r\n\r\n"
        )
        .unwrap();
        s.flush().unwrap();
        let resp = read_http_until(&mut s, "413", Duration::from_secs(5));
        assert!(resp.starts_with("HTTP/1.1 413"), "超大 Content-Length 应立即 413：{resp}");
        drop(s);
        // 3) 超长头部立即 431；进程不受影响仍正常响应。
        let mut big = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        big.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let pad = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(20_000)
        );
        big.write_all(pad.as_bytes()).unwrap();
        let resp = read_http_until(&mut big, "431", Duration::from_secs(5));
        assert!(resp.starts_with("HTTP/1.1 431"), "超长头部应立即 431：{resp}");
        drop(big);
        assert_eq!(ureq_status(agent.get(&format!("{base}/api/hello")).call()), 200);
        // 4) SSE 通过防护层先收到 hello，随后实时收到事件总线事件。
        let mut sse = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        sse.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        write!(
            sse,
            "GET /api/events?t={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n"
        )
        .unwrap();
        sse.flush().unwrap();
        let hello_sse = read_http_until(&mut sse, "event: hello", Duration::from_secs(5));
        assert!(hello_sse.contains("event: hello"), "SSE 应先收到 hello：{hello_sse}");
        host.bus.publish(json!({"type": "stats", "marker": "sse-live-ok"}));
        let live = read_http_until(&mut sse, "sse-live-ok", Duration::from_secs(5));
        assert!(live.contains("sse-live-ok"), "SSE 应实时收到后续事件：{live}");
        drop(sse);
        // 5) 停止后公开端口与内部连接全部释放。
        web.stop();
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
            "stop 后公开端口应关闭"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }


    fn start_guard_test_web(tag: &str) -> (std::path::PathBuf, Arc<Orchestrator>, Arc<WebUI>, u16, String) {
        let dir = crate::testutil::test_dir(tag);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        let token = cfg.ui_token.clone();
        cfg.ui_port = crate::util::free_tcp_port().unwrap() as i64;
        cfg.sync_port = crate::util::free_tcp_port().unwrap() as i64;
        cfg.save().unwrap();
        let host = Orchestrator::new(cfg, "test", false, Some(false), 5.0).unwrap();
        let web = WebUI::start(Arc::clone(&host)).unwrap();
        let port = web.port() as u16;
        (dir, host, web, port, token)
    }

    #[test]
    fn fix_sse_task_id_parses_only_task_frames() {
        let frame = b"event: task\ndata: {\"type\":\"task\",\"task\":{\"id\":\"t-1\",\"state\":\"done\"}}\n\n";
        assert_eq!(sse_task_id(frame).as_deref(), Some("t-1"));
        let other = b"event: folders\ndata: {\"type\":\"folders\",\"folders\":[]}\n\n";
        assert!(sse_task_id(other).is_none());
    }

    #[test]
    fn fix_guard_slow_drip_header_closes_within_deadline() {
        let (dir, host, web, port, _token) = start_guard_test_web("guard-slow-drip");
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(1200))).unwrap();
        s.write_all(b"POST /api/settings HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: ").unwrap();
        s.flush().unwrap();
        let t0 = Instant::now();
        let mut closed_at = None;
        let mut last_drip = 0u128;
        while t0.elapsed() < Duration::from_millis(12500) {
            let now_ms = t0.elapsed().as_millis();
            if now_ms < 12000 && now_ms.saturating_sub(last_drip) >= 200 {
                if s.write_all(b"x").is_err() {
                    closed_at = Some(t0.elapsed());
                    break;
                }
                let _ = s.flush();
                last_drip = now_ms;
            }
            let mut buf = [0u8; 64];
            match s.read(&mut buf) {
                Ok(0) => { closed_at = Some(t0.elapsed()); break; }
                Ok(_) => { closed_at = Some(t0.elapsed()); break; }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => { closed_at = Some(t0.elapsed()); break; }
            }
        }
        assert!(closed_at.is_some(), "慢滴头部在 10s 总期限后必须被服务端关闭，12.5s 仍未关闭说明期限失效");
        assert!(closed_at.unwrap() >= Duration::from_secs(9), "不应过早误杀，关闭时间 {:?}", closed_at);
        drop(s);
        web.stop();
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fix_guard_expect_100_continue_immediate_and_clean_final_response() {
        let (dir, host, web, port, token) = start_guard_test_web("guard-expect-100");
        let body = json!({"ignore_patterns": ["*.log"]}).to_string().into_bytes();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(
            s,
            "POST /api/settings?t={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\n\r\n",
            body.len()
        ).unwrap();
        s.flush().unwrap();
        let cont = read_http_until(&mut s, "\r\n\r\n", Duration::from_secs(2));
        assert!(cont.starts_with("HTTP/1.1 100 Continue"), "应立即收到 100 Continue：{cont}");
        assert!(!cont.to_lowercase().contains("connection:"), "100 响应不得带 Connection 字段：{cont}");
        s.write_all(&body).unwrap();
        s.flush().unwrap();
        let resp = read_http_until(&mut s, "\"ok\":true", Duration::from_secs(5));
        assert!(resp.starts_with("HTTP/1.1 200"), "补发 body 后应直接收到 200 而非夹杂 100：{resp}");
        let split = resp.find("\r\n\r\n").expect("响应应含头部结束空行");
        assert!(!resp[split..].contains("HTTP/1.1 200"), "响应 body 中不得再夹带原始 HTTP 头");
        let parsed: Value = serde_json::from_str(resp[split + 4..].trim()).expect("body 应为合法 JSON");
        assert_eq!(parsed["ok"], json!(true));
        drop(s);
        web.stop();
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fix_sse_quota_returns_429_and_releases_after_client_close() {
        let (dir, host, web, port, token) = start_guard_test_web("sse-quota-fix");
        let mut socks = Vec::new();
        for _ in 0..8 {
            let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(s, "GET /api/events?t={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n").unwrap();
            s.flush().unwrap();
            let h = read_http_until(&mut s, "event: hello", Duration::from_secs(5));
            assert!(h.contains("event: hello"), "前 8 个 SSE 均应建立：{h}");
            socks.push(s);
        }
        let mut s9 = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s9.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(s9, "GET /api/events?t={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n").unwrap();
        s9.flush().unwrap();
        let r9 = read_http_until(&mut s9, "\r\n", Duration::from_secs(3));
        assert!(r9.starts_with("HTTP/1.1 429"), "SSE 满配额应返回 429 而非 500，实际：{r9}");
        drop(s9);

        for s in &socks { let _ = s.shutdown(std::net::Shutdown::Both); }
        drop(socks);
        let t0 = Instant::now();
        let mut recovered = false;
        while t0.elapsed() < Duration::from_secs(6) {
            let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            c.set_read_timeout(Some(Duration::from_millis(700))).unwrap();
            write!(c, "GET /api/events?t={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n").unwrap();
            c.flush().unwrap();
            let head = read_http_until(&mut c, "\r\n\r\n", Duration::from_millis(800));
            if head.starts_with("HTTP/1.1 200") {
                recovered = true;
                break;
            }
            drop(c);
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(recovered, "客户端关闭全部旧 SSE 后 6 秒内必须恢复新的 200 SSE 连接");
        web.stop();
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

}

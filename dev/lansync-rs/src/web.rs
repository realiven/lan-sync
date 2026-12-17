//! 本地 HTTP 控制台：API + SSE + 静态资源 + 令牌鉴权。
//!
//! 路由、事件名与响应形状保持稳定，前端资源零改动。

use std::collections::HashMap;
use std::io::Read;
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

pub struct WebUI {
    /// 持有在 Mutex<Option> 里，stop() 时 take+drop 以触发 tiny_http::Server 的 Drop，
    /// 关闭内部 accept 线程与监听 socket（否则 stop 后端口仍保持 LISTENING）。
    server: Mutex<Option<Arc<Server>>>,
    port: i64,
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
    show_window: Arc<Mutex<Option<ShowWindow>>>,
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
            if port > 65535 {
                break;
            }
            // BUG-01 修正：界面端口回退绝不复用同步端口。
            if port == sync_port {
                continue;
            }
            let addr = format!("{bind}:{port}");
            match Server::http(&addr) {
                Ok(server) => {
                    listener = Some((server, port));
                    break;
                }
                Err(err) => last_error = err.to_string(),
            }
        }
        let Some((server, port)) = listener else {
            return Err(anyhow!("无法绑定界面端口: {last_error}"));
        };
        if port != base {
            crate::logging::warn(
                "lansync.web",
                &format!("界面端口 {base} 被占用，改用 {port}（不写回配置）"),
            );
        }
        let server = Arc::new(server);
        let stop = Arc::new(AtomicBool::new(false));
        let show_window: Arc<Mutex<Option<ShowWindow>>> = Arc::new(Mutex::new(None));
        let ui = Arc::new(Self {
            server: Mutex::new(Some(Arc::clone(&server))),
            port,
            stop: Arc::clone(&stop),
            handle: Mutex::new(None),
            show_window: Arc::clone(&show_window),
        });

        let loop_stop = Arc::clone(&stop);
        let loop_host = Arc::clone(&host);
        let loop_server = Arc::clone(&server);
        let active = Arc::new(AtomicUsize::new(0));
        let handle = std::thread::Builder::new()
            .name("lansync-http".into())
            .spawn(move || {
                while !loop_stop.load(Ordering::SeqCst) {
                    match loop_server.recv_timeout(Duration::from_millis(250)) {
                        Ok(Some(request)) => {
                            // 限制同时处理的请求线程数，防止本机脚本/浏览器循环请求打爆线程。
                            if active.fetch_add(1, Ordering::SeqCst) >= MAX_HTTP_CONNECTIONS {
                                active.fetch_sub(1, Ordering::SeqCst);
                                drop(request);
                                continue;
                            }
                            let host = Arc::clone(&loop_host);
                            let show = Arc::clone(&show_window);
                            let stop_for_conn = Arc::clone(&loop_stop);
                            let active_for_conn = Arc::clone(&active);
                            if std::thread::Builder::new()
                                .name("lansync-http-conn".into())
                                .spawn(move || {
                                    handle_request(host, show, stop_for_conn, request);
                                    active_for_conn.fetch_sub(1, Ordering::SeqCst);
                                })
                                .is_err()
                            {
                                active.fetch_sub(1, Ordering::SeqCst);
                            }
                        }
                        Ok(None) => continue,
                        Err(err) => {
                            if !loop_stop.load(Ordering::SeqCst) {
                                crate::logging::warn(
                                    "lansync.web",
                                    &format!("HTTP 接受请求失败: {err}"),
                                );
                            }
                            break;
                        }
                    }
                }
            })
            .ok();
        *ui.handle.lock().unwrap() = handle;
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
        let server = self.server.lock().unwrap().take();
        if let Some(server) = &server {
            server.unblock();
        }
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
        // 此时分发线程（及其 local Arc<Server>）已退出，drop 最后一个 Arc 会关闭监听 socket。
        drop(server);
    }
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

fn supplied_token(request: &Request, query: &HashMap<String, Vec<String>>) -> String {
    if let Some(value) = query.get("t").and_then(|values| values.first()) {
        if !value.is_empty() {
            return value.clone();
        }
    }
    if let Some(value) = header_value(request, "X-LanSync-Token") {
        if !value.is_empty() {
            return value;
        }
    }
    cookie_token(request).unwrap_or_default()
}

fn authenticated(host: &Orchestrator, request: &Request, query: &HashMap<String, Vec<String>>) -> bool {
    let supplied = supplied_token(request, query);
    if supplied.is_empty() {
        return false;
    }
    constant_time_eq(&supplied, &host.ui_token())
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
        .with_header(make_header("Cache-Control", "no-store"));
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
        let host_hdr = header_value(&request, "Host").unwrap_or_default().to_ascii_lowercase();
        let host_ok = host_hdr.starts_with("127.0.0.1")
            || host_hdr.starts_with("[::1]")
            || host_hdr == "localhost"
            || host_hdr.starts_with("localhost:");
        if !host_ok {
            respond_text(request, 421, "misdirected request", "text/plain; charset=utf-8");
            return;
        }
    }
    if let Some(origin) = header_value(&request, "Origin") {
        let origin_low = origin.to_ascii_lowercase();
        let same_origin = if loopback_bind {
            origin_low.starts_with("http://127.0.0.1")
                || origin_low.starts_with("http://localhost")
                || origin_low.starts_with("http://[::1]")
        } else {
            true
        };
        if !same_origin {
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
                "data_dir": crate::util::resolve_path(&host.data_dir()).to_string_lossy(),
            }),
            None,
        );
        return;
    }
    if !authenticated(&host, &request, &query) {
        respond_text(
            request,
            401,
            "<!doctype html><meta charset='utf-8'><title>LanSync</title>\
             <body style='font-family:system-ui;background:#0f1115;color:#e6e8ee;padding:40px'>\
             <h2>需要访问令牌</h2><p>请通过启动器打开的地址访问，或改为 \
             <code>http://127.0.0.1:端口/?t=你的令牌</code>。</p></body>",
            "text/html; charset=utf-8",
        );
        return;
    }

    let cookie = query
        .get("t")
        .and_then(|values| values.first())
        .filter(|value| !value.is_empty())
        .map(|token| format!("lansync_token={token}; Path=/; HttpOnly; SameSite=Strict"));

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
        let folder = query.get("folder_id").and_then(|v| v.first()).cloned();
        let rows = host
            .store
            .list_conflicts(folder.as_deref(), 100)
            .map(|rows| serde_json::to_value(rows).unwrap_or(Value::Array(Vec::new())))
            .unwrap_or(Value::Array(Vec::new()));
        respond_json(request, 200, &json!({"ok": true, "conflicts": rows}), cookie.as_deref());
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
        let ids: Vec<String> = ids
            .iter()
            .map(|v| v.as_str().unwrap_or("").to_string())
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
            host.sync_now(Some(folder_id));
            respond_json(request, 200, &json!({"ok": true}), cookie.as_deref());
            return;
        }
    }

    if method == Method::Post && path == "/api/update/check" {
        let info = host.check_update(true);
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
        if let Some(ids) = body.get("ids").and_then(|v| v.as_array()) {
            for id in ids {
                if let Some(id) = id.as_i64() {
                    host.resolve_conflict(id);
                }
            }
        } else if let Some(id) = body.get("id").and_then(|v| v.as_i64()) {
            host.resolve_conflict(id);
        }
        respond_json(request, 200, &json!({"ok": true}), cookie.as_deref());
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
        let entry = query.get("entry").and_then(|v| v.first()).cloned().unwrap_or_default();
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

    respond_json(
        request,
        404,
        &json!({"ok": false, "error": "not found"}),
        cookie.as_deref(),
    );
}

fn serve_events(host: Arc<Orchestrator>, stop: Arc<AtomicBool>, request: Request) {
    use std::io::Write;

    // tiny_http 会等正文结束才 flush 响应头，SSE 必须直接接管连接。
    let mut writer = request.into_writer();
    let headers = "HTTP/1.1 200 OK\r\n\
        Content-Type: text/event-stream; charset=utf-8\r\n\
        Cache-Control: no-cache\r\n\
        Connection: close\r\n\
        X-Accel-Buffering: no\r\n\
        \r\n";
    if writer.write_all(headers.as_bytes()).is_err() {
        return;
    }
    let _ = writer.write_all(b"event: hello\ndata: {}\n\n");
    if writer.flush().is_err() {
        return;
    }

    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(800);
    let bus = Arc::clone(&host.bus);
    let subscription = bus.subscribe(Arc::new(move |event: Value| {
        let kind = event
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("message");
        let data = serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_string());
        let _ = tx.try_send(format!("event: {kind}\ndata: {data}\n\n").into_bytes());
    }));
    let mut last_ping = Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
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
                if last_ping.elapsed() < Duration::from_secs(15) {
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
        assert!(closed, "stop() 后监听 socket 必须关闭");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

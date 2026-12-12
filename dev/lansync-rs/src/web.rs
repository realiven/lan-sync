//! 本地 HTTP 控制台：API + SSE + 静态资源 + 令牌鉴权。
//!
//! 路由、事件名与响应形状与 Python 版保持一致，前端资源零改动。

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::assets;
use crate::orchestrator::Orchestrator;
use crate::protocol::constant_time_eq;

type ShowWindow = Arc<dyn Fn() + Send + Sync>;

pub struct WebUI {
    host: Arc<Orchestrator>,
    server: Arc<Server>,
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
            host: Arc::clone(&host),
            server: Arc::clone(&server),
            port,
            stop: Arc::clone(&stop),
            handle: Mutex::new(None),
            show_window: Arc::clone(&show_window),
        });

        let loop_stop = Arc::clone(&stop);
        let loop_host = Arc::clone(&host);
        let loop_server = Arc::clone(&server);
        let handle = std::thread::Builder::new()
            .name("lansync-http".into())
            .spawn(move || {
                while !loop_stop.load(Ordering::SeqCst) {
                    match loop_server.recv_timeout(Duration::from_millis(250)) {
                        Ok(Some(request)) => {
                            let host = Arc::clone(&loop_host);
                            let show = Arc::clone(&show_window);
                            std::thread::Builder::new()
                                .name("lansync-http-conn".into())
                                .spawn(move || handle_request(host, show, request))
                                .ok();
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
        self.server.unblock();
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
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
    mut request: Request,
) {
    let method = request.method().clone();
    let raw_url = request.url().to_string();
    let ParsedUrl { path, query } = parse_url(&raw_url);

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
    if method == Method::Get && path.starts_with("/static/") {
        let name = path.trim_start_matches("/static/");
        let (body, content_type) = match name {
            "index.html" => (assets::INDEX_HTML.as_bytes().to_vec(), "text/html; charset=utf-8"),
            "app.js" => (
                assets::APP_JS.as_bytes().to_vec(),
                "application/javascript; charset=utf-8",
            ),
            "style.css" => (assets::STYLE_CSS.as_bytes().to_vec(), "text/css; charset=utf-8"),
            "logo.svg" => (assets::LOGO_SVG.as_bytes().to_vec(), "image/svg+xml"),
            _ => {
                respond_text(request, 404, "not found", "text/plain; charset=utf-8");
                return;
            }
        };
        respond_bytes(request, 200, body, content_type, "no-cache");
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

    if method == Method::Get && (path == "/" || path == "/index.html") {
        let response = Response::from_string(assets::INDEX_HTML)
            .with_status_code(StatusCode(200))
            .with_header(make_header("Content-Type", "text/html; charset=utf-8"))
            .with_header(make_header("Cache-Control", "no-store"));
        let mut response = response;
        if let Some(cookie) = &cookie {
            response.add_header(make_header("Set-Cookie", cookie));
        }
        let _ = request.respond(response);
        return;
    }

    if method == Method::Get && path == "/api/events" {
        serve_events(host, request);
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

    if method == Method::Post && path == "/api/folders/order" {
        let body = read_body(&mut request).unwrap_or(json!({}));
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
        let body = read_body(&mut request).unwrap_or(json!({}));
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
            let body = read_body(&mut request).unwrap_or(json!({}));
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
        match crate::shortcut::create() {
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
        let body = read_body(&mut request).unwrap_or(json!({}));
        let folder_id = body.get("folder_id").and_then(|v| v.as_str()).unwrap_or("");
        let relpath = body.get("relpath").and_then(|v| v.as_str());
        let ok = host.reveal(folder_id, relpath);
        respond_json(request, 200, &json!({"ok": ok}), cookie.as_deref());
        return;
    }
    if method == Method::Post && path == "/api/conflicts/resolve" {
        let body = read_body(&mut request).unwrap_or(json!({}));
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
        let body = read_body(&mut request).unwrap_or(json!({}));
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
    if method == Method::Post && path == "/api/peers" {
        let body = read_body(&mut request).unwrap_or(json!({}));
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

fn serve_events(host: Arc<Orchestrator>, request: Request) {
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
    loop {
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(data) => {
                if writer.write_all(&data).is_err() {
                    break;
                }
                if writer.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if writer.write_all(b": keepalive\n\n").is_err() {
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
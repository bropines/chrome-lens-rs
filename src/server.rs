//! Ultra-lean HTTP/1.1 daemon built directly on `tokio::net::TcpListener`.
//!
//! Avoids web framework overhead while remaining compatible with
//! `chrome-lens-py`'s HTTP endpoints, ShareX raw upload mode, CORS rules,
//! `X-Request-ID` propagation, and bearer-token authentication.

use std::collections::HashMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use chrome_lens_ocr::{LensClient, Page, ScanOptions};

use crate::runtime::{
    DEFAULT_SERVICE_PORT, DaemonInfo, constant_time_eq, is_loopback_host, now_unix_secs,
    remove_daemon_file, write_private_json,
};

pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 100;
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

const ALLOWED_RAW_CONTENT_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/bmp"];

/// Configuration for [`run_server`].
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub allowed_origins: Vec<String>,
    pub managed: Option<String>,
    pub idle_timeout_secs: Option<u64>,
    pub proxy: Option<String>,
    pub api_key: Option<String>,
    pub version: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: DEFAULT_SERVICE_PORT,
            token: None,
            allowed_origins: Vec::new(),
            managed: None,
            idle_timeout_secs: None,
            proxy: None,
            api_key: None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

struct AppState {
    config: ServerConfig,
    client: LensClient,
    start_instant: Instant,
    requests_served: AtomicU64,
    last_activity_ms: AtomicU64,
    shutdown: Notify,
    is_loopback_bind: bool,
    require_token: bool,
}

impl AppState {
    fn touch(&self) {
        let elapsed_ms = self.start_instant.elapsed().as_millis() as u64;
        self.last_activity_ms.store(elapsed_ms, Ordering::Relaxed);
    }

    fn uptime_secs(&self) -> f64 {
        self.start_instant.elapsed().as_secs_f64()
    }

    fn idle_secs(&self) -> f64 {
        let now_ms = self.start_instant.elapsed().as_millis() as u64;
        let last_ms = self.last_activity_ms.load(Ordering::Relaxed);
        now_ms.saturating_sub(last_ms) as f64 / 1000.0
    }
}

#[derive(Debug, Clone)]
struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Debug, Clone)]
struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
    extra_headers: Vec<(String, String)>,
}

impl HttpResponse {
    fn json<T: Serialize>(status: u16, reason: &'static str, value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8",
            body,
            extra_headers: Vec::new(),
        }
    }

    fn error_json(status: u16, reason: &'static str, message: impl Into<String>) -> Self {
        #[derive(Serialize)]
        struct ErrBody {
            error: String,
        }
        Self::json(
            status,
            reason,
            &ErrBody {
                error: message.into(),
            },
        )
    }

    fn text(status: u16, reason: &'static str, body: String) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: body.into_bytes(),
            extra_headers: Vec::new(),
        }
    }

    fn empty(status: u16, reason: &'static str) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: Vec::new(),
            extra_headers: Vec::new(),
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }
}

#[derive(Debug, Deserialize)]
struct OcrJsonRequest {
    image_b64: Option<String>,
    image: Option<String>,
    ocr_language: Option<String>,
    translate_to: Option<String>,
    translate_from: Option<String>,
    preserve_line_breaks: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct RegionBox {
    center_x: f32,
    center_y: f32,
    width: f32,
    height: f32,
}

#[derive(Debug, Deserialize)]
struct RegionJsonRequest {
    image_b64: Option<String>,
    image: Option<String>,
    region: RegionBox,
    ocr_language: Option<String>,
    translate_to: Option<String>,
    translate_from: Option<String>,
    preserve_line_breaks: Option<bool>,
}

#[derive(Debug, Serialize)]
struct RawJsonResponse {
    ocr_text: String,
    translated_text: Option<String>,
    detected_language: Option<String>,
    image_width: i32,
    image_height: i32,
}

#[derive(Debug, Serialize)]
struct PageJsonResponse {
    full_text: String,
    translated_text: Option<String>,
    detected_language: Option<String>,
    image_width: i32,
    image_height: i32,
    paragraphs: Vec<ParagraphJson>,
}

#[derive(Debug, Serialize)]
struct ParagraphJson {
    text: String,
    language: Option<String>,
    translation: Option<String>,
    lines: Vec<LineJson>,
}

#[derive(Debug, Serialize)]
struct LineJson {
    text: String,
    translation: Option<String>,
}

impl From<Page> for PageJsonResponse {
    fn from(page: Page) -> Self {
        let paragraphs = page
            .paragraphs
            .into_iter()
            .map(|p| ParagraphJson {
                text: p.text,
                language: p.language,
                translation: p.translation.map(|t| t.text),
                lines: p
                    .lines
                    .into_iter()
                    .map(|l| LineJson {
                        text: l.text,
                        translation: l.translation,
                    })
                    .collect(),
            })
            .collect();
        Self {
            full_text: page.full_text,
            translated_text: page.translation,
            detected_language: page.language,
            image_width: page.image_width,
            image_height: page.image_height,
            paragraphs,
        }
    }
}

/// Start the HTTP/1.1 daemon and block until Ctrl+C, `/v1/shutdown`, or idle timeout.
pub async fn run_server(config: ServerConfig) -> Result<()> {
    let client = LensClient::new_with_proxy(config.api_key.clone(), config.proxy.as_deref())
        .context("initializing Lens HTTP client")?;

    let bind_addr = format_bind_addr(&config.host, config.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("binding TCP listener on {bind_addr}"))?;
    let local_addr: SocketAddr = listener.local_addr().context("reading local address")?;

    let is_loopback_bind = is_loopback_host(&config.host);
    let require_token = config.token.is_some() || !is_loopback_bind;
    let managed = config.managed.clone();
    let idle_timeout_secs = config.idle_timeout_secs;

    if let Some(ref mode) = managed {
        let info = DaemonInfo {
            version: config.version.clone(),
            pid: std::process::id(),
            transport: "tcp".to_owned(),
            address: local_addr.to_string(),
            token: config.token.clone().unwrap_or_default(),
            started_at: now_unix_secs(),
            managed: mode.clone(),
        };
        let path = crate::runtime::daemon_file();
        write_private_json(&path, &info)
            .with_context(|| format!("writing daemon state to {}", path.display()))?;
    }

    log::info!(
        "chrome-lens-rs server v{} listening on http://{local_addr}",
        config.version
    );

    let state = Arc::new(AppState {
        config,
        client,
        start_instant: Instant::now(),
        requests_served: AtomicU64::new(0),
        last_activity_ms: AtomicU64::new(0),
        shutdown: Notify::new(),
        is_loopback_bind,
        require_token,
    });

    let serve_result = run_accept_loop(listener, state, idle_timeout_secs).await;

    if managed.is_some() {
        remove_daemon_file();
    }

    serve_result
}

async fn run_accept_loop(
    listener: TcpListener,
    state: Arc<AppState>,
    idle_timeout_secs: Option<u64>,
) -> Result<()> {
    let mut idle_interval = tokio::time::interval(IDLE_CHECK_INTERVAL);
    idle_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            if let Err(err) = handle_connection(stream, st).await {
                                log::debug!("connection error: {err:#}");
                            }
                        });
                    }
                    Err(err) => {
                        log::warn!("accept error: {err}");
                    }
                }
            }
            _ = state.shutdown.notified() => {
                log::info!("shutdown requested; exiting cleanly");
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                log::info!("received Ctrl+C; exiting cleanly");
                break;
            }
            _ = idle_interval.tick(), if idle_timeout_secs.is_some() => {
                let limit = idle_timeout_secs.unwrap_or(u64::MAX) as f64;
                if state.idle_secs() >= limit {
                    log::info!("idle timeout ({limit:.0}s) reached; exiting cleanly");
                    break;
                }
            }
        }
    }

    Ok(())
}

fn format_bind_addr(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]:{port}")
    } else {
        format!("{trimmed}:{port}")
    }
}

async fn handle_connection(mut stream: TcpStream, state: Arc<AppState>) -> Result<()> {
    let _ = stream.set_nodelay(true);

    let parsed = tokio::time::timeout(READ_TIMEOUT, read_http_request(&mut stream)).await;
    let (req, req_id, origin_header) = match parsed {
        Ok(Ok((req, req_id, origin))) => (req, req_id, origin),
        Ok(Err(err_resp)) => {
            let req_id = generate_request_id();
            write_http_response(&mut stream, err_resp, &req_id, None).await?;
            return Ok(());
        }
        Err(_) => {
            let req_id = generate_request_id();
            let resp = HttpResponse::error_json(408, "Request Timeout", "request timed out");
            write_http_response(&mut stream, resp, &req_id, None).await?;
            return Ok(());
        }
    };

    state.touch();

    let allowed_origin = match check_origin(&origin_header, &state.config.allowed_origins) {
        Ok(allowed) => allowed,
        Err(resp) => {
            write_http_response(&mut stream, resp, &req_id, None).await?;
            return Ok(());
        }
    };

    let response = if req.method == "OPTIONS" {
        HttpResponse::empty(204, "No Content")
    } else {
        dispatch(req, &state).await
    };

    if response.status < 500 {
        state.requests_served.fetch_add(1, Ordering::Relaxed);
    }

    write_http_response(&mut stream, response, &req_id, allowed_origin.as_deref()).await?;
    Ok(())
}

async fn read_http_request(
    stream: &mut TcpStream,
) -> std::result::Result<(HttpRequest, String, Option<String>), HttpResponse> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_HEADER_LINE_BYTES * 8 {
            return Err(HttpResponse::error_json(
                431,
                "Request Header Fields Too Large",
                "request headers exceed size limit",
            ));
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| HttpResponse::error_json(400, "Bad Request", "failed reading request"))?;
        if n == 0 {
            return Err(HttpResponse::error_json(
                400,
                "Bad Request",
                "unexpected EOF while reading headers",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_bytes = &buf[..header_end];
    let leftover = buf[header_end + 4..].to_vec();

    let (method, path, query, headers) = parse_request_head(header_bytes)?;
    let req_id = resolve_request_id(headers.get("x-request-id").map(String::as_str));
    let origin = headers.get("origin").cloned();

    if headers.contains_key("transfer-encoding") {
        return Err(HttpResponse::error_json(
            400,
            "Bad Request",
            "Transfer-Encoding is not supported",
        ));
    }

    let content_length = match headers.get("content-length") {
        None => 0usize,
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .map_err(|_| HttpResponse::error_json(400, "Bad Request", "invalid Content-Length"))?,
    };

    if content_length > MAX_BODY_BYTES {
        return Err(HttpResponse::error_json(
            413,
            "Payload Too Large",
            format!("request body exceeds limit of {MAX_BODY_BYTES} bytes"),
        ));
    }

    let mut body = Vec::with_capacity(content_length);
    let take_now = leftover.len().min(content_length);
    body.extend_from_slice(&leftover[..take_now]);

    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(chunk.len());
        let n = stream.read(&mut chunk[..to_read]).await.map_err(|_| {
            HttpResponse::error_json(400, "Bad Request", "failed reading request body")
        })?;
        if n == 0 {
            return Err(HttpResponse::error_json(
                400,
                "Bad Request",
                "unexpected EOF while reading body",
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }

    Ok((
        HttpRequest {
            method,
            path,
            query,
            headers,
            body,
        },
        req_id,
        origin,
    ))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

type ParsedRequestHead = (
    String,
    String,
    HashMap<String, String>,
    HashMap<String, String>,
);

fn parse_request_head(raw: &[u8]) -> std::result::Result<ParsedRequestHead, HttpResponse> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| HttpResponse::error_json(400, "Bad Request", "headers must be valid UTF-8"))?;

    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpResponse::error_json(400, "Bad Request", "missing request line"))?;

    if request_line.len() > MAX_HEADER_LINE_BYTES {
        return Err(HttpResponse::error_json(
            431,
            "Request Header Fields Too Large",
            "request line too long",
        ));
    }

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpResponse::error_json(400, "Bad Request", "missing HTTP method"))?
        .to_ascii_uppercase();
    let target = parts
        .next()
        .ok_or_else(|| HttpResponse::error_json(400, "Bad Request", "missing request target"))?;
    let _version = parts
        .next()
        .ok_or_else(|| HttpResponse::error_json(400, "Bad Request", "missing HTTP version"))?;

    let (path, query_str) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q),
        None => (target.to_owned(), ""),
    };
    let query = parse_query(query_str);

    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.len() > MAX_HEADER_LINE_BYTES {
            return Err(HttpResponse::error_json(
                431,
                "Request Header Fields Too Large",
                "header line too long",
            ));
        }
        if headers.len() >= MAX_HEADERS {
            return Err(HttpResponse::error_json(
                431,
                "Request Header Fields Too Large",
                "too many headers",
            ));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| HttpResponse::error_json(400, "Bad Request", "malformed header line"))?;
        let key = name.trim().to_ascii_lowercase();
        let val = value.trim().to_owned();
        if key == "transfer-encoding" {
            headers.insert(key, val);
        } else {
            headers.entry(key).or_insert(val);
        }
    }

    Ok((method, path, query, headers))
}

fn parse_query(qs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if qs.is_empty() {
        return map;
    }
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(k);
        let val = percent_decode(v);
        map.insert(key, val);
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn generate_request_id() -> String {
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_valid_request_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn resolve_request_id(incoming: Option<&str>) -> String {
    match incoming {
        Some(id) if is_valid_request_id(id) => id.to_owned(),
        _ => generate_request_id(),
    }
}

fn check_origin(
    origin: &Option<String>,
    allowed: &[String],
) -> std::result::Result<Option<String>, HttpResponse> {
    let Some(origin_val) = origin else {
        return Ok(None);
    };
    if allowed.iter().any(|a| a == origin_val) {
        Ok(Some(origin_val.clone()))
    } else {
        Err(HttpResponse::error_json(
            403,
            "Forbidden",
            "origin not allowed",
        ))
    }
}

fn authorize(req: &HttpRequest, state: &AppState) -> std::result::Result<(), HttpResponse> {
    if !state.require_token {
        return Ok(());
    }
    let Some(expected) = state.config.token.as_deref() else {
        return Err(unauthorized_response());
    };
    if expected.is_empty() {
        return Err(unauthorized_response());
    }
    let Some(auth) = req.headers.get("authorization") else {
        return Err(unauthorized_response());
    };
    let Some(provided) = auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("bearer "))
    else {
        return Err(unauthorized_response());
    };
    if constant_time_eq(provided.trim().as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(unauthorized_response())
    }
}

fn unauthorized_response() -> HttpResponse {
    HttpResponse::error_json(401, "Unauthorized", "missing or invalid bearer token")
        .with_header("WWW-Authenticate", r#"Bearer realm="chrome-lens-py""#)
}

async fn dispatch(req: HttpRequest, state: &AppState) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") | ("GET", "/") => {
            #[derive(Serialize)]
            struct Health<'a> {
                status: &'a str,
                version: &'a str,
            }
            HttpResponse::json(
                200,
                "OK",
                &Health {
                    status: "ok",
                    version: &state.config.version,
                },
            )
        }
        ("GET", "/v1/version") => {
            #[derive(Serialize)]
            struct Version<'a> {
                version: &'a str,
                engine: &'a str,
                capabilities: [&'a str; 4],
            }
            HttpResponse::json(
                200,
                "OK",
                &Version {
                    version: &state.config.version,
                    engine: "chrome-lens-rs",
                    capabilities: ["ocr", "translate", "raw", "region"],
                },
            )
        }
        ("POST", "/v1/ocr/raw") => {
            if let Err(resp) = authorize(&req, state) {
                return resp;
            }
            handle_ocr_raw(req, state).await
        }
        ("POST", "/v1/ocr") => {
            if let Err(resp) = authorize(&req, state) {
                return resp;
            }
            handle_ocr_json(req, state).await
        }
        ("POST", "/v1/region") => {
            if let Err(resp) = authorize(&req, state) {
                return resp;
            }
            handle_ocr_region(req, state).await
        }
        ("GET", "/v1/status") => {
            if state.config.managed.is_none() {
                return HttpResponse::error_json(404, "Not Found", "not found");
            }
            if let Err(resp) = authorize(&req, state) {
                return resp;
            }
            #[derive(Serialize)]
            struct Status<'a> {
                pid: u32,
                uptime_secs: f64,
                requests_served: u64,
                version: &'a str,
                managed: &'a str,
            }
            HttpResponse::json(
                200,
                "OK",
                &Status {
                    pid: std::process::id(),
                    uptime_secs: state.uptime_secs(),
                    requests_served: state.requests_served.load(Ordering::Relaxed),
                    version: &state.config.version,
                    managed: state.config.managed.as_deref().unwrap_or(""),
                },
            )
        }
        ("POST", "/v1/shutdown") => {
            if state.config.managed.is_none() {
                return HttpResponse::error_json(404, "Not Found", "not found");
            }
            if let Err(resp) = authorize(&req, state) {
                return resp;
            }
            state.shutdown.notify_waiters();
            #[derive(Serialize)]
            struct Shutdown<'a> {
                status: &'a str,
            }
            HttpResponse::json(
                200,
                "OK",
                &Shutdown {
                    status: "shutting_down",
                },
            )
        }
        _ => HttpResponse::error_json(404, "Not Found", "not found"),
    }
}

fn content_type_essence(header: Option<&str>) -> &str {
    header.unwrap_or("").split(';').next().unwrap_or("").trim()
}

fn format_page_text(page: &Page, preserve_line_breaks: bool, use_translation: bool) -> String {
    let raw = if use_translation {
        page.translation.as_deref().unwrap_or(&page.full_text)
    } else {
        &page.full_text
    };
    if preserve_line_breaks {
        raw.to_owned()
    } else {
        raw.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

fn parse_bool_param(val: Option<&str>, default: bool) -> bool {
    match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") => false,
        _ => default,
    }
}

async fn handle_ocr_raw(req: HttpRequest, state: &AppState) -> HttpResponse {
    let ctype = content_type_essence(req.headers.get("content-type").map(String::as_str))
        .to_ascii_lowercase();
    if !ALLOWED_RAW_CONTENT_TYPES.contains(&ctype.as_str()) {
        return HttpResponse::error_json(
            415,
            "Unsupported Media Type",
            "expected image/png, image/jpeg, image/webp, or image/bmp",
        );
    }
    if req.body.is_empty() {
        return HttpResponse::error_json(400, "Bad Request", "empty image body");
    }

    let mut options = ScanOptions::default();
    if let Some(lang) = req.query.get("ocr_language").filter(|s| !s.is_empty()) {
        options.ocr_language = Some(lang.clone());
    }
    if let Some(to) = req.query.get("translate_to").filter(|s| !s.is_empty()) {
        options.target_language = Some(to.clone());
    }
    if let Some(from) = req.query.get("translate_from").filter(|s| !s.is_empty()) {
        options.source_language = Some(from.clone());
    }
    let preserve_line_breaks = parse_bool_param(
        req.query.get("preserve_line_breaks").map(String::as_str),
        true,
    );
    let format = req
        .query
        .get("format")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "text".to_owned());
    let has_translate = options.target_language.is_some();

    let page = match state.client.scan_bytes(&req.body, &options).await {
        Ok(page) => page,
        Err(err) => {
            log::error!("OCR raw error: {err:#}");
            return HttpResponse::error_json(502, "Bad Gateway", format!("{err:#}"));
        }
    };

    if format == "json" {
        HttpResponse::json(
            200,
            "OK",
            &RawJsonResponse {
                ocr_text: page.full_text,
                translated_text: page.translation,
                detected_language: page.language,
                image_width: page.image_width,
                image_height: page.image_height,
            },
        )
    } else {
        let out = format_page_text(&page, preserve_line_breaks, has_translate);
        HttpResponse::text(200, "OK", out)
    }
}

async fn handle_ocr_json(req: HttpRequest, state: &AppState) -> HttpResponse {
    let ctype = content_type_essence(req.headers.get("content-type").map(String::as_str))
        .to_ascii_lowercase();
    if ctype != "application/json" {
        return HttpResponse::error_json(
            415,
            "Unsupported Media Type",
            "expected application/json",
        );
    }

    let payload: OcrJsonRequest = match serde_json::from_slice(&req.body) {
        Ok(p) => p,
        Err(err) => {
            return HttpResponse::error_json(
                400,
                "Bad Request",
                format!("invalid JSON body: {err}"),
            );
        }
    };

    let mut options = ScanOptions::default();
    if let Some(lang) = payload.ocr_language.filter(|s| !s.is_empty()) {
        options.ocr_language = Some(lang);
    }
    if let Some(to) = payload.translate_to.filter(|s| !s.is_empty()) {
        options.target_language = Some(to);
    }
    if let Some(from) = payload.translate_from.filter(|s| !s.is_empty()) {
        options.source_language = Some(from);
    }
    let _preserve_line_breaks = payload.preserve_line_breaks.unwrap_or(true);

    let page_result = if let Some(b64) = payload.image_b64.filter(|s| !s.is_empty()) {
        let stripped = b64
            .split_once(',')
            .filter(|(prefix, _)| prefix.starts_with("data:") && prefix.ends_with(";base64"))
            .map(|(_, data)| data)
            .unwrap_or(&b64);
        match BASE64_STANDARD.decode(stripped.trim()) {
            Ok(bytes) => state.client.scan_bytes(&bytes, &options).await,
            Err(err) => {
                return HttpResponse::error_json(
                    400,
                    "Bad Request",
                    format!("invalid image_b64: {err}"),
                );
            }
        }
    } else if let Some(path) = payload.image.filter(|s| !s.is_empty()) {
        if !state.is_loopback_bind {
            return HttpResponse::error_json(
                403,
                "Forbidden",
                "local image paths are only allowed on loopback bindings",
            );
        }
        state.client.scan_path(&path, &options).await
    } else {
        return HttpResponse::error_json(400, "Bad Request", "provide either image_b64 or image");
    };

    match page_result {
        Ok(page) => HttpResponse::json(200, "OK", &PageJsonResponse::from(page)),
        Err(err) => {
            log::error!("OCR JSON error: {err:#}");
            HttpResponse::error_json(502, "Bad Gateway", format!("{err:#}"))
        }
    }
}

fn validate_region(region: &RegionBox) -> std::result::Result<(), &'static str> {
    if !region.center_x.is_finite()
        || !region.center_y.is_finite()
        || !region.width.is_finite()
        || !region.height.is_finite()
    {
        return Err("region values must be finite numbers");
    }
    if !(0.0..=1.0).contains(&region.center_x) || !(0.0..=1.0).contains(&region.center_y) {
        return Err("region center_x and center_y must be within 0..=1");
    }
    if !(0.0..=1.0).contains(&region.width)
        || !(0.0..=1.0).contains(&region.height)
        || region.width <= 0.0
        || region.height <= 0.0
    {
        return Err("region width and height must be greater than 0 and at most 1");
    }
    Ok(())
}

fn crop_image_to_region(
    bytes: &[u8],
    region: &RegionBox,
) -> std::result::Result<Vec<u8>, HttpResponse> {
    let img = image::load_from_memory(bytes).map_err(|err| {
        HttpResponse::error_json(400, "Bad Request", format!("invalid image: {err}"))
    })?;
    let (img_w, img_h) = (img.width(), img.height());
    if img_w == 0 || img_h == 0 {
        return Err(HttpResponse::error_json(
            400,
            "Bad Request",
            "image has zero dimensions",
        ));
    }

    let fw = img_w as f32;
    let fh = img_h as f32;
    let left = ((region.center_x - region.width * 0.5) * fw)
        .floor()
        .clamp(0.0, fw) as u32;
    let top = ((region.center_y - region.height * 0.5) * fh)
        .floor()
        .clamp(0.0, fh) as u32;
    let right = ((region.center_x + region.width * 0.5) * fw)
        .ceil()
        .clamp(0.0, fw) as u32;
    let bottom = ((region.center_y + region.height * 0.5) * fh)
        .ceil()
        .clamp(0.0, fh) as u32;

    if right <= left || bottom <= top {
        return Err(HttpResponse::error_json(
            400,
            "Bad Request",
            "cropped region is empty",
        ));
    }

    let cropped = img.crop_imm(left, top, right - left, bottom - top);
    let mut out = Vec::new();
    cropped
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|err| {
            HttpResponse::error_json(
                500,
                "Internal Server Error",
                format!("failed to encode cropped region: {err}"),
            )
        })?;
    Ok(out)
}

async fn handle_ocr_region(req: HttpRequest, state: &AppState) -> HttpResponse {
    let ctype = content_type_essence(req.headers.get("content-type").map(String::as_str))
        .to_ascii_lowercase();
    if ctype != "application/json" {
        return HttpResponse::error_json(
            415,
            "Unsupported Media Type",
            "expected application/json",
        );
    }

    let payload: RegionJsonRequest = match serde_json::from_slice(&req.body) {
        Ok(p) => p,
        Err(err) => {
            return HttpResponse::error_json(
                400,
                "Bad Request",
                format!("invalid JSON body: {err}"),
            );
        }
    };

    if let Err(msg) = validate_region(&payload.region) {
        return HttpResponse::error_json(400, "Bad Request", msg);
    }

    let mut options = ScanOptions::default();
    if let Some(lang) = payload.ocr_language.filter(|s| !s.is_empty()) {
        options.ocr_language = Some(lang);
    }
    if let Some(to) = payload.translate_to.filter(|s| !s.is_empty()) {
        options.target_language = Some(to);
    }
    if let Some(from) = payload.translate_from.filter(|s| !s.is_empty()) {
        options.source_language = Some(from);
    }
    let _preserve_line_breaks = payload.preserve_line_breaks.unwrap_or(true);

    let image_bytes = if let Some(b64) = payload.image_b64.filter(|s| !s.is_empty()) {
        let stripped = b64
            .split_once(',')
            .filter(|(prefix, _)| prefix.starts_with("data:") && prefix.ends_with(";base64"))
            .map(|(_, data)| data)
            .unwrap_or(&b64);
        match BASE64_STANDARD.decode(stripped.trim()) {
            Ok(bytes) => bytes,
            Err(err) => {
                return HttpResponse::error_json(
                    400,
                    "Bad Request",
                    format!("invalid image_b64: {err}"),
                );
            }
        }
    } else if let Some(path) = payload.image.filter(|s| !s.is_empty()) {
        if !state.is_loopback_bind {
            return HttpResponse::error_json(
                403,
                "Forbidden",
                "local image paths are only allowed on loopback bindings",
            );
        }
        match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                return HttpResponse::error_json(
                    400,
                    "Bad Request",
                    format!("failed to read image: {err}"),
                );
            }
        }
    } else {
        return HttpResponse::error_json(400, "Bad Request", "provide either image_b64 or image");
    };

    let cropped = match crop_image_to_region(&image_bytes, &payload.region) {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };

    match state.client.scan_bytes(&cropped, &options).await {
        Ok(page) => HttpResponse::json(200, "OK", &PageJsonResponse::from(page)),
        Err(err) => {
            log::error!("OCR region error: {err:#}");
            HttpResponse::error_json(502, "Bad Gateway", format!("{err:#}"))
        }
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    resp: HttpResponse,
    request_id: &str,
    allowed_origin: Option<&str>,
) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Request-ID: {}\r\nConnection: close\r\n",
        resp.status,
        resp.reason,
        resp.content_type,
        resp.body.len(),
        request_id
    );

    if let Some(origin) = allowed_origin {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\n\
             Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
             Access-Control-Allow-Headers: Authorization, Content-Type, X-Request-ID\r\n\
             Access-Control-Expose-Headers: X-Request-ID\r\n\
             Vary: Origin\r\n"
        ));
    }

    for (name, value) in &resp.extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");

    stream.write_all(head.as_bytes()).await?;
    if !resp.body.is_empty() {
        stream.write_all(&resp.body).await?;
    }
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn_test_server(mut config: ServerConfig) -> (SocketAddr, Arc<AppState>) {
        config.host = "127.0.0.1".to_owned();
        config.port = 0;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let is_loopback_bind = is_loopback_host(&config.host);
        let require_token = config.token.is_some() || !is_loopback_bind;
        let state = Arc::new(AppState {
            config,
            client: LensClient::new(None),
            start_instant: Instant::now(),
            requests_served: AtomicU64::new(0),
            last_activity_ms: AtomicU64::new(0),
            shutdown: Notify::new(),
            is_loopback_bind,
            require_token,
        });
        let loop_state = Arc::clone(&state);
        tokio::spawn(async move {
            let _ = run_accept_loop(listener, loop_state, None).await;
        });
        (addr, state)
    }

    async fn send_raw(addr: SocketAddr, req: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream.write_all(req.as_bytes()).await.expect("write");
        stream.flush().await.expect("flush");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read");
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn request_id_validation_rules() {
        assert!(is_valid_request_id("abc-123._:Z"));
        assert!(!is_valid_request_id(""));
        assert!(!is_valid_request_id("bad id with spaces"));
        assert!(!is_valid_request_id(&"a".repeat(65)));
        let generated = resolve_request_id(Some("invalid/id"));
        assert_eq!(generated.len(), 16);
        assert!(generated.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(resolve_request_id(Some("req-42")), "req-42");
    }

    #[test]
    fn parse_request_head_and_reject_transfer_encoding() {
        let raw = b"POST /v1/ocr/raw?translate_to=ru&format=json HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: image/png\r\nX-Request-ID: id-1\r\n";
        let (method, path, query, headers) = parse_request_head(raw).expect("parse");
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/ocr/raw");
        assert_eq!(query.get("translate_to").map(String::as_str), Some("ru"));
        assert_eq!(query.get("format").map(String::as_str), Some("json"));
        assert_eq!(
            headers.get("x-request-id").map(String::as_str),
            Some("id-1")
        );
    }

    #[tokio::test]
    async fn health_and_request_id_echo() {
        let (addr, state) = spawn_test_server(ServerConfig::default()).await;
        let resp = send_raw(
            addr,
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Request-ID: test-req-1\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(resp.contains("X-Request-ID: test-req-1\r\n"));
        assert!(resp.contains("\"status\":\"ok\""));
        state.shutdown.notify_waiters();
    }

    #[tokio::test]
    async fn origin_forbidden_when_not_allowed() {
        let (addr, state) = spawn_test_server(ServerConfig::default()).await;
        let resp = send_raw(
            addr,
            "OPTIONS /v1/ocr HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden\r\n"));
        assert!(resp.contains("X-Request-ID: "));
        state.shutdown.notify_waiters();
    }

    #[tokio::test]
    async fn bearer_auth_and_content_type_and_managed_routes() {
        let cfg = ServerConfig {
            token: Some("secret-token".to_owned()),
            managed: Some("service".to_owned()),
            ..Default::default()
        };
        let (addr, _state) = spawn_test_server(cfg).await;

        // 401 without bearer token
        let unauth = send_raw(addr, "GET /v1/status HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await;
        assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized\r\n"));
        assert!(unauth.contains("WWW-Authenticate: Bearer realm=\"chrome-lens-py\"\r\n"));

        // 415 with wrong content type
        let bad_ct = send_raw(
            addr,
            "POST /v1/ocr/raw HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nhi",
        )
        .await;
        assert!(bad_ct.starts_with("HTTP/1.1 415 Unsupported Media Type\r\n"));

        // 200 status with valid bearer token
        let status = send_raw(
            addr,
            "GET /v1/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token\r\n\r\n",
        )
        .await;
        assert!(status.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(status.contains("\"managed\":\"service\""));

        // 200 shutdown with valid bearer token
        let shutdown = send_raw(
            addr,
            "POST /v1/shutdown HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        assert!(shutdown.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(shutdown.contains("\"status\":\"shutting_down\""));
    }

    #[tokio::test]
    async fn transfer_encoding_rejected_with_400() {
        let (addr, state) = spawn_test_server(ServerConfig::default()).await;
        let resp = send_raw(
            addr,
            "POST /v1/ocr HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        state.shutdown.notify_waiters();
    }

    #[tokio::test]
    async fn region_endpoint_validation() {
        let cfg = ServerConfig {
            token: Some("secret-token".to_owned()),
            ..Default::default()
        };
        let (addr, state) = spawn_test_server(cfg).await;

        // 401 without valid bearer token
        let unauth = send_raw(
            addr,
            "POST /v1/region HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
        )
        .await;
        assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized\r\n"));

        // 415 with non-JSON content type
        let bad_ct = send_raw(
            addr,
            "POST /v1/region HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nhi",
        )
        .await;
        assert!(bad_ct.starts_with("HTTP/1.1 415 Unsupported Media Type\r\n"));

        // 400 when region field is missing
        let missing = r#"{"image_b64":"AAAA"}"#;
        let missing_req = format!(
            "POST /v1/region HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{missing}",
            missing.len()
        );
        let missing_resp = send_raw(addr, &missing_req).await;
        assert!(missing_resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // 400 when region has invalid dimensions
        let invalid_cases = [
            r#"{"image_b64":"AAAA","region":{"center_x":0.5,"center_y":0.5,"width":0.0,"height":0.5}}"#,
            r#"{"image_b64":"AAAA","region":{"center_x":0.5,"center_y":0.5,"width":0.5,"height":-0.2}}"#,
            r#"{"image_b64":"AAAA","region":{"center_x":1.5,"center_y":0.5,"width":0.5,"height":0.5}}"#,
            r#"{"image_b64":"AAAA","region":{"center_x":0.5,"center_y":0.5,"width":1.1,"height":0.5}}"#,
        ];
        for body in invalid_cases {
            let req = format!(
                "POST /v1/region HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let resp = send_raw(addr, &req).await;
            assert!(
                resp.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "expected 400 for body {body}, got {resp}"
            );
        }

        state.shutdown.notify_waiters();
    }
}

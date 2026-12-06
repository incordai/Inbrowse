use anyhow::Result;
use serde_json::{json, Value};
use std::sync::Arc;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::time::Duration;

use crate::{call_tool_rest, dispatch, tools_catalog, BrowserState};

/// Default loopback port for `inbrowse api` (aligns with Incord's local service
/// ports: `:9180` Inmem, `:9185` Insi, `:9186` Inagent, `:9187` Inbrowse).
pub const DEFAULT_API_PORT: u16 = 9187;

/// Hard cap on a single HTTP request body. The client-supplied `Content-Length`
/// is used to pre-size the read buffer; without a ceiling a request advertising
/// e.g. `Content-Length: 4294967296` makes the server allocate and zero-fill
/// that many bytes before reading any body — an unauthenticated OOM/DoS. One
/// MiB is far above any real JSON-RPC or REST tool call.
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BATCH_ITEMS: usize = 64;
const MAX_ID_BYTES: usize = 1024;
const MAX_CONNECTIONS: usize = 128;
const MAX_PENDING_REQUESTS: usize = 32;

/// Maximum time allowed to receive one complete HTTP request (request line,
/// headers, and body). The deadline is shared across all reads so a client
/// cannot keep the sequential server occupied by slowly dribbling data.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);

enum RequestBody {
    NotRead,
    MissingLength,
    InvalidLength,
    UnsupportedTransferEncoding,
    TooLarge,
    Read(Vec<u8>),
}

struct HttpRequest {
    method: String,
    path: String,
    accept_sse: bool,
    keep_alive: bool,
    origin: Option<String>,
    authorized: bool,
    content_type_is_json: bool,
    content_length: Option<usize>,
    body: RequestBody,
}

enum RequestRead {
    Closed,
    Invalid,
    Request(HttpRequest),
}

enum PendingOp {
    Mcp(Vec<u8>),
    Health,
    ToolsList,
    RestTool { tool: String, args: Value },
}

struct PendingRequest {
    op: PendingOp,
    reply: oneshot::Sender<(u16, Value)>,
}

/// Matched HTTP route.
#[derive(Debug, PartialEq, Eq)]
enum Route<'a> {
    Mcp,
    Health,
    ToolsList,
    GenericCall,
    ToolCall(&'a str),
}

fn split_path_query(raw_path: &str) -> (&str, Option<&str>) {
    match raw_path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_path, None),
    }
}

/// Map a normalized route path (without query string) to a known route.
fn match_route<'a>(method: &str, route_path: &'a str) -> Option<Route<'a>> {
    let trimmed = route_path.trim_end_matches('/');
    let path = if trimmed.is_empty() { "/" } else { trimmed };

    if path == "/mcp" {
        return Some(Route::Mcp);
    }
    if path == "/health" {
        return Some(Route::Health);
    }
    if path == "/v1/tools" {
        return Some(Route::ToolsList);
    }
    if path == "/v1/call" {
        return Some(Route::GenericCall);
    }
    if let Some(name) = path.strip_prefix("/v1/tools/") {
        if !name.is_empty() && !name.contains('/') {
            return matches!(method, "POST" | "OPTIONS").then_some(Route::ToolCall(name));
        }
        return None;
    }

    // REST shorthands over the exact same tool engine as `/v1/tools/{name}`.
    let tool = match (method, path) {
        ("POST" | "OPTIONS", "/v1/navigate") => "browser_navigate",
        ("GET" | "POST" | "OPTIONS", "/v1/snapshot") => "browser_snapshot",
        ("GET" | "POST" | "OPTIONS", "/v1/markdown") => "browser_markdown",
        ("GET" | "POST" | "OPTIONS", "/v1/links") => "browser_links",
        ("GET" | "POST" | "OPTIONS", "/v1/elements") => "browser_interactive_elements",
        ("POST" | "OPTIONS", "/v1/click") => "browser_click",
        ("POST" | "OPTIONS", "/v1/fill") => "browser_fill",
        ("POST" | "OPTIONS", "/v1/fill-form") => "browser_fill_form",
        ("GET" | "POST" | "OPTIONS", "/v1/forms") => "browser_detect_forms",
        ("POST" | "OPTIONS", "/v1/type") => "browser_type",
        ("POST" | "OPTIONS", "/v1/press-key") => "browser_press_key",
        ("POST" | "OPTIONS", "/v1/select") => "browser_select_option",
        ("POST" | "OPTIONS", "/v1/scroll") => "browser_scroll",
        ("POST" | "OPTIONS", "/v1/evaluate") => "browser_evaluate",
        ("POST" | "OPTIONS", "/v1/wait") => "browser_wait_for",
        ("POST" | "OPTIONS", "/v1/wait-text") => "browser_wait_for_text",
        ("POST" | "OPTIONS", "/v1/wait-function") => "browser_wait_for_function",
        ("POST" | "OPTIONS", "/v1/search") => "browser_search",
        ("POST" | "OPTIONS", "/v1/extract-dom") => "browser_extract",
        ("POST" | "OPTIONS", "/v1/back") => "browser_back",
        ("POST" | "OPTIONS", "/v1/forward") => "browser_forward",
        ("POST" | "OPTIONS", "/v1/reload") => "browser_reload",
        ("POST" | "OPTIONS", "/v1/close") => "browser_close",
        ("GET" | "OPTIONS", "/v1/network") => "browser_network_requests",
        ("GET" | "OPTIONS", "/v1/console") => "browser_console_messages",
        ("GET" | "OPTIONS", "/v1/tabs") => "browser_tab_list",
        ("POST", "/v1/tabs") => "browser_tab_new",
        ("POST" | "OPTIONS", "/v1/tabs/switch") => "browser_tab_switch",
        ("POST" | "OPTIONS", "/v1/tabs/close") => "browser_tab_close",
        ("GET" | "OPTIONS", "/v1/cookies") => "browser_get_cookies",
        ("POST", "/v1/cookies") => "browser_set_cookie",
        ("DELETE", "/v1/cookies") => "browser_clear_cookies",
        ("GET" | "OPTIONS", "/v1/storage") => "browser_storage_state",
        ("POST", "/v1/storage") => "browser_set_storage_state",
        ("POST" | "OPTIONS", "/v1/screenshot") => "browser_screenshot",
        ("POST" | "OPTIONS", "/v1/pdf") => "browser_pdf",
        ("POST" | "OPTIONS", "/v1/extract") => "document_extract",
        ("POST" | "OPTIONS", "/v1/social/search") => "social_search",
        ("POST" | "OPTIONS", "/v1/social/thread") => "social_thread",
        ("POST" | "OPTIONS", "/v1/ocr") => "image_ocr",
        ("POST" | "OPTIONS", "/v1/media") => "media_extract",
        _ => return None,
    };
    Some(Route::ToolCall(tool))
}

/// Whether a path exists under some HTTP method (used to return 405 Method Not
/// Allowed instead of 404 Not Found when a known path is called with the wrong
/// verb).
fn path_exists_any_method(route_path: &str) -> bool {
    ["GET", "POST", "DELETE"]
        .into_iter()
        .any(|m| match_route(m, route_path).is_some())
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
                    out.push(b'%');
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

/// Convert a URL query string into a JSON object for `GET` REST endpoints
/// (e.g. `GET /v1/markdown?max_chars=8000&selector=main`).
fn query_to_json_args(query: Option<&str>) -> Value {
    let mut map = serde_json::Map::new();
    let Some(query) = query else {
        return Value::Object(map);
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        };
        if k.is_empty() {
            continue;
        }
        let value = match k.as_str() {
            "max_chars" | "limit" | "timeout" | "days" | "comments" => v
                .parse::<u64>()
                .map(Value::from)
                .unwrap_or(Value::String(v)),
            "internal_only" | "include_links" | "full" | "interactive_only" => match v.as_str() {
                "true" | "1" => Value::Bool(true),
                "false" | "0" => Value::Bool(false),
                _ => Value::String(v),
            },
            _ => Value::String(v),
        };
        map.insert(k, value);
    }
    Value::Object(map)
}

fn token_from_env() -> Result<Option<String>> {
    let token = std::env::var("INBROWSE_API_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("INBROWSE_MCP_TOKEN")
                .ok()
                .filter(|value| !value.is_empty())
        });
    if token.as_ref().is_some_and(|value| value.len() < 32) {
        anyhow::bail!("INBROWSE_API_TOKEN / INBROWSE_MCP_TOKEN must be at least 32 bytes");
    }
    Ok(token)
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.bytes()
        .zip(right.bytes())
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

fn bearer_authorized(header: Option<&str>, expected: Option<&str>) -> bool {
    match expected {
        None => true,
        Some(expected) => header
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|provided| constant_time_eq(provided, expected)),
    }
}

async fn read_line_limited(
    reader: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
) -> Result<Option<String>> {
    let mut bytes = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            break;
        }
        let consumed = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if bytes.len() + consumed > limit {
            anyhow::bail!("HTTP line too long");
        }
        bytes.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if bytes.last() == Some(&b'\n') {
            break;
        }
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| anyhow::anyhow!("HTTP head is not UTF-8"))
}

async fn read_request(
    reader: &mut (impl AsyncBufRead + Unpin),
    allowed_origins: Option<&str>,
    auth_token: Option<&str>,
) -> Result<RequestRead> {
    let Some(request_line) = read_line_limited(reader, MAX_REQUEST_LINE_BYTES).await? else {
        return Ok(RequestRead::Closed);
    };
    let request_line = request_line.trim();
    if request_line.is_empty() {
        return Ok(RequestRead::Closed);
    }

    let parts: Vec<&str> = request_line.splitn(3, ' ').collect();
    if parts.len() < 3 {
        return Ok(RequestRead::Invalid);
    }
    let method = parts[0].to_string();
    let path = parts[1].to_string();

    let mut content_length: Option<usize> = None;
    let mut seen_content_length = false;
    let mut invalid_content_length = false;
    let mut too_large_content_length = false;
    let mut has_transfer_encoding = false;
    let mut accept_sse = false;
    let mut keep_alive = false;
    let mut origin: Option<String> = None;
    let mut authorization: Option<String> = None;
    let mut content_type_is_json = false;
    let mut header_bytes = 0usize;

    loop {
        let Some(line) = read_line_limited(reader, MAX_HEADER_LINE_BYTES).await? else {
            return Ok(RequestRead::Invalid);
        };
        header_bytes = header_bytes.saturating_add(line.len());
        if header_bytes > MAX_HEADER_BYTES {
            anyhow::bail!("HTTP headers too large");
        }
        let trimmed = line.trim_end_matches("\r\n").trim_end_matches('\n');
        if trimmed.is_empty() {
            break;
        }
        let lower = trimmed.to_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            let raw = v.trim();
            if seen_content_length || raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                invalid_content_length = true;
            } else {
                seen_content_length = true;
                match raw.parse::<u128>() {
                    Ok(len) if len > MAX_BODY_BYTES as u128 => too_large_content_length = true,
                    Ok(len) => content_length = Some(len as usize),
                    Err(_) => too_large_content_length = true,
                }
            }
        }
        if lower.starts_with("transfer-encoding:") {
            has_transfer_encoding = true;
        }
        if lower.starts_with("origin:") {
            if let Some(idx) = trimmed.find(':') {
                origin = Some(trimmed[idx + 1..].trim().to_string());
            }
        }
        if lower.starts_with("authorization:") {
            if let Some(idx) = trimmed.find(':') {
                authorization = Some(trimmed[idx + 1..].trim().to_string());
            }
        }
        if let Some(value) = lower.strip_prefix("content-type:") {
            content_type_is_json = value
                .split(';')
                .next()
                .is_some_and(|media_type| media_type.trim() == "application/json");
        }
        if lower.contains("text/event-stream") {
            accept_sse = true;
        }
        if lower.starts_with("connection:") && lower.contains("keep-alive") {
            keep_alive = true;
        }
    }

    let (route_path, _) = split_path_query(&path);
    let route = match_route(&method, route_path);
    let authorized = bearer_authorized(authorization.as_deref(), auth_token);
    let origin_ok = origin_allowed(origin.as_deref(), allowed_origins);

    // Only consume a body for a POST that can reach a valid MCP or REST route.
    // Invalid paths, forbidden origins, and unauthenticated requests keep early
    // rejection before reading or allocating any body.
    let body = if !origin_ok || !authorized || route.is_none() {
        RequestBody::NotRead
    } else if has_transfer_encoding {
        RequestBody::UnsupportedTransferEncoding
    } else if invalid_content_length {
        RequestBody::InvalidLength
    } else if too_large_content_length {
        RequestBody::TooLarge
    } else if method == "POST" {
        match route {
            Some(Route::Mcp) if content_type_is_json => match content_length {
                None => RequestBody::MissingLength,
                Some(len) if len > MAX_BODY_BYTES => RequestBody::TooLarge,
                Some(len) => {
                    let mut body = vec![0u8; len];
                    reader.read_exact(&mut body).await?;
                    RequestBody::Read(body)
                }
            },
            Some(Route::GenericCall | Route::ToolCall(_)) => match content_length {
                None | Some(0) => RequestBody::Read(Vec::new()),
                Some(len) if len > MAX_BODY_BYTES => RequestBody::TooLarge,
                Some(len) if content_type_is_json => {
                    let mut body = vec![0u8; len];
                    reader.read_exact(&mut body).await?;
                    RequestBody::Read(body)
                }
                Some(_) => RequestBody::NotRead,
            },
            _ => RequestBody::NotRead,
        }
    } else {
        RequestBody::NotRead
    };

    Ok(RequestRead::Request(HttpRequest {
        method,
        path,
        accept_sse,
        keep_alive,
        origin,
        authorized,
        content_type_is_json,
        content_length,
        body,
    }))
}

async fn read_request_with_timeout(
    reader: &mut (impl AsyncBufRead + Unpin),
    allowed_origins: Option<&str>,
    auth_token: Option<&str>,
    timeout: Duration,
) -> Result<RequestRead> {
    tokio::time::timeout(timeout, read_request(reader, allowed_origins, auth_token))
        .await
        .map_err(|_| anyhow::anyhow!("request read timed out"))?
}

/// Origin allowlist for browser callers, read from `INBROWSE_API_ALLOWED_ORIGINS`
/// (falling back to `INBROWSE_MCP_ALLOWED_ORIGINS`, comma-separated).
/// Unset/empty refuses browser callers; native clients do not send Origin and
/// remain unaffected.
fn allowed_origins_env() -> Option<String> {
    std::env::var("INBROWSE_API_ALLOWED_ORIGINS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("INBROWSE_MCP_ALLOWED_ORIGINS")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
}

/// Whether a request's `Origin` is permitted. A request with no `Origin`
/// (native, non-browser HTTP/MCP clients) is always allowed — the same-origin
/// policy only constrains browser callers. When an allowlist is configured, a
/// browser `Origin` must match one of its entries (case-insensitive); this
/// stops a malicious local web page from driving the loopback port.
fn origin_allowed(origin: Option<&str>, allowlist: Option<&str>) -> bool {
    match origin {
        None => true,
        Some(o) => match allowlist {
            None => false,
            Some(list) => {
                let o = o.trim();
                list.split(',')
                    .map(str::trim)
                    .any(|a| !a.is_empty() && a.eq_ignore_ascii_case(o))
            }
        },
    }
}

/// CORS response for an already-authorized browser caller. A wildcard is never
/// emitted for this privileged endpoint.
fn cors_header(origin: Option<&str>, allowlist: Option<&str>) -> String {
    match (origin, allowlist) {
        (Some(origin), Some(_)) => {
            format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n")
        }
        _ => String::new(),
    }
}

/// HTTP server serving both the native REST API (`GET /health`, `GET /v1/tools`,
/// `POST /v1/tools/{name}`, `POST /v1/call`, and `/v1/...` shorthand endpoints)
/// and MCP Streamable HTTP (`POST /mcp`).
///
/// Pages open and close for idleness as on stdio ([`crate::run`]).
/// `allow_file_access` lets page tools open `file://` URLs, so any client that
/// can reach the server can read this machine's files: enable it only on a
/// trusted network.
pub async fn run(
    host: String,
    port: u16,
    proxy: Option<String>,
    user_agent: Option<String>,
    stealth: bool,
    idle_close: Option<std::time::Duration>,
    allow_file_access: bool,
) -> Result<()> {
    let addr: std::net::SocketAddr = format!("{}:{}", host, port).parse()?;
    let auth_token = token_from_env()?;
    if !addr.ip().is_loopback() && auth_token.is_none() {
        anyhow::bail!(
            "refusing to expose HTTP API / MCP without authentication; set INBROWSE_API_TOKEN (or INBROWSE_MCP_TOKEN) to at least 32 bytes"
        );
    }
    let listener = TcpListener::bind(&addr).await?;
    tracing::info!(
        "Inbrowse HTTP server on http://{}:{} (REST API: /health, /v1/tools, /v1/call; MCP: /mcp)",
        host,
        port
    );
    if auth_token.is_some() {
        tracing::info!("HTTP bearer authentication enabled");
    }

    let mut state = BrowserState::with_file_access(proxy, user_agent, stealth, allow_file_access);
    state.idle_close = idle_close;
    let allowed_origins = Arc::new(allowed_origins_env());
    let auth_token = Arc::new(auth_token);
    let connection_slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let (request_tx, mut request_rx) = mpsc::channel::<PendingRequest>(MAX_PENDING_REQUESTS);
    let mut runtime_pump_armed = false;

    loop {
        let idle_deadline = state.idle_deadline();
        tokio::select! {
            () = tokio::time::sleep_until(idle_deadline.unwrap_or_else(tokio::time::Instant::now)), if idle_deadline.is_some() => {
                state.close_idle_tabs();
                runtime_pump_armed = false;
            }
            accepted = listener.accept() => {
                let (stream, peer) = accepted?;
                let Ok(permit) = connection_slots.clone().try_acquire_owned() else {
                    tracing::warn!("refusing HTTP connection: connection limit reached");
                    continue;
                };
                tracing::debug!("HTTP connection from {}", peer);
                let request_tx = request_tx.clone();
                let allowed_origins = allowed_origins.clone();
                let auth_token = auth_token.clone();
                tokio::spawn(async move {
                    let result = handle_connection(
                        stream,
                        request_tx,
                        allowed_origins.as_deref().as_deref(),
                        auth_token.as_deref().as_deref(),
                    ).await;
                    drop(permit);
                    if let Err(error) = result {
                        tracing::debug!("connection closed: {}", error);
                    }
                });
            }
            Some(request) = request_rx.recv() => {
                let (status, response) = match request.op {
                    PendingOp::Mcp(body) => {
                        let resp = process_body(&body, &mut state).await;
                        runtime_pump_armed = state.has_active_page_runtime();
                        (200, resp)
                    }
                    PendingOp::Health => (200, state.health_snapshot()),
                    PendingOp::ToolsList => {
                        let tools = tools_catalog();
                        (200, json!({
                            "ok": true,
                            "count": tools.len(),
                            "tools": tools,
                        }))
                    }
                    PendingOp::RestTool { tool, args } => {
                        let res = call_tool_rest(&tool, &args, &mut state).await;
                        runtime_pump_armed = state.has_active_page_runtime();
                        res
                    }
                };
                let _ = request.reply.send((status, response));
            }
            // Disabled select branches still construct their futures; do not create a page there.
            pump_result = async { state.page_mut().run_autonomous_event_loop_turn().await }, if runtime_pump_armed => {
                let pump_result = match pump_result {
                    Ok(reached_idle) => state.finish_active_page_turn(reached_idle).await,
                    Err(error) => Err(error),
                };
                match pump_result {
                    Ok(reached_idle) => runtime_pump_armed = !reached_idle,
                    Err(error) => {
                        runtime_pump_armed = false;
                        tracing::warn!("HTTP page task failed: {error}");
                    }
                }
            }
        }
    }
}

async fn send_op(request_tx: &mpsc::Sender<PendingRequest>, op: PendingOp) -> Result<(u16, Value)> {
    let (reply, response) = oneshot::channel();
    request_tx
        .send(PendingRequest { op, reply })
        .await
        .map_err(|_| anyhow::anyhow!("Inbrowse dispatcher stopped"))?;
    response
        .await
        .map_err(|_| anyhow::anyhow!("Inbrowse dispatcher dropped response"))
}

fn parse_rest_json_object(bytes: &[u8]) -> std::result::Result<Value, &'static str> {
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    let val: Value = serde_json::from_slice(bytes).map_err(|_| "invalid JSON body")?;
    if !val.is_object() {
        return Err("request body must be a JSON object");
    }
    Ok(val)
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    request_tx: mpsc::Sender<PendingRequest>,
    allowed_origins: Option<&str>,
    auth_token: Option<&str>,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    loop {
        let request = match read_request_with_timeout(
            &mut reader,
            allowed_origins,
            auth_token,
            REQUEST_READ_TIMEOUT,
        )
        .await?
        {
            RequestRead::Closed | RequestRead::Invalid => break,
            RequestRead::Request(request) => request,
        };
        let HttpRequest {
            method,
            path,
            accept_sse,
            keep_alive,
            origin,
            authorized,
            content_type_is_json,
            content_length,
            body,
        } = request;

        let (route_path, query) = split_path_query(&path);

        // ── routing ──────────────────────────────────────────────────────────
        let Some(route) = match_route(&method, route_path) else {
            if path_exists_any_method(route_path) {
                respond(&mut writer, 405, b"{\"error\":\"method not allowed\"}").await?;
            } else {
                respond(&mut writer, 404, b"{\"error\":\"not found\"}").await?;
            }
            break;
        };

        // Origin gate: when INBROWSE_API_ALLOWED_ORIGINS /
        // INBROWSE_MCP_ALLOWED_ORIGINS is configured, a browser request from a
        // non-listed origin is refused before it can drive the browser session.
        if !origin_allowed(origin.as_deref(), allowed_origins) {
            respond(&mut writer, 403, b"{\"error\":\"origin not allowed\"}").await?;
            break;
        }
        if method != "OPTIONS" && !authorized {
            respond(&mut writer, 401, b"{\"error\":\"authentication required\"}").await?;
            break;
        }
        let cors = cors_header(origin.as_deref(), allowed_origins);

        if method == "OPTIONS" {
            let conn = if keep_alive { "keep-alive" } else { "close" };
            let hdr = format!(
                "HTTP/1.1 204 No Content\r\n\
                {cors}\
                Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\n\
                Access-Control-Allow-Headers: Content-Type, Authorization, mcp-protocol-version\r\n\
                Access-Control-Max-Age: 86400\r\n\
                Connection: {conn}\r\n\
                \r\n"
            );
            writer.write_all(hdr.as_bytes()).await?;
            if !keep_alive {
                break;
            }
            continue;
        }

        // Reject unsupported transfer framing or malformed/oversized Content-Length
        // before dispatching any route, and close the socket to avoid stream desync.
        match &body {
            RequestBody::UnsupportedTransferEncoding => {
                respond(
                    &mut writer,
                    501,
                    b"{\"error\":\"Transfer-Encoding is not supported; send Content-Length\"}",
                )
                .await?;
                break;
            }
            RequestBody::InvalidLength => {
                respond(&mut writer, 400, b"{\"error\":\"invalid Content-Length\"}").await?;
                break;
            }
            RequestBody::TooLarge => {
                respond(&mut writer, 413, b"{\"error\":\"payload too large\"}").await?;
                break;
            }
            _ => {}
        }

        match route {
            Route::Mcp => match method.as_str() {
                "GET" if accept_sse => {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\n\
                        Content-Type: text/event-stream\r\n\
                        Cache-Control: no-cache\r\n\
                        Connection: keep-alive\r\n\
                        {cors}\
                        \r\n"
                    );
                    writer.write_all(hdr.as_bytes()).await?;
                    tokio::spawn(async move {
                        loop {
                            tokio::time::sleep(tokio::time::Duration::from_secs(15)).await;
                            if writer.write_all(b": ping\n\n").await.is_err() {
                                break;
                            }
                            let _ = writer.flush().await;
                        }
                    });
                    return Ok(());
                }
                "POST" => {
                    if !content_type_is_json {
                        respond(
                            &mut writer,
                            415,
                            b"{\"error\":\"Content-Type must be application/json\"}",
                        )
                        .await?;
                        break;
                    }
                    let body = match body {
                        RequestBody::MissingLength => {
                            respond(&mut writer, 400, b"{\"error\":\"missing Content-Length\"}")
                                .await?;
                            break;
                        }
                        RequestBody::TooLarge => {
                            respond(&mut writer, 413, b"{\"error\":\"payload too large\"}").await?;
                            break;
                        }
                        RequestBody::Read(body) => body,
                        RequestBody::InvalidLength
                        | RequestBody::UnsupportedTransferEncoding
                        | RequestBody::NotRead => {
                            unreachable!("valid MCP POST body was not read")
                        }
                    };

                    let (status, response) = send_op(&request_tx, PendingOp::Mcp(body)).await?;
                    let bytes = serde_json::to_vec(&response)?;
                    respond_json_status(&mut writer, status, &bytes, &cors, keep_alive).await?;
                }
                _ => {
                    respond(&mut writer, 405, b"{\"error\":\"method not allowed\"}").await?;
                    break;
                }
            },

            Route::Health => {
                if method != "GET" {
                    respond(&mut writer, 405, b"{\"error\":\"method not allowed\"}").await?;
                    break;
                }
                let (status, response) = send_op(&request_tx, PendingOp::Health).await?;
                let bytes = serde_json::to_vec(&response)?;
                respond_json_status(&mut writer, status, &bytes, &cors, keep_alive).await?;
            }

            Route::ToolsList => {
                if method != "GET" {
                    respond(&mut writer, 405, b"{\"error\":\"method not allowed\"}").await?;
                    break;
                }
                let (status, response) = send_op(&request_tx, PendingOp::ToolsList).await?;
                let bytes = serde_json::to_vec(&response)?;
                respond_json_status(&mut writer, status, &bytes, &cors, keep_alive).await?;
            }

            Route::GenericCall => {
                if method != "POST" {
                    respond(&mut writer, 405, b"{\"error\":\"method not allowed\"}").await?;
                    break;
                }
                let raw_body = match body {
                    RequestBody::TooLarge => {
                        respond(&mut writer, 413, b"{\"error\":\"payload too large\"}").await?;
                        break;
                    }
                    RequestBody::Read(bytes) => bytes,
                    RequestBody::NotRead if content_length.unwrap_or(0) > 0 => {
                        respond(
                            &mut writer,
                            415,
                            b"{\"error\":\"Content-Type must be application/json\"}",
                        )
                        .await?;
                        break;
                    }
                    RequestBody::MissingLength
                    | RequestBody::InvalidLength
                    | RequestBody::UnsupportedTransferEncoding
                    | RequestBody::NotRead => Vec::new(),
                };
                let parsed = match parse_rest_json_object(&raw_body) {
                    Ok(v) => v,
                    Err(msg) => {
                        let err = serde_json::to_vec(&json!({"ok": false, "error": msg}))?;
                        respond_json_status(&mut writer, 400, &err, &cors, false).await?;
                        break;
                    }
                };
                let Some(tool_name) = parsed
                    .get("tool")
                    .or_else(|| parsed.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    let err = serde_json::to_vec(
                        &json!({"ok": false, "error": "missing required string field 'tool'"}),
                    )?;
                    respond_json_status(&mut writer, 400, &err, &cors, false).await?;
                    break;
                };
                let args = parsed
                    .get("arguments")
                    .or_else(|| parsed.get("args"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let (status, response) = send_op(
                    &request_tx,
                    PendingOp::RestTool {
                        tool: tool_name.to_string(),
                        args,
                    },
                )
                .await?;
                let bytes = serde_json::to_vec(&response)?;
                respond_json_status(&mut writer, status, &bytes, &cors, keep_alive).await?;
            }

            Route::ToolCall(tool_name) => {
                let args = match method.as_str() {
                    "GET" | "DELETE" => query_to_json_args(query),
                    "POST" => {
                        let raw_body = match body {
                            RequestBody::TooLarge => {
                                respond(&mut writer, 413, b"{\"error\":\"payload too large\"}")
                                    .await?;
                                break;
                            }
                            RequestBody::Read(bytes) => bytes,
                            RequestBody::NotRead if content_length.unwrap_or(0) > 0 => {
                                respond(
                                    &mut writer,
                                    415,
                                    b"{\"error\":\"Content-Type must be application/json\"}",
                                )
                                .await?;
                                break;
                            }
                            RequestBody::MissingLength
                            | RequestBody::InvalidLength
                            | RequestBody::UnsupportedTransferEncoding
                            | RequestBody::NotRead => Vec::new(),
                        };
                        match parse_rest_json_object(&raw_body) {
                            Ok(v) => v,
                            Err(msg) => {
                                let err = serde_json::to_vec(&json!({"ok": false, "error": msg}))?;
                                respond_json_status(&mut writer, 400, &err, &cors, false).await?;
                                break;
                            }
                        }
                    }
                    _ => {
                        respond(&mut writer, 405, b"{\"error\":\"method not allowed\"}").await?;
                        break;
                    }
                };
                let (status, response) = send_op(
                    &request_tx,
                    PendingOp::RestTool {
                        tool: tool_name.to_string(),
                        args,
                    },
                )
                .await?;
                let bytes = serde_json::to_vec(&response)?;
                respond_json_status(&mut writer, status, &bytes, &cors, keep_alive).await?;
            }
        }

        if !keep_alive {
            break;
        }
    }

    Ok(())
}

async fn process_body(body: &[u8], state: &mut BrowserState) -> Value {
    let msg: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            return json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}})
        }
    };

    if let Some(batch) = msg.as_array() {
        if batch.is_empty() || batch.len() > MAX_BATCH_ITEMS {
            return json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid Request"}});
        }
        let mut results = Vec::new();
        for item in batch {
            if let Some(r) = process_one(item, state).await {
                results.push(r);
            }
        }
        return Value::Array(results);
    }

    process_one(&msg, state).await.unwrap_or_else(
        || json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid Request"}}),
    )
}

async fn process_one(msg: &Value, state: &mut BrowserState) -> Option<Value> {
    let id = msg.get("id").cloned()?; // notifications have no id — return None
    if matches!(id, Value::Array(_) | Value::Object(_))
        || serde_json::to_vec(&id).map_or(true, |encoded| encoded.len() > MAX_ID_BYTES)
    {
        return Some(
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid Request"}}),
        );
    }
    if msg.get("jsonrpc").and_then(Value::as_str) != Some(crate::JSONRPC_VERSION) {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": crate::INVALID_REQUEST, "message": "Invalid Request: jsonrpc must be \"2.0\""}
        }));
    }
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").unwrap_or(&Value::Null);
    let resp = dispatch(method, id, params, state).await;
    Some(serde_json::to_value(resp).unwrap())
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "OK",
    }
}

async fn respond_json_status(
    writer: &mut (impl AsyncWriteExt + Unpin),
    status: u16,
    body: &[u8],
    cors: &str,
    keep_alive: bool,
) -> Result<()> {
    let status_text = status_reason(status);
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let hdr = format!(
        "HTTP/1.1 {status} {status_text}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         {cors}\
         Connection: {conn}\r\n\
         \r\n",
        body.len()
    );
    writer.write_all(hdr.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await?;
    Ok(())
}

async fn respond(
    writer: &mut (impl AsyncWriteExt + Unpin),
    status: u16,
    body: &[u8],
) -> Result<()> {
    let status_text = status_reason(status);
    let hdr = format!(
        "HTTP/1.1 {status} {status_text}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    writer.write_all(hdr.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod mcp_hardening_tests {
    use super::{
        bearer_authorized, cors_header, match_route, origin_allowed, parse_rest_json_object,
        path_exists_any_method, query_to_json_args, read_request_with_timeout, Route,
        MAX_BODY_BYTES, REQUEST_READ_TIMEOUT,
    };
    use serde_json::json;
    use tokio::io::{AsyncWriteExt, BufReader};
    use tokio::time::Duration;

    #[test]
    fn no_allowlist_refuses_browser_callers() {
        assert!(!origin_allowed(Some("https://evil.example"), None));
        assert!(!origin_allowed(Some("null"), None));
        assert!(origin_allowed(None, None));
        assert!(!cors_header(Some("https://evil.example"), None).contains('*'));
    }

    #[test]
    fn allowlist_matches_case_insensitively_and_rejects_others() {
        let list = Some("http://localhost:3000, https://app.example.com");
        assert!(origin_allowed(Some("http://localhost:3000"), list));
        assert!(origin_allowed(Some("https://APP.example.com"), list));
        assert!(!origin_allowed(Some("https://evil.example"), list));
        // A native client (no Origin header) is always allowed.
        assert!(origin_allowed(None, list));
    }

    #[test]
    fn body_cap_is_sane() {
        // Far above a real JSON-RPC tool call, far below an OOM-inducing value.
        assert!(MAX_BODY_BYTES >= 1 << 20);
        assert!(MAX_BODY_BYTES <= 64 << 20);
    }

    #[test]
    fn bearer_token_is_required_when_configured() {
        let token = "01234567890123456789012345678901";
        assert!(bearer_authorized(
            Some(&format!("Bearer {token}")),
            Some(token)
        ));
        assert!(!bearer_authorized(None, Some(token)));
        assert!(!bearer_authorized(Some("Bearer wrong"), Some(token)));
        assert!(bearer_authorized(None, None));
    }

    #[test]
    fn request_read_timeout_is_generous_but_bounded() {
        assert!(REQUEST_READ_TIMEOUT >= Duration::from_secs(10));
        assert!(REQUEST_READ_TIMEOUT <= Duration::from_secs(60));
    }

    #[test]
    fn rest_routes_resolve_cleanly() {
        assert_eq!(match_route("POST", "/mcp"), Some(Route::Mcp));
        assert_eq!(match_route("GET", "/health"), Some(Route::Health));
        assert_eq!(match_route("GET", "/v1/tools"), Some(Route::ToolsList));
        assert_eq!(match_route("POST", "/v1/call"), Some(Route::GenericCall));
        assert_eq!(
            match_route("POST", "/v1/tools/browser_navigate"),
            Some(Route::ToolCall("browser_navigate"))
        );
        assert_eq!(
            match_route("POST", "/v1/navigate"),
            Some(Route::ToolCall("browser_navigate"))
        );
        assert_eq!(
            match_route("GET", "/v1/tabs"),
            Some(Route::ToolCall("browser_tab_list"))
        );
        assert_eq!(
            match_route("POST", "/v1/tabs"),
            Some(Route::ToolCall("browser_tab_new"))
        );
        assert_eq!(
            match_route("DELETE", "/v1/cookies"),
            Some(Route::ToolCall("browser_clear_cookies"))
        );
        assert_eq!(
            match_route("POST", "/v1/extract"),
            Some(Route::ToolCall("document_extract"))
        );
        assert_eq!(
            match_route("POST", "/v1/social/search"),
            Some(Route::ToolCall("social_search"))
        );
        assert_eq!(match_route("POST", "/v1/tools/a/b"), None);
        assert_eq!(match_route("GET", "/v1/tools/browser_evaluate"), None);
        assert_eq!(match_route("DELETE", "/v1/tools/browser_navigate"), None);
        assert!(path_exists_any_method("/v1/tools/browser_evaluate"));
        assert_eq!(match_route("GET", "/unknown"), None);
    }

    #[test]
    fn query_string_parses_typed_args() {
        let args = query_to_json_args(Some(
            "max_chars=8000&internal_only=true&boilerplate=keep&url=https%3A%2F%2Fexample.com%2Fa+b",
        ));
        assert_eq!(
            args,
            json!({
                "max_chars": 8000,
                "internal_only": true,
                "boilerplate": "keep",
                "url": "https://example.com/a b"
            })
        );
    }

    #[test]
    fn rest_json_object_parser_accepts_empty_and_rejects_arrays() {
        assert_eq!(parse_rest_json_object(b"").unwrap(), json!({}));
        assert_eq!(
            parse_rest_json_object(br#"{"url":"https://example.com"}"#).unwrap(),
            json!({"url": "https://example.com"})
        );
        assert!(parse_rest_json_object(b"[]").is_err());
        assert!(parse_rest_json_object(b"{bad").is_err());
    }

    #[tokio::test]
    async fn stalled_request_line_hits_deadline() {
        let (_client, server) = tokio::io::duplex(64);
        let mut reader = BufReader::new(server);
        let err =
            match read_request_with_timeout(&mut reader, None, None, Duration::from_millis(20))
                .await
            {
                Err(err) => err,
                Ok(_) => panic!("stalled request line should time out"),
            };
        assert!(err.to_string().contains("timed out"));
    }

    #[tokio::test]
    async fn stalled_request_body_hits_deadline() {
        let (mut client, server) = tokio::io::duplex(256);
        client
            .write_all(
                b"POST /mcp HTTP/1.1\r\n\
                  Content-Length: 8\r\n\
                  Content-Type: application/json\r\n\
                  \r\n\
                  {}",
            )
            .await
            .unwrap();

        let mut reader = BufReader::new(server);
        let err =
            match read_request_with_timeout(&mut reader, None, None, Duration::from_millis(20))
                .await
            {
                Err(err) => err,
                Ok(_) => panic!("stalled request body should time out"),
            };
        assert!(err.to_string().contains("timed out"));
    }
}

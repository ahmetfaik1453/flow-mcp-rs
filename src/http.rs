use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout, Duration, Instant};

use crate::core::LocalCore;
use crate::platform::{
    captions_cache_dir, chmod_600, flow_home_dir, inside_dir, output_root, server_port, token_file,
    upload_dir,
};
use crate::util::{ct_eq, parse_query, query_param, random_hex};

const STUDIO_HTML: &str = include_str!("../studio/index.html");
const MAX_UPLOAD: usize = 200 * 1024 * 1024;
const MAX_API_BODY: usize = 1024 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const KEEP_ALIVE_IDLE_SECS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerRole {
    Owner,
    Client,
    None,
}

#[derive(Clone)]
pub enum CoreBackend {
    Local(Arc<LocalCore>),
    Remote(RemoteCore),
}

impl CoreBackend {
    pub async fn dispatch(&self, method: &str, args: Value) -> Result<Value, String> {
        match self {
            CoreBackend::Local(core) => core.dispatch(method, args).await,
            CoreBackend::Remote(remote) => remote.dispatch(method, args).await,
        }
    }
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("gif") => "image/gif",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("m4a") => "audio/mp4",
        _ => "application/octet-stream",
    }
}

fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

/// Single-syscall HTTP/1.1 JSON response writer (coalesces header + body).
async fn write_json(stream: &mut TcpStream, code: u16, data: &Value, keep_alive: bool) -> bool {
    let body = serde_json::to_vec(data).unwrap_or_else(|_| b"{}".to_vec());
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
        code,
        status_text(code),
        body.len(),
        conn
    );
    let mut packet = Vec::with_capacity(header.len() + body.len());
    packet.extend_from_slice(header.as_bytes());
    packet.extend_from_slice(&body);
    stream.write_all(&packet).await.is_ok()
}

/// Single-syscall HTTP/1.1 pre-rendered HTML writer (zero per-request allocation for body).
async fn write_html_bytes(stream: &mut TcpStream, html: &[u8], keep_alive: bool) -> bool {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
        html.len(),
        conn
    );
    let mut packet = Vec::with_capacity(header.len() + html.len());
    packet.extend_from_slice(header.as_bytes());
    packet.extend_from_slice(html);
    stream.write_all(&packet).await.is_ok()
}

async fn write_empty(stream: &mut TcpStream, code: u16, keep_alive: bool) -> bool {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: 0\r\nConnection: {}\r\n\r\n",
        code,
        status_text(code),
        conn
    );
    stream.write_all(header.as_bytes()).await.is_ok()
}

struct ParsedHeaders {
    method: String,
    target: String,
    http_version: String,
    headers: HashMap<String, String>,
}

async fn read_request_headers(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<Option<ParsedHeaders>, String> {
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err("Headers too large.".to_string());
        }
        let n = match timeout(Duration::from_secs(KEEP_ALIVE_IDLE_SECS), stream.read(&mut tmp)).await
        {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(format!("Read error: {}", e)),
            Err(_) => return Ok(None), // Idle keep-alive timeout
        };
        if n == 0 {
            return Ok(None); // Clean EOF between requests
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().ok_or("Empty request")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or("Missing method")?.to_string();
    let target = parts.next().ok_or("Missing target")?.to_string();
    let http_version = parts.next().unwrap_or("HTTP/1.1").to_string();

    let mut headers = HashMap::with_capacity(12);
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    buf.drain(..header_end + 4);
    Ok(Some(ParsedHeaders {
        method,
        target,
        http_version,
        headers,
    }))
}

fn wants_keep_alive(parsed: &ParsedHeaders) -> bool {
    if let Some(conn) = parsed.headers.get("connection") {
        let lower = conn.to_ascii_lowercase();
        if lower.contains("close") {
            return false;
        }
        if lower.contains("keep-alive") {
            return true;
        }
    }
    parsed.http_version == "HTTP/1.1"
}

async fn read_body_bytes(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    buf: &mut Vec<u8>,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);

    if is_chunked {
        let mut out = Vec::new();
        let mut tmp = [0u8; 8192];
        loop {
            let line_end = loop {
                if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                    break pos;
                }
                let n = stream
                    .read(&mut tmp)
                    .await
                    .map_err(|e| format!("Read error: {}", e))?;
                if n == 0 {
                    return Err("Unexpected EOF in chunked body.".to_string());
                }
                buf.extend_from_slice(&tmp[..n]);
            };
            let size_line = String::from_utf8_lossy(&buf[..line_end]);
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            let chunk_size = usize::from_str_radix(size_hex, 16)
                .map_err(|_| "Invalid chunk size.".to_string())?;
            buf.drain(..line_end + 2);
            if chunk_size == 0 {
                // Consume trailing CRLF if present
                if buf.len() >= 2 && &buf[..2] == b"\r\n" {
                    buf.drain(..2);
                }
                break;
            }
            if out.len() + chunk_size > limit {
                return Err("Body too large.".to_string());
            }
            while buf.len() < chunk_size + 2 {
                let n = stream
                    .read(&mut tmp)
                    .await
                    .map_err(|e| format!("Read error: {}", e))?;
                if n == 0 {
                    return Err("Unexpected EOF in chunk data.".to_string());
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            out.extend_from_slice(&buf[..chunk_size]);
            buf.drain(..chunk_size + 2);
        }
        return Ok(out);
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_length > limit {
        return Err("Body too large.".to_string());
    }
    let mut out = Vec::with_capacity(content_length);
    let take = buf.len().min(content_length);
    out.extend_from_slice(&buf[..take]);
    buf.drain(..take);

    let mut tmp = [0u8; 16384];
    while out.len() < content_length {
        let need = (content_length - out.len()).min(tmp.len());
        let n = stream
            .read(&mut tmp[..need])
            .await
            .map_err(|e| format!("Read error: {}", e))?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&tmp[..n]);
    }
    Ok(out)
}

async fn stream_body_to_file(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    buf: &mut Vec<u8>,
    dest: &Path,
    limit: usize,
) -> Result<(), String> {
    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if is_chunked {
        let data = read_body_bytes(stream, headers, buf, limit).await?;
        let mut f = File::create(dest)
            .await
            .map_err(|e| format!("Upload create error: {}", e))?;
        f.write_all(&data)
            .await
            .map_err(|e| format!("Upload write error: {}", e))?;
        f.flush()
            .await
            .map_err(|e| format!("Upload flush error: {}", e))?;
        return Ok(());
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_length > limit {
        return Err("Body too large.".to_string());
    }

    let mut f = File::create(dest)
        .await
        .map_err(|e| format!("Upload create error: {}", e))?;
    let mut written = 0usize;
    let take = buf.len().min(content_length);
    if take > 0 {
        f.write_all(&buf[..take])
            .await
            .map_err(|e| format!("Upload write error: {}", e))?;
        buf.drain(..take);
        written += take;
    }
    let mut tmp = vec![0u8; 65536];
    while written < content_length {
        let need = (content_length - written).min(tmp.len());
        let n = stream
            .read(&mut tmp[..need])
            .await
            .map_err(|e| format!("Upload read error: {}", e))?;
        if n == 0 {
            break;
        }
        f.write_all(&tmp[..n])
            .await
            .map_err(|e| format!("Upload write error: {}", e))?;
        written += n;
    }
    f.flush()
        .await
        .map_err(|e| format!("Upload flush error: {}", e))?;
    Ok(())
}

fn parse_range_header(range: &str, size: u64) -> Option<(u64, u64)> {
    let rest = range.strip_prefix("bytes=")?;
    let (s, e) = rest.split_once('-')?;
    if size == 0 {
        return None;
    }
    let start: u64 = if s.is_empty() { 0 } else { s.parse().ok()? };
    let end: u64 = if e.is_empty() {
        size - 1
    } else {
        e.parse::<u64>().ok()?.min(size - 1)
    };
    if start > end || start >= size {
        return None;
    }
    Some((start, end))
}

async fn send_media(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    file_str: &str,
    keep_alive: bool,
) -> bool {
    let file_path = PathBuf::from(file_str);
    let allowed = inside_dir(&file_path, &output_root())
        || inside_dir(&file_path, &upload_dir())
        || inside_dir(&file_path, &captions_cache_dir());
    if !allowed || !file_path.is_file() {
        return write_json(stream, 404, &json!({ "error": "Not found." }), keep_alive).await;
    }
    let meta = match tokio::fs::metadata(&file_path).await {
        Ok(m) => m,
        Err(_) => {
            return write_json(stream, 404, &json!({ "error": "Not found." }), keep_alive).await;
        }
    };
    let size = meta.len();
    let mime = mime_for_path(&file_path);
    let conn = if keep_alive { "keep-alive" } else { "close" };

    let mut file = match File::open(&file_path).await {
        Ok(f) => f,
        Err(_) => {
            return write_json(stream, 404, &json!({ "error": "Not found." }), keep_alive).await;
        }
    };

    let length = if let Some(range_val) = headers.get("range") {
        if let Some((start, end)) = parse_range_header(range_val, size) {
            let len = end - start + 1;
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
                mime, start, end, size, len, conn
            );
            if stream.write_all(hdr.as_bytes()).await.is_err() {
                return false;
            }
            if file.seek(SeekFrom::Start(start)).await.is_err() {
                return false;
            }
            len
        } else {
            let hdr = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: {}\r\n\r\n",
                size, conn
            );
            return stream.write_all(hdr.as_bytes()).await.is_ok();
        }
    } else {
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
            mime, size, conn
        );
        if stream.write_all(hdr.as_bytes()).await.is_err() {
            return false;
        }
        size
    };

    let mut remaining = length;
    let mut buf = vec![0u8; 65536];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        match file.read(&mut buf[..to_read]).await {
            Ok(0) => return false,
            Ok(n) => {
                if stream.write_all(&buf[..n]).await.is_err() {
                    return false;
                }
                remaining -= n as u64;
            }
            Err(_) => return false,
        }
    }
    true
}

fn sanitize_upload_name(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("upload");
    let mut out = String::with_capacity(base.len());
    let mut prev_us = false;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-' {
            out.push(ch);
            prev_us = false;
        } else if !prev_us {
            out.push('_');
            prev_us = true;
        }
    }
    if out.is_empty() {
        "upload".to_string()
    } else {
        out
    }
}

struct ServerState {
    core: Arc<LocalCore>,
    token: String,
    rendered_html: Vec<u8>,
    allowed_ip: String,
    allowed_lh: String,
}

async fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) {
    let mut read_buf = Vec::with_capacity(4096);
    loop {
        let parsed = match read_request_headers(&mut stream, &mut read_buf).await {
            Ok(Some(p)) => p,
            Ok(None) | Err(_) => return,
        };
        let keep_alive = wants_keep_alive(&parsed);

        let host = parsed.headers.get("host").map(|s| s.as_str()).unwrap_or("");
        if host != state.allowed_ip && host != state.allowed_lh {
            let _ = write_json(&mut stream, 403, &json!({ "error": "Bad host." }), false).await;
            return;
        }

        let (pathname, query_str) = match parsed.target.split_once('?') {
            Some((p, q)) => (p, q),
            None => (parsed.target.as_str(), ""),
        };
        let query = parse_query(query_str);

        if parsed.method == "GET" && pathname == "/api/health" {
            if !write_json(&mut stream, 200, &json!({ "name": "flow-mcp" }), keep_alive).await
                || !keep_alive
            {
                return;
            }
            continue;
        }
        if pathname == "/favicon.ico" {
            if !write_empty(&mut stream, 204, keep_alive).await || !keep_alive {
                return;
            }
            continue;
        }
        if parsed.method == "GET" && pathname == "/" {
            if !write_html_bytes(&mut stream, &state.rendered_html, keep_alive).await || !keep_alive
            {
                return;
            }
            continue;
        }

        let given = parsed
            .headers
            .get("x-flow-token")
            .map(|s| s.as_str())
            .or_else(|| query_param(&query, "token"))
            .unwrap_or("");
        if !ct_eq(given.as_bytes(), state.token.as_bytes()) {
            let _ = write_json(
                &mut stream,
                401,
                &json!({ "error": "Missing or wrong token." }),
                false,
            )
            .await;
            return;
        }

        if parsed.method == "GET" && pathname == "/media" {
            let p = query_param(&query, "path").unwrap_or("");
            if !send_media(&mut stream, &parsed.headers, p, keep_alive).await || !keep_alive {
                return;
            }
            continue;
        }

        if parsed.method == "POST" && pathname == "/api/upload" {
            let name = sanitize_upload_name(query_param(&query, "name").unwrap_or("upload"));
            let dest = upload_dir().join(format!("{}-{}", random_hex(4), name));
            if let Err(e) =
                stream_body_to_file(&mut stream, &parsed.headers, &mut read_buf, &dest, MAX_UPLOAD)
                    .await
            {
                let _ = fs::remove_file(&dest);
                let _ = write_json(&mut stream, 400, &json!({ "error": e }), false).await;
                return;
            }
            if !write_json(
                &mut stream,
                200,
                &json!({ "path": dest.to_string_lossy().to_string() }),
                keep_alive,
            )
            .await
                || !keep_alive
            {
                return;
            }
            continue;
        }

        if parsed.method == "POST" {
            if let Some(method) = pathname.strip_prefix("/api/") {
                if !method.is_empty()
                    && method.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    if !LocalCore::is_known_method(method) {
                        if !write_json(&mut stream, 404, &json!({ "error": "Not found." }), false)
                            .await
                        {
                            return;
                        }
                        return;
                    }
                    let raw = match read_body_bytes(
                        &mut stream,
                        &parsed.headers,
                        &mut read_buf,
                        MAX_API_BODY,
                    )
                    .await
                    {
                        Ok(b) => b,
                        Err(e) => {
                            let _ =
                                write_json(&mut stream, 400, &json!({ "error": e }), false).await;
                            return;
                        }
                    };
                    let args: Value = if raw.is_empty() {
                        json!({})
                    } else {
                        match serde_json::from_slice(&raw) {
                            Ok(v) => v,
                            Err(e) => {
                                let _ = write_json(
                                    &mut stream,
                                    400,
                                    &json!({ "error": format!("Invalid JSON: {}", e) }),
                                    keep_alive,
                                )
                                .await;
                                if !keep_alive {
                                    return;
                                }
                                continue;
                            }
                        }
                    };
                    let ok = match state.core.dispatch(method, args).await {
                        Ok(res) => write_json(&mut stream, 200, &res, keep_alive).await,
                        Err(e) => {
                            write_json(&mut stream, 400, &json!({ "error": e }), keep_alive).await
                        }
                    };
                    if !ok || !keep_alive {
                        return;
                    }
                    continue;
                }
            }
        }

        let _ = write_json(&mut stream, 404, &json!({ "error": "Not found." }), false).await;
        return;
    }
}

/// Start the localhost Studio & JSON API server.
/// Returns `Owner` if this process bound the port, `Client` if another `flow-mcp` owns it,
/// or `None` if an unrelated program owns the port.
pub async fn start_server(core: Arc<LocalCore>) -> ServerRole {
    let _ = fs::create_dir_all(upload_dir());
    let port = server_port();
    let token = random_hex(24);

    if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
        let _ = fs::create_dir_all(flow_home_dir());
        let tf = token_file();
        let _ = fs::write(&tf, token.as_bytes());
        chmod_600(&tf);

        // Pre-render Studio HTML once at startup for zero-allocation GET / serving.
        let rendered_html = STUDIO_HTML.replace("__FLOW_TOKEN__", &token).into_bytes();
        let state = Arc::new(ServerState {
            core,
            token,
            rendered_html,
            allowed_ip: format!("127.0.0.1:{}", port),
            allowed_lh: format!("localhost:{}", port),
        });

        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let st = state.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, st).await;
                        });
                    }
                    Err(_) => {
                        sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        });
        return ServerRole::Owner;
    }

    // Port is taken; probe /api/health up to 8 times to see if another flow-mcp owns it.
    for _ in 0..8 {
        if let Ok(Some(val)) = probe_health(port).await {
            if val.get("name").and_then(|v| v.as_str()) == Some("flow-mcp") {
                return ServerRole::Client;
            }
            return ServerRole::None;
        }
        sleep(Duration::from_millis(1500)).await;
    }
    ServerRole::Client
}

async fn probe_health(port: u16) -> Result<Option<Value>, ()> {
    let fut = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|_| ())?;
        let _ = stream.set_nodelay(true);
        let req = format!(
            "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            port
        );
        stream.write_all(req.as_bytes()).await.map_err(|_| ())?;
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.map_err(|_| ())?;
        let sep = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or(())?;
        let body = &resp[sep + 4..];
        Ok::<Option<Value>, ()>(serde_json::from_slice::<Value>(body).ok())
    };
    match timeout(Duration::from_secs(3), fut).await {
        Ok(Ok(v)) => Ok(v),
        _ => Err(()),
    }
}

/// Forwards core calls to an already-running owner `flow-mcp` process over localhost HTTP
/// using a persistent HTTP/1.1 Keep-Alive connection pool with automatic self-healing reconnect.
#[derive(Clone)]
pub struct RemoteCore {
    pool: Arc<tokio::sync::Mutex<Option<TcpStream>>>,
}

impl Default for RemoteCore {
    fn default() -> Self {
        Self::new()
    }
}

async fn read_http_response_framed(stream: &mut TcpStream) -> Result<(u16, Vec<u8>, bool), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let sep = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream
            .read(&mut tmp)
            .await
            .map_err(|e| format!("HTTP read error: {}", e))?;
        if n == 0 {
            return Err("Owner connection closed before headers.".to_string());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..sep]).to_string();
    let status_code: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);
    let mut content_length: Option<usize> = None;
    let mut keep_alive = true;
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim().to_ascii_lowercase();
            if kl == "content-length" {
                content_length = vl.parse().ok();
            } else if kl == "connection" && vl.contains("close") {
                keep_alive = false;
            }
        }
    }
    let mut body = buf[sep + 4..].to_vec();
    if let Some(cl) = content_length {
        let mut rbuf = [0u8; 8192];
        while body.len() < cl {
            let need = (cl - body.len()).min(rbuf.len());
            let n = stream
                .read(&mut rbuf[..need])
                .await
                .map_err(|e| format!("HTTP body read error: {}", e))?;
            if n == 0 {
                keep_alive = false;
                break;
            }
            body.extend_from_slice(&rbuf[..n]);
        }
        body.truncate(cl);
    } else {
        keep_alive = false;
        stream
            .read_to_end(&mut body)
            .await
            .map_err(|e| format!("HTTP body read error: {}", e))?;
    }
    Ok((status_code, body, keep_alive))
}

impl RemoteCore {
    pub fn new() -> Self {
        Self {
            pool: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    async fn call(&self, method: &str, args: &Value) -> Result<Value, String> {
        let port = server_port();
        let token = fs::read_to_string(token_file())
            .map_err(|e| format!("Cannot read flow-mcp token file: {}", e))?
            .trim()
            .to_string();
        let body = serde_json::to_vec(args).map_err(|e| format!("JSON encode error: {}", e))?;
        let header = format!(
            "POST /api/{} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nX-Flow-Token: {}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            method,
            port,
            token,
            body.len()
        );
        let mut packet = Vec::with_capacity(header.len() + body.len());
        packet.extend_from_slice(header.as_bytes());
        packet.extend_from_slice(&body);

        // Self-healing loop: try pooled Keep-Alive socket first; if stale/broken, reconnect & retry once transparently.
        let mut last_err = String::new();
        for attempt in 0..2 {
            let mut stream = if attempt == 0 {
                let maybe = self.pool.lock().await.take();
                match maybe {
                    Some(s) => s,
                    None => {
                        let s = TcpStream::connect(("127.0.0.1", port))
                            .await
                            .map_err(|e| format!("Cannot reach flow-mcp owner process on port {}: {}", port, e))?;
                        let _ = s.set_nodelay(true);
                        s
                    }
                }
            } else {
                let s = TcpStream::connect(("127.0.0.1", port))
                    .await
                    .map_err(|e| format!("Cannot reach flow-mcp owner process on port {}: {}", port, e))?;
                let _ = s.set_nodelay(true);
                s
            };

            if let Err(e) = stream.write_all(&packet).await {
                last_err = format!("HTTP write error: {}", e);
                continue;
            }
            match read_http_response_framed(&mut stream).await {
                Ok((status_code, body_bytes, keep_alive)) => {
                    if keep_alive {
                        *self.pool.lock().await = Some(stream);
                    }
                    let val: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| {
                        json!({ "error": format!("flow-mcp owner process answered {}", status_code) })
                    });
                    if !(200..300).contains(&status_code) {
                        let msg = val
                            .get("error")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| format!("flow-mcp owner process answered {}", status_code));
                        return Err(msg);
                    }
                    return Ok(val);
                }
                Err(e) => {
                    last_err = e;
                    continue;
                }
            }
        }
        Err(last_err)
    }

    pub async fn dispatch(&self, method: &str, args: Value) -> Result<Value, String> {
        if method == "wait" {
            let timeout_s = args
                .get("timeout_seconds")
                .and_then(|v| v.as_f64())
                .unwrap_or(600.0);
            let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(5.0));
            loop {
                let left = deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    .ceil() as i64;
                let chunk = left.clamp(5, 120);
                let mut req_args = args.clone();
                if let Some(obj) = req_args.as_object_mut() {
                    obj.insert("timeout_seconds".to_string(), json!(chunk));
                }
                let out = self.call("wait", &req_args).await?;
                let finished = out
                    .get("finished")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if finished || left <= 120 {
                    return Ok(out);
                }
            }
        }
        self.call(method, &args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_range_header() {
        assert_eq!(parse_range_header("bytes=0-15", 100), Some((0, 15)));
        assert_eq!(parse_range_header("bytes=10-", 100), Some((10, 99)));
        assert_eq!(parse_range_header("bytes=0-500", 100), Some((0, 99)));
        assert_eq!(parse_range_header("bytes=100-120", 100), None);
        assert_eq!(parse_range_header("bytes=50-10", 100), None);
    }

    #[test]
    fn test_sanitize_upload_name() {
        assert_eq!(sanitize_upload_name("foo/bar/my clip (1).mp4"), "my_clip_1_.mp4");
        assert_eq!(sanitize_upload_name("clean-file_01.png"), "clean-file_01.png");
    }
}

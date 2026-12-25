use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};
use tokio::time::{timeout, Duration};

use crate::util::{base64_decode, base64_encode, random_bytes, sha1};

/// Lightweight async HTTP/1.1 GET/PUT/POST helper for localhost endpoints (CDP & RemoteCore).
pub async fn http_request(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_ms: u64,
) -> Result<(u16, Vec<u8>), String> {
    let addr = format!("{}:{}", host, port);
    let fut = async move {
        let mut stream = TcpStream::connect(&addr)
            .await
            .map_err(|e| format!("TCP connect to {} failed: {}", addr, e))?;
        let mut req = format!(
            "{} {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n",
            method, path, host, port
        );
        for (k, v) in headers {
            req.push_str(&format!("{}: {}\r\n", k, v));
        }
        if let Some(b) = body {
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("HTTP write failed: {}", e))?;
        if let Some(b) = body {
            stream
                .write_all(b)
                .await
                .map_err(|e| format!("HTTP body write failed: {}", e))?;
        }
        stream.flush().await.ok();

        let mut resp = Vec::with_capacity(4096);
        let mut buf = [0u8; 4096];
        let sep = loop {
            let n = stream
                .read(&mut buf)
                .await
                .map_err(|e| format!("HTTP read failed: {}", e))?;
            if n == 0 {
                break resp.windows(4).position(|w| w == b"\r\n\r\n");
            }
            resp.extend_from_slice(&buf[..n]);
            if let Some(pos) = resp.windows(4).position(|w| w == b"\r\n\r\n") {
                break Some(pos);
            }
        }
        .ok_or_else(|| "Malformed HTTP response".to_string())?;

        let head = String::from_utf8_lossy(&resp[..sep]).to_string();
        let mut lines = head.lines();
        let status_line = lines.next().unwrap_or("");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let mut content_length: Option<usize> = None;
        let mut is_chunked = false;
        for l in lines {
            let low = l.to_ascii_lowercase();
            if let Some(rest) = low.strip_prefix("content-length:") {
                content_length = rest.trim().parse::<usize>().ok();
            } else if low.starts_with("transfer-encoding:") && low.contains("chunked") {
                is_chunked = true;
            }
        }
        let body_start = sep + 4;
        if let Some(cl) = content_length {
            while resp.len() - body_start < cl {
                let n = stream
                    .read(&mut buf)
                    .await
                    .map_err(|e| format!("HTTP body read failed: {}", e))?;
                if n == 0 {
                    break;
                }
                resp.extend_from_slice(&buf[..n]);
            }
            let end = (body_start + cl).min(resp.len());
            return Ok((status, resp[body_start..end].to_vec()));
        }
        stream
            .read_to_end(&mut resp)
            .await
            .map_err(|e| format!("HTTP read failed: {}", e))?;
        let raw_body = &resp[body_start..];
        let final_body = if is_chunked {
            decode_chunked(raw_body)
        } else {
            raw_body.to_vec()
        };
        Ok((status, final_body))
    };
    timeout(Duration::from_millis(timeout_ms), fut)
        .await
        .map_err(|_| format!("HTTP request to {}:{} timed out", host, port))?
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    loop {
        let pos = match data.windows(2).position(|w| w == b"\r\n") {
            Some(p) => p,
            None => break,
        };
        let len_str = String::from_utf8_lossy(&data[..pos]);
        let hex_part = len_str.split(';').next().unwrap_or("").trim();
        let chunk_len = match usize::from_str_radix(hex_part, 16) {
            Ok(n) => n,
            Err(_) => break,
        };
        data = &data[pos + 2..];
        if chunk_len == 0 || data.len() < chunk_len {
            break;
        }
        out.extend_from_slice(&data[..chunk_len]);
        data = &data[chunk_len..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    out
}

/// Parses ws://host:port/path into (host, port, path).
fn parse_ws_url(ws_url: &str) -> Result<(String, u16, String), String> {
    let rest = ws_url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("Unsupported WebSocket URL (expected ws://): {}", ws_url))?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match host_port.rfind(':') {
        Some(idx) => (
            host_port[..idx].to_string(),
            host_port[idx + 1..]
                .parse::<u16>()
                .map_err(|_| format!("Invalid port in {}", ws_url))?,
        ),
        None => (host_port.to_string(), 80),
    };
    Ok((host, port, path))
}

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
}

/// Multiplexed async RFC 6455 WebSocket client for Chrome DevTools Protocol.
pub struct CdpClient {
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>,
    events: broadcast::Sender<CdpEvent>,
    alive: Arc<std::sync::atomic::AtomicBool>,
}

impl CdpClient {
    pub async fn connect(ws_url: &str) -> Result<Arc<Self>, String> {
        let (host, port, path) = parse_ws_url(ws_url)?;
        let stream = TcpStream::connect(format!("{}:{}", host, port))
            .await
            .map_err(|e| format!("CDP WebSocket connect failed ({}): {}", ws_url, e))?;
        let _ = stream.set_nodelay(true);

        let key = base64_encode(&random_bytes(16));
        let expected_accept = base64_encode(&sha1(
            format!("{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11", key).as_bytes(),
        ));

        let (reader, mut writer) = stream.into_split();
        let handshake = format!(
            "GET {} HTTP/1.1\r\nHost: {}:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            path, host, port, key
        );
        writer
            .write_all(handshake.as_bytes())
            .await
            .map_err(|e| format!("WS handshake write failed: {}", e))?;
        writer.flush().await.ok();

        let mut buf_reader = BufReader::new(reader);
        let mut status_line = String::new();
        buf_reader
            .read_line(&mut status_line)
            .await
            .map_err(|e| format!("WS handshake read failed: {}", e))?;
        if !status_line.contains("101") {
            return Err(format!("WS upgrade rejected: {}", status_line.trim()));
        }
        let mut accept_ok = false;
        loop {
            let mut line = String::new();
            let n = buf_reader
                .read_line(&mut line)
                .await
                .map_err(|e| format!("WS header read failed: {}", e))?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-accept")
                    && v.trim() == expected_accept
                {
                    accept_ok = true;
                }
            }
        }
        if !accept_ok {
            return Err("Invalid Sec-WebSocket-Accept header from Chrome CDP".to_string());
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel::<CdpEvent>(256);
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));

        // Writer task
        let alive_w = alive.clone();
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                if writer.write_all(&frame).await.is_err() {
                    break;
                }
            }
            alive_w.store(false, Ordering::SeqCst);
        });

        // Reader task
        let pending_r = pending.clone();
        let events_r = events_tx.clone();
        let tx_pong = tx.clone();
        let alive_r = alive.clone();
        tokio::spawn(async move {
            let mut frag_buf: Vec<u8> = Vec::new();
            let mut frag_opcode: u8 = 0;
            loop {
                let mut h = [0u8; 2];
                if buf_reader.read_exact(&mut h).await.is_err() {
                    break;
                }
                let fin = (h[0] & 0x80) != 0;
                let opcode = h[0] & 0x0f;
                let masked = (h[1] & 0x80) != 0;
                let mut len = (h[1] & 0x7f) as u64;
                if len == 126 {
                    let mut b = [0u8; 2];
                    if buf_reader.read_exact(&mut b).await.is_err() {
                        break;
                    }
                    len = u16::from_be_bytes(b) as u64;
                } else if len == 127 {
                    let mut b = [0u8; 8];
                    if buf_reader.read_exact(&mut b).await.is_err() {
                        break;
                    }
                    len = u64::from_be_bytes(b);
                }
                let mask_key = if masked {
                    let mut m = [0u8; 4];
                    if buf_reader.read_exact(&mut m).await.is_err() {
                        break;
                    }
                    Some(m)
                } else {
                    None
                };
                let mut payload = vec![0u8; len as usize];
                if len > 0 && buf_reader.read_exact(&mut payload).await.is_err() {
                    break;
                }
                if let Some(m) = mask_key {
                    for (i, b) in payload.iter_mut().enumerate() {
                        *b ^= m[i & 3];
                    }
                }

                match opcode {
                    0x8 => break, // Close
                    0x9 => {
                        // Ping -> Pong
                        let _ = tx_pong.send(encode_ws_frame(0xA, &payload));
                    }
                    0xA => {} // Pong
                    0x0 => {
                        frag_buf.extend_from_slice(&payload);
                        if fin && frag_opcode == 0x1 {
                            let data = std::mem::take(&mut frag_buf);
                            dispatch_cdp_message(&data, &pending_r, &events_r).await;
                        }
                    }
                    0x1 => {
                        if fin {
                            dispatch_cdp_message(&payload, &pending_r, &events_r).await;
                        } else {
                            frag_opcode = 0x1;
                            frag_buf.clear();
                            frag_buf.extend_from_slice(&payload);
                        }
                    }
                    _ => {}
                }
            }
            alive_r.store(false, Ordering::SeqCst);
            let mut map = pending_r.lock().await;
            for (_, sender) in map.drain() {
                let _ = sender.send(Err("CDP WebSocket disconnected".to_string()));
            }
        });

        Ok(Arc::new(Self {
            next_id: AtomicU64::new(1),
            tx,
            pending,
            events: events_tx,
            alive,
        }))
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    pub async fn send(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send_timeout(method, params, 30_000).await
    }

    pub async fn send_timeout(
        &self,
        method: &str,
        params: Value,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        if !self.is_alive() {
            return Err("CDP connection is closed".to_string());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let raw = serde_json::to_vec(&msg).map_err(|e| e.to_string())?;
        let frame = encode_ws_frame(0x1, &raw);
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().await;
            map.insert(id, tx);
        }
        if self.tx.send(frame).is_err() {
            self.pending.lock().await.remove(&id);
            return Err("CDP WebSocket send channel closed".to_string());
        }
        match timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(format!("CDP response channel dropped for {}", method)),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(format!("CDP command '{}' timed out after {}ms", method, timeout_ms))
            }
        }
    }
}

async fn dispatch_cdp_message(
    data: &[u8],
    pending: &Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>,
    events: &broadcast::Sender<CdpEvent>,
) {
    let val: Value = match serde_json::from_slice(data) {
        Ok(v) => v,
        Err(_) => return,
    };
    if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
        let sender = pending.lock().await.remove(&id);
        if let Some(tx) = sender {
            if let Some(err) = val.get("error") {
                let msg = err
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("CDP error")
                    .to_string();
                let _ = tx.send(Err(msg));
            } else {
                let _ = tx.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
            }
        }
    } else if let Some(method) = val.get("method").and_then(|m| m.as_str()) {
        let _ = events.send(CdpEvent {
            method: method.to_string(),
            params: val.get("params").cloned().unwrap_or(Value::Null),
        });
    }
}

/// Encodes a masked client-to-server RFC 6455 WebSocket frame.
pub fn encode_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut frame = Vec::with_capacity(len + 14);
    frame.push(0x80 | (opcode & 0x0f));
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len <= 65535 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    let mask_vec = random_bytes(4);
    let mask = [mask_vec[0], mask_vec[1], mask_vec[2], mask_vec[3]];
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i & 3]);
    }
    frame
}

/// High-level page wrapper over a single Chrome target's CDP WebSocket.
#[derive(Clone)]
pub struct CdpPage {
    pub target_id: String,
    pub cdp_port: u16,
    pub client: Arc<CdpClient>,
}

impl CdpPage {
    pub async fn connect_target(cdp_port: u16, target_id: String, ws_url: &str) -> Result<Self, String> {
        let client = CdpClient::connect(ws_url).await?;
        let _ = client.send("Page.enable", json!({})).await;
        let _ = client.send("Runtime.enable", json!({})).await;
        let _ = client.send("DOM.enable", json!({})).await;
        Ok(Self {
            target_id,
            cdp_port,
            client,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.client.is_alive()
    }

    pub async fn eval_json(&self, expression: &str) -> Result<Value, String> {
        let res = self
            .client
            .send(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(|d| d.as_str())
                .or_else(|| exc.get("text").and_then(|t| t.as_str()))
                .unwrap_or("JS evaluation error");
            return Err(desc.to_string());
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn url(&self) -> String {
        self.eval_json("window.location.href")
            .await
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default()
    }

    pub async fn goto(&self, url: &str) -> Result<(), String> {
        let mut rx = self.client.subscribe();
        self.client
            .send("Page.navigate", json!({ "url": url }))
            .await?;
        let _ = timeout(Duration::from_secs(15), async {
            while let Ok(ev) = rx.recv().await {
                if ev.method == "Page.domContentEventFired" || ev.method == "Page.loadEventFired" {
                    break;
                }
            }
        })
        .await;
        Ok(())
    }

    pub async fn set_viewport(&self, width: u32, height: u32) -> Result<(), String> {
        self.client
            .send(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": width,
                    "height": height,
                    "deviceScaleFactor": 1,
                    "mobile": false,
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn set_content(&self, html: &str) -> Result<(), String> {
        let tree = self.client.send("Page.getFrameTree", json!({})).await?;
        let frame_id = tree
            .pointer("/frameTree/frame/id")
            .and_then(|v| v.as_str())
            .ok_or("Missing frameId")?;
        self.client
            .send(
                "Page.setDocumentContent",
                json!({ "frameId": frame_id, "html": html }),
            )
            .await?;
        let _ = self
            .eval_json("document.fonts ? document.fonts.ready.then(() => true) : true")
            .await;
        Ok(())
    }

    pub async fn bring_to_front(&self) -> Result<(), String> {
        self.client.send("Page.bringToFront", json!({})).await?;
        Ok(())
    }

    pub async fn set_download_dir(&self, dir: &str) -> Result<(), String> {
        let _ = self
            .client
            .send(
                "Browser.setDownloadBehavior",
                json!({
                    "behavior": "allowAndName",
                    "downloadPath": dir,
                    "eventsEnabled": true,
                }),
            )
            .await;
        let _ = self
            .client
            .send(
                "Page.setDownloadBehavior",
                json!({
                    "behavior": "allow",
                    "downloadPath": dir,
                }),
            )
            .await;
        Ok(())
    }

    pub async fn screenshot_png(&self, omit_background: bool) -> Result<Vec<u8>, String> {
        if omit_background {
            let _ = self
                .client
                .send(
                    "Emulation.setDefaultBackgroundColorOverride",
                    json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } }),
                )
                .await;
        }
        let res = self
            .client
            .send(
                "Page.captureScreenshot",
                json!({ "format": "png", "fromSurface": true }),
            )
            .await?;
        if omit_background {
            let _ = self
                .client
                .send("Emulation.setDefaultBackgroundColorOverride", json!({}))
                .await;
        }
        let b64 = res
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or("captureScreenshot returned no data")?;
        base64_decode(b64)
    }

    pub async fn screenshot_jpeg(&self, quality: u8) -> Result<Vec<u8>, String> {
        let res = self
            .client
            .send(
                "Page.captureScreenshot",
                json!({ "format": "jpeg", "quality": quality, "fromSurface": true }),
            )
            .await?;
        let b64 = res
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or("captureScreenshot returned no data")?;
        base64_decode(b64)
    }

    pub async fn mouse_move(&self, x: f64, y: f64) -> Result<(), String> {
        self.client
            .send(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": x, "y": y }),
            )
            .await?;
        Ok(())
    }

    pub async fn mouse_click(&self, x: f64, y: f64, right: bool) -> Result<(), String> {
        let btn = if right { "right" } else { "left" };
        self.mouse_move(x, y).await?;
        self.client
            .send(
                "Input.dispatchMouseEvent",
                json!({ "type": "mousePressed", "x": x, "y": y, "button": btn, "clickCount": 1 }),
            )
            .await?;
        self.client
            .send(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseReleased", "x": x, "y": y, "button": btn, "clickCount": 1 }),
            )
            .await?;
        Ok(())
    }

    pub async fn press_key(&self, key: &str) -> Result<(), String> {
        let (code, vk, modifiers, k) = match key {
            "Escape" => ("Escape", 27, 0, "Escape"),
            "Enter" => ("Enter", 13, 0, "Enter"),
            "Delete" => ("Delete", 46, 0, "Delete"),
            "Backspace" => ("Backspace", 8, 0, "Backspace"),
            "ControlOrMeta+a" => {
                let mods = if cfg!(target_os = "macos") { 4 } else { 2 };
                ("KeyA", 65, mods, "a")
            }
            other => (other, 0, 0, other),
        };
        self.client
            .send(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyDown",
                    "key": k,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "modifiers": modifiers,
                }),
            )
            .await?;
        self.client
            .send(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": k,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "modifiers": modifiers,
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn insert_text(&self, text: &str) -> Result<(), String> {
        self.client
            .send("Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    pub async fn upload_with_file_chooser(
        &self,
        trigger_js: &str,
        files: &[String],
    ) -> Result<(), String> {
        let _ = self
            .client
            .send("Page.setInterceptFileChooserDialog", json!({ "enabled": true }))
            .await;
        let mut rx = self.client.subscribe();
        let clicked = self.eval_json(trigger_js).await?;
        if !clicked.as_bool().unwrap_or(false) {
            let _ = self
                .client
                .send("Page.setInterceptFileChooserDialog", json!({ "enabled": false }))
                .await;
            return Err("Upload trigger element not found".to_string());
        }
        let backend_node_id = timeout(Duration::from_secs(10), async {
            while let Ok(ev) = rx.recv().await {
                if ev.method == "Page.fileChooserOpened" {
                    if let Some(id) = ev.params.get("backendNodeId").and_then(|v| v.as_i64()) {
                        return Some(id);
                    }
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        let _ = self
            .client
            .send("Page.setInterceptFileChooserDialog", json!({ "enabled": false }))
            .await;
        if let Some(node_id) = backend_node_id {
            self.client
                .send(
                    "DOM.setFileInputFiles",
                    json!({ "backendNodeId": node_id, "files": files }),
                )
                .await?;
            Ok(())
        } else {
            Err("File chooser dialog did not open".to_string())
        }
    }

    pub async fn close(&self) {
        let _ = http_request(
            "127.0.0.1",
            self.cdp_port,
            "GET",
            &format!("/json/close/{}", self.target_id),
            &[],
            None,
            2000,
        )
        .await;
    }

    pub async fn pause(&self, ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    pub async fn wait_for_url_regex(&self, pat: &str, timeout_ms: u64) -> Result<String, String> {
        let re = regex::Regex::new(pat).map_err(|e| e.to_string())?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        while tokio::time::Instant::now() < deadline {
            let u = self.url().await;
            if re.is_match(&u) {
                return Ok(u);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(format!("Timed out waiting for URL matching '{}'", pat))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ws_url() {
        let (h, p, path) = parse_ws_url("ws://127.0.0.1:9333/devtools/page/ABC").unwrap();
        assert_eq!(h, "127.0.0.1");
        assert_eq!(p, 9333);
        assert_eq!(path, "/devtools/page/ABC");
    }

    #[test]
    fn test_ws_frame_encoding() {
        let frame = encode_ws_frame(0x1, b"hello");
        assert_eq!(frame[0], 0x81);
        assert_eq!(frame[1], 0x85);
        assert_eq!(frame.len(), 2 + 4 + 5);
        let mask = &frame[2..6];
        let unmasked: Vec<u8> = frame[6..]
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i & 3])
            .collect();
        assert_eq!(unmasked, b"hello");
    }

    #[test]
    fn test_decode_chunked() {
        let raw = b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(raw), b"Wikipedia");
    }

    #[tokio::test]
    async fn test_live_mock_websocket_cdp_roundtrip() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Read HTTP Upgrade request
            let mut req = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                req.extend_from_slice(&tmp[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let req_str = String::from_utf8_lossy(&req);
            let key = req_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if k.eq_ignore_ascii_case("sec-websocket-key") {
                        Some(v.trim().to_string())
                    } else {
                        None
                    }
                })
                .unwrap();
            let accept = crate::util::base64_encode(&crate::util::sha1(
                format!("{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11", key).as_bytes(),
            ));
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                accept
            );
            sock.write_all(resp.as_bytes()).await.unwrap();

            // Serve 2 masked client frames and reply with unmasked server frames
            for _ in 0..2 {
                let mut hdr = [0u8; 2];
                if sock.read_exact(&mut hdr).await.is_err() {
                    break;
                }
                let mut len = (hdr[1] & 0x7f) as usize;
                if len == 126 {
                    let mut ext = [0u8; 2];
                    sock.read_exact(&mut ext).await.unwrap();
                    len = u16::from_be_bytes(ext) as usize;
                }
                let mut mask = [0u8; 4];
                sock.read_exact(&mut mask).await.unwrap();
                let mut payload = vec![0u8; len];
                sock.read_exact(&mut payload).await.unwrap();
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i & 3];
                }
                let msg: Value = serde_json::from_slice(&payload).unwrap();
                let id = msg["id"].as_u64().unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let reply = if method == "Runtime.evaluate" {
                    serde_json::json!({
                        "id": id,
                        "result": { "result": { "type": "number", "value": 42 } }
                    })
                } else {
                    serde_json::json!({ "id": id, "result": { "ok": true, "method": method } })
                };
                let body = serde_json::to_vec(&reply).unwrap();
                let mut frame = vec![0x81u8];
                if body.len() < 126 {
                    frame.push(body.len() as u8);
                } else {
                    frame.push(126);
                    frame.extend_from_slice(&(body.len() as u16).to_be_bytes());
                }
                frame.extend_from_slice(&body);
                sock.write_all(&frame).await.unwrap();
            }
        });

        let ws_url = format!("ws://{}/devtools/page/MOCK", addr);
        let client = CdpClient::connect(&ws_url).await.unwrap();
        let r1 = client.send("Page.enable", serde_json::json!({})).await.unwrap();
        assert_eq!(r1["ok"], true);
        let r2 = client
            .send(
                "Runtime.evaluate",
                serde_json::json!({ "expression": "21 * 2", "returnByValue": true }),
            )
            .await
            .unwrap();
        assert_eq!(r2["result"]["value"], 42);
    }
}

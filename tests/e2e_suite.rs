use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_flow-mcp")
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind free port");
    l.local_addr().unwrap().port()
}

struct TestEnv {
    root: PathBuf,
    home: PathBuf,
    out: PathBuf,
    port: u16,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("flow_mcp_itest_{}_{}", tag, nanos));
        let home = root.join("home");
        let out = root.join("out");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&out).unwrap();
        Self {
            root,
            home,
            out,
            port: free_port(),
        }
    }

    fn spawn_mcp(&self) -> Child {
        Command::new(bin_path())
            .env("FLOW_MCP_PORT", self.port.to_string())
            .env("FLOW_MCP_HOME", &self.home)
            .env("FLOW_MCP_OUTPUT", &self.out)
            .env("FLOW_MCP_PATIENCE_MS", "15000")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn flow-mcp")
    }

    fn wait_token(&self) -> String {
        let tf = self.home.join("token");
        for _ in 0..60 {
            if let Ok(t) = fs::read_to_string(&tf) {
                let s = t.trim().to_string();
                if s.len() == 48 {
                    return s;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("Token file not created at {:?}", tf);
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn rpc_call(
    stdin: &mut std::process::ChildStdin,
    reader: &mut BufReader<std::process::ChildStdout>,
    req: &Value,
) -> Option<Value> {
    let line = serde_json::to_string(req).unwrap();
    writeln!(stdin, "{}", line).unwrap();
    stdin.flush().unwrap();
    if req.get("id").is_none() {
        return None;
    }
    let mut out = String::new();
    let n = reader.read_line(&mut out).unwrap();
    assert!(n > 0, "unexpected EOF from MCP server");
    Some(serde_json::from_str(&out).expect("valid JSON-RPC response"))
}

fn http_raw(port: u16, raw_req: &str) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(raw_req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    let sep = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&buf[..sep]).to_string();
    let code: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (code, head, buf[sep + 4..].to_vec())
}

#[test]
fn test_cli_version_and_help() {
    let out = Command::new(bin_path()).arg("--version").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("flow-mcp 0.2.0"));

    let help = Command::new(bin_path()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let h = String::from_utf8_lossy(&help.stdout);
    assert!(h.contains("flow-mcp login") && h.contains("flow-mcp studio"));
}

#[test]
fn test_full_mcp_http_keepalive_security_assemble_and_remotecore() {
    let env = TestEnv::new("full");

    // Create 2 real MP4 clips via ffmpeg
    let proj_dir = env.out.join("itest-film");
    fs::create_dir_all(&proj_dir).unwrap();
    let clip1 = proj_dir.join("scene-01.mp4");
    let clip2 = proj_dir.join("scene-02.mp4");
    for (clip, color, freq) in [(&clip1, "0x1e3a8a", 440), (&clip2, "0x065f46", 523)] {
        let st = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color=c={}:s=320x180:d=1.0:r=24", color),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency={}:duration=1.0", freq),
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
                clip.to_str().unwrap(),
            ])
            .status()
            .expect("ffmpeg must be installed");
        assert!(st.success(), "ffmpeg test clip generation failed");
    }

    let mut child = env.spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    // 1. MCP initialize + notifications/initialized + ping
    let r = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
    )
    .unwrap();
    assert_eq!(r["result"]["serverInfo"]["name"], "flow-mcp");
    rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
    );
    let p = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc":"2.0","id":2,"method":"ping","params":{}}),
    )
    .unwrap();
    assert!(p.get("result").is_some());

    // 2. tools/list -> all 21 tools
    let tl = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}),
    )
    .unwrap();
    let tools = tl["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 26);

    // 3. flow_techniques + flow_voices + flow_wait + flow_cancel
    let tech = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"flow_techniques","arguments":{"category":"camera"}}}),
    )
    .unwrap();
    assert!(tech["result"].get("isError").is_none());

    let voices = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"flow_voices","arguments":{}}}),
    )
    .unwrap();
    assert!(voices["result"].get("isError").is_none());

    let wait_unk = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"flow_wait","arguments":{"job_ids":["task-00000000"],"timeout_seconds":5}}}),
    )
    .unwrap();
    let wait_body: Value =
        serde_json::from_str(wait_unk["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(wait_body["finished"], true);
    assert_eq!(wait_body["tasks"][0]["status"], "unknown");

    let cancel_err = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"flow_cancel","arguments":{"job_id":"missing"}}}),
    )
    .unwrap();
    assert_eq!(cancel_err["result"]["isError"], true);

    // 4. Real FFmpeg flow_assemble
    let asm = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc":"2.0","id":8,"method":"tools/call",
            "params":{
                "name":"flow_assemble",
                "arguments":{
                    "project":"itest-film",
                    "clips":[clip1.to_str().unwrap(), clip2.to_str().unwrap()],
                    "fade_seconds": 0.25
                }
            }
        }),
    )
    .unwrap();
    assert!(asm["result"].get("isError").is_none());
    let asm_body: Value =
        serde_json::from_str(asm["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let final_mp4 = PathBuf::from(asm_body["output"].as_str().unwrap());
    assert!(final_mp4.is_file());


    // 4b. Test flow_credits_estimate (zero-credit dry-run) + flow_health_repair (self-healing)
    let est = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc":"2.0","id":81,"method":"tools/call",
            "params":{
                "name":"flow_credits_estimate",
                "arguments":{
                    "scenes":[
                        {"mode":"video","model":"Veo 3.1 - Fast","outputs":1},
                        {"mode":"video","model":"Veo 3.1 - Quality","outputs":1},
                        {"mode":"image","model":"Nano Banana 2","outputs":4}
                    ],
                    "max_credits": 20,
                    "budget": 150
                }
            }
        }),
    )
    .unwrap();
    let est_body: Value =
        serde_json::from_str(est["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(est_body["total_estimated_max"], 120);
    assert_eq!(est_body["within_budget"], true);
    assert_eq!(est_body["over_max_credits_scenes"], json!([2]));

    let rep = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc":"2.0","id":82,"method":"tools/call",
            "params":{
                "name":"flow_health_repair",
                "arguments":{"skip_browser":true,"reset_stuck_jobs":true}
            }
        }),
    )
    .unwrap();
    let rep_body: Value =
        serde_json::from_str(rep["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(rep_body["ok"], true);

    // 4c. Test zero-copy FFmpeg -c copy fast path (fade_seconds: 0, same dims/audio)
    let fast_asm = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc":"2.0","id":83,"method":"tools/call",
            "params":{
                "name":"flow_assemble",
                "arguments":{
                    "project":"itest-film",
                    "output":"fast-copy.mp4",
                    "clips":[clip1.to_str().unwrap(), clip2.to_str().unwrap()],
                    "fade_seconds": 0.0
                }
            }
        }),
    )
    .unwrap();
    assert!(fast_asm["result"].get("isError").is_none());
    let fast_body: Value =
        serde_json::from_str(fast_asm["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(PathBuf::from(fast_body["output"].as_str().unwrap()).is_file());

    // 4d. Test MCP notifications/progress with _meta.progressToken
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc":"2.0","id":84,"method":"tools/call",
            "params":{
                "name":"flow_voices",
                "arguments":{},
                "_meta":{"progressToken":"tok-99"}
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut got_start_prog = false;
    let mut got_done_prog = false;
    let mut got_resp = false;
    for _ in 0..5 {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(|m| m.as_str()) == Some("notifications/progress") {
            let p = v["params"]["progress"].as_i64().unwrap_or(-1);
            if p == 0 { got_start_prog = true; }
            if p == 100 { got_done_prog = true; }
        } else if v.get("id").and_then(|i| i.as_i64()) == Some(84) {
            got_resp = true;
            break;
        }
    }
    assert!(got_start_prog && got_done_prog && got_resp, "progress notifications missing");

    // 5. HTTP Studio Server + Keep-Alive + Security + Media Range + Upload + Discard
    let token = env.wait_token();

    // DNS rebinding -> 403
    let (code, _, _) = http_raw(
        env.port,
        "GET /api/health HTTP/1.1\r\nHost: evil.example:8787\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(code, 403);

    // Missing token -> 401
    let (code, _, _) = http_raw(
        env.port,
        &format!(
            "POST /api/techniques HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            env.port
        ),
    );
    assert_eq!(code, 401);

    // Embedded Studio HTML with injected token
    let (code, _, body) = http_raw(
        env.port,
        &format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            env.port
        ),
    );
    assert_eq!(code, 200);
    let html = String::from_utf8_lossy(&body);
    assert!(!html.contains("__FLOW_TOKEN__"));
    assert!(html.contains(&token));

    // HTTP/1.1 Keep-Alive persistent connection reuse (50 requests on 1 TCP socket!)
    let mut ka = TcpStream::connect(("127.0.0.1", env.port)).unwrap();
    ka.set_nodelay(true).unwrap();
    ka.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let ka_req = format!(
        "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: keep-alive\r\n\r\n",
        env.port
    );
    let t0 = Instant::now();
    let mut buf = [0u8; 512];
    for _ in 0..50 {
        ka.write_all(ka_req.as_bytes()).unwrap();
        let n = ka.read(&mut buf).unwrap();
        let s = String::from_utf8_lossy(&buf[..n]);
        assert!(s.contains("200 OK") && s.contains("flow-mcp"));
    }
    let ka_elapsed = t0.elapsed();
    assert!(
        ka_elapsed < Duration::from_secs(2),
        "Keep-alive 50 reqs too slow: {:?}",
        ka_elapsed
    );
    drop(ka);

    // Streaming upload + /media 200 + Range 206 + Range 416 + path traversal 404
    let payload = "ABCDEFGHIJKLMNOP0123456789abcdef";
    let (code, _, up_body) = http_raw(
        env.port,
        &format!(
            "POST /api/upload?name=sample.bin HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Flow-Token: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            env.port,
            token,
            payload.len(),
            payload
        ),
    );
    assert_eq!(code, 200);
    let up_json: Value = serde_json::from_slice(&up_body).unwrap();
    let up_path = up_json["path"].as_str().unwrap();

    let (code, head, part) = http_raw(
        env.port,
        &format!(
            "GET /media?path={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Flow-Token: {}\r\nRange: bytes=0-15\r\nConnection: close\r\n\r\n",
            up_path, env.port, token
        ),
    );
    assert_eq!(code, 206);
    assert!(head.contains("Content-Range: bytes 0-15/32"));
    assert_eq!(part, b"ABCDEFGHIJKLMNOP");

    let (code, _, _) = http_raw(
        env.port,
        &format!(
            "GET /media?path={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Flow-Token: {}\r\nRange: bytes=999-1000\r\nConnection: close\r\n\r\n",
            up_path, env.port, token
        ),
    );
    assert_eq!(code, 416);

    let (code, _, _) = http_raw(
        env.port,
        &format!(
            "GET /media?path=/etc/passwd HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Flow-Token: {}\r\nConnection: close\r\n\r\n",
            env.port, token
        ),
    );
    assert_eq!(code, 404);

    // /api/outputs + /api/discard (traversal blocked + valid file trashed)
    let (code, _, ob) = http_raw(
        env.port,
        &format!(
            "POST /api/outputs HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Flow-Token: {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            env.port, token
        ),
    );
    assert_eq!(code, 200);
    let outs: Value = serde_json::from_slice(&ob).unwrap();
    assert!(outs["projects"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "itest-film"));

    let bad_disc = json!({"path": "/etc/passwd"}).to_string();
    let (code, _, _) = http_raw(
        env.port,
        &format!(
            "POST /api/discard HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Flow-Token: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            env.port, token, bad_disc.len(), bad_disc
        ),
    );
    assert_eq!(code, 400);

    let tmp_clip = proj_dir.join("trash-me.mp4");
    fs::copy(&clip1, &tmp_clip).unwrap();
    let ok_disc = json!({"path": tmp_clip.to_str().unwrap()}).to_string();
    let (code, _, _) = http_raw(
        env.port,
        &format!(
            "POST /api/discard HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Flow-Token: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            env.port, token, ok_disc.len(), ok_disc
        ),
    );
    assert_eq!(code, 200);
    assert!(!tmp_clip.exists());

    // 6. Dual-process Owner/Client RemoteCore forwarding
    let mut client = env.spawn_mcp();
    let mut c_in = client.stdin.take().unwrap();
    let mut c_out = BufReader::new(client.stdout.take().unwrap());
    let cr = rpc_call(
        &mut c_in,
        &mut c_out,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
    )
    .unwrap();
    assert_eq!(cr["result"]["serverInfo"]["name"], "flow-mcp");
    let cr2 = rpc_call(
        &mut c_in,
        &mut c_out,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"flow_techniques","arguments":{"category":"transition"}}}),
    )
    .unwrap();
    assert!(cr2["result"].get("isError").is_none());
    let _ = client.kill();
    let _ = client.wait();

    // 7. Standalone `flow-mcp studio` detecting Owner
    let st = Command::new(bin_path())
        .arg("studio")
        .env("FLOW_MCP_PORT", env.port.to_string())
        .env("FLOW_MCP_HOME", &env.home)
        .env("FLOW_MCP_OUTPUT", &env.out)
        .output()
        .unwrap();
    assert!(st.status.success());
    assert!(String::from_utf8_lossy(&st.stdout).contains("already served"));

    let _ = child.kill();
    let _ = child.wait();
}

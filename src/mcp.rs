use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::future::Future;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout, Duration, Instant};

use crate::http::CoreBackend;
use crate::music::{run_flow_music, FlowMusicArgs};
use crate::playbook::playbook_json;
use crate::util::{iso_now, random_hex};

const SERVER_NAME: &str = "flow-mcp";
const SERVER_VERSION: &str = "0.2.0";

fn patience_ms() -> u64 {
    env::var("FLOW_MCP_PATIENCE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(45_000)
}

fn wait_ms() -> u64 {
    patience_ms().saturating_sub(5_000).max(5_000)
}

#[derive(Clone)]
struct SlowTask {
    task_id: String,
    tool: String,
    started: String,
    status: String, // "running" | "done" | "failed"
    result: Option<Value>,
    error: Option<String>,
}

impl SlowTask {
    fn to_summary_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("task_id".to_string(), json!(self.task_id));
        m.insert("tool".to_string(), json!(self.tool));
        m.insert("started".to_string(), json!(self.started));
        m.insert("status".to_string(), json!(self.status));
        if let Some(ref e) = self.error {
            m.insert("error".to_string(), json!(e));
        }
        Value::Object(m)
    }

    fn to_full_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("task_id".to_string(), json!(self.task_id));
        m.insert("tool".to_string(), json!(self.tool));
        m.insert("started".to_string(), json!(self.started));
        m.insert("status".to_string(), json!(self.status));
        if let Some(ref r) = self.result {
            m.insert("result".to_string(), r.clone());
        }
        if let Some(ref e) = self.error {
            m.insert("error".to_string(), json!(e));
        }
        Value::Object(m)
    }
}

#[derive(Clone)]
pub struct McpServer {
    core: CoreBackend,
    studio_url: Option<String>,
    tasks: Arc<Mutex<HashMap<String, SlowTask>>>,
}

impl McpServer {
    pub fn new(core: CoreBackend, studio_url: Option<String>) -> Self {
        Self {
            core,
            studio_url,
            tasks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn patient<F>(&self, tool: &str, fut: F) -> Result<Value, String>
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        let task_id = format!("task-{}", random_hex(4));
        let started = iso_now();
        let tool_name = tool.to_string();
        let tasks = self.tasks.clone();
        let tid_bg = task_id.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<Value, String>>();

        tokio::spawn(async move {
            let res = fut.await;
            {
                let mut map = tasks.lock().await;
                if let Some(t) = map.get_mut(&tid_bg) {
                    match &res {
                        Ok(v) => {
                            t.status = "done".to_string();
                            t.result = Some(v.clone());
                        }
                        Err(e) => {
                            t.status = "failed".to_string();
                            t.error = Some(e.clone());
                        }
                    }
                }
            }
            let _ = tx.send(res);
        });

        let limit = Duration::from_millis(patience_ms());
        match timeout(limit, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("Background task channel closed.".to_string()),
            Err(_) => {
                self.tasks.lock().await.insert(
                    task_id.clone(),
                    SlowTask {
                        task_id: task_id.clone(),
                        tool: tool_name.clone(),
                        started,
                        status: "running".to_string(),
                        result: None,
                        error: None,
                    },
                );
                Ok(json!({
                    "still_working": true,
                    "task_id": task_id,
                    "note": format!(
                        "Flow is still on it - this is not a failure. Call flow_wait with job_ids [\"{}\"] for the result, and do not call {} again: the work has not stopped.",
                        task_id, tool_name
                    )
                }))
            }
        }
    }

    async fn wait_for(&self, args: Value) -> Result<Value, String> {
        let timeout_s = args
            .get("timeout_seconds")
            .and_then(|v| v.as_f64())
            .unwrap_or(600.0);
        let max_ms = ((timeout_s * 1000.0) as u64).min(wait_ms());
        let deadline = Instant::now() + Duration::from_millis(max_ms);

        let all_ids: Option<Vec<String>> = args
            .get("job_ids")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            });

        let mut mine: Vec<String> = Vec::new();
        let mut jobs: Vec<String> = Vec::new();
        let has_explicit_ids = all_ids.is_some();

        if let Some(ids) = all_ids {
            let map = self.tasks.lock().await;
            for id in ids {
                if map.contains_key(&id) || id.starts_with("task-") {
                    mine.push(id);
                } else {
                    jobs.push(id);
                }
            }
        }

        while Instant::now() < deadline && !mine.is_empty() {
            let any_running = {
                let map = self.tasks.lock().await;
                mine.iter()
                    .any(|id| map.get(id).map(|t| t.status == "running").unwrap_or(false))
            };
            if !any_running {
                break;
            }
            sleep(Duration::from_secs(1)).await;
        }

        let done: Vec<Value> = {
            let map = self.tasks.lock().await;
            mine.iter()
                .map(|id| {
                    if let Some(t) = map.get(id) {
                        t.to_full_json()
                    } else {
                        json!({
                            "task_id": id,
                            "status": "unknown",
                            "note": "This tool restarted since that call, so its answer is lost. Check Flow (flow_assets, flow_characters) for what it did before running it again."
                        })
                    }
                })
                .collect()
        };

        let tasks_finished = done
            .iter()
            .all(|t| t.get("status").and_then(|v| v.as_str()) != Some("running"));

        if !mine.is_empty() && jobs.is_empty() {
            return Ok(json!({ "finished": tasks_finished, "tasks": done }));
        }

        let left = deadline
            .saturating_duration_since(Instant::now())
            .as_secs()
            .max(5);
        let mut wait_args = json!({ "timeout_seconds": left });
        if has_explicit_ids {
            wait_args["job_ids"] = json!(jobs);
        }
        let mut queued = self.core.dispatch("wait", wait_args).await?;
        if !mine.is_empty() {
            if let Some(obj) = queued.as_object_mut() {
                let q_fin = obj
                    .get("finished")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                obj.insert("finished".to_string(), json!(q_fin && tasks_finished));
                obj.insert("tasks".to_string(), json!(done));
            }
        }
        Ok(queued)
    }

    pub async fn call_tool(&self, name: &str, args: Value) -> Value {
        let res = match name {
            "flow_status" => {
                let out = self.core.dispatch("status", args).await;
                match out {
                    Ok(mut v) => {
                        if let Some(obj) = v.as_object_mut() {
                            if let Some(ref s) = self.studio_url {
                                obj.insert("studio".to_string(), json!(s));
                            }
                            obj.insert("playbook".to_string(), playbook_json());
                            let map = self.tasks.lock().await;
                            if !map.is_empty() {
                                let list: Vec<Value> =
                                    map.values().map(|t| t.to_summary_json()).collect();
                                obj.insert("slow_calls".to_string(), json!(list));
                            }
                        }
                        Ok(v)
                    }
                    Err(e) => Err(e),
                }
            }
            "flow_generate" => self.core.dispatch("generate", args).await,
            "flow_wait" => self.wait_for(args).await,
            "flow_cancel" => self.core.dispatch("cancel", args).await,
            "flow_retry" => self.core.dispatch("retry", args).await,
            "flow_assets" => {
                let c = self.core.clone();
                self.patient("flow_assets", async move { c.dispatch("assets", args).await })
                    .await
            }
            "flow_download" => {
                let c = self.core.clone();
                self.patient(
                    "flow_download",
                    async move { c.dispatch("download", args).await },
                )
                .await
            }
            "flow_agent_images" => self.core.dispatch("agent", args).await,
            "flow_edit" => self.core.dispatch("edit", args).await,
            "flow_continue" => {
                let c = self.core.clone();
                self.patient("flow_continue", async move {
                    c.dispatch("continue_shot", args).await
                })
                .await
            }
            "flow_trash" => {
                let c = self.core.clone();
                self.patient("flow_trash", async move { c.dispatch("trash", args).await })
                    .await
            }
            "flow_character" => {
                let c = self.core.clone();
                self.patient("flow_character", async move {
                    c.dispatch("character", args).await
                })
                .await
            }
            "flow_character_edit" => {
                let c = self.core.clone();
                self.patient("flow_character_edit", async move {
                    c.dispatch("character_edit", args).await
                })
                .await
            }
            "flow_characters" => {
                let c = self.core.clone();
                self.patient("flow_characters", async move {
                    c.dispatch("characters", json!({})).await
                })
                .await
            }
            "flow_techniques" => self.core.dispatch("techniques", args).await,
            "flow_narrate" => {
                let c = self.core.clone();
                self.patient("flow_narrate", async move {
                    c.dispatch("narrate", args).await
                })
                .await
            }
            "flow_voices" => self.core.dispatch("voices", json!({})).await,
            "flow_assemble" => {
                let c = self.core.clone();
                self.patient("flow_assemble", async move {
                    c.dispatch("assemble", args).await
                })
                .await
            }
            "flow_transcribe" => {
                let c = self.core.clone();
                self.patient("flow_transcribe", async move {
                    c.dispatch("transcribe", args).await
                })
                .await
            }
            "flow_captions" => {
                let c = self.core.clone();
                self.patient("flow_captions", async move {
                    c.dispatch("captions", args).await
                })
                .await
            }
            "flow_music" => {
                let parsed: Result<FlowMusicArgs, _> = serde_json::from_value(args);
                match parsed {
                    Ok(ma) => {
                        self.patient("flow_music", async move { run_flow_music(ma).await })
                            .await
                    }
                    Err(e) => Err(format!("Invalid arguments for flow_music: {}", e)),
                }
            }
            "flow_projects" => {
                let c = self.core.clone();
                self.patient("flow_projects", async move {
                    c.dispatch("projects", json!({})).await
                })
                .await
            }
            "flow_project_switch" => {
                let c = self.core.clone();
                self.patient("flow_project_switch", async move {
                    c.dispatch("project_switch", args).await
                })
                .await
            }
            "flow_credits_estimate" => self.core.dispatch("credits_estimate", args).await,
            "flow_batch_download" => {
                let c = self.core.clone();
                self.patient("flow_batch_download", async move {
                    c.dispatch("batch_download", args).await
                })
                .await
            }
            "flow_health_repair" => self.core.dispatch("health_repair", args).await,
            other => Err(format!("Unknown tool: {}", other)),
        };

        match res {
            Ok(data) => {
                let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".to_string());
                json!({ "content": [{ "type": "text", "text": text }] })
            }
            Err(err) => {
                let text = serde_json::to_string_pretty(&json!({ "error": err }))
                    .unwrap_or_else(|_| format!("{{\"error\":\"{}\"}}", err));
                json!({ "content": [{ "type": "text", "text": text }], "isError": true })
            }
        }
    }

    pub async fn handle_rpc(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications have no id and expect no response.
        if id.is_none() {
            return None;
        }
        let id = id.unwrap();

        match method {
            "initialize" => {
                let proto = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("2024-11-05");
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": proto,
                        "capabilities": {
                            "tools": { "listChanged": false }
                        },
                        "serverInfo": {
                            "name": SERVER_NAME,
                            "version": SERVER_VERSION
                        }
                    }
                }))
            }
            "ping" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            })),
            "tools/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": tool_definitions()
                }
            })),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result = self.call_tool(name, args).await;
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                }))
            }
            "resources/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "resources": [] }
            })),
            "prompts/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "prompts": [] }
            })),
            _ => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {}", method)
                }
            })),
        }
    }

    pub async fn run_stdio(self) {
        let stdin = tokio::io::stdin();
        let stdout = Arc::new(Mutex::new(tokio::io::stdout()));
        let mut lines = BufReader::new(stdin).lines();
        let server = Arc::new(self);

        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    let err_resp = json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("Parse error: {}", e) }
                    });
                    let mut out = stdout.lock().await;
                    let _ = out.write_all(err_resp.to_string().as_bytes()).await;
                    let _ = out.write_all(b"\n").await;
                    let _ = out.flush().await;
                    continue;
                }
            };

            let srv = server.clone();
            let out_handle = stdout.clone();
            tokio::spawn(async move {
                let progress_token = parsed
                    .get("params")
                    .and_then(|p| p.get("_meta"))
                    .and_then(|m| m.get("progressToken"))
                    .cloned();
                let tool_label = parsed
                    .get("params")
                    .and_then(|p| p.get("name"))
                    .and_then(|n| n.as_str())
                    .map(|s| s.to_string());

                if let Some(ref pt) = progress_token {
                    let note = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {
                            "progressToken": pt,
                            "progress": 0,
                            "total": 100,
                            "message": format!("Starting {}", tool_label.as_deref().unwrap_or("request"))
                        }
                    });
                    let mut out = out_handle.lock().await;
                    let _ = out.write_all(note.to_string().as_bytes()).await;
                    let _ = out.write_all(b"\n").await;
                    let _ = out.flush().await;
                }

                if let Some(resp) = srv.handle_rpc(parsed).await {
                    if let Some(ref pt) = progress_token {
                        let note = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/progress",
                            "params": {
                                "progressToken": pt,
                                "progress": 100,
                                "total": 100,
                                "message": format!("Completed {}", tool_label.as_deref().unwrap_or("request"))
                            }
                        });
                        let mut out = out_handle.lock().await;
                        let _ = out.write_all(note.to_string().as_bytes()).await;
                        let _ = out.write_all(b"\n").await;
                    }
                    let serialized = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
                    let mut out = out_handle.lock().await;
                    let _ = out.write_all(serialized.as_bytes()).await;
                    let _ = out.write_all(b"\n").await;
                    let _ = out.flush().await;
                }
            });
        }
    }
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "flow_status",
            "title": "Flow status",
            "description": "Check the Flow Chrome session (signed in, project open, plan, credits left) and the generation queue. Call this first; it says what the user must fix before generating, and returns the prompt playbook.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Optional project folder name to inspect output files." }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "flow_generate",
            "title": "Queue Flow generations",
            "description": "Queue one clip or image per scene in the open Flow project. Runs one at a time with human-like pauses and spends the user's Google AI credits (approx. per video: Omni 1.1 Flash 7-12, Veo 3.1 Lite 10, Fast 20, Quality 100; images 0). Each scene is checked against max_credits using Flow's own quote before anything is spent. Returns job ids immediately; use flow_wait for results.",
            "inputSchema": {
                "type": "object",
                "required": ["project", "scenes"],
                "properties": {
                    "project": { "type": "string", "description": "Project folder name under output root." },
                    "scenes": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 20,
                        "items": {
                            "type": "object",
                            "required": ["prompt"],
                            "properties": {
                                "prompt": { "type": "string" },
                                "mode": { "type": "string", "enum": ["video", "image"] },
                                "aspect": { "type": "string", "enum": ["16:9", "9:16"] },
                                "model": { "type": "string", "enum": ["Veo 3.1 - Lite", "Veo 3.1 - Fast", "Veo 3.1 - Quality", "Omni 1.1 - Flash", "Nano Banana 2", "Nano Banana Pro", "Imagen 4"] },
                                "duration": { "type": "integer", "enum": [4, 6, 8, 10, 12, 14, 15] },
                                "outputs": { "type": "integer", "minimum": 1, "maximum": 4 },
                                "resolution": { "type": "string", "enum": ["720p", "1080p", "4k", "1k", "2k"] },
                                "technique": { "type": "string" },
                                "first_frame": { "type": "string" },
                                "last_frame": { "type": "string" },
                                "reference_images": { "type": "array", "maxItems": 3, "items": { "type": "string" } },
                                "chain_previous": { "type": "boolean" },
                                "reference_previous": { "type": "boolean" },
                                "scene_number": { "type": "integer", "minimum": 1 }
                            }
                        }
                    },
                    "max_credits": { "type": "integer", "minimum": 0, "default": 20 }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_wait",
            "title": "Wait for Flow jobs",
            "description": "Wait for queued jobs (default: all), or for the task_id of a call that answered still_working, then return their status, results and file paths. Comes back within about 40 s even when they are still running: call again until finished is true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job_ids": { "type": "array", "items": { "type": "string" } },
                    "timeout_seconds": { "type": "integer", "minimum": 5, "maximum": 3600, "default": 600 }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "flow_cancel",
            "title": "Cancel a queued Flow job",
            "description": "Cancel a job that has not started yet. A running generation cannot be cancelled.",
            "inputSchema": {
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": { "type": "string" }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true }
        }),
        json!({
            "name": "flow_retry",
            "title": "Retry failed Flow jobs",
            "description": "Put failed jobs back in the queue with the same settings and file names (default: all failed jobs). Scenes already retry once on their own when Flow reports a failure. An image batch that finished with some images still failed (its job lists failed_scenes) is not run again whole: only those images are made again, saved under their own scene numbers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job_ids": { "type": "array", "items": { "type": "string" } }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_assets",
            "title": "List project media",
            "description": "List the images and videos in the open Flow project (title and kind). Titles can be used as 'asset:<title>' in flow_generate or with flow_download.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["all", "image", "video"], "default": "all" }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "flow_download",
            "title": "Download existing project media",
            "description": "Download media that already exists in the Flow project, without regenerating it (no credits, including 1080p/2K upscales). Matches by the start of the title.",
            "inputSchema": {
                "type": "object",
                "required": ["project", "asset"],
                "properties": {
                    "project": { "type": "string" },
                    "asset": { "type": "string" },
                    "filename": { "type": "string" },
                    "resolution": { "type": "string", "enum": ["720p", "1080p", "4k", "1k", "2k"], "default": "720p" }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "flow_agent_images",
            "title": "Fast image batch via Flow's agent",
            "description": "Hand up to 50 image scenes to Flow's own Agent mode, which renders them all in parallel (minutes for a whole batch instead of one paced job per scene) and enriches each prompt itself. Images only, 0 credits. Pass `references` (characters, places, objects, each with a short name) to attach them once in the agent's composer, the way its + button does, and `scene_references` to say which scenes use which, so a whole story stays on-model. Scenes the agent drops are asked for again, then made one by one with their references. Less exact than flow_generate: the agent picks the wording, no techniques, and each image is matched back to its scene by its stored prompt. Returns a job id; use flow_wait.",
            "inputSchema": {
                "type": "object",
                "required": ["project", "scenes"],
                "properties": {
                    "project": { "type": "string" },
                    "scenes": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 50,
                        "items": { "type": "string" }
                    },
                    "aspect": { "type": "string", "enum": ["16:9", "9:16"], "default": "16:9" },
                    "style": { "type": "string" },
                    "references": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["name", "source"],
                            "properties": {
                                "name": { "type": "string" },
                                "source": { "type": "string" }
                            }
                        }
                    },
                    "scene_references": {
                        "type": "array",
                        "items": { "type": "array", "items": { "type": "string" } }
                    },
                    "resolution": { "type": "string", "enum": ["1k", "2k", "4k"], "default": "1k" },
                    "start_scene": { "type": "integer", "minimum": 1, "default": 1 }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_edit",
            "title": "Edit an existing video",
            "description": "Video-to-video edit of a clip already in the Flow project (relight, change weather/background, remove or restyle objects) using Flow's edit view. Queued like a generation; use flow_wait for the file. Spends credits without a prior quote (about 20 for a 4 s clip), so ask the user before calling.",
            "inputSchema": {
                "type": "object",
                "required": ["project", "asset", "prompt"],
                "properties": {
                    "project": { "type": "string" },
                    "asset": { "type": "string" },
                    "prompt": { "type": "string" },
                    "resolution": { "type": "string", "enum": ["720p", "1080p", "4k"], "default": "720p" },
                    "scene_number": { "type": "integer", "minimum": 1 }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_continue",
            "title": "Continue a clip, keeping a character attached",
            "description": "Start a new clip from the last frame of one already in the project, for a continuous take across a cut. It saves the source clip's real final frame, animates it through Flow's agent mode, and downloads the result. mode 'exact' (default) gives an invisible join - the clip opens on the actual last frame - but attached characters are ignored, so the likeness must come from that frame; mode 'likeness' keeps a character or your avatar locked at the cost of an only-approximate opening frame. Flow cannot do both at once. Agent mode shows no credit quote beforehand, so ask the user before calling. Queued like a generation; use flow_wait for the file.",
            "inputSchema": {
                "type": "object",
                "required": ["project", "asset", "prompt"],
                "properties": {
                    "project": { "type": "string" },
                    "asset": { "type": "string" },
                    "prompt": { "type": "string" },
                    "character": { "type": "string" },
                    "mode": { "type": "string", "enum": ["exact", "likeness"], "default": "exact" },
                    "aspect": { "type": "string", "enum": ["16:9", "9:16"], "default": "16:9" },
                    "duration": { "type": "integer", "enum": [4, 6, 8, 10, 12, 14, 15] },
                    "resolution": { "type": "string", "enum": ["720p", "1080p", "4k"], "default": "720p" },
                    "scene_number": { "type": "integer", "minimum": 1 }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_trash",
            "title": "Move an item to Flow's Trash",
            "description": "Move one image, video or scene in the open Flow project to Flow's Trash, by its exact title from flow_assets. Recoverable: Flow keeps it in Trash with a Restore button. Never deletes permanently. Flow asks no confirmation of its own, so confirm with the user before calling. Refuses if two items share the title.",
            "inputSchema": {
                "type": "object",
                "required": ["asset"],
                "properties": {
                    "asset": { "type": "string" }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_character",
            "title": "Create a reusable character",
            "description": "Create a reusable Flow character (person, mascot, product) so it looks the same in every scene. Free. Give `describe` and Flow draws the portrait first, or `image` to use a picture you already have; optionally a personality and a stock voice. Afterwards pass 'asset:<name>' in a scene's reference_images.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string" },
                    "describe": { "type": "string" },
                    "image": { "type": "string" },
                    "personality": { "type": "string" },
                    "voice": { "type": "string" },
                    "voice_sample": { "type": "string" }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_character_edit",
            "title": "Restyle an existing character",
            "description": "Change how an existing character looks without creating a new one (Flow redraws the portrait in place, free), and save the new portrait to <films>/_cast. The character keeps its name, personality and voice, so every scene that references it picks up the new look. Pass `look` with the full updated description so scene prompts stop quoting the old one. With no `change` it only saves the current portrait.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string" },
                    "change": { "type": "string" },
                    "look": { "type": "string" }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_characters",
            "title": "List characters",
            "description": "List the reusable characters in the open Flow project. Each can be used in a scene as 'asset:<name>'.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "flow_techniques",
            "title": "Film technique presets",
            "description": "List ready-made prompt phrases for camera moves, product shots, first→last-frame transitions and image commands. Pass an id as a scene's `technique` in flow_generate.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "category": { "type": "string", "enum": ["camera", "product", "transition", "image"] }
                }
            },
            "annotations": { "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "flow_narrate",
            "title": "Record narration in a Flow voice",
            "description": "Record narration as an .m4a, free and instantly. `engine: \"gemini\"` uses Google AI Studio's text-to-speech (the same voices Flow has, needs a free key in ~/.flow-mcp/gemini-key, and takes a `style` note like 'warmly, like a documentary narrator'); `engine: \"mac\"` uses a voice installed on this computer (macOS, or Windows' built-in speech voices). Neither costs credits or caps the length. flow_assemble can lay the result over a film.",
            "inputSchema": {
                "type": "object",
                "required": ["project", "text"],
                "properties": {
                    "project": { "type": "string" },
                    "text": { "type": "string" },
                    "voice": { "type": "string" },
                    "style": { "type": "string" },
                    "engine": { "type": "string", "enum": ["gemini", "mac"] },
                    "rate": { "type": "integer", "minimum": 80, "maximum": 300 },
                    "filename": { "type": "string" }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_voices",
            "title": "List Flow voices",
            "description": "Narrator voices available for flow_narrate: Google AI Studio's (with whether a key is set up) and the English voices installed on this computer.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "flow_assemble",
            "title": "Assemble clips into one video",
            "description": "Join a project's downloaded scene clips in order into one MP4 (local ffmpeg, no credits). Keeps each clip's own sound and can lay a music track and a voiceover on top.",
            "inputSchema": {
                "type": "object",
                "required": ["project"],
                "properties": {
                    "project": { "type": "string" },
                    "clips": { "type": "array", "items": { "type": "string" } },
                    "output": { "type": "string" },
                    "music": { "type": "string" },
                    "music_volume": { "type": "number", "minimum": 0, "maximum": 1, "default": 0.25 },
                    "voiceover": { "type": "string" },
                    "voice_volume": { "type": "number", "minimum": 0, "maximum": 2, "default": 1.0 },
                    "voice_lines": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["clip", "at"],
                            "properties": {
                                "clip": { "type": "string" },
                                "at": { "type": "number", "minimum": 0 },
                                "from": { "type": "number", "minimum": 0 },
                                "to": { "type": "number", "minimum": 0 },
                                "volume": { "type": "number", "minimum": 0, "maximum": 2 }
                            }
                        }
                    },
                    "fade_seconds": { "type": "number", "minimum": 0, "maximum": 2, "default": 0 },
                    "clip_volume": { "type": "number", "minimum": 0, "maximum": 2, "default": 1.0 },
                    "trim_ends": { "type": "array", "items": { "type": "number", "minimum": 0 } },
                    "trim_starts": { "type": "array", "items": { "type": "number", "minimum": 0 } }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "flow_transcribe",
            "title": "Hear the words in a video or audio file",
            "description": "Transcribe a video or audio file on this computer with every word's start and end time (whisper.cpp, local and free, about 100 languages; pass `language` when you know it. The first call in English downloads a 148 MB speech model once, in any other language a 574 MB one). Use the times to check a take said the right words and to cut lines out of it for flow_assemble's voice_lines.",
            "inputSchema": {
                "type": "object",
                "required": ["video"],
                "properties": {
                    "video": { "type": "string" },
                    "language": { "type": "string", "default": "en" }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "flow_captions",
            "title": "Add captions to a video",
            "description": "Burn spoken-word captions into a video, in the style short-form apps use, for landscape or vertical footage (local and free: whisper.cpp hears the words on this computer, nothing is uploaded). Styles: bold (big capitals, the spoken word lights up), highlight, reveal, clean, boxed. Works in about 100 languages, including ones written without spaces (Japanese, Chinese, Thai) and right to left (Arabic, Hebrew); pass `language` (en, es, tr, ja...) whenever you know it. The first call downloads a speech model once: 148 MB for English, 574 MB for other languages. Saves <name>-captions.mp4 plus an .srt. Before calling this, call flow_transcribe, show the user the words with any likely mishearings fixed, and get their OK: then pass the agreed words as `text` (matching words keep their timing), so the video is made once, right.",
            "inputSchema": {
                "type": "object",
                "required": ["video"],
                "properties": {
                    "video": { "type": "string" },
                    "style": { "type": "string", "enum": ["bold", "highlight", "reveal", "clean", "boxed"], "default": "bold" },
                    "accent": { "type": "string" },
                    "position": { "type": "string", "enum": ["bottom", "lower", "center", "top"], "default": "lower" },
                    "size": { "type": "string", "enum": ["small", "medium", "large"], "default": "medium" },
                    "words_per_line": { "type": "integer", "minimum": 1, "maximum": 8 },
                    "lead_seconds": { "type": "number", "minimum": -0.5, "maximum": 0.5 },
                    "language": { "type": "string", "default": "en" },
                    "text": { "type": "string" },
                    "output": { "type": "string" }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false }
        }),
        json!({
            "name": "flow_music",
            "title": "Control Google Flow Music",
            "description": "Open, list tracks, or generate music in Google Flow Music (https://www.flowmusic.app) via the shared Chrome CDP session. Use action='list' to inspect tracks in the active session, action='open' to focus/open Flow Music, and action='generate' with a prompt to create new background music/audio.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["open", "list", "generate"], "description": "What to do in Google Flow Music." },
                    "prompt": { "type": "string", "description": "Music generation prompt (required when action='generate')." },
                    "wait_seconds": { "type": "number", "minimum": 0, "maximum": 180, "description": "Seconds to wait for newly generated tracks to appear (default 20)." }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_projects",
            "title": "List Google Flow projects",
            "description": "List all Google Flow projects visible in the active Flow browser session (id, title, url, active).",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "flow_project_switch",
            "title": "Switch or create a Flow project",
            "description": "Switch the active Flow browser tab to another project by title, id, or URL, or create a brand-new Flow project when create=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project title, id, or URL to open." },
                    "create": { "type": "boolean", "default": false, "description": "Create a new empty Flow project." }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "flow_credits_estimate",
            "title": "Estimate credit cost (dry-run)",
            "description": "Calculate estimated Google AI credit cost for a list of scenes before generating (0 credits spent). Flags scenes exceeding max_credits or an optional total budget.",
            "inputSchema": {
                "type": "object",
                "required": ["scenes"],
                "properties": {
                    "scenes": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "mode": { "type": "string", "enum": ["video", "image"] },
                                "model": { "type": "string" },
                                "outputs": { "type": "integer", "minimum": 1, "maximum": 4 }
                            }
                        }
                    },
                    "max_credits": { "type": "integer", "minimum": 0, "default": 20 },
                    "budget": { "type": "integer", "minimum": 0 }
                }
            },
            "annotations": { "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "flow_batch_download",
            "title": "Batch download project assets",
            "description": "Download multiple existing assets from the open Flow project into a local project folder, auto-numbered and skipping already downloaded files.",
            "inputSchema": {
                "type": "object",
                "required": ["project"],
                "properties": {
                    "project": { "type": "string" },
                    "assets": { "type": "array", "items": { "type": "string" } },
                    "kind": { "type": "string", "enum": ["all", "image", "video"], "default": "all" },
                    "resolution": { "type": "string", "enum": ["720p", "1080p", "4k", "1k", "2k"], "default": "720p" },
                    "skip_existing": { "type": "boolean", "default": true }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "flow_health_repair",
            "title": "Self-heal Flow session and queue",
            "description": "Automatically recover from a frozen Flow tab, dropped CDP socket, crashed Chrome instance, or stuck queue jobs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reload": { "type": "boolean", "default": false, "description": "Reload the active Flow browser tab." },
                    "reset_stuck_jobs": { "type": "boolean", "default": true, "description": "Requeue any stuck Running jobs and clear paused state." },
                    "skip_browser": { "type": "boolean", "default": false, "description": "Only repair local queue state without touching Chrome." }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tool_count_and_names() {
        let defs = tool_definitions();
        assert_eq!(defs.len(), 26);
        let names: Vec<&str> = defs
            .iter()
            .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
            .collect();
        for expected in [
            "flow_status",
            "flow_generate",
            "flow_wait",
            "flow_cancel",
            "flow_retry",
            "flow_assets",
            "flow_download",
            "flow_agent_images",
            "flow_edit",
            "flow_continue",
            "flow_trash",
            "flow_character",
            "flow_character_edit",
            "flow_characters",
            "flow_techniques",
            "flow_narrate",
            "flow_voices",
            "flow_assemble",
            "flow_transcribe",
            "flow_captions",
            "flow_music",
            "flow_projects",
            "flow_project_switch",
            "flow_credits_estimate",
            "flow_batch_download",
            "flow_health_repair",
        ] {
            assert!(names.contains(&expected), "Missing tool {}", expected);
        }
    }

    #[tokio::test]
    async fn test_mcp_rpc_and_patient_slow_task() {
        let local = Arc::new(crate::core::LocalCore::new());
        let srv = McpServer::new(CoreBackend::Local(local), Some("http://127.0.0.1:8787".into()));

        // initialize
        let init = srv
            .handle_rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}))
            .await
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "flow-mcp");

        // notification -> None
        assert!(srv
            .handle_rpc(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await
            .is_none());

        // unknown method -> -32601
        let unk = srv
            .handle_rpc(json!({"jsonrpc":"2.0","id":2,"method":"does/not/exist"}))
            .await
            .unwrap();
        assert_eq!(unk["error"]["code"], -32601);

        // unknown tool -> isError: true
        let bad_tool = srv
            .handle_rpc(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"no_such_tool","arguments":{}}}))
            .await
            .unwrap();
        assert_eq!(bad_tool["result"]["isError"], true);

        // patient() fast completion
        let fast = srv
            .patient("test_fast", async { Ok(json!({"ok": 123})) })
            .await
            .unwrap();
        assert_eq!(fast["ok"], 123);

        // patient() slow task -> still_working -> flow_wait collects result
        std::env::set_var("FLOW_MCP_PATIENCE_MS", "50");
        let slow = srv
            .patient("test_slow", async {
                sleep(Duration::from_millis(180)).await;
                Ok(json!({"done_val": "ready"}))
            })
            .await
            .unwrap();
        assert_eq!(slow["still_working"], true);
        let tid = slow["task_id"].as_str().unwrap().to_string();
        assert!(tid.starts_with("task-"));

        sleep(Duration::from_millis(250)).await;
        let waited = srv
            .wait_for(json!({"job_ids": [tid], "timeout_seconds": 5}))
            .await
            .unwrap();
        assert_eq!(waited["finished"], true);
        assert_eq!(waited["tasks"][0]["status"], "done");
        assert_eq!(waited["tasks"][0]["result"]["done_val"], "ready");
        std::env::remove_var("FLOW_MCP_PATIENCE_MS");
    }
}

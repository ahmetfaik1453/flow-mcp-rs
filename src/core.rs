use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::time::{timeout, Duration, Instant};

use crate::assemble::{assemble, local_voices, speak_locally, voice_track, AssembleOptions, VoiceLine};
use crate::captions::{
    burn_captions, caption_setup, captioned_name, preview_captions, transcribe, CaptionOptions,
    CaptionPosition, CaptionSize,
};
use crate::chain::extract_last_frame;
use crate::flow::{
    character_look, create_character, download_asset, edit_character, get_flow_state, list_assets,
    list_characters, remember_character, run_agent_batch, run_continue, run_edit, run_generation,
    list_projects, switch_project, trash_asset, CharacterParams,
};
use crate::gemini::{gemini_key, save_gemini_key, speak_with_gemini, GEMINI_VOICES};
use crate::platform::{
    inside_dir, move_to_bin, output_root, project_dir, BIN, COMPUTER, LOCAL_ENGINE, PLATFORM_NAME,
};
use crate::queue::{AgentRef, JobQueue, JobRunner, JobStatus, SceneParams};
use crate::techniques::{technique_by_id, techniques_by_category};
use crate::util::sanitize_name;

const BUSY_MSG: &str =
    "A generation is running in the Flow tab. Wait for it to finish (flow_wait), then retry.";

#[derive(Clone)]
pub struct LocalCore {
    pub queue: JobQueue,
}

impl LocalCore {
    pub fn new() -> Self {
        let queue_holder: Arc<std::sync::Mutex<Option<JobQueue>>> = Arc::new(std::sync::Mutex::new(None));
        let q_ref = queue_holder.clone();
        let runner: JobRunner = Arc::new(move |job| {
            let q_ref = q_ref.clone();
            Box::pin(async move {
                let (chain_from, ref_from) = {
                    let j = job.lock().await;
                    (j.params.chain_from.clone(), j.params.reference_from.clone())
                };
                if let Some(rf) = ref_from {
                    let q = q_ref.lock().unwrap().clone().ok_or("Queue not initialized")?;
                    let prev_files = q
                        .get_view(&rf)
                        .await
                        .map(|v| v.files)
                        .unwrap_or_default();
                    let still = prev_files
                        .into_iter()
                        .find(|f| {
                            let l = f.to_ascii_lowercase();
                            l.ends_with(".jpg") || l.ends_with(".jpeg") || l.ends_with(".png") || l.ends_with(".webp")
                        })
                        .ok_or_else(|| {
                            format!("reference_previous: the previous scene ({}) produced no image.", rf)
                        })?;
                    let mut j = job.lock().await;
                    let mut refs = vec![still];
                    if let Some(existing) = j.params.reference_images.take() {
                        refs.extend(existing);
                    }
                    refs.truncate(3);
                    j.params.reference_images = Some(refs);
                }
                if let Some(cf) = chain_from {
                    let q = q_ref.lock().unwrap().clone().ok_or("Queue not initialized")?;
                    let prev_files = q
                        .get_view(&cf)
                        .await
                        .map(|v| v.files)
                        .unwrap_or_default();
                    let clip = prev_files
                        .into_iter()
                        .find(|f| {
                            let l = f.to_ascii_lowercase();
                            l.ends_with(".mp4") || l.ends_with(".webm") || l.ends_with(".mov")
                        })
                        .ok_or_else(|| {
                            format!(
                                "chain_previous: the previous scene ({}) produced no video, so this scene was skipped.",
                                cf
                            )
                        })?;
                    let frame = extract_last_frame(&clip).await?;
                    job.lock().await.params.first_frame = Some(frame);
                }
                let (has_cont, has_agent, has_edit) = {
                    let j = job.lock().await;
                    (
                        j.params.continue_from.is_some(),
                        j.params.agent_scenes.is_some(),
                        j.params.edit_asset.is_some(),
                    )
                };
                if has_cont {
                    run_continue(job).await
                } else if has_agent {
                    run_agent_batch(job).await
                } else if has_edit {
                    run_edit(job).await
                } else {
                    run_generation(job).await
                }
            })
        });
        let queue = JobQueue::new(runner);
        *queue_holder.lock().unwrap() = Some(queue.clone());
        Self { queue }
    }

    pub async fn dispatch(&self, method: &str, args: Value) -> Result<Value, String> {
        match method {
            "status" => self.status(args).await,
            "generate" => self.generate(args).await,
            "wait" => self.wait(args).await,
            "cancel" => self.cancel(args).await,
            "retry" => self.retry(args).await,
            "assets" => self.assets(args).await,
            "download" => self.download(args).await,
            "assemble" => self.assemble_cmd(args).await,
            "techniques" => self.techniques(args).await,
            "voices" => self.voices().await,
            "narrate" => self.narrate(args).await,
            "character" => self.character(args).await,
            "characters" => self.characters().await,
            "character_edit" => self.character_edit(args).await,
            "edit" => self.edit(args).await,
            "trash" => self.trash(args).await,
            "discard" => self.discard(args).await,
            "set_key" => self.set_key(args).await,
            "continue_shot" => self.continue_shot(args).await,
            "agent" => self.agent(args).await,
            "outputs" => self.outputs().await,
            "transcribe" => self.transcribe_cmd(args).await,
            "caption_preview" => self.caption_preview(args).await,
            "captions" => self.captions_cmd(args).await,
            "caption_setup" => Ok(caption_setup().await),
            "projects" => self.projects().await,
            "project_switch" => self.project_switch(args).await,
            "credits_estimate" => self.credits_estimate(args).await,
            "batch_download" => self.batch_download(args).await,
            "health_repair" => self.health_repair(args).await,
            _ => Err(format!("Unknown method: {}", method)),
        }
    }

    pub fn is_known_method(method: &str) -> bool {
        matches!(
            method,
            "status"
                | "generate"
                | "wait"
                | "cancel"
                | "retry"
                | "assets"
                | "download"
                | "assemble"
                | "techniques"
                | "voices"
                | "narrate"
                | "character"
                | "characters"
                | "character_edit"
                | "edit"
                | "trash"
                | "discard"
                | "set_key"
                | "continue_shot"
                | "agent"
                | "outputs"
                | "transcribe"
                | "caption_preview"
                | "captions"
                | "caption_setup"
                | "projects"
                | "project_switch"
                | "credits_estimate"
                | "batch_download"
                | "health_repair"
        )
    }

    async fn next_stem(&self, output_dir: &Path, prefix: &str) -> String {
        let re = Regex::new(&format!(r"^{}-(\d+)", regex::escape(prefix))).unwrap();
        let mut max_n: usize = 0;
        if let Ok(entries) = fs::read_dir(output_dir) {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if let Some(cap) = re.captures(name) {
                        if let Ok(n) = cap[1].parse::<usize>() {
                            max_n = max_n.max(n);
                        }
                    }
                }
            }
        }
        let dir_s = output_dir.to_string_lossy();
        let dig_re = Regex::new(r"\d+").unwrap();
        for j in self.queue.list_views().await {
            if j.project == dir_s && j.scene.starts_with(prefix) {
                if let Some(m) = dig_re.find(&j.scene) {
                    if let Ok(n) = m.as_str().parse::<usize>() {
                        max_n = max_n.max(n);
                    }
                }
            }
        }
        format!("{}-{:02}", prefix, max_n + 1)
    }

    pub async fn status(&self, args: Value) -> Result<Value, String> {
        let detailed = args.get("detailed").and_then(|v| v.as_bool()).unwrap_or(true);
        let busy = self.queue.busy().await;
        let flow = get_flow_state(detailed && !busy).await?;
        Ok(json!({
            "flow": flow,
            "pacing": self.queue.paused_reason().await,
            "output_root": output_root().to_string_lossy(),
            "jobs": self.queue.list_views().await,
        }))
    }

    pub async fn generate(&self, args: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        struct SceneIn {
            prompt: String,
            #[serde(rename = "type", default = "default_video")]
            kind: String,
            model: Option<String>,
            aspect_ratio: Option<String>,
            duration: Option<u32>,
            resolution: Option<String>,
            #[serde(default = "default_max_credits")]
            max_credits: i64,
            variants: Option<u32>,
            first_frame: Option<String>,
            last_frame: Option<String>,
            reference_images: Option<Vec<String>>,
            download_quality: Option<String>,
            #[serde(default = "default_retries")]
            retries: u32,
            technique: Option<String>,
            #[serde(default)]
            reference_previous: bool,
            #[serde(default)]
            chain_previous: bool,
        }
        fn default_video() -> String { "video".to_string() }
        fn default_max_credits() -> i64 { 25 }
        fn default_retries() -> u32 { 1 }
        #[derive(Deserialize)]
        struct GenIn {
            project: String,
            scenes: Vec<SceneIn>,
        }
        let input: GenIn = serde_json::from_value(args).map_err(|e| format!("Invalid generate args: {}", e))?;
        if input.project.trim().is_empty() || input.scenes.is_empty() || input.scenes.len() > 100 {
            return Err("project must be non-empty and scenes must have 1..=100 items.".to_string());
        }
        for (i, s) in input.scenes.iter().enumerate() {
            if s.prompt.trim().is_empty() {
                return Err(format!("Scene {}: prompt cannot be empty.", i + 1));
            }
            if s.chain_previous && (i == 0 || s.first_frame.is_some() || s.kind == "image") {
                return Err(format!(
                    "Scene {}: chain_previous needs a preceding video scene in the same call and cannot be combined with first_frame.",
                    i + 1
                ));
            }
            if s.reference_previous && i == 0 {
                return Err("Scene 1 has no previous scene to reference.".to_string());
            }
            if let Some(ref tech) = s.technique {
                if technique_by_id(tech).is_none() {
                    return Err(format!(
                        "Unknown technique \"{}\". Call flow_techniques for valid ids.",
                        tech
                    ));
                }
            }
        }

        let out_dir = project_dir(&input.project);
        let dir_s = out_dir.to_string_lossy().into_owned();
        let scene_re = Regex::new(r"^scene-(\d+)").unwrap();
        let mut offset: usize = 0;
        if let Ok(entries) = fs::read_dir(&out_dir) {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if let Some(cap) = scene_re.captures(name) {
                        if let Ok(n) = cap[1].parse::<usize>() {
                            offset = offset.max(n);
                        }
                    }
                }
            }
        }
        let dig_re = Regex::new(r"\d+").unwrap();
        for j in self.queue.list_views().await {
            if j.project == dir_s {
                if let Some(m) = dig_re.find(&j.scene) {
                    if let Ok(n) = m.as_str().parse::<usize>() {
                        offset = offset.max(n);
                    }
                }
            }
        }

        let name_re = Regex::new(r"^[\w .'-]{1,60}$").unwrap();
        let mut created: Vec<crate::queue::JobView> = Vec::with_capacity(input.scenes.len());
        for (i, s) in input.scenes.into_iter().enumerate() {
            let phrase = s
                .technique
                .as_deref()
                .and_then(technique_by_id)
                .map(|t| t.phrase)
                .unwrap_or("");
            let cast: Vec<String> = s
                .reference_images
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter_map(|r| r.strip_prefix("asset:").map(|x| x.trim().to_string()))
                .filter(|n| character_look(n).is_some() || name_re.is_match(n))
                .collect();
            let lock = if !cast.is_empty() {
                let extra: String = cast
                    .iter()
                    .filter_map(|n| character_look(n).map(|l| format!(" {} is exactly: {}.", n, l)))
                    .collect();
                format!(
                    " CHARACTER LOCK — {} must match the reference image exactly, as if copying it: same head shape and size, same face, same eyes, same hair, same skin, same build and proportions, same clothing items in the same colours, same hands, and the same rendering style and level of realism as the reference. Never redesign, restyle, re-proportion, re-age or re-colour them, and never swap an item for a similar one.{}",
                    cast.join(" and "),
                    extra
                )
            } else {
                String::new()
            };
            let inherit = if s.reference_previous {
                " Match the previous image exactly for the subject's appearance, colour palette, lighting and rendering style; this is the same scene a moment later."
            } else {
                ""
            };
            let base_p = s.prompt.trim().trim_end_matches('.');
            let full_prompt = format!(
                "{}.{}{}{}",
                base_p,
                if phrase.is_empty() { String::new() } else { format!(" {}", phrase) },
                lock,
                inherit
            );
            let prev_id = if i > 0 {
                Some(created[i - 1].id.clone())
            } else {
                None
            };
            let view = self
                .queue
                .add(SceneParams {
                    prompt: full_prompt,
                    kind: s.kind,
                    max_credits: s.max_credits,
                    duration: s.duration,
                    resolution: s.resolution,
                    model: s.model,
                    aspect_ratio: s.aspect_ratio,
                    variants: s.variants,
                    first_frame: s.first_frame,
                    last_frame: s.last_frame,
                    reference_images: s.reference_images,
                    chain_from: if s.chain_previous { prev_id.clone() } else { None },
                    reference_from: if s.reference_previous { prev_id } else { None },
                    edit_asset: None,
                    agent_scenes: None,
                    agent_numbers: None,
                    agent_refs: None,
                    agent_scene_refs: None,
                    agent_ref_assets: None,
                    continue_from: None,
                    attach: None,
                    continue_mode: None,
                    retries: Some(s.retries),
                    download_quality: s.download_quality,
                    output_dir: dir_s.clone(),
                    file_stem: format!("scene-{:02}", offset + i + 1),
                })
                .await;
            created.push(view);
        }
        Ok(json!({ "output_dir": dir_s, "jobs": created }))
    }

    pub async fn wait(&self, args: Value) -> Result<Value, String> {
        let job_ids: Option<Vec<String>> = args
            .get("job_ids")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let timeout_seconds = args
            .get("timeout_seconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(40)
            .clamp(5, 900);
        let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
        let notify = self.queue.notify_handle();

        loop {
            let jobs = match &job_ids {
                Some(ids) => {
                    let mut out = Vec::new();
                    for id in ids {
                        if let Some(v) = self.queue.get_view(id).await {
                            out.push(v);
                        }
                    }
                    out
                }
                None => self.queue.list_views().await,
            };
            let finished = jobs
                .iter()
                .all(|j| j.status != JobStatus::Queued && j.status != JobStatus::Running);
            if finished || Instant::now() >= deadline {
                return Ok(json!({
                    "finished": finished,
                    "pacing": self.queue.paused_reason().await,
                    "jobs": jobs,
                }));
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            let wait_step = rem.min(Duration::from_secs(2));
            let _ = timeout(wait_step, notify.notified()).await;
        }
    }

    pub async fn cancel(&self, args: Value) -> Result<Value, String> {
        let job_id = args
            .get("job_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing job_id")?;
        let job = self
            .queue
            .cancel(job_id)
            .await
            .ok_or_else(|| format!("No job with id {}. Use flow_status to list jobs.", job_id))?;
        Ok(serde_json::to_value(job).unwrap())
    }

    pub async fn retry(&self, args: Value) -> Result<Value, String> {
        let ids: Vec<String> = match args
            .get("job_ids")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        {
            Some(list) => list,
            None => self
                .queue
                .list_views()
                .await
                .into_iter()
                .filter(|j| {
                    j.status == JobStatus::Failed
                        || j.failed_scenes.as_ref().map(|f| !f.is_empty()).unwrap_or(false)
                })
                .map(|j| j.id)
                .collect(),
        };
        let mut out = Vec::new();
        for id in ids {
            if let Some(arc) = self.queue.get_arc(&id).await {
                let partial_retry = {
                    let mut j = arc.lock().await;
                    if j.status == JobStatus::Done
                        && j.failed_scenes.as_ref().map(|f| !f.is_empty()).unwrap_or(false)
                        && j.params.agent_scenes.is_some()
                    {
                        let failed = j.failed_scenes.take().unwrap();
                        let mut p = j.params.clone();
                        let scenes = p.agent_scenes.clone().unwrap();
                        let dig_re = Regex::new(r"\d+").unwrap();
                        let base: usize = dig_re
                            .find(&p.file_stem)
                            .and_then(|m| m.as_str().parse().ok())
                            .unwrap_or(1);
                        let numbers: Vec<usize> = p
                            .agent_numbers
                            .clone()
                            .unwrap_or_else(|| (0..scenes.len()).map(|i| base + i).collect());
                        let pick: Vec<usize> = failed
                            .iter()
                            .filter_map(|n| numbers.iter().position(|x| x == n))
                            .collect();
                        if !pick.is_empty() {
                            p.prompt = format!("Agent batch: {} failed image(s) again", pick.len());
                            p.agent_scenes = Some(pick.iter().map(|&i| scenes[i].clone()).collect());
                            p.agent_numbers = Some(pick.iter().map(|&i| numbers[i]).collect());
                            p.agent_scene_refs = p
                                .agent_scene_refs
                                .as_ref()
                                .map(|sr| pick.iter().map(|&i| sr[i].clone()).collect());
                            p.file_stem = format!("scene-{:02}", numbers[pick[0]]);
                            Some(p)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(new_params) = partial_retry {
                    out.push(self.queue.add(new_params).await);
                    continue;
                }
            }
            if let Some(again) = self.queue.retry(&id).await {
                out.push(again);
            }
        }
        if out.is_empty() {
            return Err("Nothing to retry: no failed jobs, and no batch with failed images.".to_string());
        }
        Ok(json!({ "jobs": out }))
    }

    pub async fn assets(&self, args: Value) -> Result<Value, String> {
        if self.queue.busy().await {
            return Err(BUSY_MSG.to_string());
        }
        let kind = args.get("kind").and_then(|v| v.as_str());
        let list: Vec<Value> = list_assets()
            .await?
            .into_iter()
            .filter(|a| kind.map(|k| a.kind == k).unwrap_or(true))
            .map(|a| json!({ "name": a.name, "kind": a.kind }))
            .collect();
        Ok(Value::Array(list))
    }

    pub async fn download(&self, args: Value) -> Result<Value, String> {
        if self.queue.busy().await {
            return Err(BUSY_MSG.to_string());
        }
        let project = args.get("project").and_then(|v| v.as_str()).ok_or("Missing project")?;
        let assets: Vec<String> = serde_json::from_value(
            args.get("assets").cloned().ok_or("Missing assets")?,
        )
        .map_err(|e| format!("Invalid assets: {}", e))?;
        let quality = args.get("quality").and_then(|v| v.as_str()).unwrap_or("original");
        let dir = project_dir(project);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let clip_re = Regex::new(r"^clip-(\d+)").unwrap();
        let mut next: usize = 1;
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if let Some(cap) = clip_re.captures(name) {
                        if let Ok(n) = cap[1].parse::<usize>() {
                            next = next.max(n + 1);
                        }
                    }
                }
            }
        }
        let mut files = Vec::new();
        for name in assets {
            let stem = dir.join(format!("clip-{:02}", next));
            next += 1;
            match download_asset(&name, &stem.to_string_lossy(), quality).await {
                Ok(dl) => files.extend(dl),
                Err(e) => {
                    return Err(format!("{} (downloaded so far: {})", e, files.len()));
                }
            }
        }
        Ok(json!({ "dir": dir.to_string_lossy(), "files": files }))
    }

    pub async fn assemble_cmd(&self, args: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        struct AssIn {
            project: String,
            clips: Option<Vec<String>>,
            music: Option<String>,
            #[serde(default = "def_mvol")]
            music_volume: f64,
            #[serde(default = "def_cvol")]
            clip_volume: f64,
            voiceover: Option<String>,
            voice_lines: Option<Vec<VoiceLine>>,
            #[serde(default = "def_out")]
            output_name: String,
            #[serde(default = "def_true")]
            hold_last_frame: bool,
        }
        fn def_mvol() -> f64 { 0.25 }
        fn def_cvol() -> f64 { 1.0 }
        fn def_out() -> String { "final".to_string() }
        fn def_true() -> bool { true }

        let input: AssIn = serde_json::from_value(args).map_err(|e| format!("Invalid assemble args: {}", e))?;
        let dir = project_dir(&input.project);
        if let Some(ref lines) = input.voice_lines {
            if !lines.is_empty() {
                fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let voice_path = dir.join(format!("{}-voice.wav", sanitize_name(&input.output_name)));
                let track = voice_track(lines, &voice_path).await?;
                let film = assemble(AssembleOptions {
                    dir,
                    clips: input.clips,
                    music: input.music,
                    music_volume: input.music_volume,
                    clip_volume: input.clip_volume,
                    voiceover: Some(track.file.clone()),
                    output_name: input.output_name,
                    hold_last_frame: input.hold_last_frame,
                })
                .await?;
                let mut obj = serde_json::to_value(film).unwrap();
                obj["voice"] = serde_json::to_value(track).unwrap();
                return Ok(obj);
            }
        }
        let film = assemble(AssembleOptions {
            dir,
            clips: input.clips,
            music: input.music,
            music_volume: input.music_volume,
            clip_volume: input.clip_volume,
            voiceover: input.voiceover,
            output_name: input.output_name,
            hold_last_frame: input.hold_last_frame,
        })
        .await?;
        Ok(serde_json::to_value(film).unwrap())
    }

    pub async fn transcribe_cmd(&self, args: Value) -> Result<Value, String> {
        let video = args.get("video").and_then(|v| v.as_str()).ok_or("Missing video")?;
        let language = args.get("language").and_then(|v| v.as_str()).unwrap_or("auto");
        let include_words = args.get("words").and_then(|v| v.as_bool()).unwrap_or(true);
        let t = transcribe(video, language).await?;
        let mut obj = json!({
            "text": t.text,
            "word_count": t.words.len(),
            "language": t.language,
            "model": t.model,
        });
        if include_words {
            let ws: Vec<Value> = t
                .words
                .iter()
                .map(|w| {
                    json!({
                        "text": w.text,
                        "start": (w.start * 100.0).round() / 100.0,
                        "end": (w.end * 100.0).round() / 100.0,
                    })
                })
                .collect();
            obj["words"] = Value::Array(ws);
        }
        Ok(obj)
    }

    fn parse_caption_opts(args: &Value) -> Result<(String, CaptionOptions), String> {
        let video = args
            .get("video")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("Missing video")?
            .to_string();
        let style = args
            .get("style")
            .and_then(|v| v.as_str())
            .unwrap_or("bold")
            .to_string();
        let position = match args.get("position") {
            Some(Value::Number(n)) => CaptionPosition::Percent(n.as_f64().unwrap_or(80.0)),
            Some(Value::String(s)) => CaptionPosition::Preset(s.clone()),
            _ => CaptionPosition::Preset("bottom".to_string()),
        };
        let size = match args.get("size") {
            Some(Value::Number(n)) => CaptionSize::Percent(n.as_f64().unwrap_or(100.0)),
            Some(Value::String(s)) => CaptionSize::Preset(s.clone()),
            _ => CaptionSize::Preset("medium".to_string()),
        };
        let color = args.get("color").and_then(|v| v.as_str()).map(|s| s.to_string());
        let letters = args.get("letters").and_then(|v| v.as_str()).map(|s| s.to_string());
        let names = args
            .get("names")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok());
        let lead = args.get("lead").and_then(|v| v.as_f64());
        let text = args.get("text").and_then(|v| v.as_str()).map(|s| s.to_string());
        let language = args
            .get("language")
            .and_then(|v| v.as_str())
            .unwrap_or("auto")
            .to_string();
        Ok((
            video,
            CaptionOptions {
                style,
                position,
                size,
                color,
                letters,
                names,
                lead,
                text,
                language,
            },
        ))
    }

    pub async fn caption_preview(&self, args: Value) -> Result<Value, String> {
        let (video, opts) = Self::parse_caption_opts(&args)?;
        preview_captions(&video, &opts).await
    }

    pub async fn captions_cmd(&self, args: Value) -> Result<Value, String> {
        let (video, opts) = Self::parse_caption_opts(&args)?;
        let project = args.get("project").and_then(|v| v.as_str());
        let dir = if let Some(p) = project {
            project_dir(p)
        } else {
            let parent = Path::new(&video).parent().unwrap_or_else(|| Path::new("."));
            if inside_dir(Path::new(&video), &output_root()) {
                parent.to_path_buf()
            } else {
                project_dir("Captions")
            }
        };
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let out = captioned_name(&dir, &video);
        burn_captions(&video, &opts, &out).await
    }

    pub async fn outputs(&self) -> Result<Value, String> {
        let root = output_root();
        if !root.exists() {
            return Ok(json!({ "root": root.to_string_lossy(), "projects": [] }));
        }
        let media_re = Regex::new(r"(?i)\.(mp4|webm|mov|gif|jpe?g|png|webp|m4a|mp3|wav|aiff?)$").unwrap();
        let vid_re = Regex::new(r"(?i)\.(mp4|webm|mov)$").unwrap();
        let aud_re = Regex::new(r"(?i)\.(m4a|mp3|wav|aiff?)$").unwrap();

        let mut projects: Vec<(u128, Value)> = Vec::new();
        if let Ok(entries) = fs::read_dir(&root) {
            for e in entries.flatten() {
                let dir = e.path();
                if !dir.is_dir() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                let mut files: Vec<(String, Value, u128)> = Vec::new();
                if let Ok(fentries) = fs::read_dir(&dir) {
                    for fe in fentries.flatten() {
                        let fname = fe.file_name().to_string_lossy().into_owned();
                        if !media_re.is_match(&fname) || fname.ends_with("-lastframe.jpg") {
                            continue;
                        }
                        let fpath = fe.path();
                        let mtime = fs::metadata(&fpath)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_millis())
                            .unwrap_or(0);
                        let kind = if vid_re.is_match(&fname) {
                            "video"
                        } else if aud_re.is_match(&fname) {
                            "audio"
                        } else {
                            "image"
                        };
                        files.push((
                            fname.clone(),
                            json!({
                                "name": fname,
                                "path": fpath.to_string_lossy(),
                                "kind": kind,
                                "mtime": mtime as u64,
                            }),
                            mtime,
                        ));
                    }
                }
                if files.is_empty() {
                    continue;
                }
                files.sort_by(|a, b| a.0.cmp(&b.0));
                let max_m = files.iter().map(|x| x.2).max().unwrap_or(0);
                let fvals: Vec<Value> = files.into_iter().map(|x| x.1).collect();
                projects.push((
                    max_m,
                    json!({
                        "name": name,
                        "dir": dir.to_string_lossy(),
                        "files": fvals,
                        "mtime": max_m as u64,
                    }),
                ));
            }
        }
        projects.sort_by(|a, b| b.0.cmp(&a.0));
        let proj_vals: Vec<Value> = projects.into_iter().map(|x| x.1).collect();
        Ok(json!({ "root": root.to_string_lossy(), "projects": proj_vals }))
    }

    pub async fn agent(&self, args: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        struct AgentIn {
            project: String,
            scenes: Vec<String>,
            #[serde(default = "def_ar")]
            aspect_ratio: String,
            download_quality: Option<String>,
            references: Option<Vec<AgentRef>>,
            scene_references: Option<Vec<Vec<String>>>,
        }
        fn def_ar() -> String { "16:9".to_string() }

        let input: AgentIn = serde_json::from_value(args).map_err(|e| format!("Invalid agent args: {}", e))?;
        if input.scenes.is_empty() || input.scenes.len() > 50 {
            return Err("scenes must have 1..=50 items.".to_string());
        }
        if let Some(ref sr) = input.scene_references {
            if sr.len() != input.scenes.len() {
                return Err(format!(
                    "scene_references has {} entries for {} scenes; give one list per scene (empty for none).",
                    sr.len(),
                    input.scenes.len()
                ));
            }
        }
        let known: HashSet<String> = input
            .references
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|r| r.name.to_ascii_lowercase())
            .collect();
        if let Some(ref sr) = input.scene_references {
            let mut unknown = Vec::new();
            for list in sr {
                for n in list {
                    if !known.contains(&n.to_ascii_lowercase()) && !unknown.contains(n) {
                        unknown.push(n.clone());
                    }
                }
            }
            if !unknown.is_empty() {
                return Err(format!(
                    "scene_references names {}, which is not in references.",
                    unknown.iter().map(|n| format!("\"{}\"", n)).collect::<Vec<_>>().join(", ")
                ));
            }
        }
        for r in input.references.as_deref().unwrap_or(&[]) {
            if !r.image.starts_with("asset:") && !Path::new(&r.image).exists() {
                return Err(format!("Reference image not found: {}", r.image));
            }
        }
        let out_dir = project_dir(&input.project);
        let stem = self.next_stem(&out_dir, "scene").await;
        let has_refs = input.references.as_ref().map(|r| !r.is_empty()).unwrap_or(false);
        let job = self
            .queue
            .add(SceneParams {
                prompt: format!("Agent batch: {} images", input.scenes.len()),
                kind: "image".to_string(),
                max_credits: 0,
                duration: None,
                resolution: None,
                model: None,
                aspect_ratio: Some(input.aspect_ratio),
                variants: None,
                first_frame: None,
                last_frame: None,
                reference_images: None,
                chain_from: None,
                reference_from: None,
                edit_asset: None,
                agent_scenes: Some(input.scenes),
                agent_numbers: None,
                agent_refs: if has_refs { input.references } else { None },
                agent_scene_refs: if has_refs { input.scene_references } else { None },
                agent_ref_assets: None,
                continue_from: None,
                attach: None,
                continue_mode: None,
                retries: Some(1),
                download_quality: input.download_quality,
                output_dir: out_dir.to_string_lossy().into_owned(),
                file_stem: stem,
            })
            .await;
        Ok(json!({ "output_dir": out_dir.to_string_lossy(), "jobs": [job] }))
    }

    pub async fn edit(&self, args: Value) -> Result<Value, String> {
        let project = args.get("project").and_then(|v| v.as_str()).ok_or("Missing project")?;
        let asset = args.get("asset").and_then(|v| v.as_str()).ok_or("Missing asset")?;
        let prompt = args.get("prompt").and_then(|v| v.as_str()).ok_or("Missing prompt")?;
        if args.get("acknowledge_cost").and_then(|v| v.as_bool()) != Some(true) {
            return Err("acknowledge_cost must be true.".to_string());
        }
        let dq = args.get("download_quality").and_then(|v| v.as_str()).map(|s| s.to_string());
        let out_dir = project_dir(project);
        let stem = self.next_stem(&out_dir, "edit").await;
        let job = self
            .queue
            .add(SceneParams {
                prompt: prompt.to_string(),
                kind: "video".to_string(),
                max_credits: 0,
                duration: None,
                resolution: None,
                model: None,
                aspect_ratio: None,
                variants: None,
                first_frame: None,
                last_frame: None,
                reference_images: None,
                chain_from: None,
                reference_from: None,
                edit_asset: Some(asset.to_string()),
                agent_scenes: None,
                agent_numbers: None,
                agent_refs: None,
                agent_scene_refs: None,
                agent_ref_assets: None,
                continue_from: None,
                attach: None,
                continue_mode: None,
                retries: Some(1),
                download_quality: dq,
                output_dir: out_dir.to_string_lossy().into_owned(),
                file_stem: stem,
            })
            .await;
        Ok(json!({ "output_dir": out_dir.to_string_lossy(), "jobs": [job] }))
    }

    pub async fn continue_shot(&self, args: Value) -> Result<Value, String> {
        let project = args.get("project").and_then(|v| v.as_str()).ok_or("Missing project")?;
        let from_asset = args.get("from_asset").and_then(|v| v.as_str()).ok_or("Missing from_asset")?;
        let prompt = args.get("prompt").and_then(|v| v.as_str()).ok_or("Missing prompt")?;
        if args.get("acknowledge_cost").and_then(|v| v.as_bool()) != Some(true) {
            return Err("acknowledge_cost must be true.".to_string());
        }
        let attach: Option<Vec<String>> = args
            .get("attach")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let aspect_ratio = args
            .get("aspect_ratio")
            .and_then(|v| v.as_str())
            .unwrap_or("16:9")
            .to_string();
        let mode = args
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("exact")
            .to_string();
        let dq = args.get("download_quality").and_then(|v| v.as_str()).map(|s| s.to_string());
        let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);

        if !force {
            let word_re = Regex::new(r"[a-z0-9]{4,}").unwrap();
            let src_low = from_asset.to_ascii_lowercase();
            let src_words: HashSet<&str> = word_re.find_iter(&src_low).map(|m| m.as_str()).collect();
            let recent = list_assets().await?;
            for a in recent.into_iter().take(6).filter(|a| a.kind == "video") {
                let n = a.name.to_ascii_lowercase();
                if n != src_low
                    && !n.starts_with(&src_low)
                    && word_re.find_iter(&n).any(|m| src_words.contains(m.as_str()))
                {
                    return Err(format!(
                        "Flow already holds a recent clip called \"{}\", which looks like a continuation of \"{}\" that may have just been generated and charged for. Check it with flow_assets / flow_download before spending again. Pass force: true if you really do want another take.",
                        a.name, from_asset
                    ));
                }
            }
        }
        let out_dir = project_dir(project);
        let stem = self.next_stem(&out_dir, "shot").await;
        let job = self
            .queue
            .add(SceneParams {
                prompt: prompt.to_string(),
                kind: "video".to_string(),
                max_credits: 0,
                duration: None,
                resolution: None,
                model: None,
                aspect_ratio: Some(aspect_ratio),
                variants: None,
                first_frame: None,
                last_frame: None,
                reference_images: None,
                chain_from: None,
                reference_from: None,
                edit_asset: None,
                agent_scenes: None,
                agent_numbers: None,
                agent_refs: None,
                agent_scene_refs: None,
                agent_ref_assets: None,
                continue_from: Some(from_asset.to_string()),
                attach,
                continue_mode: Some(mode),
                retries: Some(1),
                download_quality: dq,
                output_dir: out_dir.to_string_lossy().into_owned(),
                file_stem: stem,
            })
            .await;
        Ok(json!({ "output_dir": out_dir.to_string_lossy(), "jobs": [job] }))
    }

    pub async fn discard(&self, args: Value) -> Result<Value, String> {
        let p = args.get("path").and_then(|v| v.as_str()).ok_or("Missing path")?;
        let target = PathBuf::from(p);
        if !target.exists() {
            return Err("That file is already gone.".to_string());
        }
        if !inside_dir(&target, &output_root()) {
            return Err("Only things inside your films folder can be moved to the bin from here.".to_string());
        }
        let to = move_to_bin(&target)?;
        Ok(json!({
            "trashed": target.to_string_lossy(),
            "to": to,
            "bin": BIN,
        }))
    }

    pub async fn trash(&self, args: Value) -> Result<Value, String> {
        if self.queue.busy().await {
            return Err(BUSY_MSG.to_string());
        }
        let name = args.get("name").and_then(|v| v.as_str()).ok_or("Missing name")?;
        trash_asset(name).await
    }

    pub async fn character(&self, args: Value) -> Result<Value, String> {
        if self.queue.busy().await {
            return Err(BUSY_MSG.to_string());
        }
        let name = args.get("name").and_then(|v| v.as_str()).ok_or("Missing name")?.to_string();
        let describe = args.get("describe").and_then(|v| v.as_str()).map(|s| s.to_string());
        let image = args.get("image").and_then(|v| v.as_str()).map(|s| s.to_string());
        if image.is_none() && describe.is_none() {
            return Err("Pass either `describe` (Flow draws the portrait) or `image`.".to_string());
        }
        let aspect_ratio = args.get("aspect_ratio").and_then(|v| v.as_str()).map(|s| s.to_string());
        let personality = args.get("personality").and_then(|v| v.as_str()).map(|s| s.to_string());
        let voice = args.get("voice").and_then(|v| v.as_str()).map(|s| s.to_string());
        let mut made = create_character(CharacterParams {
            name: name.clone(),
            image,
            describe: describe.clone(),
            aspect_ratio,
            personality,
            voice,
        })
        .await?;
        if let Some(d) = describe {
            remember_character(&name, &d);
        }
        made["use_as"] = json!(format!("asset:{}", name));
        Ok(made)
    }

    pub async fn character_edit(&self, args: Value) -> Result<Value, String> {
        if self.queue.busy().await {
            return Err(BUSY_MSG.to_string());
        }
        let name = args.get("name").and_then(|v| v.as_str()).ok_or("Missing name")?;
        let change = args.get("change").and_then(|v| v.as_str());
        let look = args.get("look").and_then(|v| v.as_str());
        let mut out = edit_character(name, change).await?;
        if let Some(l) = look {
            remember_character(name, l);
        } else if let Some(ch) = change {
            let prev = character_look(name).unwrap_or_default();
            let clean = ch.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
            remember_character(
                name,
                format!("{} Changed since, and this wins over anything above: {}", prev, clean).trim(),
            );
        }
        out["use_as"] = json!(format!("asset:{}", name));
        Ok(out)
    }

    pub async fn characters(&self) -> Result<Value, String> {
        if self.queue.busy().await {
            return Err(BUSY_MSG.to_string());
        }
        let list: Vec<Value> = list_characters()
            .await?
            .into_iter()
            .map(|name| json!({ "name": name, "use_as": format!("asset:{}", name) }))
            .collect();
        Ok(Value::Array(list))
    }

    pub async fn set_key(&self, args: Value) -> Result<Value, String> {
        let key = args.get("key").and_then(|v| v.as_str()).ok_or("Missing key")?;
        save_gemini_key(key).await
    }

    pub async fn voices(&self) -> Result<Value, String> {
        let place = json!({
            "computer": COMPUTER,
            "bin": BIN,
            "local_engine": LOCAL_ENGINE,
            "platform": PLATFORM_NAME,
        });
        Ok(json!({
            "gemini": GEMINI_VOICES,
            "gemini_ready": gemini_key().is_some(),
            "mac": local_voices().await,
            "place": place,
        }))
    }

    pub async fn narrate(&self, args: Value) -> Result<Value, String> {
        let project = args.get("project").and_then(|v| v.as_str()).ok_or("Missing project")?;
        let engine = args.get("engine").and_then(|v| v.as_str()).unwrap_or("gemini");
        let text = args.get("text").and_then(|v| v.as_str()).ok_or("Missing text")?.trim();
        let voice = args.get("voice").and_then(|v| v.as_str()).unwrap_or("Charon");
        let style = args.get("style").and_then(|v| v.as_str());
        let out_dir = project_dir(project);
        fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
        let stem = self.next_stem(&out_dir, "narration").await;
        let target = out_dir.join(format!("{}.m4a", stem));
        let (output, duration) = if engine == "mac" {
            speak_locally(text, voice, &target).await?
        } else {
            speak_with_gemini(text, voice, &target, style).await?
        };
        Ok(json!({
            "output_dir": out_dir.to_string_lossy(),
            "credits": 0,
            "engine": engine,
            "voice": voice,
            "output": output,
            "duration": duration,
        }))
    }

    pub async fn techniques(&self, args: Value) -> Result<Value, String> {
        let category = args.get("category").and_then(|v| v.as_str());
        let list = techniques_by_category(category);
        Ok(serde_json::to_value(list).unwrap())
    }

    pub async fn projects(&self) -> Result<Value, String> {
        if self.queue.busy().await {
            return Err(BUSY_MSG.to_string());
        }
        list_projects().await
    }

    pub async fn project_switch(&self, args: Value) -> Result<Value, String> {
        if self.queue.busy().await {
            return Err(BUSY_MSG.to_string());
        }
        let project = args.get("project").and_then(|v| v.as_str());
        let create = args.get("create").and_then(|v| v.as_bool()).unwrap_or(false);
        switch_project(project, create).await
    }

    /// Zero-credit dry-run cost estimator for a list of scenes.
    pub async fn credits_estimate(&self, args: Value) -> Result<Value, String> {
        let scenes = args
            .get("scenes")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "scenes array is required.".to_string())?;
        let max_credits = args.get("max_credits").and_then(|v| v.as_i64()).unwrap_or(20);
        let budget = args.get("budget").and_then(|v| v.as_i64());

        let mut breakdown = Vec::with_capacity(scenes.len());
        let mut total_min: i64 = 0;
        let mut total_max: i64 = 0;
        let mut over_max_scenes: Vec<usize> = Vec::new();

        for (idx, s) in scenes.iter().enumerate() {
            let mode = s.get("mode").and_then(|v| v.as_str()).unwrap_or("video");
            let model = s
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or(if mode == "image" {
                    "Nano Banana 2"
                } else {
                    "Veo 3.1 - Fast"
                });
            let outputs = s.get("outputs").and_then(|v| v.as_i64()).unwrap_or(1).clamp(1, 4);
            let (unit_min, unit_max) = if mode == "image" {
                (0i64, 0i64)
            } else {
                let ml = model.to_ascii_lowercase();
                if ml.contains("quality") {
                    (100, 100)
                } else if ml.contains("lite") {
                    (10, 10)
                } else if ml.contains("omni") {
                    (7, 12)
                } else {
                    (20, 20)
                }
            };
            let scene_min = unit_min * outputs;
            let scene_max = unit_max * outputs;
            total_min += scene_min;
            total_max += scene_max;
            let exceeds = scene_max > max_credits;
            if exceeds {
                over_max_scenes.push(idx + 1);
            }
            breakdown.push(json!({
                "scene": idx + 1,
                "mode": mode,
                "model": model,
                "outputs": outputs,
                "estimated_credits_min": scene_min,
                "estimated_credits_max": scene_max,
                "exceeds_max_credits": exceeds
            }));
        }

        let within_budget = budget.map(|b| total_max <= b);
        Ok(json!({
            "scene_count": scenes.len(),
            "max_credits_per_scene": max_credits,
            "total_estimated_min": total_min,
            "total_estimated_max": total_max,
            "over_max_credits_scenes": over_max_scenes,
            "budget": budget,
            "within_budget": within_budget,
            "scenes": breakdown
        }))
    }

    /// Downloads multiple existing project assets into a local project folder, skipping existing files
    /// and isolating per-item errors so one failed asset never aborts the batch.
    pub async fn batch_download(&self, args: Value) -> Result<Value, String> {
        if self.queue.busy().await {
            return Err(BUSY_MSG.to_string());
        }
        let project = args
            .get("project")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "project is required.".to_string())?;
        let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("all");
        let resolution = args.get("resolution").and_then(|v| v.as_str()).unwrap_or("720p");
        let skip_existing = args.get("skip_existing").and_then(|v| v.as_bool()).unwrap_or(true);
        let dir = project_dir(project);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

        let titles: Vec<String> = if let Some(arr) = args.get("assets").and_then(|v| v.as_array()) {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        } else {
            let items = list_assets().await?;
            items
                .into_iter()
                .filter(|a| kind == "all" || a.kind.eq_ignore_ascii_case(kind))
                .map(|a| a.name)
                .collect()
        };

        let mut downloaded = Vec::new();
        let mut skipped = Vec::new();
        let mut failed = Vec::new();

        for (i, title) in titles.iter().enumerate() {
            let stem = format!("scene-{:02}-{}", i + 1, sanitize_name(title));
            if skip_existing {
                let already = fs::read_dir(&dir).ok().and_then(|rd| {
                    rd.filter_map(|e| e.ok()).find(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .starts_with(&stem)
                    })
                });
                if let Some(entry) = already {
                    skipped.push(json!({
                        "asset": title,
                        "path": entry.path().to_string_lossy().to_string()
                    }));
                    continue;
                }
            }
            let target_stem = dir.join(&stem).to_string_lossy().to_string();
            match download_asset(title, &target_stem, resolution).await {
                Ok(paths) => downloaded.push(json!({ "asset": title, "files": paths })),
                Err(err) => failed.push(json!({ "asset": title, "error": err })),
            }
        }

        Ok(json!({
            "project": project,
            "dir": dir.to_string_lossy().to_string(),
            "downloaded": downloaded,
            "skipped": skipped,
            "failed": failed
        }))
    }

    /// Self-healing session & queue recovery tool.
    pub async fn health_repair(&self, args: Value) -> Result<Value, String> {
        let reload = args.get("reload").and_then(|v| v.as_bool()).unwrap_or(false);
        let reset_stuck = args
            .get("reset_stuck_jobs")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let skip_browser = args
            .get("skip_browser")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let reset_count = if reset_stuck {
            self.queue.reset_stuck_jobs().await
        } else {
            0
        };

        let browser_report = if skip_browser {
            json!({ "skipped": true })
        } else {
            match crate::chrome::repair_flow_session(reload).await {
                Ok(v) => v,
                Err(e) => json!({ "repaired": false, "warning": e }),
            }
        };

        Ok(json!({
            "ok": true,
            "reset_stuck_jobs": reset_count,
            "queue_paused_reason": self.queue.paused_reason().await,
            "browser": browser_report
        }))
    }

}

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::platform::{ffmpeg_bin, ffprobe_bin, powershell, ps_quote, say_bin, FFMPEG_HINT, IS_WIN};
use crate::util::{sanitize_name, short_id};

#[derive(Debug, Clone)]
pub struct AssembleOptions {
    pub dir: PathBuf,
    pub clips: Option<Vec<String>>,
    pub music: Option<String>,
    pub music_volume: f64,
    pub clip_volume: f64,
    pub voiceover: Option<String>,
    pub output_name: String,
    pub hold_last_frame: bool,
}

#[derive(Debug, Clone)]
struct ClipInfo {
    width: u32,
    height: u32,
    duration: f64,
    has_audio: bool,
}

async fn probe(file: &str) -> Result<ClipInfo, String> {
    let base = Path::new(file)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(file);
    let out = Command::new(ffprobe_bin())
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,width,height:format=duration",
            "-of",
            "json",
            file,
        ])
        .output()
        .await
        .map_err(|_| {
            format!(
                "\"{}\" isn't a playable video - it may be an unfinished download or a ZIP of several clips. Remove it, or pick other clips.",
                base
            )
        })?;
    if !out.status.success() {
        return Err(format!(
            "\"{}\" isn't a playable video - it may be an unfinished download or a ZIP of several clips. Remove it, or pick other clips.",
            base
        ));
    }
    let data: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let streams = data
        .get("streams")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("{} has no streams.", file))?;
    let video = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("video"));
    let width = video
        .and_then(|v| v.get("width"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let height = video
        .and_then(|v| v.get("height"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    if width == 0 || height == 0 {
        return Err(format!("{} has no video stream.", file));
    }
    let duration = data
        .pointer("/format/duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let has_audio = streams
        .iter()
        .any(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("audio"));
    Ok(ClipInfo {
        width,
        height,
        duration,
        has_audio,
    })
}

fn default_clips(dir: &Path) -> Result<Vec<String>, String> {
    if !dir.exists() {
        let base = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        return Err(format!(
            "There's no \"{}\" folder in your films yet. Add clips with \"Upload a video\" or \"From my films\", or type the name of a folder that already has clips in it.",
            base
        ));
    }
    let mut files: Vec<String> = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|f| {
            let low = f.to_ascii_lowercase();
            low.ends_with(".mp4") && !low.starts_with("narration-")
        })
        .collect();
    files.sort();
    let num_re = Regex::new(r"(?i)^((?:scene|clip|edit)-\d+)(-v\d+)?\.mp4$").unwrap();
    let mut numbered: BTreeMap<String, String> = BTreeMap::new();
    for f in &files {
        if let Some(cap) = num_re.captures(f) {
            let key = cap[1].to_string();
            numbered
                .entry(key)
                .or_insert_with(|| dir.join(f).to_string_lossy().into_owned());
        }
    }
    if !numbered.is_empty() {
        return Ok(numbered.into_values().collect());
    }
    let mut with_mtime: Vec<(String, std::time::SystemTime)> = files
        .into_iter()
        .map(|f| {
            let p = dir.join(&f);
            let t = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (p.to_string_lossy().into_owned(), t)
        })
        .collect();
    with_mtime.sort_by_key(|(_, t)| *t);
    Ok(with_mtime.into_iter().map(|(p, _)| p).collect())
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalVoice {
    pub name: String,
    pub description: String,
}

pub async fn local_voices() -> Vec<LocalVoice> {
    if IS_WIN {
        let script = "Add-Type -AssemblyName System.Speech; (New-Object System.Speech.Synthesis.SpeechSynthesizer).GetInstalledVoices() | Where-Object { $_.Enabled } | ForEach-Object { $_.VoiceInfo.Name + '|' + $_.VoiceInfo.Culture.Name }";
        if let Ok(out) = powershell(script) {
            return out
                .lines()
                .filter_map(|l| {
                    let mut it = l.trim().split('|');
                    let name = it.next()?.trim();
                    let culture = it.next()?.trim();
                    if !name.is_empty() && culture.to_ascii_lowercase().starts_with("en-") {
                        Some(LocalVoice {
                            name: name.to_string(),
                            description: format!("{} · Windows, free", culture),
                        })
                    } else {
                        None
                    }
                })
                .collect();
        }
        return Vec::new();
    }
    let out = match Command::new(say_bin()).args(["-v", "?"]).output().await {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return Vec::new(),
    };
    let line_re = Regex::new(r"^(.+?)\s{2,}(\w{2}_\w{2})\s+#\s*(.*)$").unwrap();
    let skip_re = Regex::new(r"^(Bad News|Bahh|Bells|Boing|Bubbles|Cellos|Good News|Jester|Organ|Superstar|Trinoids|Whisper|Wobble|Zarvox|Albert|Fred|Grandma|Grandpa|Junior|Kathy|Princess|Ralph|Rocko|Shelley|Sandy|Eddy|Flo|Reed|Rishi)").unwrap();
    out.lines()
        .filter_map(|line| {
            let cap = line_re.captures(line)?;
            let name = cap[1].trim();
            let loc = &cap[2];
            if !loc.starts_with("en_") || skip_re.is_match(name) {
                return None;
            }
            Some(LocalVoice {
                name: name.to_string(),
                description: format!("{} · macOS, free", loc.replace('_', "-")),
            })
        })
        .collect()
}

pub async fn speak_locally(
    text: &str,
    voice: &str,
    target: &Path,
) -> Result<(String, f64), String> {
    let raw = target.with_extension(if IS_WIN { "wav" } else { "aiff" });
    let raw_s = raw.to_string_lossy().into_owned();
    let target_s = target.to_string_lossy().into_owned();
    if IS_WIN {
        let line_file = target.with_extension("line.txt");
        fs::write(&line_file, text).map_err(|e| e.to_string())?;
        let lf_s = line_file.to_string_lossy().into_owned();
        let script = format!(
            "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.SelectVoice({}); $s.SetOutputToWaveFile({}); $s.Speak([System.IO.File]::ReadAllText({}, [System.Text.Encoding]::UTF8)); $s.Dispose()",
            ps_quote(voice),
            ps_quote(&raw_s),
            ps_quote(&lf_s)
        );
        let res = powershell(&script);
        let _ = fs::remove_file(&line_file);
        res?;
    } else {
        let out = Command::new(say_bin())
            .args(["-v", voice, "-r", "168", "-o", &raw_s, text])
            .output()
            .await
            .map_err(|e| format!("say command failed: {}", e))?;
        if !out.status.success() {
            return Err(format!(
                "say failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    let ff = Command::new(ffmpeg_bin())
        .args([
            "-y",
            "-i",
            &raw_s,
            "-af",
            "highpass=f=80,acompressor=threshold=-18dB:ratio=3:attack=5:release=120,loudnorm=I=-16:TP=-1.5:LRA=11",
            "-ar",
            "48000",
            "-ac",
            "2",
            &target_s,
        ])
        .output()
        .await;
    let _ = fs::remove_file(&raw);
    let ff = ff.map_err(|e| format!("ffmpeg failed: {}", e))?;
    if !ff.status.success() {
        return Err(format!(
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&ff.stderr).trim()
        ));
    }
    let pr = Command::new(ffprobe_bin())
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
            &target_s,
        ])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let duration: f64 = String::from_utf8_lossy(&pr.stdout)
        .trim()
        .parse()
        .unwrap_or(0.0);
    Ok((target_s, duration))
}

#[derive(Debug, Clone, Deserialize)]
pub struct VoiceLine {
    pub file: String,
    pub from: Option<f64>,
    pub to: Option<f64>,
    pub at: f64,
    pub max_seconds: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlacedLine {
    pub at: f64,
    pub seconds: f64,
    pub speed: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceTrackResult {
    pub file: String,
    pub lines: Vec<PlacedLine>,
    pub warnings: Vec<String>,
}

pub async fn voice_track(lines: &[VoiceLine], out: &Path) -> Result<VoiceTrackResult, String> {
    if lines.is_empty() {
        return Err("No voice lines given.".to_string());
    }
    let work = env::temp_dir().join(format!("flow-voice-{}", short_id()));
    fs::create_dir_all(&work).map_err(|e| e.to_string())?;

    let result = async {
        let quiet = |keep: f64| {
            format!(
                "silenceremove=start_periods=1:start_threshold=-42dB:start_silence={}",
                keep
            )
        };
        let mut cuts: Vec<(String, f64)> = Vec::with_capacity(lines.len());
        for (i, l) in lines.iter().enumerate() {
            if !Path::new(&l.file).exists() {
                return Err(format!("File not found: {}", l.file));
            }
            let from = l.from.unwrap_or(0.0).max(0.0);
            let trim = match l.to {
                Some(to) => format!("atrim=start={:.3}:end={:.3}", from, to),
                None => format!("atrim=start={:.3}", from),
            };
            let cut = work.join(format!("line-{}.wav", i + 1));
            let cut_s = cut.to_string_lossy().into_owned();
            let af = format!(
                "{},asetpts=PTS-STARTPTS,aresample=48000,aformat=channel_layouts=stereo,{},areverse,{},areverse",
                trim,
                quiet(0.04),
                quiet(0.08)
            );
            let ff = Command::new(ffmpeg_bin())
                .args([
                    "-v", "error", "-y", "-i", &l.file, "-vn", "-af", &af, "-c:a", "pcm_s16le",
                    &cut_s,
                ])
                .output()
                .await
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        format!("ffmpeg is not installed ({}).", FFMPEG_HINT)
                    } else {
                        format!("Could not cut voice line {}: {}", i + 1, e)
                    }
                })?;
            if !ff.status.success() {
                let err = String::from_utf8_lossy(&ff.stderr);
                let tail = &err[err.len().saturating_sub(300)..];
                return Err(format!("Could not cut voice line {}: {}", i + 1, tail));
            }
            let pr = Command::new(ffprobe_bin())
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "csv=p=0",
                    &cut_s,
                ])
                .output()
                .await
                .map_err(|e| e.to_string())?;
            let seconds: f64 = String::from_utf8_lossy(&pr.stdout)
                .trim()
                .parse()
                .unwrap_or(0.0);
            if !(seconds > 0.05) {
                return Err(format!(
                    "Voice line {} has no speech in it (from {}{}).",
                    i + 1,
                    from,
                    l.to.map(|t| format!(" to {}", t)).unwrap_or_default()
                ));
            }
            cuts.push((cut_s, seconds));
        }

        let mut args: Vec<String> = vec!["-y".to_string()];
        let mut filters: Vec<String> = Vec::with_capacity(lines.len() + 1);
        let mut placed: Vec<PlacedLine> = Vec::with_capacity(lines.len());

        for (i, l) in lines.iter().enumerate() {
            let (ref cut_file, cut_sec) = cuts[i];
            let speed = match l.max_seconds {
                Some(max_s) if cut_sec > max_s => (cut_sec / max_s).min(1.25),
                _ => 1.0,
            };
            let seconds = cut_sec / speed;
            let delay = (l.at.max(0.0) * 1000.0).round() as u64;
            args.push("-i".to_string());
            args.push(cut_file.clone());
            let tempo = if speed > 1.001 {
                format!("atempo={:.3},", speed)
            } else {
                String::new()
            };
            filters.push(format!(
                "[{}:a]{}loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000,afade=t=in:d=0.02,afade=t=out:st={:.3}:d=0.04,adelay={}|{}[l{}]",
                i,
                tempo,
                (seconds - 0.04).max(0.0),
                delay,
                delay,
                i
            ));
            placed.push(PlacedLine {
                at: l.at,
                seconds: (seconds * 100.0).round() / 100.0,
                speed: (speed * 1000.0).round() / 1000.0,
            });
        }

        let mut warnings = Vec::new();
        for i in 0..placed.len() {
            if let Some(next) = placed.get(i + 1) {
                if placed[i].at + placed[i].seconds > next.at + 0.02 {
                    warnings.push(format!(
                        "Line {} runs {:.2} s into line {}.",
                        i + 1,
                        placed[i].at + placed[i].seconds - next.at,
                        i + 2
                    ));
                }
            }
            if let Some(max_s) = lines[i].max_seconds {
                if placed[i].seconds > max_s + 0.02 {
                    warnings.push(format!(
                        "Line {} still needs {} s after speeding up as far as sounds natural (1.25x).",
                        i + 1,
                        placed[i].seconds
                    ));
                }
            }
        }

        if lines.len() > 1 {
            let labels: String = (0..lines.len()).map(|i| format!("[l{}]", i)).collect();
            filters.push(format!(
                "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0[a]",
                labels,
                lines.len()
            ));
        } else {
            filters.push("[l0]anull[a]".to_string());
        }

        let out_s = out.to_string_lossy().into_owned();
        args.extend([
            "-filter_complex".to_string(),
            filters.join(";"),
            "-map".to_string(),
            "[a]".to_string(),
            "-c:a".to_string(),
            "pcm_s16le".to_string(),
            out_s.clone(),
        ]);

        let ff = Command::new(ffmpeg_bin())
            .args(&args)
            .output()
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    format!("ffmpeg is not installed ({}).", FFMPEG_HINT)
                } else {
                    format!("ffmpeg could not build the voice track: {}", e)
                }
            })?;
        if !ff.status.success() {
            let err = String::from_utf8_lossy(&ff.stderr);
            let tail = &err[err.len().saturating_sub(400)..];
            return Err(format!("ffmpeg could not build the voice track: {}", tail));
        }
        Ok(VoiceTrackResult {
            file: out_s,
            lines: placed,
            warnings,
        })
    }
    .await;

    let _ = fs::remove_dir_all(&work);
    result
}

#[derive(Debug, Clone, Serialize)]
pub struct AssembleResult {
    pub output: String,
    pub clips: Vec<String>,
    pub duration: f64,
    pub held_last_frame: f64,
}

pub async fn assemble(o: AssembleOptions) -> Result<AssembleResult, String> {
    if o.clips.as_ref().map(|c| !c.is_empty()).unwrap_or(false) {
        fs::create_dir_all(&o.dir).map_err(|e| e.to_string())?;
    }
    let clean_name = sanitize_name(&o.output_name);
    let file_name = if clean_name.ends_with(".mp4") {
        clean_name
    } else {
        format!("{}.mp4", clean_name)
    };
    let out_path = o.dir.join(file_name);
    let out_s = out_path.to_string_lossy().into_owned();

    let raw_clips = match o.clips {
        Some(c) if !c.is_empty() => c,
        _ => default_clips(&o.dir)?,
    };
    let clips: Vec<String> = raw_clips.into_iter().filter(|c| c != &out_s).collect();
    if clips.is_empty() {
        return Err(format!(
            "No clips found in {}. Generate or download a clip first, or pass clips explicitly.",
            o.dir.display()
        ));
    }
    for f in &clips {
        if !Path::new(f).exists() {
            return Err(format!("File not found: {}", f));
        }
    }
    if let Some(ref m) = o.music {
        if !Path::new(m).exists() {
            return Err(format!("File not found: {}", m));
        }
    }
    if let Some(ref v) = o.voiceover {
        if !Path::new(v).exists() {
            return Err(format!("File not found: {}", v));
        }
    }

    // Probe all clips in parallel using Tokio tasks for maximum throughput.
    let mut handles = Vec::with_capacity(clips.len());
    for c in &clips {
        let c_owned = c.clone();
        handles.push(tokio::spawn(async move { probe(&c_owned).await }));
    }
    let mut infos = Vec::with_capacity(clips.len());
    for h in handles {
        let info = h.await.map_err(|e| e.to_string())??;
        infos.push(info);
    }

    let total_clip_dur: f64 = infos.iter().map(|i| i.duration).sum();
    let mut hold = 0.0f64;
    if o.hold_last_frame {
        if let Some(ref vo) = o.voiceover {
            let pr = Command::new(ffprobe_bin())
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "csv=p=0",
                    vo,
                ])
                .output()
                .await
                .map_err(|e| e.to_string())?;
            let vo_dur: f64 = String::from_utf8_lossy(&pr.stdout)
                .trim()
                .parse()
                .unwrap_or(0.0);
            hold = (vo_dur + 0.6 - total_clip_dur).max(0.0);
        }
    }

    // Extreme performance fast path: zero-copy stream concat (-c copy) when no re-encode/mix is needed.
    // Self-heals automatically: if stream copy fails for any codec/timebase mismatch, falls through to full re-encode.
    let same_dims_audio = infos.windows(2).all(|w| {
        w[0].width == w[1].width && w[0].height == w[1].height && w[0].has_audio == w[1].has_audio
    });
    let can_fast_copy = o.music.is_none()
        && o.voiceover.is_none()
        && hold < 0.05
        && (o.clip_volume - 1.0).abs() < 0.01
        && same_dims_audio
        && !clips.is_empty();
    if can_fast_copy {
        let list_path = o.dir.join(format!(".concat-{}.txt", crate::util::short_id()));
        let mut list_body = String::new();
        for c in &clips {
            let escaped = c.replace('\'', "'\\''");
            list_body.push_str(&format!("file '{}'\n", escaped));
        }
        if fs::write(&list_path, &list_body).is_ok() {
            let ff_copy = Command::new(ffmpeg_bin())
                .args([
                    "-y",
                    "-f",
                    "concat",
                    "-safe",
                    "0",
                    "-i",
                    &list_path.to_string_lossy(),
                    "-c",
                    "copy",
                    "-movflags",
                    "+faststart",
                    &out_s,
                ])
                .output()
                .await;
            let _ = fs::remove_file(&list_path);
            let fast_copy_ok = ff_copy
                .as_ref()
                .map(|o| o.status.success() && out_path.is_file() && fs::metadata(&out_path).map(|m| m.len() > 256).unwrap_or(false))
                .unwrap_or(false);
            if fast_copy_ok {
                let final_dur = probe(&out_s).await.map(|i| i.duration).unwrap_or(total_clip_dur);
                return Ok(AssembleResult {
                    output: out_s,
                    clips,
                    duration: (final_dur * 100.0).round() / 100.0,
                    held_last_frame: 0.0,
                });
            }
        }
    }

    let (width, height) = infos
        .iter()
        .max_by_key(|i| (i.width as u64) * (i.height as u64))
        .map(|i| (i.width, i.height))
        .unwrap_or((1280, 720));

    let mut args: Vec<String> = vec!["-y".to_string()];
    for clip in &clips {
        args.push("-i".to_string());
        args.push(clip.clone());
    }

    let mut filters: Vec<String> = Vec::new();
    let clip_vol = o.clip_volume.clamp(0.0, 1.0);
    let last_idx = infos.len() - 1;
    for (i, info) in infos.iter().enumerate() {
        let freeze = if hold > 0.05 && i == last_idx {
            format!(",tpad=stop_mode=clone:stop_duration={:.2}", hold)
        } else {
            String::new()
        };
        filters.push(format!(
            "[{}:v]scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=24{}[v{}]",
            i, width, height, width, height, freeze, i
        ));
        if info.has_audio {
            let pad = if hold > 0.05 && i == last_idx {
                format!(",apad=pad_dur={:.2}", hold)
            } else {
                String::new()
            };
            filters.push(format!(
                "[{}:a]aresample=48000,aformat=channel_layouts=stereo,volume={}{}[a{}]",
                i, clip_vol, pad, i
            ));
        } else {
            let dur = info.duration + if i == last_idx { hold } else { 0.0 };
            filters.push(format!(
                "anullsrc=r=48000:cl=stereo,atrim=duration={:.2}[a{}]",
                dur, i
            ));
        }
    }
    let concat_in: String = (0..infos.len()).map(|i| format!("[v{}][a{}]", i, i)).collect();
    filters.push(format!(
        "{}concat=n={}:v=1:a=1[v][clipaudio]",
        concat_in,
        clips.len()
    ));

    let mut mix: Vec<&str> = vec!["[clipaudio]"];
    let mut input_idx = clips.len();
    if let Some(ref m) = o.music {
        args.extend(["-stream_loop".to_string(), "-1".to_string(), "-i".to_string(), m.clone()]);
        filters.push(format!(
            "[{}:a]aresample=48000,aformat=channel_layouts=stereo,volume={}[music]",
            input_idx, o.music_volume
        ));
        mix.push("[music]");
        input_idx += 1;
    }
    if let Some(ref vo) = o.voiceover {
        args.extend(["-i".to_string(), vo.clone()]);
        filters.push(format!(
            "[{}:a]aresample=48000,aformat=channel_layouts=stereo[vo]",
            input_idx
        ));
        mix.push("[vo]");
    }
    if mix.len() > 1 {
        filters.push(format!(
            "{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0[a]",
            mix.concat(),
            mix.len()
        ));
    } else {
        filters.push("[clipaudio]anull[a]".to_string());
    }

    args.extend([
        "-filter_complex".to_string(),
        filters.join(";"),
        "-map".to_string(),
        "[v]".to_string(),
        "-map".to_string(),
        "[a]".to_string(),
        "-c:v".to_string(),
        "libx264".to_string(),
        "-crf".to_string(),
        "18".to_string(),
        "-preset".to_string(),
        "medium".to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        "-c:a".to_string(),
        "aac".to_string(),
        "-b:a".to_string(),
        "192k".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        out_s.clone(),
    ]);

    let ff = Command::new(ffmpeg_bin())
        .args(&args)
        .output()
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("ffmpeg is not installed ({}).", FFMPEG_HINT)
            } else {
                format!("ffmpeg failed: {}", e)
            }
        })?;
    if !ff.status.success() {
        let err = String::from_utf8_lossy(&ff.stderr);
        let tail = &err[err.len().saturating_sub(600)..];
        return Err(format!("ffmpeg failed: {}", tail));
    }
    Ok(AssembleResult {
        output: out_s,
        clips,
        duration: total_clip_dur + hold,
        held_last_frame: (hold * 100.0).round() / 100.0,
    })
}

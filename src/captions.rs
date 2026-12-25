use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::chrome::with_headless_page;
use crate::platform::{
    captions_cache_dir, ffmpeg_bin, ffprobe_bin, models_dir, user_home_dir, whisper_bin,
    FFMPEG_HINT, WHISPER_HINT,
};
use crate::util::{base64_encode, sanitize_name, sha1_hex, short_id};

pub const LEAD_DEFAULT: f64 = 0.12;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct CaptionLanguage {
    pub code: &'static str,
    pub name: &'static str,
}

pub const CAPTION_LANGUAGES: &[CaptionLanguage] = &[
    CaptionLanguage { code: "en", name: "English" },
    CaptionLanguage { code: "es", name: "Español" },
    CaptionLanguage { code: "pt", name: "Português" },
    CaptionLanguage { code: "fr", name: "Français" },
    CaptionLanguage { code: "de", name: "Deutsch" },
    CaptionLanguage { code: "it", name: "Italiano" },
    CaptionLanguage { code: "nl", name: "Nederlands" },
    CaptionLanguage { code: "tr", name: "Türkçe" },
    CaptionLanguage { code: "pl", name: "Polski" },
    CaptionLanguage { code: "ru", name: "Русский" },
    CaptionLanguage { code: "uk", name: "Українська" },
    CaptionLanguage { code: "ar", name: "العربية" },
    CaptionLanguage { code: "he", name: "עברית" },
    CaptionLanguage { code: "fa", name: "فارسی" },
    CaptionLanguage { code: "hi", name: "हिन्दी" },
    CaptionLanguage { code: "ur", name: "اردو" },
    CaptionLanguage { code: "bn", name: "বাংলা" },
    CaptionLanguage { code: "ta", name: "தமிழ்" },
    CaptionLanguage { code: "id", name: "Bahasa Indonesia" },
    CaptionLanguage { code: "ms", name: "Bahasa Melayu" },
    CaptionLanguage { code: "tl", name: "Filipino" },
    CaptionLanguage { code: "vi", name: "Tiếng Việt" },
    CaptionLanguage { code: "th", name: "ไทย" },
    CaptionLanguage { code: "ja", name: "日本語" },
    CaptionLanguage { code: "zh", name: "中文" },
    CaptionLanguage { code: "yue", name: "粵語" },
    CaptionLanguage { code: "ko", name: "한국어" },
    CaptionLanguage { code: "sv", name: "Svenska" },
    CaptionLanguage { code: "da", name: "Dansk" },
    CaptionLanguage { code: "no", name: "Norsk" },
    CaptionLanguage { code: "fi", name: "Suomi" },
    CaptionLanguage { code: "el", name: "Ελληνικά" },
    CaptionLanguage { code: "cs", name: "Čeština" },
    CaptionLanguage { code: "ro", name: "Română" },
    CaptionLanguage { code: "hu", name: "Magyar" },
    CaptionLanguage { code: "ca", name: "Català" },
    CaptionLanguage { code: "sw", name: "Kiswahili" },
];

#[derive(Debug, Clone, Copy)]
struct StyleSpec {
    max_words: usize,
    highlight: bool,
    pop: bool,
    color: &'static str,
    letters: &'static str,
    font: f64,
    char_em: f64,
}

fn style_spec(style: &str) -> Result<StyleSpec, String> {
    match style {
        "bold" => Ok(StyleSpec { max_words: 3, highlight: true, pop: true, color: "#FFE135", letters: "capitals", font: 7.2, char_em: 0.74 }),
        "highlight" => Ok(StyleSpec { max_words: 4, highlight: true, pop: false, color: "#7C3AED", letters: "as_said", font: 6.2, char_em: 0.56 }),
        "reveal" => Ok(StyleSpec { max_words: 5, highlight: true, pop: false, color: "#FFFFFF", letters: "as_said", font: 6.4, char_em: 0.56 }),
        "clean" => Ok(StyleSpec { max_words: 8, highlight: false, pop: false, color: "#FFFFFF", letters: "as_said", font: 4.6, char_em: 0.52 }),
        "boxed" => Ok(StyleSpec { max_words: 7, highlight: false, pop: false, color: "#FFFFFF", letters: "as_said", font: 4.6, char_em: 0.52 }),
        other => Err(format!("Unknown caption style: {}", other)),
    }
}

fn is_unspaced(lang: &str) -> bool {
    matches!(lang, "ja" | "zh" | "yue" | "th" | "lo" | "km" | "my" | "bo")
}

fn is_full_width(lang: &str) -> bool {
    matches!(lang, "ja" | "zh" | "yue" | "ko")
}

fn is_rtl(lang: &str) -> bool {
    matches!(lang, "ar" | "he" | "fa" | "ur" | "yi" | "ps" | "sd" | "ug")
}

fn joiner(lang: &str) -> &'static str {
    if is_unspaced(lang) { "" } else { " " }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Word {
    pub text: String,
    pub start: f64,
    pub end: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub br: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transcript {
    pub words: Vec<Word>,
    pub text: String,
    pub language: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub enum CaptionPosition {
    Preset(String),
    Percent(f64),
}

#[derive(Debug, Clone)]
pub enum CaptionSize {
    Preset(String),
    Percent(f64),
}

#[derive(Debug, Clone)]
pub struct CaptionOptions {
    pub style: String,
    pub position: CaptionPosition,
    pub size: CaptionSize,
    pub color: Option<String>,
    pub letters: Option<String>,
    pub names: Option<Vec<String>>,
    pub lead: Option<f64>,
    pub text: Option<String>,
    pub language: String,
}

fn scale_of(size: &CaptionSize) -> f64 {
    match size {
        CaptionSize::Percent(n) => (n / 100.0).clamp(0.4, 2.5),
        CaptionSize::Preset(s) => match s.as_str() {
            "small" => 0.82,
            "large" => 1.2,
            _ => 1.0,
        },
    }
}

fn box_width(style: &str, width: u32, height: u32) -> f64 {
    let frac = if height > width {
        0.86
    } else if style == "clean" || style == "boxed" {
        0.8
    } else {
        0.72
    };
    (width as f64) * frac
}

fn model_dirs() -> Vec<PathBuf> {
    let home = user_home_dir();
    vec![
        models_dir(),
        home.join(".cache/whisper-models"),
        home.join(".cache/whisper.cpp"),
    ]
}

fn installed_model(kind: &str) -> Option<PathBuf> {
    let pref: &[&str] = match kind {
        "english" => &["ggml-small.en.bin", "ggml-base.en.bin", "ggml-medium.en.bin"],
        "other" => &[
            "ggml-large-v3-turbo.bin",
            "ggml-large-v3-turbo-q5_0.bin",
            "ggml-large-v3.bin",
            "ggml-medium.bin",
            "ggml-small.bin",
        ],
        _ => &[
            "ggml-base-q5_1.bin",
            "ggml-base.bin",
            "ggml-small-q5_1.bin",
            "ggml-small.bin",
            "ggml-large-v3-turbo-q5_0.bin",
            "ggml-large-v3-turbo.bin",
            "ggml-medium.bin",
            "ggml-large-v3.bin",
        ],
    };
    let dirs = model_dirs();
    for name in pref {
        for d in &dirs {
            let p = d.join(name);
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

fn model_spec(kind: &str) -> (&'static str, u64, &'static str) {
    match kind {
        "english" => ("ggml-base.en.bin", 148, "for English"),
        "other" => ("ggml-large-v3-turbo-q5_0.bin", 574, "for this language"),
        _ => ("ggml-base-q5_1.bin", 60, "that recognises the language"),
    }
}

fn thread_count() -> String {
    let n = std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(4);
    n.saturating_sub(1).clamp(2, 8).to_string()
}

pub async fn caption_setup() -> Value {
    let whisper_ok = match Command::new(whisper_bin()).arg("--help").output().await {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    };
    let forced = env::var("FLOW_MCP_WHISPER_MODEL")
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    json!({
        "ready": whisper_ok,
        "whisper": whisper_ok,
        "whisper_hint": if whisper_ok { Value::Null } else { json!(WHISPER_HINT) },
        "models": {
            "english": forced || installed_model("english").is_some(),
            "other": forced || installed_model("other").is_some(),
            "detect": forced || installed_model("detect").is_some(),
        },
        "download_mb": {
            "english": 148,
            "other": 574,
            "detect": 60,
        },
        "languages": CAPTION_LANGUAGES,
        "models_dir": models_dir().to_string_lossy(),
    })
}

async fn fetch_model(kind: &str) -> Result<PathBuf, String> {
    let (file, mb, purpose) = model_spec(kind);
    let mdir = models_dir();
    let dest = mdir.join(file);
    if dest.exists() {
        return Ok(dest);
    }
    fs::create_dir_all(&mdir).map_err(|e| e.to_string())?;
    let base = env::var("FLOW_MCP_MODEL_BASE")
        .unwrap_or_else(|_| "https://huggingface.co/ggerganov/whisper.cpp/resolve/main".to_string());
    let url = format!("{}/{}", base.trim_end_matches('/'), file);
    let part = mdir.join(format!("{}.part", file));
    let part_s = part.to_string_lossy().into_owned();
    let out = Command::new("curl")
        .args([
            "-L",
            "--fail",
            "--silent",
            "--show-error",
            "--connect-timeout",
            "20",
            "--retry",
            "2",
            "-o",
            &part_s,
            &url,
        ])
        .output()
        .await;
    match out {
        Ok(o) if o.status.success() => {
            let sz = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
            if sz < (mb * 900_000) {
                let _ = fs::remove_file(&part);
                return Err(format!(
                    "Captions need a speech model {}, downloaded once ({} MB), and the download failed: it arrived incomplete. Check the internet connection and try again, or put {} in {} yourself.",
                    purpose, mb, file, mdir.display()
                ));
            }
            fs::rename(&part, &dest).map_err(|e| e.to_string())?;
            Ok(dest)
        }
        Ok(o) => {
            let _ = fs::remove_file(&part);
            let msg = String::from_utf8_lossy(&o.stderr);
            let last = msg.trim().lines().last().unwrap_or("download failed");
            Err(format!(
                "Captions need a speech model {}, downloaded once ({} MB), and the download failed: {}. Check the internet connection and try again, or put {} in {} yourself.",
                purpose, mb, last, file, mdir.display()
            ))
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            let reason = if e.kind() == std::io::ErrorKind::NotFound {
                "curl is not installed".to_string()
            } else {
                e.to_string()
            };
            Err(format!(
                "Captions need a speech model {}, downloaded once ({} MB), and the download failed: {}.",
                purpose, mb, reason
            ))
        }
    }
}

async fn model_for(lang: &str) -> Result<PathBuf, String> {
    if let Ok(forced) = env::var("FLOW_MCP_WHISPER_MODEL") {
        if !forced.is_empty() {
            return Ok(PathBuf::from(forced));
        }
    }
    if lang != "en" {
        return match installed_model("other") {
            Some(p) => Ok(p),
            None => fetch_model("other").await,
        };
    }
    if let Some(en) = installed_model("english") {
        return Ok(en);
    }
    let other = installed_model("other");
    match fetch_model("english").await {
        Ok(p) => Ok(p),
        Err(err) => other.ok_or(err),
    }
}

struct MediaProbe {
    width: u32,
    height: u32,
    duration: f64,
    audio: Option<String>,
}

async fn probe_media(file: &str, need_picture: bool) -> Result<MediaProbe, String> {
    if !Path::new(file).exists() {
        return Err(format!("No video at {}.", file));
    }
    let base = Path::new(file)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(file);
    let out = Command::new(ffprobe_bin())
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height:stream_side_data=rotation:stream_tags=rotate:format=duration",
            "-of",
            "json",
            file,
        ])
        .output()
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("ffmpeg is not installed. Install it with: {}", FFMPEG_HINT)
            } else {
                format!("\"{}\" isn't a playable video.", base)
            }
        })?;
    if !out.status.success() {
        return Err(format!("\"{}\" isn't a playable video.", base));
    }
    let data: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let streams = data
        .get("streams")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("\"{}\" isn't a playable video.", base))?;
    let audio = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("audio"))
        .and_then(|s| s.get("codec_name").and_then(|v| v.as_str()))
        .map(|s| s.to_string());
    let duration = data
        .pointer("/format/duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let v = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("video"));
    if !need_picture && v.is_none() {
        return Ok(MediaProbe {
            width: 0,
            height: 0,
            duration,
            audio,
        });
    }
    let v = v.ok_or_else(|| format!("\"{}\" has no picture to put captions on.", base))?;
    let vw = v.get("width").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    let vh = v.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    if vw == 0 || vh == 0 {
        return Err(format!("\"{}\" has no picture to put captions on.", base));
    }
    let rot_side = v
        .get("side_data_list")
        .and_then(|a| a.as_array())
        .and_then(|arr| arr.iter().find_map(|d| d.get("rotation").and_then(|r| r.as_i64())));
    let rot_tag = v
        .pointer("/tags/rotate")
        .and_then(|r| r.as_str())
        .and_then(|s| s.parse::<i64>().ok());
    let rot = rot_side.or(rot_tag).unwrap_or(0).abs() % 180;
    let (width, height) = if rot == 90 { (vh, vw) } else { (vw, vh) };
    Ok(MediaProbe {
        width,
        height,
        duration,
        audio,
    })
}

fn is_opener(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| "¿¡«“„‘‚([{「『（《〈".contains(c))
}

fn starts_with_closer(s: &str) -> bool {
    s.chars()
        .next()
        .map(|c| ".,!?;:%)]}\"'»…-。、，！？；：）」』》〉”’،؛؟।".contains(c))
        .unwrap_or(false)
}

fn ends_sentence(s: &str) -> bool {
    let trimmed = s.trim_end_matches(|c: char| "\"')]」』）”’".contains(c));
    trimmed
        .chars()
        .last()
        .map(|c| ".!?…。！？؟।".contains(c))
        .unwrap_or(false)
}

fn ends_clause(s: &str) -> bool {
    s.chars()
        .last()
        .map(|c| ",;:，、；：،؛".contains(c))
        .unwrap_or(false)
}

fn is_non_speech(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.chars().all(|c| c == '♪') {
        return true;
    }
    let first = s.chars().next().unwrap();
    let last = s.chars().last().unwrap();
    "[(♪*（".contains(first) && "])♪*）".contains(last)
}

pub fn norm_word(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '\'')
        .collect()
}

fn words_from_whisper(json: &Value, lang: &str) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    let segs = match json.get("transcription").and_then(|v| v.as_array()) {
        Some(s) => s,
        None => return words,
    };
    if is_unspaced(lang) {
        let mut chars_all: Vec<(char, f64, f64)> = Vec::new();
        for seg in segs {
            if let Some(tokens) = seg.get("tokens").and_then(|v| v.as_array()) {
                for t in tokens {
                    let txt = t.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    if txt.trim_start().starts_with("[_") {
                        continue;
                    }
                    let from = t.pointer("/offsets/from").and_then(|v| v.as_f64()).unwrap_or(0.0) / 1000.0;
                    let to = t.pointer("/offsets/to").and_then(|v| v.as_f64()).unwrap_or(0.0) / 1000.0;
                    let chs: Vec<char> = txt.chars().collect();
                    let n = chs.len().max(1) as f64;
                    for (i, ch) in chs.into_iter().enumerate() {
                        let s = from + ((to - from) * (i as f64)) / n;
                        let e = from + ((to - from) * ((i + 1) as f64)) / n;
                        chars_all.push((ch, s, e));
                    }
                }
            }
            if let Some(&(_, s, e)) = chars_all.last() {
                chars_all.push((' ', s, e));
            }
        }
        // Group consecutive non-whitespace characters (basic CJK/unspaced word grouping)
        let mut i = 0;
        while i < chars_all.len() {
            if chars_all[i].0.is_whitespace() {
                i += 1;
                continue;
            }
            let start = chars_all[i].1;
            let mut end = chars_all[i].2;
            let mut piece = String::new();
            piece.push(chars_all[i].0);
            i += 1;
            // Attach trailing punctuation
            while i < chars_all.len() && !chars_all[i].0.is_whitespace() {
                let c = chars_all[i].0;
                if ".,!?;:%)]}\"'»…-。、，！？；：）」』》〉”’،؛؟।".contains(c) {
                    piece.push(c);
                    end = chars_all[i].2;
                    i += 1;
                } else {
                    break;
                }
            }
            words.push(Word {
                text: piece,
                start,
                end,
                br: false,
            });
        }
    } else {
        let mut opener = String::new();
        for seg in segs {
            if let Some(tokens) = seg.get("tokens").and_then(|v| v.as_array()) {
                for t in tokens {
                    let raw = t.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    if raw.trim_start().starts_with("[_") {
                        continue;
                    }
                    let clean = raw.trim();
                    if clean.is_empty() {
                        continue;
                    }
                    let from = t.pointer("/offsets/from").and_then(|v| v.as_f64()).unwrap_or(0.0) / 1000.0;
                    let to = t.pointer("/offsets/to").and_then(|v| v.as_f64()).unwrap_or(0.0) / 1000.0;
                    if is_opener(clean) {
                        opener.push_str(clean);
                    } else if opener.is_empty()
                        && !words.is_empty()
                        && (!raw.starts_with(char::is_whitespace) || starts_with_closer(clean))
                    {
                        let last = words.last_mut().unwrap();
                        last.text.push_str(clean);
                        last.end = to;
                    } else {
                        let mut full = std::mem::take(&mut opener);
                        full.push_str(clean);
                        words.push(Word {
                            text: full,
                            start: from,
                            end: to,
                            br: false,
                        });
                    }
                }
            }
        }
    }
    words.into_iter().filter(|w| !is_non_speech(&w.text)).collect()
}

/// Aligns user-corrected text to timed words using high-speed native Rust LCS DP.
pub fn align_text(timed: &[Word], text: &str, lang: &str) -> Vec<Word> {
    let mut toks: Vec<(String, bool)> = Vec::new();
    for (li, line) in text.split('\n').enumerate() {
        if is_unspaced(lang) {
            let mut idx = 0;
            for ch in line.chars() {
                if ch.is_whitespace() {
                    continue;
                }
                toks.push((ch.to_string(), li > 0 && idx == 0));
                idx += 1;
            }
        } else {
            for (i, piece) in line.split_whitespace().enumerate() {
                toks.push((piece.to_string(), li > 0 && i == 0));
            }
        }
    }
    if toks.is_empty() {
        return Vec::new();
    }
    let a: Vec<String> = timed.iter().map(|w| norm_word(&w.text)).collect();
    let b: Vec<String> = toks.iter().map(|(t, _)| norm_word(t)).collect();
    let n = a.len();
    let m = b.len();
    let mut matched: Vec<isize> = vec![-1; m];

    if n * m <= 25_000_000 {
        let w = m + 1;
        let mut dp = vec![0u16; (n + 1) * w];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * w + j] = if !a[i].is_empty() && a[i] == b[j] {
                    dp[(i + 1) * w + j + 1].saturating_add(1)
                } else {
                    dp[(i + 1) * w + j].max(dp[i * w + j + 1])
                };
            }
        }
        let mut i = 0;
        let mut j = 0;
        while i < n && j < m {
            if !a[i].is_empty() && a[i] == b[j] {
                matched[j] = i as isize;
                i += 1;
                j += 1;
            } else if dp[(i + 1) * w + j] >= dp[i * w + j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
    } else {
        let mut i = 0;
        for j in 0..m {
            if b[j].is_empty() {
                continue;
            }
            let end = (i + 40).min(n);
            if let Some(off) = a[i..end].iter().position(|x| x == &b[j]) {
                matched[j] = (i + off) as isize;
                i += off + 1;
            }
        }
    }

    let mut out: Vec<Word> = toks
        .into_iter()
        .enumerate()
        .map(|(k, (t, br))| {
            if matched[k] >= 0 {
                let w = &timed[matched[k] as usize];
                Word {
                    text: t,
                    start: w.start,
                    end: w.end,
                    br,
                }
            } else {
                Word {
                    text: t,
                    start: f64::NAN,
                    end: f64::NAN,
                    br,
                }
            }
        })
        .collect();

    let mut k = 0;
    while k < m {
        if !out[k].start.is_nan() {
            k += 1;
            continue;
        }
        let mut e = k;
        while e < m && out[e].start.is_nan() {
            e += 1;
        }
        let from = if k > 0 {
            out[k - 1].end
        } else {
            timed.first().map(|w| w.start).unwrap_or(0.0)
        };
        let to = if e < m {
            out[e].start
        } else {
            (from + 0.35 * ((e - k) as f64)).max(timed.last().map(|w| w.end).unwrap_or(0.0))
        };
        let step = ((to - from) / ((e - k) as f64)).max(0.05);
        for q in k..e {
            out[q].start = from + step * ((q - k) as f64);
            out[q].end = from + step * ((q - k + 1) as f64);
        }
        k = e;
    }
    out
}

#[derive(Debug, Clone, Serialize)]
struct CaptionState {
    words: Vec<String>,
    active: isize,
    scale: f64,
    from: f64,
    to: f64,
}

fn paginate(words: &[Word], max_words: usize, max_chars: usize, sep: &str) -> Vec<Vec<Word>> {
    let mut pages: Vec<Vec<Word>> = Vec::new();
    let mut cur: Vec<Word> = Vec::new();
    let mut chars: usize = 0;
    for w in words {
        let brk = if let Some(prev) = cur.last() {
            w.br
                || cur.len() >= max_words
                || chars + w.text.chars().count() > max_chars
                || ends_sentence(&prev.text)
                || ends_clause(&prev.text)
                || (w.start - prev.end > 0.6)
        } else {
            false
        };
        if brk {
            pages.push(std::mem::take(&mut cur));
            chars = 0;
        }
        chars += w.text.chars().count() + sep.len();
        cur.push(w.clone());
    }
    if !cur.is_empty() {
        pages.push(cur);
    }
    pages
}

fn layout(
    heard: &[Word],
    style: &str,
    width: u32,
    height: u32,
    size: &CaptionSize,
    letters: &str,
    lead: f64,
    lang: &str,
) -> Result<(Vec<Vec<Word>>, Vec<CaptionState>), String> {
    let spec = style_spec(style)?;
    let words: Vec<Word> = heard
        .iter()
        .map(|w| Word {
            text: w.text.clone(),
            start: (w.start - lead).max(0.0),
            end: (w.end - lead).max(0.0),
            br: w.br,
        })
        .collect();
    let u = ((width.min(height) as f64) / 100.0) * scale_of(size);
    let wide = if is_full_width(lang) {
        1.0
    } else {
        let factor = if letters == "capitals" && style != "bold" {
            1.2
        } else if letters != "capitals" && style == "bold" {
            0.85
        } else {
            1.0
        };
        spec.char_em * factor
    };
    let per_line = ((box_width(style, width, height) / (spec.font * u * wide)).floor() as usize).max(8);
    let max_w = spec.max_words * if is_unspaced(lang) { 3 } else { 1 };
    let pages = paginate(&words, max_w, per_line * 2, joiner(lang));

    let shown = |t: &str| -> String {
        if letters == "as_said" {
            t.to_string()
        } else {
            t.trim_end_matches(|c: char| ".,;:。、，；：،؛".contains(c))
                .to_string()
        }
    };

    let mut states: Vec<CaptionState> = Vec::new();
    let mut clock = 0.0f64;
    let push = |states: &mut Vec<CaptionState>, clock: &mut f64, mut st: CaptionState| {
        st.from = st.from.max(*clock);
        if st.to - st.from < 0.02 {
            return;
        }
        *clock = st.to;
        states.push(st);
    };

    for (pi, p) in pages.iter().enumerate() {
        let start = p[0].start;
        let next = pages.get(pi + 1).map(|np| np[0].start);
        let mut end = p.last().unwrap().end + 0.25;
        if let Some(nx) = next {
            end = if nx - end < 0.5 { nx } else { end.min(nx) };
        }
        let texts: Vec<String> = p.iter().map(|w| shown(&w.text)).collect();
        let first = states.len();
        if !spec.highlight {
            push(
                &mut states,
                &mut clock,
                CaptionState {
                    words: texts,
                    active: -1,
                    scale: 1.0,
                    from: start,
                    to: end,
                },
            );
        } else {
            for (i, w) in p.iter().enumerate() {
                let from = if i == 0 { start } else { w.start };
                let to = if i + 1 < p.len() { p[i + 1].start } else { end };
                push(
                    &mut states,
                    &mut clock,
                    CaptionState {
                        words: texts.clone(),
                        active: i as isize,
                        scale: 1.0,
                        from,
                        to,
                    },
                );
            }
        }
        if spec.pop {
            if let Some(lead_st) = states.get(first).cloned() {
                if lead_st.to - lead_st.from > 0.2 {
                    let t = lead_st.from;
                    let mut s1 = lead_st.clone();
                    s1.scale = 0.78;
                    s1.from = t;
                    s1.to = t + 0.05;
                    let mut s2 = lead_st.clone();
                    s2.scale = 0.94;
                    s2.from = t + 0.05;
                    s2.to = t + 0.10;
                    let mut s3 = lead_st.clone();
                    s3.scale = 1.05;
                    s3.from = t + 0.10;
                    s3.to = t + 0.15;
                    let mut s4 = lead_st;
                    s4.from = t + 0.15;
                    states.splice(first..=first, [s1, s2, s3, s4]);
                }
            }
        }
    }
    Ok((pages, states))
}

fn names_in(words: &[Word], extra: Option<&[String]>) -> Vec<String> {
    let mut set: HashSet<String> = HashSet::new();
    if let Some(ex) = extra {
        for n in ex {
            let k = norm_word(n);
            if !k.is_empty() {
                set.insert(k);
            }
        }
    }
    for (i, w) in words.iter().enumerate() {
        let bare: String = w
            .text
            .chars()
            .skip_while(|c| !c.is_alphanumeric())
            .collect();
        let starts_sentence = i == 0 || w.br || ends_sentence(&words[i - 1].text);
        if !starts_sentence {
            if let Some(first_ch) = bare.chars().next() {
                if first_ch.is_uppercase()
                    && bare != "I"
                    && !bare.starts_with("I'")
                    && !bare.starts_with("I’")
                {
                    let k = norm_word(&w.text);
                    if !k.is_empty() {
                        set.insert(k);
                    }
                }
            }
        }
    }
    set.into_iter().collect()
}

fn text_on(hex: &str) -> &'static str {
    if hex.len() == 7 && hex.starts_with('#') {
        let r = u8::from_str_radix(&hex[1..3], 16).unwrap_or(255) as f64 / 255.0;
        let g = u8::from_str_radix(&hex[3..5], 16).unwrap_or(255) as f64 / 255.0;
        let b = u8::from_str_radix(&hex[5..7], 16).unwrap_or(255) as f64 / 255.0;
        if 0.2126 * r + 0.7152 * g + 0.0722 * b > 0.6 {
            return "#111111";
        }
    }
    "#FFFFFF"
}

#[allow(clippy::too_many_arguments)]
fn page_html(
    style: &str,
    width: u32,
    height: u32,
    position: &CaptionPosition,
    size: &CaptionSize,
    color: &str,
    letters: &str,
    lang: &str,
    names: &[String],
    background: Option<&str>,
) -> Result<String, String> {
    let spec = style_spec(style)?;
    let vertical = height > width;
    let font = spec.font * ((width.min(height) as f64) / 100.0) * scale_of(size);
    let place = match position {
        CaptionPosition::Percent(p) => {
            format!("top:{}%;transform:translate(-50%,-50%)", p.clamp(4.0, 96.0))
        }
        CaptionPosition::Preset(s) => match s.as_str() {
            "middle" => "top:50%;transform:translate(-50%,-50%)".to_string(),
            "top" => format!("top:{}%;transform:translateX(-50%)", if vertical { 13 } else { 7 }),
            _ => format!("bottom:{}%;transform:translateX(-50%)", if vertical { 21 } else { 8 }),
        },
    };
    let sans = r#"system-ui,-apple-system,"Segoe UI","Helvetica Neue",Arial,sans-serif"#;
    let outline = |w: &str| {
        format!(
            ".w{{position:relative;display:inline-block}}.w::before{{content:attr(data-t);position:absolute;left:0;top:0;z-index:-1;-webkit-text-stroke:{} #000;color:#000}}",
            w
        )
    };
    let css = match style {
        "bold" => format!(
            ".cap{{font:900 {}px/1.12 \"Arial Black\",\"Arial Bold\",Impact,{};text-transform:uppercase;letter-spacing:.01em;color:#fff}}{}.w::before{{text-shadow:0 .07em 0 rgba(0,0,0,.55)}}.w{{margin:0 .07em}}.w.on{{color:var(--hl);transform:scale(1.06)}}",
            font, sans, outline(".17em")
        ),
        "highlight" => format!(
            ".cap{{font:800 {}px/1.32 {};color:#fff}}.w{{display:inline-block;padding:.02em .13em .07em;margin:0 -.04em;border-radius:.2em;text-shadow:0 .05em .2em rgba(0,0,0,.75)}}.w.on{{background:var(--hl);color:var(--on);text-shadow:none}}",
            font, sans
        ),
        "reveal" => format!(
            ".cap{{font:800 {}px/1.2 {};color:#fff}}{}.later{{visibility:hidden}}.w.on{{color:var(--hl)}}",
            font, sans, outline(".13em")
        ),
        "clean" => format!(
            ".cap{{font:700 {}px/1.25 {};color:#fff;text-shadow:0 .04em .12em rgba(0,0,0,.9),0 0 .35em rgba(0,0,0,.55)}}",
            font, sans
        ),
        _ => format!(
            ".cap{{font:700 {}px/1.55 {};color:#fff}}.inner{{display:inline;background:rgba(0,0,0,.74);padding:.12em .45em;border-radius:.28em;-webkit-box-decoration-break:clone;box-decoration-break:clone}}",
            font, sans
        ),
    };
    let text_transform = match letters {
        "capitals" => "uppercase",
        "lowercase" => "lowercase",
        _ => "none",
    };
    let safe_lang = if (2..=3).contains(&lang.len()) && lang.chars().all(|c| c.is_ascii_lowercase()) {
        lang
    } else {
        "en"
    };
    let dir_attr = if is_rtl(safe_lang) { " dir=\"rtl\"" } else { "" };
    let bg_css = match background {
        Some(b) => format!("#000 url({}) center/100% 100% no-repeat", b),
        None => "transparent".to_string(),
    };
    let unspaced_css = if is_unspaced(safe_lang) {
        let mut s = ".w{margin-left:.03em;margin-right:.03em}".to_string();
        if style == "highlight" {
            s.push_str(".w{margin-left:-.07em;margin-right:-.07em}");
        }
        s
    } else {
        String::new()
    };
    let names_json = if letters == "lowercase" {
        serde_json::to_string(names).unwrap_or_else(|_| "[]".to_string())
    } else {
        "[]".to_string()
    };
    let joiner_json = serde_json::to_string(joiner(safe_lang)).unwrap();
    let is_reveal = style == "reveal";

    Ok(format!(
        r#"<!doctype html><html lang="{safe_lang}"{dir_attr}><head><meta charset="utf-8"><style>
html,body{{margin:0;width:{width}px;height:{height}px;overflow:hidden;background:{bg_css}}}
.cap{{position:absolute;left:50%;width:{bw}px;text-align:center;text-wrap:balance;--hl:{color};--on:{on}; {place};-webkit-font-smoothing:antialiased}}
.inner{{display:block;transform-origin:50% 60%}}
{css}
.cap{{text-transform:{text_transform}}}
.w.name{{text-transform:none}}
{unspaced_css}
</style></head><body><div class="cap"><div class="inner" id="inner"></div></div><script>
const esc = (s) => s.replace(/[&<>"]/g, (c) => ({{ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }})[c]);
const NAMES = new Set({names_json});
const isName = (w) => NAMES.has(w.toLowerCase().replace(/[^\p{{L}}\p{{N}}']+/gu, ""));
window.paint = (s) => {{
  const el = document.getElementById("inner");
  el.style.transform = s.scale === 1 ? "" : "scale(" + s.scale + ")";
  el.innerHTML = s.words.map((w, i) => '<span class="w' + (i === s.active ? " on" : "") + (isName(w) ? " name" : "") + ({is_reveal} && i > s.active ? " later" : "") + '" data-t="' + esc(w) + '">' + esc(w) + "</span>").join({joiner_json});
}};
</script></body></html>"#,
        bw = box_width(style, width, height),
        on = text_on(color),
    ))
}

async fn detect_language(wav: &Path) -> Result<String, String> {
    let model = match installed_model("detect") {
        Some(p) => p,
        None => fetch_model("detect").await?,
    };
    let out = Command::new(whisper_bin())
        .args([
            "-m",
            &model.to_string_lossy(),
            "-f",
            &wav.to_string_lossy(),
            "-l",
            "auto",
            "-dl",
            "-t",
            &thread_count(),
        ])
        .output()
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "Captions need whisper.cpp to hear the words. Install it: {}.",
                    WHISPER_HINT
                )
            } else {
                format!("whisper.cpp failed: {}", e)
            }
        })?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let re = Regex::new(r"auto-detected language: ([a-z]+)").unwrap();
    re.captures(&combined)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| {
            "Couldn't tell which language is spoken. Pick the language and try again.".to_string()
        })
}

pub async fn transcribe(video: &str, language: &str) -> Result<Transcript, String> {
    let info = probe_media(video, false).await?;
    let base = Path::new(video)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(video);
    if info.audio.is_none() {
        return Err(format!(
            "\"{}\" has no sound, so there are no words to caption.",
            base
        ));
    }
    let asked = if language.trim().is_empty() {
        "auto".to_string()
    } else {
        language.trim().to_ascii_lowercase()
    };
    let lang_re = Regex::new(r"^(auto|[a-z]{2,3})$").unwrap();
    if !lang_re.is_match(&asked) {
        return Err(format!(
            "\"{}\" isn't a language code. Use a code such as en, es or ja, or auto.",
            language
        ));
    }
    let meta = fs::metadata(video).map_err(|e| e.to_string())?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let cdir = captions_cache_dir();
    let cache_file = |parts: &[&str]| -> PathBuf {
        let mut key = format!("{}|{}|{}", video, meta.len(), mtime_ms);
        for p in parts {
            key.push('|');
            key.push_str(p);
        }
        let h = sha1_hex(key.as_bytes());
        cdir.join(format!("{}.json", &h[..16]))
    };

    let auto_file = if asked == "auto" {
        Some(cache_file(&["auto"]))
    } else {
        None
    };
    if let Some(ref af) = auto_file {
        if let Ok(raw) = fs::read_to_string(af) {
            if let Ok(t) = serde_json::from_str::<Transcript>(&raw) {
                return Ok(t);
            }
        }
    }

    let work = env::temp_dir().join(format!("flow-captions-{}", short_id()));
    fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let wav = work.join("audio.wav");

    let res = async {
        let mut extracted = false;
        let mut lang = asked.clone();
        if lang == "auto" && env::var("FLOW_MCP_WHISPER_MODEL").unwrap_or_default().is_empty() {
            extract_wav(video, &wav).await?;
            extracted = true;
            lang = detect_language(&wav).await?;
        }
        let model = model_for(&lang).await?;
        let model_name = model
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("model.bin")
            .to_string();
        if model_name.contains(".en.") {
            lang = "en".to_string();
        }
        let cached = cache_file(&[&model_name, &lang]);
        if let Ok(raw) = fs::read_to_string(&cached) {
            if let Ok(t) = serde_json::from_str::<Transcript>(&raw) {
                let _ = fs::create_dir_all(&cdir);
                if let Some(ref af) = auto_file {
                    let _ = fs::write(af, serde_json::to_string(&t).unwrap_or_default());
                }
                return Ok(t);
            }
        }
        if !extracted {
            extract_wav(video, &wav).await?;
        }
        let prefix = work.join("words");
        let out = Command::new(whisper_bin())
            .args([
                "-m",
                &model.to_string_lossy(),
                "-f",
                &wav.to_string_lossy(),
                "-l",
                &lang,
                "-t",
                &thread_count(),
                "-ojf",
                "-of",
                &prefix.to_string_lossy(),
                "-np",
            ])
            .output()
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    format!(
                        "Captions need whisper.cpp to hear the words. Install it: {}.",
                        WHISPER_HINT
                    )
                } else {
                    format!("whisper.cpp could not read the sound: {}", e)
                }
            })?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let last = err.trim().lines().last().unwrap_or("unknown error");
            return Err(format!("whisper.cpp could not read the sound: {}", last));
        }
        let json_path = work.join("words.json");
        if !json_path.exists() {
            return Err(format!(
                "whisper.cpp could not read the sound in \"{}\".",
                base
            ));
        }
        let raw = fs::read_to_string(&json_path).map_err(|e| e.to_string())?;
        let val: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let heard = val
            .pointer("/result/language")
            .and_then(|v| v.as_str())
            .unwrap_or(&lang)
            .to_string();
        let words = words_from_whisper(&val, &heard);
        if words.is_empty() {
            return Err(format!("No speech was heard in \"{}\".", base));
        }
        let text = words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(joiner(&heard));
        let transcript = Transcript {
            words,
            text,
            language: heard,
            model: model_name,
        };
        let _ = fs::create_dir_all(&cdir);
        let serialized = serde_json::to_string(&transcript).unwrap_or_default();
        let _ = fs::write(&cached, &serialized);
        if let Some(ref af) = auto_file {
            let _ = fs::write(af, &serialized);
        }
        Ok(transcript)
    }
    .await;

    let _ = fs::remove_dir_all(&work);
    res
}

async fn extract_wav(video: &str, wav: &Path) -> Result<(), String> {
    let out = Command::new(ffmpeg_bin())
        .args([
            "-v",
            "error",
            "-y",
            "-i",
            video,
            "-vn",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            &wav.to_string_lossy(),
        ])
        .output()
        .await
        .map_err(|e| format!("ffmpeg failed: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "ffmpeg audio extraction failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

async fn timed_words(video: &str, o: &CaptionOptions) -> Result<(Transcript, Vec<Word>), String> {
    let transcript = transcribe(video, &o.language).await?;
    let edited = o.text.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty());
    let words = match edited {
        Some(ed) => {
            let same = !ed.contains('\n')
                && norm_word(&ed.split_whitespace().collect::<String>())
                    == norm_word(&transcript.text.split_whitespace().collect::<String>());
            if same {
                transcript.words.clone()
            } else {
                align_text(&transcript.words, ed, &transcript.language)
            }
        }
        None => transcript.words.clone(),
    };
    Ok((transcript, words))
}

fn pick_color(o: &CaptionOptions) -> Result<String, String> {
    let spec = style_spec(&o.style)?;
    if let Some(ref c) = o.color {
        let re = Regex::new(r"^#[0-9a-fA-F]{6}$").unwrap();
        if re.is_match(c) {
            return Ok(c.clone());
        }
    }
    Ok(spec.color.to_string())
}

fn letters_of(o: &CaptionOptions) -> Result<String, String> {
    let spec = style_spec(&o.style)?;
    Ok(o.letters.clone().unwrap_or_else(|| spec.letters.to_string()))
}

pub async fn preview_captions(video: &str, o: &CaptionOptions) -> Result<Value, String> {
    let info = probe_media(video, true).await?;
    let (transcript, words) = timed_words(video, o).await?;
    let lang = &transcript.language;
    let letters = letters_of(o)?;
    let spec = style_spec(&o.style)?;
    let (pages, states) = layout(
        &words,
        &o.style,
        info.width,
        info.height,
        &o.size,
        &letters,
        o.lead.unwrap_or(LEAD_DEFAULT),
        lang,
    )?;

    let t0 = pages.first().and_then(|p| p.first()).map(|w| w.start).unwrap_or(0.0);
    let t1 = pages.last().and_then(|p| p.last()).map(|w| w.end).unwrap_or(0.0);
    let want = t0 + (t1 - t0) * 0.33;
    let min_len = 2.min(spec.max_words);
    let picked_page = pages
        .iter()
        .filter(|p| p.len() >= min_len)
        .min_by(|p, q| {
            (p[0].start - want)
                .abs()
                .partial_cmp(&(q[0].start - want).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .or_else(|| pages.first());
    let mid = picked_page.and_then(|p| p.get((p.len().saturating_sub(1)) / 2));
    let state = states
        .iter()
        .find(|s| {
            mid.map(|m| s.from <= m.start + 0.01 && s.to > m.start && (s.scale - 1.0).abs() < 1e-6)
                .unwrap_or(false)
        })
        .or_else(|| states.iter().find(|s| (s.scale - 1.0).abs() < 1e-6))
        .cloned();
    let at = state
        .as_ref()
        .map(|s| (s.from + s.to) / 2.0)
        .unwrap_or_else(|| (info.duration / 2.0).min(1.0));

    let cdir = captions_cache_dir();
    fs::create_dir_all(&cdir).map_err(|e| e.to_string())?;
    let key = &sha1_hex(video.as_bytes())[..12];
    let frame = cdir.join(format!("frame-{}.jpg", key));
    let _ = Command::new(ffmpeg_bin())
        .args([
            "-v",
            "error",
            "-y",
            "-ss",
            &format!("{:.3}", at),
            "-i",
            video,
            "-frames:v",
            "1",
            "-q:v",
            "3",
            &frame.to_string_lossy(),
        ])
        .output()
        .await;
    let frame_bytes = fs::read(&frame).map_err(|e| format!("Failed reading preview frame: {}", e))?;
    let _ = fs::remove_file(&frame);
    let bg = format!("data:image/jpeg;base64,{}", base64_encode(&frame_bytes));
    let color = pick_color(o)?;
    let names = names_in(&words, o.names.as_deref());
    let html = page_html(
        &o.style,
        info.width,
        info.height,
        &o.position,
        &o.size,
        &color,
        &letters,
        lang,
        &names,
        Some(&bg),
    )?;
    let image_path = cdir.join(format!("preview-{}.jpg", key));
    let img_bytes = with_headless_page(info.width, info.height, &html, |page| async move {
        if let Some(st) = state {
            let st_json = serde_json::to_string(&st).unwrap();
            let _ = page.eval_json(&format!("window.paint({})", st_json)).await;
        }
        page.screenshot_jpeg(85).await
    })
    .await?;
    fs::write(&image_path, img_bytes).map_err(|e| e.to_string())?;
    Ok(json!({ "image": image_path.to_string_lossy(), "at": at }))
}

fn srt_stamp(t: f64) -> String {
    let ms = (t * 1000.0).round().max(0.0) as u64;
    let h = ms / 3_600_000;
    let m = (ms / 60_000) % 60;
    let s = (ms / 1000) % 60;
    let rem = ms % 1000;
    format!("{:02}:{:02}:{:02},{:03}", h, m, s, rem)
}

pub fn captioned_name(dir: &Path, video: &str) -> PathBuf {
    let p = Path::new(video);
    let raw_stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let stem = sanitize_name(raw_stem);
    for i in 1.. {
        let name = if i == 1 {
            format!("{}-captions.mp4", stem)
        } else {
            format!("{}-captions-{}.mp4", stem, i)
        };
        let out = dir.join(name);
        if !out.exists() {
            return out;
        }
    }
    unreachable!()
}

pub async fn burn_captions(video: &str, o: &CaptionOptions, output: &Path) -> Result<Value, String> {
    let info = probe_media(video, true).await?;
    let (transcript, words) = timed_words(video, o).await?;
    let lang = &transcript.language;
    let sep = joiner(lang);
    let letters = letters_of(o)?;
    let (pages, states) = layout(
        &words,
        &o.style,
        info.width,
        info.height,
        &o.size,
        &letters,
        o.lead.unwrap_or(LEAD_DEFAULT),
        lang,
    )?;
    if states.is_empty() {
        return Err("There are no words to put on screen.".to_string());
    }

    let work = env::temp_dir().join(format!("flow-captions-{}", short_id()));
    fs::create_dir_all(&work).map_err(|e| e.to_string())?;

    let color = pick_color(o)?;
    let names = names_in(&words, o.names.as_deref());
    let html = page_html(
        &o.style,
        info.width,
        info.height,
        &o.position,
        &o.size,
        &color,
        &letters,
        lang,
        &names,
        None,
    )?;

    let res = async {
        let states_clone = states.clone();
        let work_clone = work.clone();
        let file_map: HashMap<String, String> =
            with_headless_page(info.width, info.height, &html, move |page| async move {
                let blank = page.screenshot_png(true).await?;
                fs::write(work_clone.join("blank.png"), blank).map_err(|e| e.to_string())?;
                let mut files: HashMap<String, String> = HashMap::new();
                for s in &states_clone {
                    let key = format!("{:?}|{}|{:.3}", s.words, s.active, s.scale);
                    if files.contains_key(&key) {
                        continue;
                    }
                    let name = format!("c{:05}.png", files.len() + 1);
                    let st_json = serde_json::to_string(s).unwrap();
                    page.eval_json(&format!("window.paint({})", st_json)).await?;
                    let png = page.screenshot_png(true).await?;
                    fs::write(work_clone.join(&name), png).map_err(|e| e.to_string())?;
                    files.insert(key, name);
                }
                Ok(files)
            })
            .await?;

        let mut lines = vec!["ffconcat version 1.0".to_string()];
        let mut t = 0.0f64;
        for s in &states {
            if s.from - t > 0.0005 {
                lines.push("file 'blank.png'".to_string());
                lines.push(format!("duration {:.3}", s.from - t));
            }
            let key = format!("{:?}|{}|{:.3}", s.words, s.active, s.scale);
            if let Some(fname) = file_map.get(&key) {
                lines.push(format!("file '{}'", fname));
                lines.push(format!("duration {:.3}", s.to - s.from));
            }
            t = s.to;
        }
        lines.push("file 'blank.png'".to_string());
        lines.push(format!("duration {:.3}", (info.duration - t + 1.0).max(0.05)));
        lines.push("file 'blank.png'".to_string());
        let concat_path = work.join("captions.ffconcat");
        fs::write(&concat_path, format!("{}\n", lines.join("\n"))).map_err(|e| e.to_string())?;

        let out_s = output.to_string_lossy().into_owned();
        let mut ff_args: Vec<String> = vec![
            "-v".into(), "error".into(), "-y".into(),
            "-i".into(), video.into(),
            "-f".into(), "concat".into(), "-safe".into(), "0".into(), "-i".into(), concat_path.to_string_lossy().into_owned(),
            "-filter_complex".into(), "[0:v][1:v]overlay=0:0:format=auto:eof_action=pass[v]".into(),
            "-map".into(), "[v]".into(), "-map".into(), "0:a?".into(),
            "-c:v".into(), "libx264".into(), "-preset".into(), "veryfast".into(), "-crf".into(), "18".into(), "-pix_fmt".into(), "yuv420p".into(),
        ];
        if info.audio.as_deref() == Some("aac") {
            ff_args.extend(["-c:a".into(), "copy".into()]);
        } else {
            ff_args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
        }
        ff_args.extend(["-movflags".into(), "+faststart".into(), out_s.clone()]);

        let ff = Command::new(ffmpeg_bin())
            .args(&ff_args)
            .output()
            .await
            .map_err(|e| format!("ffmpeg could not add the captions: {}", e))?;
        if !ff.status.success() {
            let err = String::from_utf8_lossy(&ff.stderr);
            let last = err.trim().lines().last().unwrap_or("ffmpeg error");
            return Err(format!("ffmpeg could not add the captions: {}", last));
        }

        let srt_path = output.with_extension("srt");
        let mut srt_chunks = Vec::with_capacity(pages.len());
        for (i, p) in pages.iter().enumerate() {
            let next = pages.get(i + 1).map(|np| np[0].start);
            let raw_end = p.last().unwrap().end + 0.25;
            let end = match next {
                Some(nx) => raw_end.min(nx),
                None => raw_end,
            };
            let text_line = p
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(sep);
            srt_chunks.push(format!(
                "{}\n{} --> {}\n{}\n",
                i + 1,
                srt_stamp(p[0].start),
                srt_stamp(end),
                text_line
            ));
        }
        fs::write(&srt_path, srt_chunks.join("\n")).map_err(|e| e.to_string())?;
        let transcript_str = words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(sep);

        Ok(json!({
            "output": out_s,
            "srt": srt_path.to_string_lossy(),
            "captions": pages.len(),
            "words": words.len(),
            "duration": info.duration,
            "transcript": transcript_str,
            "language": lang,
            "model": transcript.model,
        }))
    }
    .await;

    let _ = fs::remove_dir_all(&work);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_align_text_lcs() {
        let timed = vec![
            Word { text: "Hello".into(), start: 0.0, end: 0.4, br: false },
            Word { text: "flo".into(), start: 0.5, end: 0.9, br: false },
            Word { text: "world.".into(), start: 1.0, end: 1.5, br: false },
        ];
        let aligned = align_text(&timed, "Hello Flow\nworld!", "en");
        assert_eq!(aligned.len(), 3);
        assert_eq!(aligned[0].text, "Hello");
        assert!((aligned[0].start - 0.0).abs() < 1e-6);
        assert_eq!(aligned[1].text, "Flow");
        assert!(aligned[1].start >= 0.4 && aligned[1].end <= 1.01);
        assert!(aligned[2].br);
        assert!((aligned[2].start - 1.0).abs() < 1e-6);
    }

    #[test]
    fn test_srt_stamp() {
        assert_eq!(srt_stamp(0.0), "00:00:00,000");
        assert_eq!(srt_stamp(3661.25), "01:01:01,250");
    }

    #[test]
    fn test_names_in() {
        let words = vec![
            Word { text: "Hello".into(), start: 0.0, end: 0.3, br: false },
            Word { text: "I".into(), start: 0.3, end: 0.4, br: false },
            Word { text: "met".into(), start: 0.4, end: 0.6, br: false },
            Word { text: "Juno".into(), start: 0.6, end: 0.9, br: false },
        ];
        let names = names_in(&words, Some(&["Pip".to_string()]));
        assert!(names.contains(&"juno".to_string()));
        assert!(names.contains(&"pip".to_string()));
        assert!(!names.contains(&"i".to_string()));
    }
}

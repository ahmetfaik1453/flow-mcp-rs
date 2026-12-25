use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::platform::{chmod_600, ffmpeg_bin, ffprobe_bin, flow_home_dir};
use crate::util::base64_decode;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct GeminiVoice {
    pub name: &'static str,
    pub description: &'static str,
}

pub const GEMINI_VOICES: &[GeminiVoice] = &[
    GeminiVoice { name: "Zephyr", description: "bright" },
    GeminiVoice { name: "Puck", description: "upbeat" },
    GeminiVoice { name: "Charon", description: "informative" },
    GeminiVoice { name: "Kore", description: "firm" },
    GeminiVoice { name: "Fenrir", description: "excitable" },
    GeminiVoice { name: "Leda", description: "youthful" },
    GeminiVoice { name: "Orus", description: "firm" },
    GeminiVoice { name: "Aoede", description: "breezy" },
    GeminiVoice { name: "Callirrhoe", description: "easy-going" },
    GeminiVoice { name: "Autonoe", description: "bright" },
    GeminiVoice { name: "Enceladus", description: "breathy" },
    GeminiVoice { name: "Iapetus", description: "clear" },
    GeminiVoice { name: "Umbriel", description: "easy-going" },
    GeminiVoice { name: "Algieba", description: "smooth" },
    GeminiVoice { name: "Despina", description: "smooth" },
    GeminiVoice { name: "Erinome", description: "clear" },
    GeminiVoice { name: "Algenib", description: "gravelly" },
    GeminiVoice { name: "Rasalgethi", description: "informative" },
    GeminiVoice { name: "Laomedeia", description: "upbeat" },
    GeminiVoice { name: "Achernar", description: "soft" },
    GeminiVoice { name: "Alnilam", description: "firm" },
    GeminiVoice { name: "Schedar", description: "even" },
    GeminiVoice { name: "Gacrux", description: "mature" },
    GeminiVoice { name: "Pulcherrima", description: "forward" },
    GeminiVoice { name: "Achird", description: "friendly" },
    GeminiVoice { name: "Zubenelgenubi", description: "casual" },
    GeminiVoice { name: "Vindemiatrix", description: "gentle" },
    GeminiVoice { name: "Sadachbia", description: "lively" },
    GeminiVoice { name: "Sadaltager", description: "knowledgeable" },
    GeminiVoice { name: "Sulafat", description: "warm" },
];

pub fn key_file() -> PathBuf {
    flow_home_dir().join("gemini-key")
}

fn tts_model() -> String {
    env::var("FLOW_MCP_GEMINI_TTS").unwrap_or_else(|_| "gemini-2.5-flash-preview-tts".to_string())
}

fn looks_like_placeholder(key: &str) -> bool {
    let up = key.to_ascii_uppercase();
    up.starts_with("YOUR")
        || up.starts_with("PASTE")
        || up.starts_with('<')
        || up.starts_with('$')
        || up.contains("_KEY")
        || up.contains("KEY_HERE")
        || up.contains("EXAMPLE")
}

pub fn gemini_key() -> Option<String> {
    let raw = env::var("GEMINI_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| fs::read_to_string(key_file()).ok())
        .unwrap_or_default();
    let key = raw.trim().to_string();
    if key.len() < 20 || looks_like_placeholder(&key) {
        return None;
    }
    Some(key)
}

pub async fn save_gemini_key(raw: &str) -> Result<Value, String> {
    let key = raw.trim();
    let shape_re = Regex::new(r"^[A-Za-z0-9._~+/=-]{20,512}$").unwrap();
    if !shape_re.is_match(key) || looks_like_placeholder(key) {
        return Err(
            "That doesn't look like a Google AI Studio key. Copy the whole key from aistudio.google.com/apikey, with no spaces."
                .to_string(),
        );
    }
    let out = Command::new("curl")
        .args([
            "-sS",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "--connect-timeout",
            "15",
            "-H",
            &format!("x-goog-api-key: {}", key),
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1",
        ])
        .output()
        .await
        .map_err(|_| {
            "Couldn't reach Google to check the key. Check your internet connection and try again."
                .to_string()
        })?;
    if !out.status.success() {
        return Err(
            "Couldn't reach Google to check the key. Check your internet connection and try again."
                .to_string(),
        );
    }
    let status = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !status.starts_with('2') {
        return Err(
            "Google didn't accept that key. Copy it again from aistudio.google.com/apikey. Your previous key, if any, is unchanged."
                .to_string(),
        );
    }
    let kf = key_file();
    if let Some(parent) = kf.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&kf, key).map_err(|e| e.to_string())?;
    chmod_600(&kf);
    let ending = &key[key.len().saturating_sub(4)..];
    Ok(json!({ "saved": true, "ending": ending }))
}

pub async fn speak_with_gemini(
    text: &str,
    voice: &str,
    target: &Path,
    style: Option<&str>,
) -> Result<(String, f64), String> {
    let key = match gemini_key() {
        Some(k) => k,
        None => {
            let placeholder = fs::read_to_string(key_file())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            let head = if placeholder {
                "The key file still holds placeholder text, not a key.\n\n"
            } else {
                "No Gemini key yet.\n\n"
            };
            return Err(format!(
                "{}1. Open aistudio.google.com/apikey and click \"Create API key\".\n2. Copy the whole key (older keys start with AIza, newer ones with AQ).\n3. Paste it into Flow Studio: Voice tab -> Google AI Studio key -> Save key. It is checked with Google and saved\n   only on this computer - never paste it into a chat.",
                head
            ));
        }
    };

    let prompt = match style {
        Some(s) if !s.trim().is_empty() => format!("Say {}: {}", s.trim(), text),
        _ => text.to_string(),
    };
    let payload = json!({
        "contents": [{ "parts": [{ "text": prompt }] }],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "voiceConfig": {
                    "prebuiltVoiceConfig": { "voiceName": voice }
                }
            }
        }
    });
    let payload_bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
        tts_model()
    );

    let mut child = Command::new("curl")
        .args([
            "-sS",
            "-X",
            "POST",
            "-w",
            "\n%{http_code}",
            "-H",
            "content-type: application/json",
            "-H",
            &format!("x-goog-api-key: {}", key),
            "--data-binary",
            "@-",
            &url,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to invoke curl for Gemini TTS: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(&payload_bytes).await.ok();
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("Gemini TTS request failed: {}", e))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (json_part, code_str) = stdout.rsplit_once('\n').unwrap_or((&stdout, "0"));
    let code: u16 = code_str.trim().parse().unwrap_or(0);
    let body: Value = serde_json::from_str(json_part).unwrap_or(Value::Null);
    if !(200..300).contains(&code) {
        let msg = body
            .pointer("/error/message")
            .and_then(|v| v.as_str())
            .unwrap_or("no detail");
        return Err(format!("Gemini TTS refused this take ({}): {}", code, msg));
    }

    let parts = body
        .pointer("/candidates/0/content/parts")
        .and_then(|v| v.as_array())
        .ok_or("Gemini returned no audio for this line.")?;
    let inline = parts
        .iter()
        .filter_map(|p| p.get("inlineData"))
        .find(|d| d.get("data").and_then(|v| v.as_str()).is_some())
        .ok_or("Gemini returned no audio for this line.")?;

    let mime = inline
        .get("mimeType")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let rate_re = Regex::new(r"rate=(\d+)").unwrap();
    let rate: u32 = rate_re
        .captures(mime)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(24000);
    let data_b64 = inline
        .get("data")
        .and_then(|v| v.as_str())
        .ok_or("Gemini returned no audio data.")?;
    let pcm = base64_decode(data_b64)?;

    let raw_pcm = target.with_extension("pcm");
    fs::write(&raw_pcm, &pcm).map_err(|e| e.to_string())?;

    let target_s = target.to_string_lossy().into_owned();
    let raw_s = raw_pcm.to_string_lossy().into_owned();
    let ff = Command::new(ffmpeg_bin())
        .args([
            "-y",
            "-f",
            "s16le",
            "-ar",
            &rate.to_string(),
            "-ac",
            "1",
            "-i",
            &raw_s,
            "-af",
            "highpass=f=80,loudnorm=I=-16:TP=-1.5:LRA=11",
            "-ar",
            "48000",
            "-ac",
            "2",
            &target_s,
        ])
        .output()
        .await;
    let _ = fs::remove_file(&raw_pcm);
    let ff = ff.map_err(|e| format!("ffmpeg failed: {}", e))?;
    if !ff.status.success() {
        return Err(format!(
            "ffmpeg failed converting Gemini audio: {}",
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
        .map_err(|e| format!("ffprobe failed: {}", e))?;
    let duration: f64 = String::from_utf8_lossy(&pr.stdout)
        .trim()
        .parse()
        .unwrap_or(0.0);
    Ok((target_s, duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gemini_voices_count() {
        assert_eq!(GEMINI_VOICES.len(), 30);
        assert!(looks_like_placeholder("YOUR_API_KEY"));
        assert!(!looks_like_placeholder("AIzaSyD1234567890abcdefGHIJKL"));
    }
}

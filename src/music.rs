use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use tokio::time::{sleep, Duration, Instant};

use crate::cdp::CdpPage;
use crate::chrome::get_page_matching;

pub const FLOW_MUSIC_URL: &str = "https://www.flowmusic.app/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowMusicTrack {
    pub id: String,
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FlowMusicArgs {
    pub action: String,
    pub prompt: Option<String>,
    pub wait_seconds: Option<f64>,
}

async fn list_tracks(page: &CdpPage) -> Result<Vec<FlowMusicTrack>, String> {
    let val = page
        .eval_json(
            r#"(() => {
                const seen = new Set();
                const tracks = [];
                for (const a of document.querySelectorAll('a[href*="/song/"]')) {
                    const href = a.href;
                    const m = href.match(/\/song\/([0-9a-f-]{8,})/i);
                    const id = m && m[1];
                    if (!id || seen.has(id)) continue;
                    const title = (a.innerText || a.getAttribute('aria-label') || '').trim();
                    if (!title) continue;
                    seen.add(id);
                    tracks.push({ id, title, url: href });
                }
                return tracks;
            })()"#,
        )
        .await?;
    serde_json::from_value(val).map_err(|e| e.to_string())
}

async fn send_prompt(page: &CdpPage, prompt: &str) -> Result<(), String> {
    let prompt_json = serde_json::to_string(prompt).unwrap();
    let focused = page
        .eval_json(
            r#"(() => {
                const vis = (el) => {
                    const r = el.getBoundingClientRect();
                    return r.width > 0 && r.height > 0;
                };
                const lists = [
                    [...document.querySelectorAll('textarea')].filter(vis),
                    [...document.querySelectorAll('[contenteditable="true"]')].filter(vis),
                    [...document.querySelectorAll('[role="textbox"]')].filter(vis),
                ];
                for (const arr of lists) {
                    if (arr.length) {
                        const el = arr[arr.length - 1];
                        el.focus();
                        el.click();
                        return el.tagName === 'TEXTAREA' ? 'textarea' : 'ce';
                    }
                }
                return '';
            })()"#,
        )
        .await?
        .as_str()
        .unwrap_or("")
        .to_string();

    if focused.is_empty() {
        return Err(
            "Flow Music prompt input box not found. Make sure you are signed in and inside a Flow Music session."
                .to_string(),
        );
    }

    if focused == "textarea" {
        let _ = page
            .eval_json(&format!(
                r#"(() => {{
                    const el = document.activeElement;
                    if (el) {{
                        const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, 'value')?.set;
                        if (setter) setter.call(el, {p});
                        else el.value = {p};
                        el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                    }}
                }})()"#,
                p = prompt_json
            ))
            .await;
    } else {
        let _ = page.press_key("ControlOrMeta+a").await;
        let _ = page.press_key("Delete").await;
        page.insert_text(prompt).await?;
    }

    let clicked = page
        .eval_json(
            r#"(() => {
                const re = /send|submit|generate|create|gönder|oluştur/i;
                const btns = [...document.querySelectorAll('button, [role="button"]')].filter((b) => {
                    const r = b.getBoundingClientRect();
                    if (r.width <= 0 || r.height <= 0) return false;
                    const txt = (b.innerText || b.getAttribute('aria-label') || '').trim();
                    return re.test(txt);
                });
                if (btns.length) {
                    btns[btns.length - 1].click();
                    return true;
                }
                return false;
            })()"#,
        )
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if !clicked {
        page.press_key("Enter").await?;
    }
    Ok(())
}

pub async fn run_flow_music(args: FlowMusicArgs) -> Result<Value, String> {
    let page = get_page_matching(r"^https://(www\.)?flowmusic\.app", FLOW_MUSIC_URL).await?;
    match args.action.as_str() {
        "open" | "list" => {
            let tracks = list_tracks(&page).await?;
            Ok(json!({
                "url": page.url().await,
                "action": args.action,
                "tracks": tracks,
            }))
        }
        "generate" => {
            let prompt = args
                .prompt
                .as_deref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or("A non-empty `prompt` is required when action is 'generate'.")?;

            let before = list_tracks(&page).await?;
            let before_ids: HashSet<String> = before.into_iter().map(|t| t.id).collect();
            send_prompt(&page, prompt).await?;

            let wait_s = args.wait_seconds.unwrap_or(20.0).clamp(0.0, 180.0);
            let deadline = Instant::now() + Duration::from_secs_f64(wait_s);
            let mut new_tracks: Vec<FlowMusicTrack> = Vec::new();
            while Instant::now() < deadline {
                sleep(Duration::from_secs(3)).await;
                let cur = list_tracks(&page).await?;
                new_tracks = cur
                    .into_iter()
                    .filter(|t| !before_ids.contains(&t.id))
                    .collect();
                if !new_tracks.is_empty() {
                    break;
                }
            }
            let after = list_tracks(&page).await?;
            let note = if !new_tracks.is_empty() {
                format!("Generated {} new track(s).", new_tracks.len())
            } else {
                "Prompt sent to Flow Music. Generation may still be running in the browser; call flow_music with action='list' to check.".to_string()
            };
            Ok(json!({
                "url": page.url().await,
                "action": "generate",
                "tracks": after,
                "new_tracks": new_tracks,
                "note": note,
            }))
        }
        other => Err(format!(
            "Invalid flow_music action '{}'. Expected 'open', 'list', or 'generate'.",
            other
        )),
    }
}

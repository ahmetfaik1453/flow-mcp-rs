use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration, Instant};

use crate::cdp::CdpPage;
use crate::chrome::get_flow_page;
use crate::platform::{
    downloads_dir, extract_zip, flow_home_dir, output_root, system_downloads_dir,
};
use crate::queue::Job;
use crate::util::{in_english, sanitize_name, short_id};

pub const LATEST_IMAGE_MODEL: &str = "latest";
const ASSET_PREFIX: &str = "asset:";
const IMAGE_TIMEOUT_MS: u64 = 3 * 60_000;
const VIDEO_TIMEOUT_MS: u64 = 12 * 60_000;
const EDIT_TIMEOUT_MS: u64 = 10 * 60_000;

#[derive(Debug, Clone, Serialize)]
pub struct FlowState {
    pub url: String,
    #[serde(rename = "signedIn")]
    pub signed_in: bool,
    #[serde(rename = "inProject")]
    pub in_project: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits_remaining: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowAsset {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CharacterParams {
    pub name: String,
    pub image: Option<String>,
    pub describe: Option<String>,
    pub aspect_ratio: Option<String>,
    pub personality: Option<String>,
    pub voice: Option<String>,
}

/* ---------- Pure algorithms (tested directly) ---------- */

/// Picks the index of the newest non-Lite Nano Banana model version from Flow's model list.
pub fn newest_nano_banana(names: &[String]) -> Option<usize> {
    let ver_re = Regex::new(r"(?i)nano banana\s+(\d+(?:\.\d+)*)").unwrap();
    let lite_re = Regex::new(r"(?i)\blite\b").unwrap();
    let parse_ver = |n: &str| -> Option<Vec<u32>> {
        if lite_re.is_match(n) {
            return None;
        }
        let cap = ver_re.captures(n)?;
        Some(
            cap[1]
                .split('.')
                .map(|p| p.parse::<u32>().unwrap_or(0))
                .collect(),
        )
    };
    let mut best: Option<(usize, Vec<u32>)> = None;
    for (i, n) in names.iter().enumerate() {
        let v = match parse_ver(n) {
            Some(v) => v,
            None => continue,
        };
        let is_newer = match &best {
            None => true,
            Some((_, b)) => {
                let len = v.len().max(b.len());
                let mut newer = false;
                for k in 0..len {
                    let vx = *v.get(k).unwrap_or(&0);
                    let bx = *b.get(k).unwrap_or(&0);
                    if vx != bx {
                        newer = vx > bx;
                        break;
                    }
                }
                newer
            }
        };
        if is_newer {
            best = Some((i, v));
        }
    }
    best.map(|(i, _)| i)
}

fn is_legacy_image_model(model: Option<&str>) -> bool {
    let re = Regex::new(r"(?i)^\s*(nano banana( 2)?|latest)?\s*$").unwrap();
    re.is_match(model.unwrap_or(""))
}

const STOP_WORDS: &[&str] = &[
    "the", "and", "with", "from", "into", "over", "under", "that", "this", "then", "than",
    "are", "was", "for", "her", "his", "its", "their", "onto", "next", "near", "across",
    "wide", "shot", "close", "scene", "image",
];

fn content_words(text: &str) -> HashSet<String> {
    let re = Regex::new(r"[a-z0-9']{3,}").unwrap();
    let low = text.to_ascii_lowercase();
    re.find_iter(&low)
        .map(|m| m.as_str())
        .filter(|w| !STOP_WORDS.contains(w))
        .map(|w| w.to_string())
        .collect()
}

/// Matches returned agent tile prompts back to requested scenes by meaningful word overlap (>= 0.5).
pub fn match_scenes(scenes: &[String], prompts: &[String]) -> Vec<Vec<usize>> {
    let scene_words: Vec<HashSet<String>> = scenes.iter().map(|s| content_words(s)).collect();
    let mut pairs: Vec<(usize, usize, f64)> = Vec::with_capacity(scenes.len() * prompts.len());
    for (tile, prompt) in prompts.iter().enumerate() {
        let have = content_words(prompt);
        for (scene, want) in scene_words.iter().enumerate() {
            let score = if want.is_empty() {
                0.0
            } else {
                let hit = want.iter().filter(|w| have.contains(*w)).count();
                (hit as f64) / (want.len() as f64)
            };
            pairs.push((scene, tile, score));
        }
    }
    pairs.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); scenes.len()];
    let mut used: HashSet<usize> = HashSet::new();
    for first_pass in [true, false] {
        for &(scene, tile, score) in &pairs {
            if score < 0.5 || used.contains(&tile) || (first_pass && !out[scene].is_empty()) {
                continue;
            }
            out[scene].push(tile);
            used.insert(tile);
        }
    }
    out
}

/// Detects actual file extension from magic bytes (Chrome `allowAndName` omits extensions).
pub fn extension_of(file: &Path) -> &'static str {
    let mut head = [0u8; 12];
    if let Ok(mut f) = fs::File::open(file) {
        let _ = f.read(&mut head);
    }
    if head[0] == 0xff && head[1] == 0xd8 && head[2] == 0xff {
        return ".jpeg";
    }
    if head[0] == 0x89 && &head[1..4] == b"PNG" {
        return ".png";
    }
    if &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return ".webp";
    }
    if &head[4..8] == b"ftyp" {
        return ".mp4";
    }
    if &head[0..4] == b"GIF8" {
        return ".gif";
    }
    if head[0] == 0x50 && head[1] == 0x4b && head[2] == 0x03 && head[3] == 0x04 {
        return ".zip";
    }
    ".bin"
}

fn unpack_takes(zip: &Path, target_stem: &str) -> Result<Vec<String>, String> {
    let work = env::temp_dir().join(format!("flow-takes-{}", short_id()));
    let mut takes = extract_zip(zip, &work)?;
    takes.sort();
    let mut out = Vec::with_capacity(takes.len());
    for (i, path) in takes.iter().enumerate() {
        let ext = extension_of(path);
        let dest = if i == 0 {
            format!("{}{}", target_stem, ext)
        } else {
            format!("{}-v{}{}", target_stem, i + 1, ext)
        };
        fs::rename(path, &dest)
            .or_else(|_| fs::copy(path, &dest).map(|_| ()))
            .map_err(|e| format!("Failed saving take {}: {}", dest, e))?;
        out.push(dest);
    }
    let archive_dest = format!("{}-takes.zip", target_stem);
    let _ = fs::rename(zip, &archive_dest).or_else(|_| fs::copy(zip, &archive_dest).map(|_| ()));
    let _ = fs::remove_dir_all(&work);
    if out.is_empty() {
        return Err("Flow sent a ZIP with nothing usable inside it.".to_string());
    }
    Ok(out)
}

/* ---------- Character look persistence ---------- */

fn looks_file() -> std::path::PathBuf {
    flow_home_dir().join("characters.json")
}

fn load_looks() -> HashMap<String, String> {
    fs::read_to_string(looks_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn character_look(name: &str) -> Option<String> {
    load_looks().get(&name.to_ascii_lowercase()).cloned()
}

pub fn remember_character(name: &str, look: &str) {
    let mut all = load_looks();
    all.insert(name.to_ascii_lowercase(), look.trim().to_string());
    let _ = fs::create_dir_all(flow_home_dir());
    if let Ok(s) = serde_json::to_string_pretty(&all) {
        let _ = fs::write(looks_file(), s);
    }
}

/* ---------- Native CDP DOM Helpers ---------- */

/// Shared JS snippet injected inline for fast single-roundtrip ARIA & DOM operations.
const ARIA_HELPERS: &str = r#"
const _vis = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const st = getComputedStyle(el);
    return st.visibility !== 'hidden' && st.display !== 'none' && st.opacity !== '0';
};
const _accName = (el) => {
    const al = el.getAttribute && el.getAttribute('aria-label');
    if (al) return al.trim();
    const lb = el.getAttribute && el.getAttribute('aria-labelledby');
    if (lb) {
        const txt = lb.split(/\s+/).map(id => document.getElementById(id)?.innerText || '').join(' ').trim();
        if (txt) return txt;
    }
    return (el.innerText || el.textContent || el.getAttribute?.('alt') || el.getAttribute?.('title') || '').replace(/\s+/g, ' ').trim();
};
const _roleSel = (role) => {
    switch (role) {
        case 'button': return 'button, [role="button"]';
        case 'link': return 'a[href], [role="link"]';
        case 'radio': return 'input[type="radio"], [role="radio"]';
        case 'menuitem': return '[role="menuitem"], [role="menuitemradio"], [role="menuitemcheckbox"]';
        case 'option': return 'option, [role="option"]';
        case 'listbox': return 'select, [role="listbox"]';
        case 'tab': return '[role="tab"]';
        case 'textbox': return 'input:not([type="hidden"]):not([type="checkbox"]):not([type="radio"]), textarea, [role="textbox"], [contenteditable="true"]';
        case 'heading': return 'h1, h2, h3, h4, h5, h6, [role="heading"]';
        case 'navigation': return 'nav, [role="navigation"]';
        case 'img': return 'img, [role="img"]';
        case 'dialog': return 'dialog, [role="dialog"]';
        default: return '[role="' + role + '"]';
    }
};
const _findRole = (root, role, pattern, exact, flags) => {
    const scope = root || document;
    const els = [...scope.querySelectorAll(_roleSel(role))].filter(_vis);
    if (!pattern) return els;
    const re = exact ? null : new RegExp(pattern, flags || 'i');
    return els.filter(el => {
        const n = _accName(el);
        return exact ? n === pattern : re.test(n);
    });
};
const _tileId = (tile) => {
    const media = tile.querySelector('img[data-media-id], video[data-media-id], img[src], video[src]');
    const id = media && (media.getAttribute('data-media-id') || (media.getAttribute('src') || '').match(/[0-9a-f]{8}-[0-9a-f-]{27}/)?.[0]);
    if (id) return id;
    const title = tile.getAttribute('aria-label');
    return title ? 'title:' + title : null;
};
"#;

async fn eval_with_helpers(page: &CdpPage, body: &str) -> Result<Value, String> {
    let expr = format!("(() => {{ {} {} }})()", ARIA_HELPERS, body);
    page.eval_json(&expr).await
}

async fn click_role(
    page: &CdpPage,
    role: &str,
    pattern: &str,
    exact: bool,
) -> Result<bool, String> {
    let p_json = serde_json::to_string(pattern).unwrap();
    let res = eval_with_helpers(
        page,
        &format!(
            "const els = _findRole(document, '{}', {}, {}, 'i'); if (!els.length) return false; els[0].scrollIntoView({{block:'center'}}); els[0].click(); return true;",
            role, p_json, exact
        ),
    )
    .await?;
    Ok(res.as_bool().unwrap_or(false))
}

async fn is_visible_role(page: &CdpPage, role: &str, pattern: &str, exact: bool) -> bool {
    let p_json = serde_json::to_string(pattern).unwrap();
    eval_with_helpers(
        page,
        &format!(
            "return _findRole(document, '{}', {}, {}, 'i').length > 0;",
            role, p_json, exact
        ),
    )
    .await
    .ok()
    .and_then(|v| v.as_bool())
    .unwrap_or(false)
}

/// Event-driven DOM MutationObserver wait: resolves the exact millisecond the matching role appears
/// inside the browser (eliminating 200ms polling jitter and extra CDP round-trips).
async fn wait_visible_role(
    page: &CdpPage,
    role: &str,
    pattern: &str,
    exact: bool,
    timeout_ms: u64,
) -> bool {
    let r_json = serde_json::to_string(role).unwrap();
    let p_json = serde_json::to_string(pattern).unwrap();
    let script = format!(
        r#"return await new Promise((resolve) => {{
            const check = () => _findRole(document, {role}, {pat}, {exact}, 'i').length > 0;
            if (check()) return resolve(true);
            let done = false;
            const finish = (v) => {{ if (done) return; done = true; obs.disconnect(); clearTimeout(t); resolve(v); }};
            const obs = new MutationObserver(() => {{ if (check()) finish(true); }});
            obs.observe(document.documentElement || document.body, {{ childList: true, subtree: true, attributes: true }});
            const t = setTimeout(() => finish(check()), {timeout});
        }});"#,
        role = r_json,
        pat = p_json,
        exact = exact,
        timeout = timeout_ms
    );
    eval_with_helpers(page, &script)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

async fn scroll_to_top(page: &CdpPage) {
    let _ = page
        .eval_json("document.querySelectorAll('.page-container').forEach(e => e.scrollTop = 0); true")
        .await;
    page.pause(400).await;
}

async fn leave_side_menu(page: &CdpPage) {
    let _ = page
        .eval_json("const f = document.activeElement; if (f && f.closest && f.closest('mat-sidenav')) f.blur(); true")
        .await;
}

async fn clear_backdrops(page: &CdpPage) {
    for _ in 0..4 {
        let clicked = page
            .eval_json(
                "(() => { const b = document.querySelectorAll('.cdk-overlay-backdrop.cdk-overlay-backdrop-showing'); if (!b.length) return false; b[b.length-1].click(); return true; })()",
            )
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !clicked {
            break;
        }
        page.pause(500).await;
    }
}

async fn dismiss_overlays(page: &CdpPage) {
    leave_side_menu(page).await;
    let _ = page.press_key("Escape").await;
    let _ = click_role(page, "button", "Close account panel", true).await;
    clear_backdrops(page).await;
}

async fn has_composer(page: &CdpPage) -> bool {
    let live_check = page
        .eval_json(
            "(() => location.href.includes('/project/') || !!document.querySelector('[contenteditable=\"true\"], textarea, input[placeholder*=\"create\" i]'))()",
        )
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if live_check {
        return true;
    }
    let url = page.url().await;
    if url.contains("/project/") {
        return true;
    }
    is_visible_role(page, "button", "Start generation", false).await
}

async fn ensure_in_project(page: &CdpPage) -> Result<(), String> {
    if has_composer(page).await {
        return Ok(());
    }
    async fn try_open(p: &CdpPage) -> bool {
        let _ = p
            .eval_json(
                "(() => { const el = [...document.querySelectorAll('button, a, [role=\"button\"]')].find(e => /new project|yeni proje|create project|proje oluştur/i.test((e.innerText || e.getAttribute('aria-label') || ''))); if (el) { el.scrollIntoView({block:'center'}); el.click(); return true; } return false; })()",
            )
            .await;
        if p.wait_for_url_regex(r"/project/", 5_000).await.is_ok() {
            p.pause(1000).await;
            return true;
        }
        let pat = "(new project|yeni proje|create project|proje oluştur|start creating|get started|create with flow)";
        if click_role(p, "button", pat, false).await.unwrap_or(false)
            || click_role(p, "link", pat, false).await.unwrap_or(false)
            || p.eval_json("(() => { const a = document.querySelector('a[href*=\"/project/\"]'); if (!a) return false; a.scrollIntoView({block:'center'}); a.click(); return true; })()")
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            if p.wait_for_url_regex(r"/project/", 15_000).await.is_ok() {
                p.pause(1000).await;
                return true;
            }
        }
        false
    }

    if try_open(page).await {
        return Ok(());
    }
    if click_role(page, "button", "projects", false).await.unwrap_or(false) {
        page.pause(1200).await;
        if page.url().await.contains("/project/") || try_open(page).await {
            return Ok(());
        }
    }
    if click_role(page, "button", "create image|create video", false)
        .await
        .unwrap_or(false)
    {
        if page.wait_for_url_regex(r"/project/", 15_000).await.is_ok() {
            page.pause(1000).await;
            return Ok(());
        }
    }
    let labels = page
        .eval_json(
            "(() => [...document.querySelectorAll('button, a, [role=\"button\"]')].filter(el => { const r = el.getBoundingClientRect(); return r.width > 0 && r.height > 0; }).map(el => (el.innerText || el.getAttribute('aria-label') || '').trim()).filter(Boolean).slice(0, 20))()",
        )
        .await
        .unwrap_or(json!([]));
    Err(format!(
        "Signed in, but no project is open and '+ New project' button was not found. Visible controls: {}",
        labels
    ))
}

async fn read_credits(page: &CdpPage) -> Result<Option<i64>, String> {
    dismiss_overlays(page).await;
    scroll_to_top(page).await;
    if !click_role(page, "button", "Account details", true).await? {
        return Ok(None);
    }
    let visible = wait_visible_role(page, "link", "Google Flow credits", false, 5000).await;
    let res = if visible {
        let txt = eval_with_helpers(
            page,
            "const els = _findRole(document, 'link', 'Google Flow credits', false, 'i'); return els.length ? (els[0].innerText || '') : '';",
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
        let digits: String = txt.chars().filter(|c| c.is_ascii_digit()).collect();
        digits.parse::<i64>().ok()
    } else {
        None
    };
    dismiss_overlays(page).await;
    page.pause(300).await;
    Ok(res)
}

pub async fn get_flow_state(detailed: bool) -> Result<FlowState, String> {
    let page = get_flow_page().await?;
    let mut url = page.url().await;
    let signed_in = !url.contains("/about") && !url.contains("accounts.google.com");
    let mut in_project = has_composer(&page).await;
    let mut auto_err: Option<String> = None;
    if signed_in && !in_project {
        match ensure_in_project(&page).await {
            Ok(()) => {
                url = page.url().await;
                in_project = has_composer(&page).await;
            }
            Err(e) => auto_err = Some(e),
        }
    }
    let mut state = FlowState {
        url,
        signed_in,
        in_project,
        plan: None,
        credits_remaining: None,
        composer: None,
        hint: None,
    };
    if !signed_in {
        state.hint = Some(
            "Not signed in. Run `flow-mcp login` and sign in to Google in the Flow Chrome window."
                .to_string(),
        );
    } else if !in_project {
        state.hint = Some(auto_err.unwrap_or_else(|| {
            "Signed in, but no project is open. Open or create a project in the Flow Chrome window."
                .to_string()
        }));
    } else if detailed {
        state.plan = eval_with_helpers(
            &page,
            "const els = _findRole(document, 'button', 'Account details', true); return els.length ? (els[0].innerText || '').trim().split('\\n')[0] : null;",
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()));
        state.credits_remaining = read_credits(&page).await.ok().flatten();
        state.composer = eval_with_helpers(
            &page,
            "const els = _findRole(document, 'button', 'settings trigger|generation settings|üretim ayarları|ayarlar tetikleyicisi|ayarlar', false, 'i'); return els.length ? (els[0].innerText || '').replace(/\\s+/g, ' ').trim() : null;",
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()));
    }
    Ok(state)
}

async fn require_in_project(state: &mut FlowState) -> Result<CdpPage, String> {
    if !state.signed_in {
        return Err(state
            .hint
            .clone()
            .unwrap_or_else(|| "Not signed in to Flow.".to_string()));
    }
    let page = get_flow_page().await?;
    if !state.in_project {
        ensure_in_project(&page).await?;
        state.in_project = true;
        state.url = page.url().await;
        state.hint = None;
    }
    Ok(page)
}

async fn media_ids(page: &CdpPage) -> Result<Vec<String>, String> {
    let val = eval_with_helpers(
        page,
        "return [...document.querySelectorAll('flow-grid-tile-container')].map(_tileId).filter(Boolean);",
    )
    .await?;
    Ok(serde_json::from_value(val).unwrap_or_default())
}

async fn click_project_nav(page: &CdpPage, item: &str) -> bool {
    let item_json = serde_json::to_string(item).unwrap();
    let ok = eval_with_helpers(
        page,
        &format!(
            "const navs = _findRole(document, 'navigation', 'Project navigation', false, 'i'); if (!navs.length) return false; const re = new RegExp({item} + '\\\\s*$'); const btn = [...navs[0].querySelectorAll('button, a')].find(el => _vis(el) && re.test((el.innerText || el.textContent || '').trim())); if (!btn) return false; btn.click(); return true;",
            item = item_json
        ),
    )
    .await
    .ok()
    .and_then(|v| v.as_bool())
    .unwrap_or(false);
    if ok {
        leave_side_menu(page).await;
    }
    ok
}

async fn open_project_nav(page: &CdpPage, item: &str) -> Result<(), String> {
    if click_project_nav(page, item).await {
        return Ok(());
    }
    let u = page.url().await;
    page.goto(&in_english(&u)).await?;
    page.pause(3000).await;
    if click_project_nav(page, item).await {
        return Ok(());
    }
    Err(format!(
        "Flow's left-hand menu is not showing, so \"{}\" could not be opened. Show the menu in the Flow window and try again.",
        item
    ))
}

async fn show_all_media(page: &CdpPage, thorough: bool) {
    if click_project_nav(page, "All media").await {
        return;
    }
    if !thorough {
        return;
    }
    if !click_role(page, "button", "Filtering and sorting options", false)
        .await
        .unwrap_or(false)
    {
        return;
    }
    page.pause(600).await;
    let has_checked = page
        .eval_json("document.querySelectorAll('.cdk-overlay-container input[type=checkbox]:checked').length > 0")
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if has_checked {
        let _ = click_role(page, "button", "Clear all filters", false).await;
        page.pause(600).await;
    }
    let _ = page
        .eval_json(
            "(() => { const lbls = [...document.querySelectorAll('.cdk-overlay-container label')]; const n = lbls.find(l => /^\\s*Newest\\s*$/.test(l.innerText || '')); const r = n && n.querySelector('input[type=radio]'); if (r && !r.checked) r.click(); return true; })()",
        )
        .await;
    page.pause(400).await;
    let _ = page.press_key("Escape").await;
    clear_backdrops(page).await;
}

async fn ensure_project_grid(page: &CdpPage) {
    dismiss_overlays(page).await;
    let url = page.url().await;
    let root_re = Regex::new(r"^https://[^/]+/project/[0-9a-f-]{36}").unwrap();
    if let Some(m) = root_re.find(&url) {
        let root = m.as_str();
        let cur_path = url.split('?').next().unwrap_or(&url);
        if cur_path != root {
            let _ = page.goto(&in_english(root)).await;
            page.pause(2500).await;
        }
    }
    show_all_media(page, true).await;
    page.pause(800).await;
    scroll_to_top(page).await;
}

fn downloads_now() -> HashSet<String> {
    let mut seen = HashSet::new();
    for dir in [downloads_dir(), system_downloads_dir()] {
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                seen.insert(e.path().to_string_lossy().into_owned());
            }
        }
    }
    seen
}

async fn wait_for_downloaded_file(before: &HashSet<String>, timeout_ms: u64) -> Result<std::path::PathBuf, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut stable: Option<(std::path::PathBuf, u64)> = None;
    while Instant::now() < deadline {
        sleep(Duration::from_millis(250)).await;
        for dir in [downloads_dir(), system_downloads_dir()] {
            let entries = match fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let fname = entry.file_name().to_string_lossy().into_owned();
                let full = path.to_string_lossy().into_owned();
                if before.contains(&full) || fname.ends_with(".crdownload") || fname.starts_with('.') {
                    continue;
                }
                let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if let Some((ref sp, sz)) = stable {
                    if sp == &path && sz == size && size > 0 {
                        return Ok(path);
                    }
                }
                stable = Some((path, size));
            }
        }
    }
    Err("Flow started the download but no file arrived in either the tool's folder or ~/Downloads.".to_string())
}

async fn use_own_download_dir(page: &CdpPage) {
    let d = downloads_dir();
    let _ = fs::create_dir_all(&d);
    let _ = page.set_download_dir(&d.to_string_lossy()).await;
}

fn tile_selector_js(id_or_title: &str) -> String {
    if let Some(title) = id_or_title.strip_prefix("title:") {
        let t_json = serde_json::to_string(title).unwrap();
        format!(
            "[...document.querySelectorAll('flow-grid-tile-container')].find(t => t.getAttribute('aria-label') === {})",
            t_json
        )
    } else {
        let id_json = serde_json::to_string(id_or_title).unwrap();
        format!(
            "[...document.querySelectorAll('flow-grid-tile-container')].find(t => t.querySelector('[data-media-id=' + JSON.stringify({id}) + ']') || [...t.querySelectorAll('[src]')].some(el => (el.getAttribute('src') || '').includes({id})))",
            id = id_json
        )
    }
}

async fn hover_tile_by_js(page: &CdpPage, find_expr: &str, settle_ms: u64) -> Result<bool, String> {
    let val = page
        .eval_json(&format!(
            "(() => {{ const el = {}; if (!el) return null; el.scrollIntoView({{block:'center'}}); const r = el.getBoundingClientRect(); return {{ x: r.x + r.width / 2, y: r.y + r.height / 2 }}; }})()",
            find_expr
        ))
        .await?;
    if let (Some(x), Some(y)) = (val.get("x").and_then(|v| v.as_f64()), val.get("y").and_then(|v| v.as_f64())) {
        page.mouse_move(x, y).await?;
        page.pause(settle_ms).await;
        Ok(true)
    } else {
        Ok(false)
    }
}

async fn rename_tile(page: &CdpPage, id_or_title: &str, new_title: &str) -> bool {
    let find = tile_selector_js(id_or_title);
    if !hover_tile_by_js(page, &find, 900).await.unwrap_or(false) {
        return false;
    }
    let opened_more = eval_with_helpers(
        page,
        &format!(
            "const t = {}; if (!t) return false; const b = _findRole(t, 'button', 'More options', false, 'i')[0]; if (!b) return false; b.click(); return true;",
            find
        ),
    )
    .await
    .ok()
    .and_then(|v| v.as_bool())
    .unwrap_or(false);
    if !opened_more {
        return false;
    }
    if !wait_visible_role(page, "menuitem", "Rename", true, 4000).await {
        let _ = page.press_key("Escape").await;
        return false;
    }
    if !click_role(page, "menuitem", "Rename", true).await.unwrap_or(false) {
        return false;
    }
    page.pause(1200).await;
    let _ = page.press_key("ControlOrMeta+a").await;
    let _ = page.insert_text(new_title).await;
    let _ = page.press_key("Enter").await;
    page.pause(1500).await;
    true
}

async fn download_tile(
    page: &CdpPage,
    id_or_title: &str,
    fallback_title: Option<&str>,
    target_stem: &str,
    quality: &str,
) -> Result<Vec<String>, String> {
    use_own_download_dir(page).await;
    let mut last_err = "Download failed".to_string();
    for _ in 0..3 {
        let before = downloads_now();
        let find = tile_selector_js(id_or_title);
        let mut hovered = hover_tile_by_js(page, &find, 250).await.unwrap_or(false);
        let active_find = if hovered {
            find
        } else if let Some(ft) = fallback_title {
            let f2 = tile_selector_js(&format!("title:{}", ft));
            hovered = hover_tile_by_js(page, &f2, 250).await.unwrap_or(false);
            f2
        } else {
            find
        };
        if !hovered {
            last_err = format!("The finished tile is no longer in the grid ({}).", id_or_title);
            page.pause(1500).await;
            continue;
        }
        let clicked_more = eval_with_helpers(
            page,
            &format!(
                "const t = {}; if (!t) return false; const b = _findRole(t, 'button', 'More options', false, 'i')[0]; if (!b) return false; b.click(); return true;",
                active_find
            ),
        )
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
        if !clicked_more {
            let box_val = page
                .eval_json(&format!(
                    "(() => {{ const el = {}; if (!el) return null; const r = el.getBoundingClientRect(); return {{ x: r.x + r.width/2, y: r.y + r.height/2 }}; }})()",
                    active_find
                ))
                .await
                .unwrap_or(Value::Null);
            if let (Some(x), Some(y)) = (
                box_val.get("x").and_then(|v| v.as_f64()),
                box_val.get("y").and_then(|v| v.as_f64()),
            ) {
                let _ = page.mouse_click(x, y, true).await;
            }
        }
        if !wait_visible_role(page, "menuitem", "Download", true, 8000).await {
            let items = page
                .eval_json("[...document.querySelectorAll('[role=\"menuitem\"]')].map(m => (m.textContent || '').replace(/\\s+/g, ' ').trim())")
                .await
                .unwrap_or(json!([]));
            last_err = format!("Flow's tile menu has no Download item. It offered: {}", items);
            let _ = page.press_key("Escape").await;
            page.pause(2000).await;
            continue;
        }
        let _ = click_role(page, "menuitem", "Download", true).await;
        if wait_visible_role(page, "menuitem", "original", false, 3000).await {
            if quality == "upscaled" {
                let clicked_up = page
                    .eval_json(
                        "(() => { const ms = [...document.querySelectorAll('[role=\"menuitem\"]:not([aria-disabled=\"true\"]):not([disabled])')]; const u = ms.find(m => /upscaled/i.test(m.innerText || '')); if (u) { u.click(); return true; } return false; })()",
                    )
                    .await
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !clicked_up {
                    let _ = click_role(page, "menuitem", "original", false).await;
                }
            } else {
                let _ = click_role(page, "menuitem", "original", false).await;
            }
        }
        let wait_ms = if quality == "upscaled" { 600_000 } else { 180_000 };
        match wait_for_downloaded_file(&before, wait_ms).await {
            Ok(file) => {
                let ext = extension_of(&file);
                let saved = if ext == ".zip" {
                    unpack_takes(&file, target_stem)?
                } else {
                    let target = format!("{}{}", target_stem, ext);
                    fs::rename(&file, &target)
                        .or_else(|_| fs::copy(&file, &target).map(|_| ()))
                        .map_err(|e| e.to_string())?;
                    vec![target]
                };
                let _ = page.press_key("Escape").await;
                scroll_to_top(page).await;
                return Ok(saved);
            }
            Err(e) => {
                last_err = e;
                let _ = page.press_key("Escape").await;
                page.pause(2000).await;
            }
        }
    }
    Err(last_err)
}

async fn download_media(
    page: &CdpPage,
    media_id: &str,
    target_stem: &str,
    quality: &str,
) -> Result<Vec<String>, String> {
    scroll_to_top(page).await;
    page.pause(2500).await;
    let find = tile_selector_js(media_id);
    let title = page
        .eval_json(&format!(
            "(() => {{ const el = {}; return el ? el.getAttribute('aria-label') : null; }})()",
            find
        ))
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()));
    download_tile(page, media_id, title.as_deref(), target_stem, quality).await
}

async fn scan_grid<F>(page: &CdpPage, mut stop_at: F) -> Result<Vec<FlowAsset>, String>
where
    F: FnMut(&[FlowAsset]) -> bool,
{
    dismiss_overlays(page).await;
    show_all_media(page, false).await;
    page.pause(600).await;
    scroll_to_top(page).await;

    let mut order: Vec<String> = Vec::new();
    let mut seen: HashMap<String, FlowAsset> = HashMap::new();
    for _ in 0..200 {
        let batch_val = eval_with_helpers(
            page,
            "return [...document.querySelectorAll('flow-grid-tile-container')].map(t => ({ name: t.getAttribute('aria-label') || '', kind: t.querySelector('flow-scene-tile') ? 'scene' : t.querySelector('flow-video-tile') ? 'video' : 'image', id: _tileId(t) }));",
        )
        .await?;
        let batch: Vec<FlowAsset> = serde_json::from_value(batch_val).unwrap_or_default();
        for a in batch {
            if a.name.is_empty() {
                continue;
            }
            if let Some(existing) = seen.get_mut(&a.name) {
                if existing.id.is_none() && a.id.is_some() {
                    existing.id = a.id;
                }
            } else {
                order.push(a.name.clone());
                seen.insert(a.name.clone(), a);
            }
        }
        let current: Vec<FlowAsset> = order.iter().filter_map(|k| seen.get(k).cloned()).collect();
        if stop_at(&current) {
            return Ok(current);
        }
        let moved = page
            .eval_json(
                "(() => { const el = document.querySelector('.page-container'); if (!el) return false; const b = el.scrollTop; el.scrollTop = b + el.clientHeight * 0.8; return el.scrollTop > b; })()",
            )
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !moved {
            break;
        }
        page.pause(700).await;
    }
    Ok(order.into_iter().filter_map(|k| seen.remove(&k)).collect())
}

async fn fresh_media(page: &CdpPage, before: &[String], kind: Option<&str>) -> Result<Vec<String>, String> {
    let before_set: HashSet<&str> = before.iter().map(|s| s.as_str()).collect();
    let val = eval_with_helpers(
        page,
        r#"return [...document.querySelectorAll('flow-grid-tile-container')].map(t => ({
            id: _tileId(t),
            kind: t.querySelector('flow-video-tile') ? 'video' : t.querySelector('flow-image-tile') ? 'image' : 'other',
            label: t.getAttribute('aria-label') || '',
            busy: /\d+%/.test(t.innerText || '') || (!!t.querySelector('flow-video-tile') && !t.querySelector('img[alt="Generated video thumbnail"], video'))
        }));"#,
    )
    .await?;
    let mut out = Vec::new();
    let mut dedup = HashSet::new();
    if let Some(arr) = val.as_array() {
        for t in arr {
            let id = match t.get("id").and_then(|v| v.as_str()) {
                Some(s) if !s.is_empty() => s,
                _ => continue,
            };
            let label = t.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let busy = t.get("busy").and_then(|v| v.as_bool()).unwrap_or(true);
            let k = t.get("kind").and_then(|v| v.as_str()).unwrap_or("other");
            if before_set.contains(id) || label.starts_with("fm-") || busy {
                continue;
            }
            if let Some(want) = kind {
                if k != want {
                    continue;
                }
            }
            if dedup.insert(id.to_string()) {
                out.push(id.to_string());
            }
        }
    }
    Ok(out)
}

async fn new_error_tiles(page: &CdpPage, before: &[String]) -> usize {
    let ids_json = serde_json::to_string(before).unwrap();
    eval_with_helpers(
        page,
        &format!(
            "const seen = new Set({}); let errors = 0; for (const t of document.querySelectorAll('flow-grid-tile-container')) {{ const id = _tileId(t); if (id && seen.has(id)) break; if (t.querySelector('flow-error-tile')) errors++; }} return errors;",
            ids_json
        ),
    )
    .await
    .ok()
    .and_then(|v| v.as_u64())
    .unwrap_or(0) as usize
}

async fn retry_first_error_tile(page: &CdpPage) -> bool {
    if !hover_tile_by_js(page, "document.querySelector('flow-grid-tile-container:has(flow-error-tile)')", 900)
        .await
        .unwrap_or(false)
    {
        return false;
    }
    let ok = eval_with_helpers(
        page,
        "const t = document.querySelector('flow-grid-tile-container:has(flow-error-tile)'); if (!t) return false; const b = _findRole(t, 'button', 'Retry', true)[0]; if (!b) return false; b.click(); return true;",
    )
    .await
    .ok()
    .and_then(|v| v.as_bool())
    .unwrap_or(false);
    if ok {
        page.pause(1500).await;
        scroll_to_top(page).await;
    }
    ok
}

async fn wait_for_new_media(
    page: &CdpPage,
    before: &[String],
    count: usize,
    timeout_ms: u64,
    job: Option<&Arc<Mutex<Job>>>,
    kind: Option<&str>,
) -> Result<Vec<String>, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut retries_left = if let Some(j) = job {
        j.lock().await.params.retries.unwrap_or(1)
    } else {
        1
    };
    let mut failures = 0usize;
    let mut seen_key = String::new();
    while Instant::now() < deadline {
        page.pause(2000).await;
        let fresh = fresh_media(page, before, kind).await?;
        if fresh.len() >= count {
            let picked: Vec<String> = fresh.into_iter().take(count).collect();
            let has_title = picked.iter().any(|id| id.starts_with("title:"));
            let joined = picked.join("|");
            if !has_title || joined == seen_key {
                return Ok(picked);
            }
            seen_key = joined;
            if let Some(j) = job {
                j.lock().await.progress = Some("Flow is finishing the video".to_string());
            }
            continue;
        }
        let progress = page
            .eval_json(
                "[...document.querySelectorAll('flow-grid-tile-container')].slice(0, 8).map(t => (t.innerText || '').match(/\\d+%/)?.[0]).filter(Boolean).join(', ')",
            )
            .await
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        if let Some(j) = job {
            j.lock().await.progress = if progress.is_empty() {
                None
            } else {
                Some(progress.clone())
            };
        }
        let errors = if progress.is_empty() {
            new_error_tiles(page, before).await
        } else {
            0
        };
        if errors == 0 {
            continue;
        }
        failures += errors;
        if retries_left > 0 {
            retries_left -= 1;
            if let Some(j) = job {
                j.lock().await.progress = Some("Flow failed, retrying".to_string());
            }
            if retry_first_error_tile(page).await {
                continue;
            }
        }
        if !fresh.is_empty() {
            return Ok(fresh);
        }
        return Err(format!(
            "Flow failed this generation {} time(s) (\"Sorry, this image/video failed to generate\"). Nothing was charged. Try again later or reword the prompt.",
            failures
        ));
    }
    Err(format!(
        "Timed out after {}s waiting for Flow to finish.",
        timeout_ms / 1000
    ))
}

async fn open_settings(page: &CdpPage) -> Result<(), String> {
    for _ in 0..3 {
        if is_visible_role(page, "radio", "^(Image|Resim|Görsel)$", false).await {
            return Ok(());
        }
        let _ = click_role(
            page,
            "button",
            "settings trigger|generation settings|üretim ayarları|nano banana|veo|omni|imagen|\\bx[1-4]\\b",
            false,
        )
        .await;
        if wait_visible_role(page, "radio", "^(Image|Video|Resim|Görsel)$", false, 3000).await {
            return Ok(());
        }
    }
    Err("Could not open Flow's generation settings popover.".to_string())
}

async fn pick_radio(page: &CdpPage, name: &str, exact: bool) -> Result<(), String> {
    let n_json = serde_json::to_string(name).unwrap();
    let res = eval_with_helpers(
        page,
        &format!(
            "const els = _findRole(document, 'radio', {}, {}, 'i'); if (!els.length) return 'missing'; const r = els[0]; const chk = r.checked || r.getAttribute('aria-checked') === 'true'; if (!chk) r.click(); return chk ? 'already' : 'clicked';",
            n_json, exact
        ),
    )
    .await?;
    match res.as_str() {
        Some("clicked") => {
            page.pause(500).await;
            Ok(())
        }
        Some("already") => Ok(()),
        _ => Err(format!(
            "Flow has no \"{}\" option for the current mode/model.",
            name
        )),
    }
}

async fn pick_model(page: &CdpPage, model: &str) -> Result<(), String> {
    let latest = model == LATEST_IMAGE_MODEL;
    let shown = eval_with_helpers(
        page,
        "const b = _findRole(document, 'button', 'Select model family', false, 'i')[0]; return b ? (b.innerText || '').replace(/\\s+/g, ' ').trim() : '';",
    )
    .await
    .ok()
    .and_then(|v| v.as_str().map(|s| s.to_string()))
    .unwrap_or_default();
    if !latest && shown.to_ascii_lowercase().contains(&model.to_ascii_lowercase()) {
        return Ok(());
    }
    let _ = click_role(page, "button", "Select model family", false).await;
    wait_visible_role(page, "menuitem", "", false, 5000).await;
    let names_val = eval_with_helpers(
        page,
        "return _findRole(document, 'menuitem', '', false, 'i').map(m => (m.innerText || '').replace(/\\s+/g, ' ').trim());",
    )
    .await?;
    let names: Vec<String> = serde_json::from_value(names_val).unwrap_or_default();
    let idx = if latest {
        newest_nano_banana(&names)
    } else {
        names
            .iter()
            .position(|n| n.to_ascii_lowercase().contains(&model.to_ascii_lowercase()))
    };
    if idx.is_none() || (latest && shown.contains(&names[idx.unwrap()])) {
        let _ = page.press_key("Escape").await;
        clear_backdrops(page).await;
        if idx.is_none() && !latest {
            return Err(format!(
                "Model \"{}\" not found. Available here: {}",
                model,
                names.join(", ")
            ));
        }
        return Ok(());
    }
    let i = idx.unwrap();
    let _ = eval_with_helpers(
        page,
        &format!(
            "const ms = _findRole(document, 'menuitem', '', false, 'i'); if (ms[{i}]) ms[{i}].click(); return true;"
        ),
    )
    .await;
    page.pause(700).await;
    Ok(())
}

// Flow's current UI sets the shape through a dropdown button labelled "Aspect ratio: 9:16" (default 9:16 = portrait),
// whose menu items read "16:9 Widescreen". Older UIs used a radio per ratio; both are handled. A ratio that cannot be
// confirmed fails the scene instead of silently generating in the wrong shape.
async fn pick_aspect_ratio(page: &CdpPage, ratio: &str) -> Result<(), String> {
    if is_visible_role(page, "button", "^Aspect ratio", false).await {
        let cur = eval_with_helpers(
            page,
            "const b = _findRole(document, 'button', '^Aspect ratio', false, 'i')[0]; return b ? (b.getAttribute('aria-label') || '') : '';",
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
        if cur.contains(ratio) {
            return Ok(());
        }
        let _ = click_role(page, "button", "^Aspect ratio", false).await;
        let opt_pat = format!("^{}\\b", ratio);
        if !wait_visible_role(page, "menuitemradio", &opt_pat, false, 4000).await {
            return Err(format!("Flow's aspect ratio menu has no \"{}\" option.", ratio));
        }
        let _ = click_role(page, "menuitemradio", &opt_pat, false).await;
        page.pause(500).await;
        let now = eval_with_helpers(
            page,
            "const b = _findRole(document, 'button', '^Aspect ratio', false, 'i')[0]; return b ? (b.getAttribute('aria-label') || '') : '';",
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
        if !now.contains(ratio) {
            return Err(format!(
                "Could not set aspect ratio {} (Flow shows \"{}\").",
                ratio, now
            ));
        }
        return Ok(());
    }
    pick_radio(page, ratio, true).await
}

async fn apply_settings(page: &CdpPage, job: &Arc<Mutex<Job>>) -> Result<i64, String> {
    let s = job.lock().await.params.clone();
    let frames_mode = s.first_frame.is_some() || s.last_frame.is_some();
    open_settings(page).await?;
    pick_radio(
        page,
        if s.kind == "image" {
            "^(Image|Resim|Görsel)$"
        } else {
            "^Video$"
        },
        false,
    )
    .await?;
    if s.kind == "video" {
        pick_radio(
            page,
            if frames_mode {
                "^(Frames|Kareler)$"
            } else {
                "^(Ingredients|Malzemeler|Öğeler)$"
            },
            false,
        )
        .await?;
    }
    if let Some(ref ar) = s.aspect_ratio {
        pick_aspect_ratio(page, ar).await?;
    }
    let model = if s.kind == "image" && is_legacy_image_model(s.model.as_deref()) {
        Some(LATEST_IMAGE_MODEL.to_string())
    } else {
        s.model.clone()
    };
    if let Some(ref m) = model {
        pick_model(page, m).await?;
    }
    if s.kind == "video" {
        if let Some(ref res) = s.resolution {
            pick_radio(page, &format!("^{}", res), false).await?;
        }
        if let Some(dur) = s.duration {
            pick_radio(page, &format!("^{}\\s*(s|sn)$", dur), false).await?;
        }
    }
    pick_radio(page, &format!("x{}", s.variants.unwrap_or(1)), true).await?;
    page.pause(600).await;
    let has_cost = wait_visible_role(page, "link", "credits?$", false, 3000).await;
    let cost_text = if has_cost {
        eval_with_helpers(
            page,
            "const els = _findRole(document, 'link', 'credits?$', false, 'i'); return els.length ? (els[0].innerText || '') : '';",
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default()
    } else {
        String::new()
    };
    let _ = page.press_key("Escape").await;
    page.pause(400).await;
    if !has_cost && s.kind == "image" {
        return Ok(0);
    }
    let re = Regex::new(r"\d+").unwrap();
    re.find(&cost_text)
        .and_then(|m| m.as_str().parse::<i64>().ok())
        .ok_or_else(|| format!("Could not read the credit cost from Flow (\"{}\").", cost_text))
}

async fn upload_asset(page: &CdpPage, job_id: &str, file: &str, label: &str) -> Result<String, String> {
    if let Some(rest) = file.strip_prefix(ASSET_PREFIX) {
        return Ok(rest.trim().to_string());
    }
    let p = Path::new(file);
    if !p.exists() {
        return Err(format!("File not found: {}", file));
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    let name = format!("fm-{}-{}{}", job_id, label, ext);
    let stage_dir = env::temp_dir().join(format!("flow-mcp-{}", short_id()));
    fs::create_dir_all(&stage_dir).map_err(|e| e.to_string())?;
    let staged = stage_dir.join(&name);
    fs::copy(p, &staged).map_err(|e| e.to_string())?;
    scroll_to_top(page).await;
    let _ = click_role(page, "button", "Add media menu", false).await;
    wait_visible_role(page, "menuitem", "Upload", true, 5000).await;
    let trigger = format!(
        "(() => {{ {} const m = _findRole(document, 'menuitem', 'Upload', true)[0]; if (!m) return false; m.click(); return true; }})()",
        ARIA_HELPERS
    );
    page.upload_with_file_chooser(&trigger, &[staged.to_string_lossy().into_owned()])
        .await?;

    let deadline = Instant::now() + Duration::from_secs(90);
    let n_json = serde_json::to_string(&name).unwrap();
    while Instant::now() < deadline {
        let ready = page
            .eval_json(&format!(
                "[...document.querySelectorAll('flow-grid-tile-container')].some(t => t.getAttribute('aria-label') === {} && t.querySelector('[data-media-id]'))",
                n_json
            ))
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if ready {
            page.pause(1000).await;
            return Ok(name);
        }
        sleep(Duration::from_millis(500)).await;
    }
    Err(format!(
        "Flow did not finish processing the upload \"{}\" within 90s.",
        name
    ))
}

async fn attach_asset(page: &CdpPage, opener_name: &str, exact_opener: bool, asset_name: &str) -> Result<(), String> {
    let mut opened = false;
    for attempt in 0..3 {
        if attempt > 0 {
            let _ = page.press_key("Escape").await;
            page.pause(800).await;
        }
        let _ = click_role(page, "button", opener_name, exact_opener).await;
        if wait_visible_role(page, "listbox", "Asset list", false, 5000).await
            || wait_visible_role(page, "tab", "All", true, 1000).await
        {
            opened = true;
            break;
        }
    }
    if !opened {
        return Err(format!(
            "Flow's media picker did not open (three tries) while attaching \"{}\". Nothing was generated.",
            asset_name
        ));
    }
    let _ = eval_with_helpers(
        page,
        "const all = _findRole(document, 'tab', 'All', true)[0]; if (all && all.getAttribute('aria-selected') !== 'true') all.click(); return true;",
    )
    .await;
    page.pause(800).await;

    let esc = regex::escape(asset_name);
    let pat = format!("^{}", esc);
    let mut found = click_role(page, "option", &pat, false).await.unwrap_or(false);
    if !found {
        for tab in ["Voices", "Characters", "Avatars", "Uploads"] {
            if click_role(page, "tab", tab, true).await.unwrap_or(false) {
                page.pause(1000).await;
                if click_role(page, "option", &pat, false).await.unwrap_or(false) {
                    found = true;
                    break;
                }
            }
        }
    }
    if !found {
        let _ = page.press_key("Escape").await;
        return Err(format!("Asset \"{}\" not found in Flow's media picker.", asset_name));
    }
    if wait_visible_role(page, "button", "Add to prompt", true, 1500).await {
        let _ = click_role(page, "button", "Add to prompt", true).await;
    }
    page.pause(500).await;
    Ok(())
}

async fn type_prompt(page: &CdpPage, prompt: &str) -> Result<(), String> {
    let ok = page
        .eval_json("(() => { const el = document.querySelector('.ProseMirror'); if (!el) return false; el.click(); el.focus(); return true; })()")
        .await?
        .as_bool()
        .unwrap_or(false);
    if !ok {
        return Err("Prompt box (.ProseMirror) not found in Flow.".to_string());
    }
    let _ = page.press_key("ControlOrMeta+a").await;
    let _ = page.press_key("Delete").await;
    let single_line = Regex::new(r"\s*\n+\s*").unwrap().replace_all(prompt.trim(), " ");
    page.insert_text(&single_line).await?;
    page.pause(500).await;
    Ok(())
}

/* ---------- Public Flow operations ---------- */

pub async fn list_assets() -> Result<Vec<FlowAsset>, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    ensure_project_grid(&page).await;
    let assets = scan_grid(&page, |_| false).await?;
    scroll_to_top(&page).await;
    Ok(assets)
}

pub async fn download_asset(name: &str, target_stem: &str, quality: &str) -> Result<Vec<String>, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    ensure_project_grid(&page).await;
    let want = name.to_ascii_lowercase();
    let assets = scan_grid(&page, |list| {
        list.iter().any(|a| a.name.to_ascii_lowercase().starts_with(&want))
    })
    .await?;
    let found = assets
        .into_iter()
        .find(|a| a.name.to_ascii_lowercase().starts_with(&want))
        .ok_or_else(|| format!("No asset whose title starts with \"{}\". Use flow_assets to list titles.", name))?;

    if found.kind == "scene" {
        use_own_download_dir(&page).await;
        let id = format!("title:{}", found.name);
        let find = tile_selector_js(&id);
        let _ = hover_tile_by_js(&page, &find, 900).await;
        let _ = page
            .eval_json(&format!("(() => {{ const el = {}; if (el) el.click(); return true; }})()", find))
            .await;
        page.wait_for_url_regex(r"/scene/", 30_000).await?;
        page.pause(3000).await;
        let before = downloads_now();
        click_role(&page, "button", "Download scene", true).await?;
        let file = wait_for_downloaded_file(&before, 600_000).await?;
        let target = format!("{}{}", target_stem, extension_of(&file));
        fs::rename(&file, &target)
            .or_else(|_| fs::copy(&file, &target).map(|_| ()))
            .map_err(|e| e.to_string())?;
        let _ = click_role(&page, "button", "Back button to go to previous page", false).await;
        page.pause(2000).await;
        ensure_project_grid(&page).await;
        return Ok(vec![target]);
    }
    let handle = format!("title:{}", found.name);
    download_tile(&page, &handle, Some(&found.name), target_stem, quality).await
}

pub async fn trash_asset(name: &str) -> Result<Value, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    ensure_project_grid(&page).await;
    let all = scan_grid(&page, |_| false).await?;
    let same: Vec<FlowAsset> = all.into_iter().filter(|a| a.name == name).collect();
    if same.is_empty() {
        return Err(format!("Nothing in the open project is called \"{}\".", name));
    }
    let _ = scan_grid(&page, |seen| seen.iter().any(|a| a.name == name)).await?;
    let handle = format!("title:{}", name);
    let find = tile_selector_js(&handle);
    hover_tile_by_js(&page, &find, 900).await?;
    let _ = eval_with_helpers(
        &page,
        &format!(
            "const t = {}; if (!t) return false; const b = _findRole(t, 'button', 'More options', false, 'i')[0]; if (!b) return false; b.click(); return true;",
            find
        ),
    )
    .await;
    if !wait_visible_role(&page, "menuitem", "Move to trash", true, 5000).await {
        return Err(format!("Move to trash menu item did not appear for \"{}\".", name));
    }
    click_role(&page, "menuitem", "Move to trash", true).await?;
    page.pause(2000).await;
    scroll_to_top(&page).await;
    Ok(json!({ "trashed": name }))
}

pub async fn list_characters() -> Result<Vec<String>, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    dismiss_overlays(&page).await;
    open_project_nav(&page, "Characters").await?;
    page.pause(2500).await;
    let raw = page
        .eval_json("[...document.querySelectorAll('flow-character-tile')].map(t => (t.innerText || '').replace(/\\s+/g, ' ').trim()).filter(Boolean)")
        .await?;
    ensure_project_grid(&page).await;
    let icon_re = Regex::new(r"\b(accessibility_new|person|movie|image|videocam|mic)\b").unwrap();
    let ws_re = Regex::new(r"\s+").unwrap();
    let mut set = HashSet::new();
    let mut out = Vec::new();
    if let Some(arr) = raw.as_array() {
        for v in arr {
            if let Some(s) = v.as_str() {
                let c1 = icon_re.replace_all(s, "");
                let c2 = ws_re.replace_all(&c1, " ").trim().to_string();
                if !c2.is_empty() && c2 != "Me" && set.insert(c2.clone()) {
                    out.push(c2);
                }
            }
        }
    }
    Ok(out)
}

pub async fn create_character(c: CharacterParams) -> Result<Value, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    let mut portrait: Option<String> = None;
    let image = match c.image {
        Some(img) => img,
        None => {
            let desc = c
                .describe
                .clone()
                .ok_or("Pass either an image or a description for the character.")?;
            let dir = output_root().join("_cast");
            let temp_job = Arc::new(Mutex::new(Job {
                id: "char".to_string(),
                status: crate::queue::JobStatus::Running,
                params: crate::queue::SceneParams {
                    prompt: desc,
                    kind: "image".to_string(),
                    max_credits: 0,
                    duration: None,
                    resolution: None,
                    model: None,
                    aspect_ratio: Some(c.aspect_ratio.clone().unwrap_or_else(|| "3:4".to_string())),
                    variants: Some(1),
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
                    continue_from: None,
                    attach: None,
                    continue_mode: None,
                    retries: Some(1),
                    download_quality: None,
                    output_dir: dir.to_string_lossy().into_owned(),
                    file_stem: sanitize_name(&c.name),
                },
                files: Vec::new(),
                attempts: 1,
                credits: None,
                progress: Some("drawing the character".to_string()),
                note: None,
                error: None,
                failed_scenes: None,
                created_at: String::new(),
                finished_at: None,
            }));
            let made = run_generation(temp_job).await?;
            let p = made.into_iter().next().ok_or("Portrait generation produced no file.")?;
            portrait = Some(p.clone());
            p
        }
    };

    let project_url = page.url().await;
    dismiss_overlays(&page).await;
    scroll_to_top(&page).await;
    open_project_nav(&page, "Characters").await?;
    page.pause(1500).await;
    let _ = click_role(&page, "button", "New character", false).await;
    page.wait_for_url_regex(r"/character$", 15_000).await?;

    if let Some(title) = image.strip_prefix(ASSET_PREFIX) {
        let title = title.trim();
        click_role(&page, "button", "Add from project", true).await?;
        wait_visible_role(&page, "listbox", "Asset list", false, 10_000).await;
        let pat = format!("^{}", regex::escape(title));
        if !click_role(&page, "option", &pat, false).await.unwrap_or(false) {
            let _ = click_role(&page, "tab", "Uploads", false).await;
            page.pause(1000).await;
            if !click_role(&page, "option", &pat, false).await.unwrap_or(false) {
                let _ = page.press_key("Escape").await;
                return Err(format!(
                    "No image titled \"{}\" in the Flow project. Use flow_assets to list titles.",
                    title
                ));
            }
        }
        click_role(&page, "button", "Add media", true).await?;
    } else {
        if !Path::new(&image).exists() {
            return Err(format!("File not found: {}", image));
        }
        let trigger = format!(
            "(() => {{ {} const b = _findRole(document, 'button', 'Upload', true)[0]; if (!b) return false; b.click(); return true; }})()",
            ARIA_HELPERS
        );
        page.upload_with_file_chooser(&trigger, &[image]).await?;
    }
    page.wait_for_url_regex(r"/character/[0-9a-f-]{36}", 90_000).await?;
    let url = page.url().await;

    wait_visible_role(&page, "textbox", "Character name", false, 15_000).await;
    let _ = click_role(&page, "textbox", "Character name", false).await;
    let _ = page.press_key("ControlOrMeta+a").await;
    page.insert_text(&c.name).await?;
    let _ = page.press_key("Enter").await;

    if let Some(ref pers) = c.personality {
        if click_role(&page, "textbox", "Character personality", false).await.unwrap_or(false) {
            let _ = page.insert_text(pers).await;
        }
    }
    if let Some(ref voice) = c.voice {
        click_role(&page, "button", "Select a voice", false).await?;
        wait_visible_role(&page, "listbox", "Asset list", false, 10_000).await;
        let pat = format!("^{}", regex::escape(voice));
        if !click_role(&page, "option", &pat, false).await.unwrap_or(false) {
            let _ = click_role(&page, "button", "Close", false).await;
            return Err(format!("Voice \"{}\" not found. Character was created without a voice.", voice));
        }
        click_role(&page, "button", "Add to character", true).await?;
        page.pause(1000).await;
    }
    let _ = click_role(&page, "button", "^Done( editing)?$", false).await;
    page.pause(1500).await;
    if page.url().await.contains("/character") {
        let _ = page.goto(&in_english(&project_url)).await;
    }
    let _ = click_role(&page, "button", "Clear prompt", false).await;
    show_all_media(&page, false).await;
    if let Some(ref desc) = c.describe {
        remember_character(&c.name, desc);
    }
    Ok(json!({ "name": c.name, "url": url, "portrait": portrait }))
}

pub async fn edit_character(name: &str, change: Option<&str>) -> Result<Value, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    dismiss_overlays(&page).await;
    open_project_nav(&page, "Characters").await?;
    page.pause(2500).await;

    let n_json = serde_json::to_string(name).unwrap();
    let clicked = page
        .eval_json(&format!(
            "(() => {{ const c = [...document.querySelectorAll('flow-character-tile')].find(t => (t.innerText || '').includes({})); if (!c) return false; c.scrollIntoView({{block:'center'}}); c.click(); return true; }})()",
            n_json
        ))
        .await?
        .as_bool()
        .unwrap_or(false);
    if !clicked {
        return Err(format!("No character called \"{}\". Use flow_characters to list them.", name));
    }
    page.wait_for_url_regex(r"/character/[0-9a-f-]{36}", 20_000).await?;
    page.pause(2000).await;

    if let Some(ch) = change {
        let before = eval_with_helpers(
            &page,
            "const img = _findRole(document, 'img', 'Generated character image', false, 'i')[0]; return img ? img.getAttribute('src') : null;",
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()));

        let _ = page
            .eval_json("(() => { const bs = document.querySelectorAll('.ProseMirror'); const b = bs[bs.length-1]; if (b) { b.click(); b.focus(); } return true; })()")
            .await;
        let _ = page.press_key("ControlOrMeta+a").await;
        let _ = page.press_key("Backspace").await;
        let cleaned = ch.trim().trim_end_matches('.');
        let told = format!(
            "{}. Exactly one {} in the picture: never add copies of {} or extra poses side by side.",
            cleaned, name, name
        );
        page.insert_text(&told).await?;
        page.pause(600).await;
        click_role(&page, "button", "Start generation", false).await?;

        let deadline = Instant::now() + Duration::from_secs(240);
        loop {
            page.pause(3000).await;
            let now = eval_with_helpers(
                &page,
                "const img = _findRole(document, 'img', 'Generated character image', false, 'i')[0]; return img ? img.getAttribute('src') : null;",
            )
            .await
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()));
            let has_pct = page
                .eval_json("/\\d+%/.test(document.querySelector('main')?.innerText || '')")
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if now.is_some() && now != before && !has_pct {
                break;
            }
            if Instant::now() > deadline {
                return Err("Timed out waiting for Flow to redraw the character.".to_string());
            }
        }
    }

    let mut portrait: Option<String> = None;
    let mut note: Option<String> = None;
    use_own_download_dir(&page).await;
    let cast_dir = output_root().join("_cast");
    let _ = fs::create_dir_all(&cast_dir);
    let before_dl = downloads_now();
    let mut pressed = false;
    for _ in 0..3 {
        let _ = hover_tile_by_js(
            &page,
            "document.querySelector('img[alt=\"Generated character image\"]')",
            900,
        )
        .await;
        if click_role(&page, "button", "Download image", true).await.unwrap_or(false) {
            pressed = true;
            break;
        }
    }
    if pressed {
        match wait_for_downloaded_file(&before_dl, 90_000).await {
            Ok(file) => {
                let dest = cast_dir.join(format!("{}{}", sanitize_name(name), extension_of(&file)));
                let _ = fs::rename(&file, &dest).or_else(|_| fs::copy(&file, &dest).map(|_| ()));
                portrait = Some(dest.to_string_lossy().into_owned());
            }
            Err(e) => {
                note = Some(format!(
                    "Portrait could not be saved ({}). Call flow_character_edit with just the name to save it.",
                    e
                ));
            }
        }
    } else {
        note = Some("Flow never showed the portrait's Download image button.".to_string());
    }

    let _ = click_role(&page, "button", "^Done( editing)?$", false).await;
    page.pause(1500).await;
    ensure_project_grid(&page).await;
    let _ = click_role(&page, "button", "Clear prompt", false).await;
    Ok(json!({ "name": name, "portrait": portrait, "note": note }))
}

pub async fn run_generation(job: Arc<Mutex<Job>>) -> Result<Vec<String>, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    let mut s = job.lock().await.params.clone();
    let job_id = job.lock().await.id.clone();

    ensure_project_grid(&page).await;
    let _ = eval_with_helpers(
        &page,
        "const a = _findRole(document, 'button', 'Agent', true)[0]; if (a && a.getAttribute('aria-pressed') === 'true') a.click(); return true;",
    )
    .await;
    let _ = click_role(&page, "button", "Clear prompt", false).await;

    let cost = apply_settings(&page, &job).await?;
    job.lock().await.credits = Some(cost);
    if cost > s.max_credits {
        return Err(format!(
            "Flow quotes {} credits for this scene, above max_credits={}. Nothing was generated. Raise max_credits or pick a cheaper model/duration/variants.",
            cost, s.max_credits
        ));
    }

    if let Some(ref ff) = s.first_frame {
        let name = upload_asset(&page, &job_id, ff, "start").await?;
        attach_asset(&page, "Start", true, &name).await?;
    }
    if let Some(ref lf) = s.last_frame {
        let name = upload_asset(&page, &job_id, lf, "end").await?;
        attach_asset(&page, "End", true, &name).await?;
    }
    let frames_mode = s.kind == "video" && (s.first_frame.is_some() || s.last_frame.is_some());
    if frames_mode {
        if let Some(ref refs) = s.reference_images {
            if !refs.is_empty() {
                let msg = format!(
                    "first/last frames were set, so {} reference image(s) were skipped — Flow allows one or the other.",
                    refs.len()
                );
                let mut j = job.lock().await;
                j.note = Some(match j.note.take() {
                    Some(prev) => format!("{} · {}", prev, msg),
                    None => msg,
                });
                s.reference_images = Some(Vec::new());
            }
        }
    }
    if let Some(ref refs) = s.reference_images {
        for (i, r) in refs.iter().enumerate() {
            let name = upload_asset(&page, &job_id, r, &format!("ref{}", i + 1)).await?;
            attach_asset(&page, "Add ingredients to the prompt box", false, &name).await?;
        }
    }

    type_prompt(&page, &s.prompt).await?;
    scroll_to_top(&page).await;
    let before = media_ids(&page).await?;
    if !click_role(&page, "button", "Start generation", false).await? {
        return Err("Flow's Start generation button is disabled; the prompt or inputs were not accepted.".to_string());
    }

    let variants = s.variants.unwrap_or(1) as usize;
    let timeout = if s.kind == "image" { IMAGE_TIMEOUT_MS } else { VIDEO_TIMEOUT_MS };
    let fresh = wait_for_new_media(
        &page,
        &before,
        variants,
        timeout,
        Some(&job),
        Some(if s.kind == "image" { "image" } else { "video" }),
    )
    .await?;
    job.lock().await.progress = None;

    fs::create_dir_all(&s.output_dir).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let dir_base = Path::new(&s.output_dir)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project");
    let quality = s.download_quality.as_deref().unwrap_or("original");
    for (i, id) in fresh.iter().enumerate() {
        let label = if fresh.len() > 1 {
            format!("{}-v{}", s.file_stem, i + 1)
        } else {
            s.file_stem.clone()
        };
        let new_title = format!("{}-{}", dir_base, label);
        let renamed = rename_tile(&page, id, &new_title).await;
        if renamed {
            let mut j = job.lock().await;
            let note_part = format!("renamed in Flow to {}", new_title);
            j.note = Some(match j.note.take() {
                Some(prev) => format!("{} · {}", prev, note_part),
                None => note_part,
            });
        }
        page.pause(800).await;
        let stem = Path::new(&s.output_dir).join(&label).to_string_lossy().into_owned();
        let handle = if renamed && id.starts_with("title:") {
            format!("title:{}", new_title)
        } else {
            id.clone()
        };
        let dl = download_media(&page, &handle, &stem, quality).await?;
        files.extend(dl);
        page.pause(1500).await;
    }
    Ok(files)
}

pub async fn run_edit(job: Arc<Mutex<Job>>) -> Result<Vec<String>, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    let s = job.lock().await.params.clone();
    let title = s.edit_asset.clone().ok_or("Missing edit_asset")?;

    ensure_project_grid(&page).await;
    let balance = read_credits(&page).await.ok().flatten();
    let before = media_ids(&page).await?;
    let want = title.to_ascii_lowercase();
    let assets = scan_grid(&page, |list| {
        list.iter()
            .any(|a| a.kind == "video" && a.name.to_ascii_lowercase().starts_with(&want))
    })
    .await?;
    let found = assets
        .into_iter()
        .find(|a| a.kind == "video" && a.name.to_ascii_lowercase().starts_with(&want))
        .ok_or_else(|| format!("No video whose title starts with \"{}\". Use flow_assets to list titles.", title))?;

    let find = tile_selector_js(&format!("title:{}", found.name));
    let _ = page
        .eval_json(&format!("(() => {{ const el = {}; if (el) {{ el.scrollIntoView({{block:'center'}}); el.click(); }} return true; }})()", find))
        .await;
    page.wait_for_url_regex(r"/edit/", 20_000).await?;
    page.pause(2500).await;

    let _ = page
        .eval_json("(() => { const bs = document.querySelectorAll('.ProseMirror'); const b = bs[bs.length-1]; if (b) { b.click(); b.focus(); } return true; })()")
        .await;
    let _ = page.press_key("ControlOrMeta+a").await;
    let _ = page.press_key("Delete").await;
    let prompt = Regex::new(r"\s*\n+\s*").unwrap().replace_all(s.prompt.trim(), " ").into_owned();
    page.insert_text(&prompt).await?;
    page.pause(600).await;
    click_role(&page, "button", "Start generation", false).await?;

    let deadline = Instant::now() + Duration::from_millis(EDIT_TIMEOUT_MS);
    let mut seen_progress = false;
    let fail_re = Regex::new(r"(?i)failed|couldn.t|unable").unwrap();
    let pct_re = Regex::new(r"(\d+)%").unwrap();
    let started = Instant::now();
    loop {
        page.pause(3000).await;
        let text = page
            .eval_json("document.querySelector('main')?.innerText || ''")
            .await
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let pct = pct_re.find(&text).map(|m| m.as_str().to_string());
        job.lock().await.progress = pct.clone();
        if pct.is_some() {
            seen_progress = true;
        } else if seen_progress {
            break;
        }
        if pct.is_none() && started.elapsed() > Duration::from_secs(15) {
            if let Some(line) = text.lines().find(|l| fail_re.is_match(l) && !l.contains(&prompt)) {
                return Err(format!("Flow reported a failed edit: {}", &line[..line.len().min(300)]));
            }
        }
        if Instant::now() > deadline {
            return Err("Timed out waiting for Flow to finish the edit.".to_string());
        }
    }
    job.lock().await.progress = None;
    let _ = click_role(&page, "button", "Back button to go to previous page", false).await;
    page.pause(2500).await;
    ensure_project_grid(&page).await;
    let fresh = wait_for_new_media(&page, &before, 1, 90_000, None, Some("video")).await?;
    fs::create_dir_all(&s.output_dir).map_err(|e| e.to_string())?;
    let stem = Path::new(&s.output_dir).join(&s.file_stem).to_string_lossy().into_owned();
    let saved = download_media(
        &page,
        &fresh[0],
        &stem,
        s.download_quality.as_deref().unwrap_or("original"),
    )
    .await?;
    let after = read_credits(&page).await.ok().flatten();
    if let (Some(b), Some(a)) = (balance, after) {
        job.lock().await.credits = Some(b - a);
    }
    Ok(saved)
}

async fn set_agent_mode(page: &CdpPage, on: bool) -> Result<(), String> {
    for _ in 0..3 {
        clear_backdrops(page).await;
        let pressed = eval_with_helpers(
            page,
            "const a = _findRole(document, 'button', 'Agent', true)[0]; return a ? a.getAttribute('aria-pressed') === 'true' : null;",
        )
        .await
        .ok()
        .and_then(|v| v.as_bool());
        if pressed == Some(on) {
            return Ok(());
        }
        let _ = click_role(page, "button", "Agent", true).await;
        page.pause(1500).await;
    }
    Err(format!("Could not switch Agent mode {}.", if on { "on" } else { "off" }))
}

async fn set_agent_settings(page: &CdpPage, confirm: &str, image_aspect: Option<&str>) -> Result<(), String> {
    clear_backdrops(page).await;
    let _ = eval_with_helpers(
        page,
        "const box = document.querySelector('flow-base-prompt-box'); if (!box) return false; const b = _findRole(box, 'button', 'Settings', true)[0]; if (b) b.click(); return !!b;",
    )
    .await;
    wait_visible_role(page, "heading", "Agent settings", false, 8000).await;
    let _ = pick_radio(page, &format!("^{}", confirm), false).await;
    if let Some(ar) = image_aspect {
        let _ = pick_radio(page, ar, true).await;
        let _ = pick_radio(page, "x1", true).await;
    }
    page.pause(300).await;
    let _ = click_role(page, "button", "Save", true).await;
    page.pause(1200).await;
    Ok(())
}

async fn close_agent_session(page: &CdpPage) {
    if is_visible_role(page, "button", "Start new session", false).await {
        let _ = click_role(page, "button", "Close", true).await;
        page.pause(1000).await;
    }
    let _ = click_role(page, "button", "Clear prompt", false).await;
    page.pause(400).await;
}

pub async fn run_continue(job: Arc<Mutex<Job>>) -> Result<Vec<String>, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    let s = job.lock().await.params.clone();
    let from_asset = s.continue_from.clone().ok_or("Missing continue_from")?;
    let balance = read_credits(&page).await.ok().flatten();

    ensure_project_grid(&page).await;
    let want = from_asset.to_ascii_lowercase();
    let assets = scan_grid(&page, |list| {
        list.iter()
            .any(|a| a.kind == "video" && a.name.to_ascii_lowercase().starts_with(&want))
    })
    .await?;
    let source = assets
        .into_iter()
        .find(|a| a.kind == "video" && a.name.to_ascii_lowercase().starts_with(&want))
        .ok_or_else(|| format!("No video whose title starts with \"{}\". Use flow_assets to list titles.", from_asset))?;

    let result = async {
        job.lock().await.progress = Some("saving the last frame".to_string());
        let find = tile_selector_js(&format!("title:{}", source.name));
        hover_tile_by_js(&page, &find, 900).await?;
        let _ = page
            .eval_json(&format!("(() => {{ const el = {}; if (el) el.click(); return true; }})()", find))
            .await;
        page.wait_for_url_regex(r"/edit/", 30_000).await?;
        page.pause(4000).await;
        let _ = click_role(&page, "button", "Skip to next clip", false).await;
        page.pause(2500).await;
        let _ = click_role(&page, "button", "Save frame", false).await;
        page.pause(4500).await;
        let _ = click_role(&page, "button", "Back button to go to previous page", false).await;
        page.pause(3500).await;
        ensure_project_grid(&page).await;
        scroll_to_top(&page).await;

        job.lock().await.progress = Some("loading the frame into the composer".to_string());
        let frame_label = format!("Saved frame from {}", source.name);
        let frame_find = tile_selector_js(&format!("title:{}", frame_label));
        hover_tile_by_js(&page, &frame_find, 900).await?;
        let _ = eval_with_helpers(
            &page,
            &format!(
                "const t = {}; if (!t) return false; const b = _findRole(t, 'button', 'More options', false, 'i')[0]; if (b) b.click(); return !!b;",
                frame_find
            ),
        )
        .await;
        page.pause(1500).await;
        click_role(&page, "menuitem", "Animate", true).await?;
        page.pause(3500).await;
        set_agent_mode(&page, true).await?;

        let exact = s.continue_mode.as_deref() != Some("likeness");
        if !exact {
            if let Some(ref attach) = s.attach {
                for name in attach {
                    attach_asset(&page, "Add ingredients to the prompt box", false, name).await?;
                    page.pause(1200).await;
                }
            }
        }
        set_agent_settings(&page, "Never", Some(s.aspect_ratio.as_deref().unwrap_or("16:9"))).await?;
        let cast = s.attach.clone().unwrap_or_default().join(" and ");
        let full_prompt = if exact {
            format!(
                "Use I2V, Flow's first frame animation tool. The attached frame is the FIRST FRAME of this clip: begin exactly on it, with the same framing, lighting, colours, wardrobe and set, and continue from there with no cut, as an unbroken continuation of the shot it came from. Do not use any other reference. {}",
                s.prompt
            )
        } else {
            format!(
                "Use R2V, reference-to-video, with the attached frame and {} both as references, so the look and the person stay consistent through the clip. Open as close to the attached frame as you can. {}",
                if cast.is_empty() { "the attached reference" } else { &cast },
                s.prompt
            )
        };
        type_prompt(&page, &full_prompt).await?;
        let before = media_ids(&page).await?;
        job.lock().await.progress = Some("generating".to_string());
        click_role(&page, "button", "Start generation", false).await?;

        for _ in 0..12 {
            page.pause(5000).await;
            let working = page
                .eval_json("/\\d{1,3}%/.test(document.body.innerText || '')")
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if working {
                break;
            }
            let asking = page
                .eval_json("/Would you like to|which you prefer|I2V|R2V/i.test(document.body.innerText || '')")
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if asking {
                job.lock().await.progress = Some("answering the agent's question".to_string());
                type_prompt(
                    &page,
                    if exact {
                        "Use I2V, first frame animation. Start exactly on that frame and continue from it with no cut. Do not use the other reference."
                    } else {
                        "Use R2V, reference-to-video, using both attached references so the person stays consistent."
                    },
                )
                .await?;
                let _ = page.press_key("Enter").await;
                page.pause(6000).await;
                break;
            }
        }
        let fresh = wait_for_new_media(&page, &before, 1, VIDEO_TIMEOUT_MS, Some(&job), Some("video")).await?;
        job.lock().await.progress = None;
        fs::create_dir_all(&s.output_dir).map_err(|e| e.to_string())?;
        let stem = Path::new(&s.output_dir).join(&s.file_stem).to_string_lossy().into_owned();
        let saved = download_media(
            &page,
            &fresh[0],
            &stem,
            s.download_quality.as_deref().unwrap_or("original"),
        )
        .await?;
        let after = read_credits(&page).await.ok().flatten();
        if let (Some(b), Some(a)) = (balance, after) {
            job.lock().await.credits = Some(b - a);
        }
        Ok(saved)
    }
    .await;

    close_agent_session(&page).await;
    page.pause(1500).await;
    ensure_project_grid(&page).await;
    let _ = set_agent_settings(&page, "Always", None).await;
    let _ = set_agent_mode(&page, false).await;
    let _ = click_role(&page, "button", "Clear prompt", false).await;
    result
}

pub async fn run_agent_batch(job: Arc<Mutex<Job>>) -> Result<Vec<String>, String> {
    let mut state = get_flow_state(false).await?;
    let page = require_in_project(&mut state).await?;
    let mut s = job.lock().await.params.clone();
    let job_id = job.lock().await.id.clone();
    let scenes = s.agent_scenes.clone().ok_or("Missing agent_scenes")?;
    let num_re = Regex::new(r"\d+").unwrap();
    let base: usize = num_re
        .find(&s.file_stem)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(1);
    let number_of = |i: usize| -> usize {
        s.agent_numbers
            .as_ref()
            .and_then(|v| v.get(i).copied())
            .unwrap_or(base + i)
    };

    ensure_project_grid(&page).await;
    let balance = read_credits(&page).await.ok().flatten();
    let mut files: Vec<String> = Vec::new();
    let mut done: HashSet<usize> = HashSet::new();
    let mut agent_problem = String::new();

    let agent_res: Result<(), String> = async {
        if let Some(ref refs) = s.agent_refs {
            if !refs.is_empty() && s.agent_ref_assets.as_ref().map(|a| a.is_empty()).unwrap_or(true) {
                set_agent_mode(&page, false).await?;
                let mut uploaded = Vec::with_capacity(refs.len());
                for (k, r) in refs.iter().enumerate() {
                    let lbl = sanitize_name(&r.name).to_ascii_lowercase();
                    let short_lbl = if lbl.is_empty() { format!("ref{}", k + 1) } else { lbl.chars().take(24).collect() };
                    uploaded.push(upload_asset(&page, &job_id, &r.image, &short_lbl).await?);
                }
                s.agent_ref_assets = Some(uploaded.clone());
                job.lock().await.params.agent_ref_assets = Some(uploaded);
            }
        }
        set_agent_mode(&page, true).await?;
        set_agent_settings(&page, "Never", Some(s.aspect_ratio.as_deref().unwrap_or("16:9"))).await?;

        for round in 0..3 {
            let todo: Vec<usize> = (0..scenes.len()).filter(|i| !done.contains(i)).collect();
            if todo.is_empty() {
                break;
            }
            ensure_project_grid(&page).await;
            let seen_before = scan_grid(&page, |_| false).await?;
            let before_ids: HashSet<String> = seen_before.iter().filter_map(|a| a.id.clone()).collect();
            let before_names: HashSet<String> = seen_before
                .iter()
                .filter(|a| a.id.is_none())
                .map(|a| a.name.clone())
                .collect();
            scroll_to_top(&page).await;
            let _ = click_role(&page, "button", "Clear prompt", false).await;

            if let Some(ref assets) = s.agent_ref_assets {
                for name in assets {
                    attach_asset(&page, "Add ingredients to the prompt box", false, name).await?;
                    page.pause(700).await;
                }
            }
            let aspect = s.aspect_ratio.as_deref().unwrap_or("16:9");
            let script = todo
                .iter()
                .map(|&i| format!("Scene {}: {}", number_of(i), scenes[i].replace('\n', " ").trim()))
                .collect::<Vec<_>>()
                .join(" ");
            let lead = if round > 0 {
                format!("{} image(s) from the last batch failed to generate. Generate them again now, one image per scene", todo.len())
            } else {
                format!("Generate exactly {} separate images, one image per scene, in scene order", todo.len())
            };
            let ask = format!(
                "{}. Images only, never video. {} aspect ratio. Do not ask questions, generate them now. {}",
                lead, aspect, script
            );
            type_prompt(&page, &ask).await?;
            click_role(&page, "button", "Start generation", false).await?;

            let deadline = Instant::now() + Duration::from_secs(180 + (todo.len() as u64) * 30);
            let mut idle_since: Option<Instant> = None;
            loop {
                page.pause(3000).await;
                let has_pct = page
                    .eval_json("/\\d+%/.test(document.querySelector('main')?.innerText || '')")
                    .await
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let working = has_pct || is_visible_role(&page, "button", "Stop", true).await;
                if working {
                    idle_since = None;
                } else if let Some(since) = idle_since {
                    if since.elapsed() > Duration::from_secs(8) {
                        break;
                    }
                } else {
                    idle_since = Some(Instant::now());
                }
                if Instant::now() > deadline {
                    let _ = click_role(&page, "button", "Stop", true).await;
                    page.pause(2000).await;
                    break;
                }
            }

            let fresh: Vec<FlowAsset> = scan_grid(&page, |_| false)
                .await?
                .into_iter()
                .filter(|t| {
                    t.kind == "image"
                        && t.id.as_ref().map(|id| !before_ids.contains(id)).unwrap_or(false)
                        && !before_names.contains(&t.name)
                })
                .collect();

            let mut prompts = Vec::with_capacity(fresh.len());
            for tile in &fresh {
                let id = tile.id.as_deref().unwrap_or("");
                let find = tile_selector_js(id);
                let _ = hover_tile_by_js(&page, &find, 500).await;
                let _ = eval_with_helpers(
                    &page,
                    &format!(
                        "const t = {}; if (t) {{ const b = _findRole(t, 'button', 'Reuse prompt', false, 'i')[0]; if (b) b.click(); }} return true;",
                        find
                    ),
                )
                .await;
                page.pause(900).await;
                let txt = page
                    .eval_json("document.querySelector('.ProseMirror')?.innerText || ''")
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .unwrap_or_default();
                prompts.push(txt);
            }
            close_agent_session(&page).await;

            let todo_scenes: Vec<String> = todo.iter().map(|&i| scenes[i].clone()).collect();
            let assigned = match_scenes(&todo_scenes, &prompts);
            fs::create_dir_all(&s.output_dir).map_err(|e| e.to_string())?;
            let mut produced = 0usize;
            let quality = s.download_quality.as_deref().unwrap_or("original");
            for (n, tile_idxs) in assigned.iter().enumerate() {
                let scene_idx = todo[n];
                if tile_idxs.is_empty() {
                    continue;
                }
                for (v, &ti) in tile_idxs.iter().enumerate() {
                    let id = fresh[ti].id.as_deref().unwrap_or("");
                    let stem_name = if v == 0 {
                        format!("scene-{:02}", number_of(scene_idx))
                    } else {
                        format!("scene-{:02}-v{}", number_of(scene_idx), v + 1)
                    };
                    let stem = Path::new(&s.output_dir).join(stem_name).to_string_lossy().into_owned();
                    let dl = download_tile(&page, id, Some(&fresh[ti].name), &stem, quality).await?;
                    files.extend(dl);
                }
                done.insert(scene_idx);
                produced += 1;
            }
            if produced == 0 {
                break;
            }
        }
        Ok(())
    }
    .await;

    if let Err(e) = agent_res {
        agent_problem = e;
    }

    ensure_project_grid(&page).await;
    close_agent_session(&page).await;
    let _ = set_agent_mode(&page, true).await;
    let _ = set_agent_settings(&page, "Always", None).await;
    let _ = set_agent_mode(&page, false).await;

    // Fallback: generate missing scenes one by one
    let missing: Vec<usize> = (0..scenes.len()).filter(|i| !done.contains(i)).collect();
    let mut failed: Vec<usize> = Vec::new();
    for &i in &missing {
        let single = Arc::new(Mutex::new(Job {
            id: job_id.clone(),
            status: crate::queue::JobStatus::Running,
            params: crate::queue::SceneParams {
                prompt: scenes[i].clone(),
                kind: "image".to_string(),
                max_credits: 0,
                duration: None,
                resolution: None,
                model: None,
                aspect_ratio: s.aspect_ratio.clone(),
                variants: Some(1),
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
                continue_from: None,
                attach: None,
                continue_mode: None,
                retries: Some(1),
                download_quality: s.download_quality.clone(),
                output_dir: s.output_dir.clone(),
                file_stem: format!("scene-{:02}", number_of(i)),
            },
            files: Vec::new(),
            attempts: 1,
            credits: None,
            progress: None,
            note: None,
            error: None,
            failed_scenes: None,
            created_at: String::new(),
            finished_at: None,
        }));
        match run_generation(single).await {
            Ok(dl) => files.extend(dl),
            Err(_) => failed.push(number_of(i)),
        }
    }

    files.sort();
    {
        let mut j = job.lock().await;
        j.failed_scenes = if failed.is_empty() { None } else { Some(failed.clone()) };
        let mut notes = Vec::new();
        if !failed.is_empty() {
            let list = failed.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ");
            notes.push(format!("still failed: scene {} (use Retry)", list));
        }
        if !agent_problem.is_empty() {
            notes.push(format!("agent mode failed ({}), so the images were made one by one", agent_problem));
        }
        notes.push(format!("{} of {} scenes came from the agent", done.len(), scenes.len()));
        j.note = Some(notes.join(" · "));
        if let (Some(b), Some(a)) = (balance, read_credits(&page).await.ok().flatten()) {
            j.credits = Some(b - a);
        }
    }
    if files.is_empty() {
        return Err("No image could be generated for any scene. Open the Flow tab to see what Flow reported.".to_string());
    }
    Ok(files)
}


/// Lists visible Google Flow projects from the Flow home/projects view or sidebar.
pub async fn list_projects() -> Result<Value, String> {
    let page = get_flow_page().await?;
    let current_url = page.url().await;
    let _ = clear_backdrops(&page).await;
    let raw = eval_with_helpers(
        &page,
        r#"
        const seen = new Set();
        const items = [];
        for (const a of document.querySelectorAll('a[href*="/project/"]')) {
            const href = a.href || a.getAttribute('href') || '';
            const m = href.match(/\/project\/([^/?#]+)/);
            if (!m) continue;
            const id = m[1];
            if (seen.has(id)) continue;
            seen.add(id);
            const title = (a.innerText || a.getAttribute('aria-label') || id).replace(/\s+/g, ' ').trim();
            items.push({ id, title: title || id, url: href, active: location.href.includes('/project/' + id) });
        }
        return items;
        "#,
    )
    .await?;
    let mut projects: Vec<Value> = serde_json::from_value(raw).unwrap_or_default();
    if let Some(cap) = crate::util::cached_regex(r"/project/([^/?#]+)").captures(&current_url) {
        let cur_id = cap[1].to_string();
        if !projects
            .iter()
            .any(|p| p.get("id").and_then(|v| v.as_str()) == Some(cur_id.as_str()))
        {
            projects.insert(
                0,
                json!({ "id": cur_id, "title": "Current project", "url": current_url, "active": true }),
            );
        }
    }
    Ok(json!({
        "current_url": current_url,
        "count": projects.len(),
        "projects": projects
    }))
}

/// Switches to an existing Google Flow project by id/title, or creates a new project when `create == true`.
pub async fn switch_project(project: Option<&str>, create: bool) -> Result<Value, String> {
    let page = get_flow_page().await?;
    let _ = clear_backdrops(&page).await;
    if create {
        if !click_role(&page, "button", "new project|yeni proje|create project", false)
            .await
            .unwrap_or(false)
        {
            let _ = click_role(&page, "link", "new project|yeni proje|create project", false).await;
        }
        let _ = page.wait_for_url_regex(r"/project/", 15_000).await;
        let _ = ensure_in_project(&page).await;
        return Ok(json!({
            "switched": true,
            "created": true,
            "url": page.url().await
        }));
    }
    let query = project
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Pass `project` (title or id) or set `create: true`.".to_string())?;

    if query.starts_with("http://") || query.starts_with("https://") {
        page.goto(&crate::util::in_english(query)).await?;
        let _ = ensure_in_project(&page).await;
        return Ok(json!({ "switched": true, "created": false, "url": page.url().await }));
    }

    let q_json = serde_json::to_string(&query.to_ascii_lowercase()).unwrap();
    let clicked = eval_with_helpers(
        &page,
        &format!(
            r#"
            const q = {q};
            for (const a of document.querySelectorAll('a[href*="/project/"]')) {{
                const href = (a.href || '').toLowerCase();
                const txt = (a.innerText || a.getAttribute('aria-label') || '').toLowerCase();
                if (href.includes(q) || txt.includes(q)) {{
                    a.click();
                    return a.href || true;
                }}
            }}
            return false;
            "#,
            q = q_json
        ),
    )
    .await
    .ok()
    .and_then(|v| if v.as_bool() == Some(false) { None } else { Some(v) });

    if clicked.is_some() {
        let _ = page.wait_for_url_regex(r"/project/", 12_000).await;
        let _ = ensure_in_project(&page).await;
        return Ok(json!({ "switched": true, "created": false, "url": page.url().await }));
    }

    if crate::util::cached_regex(r"^[a-zA-Z0-9_-]{8,}$").is_match(query) {
        let target = format!("https://flow.google.com/project/{}?hl=en", query);
        page.goto(&target).await?;
        let _ = ensure_in_project(&page).await;
        return Ok(json!({ "switched": true, "created": false, "url": page.url().await }));
    }

    Err(format!(
        "Project \"{}\" not found on the current Flow page. Call flow_projects first to see available projects, or pass create: true.",
        query
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_newest_nano_banana() {
        let models = vec![
            "Nano Banana Pro".into(),
            "Nano Banana 2 Lite".into(),
            "Nano Banana 2.1".into(),
            "Nano Banana 2.10".into(),
            "Nano Banana 2.2".into(),
        ];
        assert_eq!(newest_nano_banana(&models), Some(3));
    }

    #[test]
    fn test_match_scenes() {
        let scenes = vec![
            "Red fox sitting quietly in winter snow forest".into(),
            "Golden retriever running across sunny beach waves".into(),
        ];
        let prompts = vec![
            "A golden retriever running happily across sunny ocean beach waves".into(),
            "A fluffy red fox sitting in winter snow inside a pine forest".into(),
        ];
        let m = match_scenes(&scenes, &prompts);
        assert_eq!(m[0], vec![1]);
        assert_eq!(m[1], vec![0]);
    }

    #[test]
    fn test_extension_of_magic_bytes() {
        let dir = env::temp_dir().join(format!("flow-ext-test-{}", short_id()));
        fs::create_dir_all(&dir).unwrap();
        let png = dir.join("a");
        fs::write(&png, b"\x89PNG\r\n\x1a\n0000").unwrap();
        assert_eq!(extension_of(&png), ".png");

        let jpg = dir.join("b");
        fs::write(&jpg, b"\xff\xd8\xff\xe000000000").unwrap();
        assert_eq!(extension_of(&jpg), ".jpeg");

        let mp4 = dir.join("c");
        fs::write(&mp4, b"\x00\x00\x00\x18ftypisom").unwrap();
        assert_eq!(extension_of(&mp4), ".mp4");

        let zip = dir.join("d");
        fs::write(&zip, b"PK\x03\x0400000000").unwrap();
        assert_eq!(extension_of(&zip), ".zip");

        let _ = fs::remove_dir_all(&dir);
    }
}

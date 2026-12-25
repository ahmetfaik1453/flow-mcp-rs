use regex::Regex;
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration};

use crate::cdp::{http_request, CdpPage};
use crate::platform::{cdp_port, profile_dir};
use crate::util::in_english;

pub const FLOW_URL: &str = "https://flow.google.com/";

tokio::task_local! {
    pub static PAGE_SCOPE: CdpPage;
}

pub fn chrome_executable() -> Result<String, String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(p) = env::var("FLOW_MCP_CHROME") {
        if !p.is_empty() {
            candidates.push(p);
        }
    }
    candidates.extend([
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".to_string(),
        "/usr/bin/google-chrome".to_string(),
        "/usr/bin/chromium".to_string(),
        "/usr/bin/chromium-browser".to_string(),
        r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string(),
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe".to_string(),
    ]);
    if let Ok(local) = env::var("LOCALAPPDATA") {
        if !local.is_empty() {
            candidates.push(format!(r"{}\Google\Chrome\Application\chrome.exe", local));
        }
    }
    candidates
        .into_iter()
        .find(|p| Path::new(p).exists())
        .ok_or_else(|| {
            "Google Chrome not found. Set FLOW_MCP_CHROME to the Chrome executable path."
                .to_string()
        })
}

pub async fn cdp_up(port: u16) -> bool {
    matches!(
        http_request("127.0.0.1", port, "GET", "/json/version", &[], None, 1500).await,
        Ok((200, _))
    )
}

pub async fn launch_chrome() -> Result<(), String> {
    let port = cdp_port();
    let chrome = chrome_executable()?;
    let prof = profile_dir();
    fs::create_dir_all(&prof).map_err(|e| format!("Could not create profile dir: {}", e))?;
    let mut cmd = Command::new(&chrome);
    cmd.args([
        &format!("--user-data-dir={}", prof.display()),
        &format!("--remote-debugging-port={}", port),
        "--no-first-run",
        "--no-default-browser-check",
        &in_english(FLOW_URL),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    cmd.spawn()
        .map_err(|e| format!("Failed to start Chrome ({}): {}", chrome, e))?;

    for _ in 0..40 {
        if cdp_up(port).await {
            return Ok(());
        }
        sleep(Duration::from_millis(500)).await;
    }
    Err(format!(
        "Chrome started but CDP port {} never came up.",
        port
    ))
}

pub async fn ensure_chrome() -> Result<u16, String> {
    let port = cdp_port();
    if !cdp_up(port).await {
        launch_chrome().await?;
    }
    Ok(port)
}

#[derive(Debug, Clone)]
pub struct CdpTarget {
    pub id: String,
    pub url: String,
    pub target_type: String,
    pub ws_url: String,
}

pub async fn list_targets(port: u16) -> Result<Vec<CdpTarget>, String> {
    let (status, body) = http_request("127.0.0.1", port, "GET", "/json/list", &[], None, 5000).await?;
    if status != 200 {
        return Err(format!("CDP /json/list returned HTTP {}", status));
    }
    let arr: Vec<Value> = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for item in arr {
        let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let target_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let ws_url = item
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if !id.is_empty() && !ws_url.is_empty() {
            out.push(CdpTarget {
                id,
                url,
                target_type,
                ws_url,
            });
        }
    }
    Ok(out)
}

pub async fn create_tab_on_port(port: u16, url: &str) -> Result<CdpPage, String> {
    let path = format!("/json/new?{}", url);
    let res = http_request("127.0.0.1", port, "PUT", &path, &[], None, 10_000).await;
    let (status, body) = match res {
        Ok((200, b)) => (200, b),
        _ => http_request("127.0.0.1", port, "GET", &path, &[], None, 10_000).await?,
    };
    if status != 200 {
        return Err(format!("CDP /json/new returned HTTP {}", status));
    }
    let val: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let id = val
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or("CDP /json/new missing id")?
        .to_string();
    let ws = val
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .ok_or("CDP /json/new missing webSocketDebuggerUrl")?;
    CdpPage::connect_target(port, id, ws).await
}

pub async fn create_flow_tab() -> Result<CdpPage, String> {
    let port = ensure_chrome().await?;
    let page = create_tab_on_port(port, &in_english(FLOW_URL)).await?;
    ensure_english(&page).await?;
    Ok(page)
}

fn flow_page_cache() -> &'static tokio::sync::Mutex<Option<CdpPage>> {
    static INIT: std::sync::Once = std::sync::Once::new();
    static mut CACHE: Option<tokio::sync::Mutex<Option<CdpPage>>> = None;
    INIT.call_once(|| unsafe {
        CACHE = Some(tokio::sync::Mutex::new(None));
    });
    unsafe { CACHE.as_ref().unwrap() }
}

pub async fn invalidate_flow_page_cache() {
    let mut guard = flow_page_cache().lock().await;
    *guard = None;
}

async fn probe_page_healthy(page: &CdpPage) -> bool {
    if !page.is_alive() {
        return false;
    }
    matches!(
        tokio::time::timeout(Duration::from_millis(750), page.eval_json("1")).await,
        Ok(Ok(v)) if v.as_i64() == Some(1)
    )
}

pub async fn get_flow_page() -> Result<CdpPage, String> {
    if let Ok(scoped) = PAGE_SCOPE.try_with(|p| p.clone()) {
        if scoped.is_alive() {
            ensure_english(&scoped).await?;
            return Ok(scoped);
        }
    }
    // Fast path: reuse persistent pooled CDP WebSocket connection if healthy (0 /json/list calls, 0 WS handshakes).
    {
        let cached = flow_page_cache().lock().await.clone();
        if let Some(page) = cached {
            if probe_page_healthy(&page).await {
                return Ok(page);
            }
            // Self-heal: stale or closed tab detected -> evict and reconnect below.
            invalidate_flow_page_cache().await;
        }
    }

    let port = ensure_chrome().await?;
    let host_re = crate::util::cached_regex(r"^https://(flow\.google\.com|labs\.google/fx)");
    let targets = list_targets(port).await?;
    let page = if let Some(t) = targets
        .into_iter()
        .find(|t| t.target_type == "page" && host_re.is_match(&t.url))
    {
        let p = CdpPage::connect_target(port, t.id, &t.ws_url).await?;
        ensure_english(&p).await?;
        p
    } else {
        create_flow_tab().await?
    };

    *flow_page_cache().lock().await = Some(page.clone());
    Ok(page)
}

/// Self-healing Flow session doctor: drops stale CDP sockets, restarts Chrome if crashed,
/// clears stuck Escape/modal backdrops, and optionally reloads the active Flow tab.
pub async fn repair_flow_session(reload: bool) -> Result<serde_json::Value, String> {
    let mut actions: Vec<String> = Vec::new();
    invalidate_flow_page_cache().await;
    actions.push("invalidated_cdp_cache".to_string());

    let port = cdp_port();
    let was_up = cdp_up(port).await;
    if !was_up {
        launch_chrome().await?;
        actions.push("relaunched_chrome".to_string());
    }
    let page = get_flow_page().await?;
    let _ = page.press_key("Escape").await;
    let _ = page.press_key("Escape").await;
    actions.push("cleared_backdrops".to_string());

    if reload {
        let _ = page.eval_json("location.reload(); true").await;
        sleep(Duration::from_millis(1800)).await;
        actions.push("reloaded_tab".to_string());
    }
    let _ = ensure_english(&page).await;
    let url = page.url().await;
    Ok(serde_json::json!({
        "repaired": true,
        "chrome_was_up": was_up,
        "cdp_port": port,
        "url": url,
        "actions": actions
    }))
}

pub async fn get_page_matching(host_pattern: &str, default_url: &str) -> Result<CdpPage, String> {
    let port = ensure_chrome().await?;
    let re = Regex::new(host_pattern).map_err(|e| e.to_string())?;
    let targets = list_targets(port).await?;
    if let Some(t) = targets
        .into_iter()
        .find(|t| t.target_type == "page" && re.is_match(&t.url))
    {
        let page = CdpPage::connect_target(port, t.id, &t.ws_url).await?;
        let _ = page.bring_to_front().await;
        return Ok(page);
    }
    create_tab_on_port(port, default_url).await
}

pub async fn ensure_english(page: &CdpPage) -> Result<(), String> {
    let url = page.url().await;
    if !url.starts_with("https://flow.google.com/") {
        return Ok(());
    }
    let lang = page
        .eval_json("document.documentElement.lang || ''")
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    if lang.is_empty() || lang.to_ascii_lowercase().starts_with("en") {
        return Ok(());
    }
    page.goto(&in_english(&url)).await?;
    sleep(Duration::from_millis(1200)).await;
    let after = page
        .eval_json("document.documentElement.lang || ''")
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    if !after.is_empty() && !after.to_ascii_lowercase().starts_with("en") {
        return Err(format!(
            "Flow is showing in \"{}\" and would not switch to English. flow-mcp finds Flow's buttons by their English names. Add ?hl=en to the end of Flow's address in the Flow Chrome window, or set your Google account's language to English (myaccount.google.com/language).",
            after
        ));
    }
    Ok(())
}

/// Manages a warm headless Chrome instance on a dedicated ephemeral port for caption rendering.
pub struct HeadlessDrawer {
    pub port: u16,
    child: std::process::Child,
    temp_dir: PathBuf,
}

impl Drop for HeadlessDrawer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

pub async fn with_headless_page<F, Fut, T>(
    width: u32,
    height: u32,
    html: &str,
    f: F,
) -> Result<T, String>
where
    F: FnOnce(CdpPage) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    static DRAWER_LOCK: once_cell_lite::OnceCell<Arc<Mutex<()>>> = once_cell_lite::OnceCell::new();
    let lock = DRAWER_LOCK.get_or_init(|| Arc::new(Mutex::new(())));
    let _guard = lock.lock().await;

    let chrome = chrome_executable()?;
    // Find a free port
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("Failed to find free port: {}", e))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    drop(listener);

    let temp_dir = env::temp_dir().join(format!("flow-mcp-headless-{}", crate::util::short_id()));
    fs::create_dir_all(&temp_dir).map_err(|e| e.to_string())?;

    let child = Command::new(&chrome)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-sandbox",
            "--hide-scrollbars",
            "--force-color-profile=srgb",
            "--no-first-run",
            "--no-default-browser-check",
            &format!("--user-data-dir={}", temp_dir.display()),
            &format!("--remote-debugging-port={}", port),
            "about:blank",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to start headless Chrome: {}", e))?;

    let _drawer = HeadlessDrawer {
        port,
        child,
        temp_dir,
    };

    let mut ready = false;
    for _ in 0..40 {
        if cdp_up(port).await {
            ready = true;
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }
    if !ready {
        return Err("Headless Chrome did not start in time for caption rendering.".to_string());
    }

    let targets = list_targets(port).await?;
    let page = if let Some(t) = targets.into_iter().find(|t| t.target_type == "page") {
        CdpPage::connect_target(port, t.id, &t.ws_url).await?
    } else {
        create_tab_on_port(port, "about:blank").await?
    };

    page.set_viewport(width, height).await?;
    page.set_content(html).await?;
    f(page).await
}

mod once_cell_lite {
    use std::cell::UnsafeCell;
    use std::sync::Once;

    pub struct OnceCell<T> {
        once: Once,
        val: UnsafeCell<Option<T>>,
    }
    unsafe impl<T: Send + Sync> Sync for OnceCell<T> {}
    impl<T> OnceCell<T> {
        pub const fn new() -> Self {
            Self {
                once: Once::new(),
                val: UnsafeCell::new(None),
            }
        }
        pub fn get_or_init<F: FnOnce() -> T>(&self, f: F) -> &T {
            self.once.call_once(|| unsafe {
                *self.val.get() = Some(f());
            });
            unsafe { (*self.val.get()).as_ref().unwrap() }
        }
    }
}

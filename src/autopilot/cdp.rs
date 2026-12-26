//! Minimal Chrome DevTools Protocol client: launch or attach to a Chromium
//! browser, open tabs, navigate, run JavaScript, click, type and take
//! screenshots. Kept small on purpose (no generated protocol bindings).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;

const CALL_TIMEOUT: Duration = Duration::from_secs(45);

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

/// One WebSocket connection to the browser (flattened sessions for tabs).
pub struct Cdp {
    tx: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next: AtomicU64,
    /// Protocol events (messages with a `method`), for every session.
    events: broadcast::Sender<Value>,
}

impl Cdp {
    pub async fn connect(ws_url: &str) -> Result<Arc<Self>> {
        let mut cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
        cfg.max_message_size = Some(256 << 20);
        cfg.max_frame_size = Some(256 << 20);
        let (ws, _) = tokio_tungstenite::connect_async_with_config(ws_url, Some(cfg), false)
            .await
            .with_context(|| format!("connecting to the browser at {ws_url}"))?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
        });
        let p2 = pending.clone();
        let (events, _) = broadcast::channel(256);
        let ev = events.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                if let Some(id) = v.get("id").and_then(Value::as_u64) {
                    if let Some(tx) = p2.lock().await.remove(&id) {
                        let r = match v.get("error") {
                            Some(e) => Err(anyhow!("CDP error: {}", e.get("message").and_then(Value::as_str).unwrap_or("unknown"))),
                            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = tx.send(r);
                    }
                } else if v.get("method").is_some() {
                    let _ = ev.send(v);
                }
            }
            // connection closed: fail everything still waiting
            for (_, tx) in p2.lock().await.drain() {
                let _ = tx.send(Err(anyhow!("browser connection closed")));
            }
        });
        Ok(Arc::new(Self { tx, pending, next: AtomicU64::new(1), events }))
    }

    pub async fn call(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        self.tx.send(Message::Text(msg.to_string().into())).map_err(|_| anyhow!("browser connection closed"))?;
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(r)) => r.with_context(|| method.to_string()),
            Ok(Err(_)) => bail!("browser connection closed"),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                bail!("{method} timed out")
            }
        }
    }
}

/// How to get a browser.
#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    /// Chrome / Chromium / Edge executable (auto-detected when unset).
    pub chrome_path: Option<PathBuf>,
    pub headless: bool,
    /// Profile folder: sign-ins made in this browser are kept here.
    pub user_data_dir: PathBuf,
    /// Attach to a running Chrome instead (`http://127.0.0.1:9222` or a `ws://` URL),
    /// e.g. your everyday Chrome started with `--remote-debugging-port=9222`.
    pub connect_url: Option<String>,
    pub width: u32,
    pub height: u32,
}

pub struct Browser {
    cdp: Arc<Cdp>,
    child: Mutex<Option<tokio::process::Child>>,
    attached: bool,
    pub headless: bool,
    size: (u32, u32),
}

/// Well-known browser locations per platform.
pub fn find_chrome() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("KSPACES_CHROME") {
        return Some(PathBuf::from(p));
    }
    let fixed: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ]
    } else if cfg!(windows) {
        &[
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        ]
    } else {
        &["/opt/pw-browsers/chromium"]
    };
    for f in fixed {
        if Path::new(f).exists() {
            return Some(PathBuf::from(f));
        }
    }
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let p = PathBuf::from(local).join(r"Google\Chrome\Application\chrome.exe");
            if p.exists() {
                return Some(p);
            }
        }
    }
    for name in ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge"] {
        if let Some(p) = crate::agents::process::which(name) {
            return Some(p);
        }
    }
    None
}

impl Browser {
    pub async fn start(opts: &LaunchOptions) -> Result<Arc<Self>> {
        let size = (opts.width.max(400), opts.height.max(300));
        if let Some(url) = &opts.connect_url {
            let ws = if url.starts_with("ws") {
                url.clone()
            } else {
                let v: Value = reqwest::get(format!("{}/json/version", url.trim_end_matches('/')))
                    .await
                    .with_context(|| format!("reaching Chrome at {url} (start it with --remote-debugging-port)"))?
                    .json()
                    .await?;
                v["webSocketDebuggerUrl"].as_str().ok_or_else(|| anyhow!("no webSocketDebuggerUrl at {url}"))?.to_string()
            };
            let cdp = Cdp::connect(&ws).await?;
            return Ok(Arc::new(Self { cdp, child: Mutex::new(None), attached: true, headless: false, size }));
        }
        let chrome = opts
            .chrome_path
            .clone()
            .or_else(find_chrome)
            .ok_or_else(|| anyhow!("no Chrome, Edge or Chromium found: install Google Chrome or set autopilot.chrome_path"))?;
        std::fs::create_dir_all(&opts.user_data_dir).ok();
        let mut cmd = tokio::process::Command::new(&chrome);
        cmd.arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", opts.user_data_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-networking")
            .arg("--disable-component-update")
            .arg("--disable-features=Translate,MediaRouter")
            .arg(format!("--window-size={},{}", size.0, size.1));
        if opts.headless {
            cmd.arg("--headless=new").arg("--hide-scrollbars").arg("--mute-audio");
        }
        // Chromium refuses to run as root with its sandbox, and CI runners often
        // block the user namespaces the sandbox needs.
        #[cfg(unix)]
        let root = unsafe { libc::geteuid() } == 0;
        #[cfg(not(unix))]
        let root = false;
        if root || std::env::var_os("CI").is_some() {
            cmd.arg("--no-sandbox");
        }
        if std::path::Path::new("/.dockerenv").exists() || std::env::var_os("CI").is_some() {
            cmd.arg("--disable-dev-shm-usage");
        }
        // A stale lock from a hard-killed run makes Chrome hand off to the dead
        // instance and exit without a debugging port; clearing it is harmless
        // when nothing holds the profile (one browser per profile here).
        for f in ["SingletonLock", "SingletonSocket", "SingletonCookie", "DevToolsActivePort"] {
            let _ = std::fs::remove_file(opts.user_data_dir.join(f));
        }
        cmd.arg("about:blank").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
        let mut child = cmd.spawn().with_context(|| format!("starting {}", chrome.display()))?;
        // Drain stderr (and keep the first lines for diagnostics) so the browser
        // never blocks on a full pipe.
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        if let Some(stderr) = child.stderr.take() {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let mut g = seen.lock().unwrap();
                    if g.len() < 20 {
                        g.push(l);
                    }
                }
            });
        }
        // Read the endpoint from DevToolsActivePort, which Chrome writes in both
        // headless and windowed mode (unlike the stderr line, which windowed
        // Chrome on Windows does not print).
        let port_file = opts.user_data_dir.join("DevToolsActivePort");
        let ws = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(txt) = tokio::fs::read_to_string(&port_file).await {
                    let mut it = txt.lines();
                    if let (Some(port), Some(path)) = (it.next(), it.next()) {
                        let (port, path) = (port.trim(), path.trim());
                        if !port.is_empty() && path.starts_with('/') {
                            return Some(format!("ws://127.0.0.1:{port}{path}"));
                        }
                    }
                }
                if child.try_wait().ok().flatten().is_some() {
                    return None; // Chrome exited (e.g. handed off to another instance)
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .ok()
        .flatten();
        let Some(ws) = ws else {
            let _ = child.kill().await;
            bail!("{} did not open a DevTools port. Output:\n{}", chrome.display(), seen.lock().unwrap().join("\n"));
        };
        let cdp = Cdp::connect(&ws).await?;
        Ok(Arc::new(Self { cdp, child: Mutex::new(Some(child)), attached: false, headless: opts.headless, size }))
    }

    pub async fn new_page(&self) -> Result<Page> {
        let t = self.cdp.call("Target.createTarget", json!({"url": "about:blank"}), None).await?;
        let target = t["targetId"].as_str().context("targetId")?.to_string();
        let a = self.cdp.call("Target.attachToTarget", json!({"targetId": target, "flatten": true}), None).await?;
        let session = a["sessionId"].as_str().context("sessionId")?.to_string();
        let page = Page {
            cdp: self.cdp.clone(),
            session: session.clone(),
            target,
            allow_confirm: Arc::new(AtomicBool::new(false)),
            dialogs: Arc::new(std::sync::Mutex::new(Vec::new())),
            children: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        // Answer JavaScript dialogs, which otherwise block the page: alerts are
        // accepted; confirm/prompt only when the current action was approved.
        {
            let mut rx = self.cdp.events.subscribe();
            let cdp = self.cdp.clone();
            let allow = page.allow_confirm.clone();
            let log = page.dialogs.clone();
            tokio::spawn(async move {
                loop {
                    let ev = match rx.recv().await {
                        Ok(ev) => ev,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    };
                    if ev["sessionId"].as_str() != Some(session.as_str()) {
                        continue;
                    }
                    match ev["method"].as_str() {
                        Some("Page.javascriptDialogOpening") => {
                            let kind = ev.pointer("/params/type").and_then(Value::as_str).unwrap_or("alert").to_string();
                            let msg: String = ev.pointer("/params/message").and_then(Value::as_str).unwrap_or("").chars().take(200).collect();
                            let accept = kind == "alert" || allow.load(Ordering::SeqCst);
                            let _ = cdp.call("Page.handleJavaScriptDialog", json!({"accept": accept}), Some(&session)).await;
                            let what = if accept { "accepted" } else { "dismissed (ask the user if it must be confirmed)" };
                            log.lock().unwrap().push(format!("the page showed a {kind} dialog \"{msg}\", {what}"));
                        }
                        Some("Inspector.detached") => break,
                        _ => {}
                    }
                }
            });
        }
        page.call("Page.enable", json!({})).await?;
        page.call("Runtime.enable", json!({})).await?;
        if self.headless {
            page.call("Emulation.setDeviceMetricsOverride", json!({"width": self.size.0, "height": self.size.1, "deviceScaleFactor": 1, "mobile": false})).await?;
        }
        if !self.headless {
            let _ = page.call("Page.bringToFront", json!({})).await;
        }
        Ok(page)
    }

    pub async fn alive(&self) -> bool {
        self.cdp.call("Browser.getVersion", json!({}), None).await.is_ok()
    }

    /// Close the browser we started (an attached browser is left running).
    pub async fn close(&self) {
        if !self.attached {
            let _ = self.cdp.call("Browser.close", json!({}), None).await;
            if let Some(mut c) = self.child.lock().await.take() {
                let _ = tokio::time::timeout(Duration::from_secs(3), c.wait()).await;
                let _ = c.kill().await;
            }
        }
    }
}

/// One tab.
pub struct Page {
    cdp: Arc<Cdp>,
    session: String,
    target: String,
    allow_confirm: Arc<AtomicBool>,
    dialogs: Arc<std::sync::Mutex<Vec<String>>>,
    /// Cross-site iframes, which run in their own session (see `track_frames`).
    children: Arc<std::sync::Mutex<Vec<ChildFrame>>>,
}

#[derive(Clone)]
struct ChildFrame {
    session: String,
    parent: String,
    frame_id: String,
}

/// A document in the page: the top one or an iframe at any depth.
#[derive(Debug, Clone)]
pub struct Frame {
    session: String,
    /// Execution context for iframes that share their parent's session.
    context: Option<i64>,
    pub url: String,
    pub top: bool,
    /// Position of the frame's viewport in the page.
    pub offset: (f64, f64),
}

fn key_info(key: &str) -> (String, String, i64, Option<&'static str>) {
    let k = key.trim();
    let (name, code, vk, text): (&str, &str, i64, Option<&'static str>) = match k.to_lowercase().as_str() {
        "enter" | "return" => ("Enter", "Enter", 13, Some("\r")),
        "tab" => ("Tab", "Tab", 9, None),
        "escape" | "esc" => ("Escape", "Escape", 27, None),
        "backspace" => ("Backspace", "Backspace", 8, None),
        "delete" => ("Delete", "Delete", 46, None),
        "arrowdown" | "down" => ("ArrowDown", "ArrowDown", 40, None),
        "arrowup" | "up" => ("ArrowUp", "ArrowUp", 38, None),
        "arrowleft" | "left" => ("ArrowLeft", "ArrowLeft", 37, None),
        "arrowright" | "right" => ("ArrowRight", "ArrowRight", 39, None),
        "pagedown" => ("PageDown", "PageDown", 34, None),
        "pageup" => ("PageUp", "PageUp", 33, None),
        "home" => ("Home", "Home", 36, None),
        "end" => ("End", "End", 35, None),
        "space" => (" ", "Space", 32, Some(" ")),
        _ => return (k.to_string(), String::new(), 0, None),
    };
    (name.to_string(), code.to_string(), vk, text)
}

impl Page {
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.cdp.call(method, params, Some(&self.session)).await
    }

    /// Evaluate JavaScript and return its (JSON) value.
    pub async fn eval(&self, js: &str) -> Result<Value> {
        let r = self.call("Runtime.evaluate", json!({"expression": js, "returnByValue": true, "awaitPromise": true})).await?;
        if let Some(ex) = r.get("exceptionDetails") {
            let msg = ex.pointer("/exception/description").or_else(|| ex.get("text")).and_then(Value::as_str).unwrap_or("script error");
            bail!("{}", msg.lines().next().unwrap_or(msg));
        }
        Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    /// Wait until the document has loaded (or `max` elapses).
    pub async fn wait_ready(&self, max: Duration) {
        let start = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(150)).await;
        while start.elapsed() < max {
            if let Ok(v) = self.eval("document.readyState").await {
                if v == "complete" || v == "interactive" && start.elapsed() > Duration::from_secs(3) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    pub async fn goto(&self, url: &str) -> Result<()> {
        let r = self.call("Page.navigate", json!({"url": url})).await?;
        if let Some(e) = r.get("errorText").and_then(Value::as_str) {
            bail!("could not open {url}: {e}");
        }
        self.wait_ready(Duration::from_secs(20)).await;
        Ok(())
    }

    pub async fn url(&self) -> String {
        self.eval("location.href").await.ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
    }

    /// JPEG screenshot of the viewport.
    pub async fn screenshot(&self) -> Result<Vec<u8>> {
        use base64::Engine;
        let r = self.call("Page.captureScreenshot", json!({"format": "jpeg", "quality": 70})).await?;
        let b = r["data"].as_str().context("screenshot data")?;
        Ok(base64::engine::general_purpose::STANDARD.decode(b)?)
    }

    pub async fn click_at(&self, x: f64, y: f64) -> Result<()> {
        self.call("Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": x, "y": y})).await?;
        self.call("Input.dispatchMouseEvent", json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1})).await?;
        self.call("Input.dispatchMouseEvent", json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1})).await?;
        Ok(())
    }

    pub async fn insert_text(&self, text: &str) -> Result<()> {
        self.call("Input.insertText", json!({"text": text})).await?;
        Ok(())
    }

    pub async fn press(&self, key: &str) -> Result<()> {
        let (name, code, vk, text) = key_info(key);
        if vk == 0 && name.chars().count() == 1 {
            return self.insert_text(&name).await;
        }
        if vk == 0 {
            bail!("unknown key '{key}'");
        }
        let mut down = json!({"type": "keyDown", "key": name, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk});
        if let Some(t) = text {
            down["text"] = json!(t);
        }
        self.call("Input.dispatchKeyEvent", down).await?;
        self.call("Input.dispatchKeyEvent", json!({"type": "keyUp", "key": name, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk})).await?;
        Ok(())
    }

    /// Follow cross-site iframes too, so `frames` can see into them.
    pub async fn track_frames(&self) -> Result<()> {
        let auto = json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true});
        let mut rx = self.cdp.events.subscribe();
        let (cdp, children, root, params) = (self.cdp.clone(), self.children.clone(), self.session.clone(), auto.clone());
        tokio::spawn(async move {
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                };
                let parent = ev["sessionId"].as_str().unwrap_or("").to_string();
                let child = ev.pointer("/params/sessionId").and_then(Value::as_str).unwrap_or("").to_string();
                match ev["method"].as_str() {
                    Some("Target.attachedToTarget") if ev.pointer("/params/targetInfo/type").and_then(Value::as_str) == Some("iframe") => {
                        let ours = parent == root || children.lock().unwrap().iter().any(|c| c.session == parent);
                        if ours {
                            let frame_id = ev.pointer("/params/targetInfo/targetId").and_then(Value::as_str).unwrap_or("").to_string();
                            children.lock().unwrap().push(ChildFrame { session: child.clone(), parent, frame_id });
                            // iframes inside this iframe
                            let _ = cdp.call("Target.setAutoAttach", params.clone(), Some(&child)).await;
                        }
                    }
                    Some("Target.detachedFromTarget") if child == root => break,
                    Some("Target.detachedFromTarget") => children.lock().unwrap().retain(|c| c.session != child),
                    _ => {}
                }
            }
        });
        self.call("Target.setAutoAttach", auto).await?;
        Ok(())
    }

    /// Where an iframe's viewport starts, relative to its session's viewport.
    async fn frame_origin(&self, session: &str, frame_id: &str) -> Option<(f64, f64)> {
        let _ = self.cdp.call("DOM.enable", json!({}), Some(session)).await;
        let o = self.cdp.call("DOM.getFrameOwner", json!({"frameId": frame_id}), Some(session)).await.ok()?;
        let b = self.cdp.call("DOM.getBoxModel", json!({"backendNodeId": o["backendNodeId"]}), Some(session)).await.ok()?;
        Some((b.pointer("/model/content/0")?.as_f64()?, b.pointer("/model/content/1")?.as_f64()?))
    }

    /// Every document in the page. Frames that are hidden or go away while
    /// being listed are left out.
    pub async fn frames(&self) -> Vec<Frame> {
        let mut out = Vec::new();
        let mut sessions = vec![(self.session.clone(), (0.0, 0.0))];
        let mut i = 0;
        while i < sessions.len() {
            let (session, base) = sessions[i].clone();
            i += 1;
            if let Ok(t) = self.cdp.call("Page.getFrameTree", json!({}), Some(&session)).await {
                let mut stack = vec![(t["frameTree"].clone(), true)];
                while let Some((node, root)) = stack.pop() {
                    let id = node.pointer("/frame/id").and_then(Value::as_str).unwrap_or("").to_string();
                    let url = node.pointer("/frame/url").and_then(Value::as_str).unwrap_or("").to_string();
                    for c in node["childFrames"].as_array().into_iter().flatten() {
                        stack.push((c.clone(), false));
                    }
                    if root {
                        out.push(Frame { session: session.clone(), context: None, url, top: session == self.session, offset: base });
                        continue;
                    }
                    let Some(o) = self.frame_origin(&session, &id).await else { continue };
                    let Ok(w) = self.cdp.call("Page.createIsolatedWorld", json!({"frameId": id}), Some(&session)).await else { continue };
                    let context = w["executionContextId"].as_i64();
                    if context.is_some() {
                        out.push(Frame { session: session.clone(), context, url, top: false, offset: (base.0 + o.0, base.1 + o.1) });
                    }
                }
            }
            let kids: Vec<ChildFrame> = self.children.lock().unwrap().iter().filter(|c| c.parent == session).cloned().collect();
            for k in kids {
                if let Some(o) = self.frame_origin(&session, &k.frame_id).await {
                    sessions.push((k.session, (base.0 + o.0, base.1 + o.1)));
                }
            }
        }
        out
    }

    /// The CDP session that owns this frame (its own for a cross-site iframe,
    /// otherwise the page's), for routing input to it.
    pub fn frame_session<'a>(&self, frame: &'a Frame) -> &'a str {
        &frame.session
    }

    /// Type text into whichever element is focused in `session`.
    pub async fn insert_text_in(&self, session: &str, text: &str) -> Result<()> {
        self.cdp.call("Input.insertText", json!({"text": text}), Some(session)).await?;
        Ok(())
    }

    /// Press a key in `session` (routes to its focused element/frame).
    pub async fn press_in(&self, session: &str, key: &str) -> Result<()> {
        let (name, code, vk, text) = key_info(key);
        if vk == 0 && name.chars().count() == 1 {
            return self.insert_text_in(session, &name).await;
        }
        if vk == 0 {
            bail!("unknown key '{key}'");
        }
        let mut down = json!({"type": "keyDown", "key": name, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk});
        if let Some(t) = text {
            down["text"] = json!(t);
        }
        self.cdp.call("Input.dispatchKeyEvent", down, Some(session)).await?;
        self.cdp.call("Input.dispatchKeyEvent", json!({"type": "keyUp", "key": name, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk}), Some(session)).await?;
        Ok(())
    }

    /// Evaluate JavaScript in one frame.
    pub async fn eval_in(&self, frame: &Frame, js: &str) -> Result<Value> {
        let mut p = json!({"expression": js, "returnByValue": true, "awaitPromise": true});
        if let Some(c) = frame.context {
            p["contextId"] = json!(c);
        }
        let r = self.cdp.call("Runtime.evaluate", p, Some(&frame.session)).await?;
        if r.get("exceptionDetails").is_some() {
            bail!("script error in frame {}", frame.url);
        }
        Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    /// Whether confirm()/prompt() dialogs opened from now on are accepted.
    pub fn allow_confirm(&self, yes: bool) {
        self.allow_confirm.store(yes, Ordering::SeqCst);
    }

    /// Dialogs shown since the last call.
    pub fn take_dialogs(&self) -> Vec<String> {
        std::mem::take(&mut *self.dialogs.lock().unwrap())
    }

    pub async fn close(&self) {
        let _ = self.cdp.call("Target.closeTarget", json!({"targetId": self.target}), None).await;
    }
}

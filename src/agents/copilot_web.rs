//! Copilot through the chat you already use in Microsoft Teams, without the
//! Graph API: a browser profile signed in to Microsoft 365 opens Copilot Chat
//! (`https://m365.cloud.microsoft/chat`, the same Copilot as in Teams), types
//! the prompt and reads the answer. The browser runs without a window; the
//! user signs in once from Connections (a visible window opens) and the
//! profile keeps the session, like a normal browser.
//!
//! `mode = "teams"` uses the Copilot app inside Teams on the web instead, for
//! organisations that offer Copilot in Teams but not the Copilot Chat page.
//! Teams also holds chats with people, so there the driver types only into a
//! message box that belongs to Copilot. When the organisation has turned
//! Copilot off on the chosen surface, the driver reports that and stops.
//!
//! No app registration, admin consent or token is needed: it uses the user's
//! own Copilot licence exactly as they do in Teams. The flip side is that it
//! depends on the chat page's layout; `response_selector` overrides the
//! built-in answer detection if Microsoft changes it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::autopilot::cdp::{find_chrome, Browser, Frame, LaunchOptions, Page};
use crate::config::AgentConfig;

pub const DEFAULT_COPILOT_URL: &str = "https://m365.cloud.microsoft/chat";
pub const DEFAULT_TEAMS_URL: &str = "https://teams.microsoft.com/v2/";

/// Finds the message box without touching it (it may be a chat with a person).
const COMPOSER_JS: &str = r#"(() => {
  const vis = e => { const r = e.getBoundingClientRect(); const s = getComputedStyle(e);
    return r.width > 20 && r.height > 10 && s.visibility !== 'hidden' && s.display !== 'none' && !e.disabled && !e.readOnly; };
  const sel = 'textarea, [contenteditable="true"], [contenteditable=""], [role="textbox"]';
  const walk = root => { let o = [...root.querySelectorAll(sel)];
    root.querySelectorAll('*').forEach(e => { if (e.shadowRoot) o = o.concat(walk(e.shadowRoot)); });
    root.querySelectorAll('iframe, frame').forEach(f => { try { if (f.contentDocument) o = o.concat(walk(f.contentDocument)); } catch (_) {} }); return o; };
  const c = walk(document).filter(vis);
  if (!c.length) return null;
  const e = c[c.length - 1];
  const r = e.getBoundingClientRect();
  const label = [e.getAttribute('aria-label'), e.getAttribute('placeholder'), e.getAttribute('aria-placeholder'), e.getAttribute('data-placeholder')].filter(Boolean).join(' ');
  return { x: r.x + r.width / 2, y: r.y + r.height / 2, label };
})()"#;

/// Opens the Copilot app from the Teams navigation; true when it was found.
const OPEN_IN_TEAMS_JS: &str = r#"(() => {
  const ok = t => { t = (t || '').trim(); return t.length < 40 && /^((microsoft 365|m365)\s+)?copilot\b/i.test(t); };
  const e = [...document.querySelectorAll('button, a, [role="button"], [role="link"], [role="treeitem"], [role="tab"]')]
    .find(e => e.getBoundingClientRect().width > 0 && (ok(e.getAttribute('aria-label')) || ok(e.innerText)));
  if (!e) return false;
  e.click(); return true;
})()"#;

/// Starts a new conversation, so prompts never land in one of the user's own.
const NEW_CHAT_JS: &str = r#"(() => {
  const names = ['new', 'new chat', 'new conversation', 'mới', 'trò chuyện mới', 'cuộc trò chuyện mới', 'đoạn chat mới'];
  const e = [...document.querySelectorAll('button, a, [role="button"], [role="link"], [role="menuitem"], [role="treeitem"]')]
    .find(e => e.getBoundingClientRect().width > 0 && [e.getAttribute('aria-label'), e.innerText].some(t => names.includes((t || '').trim().toLowerCase())));
  if (!e) return false;
  e.click(); return true;
})()"#;

/// Finds the composer (through shadow roots and same-origin iframes), focuses
/// it, and reports whether it took focus. Avoids window-focus checks so it works
/// in a background window.
const FOCUS_JS: &str = r#"(() => {
  const vis = e => { const r = e.getBoundingClientRect(); const s = getComputedStyle(e);
    return r.width > 20 && r.height > 10 && s.visibility !== 'hidden' && s.display !== 'none' && !e.disabled && !e.readOnly; };
  const sel = 'textarea, [contenteditable="true"], [contenteditable=""], [role="textbox"]';
  const walk = root => { let o = [...root.querySelectorAll(sel)];
    root.querySelectorAll('*').forEach(e => { if (e.shadowRoot) o = o.concat(walk(e.shadowRoot)); });
    root.querySelectorAll('iframe, frame').forEach(f => { try { if (f.contentDocument) o = o.concat(walk(f.contentDocument)); } catch (_) {} }); return o; };
  const c = walk(document).filter(vis);
  if (!c.length) return false;
  const e = c[c.length - 1];
  try { e.scrollIntoView({ block: 'center' }); } catch (_) {}
  e.focus();
  const a = (e.ownerDocument || document).activeElement;
  return a === e || (!!a && e.contains(a));
})()"#;

/// Whether the page shows a "stop generating" control (the answer is still streaming).
const BUSY_JS: &str = r#"(() => [...document.querySelectorAll('button, [role="button"]')].some(b => {
  const t = (b.innerText + ' ' + (b.getAttribute('aria-label') || '') + ' ' + (b.title || '')).toLowerCase();
  const r = b.getBoundingClientRect();
  return r.width > 0 && /stop (generating|responding)|dừng (tạo|phản hồi)/.test(t);
}))()"#;

fn sign_in_page(url: &str) -> bool {
    ["login.microsoftonline.com", "login.live.com", "login.microsoft.com", "/login"].iter().any(|h| url.contains(h))
}

/// Lists the editable elements in a frame, for diagnosing a missing composer.
const DIAG_JS: &str = r#"(() => {
  const vis = e => { const r = e.getBoundingClientRect(); const s = getComputedStyle(e);
    return r.width > 5 && r.height > 5 && s.visibility !== 'hidden' && s.display !== 'none'; };
  const sel = 'textarea, [contenteditable], [role="textbox"], input';
  const walk = root => { let o = [...root.querySelectorAll(sel)];
    root.querySelectorAll('*').forEach(e => { if (e.shadowRoot) o = o.concat(walk(e.shadowRoot)); });
    root.querySelectorAll('iframe, frame').forEach(f => { try { if (f.contentDocument) o = o.concat(walk(f.contentDocument)); } catch (_) {} }); return o; };
  const els = walk(document).slice(0, 8).map(e => ({
    tag: e.tagName.toLowerCase(), role: e.getAttribute('role') || '', ce: e.getAttribute('contenteditable') || '',
    label: (e.getAttribute('aria-label') || e.getAttribute('placeholder') || e.getAttribute('data-placeholder') || '').slice(0, 40),
    vis: vis(e) }));
  return { title: (document.title || '').slice(0, 60), els };
})()"#;

fn host(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or("");
    rest.split(['/', '?', '#']).next().unwrap_or("").split(':').next().unwrap_or("")
}

/// Hosts that serve the Copilot chat itself (not Teams).
fn copilot_host(url: &str) -> bool {
    let h = host(url);
    ["m365.cloud.microsoft", "copilot.cloud.microsoft", "copilot.microsoft.com", "m365copilot.com"].iter().any(|d| h == *d || h.ends_with(&format!(".{d}")))
}

/// The page Microsoft shows when an organisation has turned Copilot Chat off.
fn blocked_page(url: &str) -> bool {
    copilot_host(url) && url.split(['?', '#']).next().unwrap_or("").ends_with("/chat/blocked")
}

/// In Teams, a message box may be typed into only when it is Copilot's: it is
/// in a Copilot frame or says so. Anything else could be a chat with a person.
fn may_type(teams: bool, frame_url: &str, label: &str, copilot_app: bool) -> bool {
    !teams || copilot_app || copilot_host(frame_url) || label.to_lowercase().contains("copilot")
}

/// Drop what the chat page shows below an answer (message box, disclaimer).
fn strip_footer(text: &str) -> &str {
    let mut t = text.trim_end();
    loop {
        let start = t.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let line = t[start..].trim().to_lowercase();
        let footer = line.is_empty()
            || line.starts_with("message copilot")
            || line.starts_with("ai-generated content may be incorrect")
            || line.contains("do ai tạo có thể không chính xác")
            || ["copy", "sao chép", "auto", "tự động"].contains(&line.as_str());
        if !footer || t.is_empty() {
            return t;
        }
        t = t[..start].trim_end();
    }
}

const TURNED_OFF: &str = "your organization has turned Copilot Chat off here";

/// The part of `after` that is Copilot's answer to `prompt`: what follows the
/// last echo of the prompt, or else what was not on the page before.
pub fn answer_from(before: &str, after: &str, prompt: &str) -> String {
    let line = prompt.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let snippet: String = {
        let chars: Vec<char> = line.chars().collect();
        chars[chars.len().saturating_sub(60)..].iter().collect()
    };
    let rest = if !snippet.is_empty() {
        after.rfind(&snippet).map(|i| &after[i + snippet.len()..])
    } else {
        None
    };
    let rest = rest.unwrap_or_else(|| {
        let common = before.chars().zip(after.chars()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum::<usize>();
        &after[common..]
    });
    rest.trim().to_string()
}

pub struct CopilotWeb {
    /// Page to open, and whether it is Teams (`mode = "teams"`).
    target: std::sync::Mutex<(String, bool)>,
    last_error: std::sync::Mutex<Option<String>>,
    profile: PathBuf,
    headless: bool,
    chrome_path: Option<PathBuf>,
    selector: Option<String>,
    timeout: Duration,
    browser: Mutex<Option<(Arc<Browser>, bool)>>,
    turn: Mutex<()>,
    login_running: std::sync::atomic::AtomicBool,
}

static SHARED: OnceLock<std::sync::Mutex<HashMap<PathBuf, Arc<CopilotWeb>>>> = OnceLock::new();

impl CopilotWeb {
    /// One driver per browser profile (a profile can only be open once).
    pub fn shared(cfg: &AgentConfig) -> Arc<Self> {
        let profile = cfg.profile_dir.clone().unwrap_or_else(|| PathBuf::from(".kspaces/copilot/profile"));
        let mut map = SHARED.get_or_init(Default::default).lock().unwrap();
        let teams = cfg.mode.as_deref() == Some("teams");
        let target = (cfg.url.clone().unwrap_or_else(|| if teams { DEFAULT_TEAMS_URL } else { DEFAULT_COPILOT_URL }.into()), teams);
        let web = map
            .entry(profile.clone())
            .or_insert_with(|| {
                Arc::new(Self {
                    target: std::sync::Mutex::new(target.clone()),
                    last_error: std::sync::Mutex::new(None),
                    profile,
                    headless: cfg.headless.unwrap_or(true),
                    chrome_path: cfg.command.clone().map(PathBuf::from),
                    selector: cfg.response_selector.clone(),
                    timeout: Duration::from_secs(cfg.timeout_secs.unwrap_or(180)),
                    browser: Mutex::new(None),
                    turn: Mutex::new(()),
                    login_running: false.into(),
                })
            })
            .clone();
        // the mode can change from the Connections page
        let mut t = web.target.lock().unwrap();
        if *t != target {
            *t = target;
            web.set_signed_in(false);
            *web.last_error.lock().unwrap() = None;
        }
        drop(t);
        web
    }

    /// Why the last sign-in did not work.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    fn teams(&self) -> bool {
        self.target.lock().unwrap().1
    }

    fn marker(&self) -> PathBuf {
        let mut p = self.profile.clone().into_os_string();
        p.push(".signed-in");
        PathBuf::from(p)
    }

    pub fn signed_in(&self) -> bool {
        self.marker().exists()
    }

    pub fn login_running(&self) -> bool {
        self.login_running.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn url(&self) -> String {
        self.target.lock().unwrap().0.clone()
    }

    fn set_signed_in(&self, yes: bool) {
        if yes {
            if let Some(dir) = self.marker().parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(self.marker(), chrono::Utc::now().to_rfc3339());
        } else {
            let _ = std::fs::remove_file(self.marker());
        }
    }

    pub fn chrome(&self) -> Option<PathBuf> {
        self.chrome_path.clone().filter(|p| p.exists()).or_else(find_chrome)
    }

    /// The browser, started with a window when `visible`.
    async fn browser(&self, visible: bool) -> Result<Arc<Browser>> {
        let mut g = self.browser.lock().await;
        if let Some((b, shown)) = g.as_ref() {
            if b.alive().await && (*shown || !visible) {
                return Ok(b.clone());
            }
            b.close().await; // switch between hidden and visible
            // let Chrome release the profile lock before relaunching it
            tokio::time::sleep(Duration::from_millis(1200)).await;
        }
        let chrome = self.chrome().ok_or_else(|| anyhow!("no Chrome, Edge or Chromium found (set KSPACES_CHROME)"))?;
        let opts = LaunchOptions {
            chrome_path: Some(chrome),
            headless: !visible && self.headless,
            user_data_dir: self.profile.clone(),
            connect_url: None,
            width: 1100,
            height: 850,
        };
        // A closing instance can still hold the profile, so Chrome hands the new
        // launch off and exits without a debugging port; wait and try once more.
        let b = match Browser::start(&opts).await {
            Ok(b) => b,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(1800)).await;
                Browser::start(&opts).await?
            }
        };
        *g = Some((b.clone(), visible || !self.headless));
        Ok(b)
    }

    async fn open(&self, visible: bool) -> Result<Page> {
        let page = self.browser(visible).await?.new_page().await?;
        // Headless Chrome says so in its user agent; present a normal browser.
        if let Ok(Value::String(ua)) = page.eval("navigator.userAgent").await {
            if ua.contains("HeadlessChrome") {
                let _ = page.call("Network.setUserAgentOverride", json!({"userAgent": ua.replace("HeadlessChrome", "Chrome")})).await;
            }
        }
        page.track_frames().await?;
        page.goto(&self.url()).await?;
        Ok(page)
    }

    /// Wait for Copilot's message box: its frame and position in the page.
    async fn composer(&self, page: &Page, wait: Duration, signing_in: bool) -> Result<Option<(Frame, f64, f64)>> {
        let start = Instant::now();
        let teams = self.teams();
        let mut opened: Option<Instant> = None;
        loop {
            let url = page.url().await;
            if !sign_in_page(&url) {
                let frames = page.frames().await;
                // The whole page being the Copilot app (by top URL or title) means
                // any composer on it is Copilot's, not a chat with a person.
                let copilot_app = if teams {
                    match frames.iter().find(|f| f.top) {
                        Some(t) => {
                            let title = page.eval_in(t, "document.title").await.ok()
                                .and_then(|v| v.as_str().map(|s| s.to_lowercase())).unwrap_or_default();
                            t.url.to_lowercase().contains("copilot") || title.contains("copilot")
                        }
                        None => false,
                    }
                } else {
                    false
                };
                if frames.iter().any(|f| blocked_page(&f.url)) {
                    self.set_signed_in(false);
                    if teams {
                        bail!("{TURNED_OFF} (Copilot in Teams on the web)");
                    }
                    bail!("{TURNED_OFF} (the Copilot Chat page). If you have Copilot in Teams, choose \"Copilot app in Teams\" in Connections");
                }
                for f in &frames {
                    let Ok(v) = page.eval_in(f, COMPOSER_JS).await else { continue };
                    if let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64()) {
                        if may_type(teams, &f.url, v["label"].as_str().unwrap_or(""), copilot_app) {
                            return Ok(Some((f.clone(), x + f.offset.0, y + f.offset.1)));
                        }
                    }
                }
                // Teams opens on its last view: go to the Copilot app
                if teams && opened.is_none_or(|t| t.elapsed() > Duration::from_secs(8)) {
                    if let Some(top) = frames.iter().find(|f| f.top) {
                        if page.eval_in(top, OPEN_IN_TEAMS_JS).await.is_ok_and(|v| v == true) {
                            opened = Some(Instant::now());
                        }
                    }
                }
            }
            // a sign-in page that stays put will not turn into the chat
            if start.elapsed() > wait || (!signing_in && sign_in_page(&url) && start.elapsed() > Duration::from_secs(5)) {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// A compact dump of every frame's editable elements, for error messages.
    async fn diagnose(&self, page: &Page) -> String {
        let mut out = String::new();
        for f in page.frames().await {
            let Ok(v) = page.eval_in(&f, DIAG_JS).await else { continue };
            out.push_str(&format!("[{} \"{}\"", host(&f.url), v["title"].as_str().unwrap_or("")));
            for e in v["els"].as_array().into_iter().flatten() {
                out.push_str(&format!(
                    " {}/{}/{}=\"{}\"{}",
                    e["tag"].as_str().unwrap_or(""),
                    e["role"].as_str().unwrap_or(""),
                    e["ce"].as_str().unwrap_or(""),
                    e["label"].as_str().unwrap_or(""),
                    if e["vis"].as_bool().unwrap_or(false) { "" } else { "(hidden)" }
                ));
            }
            out.push_str("] ");
        }
        out.chars().take(1200).collect()
    }

    async fn page_text(&self, page: &Page, frame: &Frame) -> String {
        let js = match &self.selector {
            Some(sel) => format!(
                "(() => {{ const m = document.querySelectorAll({}); return m.length ? m[m.length - 1].innerText : ''; }})()",
                serde_json::to_string(sel).unwrap()
            ),
            None => "document.body ? document.body.innerText : ''".to_string(),
        };
        page.eval_in(frame, &js).await.ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
    }

    /// Send one prompt and return Copilot's answer.
    pub async fn ask(&self, prompt: &str) -> Result<String> {
        let _turn = self.turn.lock().await;
        let page = self.open(false).await?;
        let r = self.ask_on(&page, prompt).await;
        page.close().await;
        r
    }

    async fn ask_on(&self, page: &Page, prompt: &str) -> Result<String> {
        let wait = Duration::from_secs(if self.teams() { 60 } else { 30 }); // Teams loads slowly
        let Some((frame, ..)) = self.composer(page, wait, false).await? else {
            if sign_in_page(&page.url().await) {
                self.set_signed_in(false);
                bail!("Copilot is not signed in: open Connections → Copilot → Sign in and sign in with your Microsoft 365 account");
            }
            bail!("Copilot chat did not load at {} (no Copilot message box found) · {}", self.url(), self.diagnose(page).await);
        };
        // a new conversation, then its message box (the page may have redrawn)
        if page.eval_in(&frame, NEW_CHAT_JS).await.is_ok_and(|v| v == true) {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let Some((frame, ..)) = self.composer(page, Duration::from_secs(15), false).await? else {
            bail!("Copilot's message box went away after starting a new conversation");
        };
        let before = self.page_text(page, &frame).await;
        // Focus the box inside its own frame, then type into that frame's session
        // (works for cross-site Copilot iframes and background windows).
        if page.eval_in(&frame, FOCUS_JS).await? != true {
            bail!("could not focus Copilot's message box, so nothing was typed");
        }
        let session = page.frame_session(&frame).to_string();
        page.insert_text_in(&session, prompt).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        page.press_in(&session, "Enter").await?;

        let start = Instant::now();
        let (mut last, mut stable) = (String::new(), 0);
        loop {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let text = self.page_text(page, &frame).await;
            let answer = if self.selector.is_some() { text.trim().to_string() } else { strip_footer(&answer_from(&before, &text, prompt)).to_string() };
            let busy = page.eval_in(&frame, BUSY_JS).await.ok().and_then(|v| v.as_bool()).unwrap_or(false);
            if !answer.is_empty() && answer == last && !busy {
                stable += 1;
                if stable >= 3 {
                    self.set_signed_in(true);
                    return Ok(answer);
                }
            } else {
                stable = 0;
            }
            last = answer;
            if start.elapsed() > self.timeout {
                if !last.is_empty() {
                    return Ok(last);
                }
                bail!("Copilot did not answer within {}s", self.timeout.as_secs());
            }
        }
    }

    /// Open a visible window on Copilot so the user signs in; it closes by
    /// itself once the chat is ready (or after 10 minutes).
    pub async fn login(self: Arc<Self>) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.login_running.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let r = async {
            let page = self.open(true).await?;
            let found = self.composer(&page, Duration::from_secs(600), true).await;
            let ok = matches!(found, Ok(Some(_)));
            if ok {
                self.set_signed_in(true);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            page.close().await;
            // keep this browser: closing it and relaunching on the same profile
            // makes Chrome hand off to the dying instance and open no debugging port
            found?.map(|_| ()).ok_or_else(|| anyhow!("sign-in was not finished within 10 minutes"))
        }
        .await;
        *self.last_error.lock().unwrap() = r.as_ref().err().map(|e| format!("{e:#}"));
        self.login_running.store(false, Ordering::SeqCst);
        r
    }

    pub async fn shutdown(&self) {
        if let Some((b, _)) = self.browser.lock().await.take() {
            b.close().await;
        }
    }

    pub fn profile(&self) -> &Path {
        &self.profile
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_only_into_copilot_in_teams() {
        let teams = "https://teams.microsoft.com/v2/";
        assert!(!may_type(true, teams, "Type a message", false), "a chat with a person");
        assert!(!may_type(true, "https://teams.cloud.microsoft/", "", false));
        assert!(!may_type(true, "https://m365.cloud.microsoft.evil.example/chat", "", false));
        assert!(may_type(true, "https://m365.cloud.microsoft/chat?x=1", "", false));
        assert!(may_type(true, teams, "Message Copilot", false));
        assert!(may_type(true, teams, "Type a message", true), "the whole page is the Copilot app");
        assert!(blocked_page("https://copilot.cloud.microsoft/chat/blocked?es=SSR&redirfrom=x"));
        assert!(!blocked_page("https://m365.cloud.microsoft/chat"));
        assert_eq!(strip_footer("Hi there\nCopy\n\nMessage Copilot\nAI-generated content may be incorrect"), "Hi there");
        assert_eq!(strip_footer("Message Copilot"), "");
    }

    #[test]
    fn extracts_the_answer_after_the_prompt() {
        let before = "Copilot\nAsk me anything";
        let after = "Copilot\nAsk me anything\nYou said: Summarise the Q3 report\nCopilot: Revenue grew 12%.\nCopy";
        assert_eq!(answer_from(before, after, "Summarise the Q3 report"), "Copilot: Revenue grew 12%.\nCopy");
        // prompt not echoed: fall back to what is new on the page
        assert_eq!(answer_from("Hello", "Hello\nNew answer", "x\n\n"), "New answer");
    }
}

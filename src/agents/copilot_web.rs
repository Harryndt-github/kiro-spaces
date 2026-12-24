//! Copilot through the chat you already use in Microsoft Teams, without the
//! Graph API: a browser profile signed in to Microsoft 365 opens Copilot Chat
//! (`https://m365.cloud.microsoft/chat`, the same Copilot as in Teams), types
//! the prompt and reads the answer. The browser runs without a window; the
//! user signs in once from Connections (a visible window opens) and the
//! profile keeps the session, like a normal browser.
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

use crate::autopilot::cdp::{find_chrome, Browser, LaunchOptions, Page};
use crate::config::AgentConfig;

pub const DEFAULT_COPILOT_URL: &str = "https://m365.cloud.microsoft/chat";

/// Finds the message box, focuses it and returns its centre.
const COMPOSER_JS: &str = r#"(() => {
  const vis = e => { const r = e.getBoundingClientRect(); const s = getComputedStyle(e);
    return r.width > 20 && r.height > 10 && s.visibility !== 'hidden' && s.display !== 'none' && !e.disabled && !e.readOnly; };
  const c = [...document.querySelectorAll('textarea, [contenteditable="true"], [contenteditable=""], [role="textbox"]')].filter(vis);
  if (!c.length) return null;
  const e = c[c.length - 1];
  e.scrollIntoView({ block: 'center' }); e.focus();
  const r = e.getBoundingClientRect();
  return { x: r.x + r.width / 2, y: r.y + r.height / 2 };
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
    url: String,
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
        map.entry(profile.clone())
            .or_insert_with(|| {
                Arc::new(Self {
                    url: cfg.url.clone().unwrap_or_else(|| DEFAULT_COPILOT_URL.into()),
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
            .clone()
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

    pub fn url(&self) -> &str {
        &self.url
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
        }
        let chrome = self.chrome().ok_or_else(|| anyhow!("no Chrome, Edge or Chromium found (set KSPACES_CHROME)"))?;
        let b = Browser::start(&LaunchOptions {
            chrome_path: Some(chrome),
            headless: !visible && self.headless,
            user_data_dir: self.profile.clone(),
            connect_url: None,
            width: 1100,
            height: 850,
        })
        .await?;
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
        page.goto(&self.url).await?;
        Ok(page)
    }

    async fn composer(page: &Page, wait: Duration, signing_in: bool) -> Result<Option<(f64, f64)>> {
        let start = Instant::now();
        loop {
            let url = page.url().await;
            if !sign_in_page(&url) {
                if let Ok(v) = page.eval(COMPOSER_JS).await {
                    if let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64()) {
                        return Ok(Some((x, y)));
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

    async fn page_text(&self, page: &Page) -> String {
        let js = match &self.selector {
            Some(sel) => format!(
                "(() => {{ const m = document.querySelectorAll({}); return m.length ? m[m.length - 1].innerText : ''; }})()",
                serde_json::to_string(sel).unwrap()
            ),
            None => "document.body ? document.body.innerText : ''".to_string(),
        };
        page.eval(&js).await.ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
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
        let Some((x, y)) = Self::composer(page, Duration::from_secs(30), false).await? else {
            if sign_in_page(&page.url().await) {
                self.set_signed_in(false);
                bail!("Copilot is not signed in: open Connections → Copilot → Sign in and sign in with your Microsoft 365 account");
            }
            bail!("Copilot chat did not load at {} (no message box found)", self.url);
        };
        let before = self.page_text(page).await;
        page.click_at(x, y).await?;
        page.insert_text(prompt).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        page.press("Enter").await?;

        let start = Instant::now();
        let (mut last, mut stable) = (String::new(), 0);
        loop {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let text = self.page_text(page).await;
            let answer = if self.selector.is_some() { text.trim().to_string() } else { answer_from(&before, &text, prompt) };
            let busy = page.eval(BUSY_JS).await.ok().and_then(|v| v.as_bool()).unwrap_or(false);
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
            let ok = Self::composer(&page, Duration::from_secs(600), true).await?.is_some();
            if ok {
                self.set_signed_in(true);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            page.close().await;
            // back to a hidden browser for the next prompt
            if let Some((b, _)) = self.browser.lock().await.take() {
                b.close().await;
            }
            if ok { Ok(()) } else { Err(anyhow!("sign-in was not finished within 10 minutes")) }
        }
        .await;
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
    fn extracts_the_answer_after_the_prompt() {
        let before = "Copilot\nAsk me anything";
        let after = "Copilot\nAsk me anything\nYou said: Summarise the Q3 report\nCopilot: Revenue grew 12%.\nCopy";
        assert_eq!(answer_from(before, after, "Summarise the Q3 report"), "Copilot: Revenue grew 12%.\nCopy");
        // prompt not echoed: fall back to what is new on the page
        assert_eq!(answer_from("Hello", "Hello\nNew answer", "x\n\n"), "New answer");
    }
}

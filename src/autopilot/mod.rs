//! Autopilot: an agent that operates a web browser for you, like a person at
//! the keyboard, so work can be automated in apps that have no API (or whose
//! API you do not have access to).
//!
//! Each step the page is turned into text (URL, title, numbered controls,
//! visible text) and a screenshot. The *brain*, which is any registered agent
//! (Copilot in Teams, Kiro, Claude Code, Codex, Antigravity, …), answers with one
//! action (click 3, type into 5, goto, …). The action runs in a real Chromium
//! through the DevTools protocol, and the loop repeats until the brain says
//! `done`.
//!
//! You stay in control: pause, resume and stop any run, answer its questions,
//! add instructions, and approve risky actions (passwords, payments, deletes,
//! sends) before they happen. *Recipes* save a task with `{parameters}` so it
//! can be called like an API and return JSON.

pub mod cdp;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use tokio::sync::{Mutex, Notify, RwLock};
use uuid::Uuid;

use crate::agents::{AgentRegistry, AgentRequest};
use crate::config::{AutopilotConfig, Recipe};
use cdp::{Browser, LaunchOptions, Page};

const OBSERVE_JS: &str = include_str!("observe.js");
const RUN_HISTORY: usize = 50;

fn id_from_any<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let v = Value::deserialize(d)?;
    match &v {
        Value::Number(n) => n.as_u64().map(|n| n as u32),
        Value::String(s) => s.trim().trim_start_matches('[').trim_end_matches(']').parse().ok(),
        _ => None,
    }
    .ok_or_else(|| serde::de::Error::custom(format!("bad element id {v}")))
}

fn default_down() -> String {
    "down".into()
}

/// One thing the brain can do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Goto { url: String },
    Click {
        #[serde(deserialize_with = "id_from_any")]
        id: u32,
    },
    Type {
        #[serde(deserialize_with = "id_from_any")]
        id: u32,
        text: String,
        #[serde(default)]
        submit: bool,
    },
    Select {
        #[serde(deserialize_with = "id_from_any")]
        id: u32,
        value: String,
    },
    Press { key: String },
    Scroll {
        #[serde(default = "default_down")]
        direction: String,
    },
    Wait {
        #[serde(default)]
        seconds: f64,
    },
    Back,
    Extract { data: Value },
    AskUser { question: String },
    Done {
        #[serde(default)]
        answer: String,
        #[serde(default)]
        data: Option<Value>,
    },
    Fail { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Starting,
    Running,
    Paused,
    /// A risky action waits for the user's OK.
    AwaitingApproval,
    /// The brain asked the user a question.
    AwaitingInput,
    Done,
    Failed,
    Stopped,
}

impl RunStatus {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Stopped)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    pub n: u32,
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub thought: String,
    pub action: Value,
    pub result: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub url: String,
    /// Screenshot number taken before this step.
    #[serde(default)]
    pub shot: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAction {
    pub action: Action,
    pub reason: String,
    pub target: String,
}

#[derive(Debug, Clone)]
enum Decision {
    Approve,
    Deny(String),
    Reply(String),
}

#[derive(Debug, Default)]
pub struct RunControl {
    notify: Notify,
}

#[derive(Debug, Clone, Serialize)]
pub struct Run {
    pub id: Uuid,
    pub task: String,
    pub brain: String,
    pub status: RunStatus,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub start_url: Option<String>,
    pub recipe: Option<String>,
    pub max_steps: u32,
    pub steps: Vec<Step>,
    pub pending: Option<PendingAction>,
    pub question: Option<String>,
    pub answer: Option<String>,
    /// Facts gathered with `extract` / `done` (the run's JSON output).
    pub data: Value,
    /// Instructions and answers from the user, given to the brain each step.
    pub notes: Vec<String>,
    pub url: String,
    pub title: String,
    pub error: Option<String>,
    /// Number of the latest screenshot (0: none yet).
    pub shots: u32,
    #[serde(skip)]
    decision: Option<Decision>,
    #[serde(skip)]
    stop: bool,
    #[serde(skip)]
    pause: bool,
    #[serde(skip)]
    control: Arc<RunControl>,
}

pub type SharedRun = Arc<RwLock<Run>>;

/// Something the user does to a run.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Control {
    Pause,
    Resume,
    Stop,
    Approve,
    Deny {
        #[serde(default)]
        note: Option<String>,
    },
    Reply { text: String },
    Instruct { text: String },
}

pub fn apply(r: &mut Run, c: Control) -> Result<()> {
    if r.status.is_finished() {
        bail!("run already {:?}", r.status);
    }
    match c {
        Control::Pause => {
            r.pause = true;
            if r.status == RunStatus::Running {
                r.status = RunStatus::Paused;
            }
        }
        Control::Resume => {
            r.pause = false;
            if r.status == RunStatus::Paused {
                r.status = RunStatus::Running;
            }
        }
        Control::Stop => r.stop = true,
        Control::Approve => {
            if r.status != RunStatus::AwaitingApproval {
                bail!("nothing waits for approval");
            }
            r.decision = Some(Decision::Approve);
        }
        Control::Deny { note } => {
            if r.status != RunStatus::AwaitingApproval {
                bail!("nothing waits for approval");
            }
            r.decision = Some(Decision::Deny(note.unwrap_or_default()));
        }
        Control::Reply { text } => {
            if r.status != RunStatus::AwaitingInput {
                bail!("the agent did not ask anything");
            }
            r.decision = Some(Decision::Reply(text));
        }
        Control::Instruct { text } => {
            if text.trim().is_empty() {
                bail!("instruction is empty");
            }
            r.notes.push(text.trim().to_string());
        }
    }
    r.control.notify.notify_one();
    Ok(())
}

pub const BRAIN_SYSTEM: &str = r#"You operate a web browser for the user, like a careful human assistant.
Each turn you get the task, the steps so far, notes from the user, and the CURRENT PAGE: its URL, title,
numbered interactive elements like [3] button "Sign in", and its visible text.
Reply with ONE JSON object and nothing else: {"thought": "<one short sentence>", "action": {...}}
Actions:
{"action":"goto","url":"https://..."}
{"action":"click","id":3}
{"action":"type","id":5,"text":"...","submit":false}   replaces the field's text; submit=true presses Enter after
{"action":"select","id":7,"value":"<option text>"}
{"action":"press","key":"Enter"}                        Enter, Tab, Escape, ArrowDown, PageDown, ...
{"action":"scroll","direction":"down"}                  or "up"
{"action":"wait","seconds":2}
{"action":"back"}
{"action":"extract","data":{"field":"value"}}           save facts you found; they become the result
{"action":"ask_user","question":"..."}                  only for information the user must give (never guess it)
{"action":"done","answer":"<what you did / found>","data":{...}}
{"action":"fail","reason":"..."}
Rules: you only see the CURRENT page and earlier ACTIONS, not earlier pages: save any fact you will need
(prices, names, ids, status) with extract BEFORE you leave a page; one action per turn; use only element ids from the CURRENT PAGE; if a step failed, try a different way
instead of repeating it; prefer the site's own search and links over guessing URLs; never invent passwords,
payment or personal details; finish with done as soon as the task is complete."#;

fn describe(el: &Value) -> String {
    let tag = el["tag"].as_str().unwrap_or("");
    let mut s = match (tag, el.get("type").and_then(Value::as_str)) {
        ("input", Some(t)) => format!("input type={t}"),
        _ => el.get("role").and_then(Value::as_str).map(|r| format!("{tag} role={r}")).unwrap_or_else(|| tag.to_string()),
    };
    for (k, q) in [("text", true), ("label", true), ("placeholder", true), ("name", false), ("value", true), ("href", false)] {
        if let Some(v) = el.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()) {
            if k == "text" {
                s.push_str(&format!(" \"{v}\""));
            } else if q {
                s.push_str(&format!(" {k}=\"{v}\""));
            } else {
                s.push_str(&format!(" {k}={v}"));
            }
        }
    }
    if let Some(o) = el.get("options").and_then(Value::as_array) {
        let opts: Vec<&str> = o.iter().filter_map(Value::as_str).collect();
        s.push_str(&format!(" options=[{}]", opts.join(" | ")));
    }
    for flag in ["checked", "disabled"] {
        if el.get(flag).and_then(Value::as_bool) == Some(true) {
            s.push_str(&format!(" ({flag})"));
        }
    }
    if el.get("offscreen").and_then(Value::as_bool) == Some(true) {
        s.push_str(" (scroll to see)");
    }
    s
}

/// The current page as text for the brain.
pub fn render_page(obs: &Value) -> String {
    let mut s = format!(
        "URL: {}\nTITLE: {}\nSCROLL: {} of {} px\nELEMENTS:\n",
        obs["url"].as_str().unwrap_or(""),
        obs["title"].as_str().unwrap_or(""),
        obs.pointer("/scroll/y").and_then(Value::as_i64).unwrap_or(0),
        obs.pointer("/scroll/max").and_then(Value::as_i64).unwrap_or(0)
    );
    let els = obs["elements"].as_array().cloned().unwrap_or_default();
    if els.is_empty() {
        s.push_str("(none)\n");
    }
    for el in &els {
        s.push_str(&format!("[{}] {}\n", el["id"], describe(el)));
    }
    let text: String = obs["text"].as_str().unwrap_or("").chars().take(3500).collect();
    s.push_str(&format!("VISIBLE TEXT:\n{text}\n"));
    s
}

fn element(obs: &Value, id: u32) -> Option<&Value> {
    obs["elements"].as_array()?.iter().find(|e| e["id"].as_u64() == Some(id as u64))
}

fn risky_words() -> regex::Regex {
    regex::Regex::new(
        r"(?i)\b(pay|payment|purchase|buy|checkout|check out|place order|order now|delete|remove|send|transfer|confirm|publish|post|submit|unsubscribe|book now|sign up|log ?in|sign in)\b|thanh toán|đặt hàng|mua ngay|xóa|xoá|gửi|chuyển khoản|xác nhận|đăng nhập",
    )
    .unwrap()
}

/// What submitting the form of element `el` would do, if that is risky:
/// a login form (password field) or a form whose submit button reads like
/// pay / order / delete / send.
fn risky_form(obs: &Value, el: Option<&Value>) -> Option<String> {
    let f = obs["forms"].get(el?.get("form")?.as_u64()? as usize)?;
    let submit = f["submit"].as_str().unwrap_or("");
    if f["password"].as_bool() == Some(true) {
        return Some(format!("submit a login form{}", if submit.is_empty() { String::new() } else { format!(" (\"{submit}\")") }));
    }
    let action = f["action"].as_str().unwrap_or("");
    (risky_words().is_match(submit) || risky_words().is_match(action)).then(|| format!("submit a form (\"{}\")", if submit.is_empty() { action } else { submit }))
}

/// Why `action` needs the user's OK on this page, if it does.
pub fn sensitive(action: &Action, obs: &Value) -> Option<String> {
    let el = match action {
        Action::Click { id } | Action::Type { id, .. } | Action::Select { id, .. } => element(obs, *id),
        Action::Press { .. } => obs["focused"].as_u64().and_then(|id| element(obs, id as u32)),
        _ => None,
    };
    let label = el
        .map(|e| ["text", "label", "value", "name", "href"].iter().filter_map(|k| e.get(*k).and_then(Value::as_str)).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let is_submit = el.is_some_and(|e| {
        let t = e["type"].as_str().unwrap_or("");
        t == "submit" || t == "image" || (e["tag"] == "button" && e.get("form").is_some() && t != "button" && t != "reset")
    });
    match action {
        Action::Type { .. } if el.and_then(|e| e["type"].as_str()) == Some("password") => Some("type into a password field".into()),
        Action::Type { text, .. } if regex::Regex::new(r"\b(?:\d[ -]?){13,19}\b").unwrap().is_match(text) => Some("type what looks like a card number".into()),
        Action::Type { submit: true, .. } => risky_form(obs, el),
        Action::Press { key } if key.eq_ignore_ascii_case("enter") || key.eq_ignore_ascii_case("return") => risky_form(obs, el),
        Action::Click { .. } if risky_words().is_match(&label) => Some(format!("click \"{}\"", label.trim())),
        Action::Click { .. } if is_submit => risky_form(obs, el),
        _ => None,
    }
}

fn host_of(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let host = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    Some(host.split(':').next()?.to_lowercase())
}

pub fn domain_allowed(url: &str, allowed: &[String]) -> bool {
    if allowed.is_empty() || url.starts_with("about:") {
        return true;
    }
    let Some(h) = host_of(url) else { return false };
    allowed.iter().any(|d| {
        let d = d.trim().trim_start_matches("*.").to_lowercase();
        h == d || h.ends_with(&format!(".{d}"))
    })
}

/// Parse a brain reply into (thought, action).
pub fn parse_reply(text: &str) -> Result<(String, Action)> {
    let v = crate::orchestrator::sentie::parse_json_loose(text).map_err(|e| anyhow!("reply is not JSON: {e:#}"))?;
    let thought = v.get("thought").and_then(Value::as_str).unwrap_or("").to_string();
    let a = match v.get("action") {
        Some(Value::Object(_)) => v["action"].clone(),
        Some(Value::String(_)) => v.clone(),
        _ => bail!("reply has no action"),
    };
    let action: Action = serde_json::from_value(a.clone()).map_err(|e| anyhow!("invalid action {a}: {e}"))?;
    Ok((thought, action))
}

fn merge(into: &mut Value, add: &Value) {
    match (into.as_object_mut(), add) {
        (Some(o), Value::Object(a)) => {
            for (k, v) in a {
                o.insert(k.clone(), v.clone());
            }
        }
        (Some(o), other) if !other.is_null() => {
            o.insert(format!("item{}", o.len() + 1), other.clone());
        }
        _ => {}
    }
}

/// Fill a recipe's `{param}` placeholders.
pub fn render_recipe(r: &Recipe, params: &BTreeMap<String, String>) -> Result<String> {
    let mut task = r.task.clone();
    for p in &r.params {
        let v = params.get(p).filter(|v| !v.trim().is_empty()).ok_or_else(|| anyhow!("recipe '{}' needs parameter '{p}'", r.name))?;
        task = task.replace(&format!("{{{p}}}"), v);
    }
    if let Some(o) = &r.output {
        task.push_str(&format!("\n\nWhen done, put the result in done.data with exactly these fields: {o}"));
    }
    Ok(task)
}

/// Options for a new run.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StartRun {
    pub task: String,
    #[serde(default)]
    pub brain: Option<String>,
    #[serde(default)]
    pub start_url: Option<String>,
    #[serde(default)]
    pub max_steps: Option<u32>,
    #[serde(default)]
    pub recipe: Option<String>,
}

pub struct Autopilot {
    pub cfg: AutopilotConfig,
    dir: PathBuf,
    registry: Arc<AgentRegistry>,
    browser: Mutex<Option<Arc<Browser>>>,
    runs: RwLock<Vec<SharedRun>>,
}

impl Autopilot {
    pub fn new(cfg: AutopilotConfig, data_dir: &std::path::Path, registry: Arc<AgentRegistry>) -> Arc<Self> {
        Arc::new(Self { cfg, dir: data_dir.join("autopilot"), registry, browser: Mutex::new(None), runs: RwLock::new(Vec::new()) })
    }

    pub fn headless(&self) -> bool {
        self.cfg.headless.unwrap_or(!(cfg!(target_os = "macos") || cfg!(windows)))
    }

    pub fn status(&self) -> Value {
        json!({
            "chrome": self.cfg.connect_url.clone().or_else(|| self.cfg.chrome_path.clone().or_else(cdp::find_chrome).map(|p| p.display().to_string())),
            "headless": self.headless(),
            "attached": self.cfg.connect_url.is_some(),
            "approve_sensitive": self.cfg.approve_sensitive,
            "allowed_domains": self.cfg.allowed_domains,
            "max_steps": self.cfg.max_steps,
        })
    }

    async fn browser(&self) -> Result<Arc<Browser>> {
        let mut b = self.browser.lock().await;
        if let Some(br) = b.as_ref() {
            if br.alive().await {
                return Ok(br.clone());
            }
        }
        let opts = LaunchOptions {
            chrome_path: self.cfg.chrome_path.clone(),
            headless: self.headless(),
            user_data_dir: self.cfg.profile_dir.clone().unwrap_or_else(|| self.dir.join("profile")),
            connect_url: self.cfg.connect_url.clone(),
            width: self.cfg.width,
            height: self.cfg.height,
        };
        let br = Browser::start(&opts).await?;
        *b = Some(br.clone());
        Ok(br)
    }

    /// Close the browser Autopilot started.
    pub async fn shutdown(&self) {
        if let Some(b) = self.browser.lock().await.take() {
            b.close().await;
        }
    }

    // ---- recipes -------------------------------------------------------

    fn saved_path(&self) -> PathBuf {
        self.dir.join("recipes.json")
    }

    fn saved(&self) -> Vec<Recipe> {
        std::fs::read_to_string(self.saved_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    /// Recipes from the config, then saved ones (config wins on a name clash).
    pub fn recipes(&self) -> Vec<(Recipe, &'static str)> {
        let mut v: Vec<(Recipe, &'static str)> = self.cfg.recipes.iter().cloned().map(|r| (r, "config")).collect();
        for r in self.saved() {
            if !v.iter().any(|(x, _)| x.name == r.name) {
                v.push((r, "saved"));
            }
        }
        v
    }

    pub fn recipe(&self, name: &str) -> Option<Recipe> {
        self.recipes().into_iter().map(|(r, _)| r).find(|r| r.name == name)
    }

    pub fn save_recipe(&self, mut r: Recipe) -> Result<()> {
        r.name = r.name.trim().to_string();
        anyhow::ensure!(!r.name.is_empty() && r.name.chars().all(|c| c.is_alphanumeric() || "-_".contains(c)), "recipe name: letters, digits, - and _ only");
        anyhow::ensure!(!r.task.trim().is_empty(), "recipe task is empty");
        anyhow::ensure!(!self.cfg.recipes.iter().any(|x| x.name == r.name), "'{}' is defined in kspaces.toml", r.name);
        for p in &r.params {
            anyhow::ensure!(r.task.contains(&format!("{{{p}}}")), "parameter '{p}' is not used in the task (write {{{p}}})");
        }
        let mut all = self.saved();
        all.retain(|x| x.name != r.name);
        all.push(r);
        std::fs::create_dir_all(&self.dir)?;
        std::fs::write(self.saved_path(), serde_json::to_string_pretty(&all)?)?;
        Ok(())
    }

    pub fn delete_recipe(&self, name: &str) -> Result<()> {
        let mut all = self.saved();
        let before = all.len();
        all.retain(|x| x.name != name);
        anyhow::ensure!(all.len() < before, "no saved recipe '{name}'");
        std::fs::write(self.saved_path(), serde_json::to_string_pretty(&all)?)?;
        Ok(())
    }

    // ---- runs ----------------------------------------------------------

    pub async fn runs(&self) -> Vec<Run> {
        let mut v = Vec::new();
        for r in self.runs.read().await.iter().rev() {
            v.push(r.read().await.clone());
        }
        v
    }

    pub async fn get(&self, id: &str) -> Option<SharedRun> {
        for r in self.runs.read().await.iter() {
            if r.read().await.id.to_string() == id {
                return Some(r.clone());
            }
        }
        None
    }

    pub fn shot_path(&self, id: &str, n: u32) -> PathBuf {
        self.dir.join("runs").join(id).join(format!("{n}.jpg"))
    }

    pub async fn control(&self, id: &str, c: Control) -> Result<Run> {
        let run = self.get(id).await.ok_or_else(|| anyhow!("unknown run '{id}'"))?;
        let mut r = run.write().await;
        apply(&mut r, c)?;
        Ok(r.clone())
    }

    /// Start a run with an already-chosen `brain`. Returns at once; use
    /// [`Autopilot::wait`] to wait for the end.
    pub async fn start(self: &Arc<Self>, opts: StartRun, brain: String) -> Result<SharedRun> {
        anyhow::ensure!(!opts.task.trim().is_empty(), "task is empty");
        anyhow::ensure!(self.registry.get(&brain).await.is_some(), "brain agent '{brain}' is not registered (enable it on the Connections page)");
        if let Some(u) = &opts.start_url {
            let u = normalize_url(u);
            anyhow::ensure!(domain_allowed(&u, &self.cfg.allowed_domains), "{u} is outside autopilot.allowed_domains");
        }
        let run = Arc::new(RwLock::new(Run {
            id: Uuid::new_v4(),
            task: opts.task.trim().to_string(),
            brain,
            status: RunStatus::Starting,
            created_at: Utc::now(),
            finished_at: None,
            start_url: opts.start_url.clone(),
            recipe: opts.recipe.clone(),
            max_steps: opts.max_steps.unwrap_or(self.cfg.max_steps).clamp(1, 200),
            steps: vec![],
            pending: None,
            question: None,
            answer: None,
            data: json!({}),
            notes: vec![],
            url: String::new(),
            title: String::new(),
            error: None,
            shots: 0,
            decision: None,
            stop: false,
            pause: false,
            control: Arc::new(RunControl::default()),
        }));
        {
            let mut runs = self.runs.write().await;
            runs.push(run.clone());
            let excess = runs.len().saturating_sub(RUN_HISTORY);
            runs.drain(..excess);
        }
        let me = self.clone();
        let r2 = run.clone();
        tokio::spawn(async move {
            if let Err(e) = me.drive(&r2).await {
                let mut r = r2.write().await;
                if !r.status.is_finished() {
                    r.status = RunStatus::Failed;
                    r.error = Some(format!("{e:#}"));
                }
            }
            {
                let mut r = r2.write().await;
                if r.finished_at.is_none() {
                    r.finished_at = Some(Utc::now());
                }
                r.pending = None;
                r.control.notify.notify_waiters();
            }
            me.persist(&r2).await;
        });
        Ok(run)
    }

    /// Wait until `run` finishes (or `max` elapses).
    pub async fn wait(&self, run: &SharedRun, max: Duration) -> Run {
        let start = std::time::Instant::now();
        loop {
            let r = run.read().await.clone();
            if r.status.is_finished() || start.elapsed() >= max {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn persist(&self, run: &SharedRun) {
        let line = match serde_json::to_string(&*run.read().await) {
            Ok(l) => l,
            Err(_) => return,
        };
        let _ = std::fs::create_dir_all(&self.dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("runs.jsonl")) {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
    }

    /// Wait while paused; Err when the user stopped the run.
    async fn checkpoint(&self, run: &SharedRun) -> Result<()> {
        let control = run.read().await.control.clone();
        loop {
            let notified = control.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut r = run.write().await;
                if r.stop {
                    r.status = RunStatus::Stopped;
                    bail!("stopped by user");
                }
                if !r.pause {
                    r.status = RunStatus::Running;
                    return Ok(());
                }
                r.status = RunStatus::Paused;
            }
            notified.await;
        }
    }

    /// Wait for the user's decision (approve / deny / reply); the run stops
    /// after `autopilot.wait_timeout_secs` without one.
    async fn decision(&self, run: &SharedRun) -> Result<Decision> {
        let control = run.read().await.control.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(self.cfg.wait_timeout_secs.max(1));
        loop {
            let notified = control.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut r = run.write().await;
                if r.stop {
                    r.status = RunStatus::Stopped;
                    bail!("stopped by user");
                }
                if let Some(d) = r.decision.take() {
                    return Ok(d);
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let mut r = run.write().await;
                r.status = RunStatus::Stopped;
                let mins = self.cfg.wait_timeout_secs.div_ceil(60);
                let msg = format!("no answer from you within {mins} min, so the run stopped");
                r.error = Some(msg.clone());
                r.pending = None;
                r.question = None;
                bail!(msg);
            }
        }
    }

    async fn record(&self, run: &SharedRun, thought: &str, action: Value, result: Result<String>, url: &str) {
        let mut r = run.write().await;
        let n = r.steps.len() as u32 + 1;
        let shot = (r.shots > 0).then_some(r.shots);
        let (ok, result) = match result {
            Ok(s) => (true, s),
            Err(e) => (false, format!("error: {e:#}")),
        };
        r.steps.push(Step { n, ts: Utc::now(), thought: thought.into(), action, result, ok, url: url.into(), shot });
    }

    async fn snapshot(&self, run: &SharedRun, page: &Page) -> Result<Value> {
        let obs = match page.eval(OBSERVE_JS).await {
            Ok(v) => v,
            Err(_) => {
                page.wait_ready(Duration::from_secs(5)).await;
                page.eval(OBSERVE_JS).await.context("reading the page")?
            }
        };
        let id = run.read().await.id.to_string();
        let n = run.read().await.shots + 1;
        if let Ok(img) = page.screenshot().await {
            let p = self.shot_path(&id, n);
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            if std::fs::write(&p, img).is_ok() {
                run.write().await.shots = n;
            }
        }
        let mut r = run.write().await;
        r.url = obs["url"].as_str().unwrap_or("").to_string();
        r.title = obs["title"].as_str().unwrap_or("").to_string();
        Ok(obs)
    }

    fn prompt(r: &Run, page: &str) -> String {
        let mut s = format!("TASK:\n{}\n\n", r.task);
        if !r.notes.is_empty() {
            s.push_str("NOTES FROM THE USER (follow them):\n");
            for n in &r.notes {
                s.push_str(&format!("- {n}\n"));
            }
            s.push('\n');
        }
        if r.data.as_object().is_some_and(|o| !o.is_empty()) {
            s.push_str(&format!("DATA SAVED SO FAR: {}\n\n", r.data));
        }
        s.push_str("STEPS SO FAR:\n");
        if r.steps.is_empty() {
            s.push_str("(none)\n");
        }
        let skip = r.steps.len().saturating_sub(15);
        for st in &r.steps[skip..] {
            let res: String = st.result.chars().take(300).collect();
            s.push_str(&format!("{}. {} → {}\n", st.n, st.action, res));
        }
        s.push_str(&format!("\nSTEP {} of {}. CURRENT PAGE:\n{page}\nReply with the JSON for your next action.", r.steps.len() + 1, r.max_steps));
        s
    }

    async fn drive(&self, run: &SharedRun) -> Result<()> {
        let browser = self.browser().await?;
        let page = browser.new_page().await?;
        let res = self.steps(run, &page).await;
        // final screenshot, then close the tab
        let _ = self.snapshot(run, &page).await;
        page.close().await;
        res
    }

    async fn steps(&self, run: &SharedRun, page: &Page) -> Result<()> {
        let (start, brain, max) = {
            let r = run.read().await;
            (r.start_url.clone(), r.brain.clone(), r.max_steps)
        };
        if let Some(u) = start {
            page.goto(&normalize_url(&u)).await?;
        }
        let mut errors = 0;
        for _ in 0..max {
            self.checkpoint(run).await?;
            let obs = self.snapshot(run, page).await?;
            let url = obs["url"].as_str().unwrap_or("").to_string();
            let prompt = Self::prompt(&*run.read().await, &render_page(&obs));
            let reply = self
                .registry
                .invoke(&brain, AgentRequest { prompt, system: Some(BRAIN_SYSTEM.into()), ..Default::default() })
                .await;
            self.checkpoint(run).await?;
            let parsed = reply.map_err(|e| anyhow!("brain '{brain}' failed: {e:#}")).and_then(|r| parse_reply(&r.output));
            let (thought, action) = match parsed {
                Ok(x) => {
                    errors = 0;
                    x
                }
                Err(e) => {
                    errors += 1;
                    self.record(run, "", json!({"action": "invalid"}), Err(e), &url).await;
                    if errors >= 3 {
                        bail!("the brain gave 3 unusable replies in a row");
                    }
                    continue;
                }
            };
            let aval = serde_json::to_value(&action).unwrap_or(Value::Null);
            match &action {
                Action::Done { answer, data } => {
                    let mut r = run.write().await;
                    if let Some(d) = data {
                        merge(&mut r.data, d);
                    }
                    r.answer = Some(answer.clone());
                    r.status = RunStatus::Done;
                    drop(r);
                    self.record(run, &thought, aval, Ok("task complete".into()), &url).await;
                    return Ok(());
                }
                Action::Fail { reason } => {
                    self.record(run, &thought, aval, Ok("gave up".into()), &url).await;
                    let mut r = run.write().await;
                    r.status = RunStatus::Failed;
                    r.error = Some(reason.clone());
                    return Ok(());
                }
                Action::AskUser { question } => {
                    {
                        let mut r = run.write().await;
                        r.question = Some(question.clone());
                        r.status = RunStatus::AwaitingInput;
                    }
                    let d = self.decision(run).await?;
                    let answer = match d {
                        Decision::Reply(t) => t,
                        _ => String::new(),
                    };
                    {
                        let mut r = run.write().await;
                        r.question = None;
                        r.notes.push(format!("Answer to \"{question}\": {answer}"));
                    }
                    self.record(run, &thought, aval, Ok(format!("user answered: {answer}")), &url).await;
                    continue;
                }
                _ => {}
            }
            let mut approved = false;
            if self.cfg.approve_sensitive {
                if let Some(reason) = sensitive(&action, &obs) {
                    let target = match &action {
                        Action::Click { id } | Action::Type { id, .. } | Action::Select { id, .. } => element(&obs, *id).map(describe).unwrap_or_default(),
                        _ => String::new(),
                    };
                    {
                        let mut r = run.write().await;
                        r.pending = Some(PendingAction { action: action.clone(), reason: reason.clone(), target });
                        r.status = RunStatus::AwaitingApproval;
                    }
                    let d = self.decision(run).await?;
                    run.write().await.pending = None;
                    if let Decision::Deny(note) = d {
                        let msg = if note.trim().is_empty() { "the user did not allow this action".to_string() } else { format!("the user did not allow this action: {note}") };
                        if !note.trim().is_empty() {
                            run.write().await.notes.push(note.trim().to_string());
                        }
                        self.record(run, &thought, aval, Err(anyhow!(msg)), &url).await;
                        continue;
                    }
                    approved = true;
                    self.checkpoint(run).await?;
                }
            }
            let result = self.execute_checked(run, page, &action, &obs, approved).await;
            self.record(run, &thought, aval, result, &url).await;
        }
        let mut r = run.write().await;
        r.status = RunStatus::Failed;
        r.error = Some(format!("step limit reached ({max}); raise max_steps or give more precise instructions"));
        Ok(())
    }

    /// Run an action, then enforce the domain allowlist on wherever the page
    /// ended up and report any JavaScript dialog it opened.
    async fn execute_checked(&self, run: &SharedRun, page: &Page, action: &Action, obs: &Value, approved: bool) -> Result<String> {
        let before = page.url().await;
        // confirm() dialogs are accepted only for an action the user approved
        page.allow_confirm(approved || !self.cfg.approve_sensitive);
        let mut result = self.execute(run, page, action, obs).await;
        let dialogs = page.take_dialogs();
        let after = page.url().await;
        if after != before && !domain_allowed(&after, &self.cfg.allowed_domains) {
            let _ = page.goto(&before).await;
            result = Err(anyhow!("that led outside the allowed domains ({after}); went back"));
        }
        if !dialogs.is_empty() {
            let note = dialogs.join("; ");
            result = result.map(|r| format!("{r}; {note}")).map_err(|e| anyhow!("{e:#}; {note}"));
        }
        result
    }

    async fn locate(page: &Page, id: u32) -> Result<(f64, f64)> {
        let v = page
            .eval(&format!(
                "(() => {{ const e = document.querySelector('[data-ks=\"{id}\"]'); if (!e) return null; e.scrollIntoView({{block: 'center', inline: 'center'}}); const r = e.getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2]; }})()"
            ))
            .await?;
        match (v.get(0).and_then(Value::as_f64), v.get(1).and_then(Value::as_f64)) {
            (Some(x), Some(y)) => Ok((x, y)),
            _ => bail!("element [{id}] is not on the page any more (the page changed): look at the new elements"),
        }
    }

    async fn execute(&self, run: &SharedRun, page: &Page, action: &Action, obs: &Value) -> Result<String> {
        let what = |id: &u32| element(obs, *id).map(describe).unwrap_or_else(|| format!("element {id}"));
        match action {
            Action::Goto { url } => {
                let url = normalize_url(url);
                if !domain_allowed(&url, &self.cfg.allowed_domains) {
                    bail!("{url} is outside the allowed domains ({})", self.cfg.allowed_domains.join(", "));
                }
                page.goto(&url).await?;
                Ok(format!("opened {}", page.url().await))
            }
            Action::Click { id } => {
                let (x, y) = Self::locate(page, *id).await?;
                let before = page.url().await;
                page.click_at(x, y).await?;
                page.wait_ready(Duration::from_secs(8)).await;
                let after = page.url().await;
                let nav = if after != before { format!(" → now at {after}") } else { String::new() };
                Ok(format!("clicked [{id}] {}{nav}", what(id)))
            }
            Action::Type { id, text, submit } => {
                let (x, y) = Self::locate(page, *id).await?;
                page.click_at(x, y).await?;
                page.eval(&format!(
                    "(() => {{ const e = document.querySelector('[data-ks=\"{id}\"]'); if (!e) return; e.focus(); if ('value' in e && e.tagName !== 'SELECT') {{ const p = Object.getPrototypeOf(e); const d = Object.getOwnPropertyDescriptor(p, 'value'); if (d && d.set) d.set.call(e, ''); else e.value = ''; e.dispatchEvent(new Event('input', {{bubbles: true}})); }} else if (e.isContentEditable) {{ document.execCommand('selectAll'); document.execCommand('delete'); }} }})()"
                ))
                .await?;
                page.insert_text(text).await?;
                let shown = if element(obs, *id).and_then(|e| e["type"].as_str()) == Some("password") { "••••".to_string() } else { format!("\"{text}\"") };
                if *submit {
                    let before = page.url().await;
                    page.press("Enter").await?;
                    page.wait_ready(Duration::from_secs(10)).await;
                    let after = page.url().await;
                    return Ok(format!("typed {shown} into [{id}] and pressed Enter{}", if after != before { format!(" → now at {after}") } else { String::new() }));
                }
                Ok(format!("typed {shown} into [{id}] {}", what(id)))
            }
            Action::Select { id, value } => {
                let js = format!(
                    "(() => {{ const e = document.querySelector('[data-ks=\"{id}\"]'); if (!e || !e.options) return null; const want = {v}.toLowerCase(); const o = [...e.options].find(o => o.text.trim().toLowerCase() === want || o.value.toLowerCase() === want) || [...e.options].find(o => o.text.toLowerCase().includes(want)); if (!o) return null; e.value = o.value; e.dispatchEvent(new Event('input', {{bubbles: true}})); e.dispatchEvent(new Event('change', {{bubbles: true}})); return o.text.trim(); }})()",
                    v = serde_json::to_string(value)?
                );
                match page.eval(&js).await? {
                    Value::String(s) => Ok(format!("selected \"{s}\" in [{id}]")),
                    _ => bail!("no option \"{value}\" in [{id}]"),
                }
            }
            Action::Press { key } => {
                page.press(key).await?;
                page.wait_ready(Duration::from_secs(5)).await;
                Ok(format!("pressed {key}"))
            }
            Action::Scroll { direction } => {
                let sign = if direction.eq_ignore_ascii_case("up") { "-" } else { "" };
                page.eval(&format!("window.scrollBy(0, {sign}Math.round(innerHeight * 0.8))")).await?;
                tokio::time::sleep(Duration::from_millis(300)).await;
                Ok(format!("scrolled {direction}"))
            }
            Action::Wait { seconds } => {
                let s = seconds.clamp(0.5, 10.0);
                tokio::time::sleep(Duration::from_secs_f64(s)).await;
                Ok(format!("waited {s:.1}s"))
            }
            Action::Back => {
                page.eval("history.back()").await?;
                page.wait_ready(Duration::from_secs(8)).await;
                Ok(format!("went back to {}", page.url().await))
            }
            Action::Extract { data } => {
                merge(&mut run.write().await.data, data);
                Ok("saved".into())
            }
            Action::AskUser { .. } | Action::Done { .. } | Action::Fail { .. } => Ok(String::new()),
        }
    }
}

fn normalize_url(u: &str) -> String {
    let u = u.trim();
    if u.contains("://") || u.starts_with("about:") || u.starts_with("data:") {
        u.to_string()
    } else {
        format!("https://{u}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_replies_loosely() {
        let (t, a) = parse_reply("Sure:\n```json\n{\"thought\":\"search\",\"action\":{\"action\":\"type\",\"id\":\"[4]\",\"text\":\"rust\",\"submit\":true}}\n```").unwrap();
        assert_eq!(t, "search");
        assert_eq!(a, Action::Type { id: 4, text: "rust".into(), submit: true });
        let (_, a) = parse_reply("{\"action\":\"click\",\"id\":2}").unwrap();
        assert_eq!(a, Action::Click { id: 2 });
        assert!(parse_reply("{\"action\":{\"action\":\"fly\"}}").is_err());
        assert!(parse_reply("no json here").is_err());
    }

    #[test]
    fn flags_risky_actions() {
        let obs = json!({"elements": [
            {"id": 1, "tag": "input", "type": "password"},
            {"id": 2, "tag": "button", "text": "Place order"},
            {"id": 3, "tag": "a", "text": "Docs"},
            {"id": 4, "tag": "button", "text": "Xóa tài khoản"},
        ]});
        assert!(sensitive(&Action::Type { id: 1, text: "x".into(), submit: false }, &obs).unwrap().contains("password"));
        assert!(sensitive(&Action::Click { id: 2 }, &obs).is_some());
        assert!(sensitive(&Action::Click { id: 3 }, &obs).is_none());
        assert!(sensitive(&Action::Click { id: 4 }, &obs).is_some());
        assert!(sensitive(&Action::Type { id: 9, text: "4111 1111 1111 1111".into(), submit: false }, &obs).is_some());
    }

    #[test]
    fn flags_risky_form_submissions() {
        let obs = json!({
            "forms": [{"password": true, "submit": "Sign in", "action": "/login"}, {"password": false, "submit": "Search", "action": "/search"}, {"password": false, "submit": "", "action": "/cart/checkout"}],
            "focused": 2,
            "elements": [
                {"id": 1, "tag": "input", "type": "email", "form": 0},
                {"id": 2, "tag": "input", "type": "text", "form": 1},
                {"id": 3, "tag": "button", "form": 0},
                {"id": 4, "tag": "input", "type": "text", "form": 2},
                {"id": 5, "tag": "button", "label": "Delete", "form": 1},
            ]});
        assert!(sensitive(&Action::Type { id: 1, text: "me@x.io".into(), submit: true }, &obs).unwrap().contains("login form"));
        assert!(sensitive(&Action::Type { id: 1, text: "me@x.io".into(), submit: false }, &obs).is_none());
        assert!(sensitive(&Action::Type { id: 2, text: "kettle".into(), submit: true }, &obs).is_none(), "search is fine");
        assert!(sensitive(&Action::Click { id: 3 }, &obs).unwrap().contains("Sign in"), "icon-only submit of a login form");
        assert!(sensitive(&Action::Type { id: 4, text: "1".into(), submit: true }, &obs).unwrap().contains("checkout"));
        assert!(sensitive(&Action::Press { key: "Enter".into() }, &obs).is_none(), "focused search box");
        let mut o2 = obs.clone();
        o2["focused"] = json!(1);
        assert!(sensitive(&Action::Press { key: "Enter".into() }, &o2).is_some(), "Enter in the login form");
        assert!(sensitive(&Action::Click { id: 5 }, &obs).is_some(), "aria-label only button");
    }

    #[test]
    fn domain_allowlist() {
        let allow = vec!["example.com".to_string()];
        assert!(domain_allowed("https://shop.example.com/x", &allow));
        assert!(domain_allowed("https://example.com", &allow));
        assert!(!domain_allowed("https://example.com.evil.io/", &allow));
        assert!(!domain_allowed("https://user@evil.io/", &allow));
        assert!(domain_allowed("https://anything.io", &[]));
    }

    #[test]
    fn renders_pages_and_recipes() {
        let obs = json!({"url": "http://x/", "title": "T", "scroll": {"y": 0, "max": 10}, "text": "hello",
            "elements": [{"id": 1, "tag": "input", "type": "text", "label": "Email", "placeholder": "you@x"}, {"id": 2, "tag": "select", "options": ["A", "B"], "value": "a"}]});
        let p = render_page(&obs);
        assert!(p.contains("[1] input type=text label=\"Email\" placeholder=\"you@x\""), "{p}");
        assert!(p.contains("options=[A | B]"));
        let r = Recipe { name: "price".into(), task: "Find the price of {item}".into(), params: vec!["item".into()], output: Some(json!({"price": "number"})), ..Default::default() };
        let t = render_recipe(&r, &BTreeMap::from([("item".to_string(), "milk".to_string())])).unwrap();
        assert!(t.starts_with("Find the price of milk") && t.contains("\"price\""));
        assert!(render_recipe(&r, &BTreeMap::new()).is_err());
    }
}

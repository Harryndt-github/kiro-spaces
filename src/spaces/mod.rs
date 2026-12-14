//! Spaces — the Hugging Face Spaces idea applied to agents.
//!
//! Each Space is a folder `spaces/<id>/` with a `space.toml` (card metadata,
//! an optional `[agent]` declaration and an optional `[app]` process) and a
//! `README.md` shown on its card. Spaces with `[agent]` join the agent
//! registry; spaces with `[app]` can be started/stopped from the console, have
//! their logs streamed, and are reverse-proxied at `/spaces/<id>/app/`.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{oneshot, Mutex, RwLock};

use crate::config::AgentConfig;

const LOG_CAP: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceMeta {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default = "default_emoji")]
    pub emoji: String,
    #[serde(default)]
    pub description: String,
    /// `agent`, `app`, `mcp`, ... — free text shown on the card.
    #[serde(default = "default_sdk")]
    pub sdk: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_from")]
    pub color_from: String,
    #[serde(default = "default_to")]
    pub color_to: String,
    #[serde(default)]
    pub pinned: bool,
}

fn default_emoji() -> String {
    "🤖".into()
}
fn default_sdk() -> String {
    "agent".into()
}
fn default_from() -> String {
    "indigo".into()
}
fn default_to() -> String {
    "pink".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Port the app listens on; exported to it as `PORT`.
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub autostart: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceManifest {
    pub space: SpaceMeta,
    #[serde(default)]
    pub agent: Option<toml::Table>,
    #[serde(default)]
    pub app: Option<AppConfig>,
}

impl SpaceManifest {
    pub fn parse(text: &str, dir_name: &str) -> Result<Self> {
        let mut m: SpaceManifest = toml::from_str(text)?;
        if m.space.id.is_empty() {
            m.space.id = dir_name.to_string();
        }
        if m.space.title.is_empty() {
            m.space.title = m.space.id.clone();
        }
        Ok(m)
    }

    /// The `[agent]` table as an [`AgentConfig`] (id defaults to the space id).
    pub fn agent_config(&self, dir: &Path) -> Result<Option<AgentConfig>> {
        let Some(t) = &self.agent else { return Ok(None) };
        let mut t = t.clone();
        t.entry("id").or_insert_with(|| toml::Value::String(self.space.id.clone()));
        t.entry("name").or_insert_with(|| toml::Value::String(self.space.title.clone()));
        t.entry("emoji").or_insert_with(|| toml::Value::String(self.space.emoji.clone()));
        t.entry("description").or_insert_with(|| toml::Value::String(self.space.description.clone()));
        let mut cfg: AgentConfig = t.try_into().with_context(|| format!("[agent] in space '{}'", self.space.id))?;
        if cfg.tags.is_empty() {
            cfg.tags = self.space.tags.clone();
        }
        // relative workdir / command paths resolve inside the space folder
        cfg.workdir = Some(match cfg.workdir.take() {
            Some(w) if w.is_relative() => dir.join(w),
            Some(w) => w,
            None => dir.to_path_buf(),
        });
        Ok(Some(cfg))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpaceStatus {
    /// Agent-only space: nothing to run.
    Static,
    Stopped,
    Starting,
    Running,
    Error,
}

struct Runtime {
    status: SpaceStatus,
    logs: VecDeque<String>,
    started_at: Option<DateTime<Utc>>,
    exit: Option<String>,
    kill: Option<oneshot::Sender<()>>,
}

pub struct Space {
    pub manifest: SpaceManifest,
    pub dir: PathBuf,
    pub readme: Option<String>,
    rt: Arc<Mutex<Runtime>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpaceView {
    #[serde(flatten)]
    pub meta: SpaceMeta,
    pub status: SpaceStatus,
    pub has_app: bool,
    pub agent_id: Option<String>,
    pub port: Option<u16>,
    pub app_url: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub exit: Option<String>,
    pub readme: Option<String>,
    pub dir: String,
}

#[derive(Default)]
pub struct SpaceManager {
    dir: PathBuf,
    spaces: RwLock<BTreeMap<String, Arc<Space>>>,
}

impl SpaceManager {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, spaces: RwLock::new(BTreeMap::new()) }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// (Re)scan the spaces directory. Running spaces keep their runtime.
    pub async fn scan(&self) -> Result<Vec<String>> {
        let mut errors = Vec::new();
        let mut found = BTreeMap::new();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let p = e.path();
                let mf = p.join("space.toml");
                if !mf.is_file() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_string();
                match std::fs::read_to_string(&mf).map_err(anyhow::Error::from).and_then(|t| SpaceManifest::parse(&t, &name)) {
                    Ok(m) => {
                        let readme = std::fs::read_to_string(p.join("README.md")).ok();
                        found.insert(m.space.id.clone(), (m, p, readme));
                    }
                    Err(err) => errors.push(format!("{}: {err:#}", mf.display())),
                }
            }
        }
        let mut map = self.spaces.write().await;
        let mut next = BTreeMap::new();
        for (id, (manifest, dir, readme)) in found {
            let rt = match map.remove(&id) {
                Some(old) => old.rt.clone(),
                None => Arc::new(Mutex::new(Runtime {
                    status: if manifest.app.is_some() { SpaceStatus::Stopped } else { SpaceStatus::Static },
                    logs: VecDeque::new(),
                    started_at: None,
                    exit: None,
                    kill: None,
                })),
            };
            next.insert(id, Arc::new(Space { manifest, dir, readme, rt }));
        }
        // spaces whose folder disappeared: stop them
        for (_, old) in std::mem::take(&mut *map) {
            if let Some(k) = old.rt.lock().await.kill.take() {
                let _ = k.send(());
            }
        }
        *map = next;
        Ok(errors)
    }

    pub async fn get(&self, id: &str) -> Option<Arc<Space>> {
        self.spaces.read().await.get(id).cloned()
    }

    pub async fn all(&self) -> Vec<Arc<Space>> {
        self.spaces.read().await.values().cloned().collect()
    }

    pub async fn view(&self, s: &Space) -> SpaceView {
        let rt = s.rt.lock().await;
        let port = s.manifest.app.as_ref().and_then(|a| a.port);
        SpaceView {
            meta: s.manifest.space.clone(),
            status: rt.status,
            has_app: s.manifest.app.is_some(),
            agent_id: s.manifest.agent.as_ref().map(|t| {
                t.get("id").and_then(|v| v.as_str()).unwrap_or(&s.manifest.space.id).to_string()
            }),
            port,
            app_url: port.map(|_| format!("/spaces/{}/app/", s.manifest.space.id)),
            started_at: rt.started_at,
            exit: rt.exit.clone(),
            readme: s.readme.clone(),
            dir: s.dir.display().to_string(),
        }
    }

    pub async fn list(&self) -> Vec<SpaceView> {
        let mut out = Vec::new();
        for s in self.all().await {
            out.push(self.view(&s).await);
        }
        out.sort_by(|a, b| b.meta.pinned.cmp(&a.meta.pinned).then(a.meta.id.cmp(&b.meta.id)));
        out
    }

    pub async fn logs(&self, id: &str, last: usize) -> Result<Vec<String>> {
        let s = self.get(id).await.ok_or_else(|| anyhow!("unknown space '{id}'"))?;
        let rt = s.rt.lock().await;
        let skip = rt.logs.len().saturating_sub(last);
        Ok(rt.logs.iter().skip(skip).cloned().collect())
    }

    pub async fn start(&self, id: &str) -> Result<SpaceStatus> {
        let s = self.get(id).await.ok_or_else(|| anyhow!("unknown space '{id}'"))?;
        let app = s.manifest.app.clone().ok_or_else(|| anyhow!("space '{id}' has no [app] to run"))?;
        let mut rt = s.rt.lock().await;
        if matches!(rt.status, SpaceStatus::Running | SpaceStatus::Starting) {
            return Ok(rt.status);
        }
        let mut cmd = Command::new(crate::agents::process::resolve_program(&app.command));
        cmd.args(&app.args)
            .envs(&app.env)
            .current_dir(&s.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(p) = app.port {
            cmd.env("PORT", p.to_string());
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                rt.status = SpaceStatus::Error;
                rt.exit = Some(format!("spawn failed: {e}"));
                push_log(&mut rt.logs, format!("[hub] failed to start '{}': {e}", app.command));
                return Err(anyhow!("starting space '{id}': {e}"));
            }
        };
        rt.status = if app.port.is_some() { SpaceStatus::Starting } else { SpaceStatus::Running };
        rt.started_at = Some(Utc::now());
        rt.exit = None;
        rt.logs.clear();
        push_log(&mut rt.logs, format!("[hub] started: {} {}", app.command, app.args.join(" ")));
        let (ktx, krx) = oneshot::channel();
        rt.kill = Some(ktx);

        for (stream, tag) in [
            (child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), "out"),
            (child.stderr.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), "err"),
        ] {
            if let Some(st) = stream {
                let rt2 = s.rt.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(st).lines();
                    while let Ok(Some(l)) = lines.next_line().await {
                        let line = if tag == "err" { format!("[stderr] {l}") } else { l };
                        push_log(&mut rt2.lock().await.logs, line);
                    }
                });
            }
        }
        // supervisor: wait for exit or kill request
        let rt2 = s.rt.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                r = child.wait() => r.map(|st| st.code()),
                _ = krx => { let _ = child.kill().await; Ok(None) }
            };
            let mut rt = rt2.lock().await;
            rt.kill = None;
            match result {
                Ok(Some(0)) | Ok(None) => {
                    rt.status = SpaceStatus::Stopped;
                    rt.exit = Some("stopped".into());
                }
                Ok(Some(c)) => {
                    rt.status = SpaceStatus::Error;
                    rt.exit = Some(format!("exited with code {c}"));
                }
                Err(e) => {
                    rt.status = SpaceStatus::Error;
                    rt.exit = Some(e.to_string());
                }
            }
            let msg = format!("[hub] {}", rt.exit.clone().unwrap_or_default());
            push_log(&mut rt.logs, msg);
        });
        // readiness probe
        if let Some(port) = app.port {
            let rt2 = s.rt.clone();
            tokio::spawn(async move {
                for _ in 0..240 {
                    if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                        let mut rt = rt2.lock().await;
                        if rt.status == SpaceStatus::Starting {
                            rt.status = SpaceStatus::Running;
                            push_log(&mut rt.logs, format!("[hub] listening on :{port}"));
                        }
                        return;
                    }
                    if rt2.lock().await.status != SpaceStatus::Starting {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            });
        }
        Ok(rt.status)
    }

    pub async fn stop(&self, id: &str) -> Result<()> {
        let s = self.get(id).await.ok_or_else(|| anyhow!("unknown space '{id}'"))?;
        let k = s.rt.lock().await.kill.take();
        if let Some(k) = k {
            let _ = k.send(());
            for _ in 0..50 {
                if !matches!(s.rt.lock().await.status, SpaceStatus::Running | SpaceStatus::Starting) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        Ok(())
    }

    pub async fn port_of(&self, id: &str) -> Option<u16> {
        self.get(id).await?.manifest.app.as_ref()?.port
    }

    pub async fn stop_all(&self) {
        for s in self.all().await {
            if let Some(k) = s.rt.lock().await.kill.take() {
                let _ = k.send(());
            }
        }
    }
}

fn push_log(logs: &mut VecDeque<String>, line: String) {
    if logs.len() >= LOG_CAP {
        logs.pop_front();
    }
    logs.push_back(format!("{} {}", Utc::now().format("%H:%M:%S"), line));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_space(root: &Path, id: &str, toml: &str) {
        let d = root.join(id);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("space.toml"), toml).unwrap();
        std::fs::write(d.join("README.md"), format!("# {id}")).unwrap();
    }

    #[tokio::test]
    async fn scans_and_runs_app_space() {
        let root = tempfile::tempdir().unwrap();
        write_space(
            root.path(),
            "ticker",
            "[space]\ntitle='Ticker'\nemoji='⏱️'\n[app]\ncommand='sh'\nargs=['-c','echo hello; sleep 30']\n",
        );
        write_space(root.path(), "bot", "[space]\n[agent]\nkind='process'\ncommand='cat'\n");
        let m = SpaceManager::new(root.path().to_path_buf());
        assert!(m.scan().await.unwrap().is_empty());
        let list = m.list().await;
        assert_eq!(list.len(), 2);
        let bot = list.iter().find(|s| s.meta.id == "bot").unwrap();
        assert_eq!(bot.status, SpaceStatus::Static);
        assert_eq!(bot.agent_id.as_deref(), Some("bot"));
        let cfg = m.get("bot").await.unwrap().manifest.agent_config(root.path()).unwrap().unwrap();
        assert_eq!(cfg.name.as_deref(), Some("bot"));

        assert_eq!(m.start("ticker").await.unwrap(), SpaceStatus::Running);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(m.logs("ticker", 10).await.unwrap().iter().any(|l| l.ends_with("hello")));
        m.stop("ticker").await.unwrap();
        let v = m.view(&m.get("ticker").await.unwrap()).await;
        assert_eq!(v.status, SpaceStatus::Stopped);
    }
}

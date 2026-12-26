//! The hub: one place that owns the agent registry, Spaces, the Sentie
//! orchestrator, the ECC harness and the task log. The web console, the MCP
//! server (for Kiro) and the Teams webhook are all thin layers over it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::sync::RwLock;

use crate::agents::persona::PersonaAgent;
use crate::agents::{build_agent, Agent, AgentInfo, AgentRegistry, AgentRequest, AgentResponse, Health};
use crate::config::{AgentConfig, AgentKind, HubConfig};
use crate::harness::ecc::{EccCatalog, EccKind};
use crate::harness::{debug, eval, kiro_export, review};
use crate::integrations::teams;
use crate::mcp::server::McpHost;
use crate::orchestrator::planner::{self, Plan};
use crate::orchestrator::sentie::SentieRuntime;
use crate::orchestrator::{self, SharedTask, TaskRecord};
use crate::spaces::SpaceManager;

const TASK_HISTORY: usize = 200;

/// Sentie exposed as a regular agent (general Q&A, ECC persona backend).
struct SentieAgent {
    rt: Arc<SentieRuntime>,
    info: AgentInfo,
}

#[async_trait]
impl Agent for SentieAgent {
    fn info(&self) -> AgentInfo {
        self.info.clone()
    }
    async fn health(&self) -> Health {
        let s = self.rt.status().await;
        if s.reachable {
            Health::up(format!("serving at {}", s.endpoint))
        } else if s.model_present && s.server_bin_found {
            Health::unknown("model present; llama-server starts on first use")
        } else if !s.model_present {
            Health::down(format!("GGUF not found at {}", s.model_path))
        } else {
            Health::down(format!("'{}' not on PATH", s.server_bin))
        }
    }
    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        let out = self.rt.chat(req.system.as_deref(), &req.full_prompt()).await?;
        Ok(AgentResponse { agent_id: self.info.id.clone(), output: out, elapsed_ms: start.elapsed().as_millis(), raw: None, usage: None })
    }
    async fn shutdown(&self) {}
}

/// Built-in agents: Kiro and Microsoft 365 Copilot (Teams). Config entries with
/// the same id override them.
/// Sign-in settings an agent can get from the Connections page (they win over
/// kspaces.toml so the user can sign in without editing files).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct AgentSettings {
    /// Kiro Enterprise: IAM Identity Center start URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiro_start_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiro_region: Option<String>,
    /// Copilot: `teams`, `browser` or `graph`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

pub fn builtin_agents() -> Vec<AgentConfig> {
    let mut kiro = AgentConfig::new("kiro", AgentKind::KiroCli);
    kiro.name = Some("Kiro".into());
    kiro.description = Some("Kiro agentic IDE via kiro-cli: spec-driven coding, refactors, tests; uses the MCP servers configured in Kiro.".into());
    kiro.capabilities = vec!["code".into(), "spec".into(), "test".into(), "debug".into(), "tools".into()];
    kiro.tags = vec!["ide".into(), "aws".into()];
    kiro.cost = Some(2.0);

    let mut copilot = AgentConfig::new("copilot-teams", AgentKind::CopilotTeams);
    copilot.name = Some("Microsoft 365 Copilot (Teams)".into());
    copilot.description = Some("Copilot in Microsoft Teams via Microsoft Graph: meetings, chats, email, SharePoint/OneDrive files, org knowledge.".into());
    copilot.capabilities = vec!["teams".into(), "docs".into(), "research".into()];
    copilot.tags = vec!["microsoft".into(), "m365".into()];
    copilot.cost = Some(2.0);
    vec![kiro, copilot]
}

fn persona_capabilities(name: &str) -> Vec<String> {
    let v: &[&str] = match name {
        "code-reviewer" => &["review"],
        "security-reviewer" => &["security", "review"],
        "build-error-resolver" => &["debug"],
        "planner" => &["spec"],
        "agent-evaluator" => &["eval"],
        "harness-optimizer" => &["eval", "tools"],
        n if n.ends_with("-reviewer") => &["review"],
        n if n.ends_with("-build-resolver") || n.ends_with("-resolver") => &["debug"],
        _ => &["general"],
    };
    v.iter().map(|s| s.to_string()).collect()
}

#[derive(Debug, Default, Deserialize)]
pub struct ReviewParams {
    pub path: Option<String>,
    pub base: Option<String>,
    pub diff: Option<String>,
    pub llm: Option<bool>,
    pub backend: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DebugParams {
    pub command: String,
    pub path: Option<String>,
    pub llm: Option<bool>,
    pub backend: Option<String>,
    pub timeout_secs: Option<u64>,
}

pub struct Hub {
    pub cfg: HubConfig,
    pub registry: Arc<AgentRegistry>,
    pub spaces: Arc<SpaceManager>,
    pub sentie: Arc<SentieRuntime>,
    ecc: RwLock<Arc<EccCatalog>>,
    tasks: RwLock<Vec<SharedTask>>,
    http: reqwest::Client,
    data_dir: PathBuf,
    warnings: RwLock<Vec<String>>,
    pub usage: Arc<crate::usage::UsageTracker>,
    /// agent id → (checked at, is down, detail); avoids re-probing on every plan.
    health_cache: tokio::sync::Mutex<std::collections::HashMap<String, (Instant, bool, String)>>,
    /// Sign-in commands started from the Connections page.
    pub logins: crate::connections::LoginManager,
    /// agent id → enabled, set from the Connections page (overrides the config).
    overrides: RwLock<BTreeMap<String, bool>>,
    /// agent id → sign-in settings saved from the Connections page.
    settings: std::sync::RwLock<BTreeMap<String, AgentSettings>>,
    /// Agents that operate a browser (computer use).
    pub autopilot: Arc<crate::autopilot::Autopilot>,
}

fn data_dir_settings(cfg: &HubConfig) -> PathBuf {
    cfg.resolve(&cfg.server.data_dir).join("agent_settings.json")
}

impl Hub {
    pub async fn new(cfg: HubConfig) -> Result<Arc<Self>> {
        let data_dir = cfg.resolve(&cfg.server.data_dir);
        let spaces_dir = cfg.resolve(&cfg.server.spaces_dir);
        let model = cfg.resolve(&cfg.orchestrator.model_path);
        let ecc_root = cfg.harness.ecc_path.as_ref().map(|p| cfg.resolve(p));
        let ecc = EccCatalog::load(ecc_root.as_deref()).context("loading ECC harness")?;
        if let Err(e) = crate::secrets::init_once(&data_dir) {
            tracing::warn!("secret store: {e:#}");
        }
        let overrides: BTreeMap<String, bool> = std::fs::read_to_string(data_dir.join("agent_overrides.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let registry = AgentRegistry::new();
        let autopilot = crate::autopilot::Autopilot::new(cfg.autopilot.clone(), &data_dir, registry.clone());
        let hub = Arc::new(Self {
            sentie: Arc::new(SentieRuntime::new(cfg.orchestrator.clone(), model)),
            spaces: Arc::new(SpaceManager::new(spaces_dir)),
            registry,
            autopilot,
            ecc: RwLock::new(Arc::new(ecc)),
            tasks: RwLock::new(Vec::new()),
            http: reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?,
            usage: crate::usage::UsageTracker::new(
                data_dir.join("usage.jsonl"),
                cfg.agents.iter().filter_map(|a| a.budget.clone().map(|b| (a.id.clone(), b))).collect(),
                cfg.agents.iter().filter_map(|a| a.quota_command.clone().map(|q| (a.id.clone(), q))).collect(),
            ),
            data_dir,
            warnings: RwLock::new(Vec::new()),
            health_cache: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            logins: Default::default(),
            overrides: RwLock::new(overrides),
            settings: std::sync::RwLock::new(
                std::fs::read_to_string(data_dir_settings(&cfg)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
            ),
            cfg,
        });
        hub.reload().await?;
        Ok(hub)
    }

    pub async fn ecc(&self) -> Arc<EccCatalog> {
        self.ecc.read().await.clone()
    }

    pub async fn warnings(&self) -> Vec<String> {
        self.warnings.read().await.clone()
    }

    /// Rescan Spaces and rebuild the registry.
    pub async fn reload(&self) -> Result<Vec<String>> {
        let mut warnings = self.spaces.scan().await?;
        let ecc = self.ecc().await;
        let weak = Arc::downgrade(&self.registry);
        let mut agents: Vec<Arc<dyn Agent>> = Vec::new();

        // 1. Sentie
        if self.cfg.orchestrator.enabled {
            agents.push(Arc::new(SentieAgent {
                rt: self.sentie.clone(),
                info: AgentInfo {
                    id: "sentie".into(),
                    name: "Sentie 1.0 3B (orchestrator)".into(),
                    kind: "gguf".into(),
                    description: "Local GGUF model (llama.cpp) that plans, routes and synthesizes work across agents.".into(),
                    emoji: "🧭".into(),
                    capabilities: vec!["general".into(), "plan".into()],
                    tags: vec!["local".into(), "gguf".into()],
                    cost: 0.1,
                    mcp: false,
                    source: "builtin".into(),
                },
            }));
        }
        // 2. built-ins + config agents (config overrides built-ins)
        let mut decls: Vec<(AgentConfig, String)> = Vec::new();
        let configured: BTreeSet<&str> = self.cfg.agents.iter().map(|a| a.id.as_str()).collect();
        for b in builtin_agents() {
            if !configured.contains(b.id.as_str()) {
                decls.push((b, "builtin".into()));
            }
        }
        for a in &self.cfg.agents {
            decls.push((a.clone(), "config".into()));
        }
        // 3. Spaces
        for s in self.spaces.all().await {
            match s.manifest.agent_config(&s.dir) {
                Ok(Some(c)) => decls.push((c, format!("space:{}", s.manifest.space.id))),
                Ok(None) => {}
                Err(e) => warnings.push(format!("{e:#}")),
            }
        }
        for (c, _) in decls.iter_mut() {
            self.apply_settings(c);
        }
        let overrides = self.overrides.read().await.clone();
        for (c, source) in decls.iter().filter(|(c, _)| overrides.get(&c.id).copied().unwrap_or(c.enabled)) {
            match build_agent(c, source, weak.clone(), ecc.clone()) {
                Ok(a) => agents.push(a),
                Err(e) => warnings.push(format!("agent '{}': {e:#}", c.id)),
            }
        }
        // 4. ECC personas
        for name in &self.cfg.harness.personas {
            let Some(item) = ecc.agent(name) else {
                warnings.push(format!("ECC persona '{name}' not in catalog"));
                continue;
            };
            let id = format!("ecc-{name}");
            if agents.iter().any(|a| a.info().id == id) {
                continue;
            }
            let info = AgentInfo {
                id: id.clone(),
                name: format!("ECC {name}"),
                kind: "persona".into(),
                description: item.description.clone(),
                emoji: "🎭".into(),
                capabilities: persona_capabilities(name),
                tags: vec!["ecc".into(), "harness".into()],
                cost: 0.5,
                mcp: false,
                source: "ecc".into(),
            };
            agents.push(Arc::new(PersonaAgent::new(info, self.cfg.harness.default_backend.clone(), ecc.body(item)?, weak.clone())));
        }

        let new_ids: BTreeSet<String> = agents.iter().map(|a| a.info().id).collect();
        for old in self.registry.list().await {
            if !new_ids.contains(&old.id) {
                self.registry.remove(&old.id).await;
            }
        }
        for a in agents {
            self.registry.insert(crate::usage::Metered::wrap(a, self.usage.clone())).await;
        }
        // Personas whose backend is down fall back to these agents, in order.
        let mut fb: Vec<String> = vec![self.cfg.harness.default_backend.clone()];
        for id in self.cfg.orchestrator.fallback_planner.as_deref().unwrap_or("").split(',').map(str::trim) {
            if !id.is_empty() && !fb.iter().any(|x| x == id) {
                fb.push(id.to_string());
            }
        }
        self.registry.set_fallback_backends(fb).await;
        self.health_cache.lock().await.clear();
        for w in &warnings {
            tracing::warn!("{w}");
        }
        *self.warnings.write().await = warnings.clone();
        Ok(warnings)
    }

    /// Autostart Spaces flagged `autostart = true`.
    pub async fn autostart_spaces(&self) {
        for s in self.spaces.all().await {
            if s.manifest.app.as_ref().is_some_and(|a| a.autostart) {
                if let Err(e) = self.spaces.start(&s.manifest.space.id).await {
                    tracing::warn!("autostart {}: {e:#}", s.manifest.space.id);
                }
            }
        }
    }

    fn sentie_opt(&self) -> Option<&SentieRuntime> {
        self.cfg.orchestrator.enabled.then_some(self.sentie.as_ref())
    }

    /// Agents eligible for planning (Sentie itself only as a last resort).
    async fn routable_agents(&self, only: Option<&[String]>) -> Vec<AgentInfo> {
        let all = self.registry.list().await;
        let mut v: Vec<AgentInfo> = match only {
            Some(ids) if !ids.is_empty() => all.into_iter().filter(|a| ids.contains(&a.id)).collect(),
            _ => all,
        };
        if v.len() > 1 {
            v.retain(|a| a.id != "sentie");
        }
        // Skip agents that used up their budget or hit a provider limit,
        // and agents whose health check says they are down.
        let ids: Vec<String> = v.iter().map(|a| a.id.clone()).collect();
        let mut out = self.usage.exhausted(&ids);
        for (id, why) in self.down_agents(&ids).await {
            out.entry(id).or_insert(why);
        }
        if !out.is_empty() && out.len() < v.len() {
            for (id, why) in &out {
                tracing::info!("routing skips {id}: {why}");
            }
            v.retain(|a| !out.contains_key(&a.id));
        }
        v
    }

    /// Agents among `ids` whose health is Down (checked in parallel, cached 60 s).
    pub async fn down_agents(&self, ids: &[String]) -> BTreeMap<String, String> {
        const TTL: Duration = Duration::from_secs(60);
        let now = Instant::now();
        let mut cache = self.health_cache.lock().await;
        let mut set = tokio::task::JoinSet::new();
        for id in ids {
            if cache.get(id).is_some_and(|(t, _, _)| now.duration_since(*t) < TTL) {
                continue;
            }
            if let Some(a) = self.registry.get(id).await {
                let id = id.clone();
                set.spawn(async move {
                    match tokio::time::timeout(Duration::from_secs(5), a.health()).await {
                        Ok(h) => (id, h.state == crate::agents::HealthState::Down, h.detail),
                        Err(_) => (id, false, "health check timed out".to_string()),
                    }
                });
            }
        }
        while let Some(Ok((id, down, detail))) = set.join_next().await {
            cache.insert(id, (now, down, detail));
        }
        ids.iter()
            .filter_map(|id| cache.get(id).filter(|(_, down, _)| *down).map(|(_, _, d)| (id.clone(), format!("down: {d}"))))
            .collect()
    }

    /// Usage, budgets and rate limits of every registered agent.
    pub async fn usage_report(&self) -> Vec<crate::usage::AgentUsage> {
        let ids: Vec<String> = self.registry.list().await.into_iter().map(|a| a.id).collect();
        self.usage.report(&ids)
    }

    pub async fn plan(&self, task: &str, only: Option<&[String]>) -> Plan {
        let agents = self.routable_agents(only).await;
        let max = self.cfg.orchestrator.max_subtasks;
        let mut p = planner::plan(task, &agents, self.sentie_opt(), max).await;
        if p.planner == "heuristic" {
            for fb in self.fallback_planners().await {
                match planner::plan_with_agent(task, &agents, fb.as_ref(), max).await {
                    Ok(mut ap) => {
                        ap.fallback_reason = p.fallback_reason.take();
                        return ap;
                    }
                    Err(e) => p.fallback_reason = Some(format!("{}; {e}", p.fallback_reason.unwrap_or_default())),
                }
            }
        }
        p
    }

    /// LLM agents (in order) used for planning/synthesis when Sentie is unreachable.
    pub async fn fallback_planners(&self) -> Vec<Arc<dyn crate::agents::Agent>> {
        let ids = self.cfg.orchestrator.fallback_planner.as_deref().unwrap_or("");
        let mut v = Vec::new();
        let wanted: Vec<String> = ids.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
        let out = self.usage.exhausted(&wanted);
        for id in wanted.iter().filter(|id| !out.contains_key(*id)) {
            if let Some(a) = self.registry.get(id).await {
                v.push(a);
            }
        }
        v
    }

    /// Plan + execute + synthesize. Returns immediately unless `wait`.
    pub async fn submit(self: &Arc<Self>, task: &str, source: &str, only: Option<Vec<String>>, wait: bool, notify_teams: bool) -> SharedTask {
        self.submit_with(task, source, only, wait, notify_teams, orchestrator::RunMode::Auto).await
    }

    /// Like `submit`, with a run mode: `ApprovePlan` / `Step` wait for the user
    /// (so `wait` only returns once the user has approved and the task finished).
    pub async fn submit_with(
        self: &Arc<Self>,
        task: &str,
        source: &str,
        only: Option<Vec<String>>,
        wait: bool,
        notify_teams: bool,
        mode: orchestrator::RunMode,
    ) -> SharedTask {
        let rec: SharedTask = Arc::new(RwLock::new(TaskRecord::new(task, source)));
        {
            let mut r = rec.write().await;
            r.mode = mode;
            r.notify_teams = notify_teams;
        }
        {
            let mut t = self.tasks.write().await;
            t.push(rec.clone());
            let excess = t.len().saturating_sub(TASK_HISTORY);
            t.drain(..excess);
        }
        let hub = self.clone();
        let rec2 = rec.clone();
        let task = task.to_string();
        let job = async move {
            let plan = hub.plan(&task, only.as_deref()).await;
            {
                let mut r = rec2.write().await;
                if r.status == orchestrator::TaskStatus::Cancelled {
                    r.finished_at = Some(chrono::Utc::now());
                    return;
                }
                if plan.subtasks.is_empty() {
                    r.status = orchestrator::TaskStatus::Failed;
                    r.answer = Some("No agents available to run this task.".into());
                    r.plan = Some(plan);
                    r.finished_at = Some(chrono::Utc::now());
                    drop(r);
                    hub.persist(&rec2).await;
                    return;
                }
                let summary = plan
                    .subtasks
                    .iter()
                    .map(|s| {
                        format!(
                            "{} → {}{}: {}",
                            s.id,
                            s.agent,
                            s.review_by.as_deref().map(|x| format!(" (review: {x})")).unwrap_or_default(),
                            s.title
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let by = plan.planner.clone();
                r.say(&by, None, None, "plan", &format!("{}\n{summary}", plan.rationale));
                r.set_plan(plan);
                r.status = if r.mode == orchestrator::RunMode::Auto {
                    orchestrator::TaskStatus::Running
                } else {
                    orchestrator::TaskStatus::AwaitingApproval
                };
            }
            hub.run_task(rec2).await;
        };
        if wait {
            job.await;
        } else {
            tokio::spawn(job);
        }
        rec
    }

    /// Drive a task until it needs nothing more, then synthesize, persist and
    /// notify. Safe to call again after the user re-opens work: only one runner
    /// per task is active.
    async fn run_task(self: &Arc<Self>, rec: SharedTask) {
        use std::sync::atomic::Ordering;
        let control = rec.read().await.control.clone();
        if control.running.swap(true, Ordering::SeqCst) {
            control.notify.notify_one();
            return;
        }
        loop {
            let wd = Some(self.cfg.base_dir.clone());
            orchestrator::drive(self.registry.clone(), rec.clone(), self.cfg.orchestrator.max_parallel, wd).await;
            let sentie = if self.cfg.orchestrator.synthesize { self.sentie_opt() } else { None };
            let fb = if self.cfg.orchestrator.synthesize { self.fallback_planners().await } else { Vec::new() };
            orchestrator::synthesize(&rec, sentie, fb).await;
            let finished = rec.read().await.status.is_finished();
            if finished {
                self.persist(&rec).await;
                let notify = rec.read().await.notify_teams;
                if notify {
                    self.notify_teams_task(&rec).await;
                }
            }
            control.running.store(false, Ordering::SeqCst);
            // the user may have re-opened a step while we were finishing
            let more = {
                let r = rec.read().await;
                !r.status.is_finished() && r.steps.values().any(|s| !s.status.is_terminal())
            };
            if !more || control.running.swap(true, Ordering::SeqCst) {
                break;
            }
        }
    }

    async fn notify_teams_task(&self, rec: &SharedTask) {
        let r = rec.read().await.clone();
        let facts = [
            ("Status", format!("{:?}", r.status)),
            ("Planner", r.plan.as_ref().map(|p| p.planner.clone()).unwrap_or_default()),
            ("Agents", r.steps.values().map(|s| s.agent.clone()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")),
        ];
        let title = format!("OrchestraAI · {}", r.task.chars().take(80).collect::<String>());
        if let Err(e) = self.teams_notify_card(&title, r.answer.as_deref().unwrap_or(""), &facts).await {
            tracing::warn!("Teams notify failed: {e:#}");
        }
    }

    /// Apply a user action (approve, pause, edit a step, retry, …) and make
    /// sure the executor picks it up. Returns the updated task.
    pub async fn control(self: &Arc<Self>, id: &str, action: orchestrator::Action) -> Result<TaskRecord> {
        let mut found = None;
        for t in self.tasks.read().await.iter() {
            if t.read().await.id.to_string() == id {
                found = Some(t.clone());
                break;
            }
        }
        let rec = found.ok_or_else(|| anyhow::anyhow!("unknown task '{id}' (only tasks of this server session can be changed)"))?;
        let known: BTreeSet<String> = self.registry.list().await.into_iter().map(|a| a.id).collect();
        let needs_runner = {
            let mut r = rec.write().await;
            if r.status == orchestrator::TaskStatus::Planning && !matches!(action, orchestrator::Action::Cancel | orchestrator::Action::Message { .. } | orchestrator::Action::SetMode { .. }) {
                anyhow::bail!("the plan is still being made");
            }
            orchestrator::apply(&mut r, action, &known).map_err(|e| anyhow::anyhow!(e))?;
            r.wake();
            !r.status.is_finished() || r.status == orchestrator::TaskStatus::Cancelled
        };
        if needs_runner && rec.read().await.status != orchestrator::TaskStatus::Planning {
            let hub = self.clone();
            let rec2 = rec.clone();
            tokio::spawn(async move { hub.run_task(rec2).await });
        }
        let out = rec.read().await.clone();
        Ok(out)
    }

    /// Agent declarations from the config and built-ins (config wins).
    fn declared_agents(&self) -> Vec<AgentConfig> {
        let configured: BTreeSet<&str> = self.cfg.agents.iter().map(|a| a.id.as_str()).collect();
        let mut v: Vec<AgentConfig> = builtin_agents().into_iter().filter(|b| !configured.contains(b.id.as_str())).collect();
        v.extend(self.cfg.agents.iter().cloned());
        for c in v.iter_mut() {
            self.apply_settings(c);
        }
        v
    }

    /// Saved sign-in settings, and the data-dir browser profile for Copilot.
    fn apply_settings(&self, c: &mut AgentConfig) {
        if let Some(s) = self.settings.read().unwrap().get(&c.id) {
            if s.kiro_start_url.is_some() {
                c.kiro_start_url = s.kiro_start_url.clone().filter(|v| !v.trim().is_empty());
            }
            if s.kiro_region.is_some() {
                c.kiro_region = s.kiro_region.clone().filter(|v| !v.trim().is_empty());
            }
            if s.mode.is_some() {
                c.mode = s.mode.clone().filter(|v| !v.trim().is_empty());
            }
        }
        if c.kind == crate::config::AgentKind::CopilotTeams && c.profile_dir.is_none() {
            c.profile_dir = Some(self.data_dir.join("copilot").join(&c.id).join("profile"));
        }
    }

    /// Save sign-in settings from the Connections page and rebuild the agents.
    pub async fn set_settings(&self, id: &str, s: AgentSettings) -> Result<Vec<String>> {
        let c = self.declared(id)?;
        if let Some(u) = s.kiro_start_url.as_deref().filter(|u| !u.trim().is_empty()) {
            anyhow::ensure!(c.kind == crate::config::AgentKind::KiroCli, "start URL is for Kiro agents");
            anyhow::ensure!(u.trim().starts_with("https://"), "the start URL must start with https:// (e.g. https://d-xxxxxxxxxx.awsapps.com/start)");
        }
        if let Some(r) = s.kiro_region.as_deref().filter(|r| !r.trim().is_empty()) {
            anyhow::ensure!(r.trim().chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-'), "region looks wrong (e.g. us-east-1)");
        }
        if let Some(m) = s.mode.as_deref().filter(|m| !m.is_empty()) {
            anyhow::ensure!(["browser", "teams", "graph"].contains(&m), "mode is teams, browser or graph");
        }
        let body = {
            let mut all = self.settings.write().unwrap();
            all.insert(id.to_string(), s);
            serde_json::to_string_pretty(&*all)?
        };
        tokio::fs::create_dir_all(&self.data_dir).await?;
        tokio::fs::write(self.data_dir.join("agent_settings.json"), body).await?;
        self.health_cache.lock().await.remove(id);
        self.reload().await
    }

    fn declared(&self, id: &str) -> Result<AgentConfig> {
        self.declared_agents().into_iter().find(|a| a.id == id).ok_or_else(|| anyhow!("unknown agent '{id}'"))
    }

    /// Every provider connection: how it signs in, whether it is enabled and
    /// healthy, and whether an API key is set (never the key itself).
    pub async fn connections(&self) -> Vec<Value> {
        use crate::connections as conn;
        let overrides = self.overrides.read().await.clone();
        let mut set = tokio::task::JoinSet::new();
        for c in self.declared_agents() {
            let agent = self.registry.get(&c.id).await;
            set.spawn(async move {
                let health = match &agent {
                    Some(a) => match tokio::time::timeout(Duration::from_secs(8), a.health()).await {
                        Ok(h) => Some(h),
                        Err(_) => Some(Health { state: crate::agents::HealthState::Unknown, detail: "health check timed out".into() }),
                    },
                    None => None,
                };
                (c, health)
            });
        }
        let mut rows = Vec::new();
        while let Some(Ok((c, health))) = set.join_next().await {
            let enabled = overrides.get(&c.id).copied().unwrap_or(c.enabled);
            let key = conn::key_name(&c);
            let login = self.logins.get(&c.id).await;
            rows.push(json!({
                "id": c.id,
                "name": c.name.clone().unwrap_or_else(|| c.id.clone()),
                "kind": c.kind,
                "enabled": enabled,
                "registered": health.is_some(),
                "auth": conn::auth_method(&c),
                "login": conn::login_spec(&c),
                "key_name": key,
                "key_source": key.as_deref().and_then(crate::secrets::source),
                "health": health,
                "login_session": login,
                "settings": {"kiro_start_url": c.kiro_start_url, "kiro_region": c.kiro_region, "mode": c.mode},
            }));
        }
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        rows
    }

    /// Enable or disable an agent from the console (persisted in the data dir).
    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<Vec<String>> {
        self.declared(id)?;
        let body = {
            let mut o = self.overrides.write().await;
            o.insert(id.to_string(), enabled);
            serde_json::to_string_pretty(&*o)?
        };
        tokio::fs::create_dir_all(&self.data_dir).await?;
        tokio::fs::write(self.data_dir.join("agent_overrides.json"), body).await?;
        self.reload().await
    }

    /// Save (or remove, with `None`) the API key of an API-key agent.
    pub async fn set_api_key(&self, id: &str, value: Option<&str>) -> Result<()> {
        let c = self.declared(id)?;
        let name = crate::connections::key_name(&c).ok_or_else(|| anyhow!("agent '{id}' does not use an API key"))?;
        crate::secrets::set(&name, value)?;
        self.health_cache.lock().await.remove(id);
        Ok(())
    }

    pub async fn start_login(&self, id: &str, terminal: bool) -> Result<Value> {
        let c = self.declared(id)?;
        if c.kind == crate::config::AgentKind::CopilotTeams && crate::agents::copilot_teams::uses_browser(&c) {
            let web = crate::agents::copilot_web::CopilotWeb::shared(&c);
            anyhow::ensure!(web.chrome().is_some(), "signing in to Copilot needs Chrome, Edge or Chromium on this computer (or set KSPACES_CHROME)");
            self.health_cache.lock().await.remove(id);
            tokio::spawn(async move {
                if let Err(e) = web.login().await {
                    tracing::warn!("copilot sign-in: {e:#}");
                }
            });
            return Ok(json!({"browser": true, "message": "A browser window opened on Copilot. Sign in with your work account (the same one as in Teams); the window closes by itself when Copilot is ready."}));
        }
        let spec = crate::connections::login_spec(&c).ok_or_else(|| anyhow!("agent '{id}' has no sign-in command (set login_command in kspaces.toml)"))?;
        self.health_cache.lock().await.remove(id);
        if terminal || spec.terminal {
            let msg = crate::connections::open_terminal(&spec.command).await?;
            return Ok(json!({"terminal": true, "message": msg, "command": spec.command}));
        }
        Ok(json!(self.logins.start(id, &spec).await?))
    }

    async fn persist(&self, rec: &SharedTask) {
        let line = match serde_json::to_string(&*rec.read().await) {
            Ok(l) => l,
            Err(_) => return,
        };
        if tokio::fs::create_dir_all(&self.data_dir).await.is_ok() {
            if let Ok(mut f) = tokio::fs::OpenOptions::new().create(true).append(true).open(self.data_dir.join("tasks.jsonl")).await {
                // tokio files write in the background: flush before dropping
                let _ = f.write_all(format!("{line}\n").as_bytes()).await;
                let _ = f.flush().await;
            }
        }
    }

    pub async fn tasks(&self) -> Vec<TaskRecord> {
        let mut out = Vec::new();
        for t in self.tasks.read().await.iter().rev() {
            out.push(t.read().await.clone());
        }
        out
    }

    pub async fn task(&self, id: &str) -> Option<TaskRecord> {
        for t in self.tasks.read().await.iter() {
            let r = t.read().await;
            if r.id.to_string() == id {
                return Some(r.clone());
            }
        }
        None
    }

    fn resolve_path(&self, p: Option<&str>) -> PathBuf {
        match p {
            Some(p) if !p.is_empty() => self.cfg.resolve(Path::new(p)),
            _ => self.cfg.base_dir.clone(),
        }
    }

    pub async fn review(&self, p: ReviewParams) -> Result<review::ReviewReport> {
        let diff = match p.diff {
            Some(d) => d,
            None => {
                if !self.cfg.harness.allow_shell {
                    bail!("harness.allow_shell is false: pass `diff` explicitly");
                }
                review::git_diff(&self.resolve_path(p.path.as_deref()), p.base.as_deref()).await?
            }
        };
        let mut report = review::ReviewReport::from_diff_excluding(&diff, &self.cfg.harness.review_exclude);
        if p.llm.unwrap_or(true) && !diff.trim().is_empty() {
            let backend = p.backend.unwrap_or_else(|| "ecc-code-reviewer".into());
            let prompt = review::llm_prompt(&diff, &report, self.cfg.harness.max_context_chars);
            let mut req = AgentRequest::text(prompt);
            // a non-persona backend still gets the ECC reviewer prompt
            if !backend.starts_with("ecc-") {
                let ecc = self.ecc().await;
                if let Some(item) = ecc.agent("code-reviewer") {
                    req.system = ecc.body(item).ok();
                }
            }
            match self.registry.invoke(&backend, req).await {
                Ok(r) => {
                    report.llm_review = Some(r.output);
                    report.llm_agent = Some(backend);
                }
                Err(e) => report.llm_error = Some(format!("{backend}: {e:#}")),
            }
        }
        Ok(report)
    }

    pub async fn debug(&self, p: DebugParams) -> Result<debug::DebugReport> {
        if !self.cfg.harness.allow_shell {
            bail!("harness.allow_shell is false");
        }
        if p.command.trim().is_empty() {
            bail!("command is required");
        }
        let dir = self.resolve_path(p.path.as_deref());
        let mut r = debug::run(&p.command, &dir, Duration::from_secs(p.timeout_secs.unwrap_or(600))).await?;
        if !r.success && p.llm.unwrap_or(true) {
            let backend = p.backend.unwrap_or_else(|| "ecc-build-error-resolver".into());
            let mut req = AgentRequest::text(debug::llm_prompt(&r, self.cfg.harness.max_context_chars));
            req.workdir = Some(dir);
            if !backend.starts_with("ecc-") {
                let ecc = self.ecc().await;
                if let Some(item) = ecc.agent("build-error-resolver") {
                    req.system = ecc.body(item).ok();
                }
            }
            match self.registry.invoke(&backend, req).await {
                Ok(o) => {
                    r.llm_analysis = Some(o.output);
                    r.llm_agent = Some(backend);
                }
                Err(e) => r.llm_error = Some(format!("{backend}: {e:#}")),
            }
        }
        Ok(r)
    }

    pub async fn eval(&self, suite: &str, agents: &[String]) -> Result<eval::EvalReport> {
        let text = if suite.contains("[[cases]]") {
            suite.to_string()
        } else {
            std::fs::read_to_string(self.cfg.resolve(Path::new(suite))).with_context(|| format!("reading suite {suite}"))?
        };
        let s = eval::load_suite(&text)?;
        if agents.is_empty() {
            bail!("name at least one agent to evaluate");
        }
        eval::run(&s, agents, &self.registry).await
    }

    pub async fn kiro_export(&self, target: &str, remote: bool) -> Result<kiro_export::ExportResult> {
        let opts = kiro_export::ExportOptions {
            target: self.resolve_path(Some(target)),
            remote_url: remote.then(|| format!("http://{}/mcp", self.cfg.server.bind)),
            binary: std::env::current_exe().unwrap_or_else(|_| "kspaces".into()),
            config: Some(self.cfg.base_dir.join("kspaces.toml")).filter(|p| p.exists()),
            personas: self.cfg.harness.personas.clone(),
            hooks: true,
        };
        kiro_export::export(&opts, &*self.ecc().await)
    }

    pub fn teams_webhook(&self) -> Option<String> {
        std::env::var(&self.cfg.teams.incoming_webhook_env).ok().filter(|s| !s.is_empty())
    }

    pub fn teams_outgoing_secret(&self) -> Option<String> {
        std::env::var(&self.cfg.teams.outgoing_secret_env).ok().filter(|s| !s.is_empty())
    }

    pub async fn teams_notify_card(&self, title: &str, text: &str, facts: &[(&str, String)]) -> Result<()> {
        let url = self.teams_webhook().ok_or_else(|| anyhow!("set {} to a Teams incoming webhook URL", self.cfg.teams.incoming_webhook_env))?;
        teams::notify(&self.http, &url, &teams::adaptive_card(title, text, facts)).await
    }

    pub async fn shutdown(&self) {
        self.autopilot.shutdown().await;
        for c in self.declared_agents() {
            if c.kind == crate::config::AgentKind::CopilotTeams && crate::agents::copilot_teams::uses_browser(&c) {
                crate::agents::copilot_web::CopilotWeb::shared(&c).shutdown().await;
            }
        }
        self.spaces.stop_all().await;
        self.registry.shutdown_all().await;
        self.sentie.stop().await;
    }

    // ---------- Assistant ----------

    /// Handle one chat message: reply, start an Autopilot run, or start an
    /// orchestrated task. Returns what the chat shows and what to follow.
    pub async fn assistant(self: &Arc<Self>, message: &str, history: &[crate::assistant::Turn]) -> Result<Value> {
        use crate::assistant::{heuristic_route, parse_route, router_prompt, Route, ROUTER_SYSTEM};
        let message = message.trim();
        anyhow::ensure!(!message.is_empty(), "say what you need");
        let mut router = None;
        // Falls back when the brain cannot route: a web task to Autopilot, anything
        // else to a plain reply — never the multi-agent planner, which needs Sentie
        // and otherwise stalls behind a single browser-driven brain.
        let fallback = |text: String| match heuristic_route(message) {
            a @ Route::Autopilot { .. } => a,
            _ => Route::Reply { text },
        };
        let route = match self.autopilot_brain(None).await {
            Ok(brain) => {
                let req = AgentRequest { prompt: router_prompt(message, history), system: Some(ROUTER_SYSTEM.into()), ..Default::default() };
                let reply = tokio::time::timeout(Duration::from_secs(240), self.registry.invoke(&brain, req)).await;
                router = Some(brain);
                match reply {
                    Ok(Ok(r)) => parse_route(&r.output).unwrap_or_else(|| {
                        // a plain-text answer is the reply itself; empty or broken
                        // JSON means the brain did not route, so fall back
                        let t = r.output.trim();
                        if !t.is_empty() && !t.starts_with('{') {
                            Route::Reply { text: t.to_string() }
                        } else {
                            fallback("Bộ não không trả về nội dung.".to_string())
                        }
                    }),
                    // surface the real reason so sign-in/automation faults are visible
                    Ok(Err(e)) => fallback(format!("{e:#}")),
                    Err(_) => fallback("Phản hồi quá lâu (quá 240 giây).".to_string()),
                }
            }
            Err(_) => fallback("Chưa đăng nhập Copilot. Vào Connections → Copilot → Sign in.".to_string()),
        };
        Ok(match route {
            Route::Reply { text } => json!({"mode": "reply", "text": text, "router": router}),
            Route::Autopilot { task, start_url, say } => {
                let start_url = start_url.filter(|u| crate::autopilot::domain_allowed(u, &self.cfg.autopilot.allowed_domains));
                let run = self.autopilot_start(crate::autopilot::StartRun { task: task.clone(), start_url, ..Default::default() }).await?;
                let id = run.read().await.id;
                json!({"mode": "autopilot", "text": say.unwrap_or_else(|| format!("Đang làm trong trình duyệt: {task}")), "run_id": id, "task": task, "router": router})
            }
            Route::Orchestrate { task, say } => {
                let rec = self.submit(&task, "assistant", None, false, false).await;
                let id = rec.read().await.id.to_string();
                json!({"mode": "orchestrate", "text": say.unwrap_or_else(|| format!("Handing this to the agents: {task}")), "task_id": id, "task": task, "router": router})
            }
        })
    }

    pub async fn autopilot_brain(&self, wanted: Option<&str>) -> Result<String> {
        if let Some(b) = wanted.filter(|b| !b.trim().is_empty()).or(self.cfg.autopilot.brain.as_deref()) {
            return Ok(b.trim().to_string());
        }
        let ids: Vec<String> = self.cfg.orchestrator.fallback_planner.as_deref().unwrap_or("").split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
        let down = self.down_agents(&ids).await;
        let out = self.usage.exhausted(&ids);
        for id in &ids {
            if self.registry.get(id).await.is_some() && !down.contains_key(id) && !out.contains_key(id) {
                return Ok(id.clone());
            }
        }
        bail!("no brain agent: set autopilot.brain (e.g. \"copilot-teams\", \"kiro\" or \"claude-cli\") or pass brain")
    }

    pub async fn autopilot_start(&self, opts: crate::autopilot::StartRun) -> Result<crate::autopilot::SharedRun> {
        let brain = self.autopilot_brain(opts.brain.as_deref()).await?;
        self.autopilot.start(opts, brain).await
    }

    /// Run a saved recipe with parameters.
    pub async fn autopilot_recipe(&self, name: &str, params: &BTreeMap<String, String>, brain: Option<String>) -> Result<crate::autopilot::SharedRun> {
        let r = self.autopilot.recipe(name).ok_or_else(|| anyhow!("unknown recipe '{name}'"))?;
        let task = crate::autopilot::render_recipe(&r, params)?;
        let opts = crate::autopilot::StartRun { task, brain: brain.or(r.brain.clone()), start_url: r.start_url.clone(), max_steps: r.max_steps, recipe: Some(r.name.clone()) };
        self.autopilot_start(opts).await
    }

    /// Post a run's approval requests, questions and result to Teams.
    pub fn autopilot_follow_in_teams(self: &Arc<Self>, run: crate::autopilot::SharedRun) {
        let hub = self.clone();
        tokio::spawn(async move {
            use crate::autopilot::RunStatus;
            let mut last = RunStatus::Starting;
            loop {
                let r = run.read().await.clone();
                if r.status != last {
                    last = r.status;
                    let id = r.id;
                    let msg = match r.status {
                        RunStatus::AwaitingApproval => r.pending.as_ref().map(|p| format!("Autopilot wants to {} ({}). Reply `approve {id}` or `deny {id} <reason>`.", p.reason, p.target)),
                        RunStatus::AwaitingInput => r.question.as_ref().map(|q| format!("Autopilot asks: {q}\n\nReply `answer {id} <text>`.")),
                        RunStatus::Done => Some(format!("✅ {}\n\n{}", r.answer.clone().unwrap_or_default(), if r.data.as_object().is_some_and(|o| !o.is_empty()) { format!("```\n{}\n```", serde_json::to_string_pretty(&r.data).unwrap_or_default()) } else { String::new() })),
                        RunStatus::Failed | RunStatus::Stopped => Some(format!("Autopilot {:?}: {}", r.status, r.error.clone().unwrap_or_default())),
                        _ => None,
                    };
                    if let Some(m) = msg {
                        let title = format!("Autopilot · {}", r.task.chars().take(70).collect::<String>());
                        if let Err(e) = hub.teams_notify_card(&title, &m, &[("Run", id.to_string()), ("Brain", r.brain.clone()), ("Steps", r.steps.len().to_string())]).await {
                            tracing::warn!("Teams notify failed: {e:#}");
                        }
                    }
                }
                if r.status.is_finished() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
        });
    }

    // ---------- MCP tool surface ----------

    fn tool_list() -> Vec<Value> {
        let obj = |props: Value, req: &[&str]| json!({"type": "object", "properties": props, "required": req});
        vec![
            json!({"name": "agents_list", "description": "List every agent managed by the hub (Kiro, Microsoft 365 Copilot in Teams, MCP servers, local LLMs, ECC personas) with capabilities.", "inputSchema": obj(json!({"health": {"type": "boolean", "description": "also probe each agent"}}), &[])}),
            json!({"name": "agent_invoke", "description": "Send a prompt to one agent and return its answer.", "inputSchema": obj(json!({"agent": {"type": "string"}, "prompt": {"type": "string"}, "system": {"type": "string"}, "tool": {"type": "string", "description": "MCP agents: tool to call"}, "arguments": {"type": "object", "description": "MCP agents: raw tool arguments"}}), &["agent", "prompt"])}),
            json!({"name": "plan_task", "description": "Ask the Sentie orchestrator to split a task into subtasks and assign agents (no execution).", "inputSchema": obj(json!({"task": {"type": "string"}, "agents": {"type": "array", "items": {"type": "string"}}}), &["task"])}),
            json!({"name": "orchestrate", "description": "Plan with Sentie, run subtasks on the assigned agents (parallel where independent) and return the merged answer.", "inputSchema": obj(json!({"task": {"type": "string"}, "agents": {"type": "array", "items": {"type": "string"}, "description": "restrict to these agents"}, "notify_teams": {"type": "boolean"}}), &["task"])}),
            json!({"name": "orchestrator_status", "description": "Status of the Sentie GGUF model server.", "inputSchema": obj(json!({}), &[])}),
            json!({"name": "spaces_list", "description": "List Spaces (agent/app cards) and their run status.", "inputSchema": obj(json!({}), &[])}),
            json!({"name": "space_control", "description": "Start, stop or read logs of a Space app.", "inputSchema": obj(json!({"id": {"type": "string"}, "action": {"type": "string", "enum": ["start", "stop", "logs"]}}), &["id", "action"])}),
            json!({"name": "ecc_catalog", "description": "Search the ECC harness catalog (agents, commands, skills).", "inputSchema": obj(json!({"kind": {"type": "string", "enum": ["agent", "command", "skill"]}, "query": {"type": "string"}, "limit": {"type": "integer"}}), &[])}),
            json!({"name": "ecc_get", "description": "Get the full Markdown of an ECC agent, command or skill.", "inputSchema": obj(json!({"kind": {"type": "string", "enum": ["agent", "command", "skill"]}, "name": {"type": "string"}}), &["kind", "name"])}),
            json!({"name": "harness_review", "description": "ECC code review of a git diff: static checklist (secrets, injection, debug output, unwrap, TODOs, missing tests) plus an LLM pass with the ECC code-reviewer prompt. Verdict Approve/Warning/Block.", "inputSchema": obj(json!({"path": {"type": "string", "description": "repo path (default: hub workspace)"}, "base": {"type": "string", "description": "git ref to diff against (default: HEAD, i.e. uncommitted changes)"}, "diff": {"type": "string", "description": "review this diff text instead of running git"}, "llm": {"type": "boolean"}, "backend": {"type": "string", "description": "agent for the LLM pass (default ecc-code-reviewer)"}}), &[])}),
            json!({"name": "harness_debug", "description": "Run a build/test command, parse compiler/test diagnostics and get a minimal fix plan from the ECC build-error-resolver.", "inputSchema": obj(json!({"command": {"type": "string"}, "path": {"type": "string"}, "llm": {"type": "boolean"}, "backend": {"type": "string"}, "timeout_secs": {"type": "integer"}}), &["command"])}),
            json!({"name": "harness_eval", "description": "Evaluate agents on a TOML task suite (path or inline): pass rate, latency, consistency.", "inputSchema": obj(json!({"suite": {"type": "string"}, "agents": {"type": "array", "items": {"type": "string"}}}), &["suite", "agents"])}),
            json!({"name": "autopilot_run", "description": "Autopilot: an agent operates a real web browser (clicks, types, navigates) to do a task in a web app that has no API, and returns the answer and extracted JSON. Risky actions wait for approval in the Kiro Spaces console.", "inputSchema": obj(json!({"task": {"type": "string"}, "start_url": {"type": "string"}, "brain": {"type": "string", "description": "agent that decides each action (default autopilot.brain)"}, "max_steps": {"type": "integer"}, "wait": {"type": "boolean", "description": "wait for the end (default true, up to 10 min)"}}), &["task"])}),
            json!({"name": "autopilot_recipe", "description": "Run a saved Autopilot recipe (a browser automation used like an API) with parameters; returns its JSON data.", "inputSchema": obj(json!({"name": {"type": "string"}, "params": {"type": "object", "additionalProperties": {"type": "string"}}, "brain": {"type": "string"}}), &["name"])}),
            json!({"name": "autopilot_recipes", "description": "List Autopilot recipes and their parameters.", "inputSchema": obj(json!({}), &[])}),
            json!({"name": "teams_notify", "description": "Post a message to the configured Microsoft Teams channel (incoming webhook).", "inputSchema": obj(json!({"title": {"type": "string"}, "text": {"type": "string"}}), &["text"])}),
        ]
    }

    pub async fn call(self: &Arc<Self>, name: &str, a: Value) -> Result<Value> {
        let s = |k: &str| a.get(k).and_then(Value::as_str).map(str::to_string);
        let list = |k: &str| -> Option<Vec<String>> {
            a.get(k).and_then(Value::as_array).map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        };
        Ok(match name {
            "agents_list" => {
                let mut out = Vec::new();
                let probe = a.get("health").and_then(Value::as_bool).unwrap_or(false);
                for info in self.registry.list().await {
                    let mut v = serde_json::to_value(&info)?;
                    if probe {
                        if let Some(ag) = self.registry.get(&info.id).await {
                            v["health"] = serde_json::to_value(ag.health().await)?;
                        }
                    }
                    out.push(v);
                }
                json!({"agents": out})
            }
            "agent_invoke" => {
                let agent = s("agent").ok_or_else(|| anyhow!("agent is required"))?;
                let req = AgentRequest {
                    prompt: s("prompt").unwrap_or_default(),
                    system: s("system"),
                    tool: s("tool"),
                    arguments: a.get("arguments").cloned().filter(|v| v.is_object()),
                    ..Default::default()
                };
                let r = self.registry.invoke(&agent, req).await?;
                json!({"agent": r.agent_id, "elapsed_ms": r.elapsed_ms, "output": r.output})
            }
            "plan_task" => serde_json::to_value(self.plan(&s("task").unwrap_or_default(), list("agents").as_deref()).await)?,
            "orchestrate" => {
                let task = s("task").ok_or_else(|| anyhow!("task is required"))?;
                let notify = a.get("notify_teams").and_then(Value::as_bool).unwrap_or(false);
                let rec = self.submit(&task, "mcp", list("agents"), true, notify).await;
                let r = rec.read().await.clone();
                json!({"task_id": r.id, "status": r.status, "plan": r.plan, "steps": r.steps, "answer": r.answer, "markdown": r.to_markdown()})
            }
            "autopilot_run" => {
                let opts = crate::autopilot::StartRun {
                    task: s("task").ok_or_else(|| anyhow!("task is required"))?,
                    brain: s("brain"),
                    start_url: s("start_url"),
                    max_steps: a.get("max_steps").and_then(Value::as_u64).map(|n| n as u32),
                    recipe: None,
                };
                let run = self.autopilot_start(opts).await?;
                if a.get("wait").and_then(Value::as_bool).unwrap_or(true) {
                    let r = self.autopilot.wait(&run, Duration::from_secs(600)).await;
                    json!({"run_id": r.id, "status": r.status, "answer": r.answer, "data": r.data, "error": r.error, "steps": r.steps.len(), "url": r.url})
                } else {
                    let r = run.read().await.clone();
                    json!({"run_id": r.id, "status": r.status})
                }
            }
            "autopilot_recipe" => {
                let name = s("name").ok_or_else(|| anyhow!("name is required"))?;
                let params: BTreeMap<String, String> = a
                    .get("params")
                    .and_then(Value::as_object)
                    .map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))).collect())
                    .unwrap_or_default();
                let run = self.autopilot_recipe(&name, &params, s("brain")).await?;
                let r = self.autopilot.wait(&run, Duration::from_secs(600)).await;
                json!({"run_id": r.id, "status": r.status, "answer": r.answer, "data": r.data, "error": r.error})
            }
            "autopilot_recipes" => json!({"recipes": self.autopilot.recipes().into_iter().map(|(r, src)| json!({"name": r.name, "description": r.description, "params": r.params, "source": src})).collect::<Vec<_>>()}),
            "orchestrator_status" => serde_json::to_value(self.sentie.status().await)?,
            "spaces_list" => serde_json::to_value(self.spaces.list().await)?,
            "space_control" => {
                let id = s("id").ok_or_else(|| anyhow!("id is required"))?;
                match s("action").as_deref() {
                    Some("start") => json!({"status": self.spaces.start(&id).await?}),
                    Some("stop") => {
                        self.spaces.stop(&id).await?;
                        json!({"status": "stopped"})
                    }
                    Some("logs") => json!({"logs": self.spaces.logs(&id, 200).await?}),
                    _ => bail!("action must be start, stop or logs"),
                }
            }
            "ecc_catalog" => {
                let ecc = self.ecc().await;
                let kind = s("kind").and_then(|k| EccKind::parse(&k));
                let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
                let items: Vec<Value> = ecc
                    .search(kind, s("query").as_deref())
                    .into_iter()
                    .take(limit)
                    .map(|i| json!({"kind": i.kind, "name": i.name, "description": i.description}))
                    .collect();
                json!({"source": ecc.root.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "bundled".into()), "counts": ecc.counts(), "items": items})
            }
            "ecc_get" => {
                let ecc = self.ecc().await;
                let kind = s("kind").and_then(|k| EccKind::parse(&k)).ok_or_else(|| anyhow!("kind must be agent, command or skill"))?;
                let name = s("name").unwrap_or_default();
                let item = ecc.get(kind, &name).ok_or_else(|| anyhow!("no ECC {kind:?} named '{name}'"))?;
                Value::String(ecc.body(item)?)
            }
            "harness_review" => {
                let r = self.review(serde_json::from_value(a.clone())?).await?;
                json!({"verdict": r.verdict, "counts": r.counts, "findings": r.findings, "markdown": r.to_markdown()})
            }
            "harness_debug" => {
                let r = self.debug(serde_json::from_value(a.clone())?).await?;
                json!({"success": r.success, "exit_code": r.exit_code, "diagnostics": r.diagnostics, "markdown": r.to_markdown()})
            }
            "harness_eval" => {
                let r = self.eval(&s("suite").unwrap_or_default(), &list("agents").unwrap_or_default()).await?;
                json!({"scores": r.scores, "markdown": r.to_markdown()})
            }
            "teams_notify" => {
                self.teams_notify_card(&s("title").unwrap_or_else(|| "OrchestraAI".into()), &s("text").unwrap_or_default(), &[]).await?;
                json!({"posted": true})
            }
            other => bail!("unknown tool '{other}'"),
        })
    }
}

/// MCP view of the hub (needs an owned Arc for task submission).
pub struct HubMcp(pub Arc<Hub>);

#[async_trait]
impl McpHost for HubMcp {
    fn server_name(&self) -> String {
        "kiro-spaces".into()
    }
    fn server_title(&self) -> String {
        "OrchestraAI".into()
    }
    fn instructions(&self) -> String {
        "OrchestraAI: one hub for Kiro, Microsoft 365 Copilot (Teams), MCP agents and local LLMs. \
         Use plan_task/orchestrate to split work across agents (planned by the local Sentie 1.0 3B GGUF model), \
         agent_invoke to ask one agent, harness_review before finishing code changes, harness_debug when a build fails, \
         and ecc_catalog/ecc_get for ECC agent/skill guidance."
            .into()
    }
    async fn tool_defs(&self) -> Vec<Value> {
        Hub::tool_list()
    }
    async fn call_tool(&self, name: &str, args: Value) -> Result<Value> {
        self.0.call(name, args).await
    }
    async fn prompt_defs(&self) -> Vec<Value> {
        let ecc = self.0.ecc().await;
        ecc.search(Some(EccKind::Command), None)
            .into_iter()
            .map(|c| {
                json!({
                    "name": format!("ecc-{}", c.name),
                    "description": c.description,
                    "arguments": [{"name": "arguments", "description": c.argument_hint.clone().unwrap_or_default(), "required": false}]
                })
            })
            .collect()
    }
    async fn get_prompt(&self, name: &str, args: Value) -> Result<Value> {
        let ecc = self.0.ecc().await;
        let cmd = name.strip_prefix("ecc-").unwrap_or(name);
        let item = ecc.get(EccKind::Command, cmd).ok_or_else(|| anyhow!("unknown prompt '{name}'"))?;
        let arg = args.get("arguments").and_then(Value::as_str).unwrap_or("");
        let text = ecc.body(item)?.replace("$ARGUMENTS", arg);
        Ok(json!({"description": item.description, "messages": [{"role": "user", "content": {"type": "text", "text": text}}]}))
    }
    async fn resource_defs(&self) -> Vec<Value> {
        let ecc = self.0.ecc().await;
        ecc.search(Some(EccKind::Agent), None)
            .into_iter()
            .map(|i| json!({"uri": format!("ecc://agent/{}", i.name), "name": i.name, "description": i.description, "mimeType": "text/markdown"}))
            .collect()
    }
    async fn read_resource(&self, uri: &str) -> Result<Value> {
        let ecc = self.0.ecc().await;
        let rest = uri.strip_prefix("ecc://").ok_or_else(|| anyhow!("unknown resource {uri}"))?;
        let (kind, name) = rest.split_once('/').ok_or_else(|| anyhow!("bad uri {uri}"))?;
        let kind = EccKind::parse(kind).ok_or_else(|| anyhow!("bad kind in {uri}"))?;
        let item = ecc.get(kind, name).ok_or_else(|| anyhow!("not found: {uri}"))?;
        Ok(json!({"contents": [{"uri": uri, "mimeType": "text/markdown", "text": ecc.body(item)?}]}))
    }
}

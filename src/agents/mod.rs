//! Unified agent abstraction: every backend (Kiro, Copilot in Teams, MCP
//! servers, OpenAI-compatible LLMs, local processes, ECC personas) implements
//! [`Agent`] and is managed by one [`AgentRegistry`].

pub mod anthropic;
pub mod copilot_teams;
pub mod copilot_web;
pub mod kiro;
pub mod mcp_agent;
pub mod openai;
pub mod persona;
pub mod process;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::RwLock;

use crate::config::{AgentConfig, AgentKind};
use crate::harness::ecc::EccCatalog;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentInfo {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub description: String,
    pub emoji: String,
    pub capabilities: Vec<String>,
    pub tags: Vec<String>,
    pub cost: f32,
    /// Whether the agent can be reached/driven over MCP.
    pub mcp: bool,
    /// Where the agent came from: `config`, `space:<id>`, `builtin`, `ecc`.
    pub source: String,
}

impl AgentInfo {
    pub fn from_config(cfg: &AgentConfig, source: &str) -> Self {
        Self {
            id: cfg.id.clone(),
            name: cfg.name.clone().unwrap_or_else(|| cfg.id.clone()),
            kind: cfg.kind.as_str().into(),
            description: cfg.description.clone().unwrap_or_default(),
            emoji: cfg.emoji.clone().unwrap_or_else(|| default_emoji(cfg.kind).into()),
            capabilities: cfg.capabilities.clone(),
            tags: cfg.tags.clone(),
            cost: cfg.cost.unwrap_or(1.0),
            mcp: cfg.kind.speaks_mcp(),
            source: source.into(),
        }
    }
}

fn default_emoji(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Openai => "🧠",
        AgentKind::Anthropic => "✳️",
        AgentKind::Gemini => "♊",
        AgentKind::KiroCli => "👻",
        AgentKind::CopilotTeams => "💬",
        AgentKind::McpStdio | AgentKind::McpHttp => "🔌",
        AgentKind::Process => "⚙️",
        AgentKind::Persona => "🎭",
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentRequest {
    pub prompt: String,
    #[serde(default)]
    pub system: Option<String>,
    /// Outputs of upstream steps, already formatted.
    #[serde(default)]
    pub context: Vec<String>,
    /// For MCP agents: call this tool instead of the default one.
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub arguments: Option<Value>,
    #[serde(default)]
    pub workdir: Option<PathBuf>,
}

impl AgentRequest {
    pub fn text(prompt: impl Into<String>) -> Self {
        Self { prompt: prompt.into(), ..Default::default() }
    }

    /// Prompt with upstream context appended, for text-only backends.
    pub fn full_prompt(&self) -> String {
        if self.context.is_empty() {
            return self.prompt.clone();
        }
        let mut s = self.prompt.clone();
        s.push_str("\n\n## Context from previous steps\n");
        for c in &self.context {
            s.push('\n');
            s.push_str(c);
            s.push('\n');
        }
        s
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResponse {
    pub agent_id: String,
    pub output: String,
    pub elapsed_ms: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
    /// Tokens/cost of this call, when the backend reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::usage::Usage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum HealthState {
    Up,
    Down,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub state: HealthState,
    pub detail: String,
}

impl Health {
    pub fn up(d: impl Into<String>) -> Self {
        Self { state: HealthState::Up, detail: d.into() }
    }
    pub fn down(d: impl Into<String>) -> Self {
        Self { state: HealthState::Down, detail: d.into() }
    }
    pub fn unknown(d: impl Into<String>) -> Self {
        Self { state: HealthState::Unknown, detail: d.into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Value,
}

#[async_trait]
pub trait Agent: Send + Sync {
    fn info(&self) -> AgentInfo;
    async fn health(&self) -> Health;
    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse>;
    /// MCP tools offered by the agent, if any.
    async fn tools(&self) -> Result<Vec<ToolInfo>> {
        Ok(vec![])
    }
    /// Model ids offered by the agent's provider (API agents only).
    async fn models(&self) -> Result<Vec<String>> {
        anyhow::bail!("agent '{}' cannot list models", self.info().id)
    }
    async fn shutdown(&self) {}
}

/// Model ids from an OpenAI/Anthropic-style `{"data":[{"id":...}]}` listing.
/// Gemini prefixes ids with `models/`; that prefix is dropped.
pub fn model_ids(v: &serde_json::Value) -> Vec<String> {
    let mut ids: Vec<String> = v["data"]
        .as_array()
        .map(|a| a.iter().filter_map(|m| m["id"].as_str()).map(|s| s.trim_start_matches("models/").to_string()).collect())
        .unwrap_or_default();
    ids.sort();
    ids
}

pub(crate) fn timeout_of(cfg: &AgentConfig, default_secs: u64) -> Duration {
    Duration::from_secs(cfg.timeout_secs.unwrap_or(default_secs))
}

/// Remove ANSI escape sequences that CLIs such as kiro-cli emit.
pub fn strip_ansi(s: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07").unwrap());
    re.replace_all(s, "").into_owned()
}

/// Thread-safe set of agents, keyed by id.
#[derive(Default)]
pub struct AgentRegistry {
    agents: RwLock<BTreeMap<String, Arc<dyn Agent>>>,
    /// Agents that persona agents fall back to when their backend fails.
    fallback_backends: RwLock<Vec<String>>,
}

impl AgentRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub async fn insert(&self, agent: Arc<dyn Agent>) {
        let id = agent.info().id;
        if let Some(old) = self.agents.write().await.insert(id, agent) {
            old.shutdown().await;
        }
    }

    pub async fn remove(&self, id: &str) -> Option<Arc<dyn Agent>> {
        let a = self.agents.write().await.remove(id);
        if let Some(a) = &a {
            a.shutdown().await;
        }
        a
    }

    pub async fn set_fallback_backends(&self, ids: Vec<String>) {
        *self.fallback_backends.write().await = ids;
    }

    pub async fn fallback_backends(&self) -> Vec<String> {
        self.fallback_backends.read().await.clone()
    }

    pub async fn get(&self, id: &str) -> Option<Arc<dyn Agent>> {
        self.agents.read().await.get(id).cloned()
    }

    pub async fn list(&self) -> Vec<AgentInfo> {
        self.agents.read().await.values().map(|a| a.info()).collect()
    }

    pub async fn invoke(&self, id: &str, req: AgentRequest) -> Result<AgentResponse> {
        let agent = self.get(id).await.ok_or_else(|| anyhow!("unknown agent '{id}'"))?;
        agent.invoke(req).await
    }

    pub async fn shutdown_all(&self) {
        for a in self.agents.read().await.values() {
            a.shutdown().await;
        }
    }
}

/// Build an agent from its declaration.
pub fn build_agent(
    cfg: &AgentConfig,
    source: &str,
    registry: Weak<AgentRegistry>,
    ecc: Arc<EccCatalog>,
) -> Result<Arc<dyn Agent>> {
    let info = AgentInfo::from_config(cfg, source);
    Ok(match cfg.kind {
        AgentKind::Openai | AgentKind::Gemini => Arc::new(openai::OpenAiAgent::new(cfg.clone(), info)?),
        AgentKind::Anthropic => Arc::new(anthropic::AnthropicAgent::new(cfg.clone(), info)?),
        AgentKind::KiroCli => Arc::new(kiro::KiroAgent::new(cfg.clone(), info)),
        AgentKind::CopilotTeams => Arc::new(copilot_teams::CopilotTeamsAgent::new(cfg.clone(), info)?),
        AgentKind::McpStdio | AgentKind::McpHttp => Arc::new(mcp_agent::McpAgent::new(cfg.clone(), info)),
        AgentKind::Process => Arc::new(process::ProcessAgent::new(cfg.clone(), info)),
        AgentKind::Persona => Arc::new(persona::PersonaAgent::from_config(cfg, info, registry, &ecc)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_codes() {
        assert_eq!(strip_ansi("\x1b[32mok\x1b[0m done"), "ok done");
    }

    #[test]
    fn full_prompt_includes_context() {
        let mut r = AgentRequest::text("do it");
        r.context.push("### step1\nresult".into());
        assert!(r.full_prompt().contains("Context from previous steps"));
        assert!(r.full_prompt().contains("result"));
    }
}

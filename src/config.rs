//! Hub configuration (`kspaces.toml`).
//!
//! Every section has sensible defaults so an empty file (or no file at all)
//! yields a working hub on `127.0.0.1:7860`, the same port Hugging Face Spaces
//! uses for its apps.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HubConfig {
    pub server: ServerConfig,
    pub orchestrator: OrchestratorConfig,
    pub harness: HarnessConfig,
    pub teams: TeamsConfig,
    /// Autopilot: agents that operate a browser for you.
    pub autopilot: AutopilotConfig,
    /// Agents declared inline. Spaces in `server.spaces_dir` add more.
    pub agents: Vec<AgentConfig>,
    /// Directory the config file was loaded from; relative paths resolve here.
    #[serde(skip)]
    pub base_dir: PathBuf,
    /// The file this config was read from (None: built-in defaults).
    #[serde(skip)]
    pub source: Option<PathBuf>,
}

impl HubConfig {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let candidate = path.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("kspaces.toml"));
        let mut cfg: HubConfig = if candidate.exists() {
            let text = std::fs::read_to_string(&candidate)
                .with_context(|| format!("reading {}", candidate.display()))?;
            toml::from_str(&text).with_context(|| format!("parsing {}", candidate.display()))?
        } else if path.is_some() {
            anyhow::bail!("config file {} not found", candidate.display());
        } else {
            HubConfig::default()
        };
        let base = candidate
            .canonicalize()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        cfg.base_dir = base;
        cfg.source = candidate.exists().then(|| candidate.canonicalize().unwrap_or(candidate.clone()));
        Ok(cfg)
    }

    pub fn from_toml_str(text: &str, base_dir: &Path) -> Result<Self> {
        let mut cfg: HubConfig = toml::from_str(text)?;
        cfg.base_dir = base_dir.to_path_buf();
        Ok(cfg)
    }

    /// Resolve a possibly-relative path against the config directory.
    pub fn resolve(&self, p: &Path) -> PathBuf {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.base_dir.join(p)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind: String,
    pub data_dir: PathBuf,
    pub spaces_dir: PathBuf,
    /// Name of an env var holding a bearer token required on /api and /mcp.
    pub api_token_env: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:7860".into(),
            data_dir: ".kspaces".into(),
            spaces_dir: "spaces".into(),
            api_token_env: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OrchestratorConfig {
    pub enabled: bool,
    /// Path to the GGUF weights used for planning/routing.
    pub model_path: PathBuf,
    /// Alias the model is served under by llama-server.
    pub model_alias: String,
    /// llama.cpp server binary used to host the GGUF model.
    pub llama_server_bin: String,
    pub host: String,
    pub port: u16,
    pub ctx_size: u32,
    pub gpu_layers: i32,
    pub threads: Option<u32>,
    /// Extra arguments passed verbatim to llama-server.
    pub extra_args: Vec<String>,
    /// Start llama-server automatically when the model is needed.
    pub autostart: bool,
    /// Use an already running OpenAI-compatible server instead of spawning one.
    pub endpoint: Option<String>,
    pub temperature: f32,
    pub max_tokens: u32,
    pub max_parallel: usize,
    pub max_subtasks: usize,
    /// Merge sub-results into one answer with the model.
    pub synthesize: bool,
    pub startup_timeout_secs: u64,
    pub request_timeout_secs: u64,
    /// Agents that plan (and synthesize) when the Sentie model is not reachable,
    /// tried in order, comma separated: e.g. "claude, claude-cli". Unset → keyword heuristic.
    pub fallback_planner: Option<String>,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model_path: "models/Sentie1.0-3B.F16.gguf".into(),
            model_alias: "sentie-1.0-3b".into(),
            llama_server_bin: "llama-server".into(),
            host: "127.0.0.1".into(),
            port: 8088,
            ctx_size: 8192,
            gpu_layers: 0,
            threads: None,
            extra_args: vec![],
            autostart: true,
            endpoint: None,
            temperature: 0.1,
            max_tokens: 1024,
            max_parallel: 4,
            max_subtasks: 8,
            synthesize: true,
            startup_timeout_secs: 180,
            request_timeout_secs: 300,
            fallback_planner: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HarnessConfig {
    /// Path to a checkout of https://github.com/affaan-m/ECC. When missing the
    /// bundled subset in `assets/ecc` is used.
    pub ecc_path: Option<PathBuf>,
    /// Agent used for LLM-backed review/debug when the caller names none.
    pub default_backend: String,
    /// ECC agents to expose as hub agents (`ecc-<name>`), backed by `default_backend`.
    pub personas: Vec<String>,
    /// Allow harness endpoints to execute shell commands (debug runs, git).
    pub allow_shell: bool,
    /// Max characters of diff/log handed to an LLM.
    pub max_context_chars: usize,
    /// Path prefixes skipped by `harness_review` (lockfiles are always skipped).
    pub review_exclude: Vec<String>,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            ecc_path: None,
            default_backend: "sentie".into(),
            personas: vec![
                "code-reviewer".into(),
                "build-error-resolver".into(),
                "security-reviewer".into(),
                "planner".into(),
            ],
            allow_shell: true,
            max_context_chars: 24_000,
            review_exclude: vec!["vendor/".into()],
        }
    }
}

/// Autopilot (computer-use) settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutopilotConfig {
    /// Agent that decides each action (any agent id: copilot-teams, kiro,
    /// claude-cli, …). Unset → the first `orchestrator.fallback_planner`.
    pub brain: Option<String>,
    /// Chrome / Edge / Chromium executable (auto-detected when unset).
    pub chrome_path: Option<PathBuf>,
    /// Hide the browser window. Default: shown on macOS/Windows, hidden elsewhere.
    pub headless: Option<bool>,
    /// Drive your own running Chrome instead (started with
    /// `--remote-debugging-port=9222`): `http://127.0.0.1:9222`.
    pub connect_url: Option<String>,
    /// Browser profile folder (sign-ins kept between runs). Default `<data_dir>/autopilot/profile`.
    pub profile_dir: Option<PathBuf>,
    pub max_steps: u32,
    /// Ask before passwords, payments, deletes, sends and form submissions.
    pub approve_sensitive: bool,
    /// When non-empty, only these domains (and their subdomains) may be opened.
    pub allowed_domains: Vec<String>,
    pub width: u32,
    pub height: u32,
    /// A run waiting for your approval or answer stops after this long.
    pub wait_timeout_secs: u64,
    /// Saved automations callable like an API.
    pub recipes: Vec<Recipe>,
}

impl Default for AutopilotConfig {
    fn default() -> Self {
        Self {
            brain: None,
            chrome_path: None,
            headless: None,
            connect_url: None,
            profile_dir: None,
            max_steps: 25,
            approve_sensitive: true,
            allowed_domains: vec![],
            width: 1280,
            height: 800,
            wait_timeout_secs: 1800,
            recipes: vec![],
        }
    }
}

/// A saved automation: a task template with `{param}` placeholders.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Recipe {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub task: String,
    #[serde(default)]
    pub params: Vec<String>,
    #[serde(default)]
    pub start_url: Option<String>,
    #[serde(default)]
    pub brain: Option<String>,
    #[serde(default)]
    pub max_steps: Option<u32>,
    /// Describe the JSON you want back, e.g. `{ price = "number", title = "string" }`.
    #[serde(default)]
    pub output: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TeamsConfig {
    /// Env var with the base64 security token of a Teams *outgoing webhook*.
    pub outgoing_secret_env: String,
    /// Env var with a Teams incoming webhook / Workflows URL for results.
    pub incoming_webhook_env: String,
}

impl Default for TeamsConfig {
    fn default() -> Self {
        Self {
            outgoing_secret_env: "TEAMS_OUTGOING_SECRET".into(),
            incoming_webhook_env: "TEAMS_INCOMING_WEBHOOK_URL".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentKind {
    /// Any OpenAI-compatible chat completions endpoint (OpenAI, Azure, Ollama, vLLM, llama.cpp).
    /// Defaults to api.openai.com with `OPENAI_API_KEY`.
    Openai,
    /// Claude via the native Anthropic Messages API.
    Anthropic,
    /// Google Gemini via its OpenAI-compatible endpoint (`GEMINI_API_KEY`).
    Gemini,
    /// Kiro CLI (`kiro-cli chat --no-interactive`).
    KiroCli,
    /// Microsoft 365 Copilot via the Microsoft Graph Copilot Chat API (Teams tenant).
    CopilotTeams,
    /// MCP server launched over stdio.
    McpStdio,
    /// MCP server over Streamable HTTP.
    McpHttp,
    /// Arbitrary executable; prompt on stdin or `{prompt}` in args.
    Process,
    /// An ECC agent prompt running on top of another hub agent.
    Persona,
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentKind::Openai => "openai",
            AgentKind::Anthropic => "anthropic",
            AgentKind::Gemini => "gemini",
            AgentKind::KiroCli => "kiro-cli",
            AgentKind::CopilotTeams => "copilot-teams",
            AgentKind::McpStdio => "mcp-stdio",
            AgentKind::McpHttp => "mcp-http",
            AgentKind::Process => "process",
            AgentKind::Persona => "persona",
        }
    }
    pub fn speaks_mcp(&self) -> bool {
        matches!(self, AgentKind::McpStdio | AgentKind::McpHttp | AgentKind::KiroCli)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub id: String,
    pub kind: AgentKind,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub emoji: Option<String>,
    /// Routing hints: what this agent is good at (e.g. `code`, `review`, `teams`).
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Relative cost used to break routing ties (lower wins).
    #[serde(default)]
    pub cost: Option<f32>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub system_prompt: Option<String>,

    // process / kiro-cli / mcp-stdio
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub workdir: Option<PathBuf>,

    // openai / copilot
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// openai/gemini: sampling temperature (omitted when unset; reasoning models reject it).
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Max output tokens (anthropic: default 16000).
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// anthropic: `output_config.effort` (low | medium | high | xhigh | max; default high).
    #[serde(default)]
    pub effort: Option<String>,
    /// process: command (argv) whose success means the agent is ready, e.g. a
    /// CLI's login-status command. Unset → only check that `command` exists.
    #[serde(default)]
    pub health_command: Option<Vec<String>>,
    /// process: regex the health command's output must match (e.g. `"loggedIn":\s*true`).
    #[serde(default)]
    pub health_expect: Option<String>,
    /// process: how to read the CLI's stdout — `text` (default), `claude-json`
    /// (Claude Code `--output-format json`), `codex-jsonl` (`codex exec --json`)
    /// or `json` (any JSON with a `response`/`result` field). The JSON formats
    /// also report token usage.
    #[serde(default)]
    pub output_format: Option<String>,
    /// Usage limits you set for this agent (calls / tokens / USD per window).
    #[serde(default)]
    pub budget: Option<crate::usage::Budget>,
    /// Command (argv) that prints the provider's own remaining quota, e.g. `["nlm", "usage"]`.
    #[serde(default)]
    pub quota_command: Option<Vec<String>>,
    /// Command (argv) that signs in to the provider, run from the Connections
    /// page, e.g. `["claude", "auth", "login"]`. Unset → known CLIs are detected.
    #[serde(default)]
    pub login_command: Option<Vec<String>>,
    /// mcp-*: fixed arguments sent with every tool call, merged with the prompt
    /// argument, e.g. `{ notebook_id = "…" }`.
    #[serde(default)]
    pub tool_args: Option<serde_json::Value>,

    // mcp
    #[serde(default)]
    pub url: Option<String>,
    /// Tool called by `invoke` when the request names none.
    #[serde(default)]
    pub tool: Option<String>,
    /// Argument name that receives the prompt (default `prompt`).
    #[serde(default)]
    pub prompt_arg: Option<String>,

    // kiro-cli
    #[serde(default)]
    pub kiro_agent: Option<String>,
    /// Kiro Enterprise / Pro: IAM Identity Center start URL
    /// (`https://d-xxxxxxxxxx.awsapps.com/start`) used by Sign in.
    #[serde(default)]
    pub kiro_start_url: Option<String>,
    /// AWS Region of that Identity Center directory (e.g. `us-east-1`).
    #[serde(default)]
    pub kiro_region: Option<String>,

    // copilot-teams
    #[serde(default)]
    pub token_env: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub refresh_token_env: Option<String>,
    #[serde(default)]
    pub time_zone: Option<String>,
    /// copilot-teams: `graph` (Microsoft Graph Copilot Chat API), `browser`
    /// (drive the Copilot chat you use in Teams through a signed-in browser,
    /// no app registration or token needed), `teams` (the same, through the
    /// Copilot app inside Teams on the web) or unset = graph when a token is
    /// configured, browser otherwise.
    #[serde(default)]
    pub mode: Option<String>,
    /// copilot-teams browser mode: run the browser without a window (default true).
    #[serde(default)]
    pub headless: Option<bool>,
    /// copilot-teams browser mode: browser profile that keeps the sign-in
    /// (default `<data_dir>/copilot/profile`).
    #[serde(default)]
    pub profile_dir: Option<PathBuf>,
    /// copilot-teams browser mode: CSS selector of Copilot's answers, when the
    /// built-in detection picks the wrong text.
    #[serde(default)]
    pub response_selector: Option<String>,

    // persona
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
}

fn default_true() -> bool {
    true
}

impl AgentConfig {
    pub fn new(id: impl Into<String>, kind: AgentKind) -> Self {
        Self {
            id: id.into(),
            kind,
            name: None,
            description: None,
            emoji: None,
            capabilities: vec![],
            tags: vec![],
            cost: None,
            enabled: true,
            timeout_secs: None,
            system_prompt: None,
            command: None,
            args: vec![],
            env: BTreeMap::new(),
            workdir: None,
            base_url: None,
            model: None,
            api_key_env: None,
            temperature: None,
            max_tokens: None,
            effort: None,
            health_command: None,
            health_expect: None,
            output_format: None,
            budget: None,
            quota_command: None,
            login_command: None,
            tool_args: None,
            kiro_start_url: None,
            kiro_region: None,
            mode: None,
            headless: None,
            profile_dir: None,
            response_selector: None,
            url: None,
            tool: None,
            prompt_arg: None,
            kiro_agent: None,
            token_env: None,
            tenant_id: None,
            client_id: None,
            refresh_token_env: None,
            time_zone: None,
            persona: None,
            backend: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_has_defaults() {
        let cfg = HubConfig::from_toml_str("", Path::new("/tmp")).unwrap();
        assert_eq!(cfg.server.bind, "127.0.0.1:7860");
        assert!(cfg.orchestrator.model_path.ends_with("Sentie1.0-3B.F16.gguf"));
        assert_eq!(cfg.harness.default_backend, "sentie");
    }

    #[test]
    fn parses_agents() {
        let cfg = HubConfig::from_toml_str(
            r#"
            [[agents]]
            id = "kiro"
            kind = "kiro-cli"
            capabilities = ["code", "spec"]

            [[agents]]
            id = "copilot"
            kind = "copilot-teams"
            token_env = "MS_GRAPH_TOKEN"
            "#,
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(cfg.agents.len(), 2);
        assert_eq!(cfg.agents[0].kind, AgentKind::KiroCli);
        assert!(cfg.agents[1].enabled);
    }
}

//! Microsoft 365 Copilot (the Copilot users talk to in Microsoft Teams) via the
//! Microsoft Graph **Copilot Chat API**:
//!
//! ```text
//! POST {base}/copilot/conversations                      -> { "id": ... }
//! POST {base}/copilot/conversations/{id}/chat            -> { "messages": [...] }
//!      { "message": { "text": "..." }, "locationHint": { "timeZone": "..." } }
//! ```
//!
//! The API needs a *delegated* Graph token for a user with a Microsoft 365
//! Copilot licence. Provide it either directly (`token_env`, default
//! `MS_GRAPH_TOKEN`) or as a refresh token (`tenant_id`, `client_id`,
//! `refresh_token_env`) which the agent exchanges and caches.
//!
//! The reverse direction — Teams users calling the hub — lives in
//! `integrations::teams` (outgoing webhook + incoming webhook notifications).

use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::{timeout_of, Agent, AgentInfo, AgentRequest, AgentResponse, Health};
use crate::config::AgentConfig;

pub const DEFAULT_GRAPH_BASE: &str = "https://graph.microsoft.com/beta";
const LOGIN_BASE: &str = "https://login.microsoftonline.com";

struct CachedToken {
    token: String,
    expires: Instant,
}

pub struct CopilotTeamsAgent {
    cfg: AgentConfig,
    info: AgentInfo,
    client: reqwest::Client,
    token: Mutex<Option<CachedToken>>,
    login_base: String,
    /// Browser mode: the Copilot chat page instead of the Graph API.
    web: Option<std::sync::Arc<super::copilot_web::CopilotWeb>>,
}

/// Whether this Copilot agent drives the chat page in a browser (no Graph token).
pub fn uses_browser(cfg: &AgentConfig) -> bool {
    match cfg.mode.as_deref() {
        Some("browser" | "teams") => true,
        Some(_) => false,
        None => {
            let env = cfg.token_env.clone().unwrap_or_else(|| "MS_GRAPH_TOKEN".into());
            let token = std::env::var(&env).map(|v| !v.is_empty()).unwrap_or(false);
            let refresh = cfg.tenant_id.is_some() && cfg.client_id.is_some() && cfg.refresh_token_env.is_some();
            !(token || refresh)
        }
    }
}

impl CopilotTeamsAgent {
    pub fn new(cfg: AgentConfig, info: AgentInfo) -> Result<Self> {
        let client = reqwest::Client::builder().timeout(timeout_of(&cfg, 180)).build()?;
        let login_base = std::env::var("KSPACES_MS_LOGIN_BASE").unwrap_or_else(|_| LOGIN_BASE.into());
        let web = uses_browser(&cfg).then(|| super::copilot_web::CopilotWeb::shared(&cfg));
        Ok(Self { cfg, info, client, token: Mutex::new(None), login_base, web })
    }

    fn base(&self) -> String {
        self.cfg.base_url.clone().unwrap_or_else(|| DEFAULT_GRAPH_BASE.into()).trim_end_matches('/').to_string()
    }

    fn token_env(&self) -> String {
        self.cfg.token_env.clone().unwrap_or_else(|| "MS_GRAPH_TOKEN".into())
    }

    fn refresh_configured(&self) -> bool {
        self.cfg.tenant_id.is_some() && self.cfg.client_id.is_some() && self.cfg.refresh_token_env.is_some()
    }

    async fn access_token(&self) -> Result<String> {
        if let Ok(t) = std::env::var(self.token_env()) {
            if !t.is_empty() {
                return Ok(t);
            }
        }
        if !self.refresh_configured() {
            anyhow::bail!(
                "no Graph token: set {} or configure tenant_id/client_id/refresh_token_env",
                self.token_env()
            );
        }
        let mut guard = self.token.lock().await;
        if let Some(c) = guard.as_ref() {
            if c.expires > Instant::now() + Duration::from_secs(60) {
                return Ok(c.token.clone());
            }
        }
        let rt_env = self.cfg.refresh_token_env.clone().unwrap();
        let refresh = std::env::var(&rt_env).with_context(|| format!("env {rt_env} not set"))?;
        let url = format!("{}/{}/oauth2/v2.0/token", self.login_base, self.cfg.tenant_id.as_ref().unwrap());
        let resp: Value = self
            .client
            .post(&url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", self.cfg.client_id.as_ref().unwrap()),
                ("refresh_token", &refresh),
                ("scope", "https://graph.microsoft.com/.default offline_access"),
            ])
            .send()
            .await?
            .json()
            .await?;
        let token = resp
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("token exchange failed: {resp}"))?
            .to_string();
        let ttl = resp.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
        *guard = Some(CachedToken { token: token.clone(), expires: Instant::now() + Duration::from_secs(ttl) });
        Ok(token)
    }

    async fn post(&self, url: &str, body: Value) -> Result<Value> {
        let token = self.access_token().await?;
        let resp = self.client.post(url).bearer_auth(token).json(&body).send().await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            anyhow::bail!("Graph {url} returned {status}: {v}");
        }
        Ok(v)
    }

    /// Extract Copilot's answer: the last message that is not an echo of the prompt.
    pub fn answer_text(v: &Value, prompt: &str) -> Option<String> {
        let msgs = v.get("messages")?.as_array()?;
        msgs.iter()
            .rev()
            .filter_map(|m| m.get("text").and_then(Value::as_str))
            .find(|t| t.trim() != prompt.trim())
            .map(str::to_string)
    }
}

#[async_trait]
impl Agent for CopilotTeamsAgent {
    fn info(&self) -> AgentInfo {
        self.info.clone()
    }

    async fn health(&self) -> Health {
        if let Some(w) = &self.web {
            return if w.chrome().is_none() {
                Health::down("browser mode needs Chrome, Edge or Chromium (set KSPACES_CHROME)")
            } else if w.login_running() {
                Health::down("signing in: finish in the browser window that opened")
            } else if w.signed_in() {
                Health::up(format!("signed in through the browser ({})", w.url()))
            } else if let Some(e) = w.last_error() {
                Health::down(e)
            } else {
                Health::down("not signed in: Connections → Copilot → Sign in (Microsoft 365 account)")
            };
        }
        match self.access_token().await {
            Ok(_) => Health::up(format!("Graph token available for {}", self.base())),
            Err(e) => Health::down(e.to_string()),
        }
    }

    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        if let Some(w) = &self.web {
            let mut text = req.full_prompt();
            if let Some(sys) = req.system.as_ref().or(self.cfg.system_prompt.as_ref()) {
                text = format!("{sys}\n\n{text}");
            }
            let output = w.ask(&text).await?;
            return Ok(AgentResponse { agent_id: self.info.id.clone(), output, elapsed_ms: start.elapsed().as_millis(), raw: None, usage: None });
        }
        let base = self.base();
        let conv = self.post(&format!("{base}/copilot/conversations"), json!({})).await?;
        let id = conv.get("id").and_then(Value::as_str).ok_or_else(|| anyhow!("no conversation id: {conv}"))?;
        let mut text = req.full_prompt();
        if let Some(sys) = req.system.as_ref().or(self.cfg.system_prompt.as_ref()) {
            text = format!("{sys}\n\n{text}");
        }
        let body = json!({
            "message": { "text": text },
            "locationHint": { "timeZone": self.cfg.time_zone.clone().unwrap_or_else(|| "UTC".into()) }
        });
        let v = self.post(&format!("{base}/copilot/conversations/{id}/chat"), body).await?;
        let output = Self::answer_text(&v, &text).ok_or_else(|| anyhow!("Copilot returned no answer: {v}"))?;
        Ok(AgentResponse {
            agent_id: self.info.id.clone(),
            output,
            elapsed_ms: start.elapsed().as_millis(),
            raw: Some(v),
            usage: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_last_non_echo_message() {
        let v = json!({"messages": [{"text": "hi"}, {"text": "Hello from Copilot"}]});
        assert_eq!(CopilotTeamsAgent::answer_text(&v, "hi").unwrap(), "Hello from Copilot");
    }
}

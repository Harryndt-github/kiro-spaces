//! OpenAI-compatible chat completions agent (OpenAI, Azure OpenAI, Ollama,
//! vLLM, LM Studio, llama.cpp `llama-server`, ...).

use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use super::{timeout_of, Agent, AgentInfo, AgentRequest, AgentResponse, Health};
use crate::config::AgentConfig;

pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta/openai";

/// Providers echo a rejected key back ("Incorrect API key provided: <key>");
/// keep it out of task logs and the UI.
pub fn redact_key_echo(msg: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)(api key provided: )[^\s.\x22,]+").unwrap())
        .replace_all(msg, "${1}[redacted]")
        .into_owned()
}

pub struct OpenAiAgent {
    cfg: AgentConfig,
    info: AgentInfo,
    client: reqwest::Client,
}

impl OpenAiAgent {
    pub fn new(mut cfg: AgentConfig, info: AgentInfo) -> Result<Self> {
        // provider defaults
        let (url, key) = match cfg.kind {
            crate::config::AgentKind::Gemini => (GEMINI_BASE_URL, "GEMINI_API_KEY"),
            _ => (OPENAI_BASE_URL, "OPENAI_API_KEY"),
        };
        if cfg.base_url.is_none() {
            cfg.base_url = Some(url.into());
            if cfg.api_key_env.is_none() {
                cfg.api_key_env = Some(key.into());
            }
        }
        if cfg.model.is_none() {
            anyhow::bail!("agent '{}': set `model`", cfg.id);
        }
        let client = reqwest::Client::builder().timeout(timeout_of(&cfg, 300)).build()?;
        Ok(Self { cfg, info, client })
    }

    fn api_key(&self) -> Option<String> {
        self.cfg.api_key_env.as_ref().and_then(|k| std::env::var(k).ok()).filter(|s| !s.is_empty())
    }
}

/// POST `{base}/chat/completions` and return the first choice's content.
pub async fn chat_completion(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    body: Value,
) -> Result<(String, Value)> {
    chat_completion_metered(client, base_url, api_key, body).await.map(|(t, v, _)| (t, v))
}

/// Token usage from a chat-completions response.
pub fn usage_of(v: &Value, limits: Option<crate::usage::RateLimits>) -> crate::usage::Usage {
    let u = &v["usage"];
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let cached = u.pointer("/prompt_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0);
    crate::usage::Usage {
        input_tokens: n("prompt_tokens").saturating_sub(cached),
        output_tokens: n("completion_tokens"),
        cached_tokens: cached,
        cost_usd: None,
        model: v.get("model").and_then(Value::as_str).map(str::to_string),
        limits,
    }
}

/// Like [`chat_completion`], plus usage and rate limits.
pub async fn chat_completion_metered(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    body: Value,
) -> Result<(String, Value, crate::usage::Usage)> {
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let mut rb = client.post(&url).json(&body);
    if let Some(k) = api_key {
        rb = rb.bearer_auth(k);
    }
    let resp = rb.send().await.with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let limits = crate::usage::RateLimits::from_headers(resp.headers());
    let v: Value = resp.json().await.with_context(|| format!("decoding response from {url}"))?;
    if !status.is_success() {
        return Err(anyhow!("{url} returned {status}: {}", redact_key_echo(&v.to_string())));
    }
    let content = v
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("no choices[0].message.content in response: {v}"))?
        .to_string();
    let usage = usage_of(&v, limits);
    Ok((content, v, usage))
}

pub fn messages(system: Option<&str>, user: &str) -> Vec<Value> {
    let mut m = Vec::new();
    if let Some(s) = system.filter(|s| !s.is_empty()) {
        m.push(json!({"role": "system", "content": s}));
    }
    m.push(json!({"role": "user", "content": user}));
    m
}

#[async_trait]
impl Agent for OpenAiAgent {
    fn info(&self) -> AgentInfo {
        self.info.clone()
    }

    async fn health(&self) -> Health {
        if self.api_key().is_none() {
            if let Some(k) = self.cfg.api_key_env.as_deref() {
                return Health::down(format!("set {k}"));
            }
        }
        match self.models().await {
            Ok(ids) => {
                let m = self.cfg.model.clone().unwrap_or_default();
                if ids.contains(&m) {
                    Health::up(format!("{m} available"))
                } else {
                    Health::up(format!("key ok; `{m}` not in the model list (alias?) — see `kspaces models {}`", self.info.id))
                }
            }
            Err(e) => Health::down(format!("{e:#}")),
        }
    }

    async fn models(&self) -> Result<Vec<String>> {
        let url = format!("{}/models", self.cfg.base_url.as_deref().unwrap_or("").trim_end_matches('/'));
        let mut rb = self.client.get(&url).timeout(std::time::Duration::from_secs(15));
        if let Some(k) = self.api_key() {
            rb = rb.bearer_auth(k);
        }
        let r = rb.send().await.with_context(|| format!("GET {url}"))?;
        let status = r.status();
        let text = r.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("{url} -> {status}: {}", redact_key_echo(text.chars().take(300).collect::<String>().trim()));
        }
        Ok(super::model_ids(&serde_json::from_str(&text)?))
    }

    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        let system = req.system.clone().or_else(|| self.cfg.system_prompt.clone());
        let mut body = json!({
            "model": self.cfg.model.clone().unwrap_or_else(|| "default".into()),
            "messages": messages(system.as_deref(), &req.full_prompt()),
        });
        if let Some(t) = self.cfg.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(m) = self.cfg.max_tokens {
            body["max_completion_tokens"] = json!(m);
        }
        let key = self.api_key();
        let (output, raw, usage) =
            chat_completion_metered(&self.client, self.cfg.base_url.as_deref().unwrap(), key.as_deref(), body).await?;
        Ok(AgentResponse {
            agent_id: self.info.id.clone(),
            output,
            elapsed_ms: start.elapsed().as_millis(),
            raw: Some(raw),
            usage: Some(usage),
        })
    }
}

#[cfg(test)]
mod redact_tests {
    #[test]
    fn hides_echoed_key() {
        let m = super::redact_key_echo(r#"{"message":"Incorrect API key provided: sk-abc123. You can find"}"#);
        assert!(!m.contains("sk-abc123"), "{m}");
        assert!(m.contains("[redacted]"));
    }
}

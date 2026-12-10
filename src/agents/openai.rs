//! OpenAI-compatible chat completions agent (OpenAI, Azure OpenAI, Ollama,
//! vLLM, LM Studio, llama.cpp `llama-server`, ...).

use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use super::{timeout_of, Agent, AgentInfo, AgentRequest, AgentResponse, Health};
use crate::config::AgentConfig;

pub struct OpenAiAgent {
    cfg: AgentConfig,
    info: AgentInfo,
    client: reqwest::Client,
}

impl OpenAiAgent {
    pub fn new(cfg: AgentConfig, info: AgentInfo) -> Result<Self> {
        if cfg.base_url.is_none() {
            anyhow::bail!("agent '{}': openai agents need base_url", cfg.id);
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
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let mut rb = client.post(&url).json(&body);
    if let Some(k) = api_key {
        rb = rb.bearer_auth(k);
    }
    let resp = rb.send().await.with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let v: Value = resp.json().await.with_context(|| format!("decoding response from {url}"))?;
    if !status.is_success() {
        return Err(anyhow!("{url} returned {status}: {v}"));
    }
    let content = v
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("no choices[0].message.content in response: {v}"))?
        .to_string();
    Ok((content, v))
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
        let url = format!("{}/models", self.cfg.base_url.as_deref().unwrap_or("").trim_end_matches('/'));
        let mut rb = self.client.get(&url).timeout(std::time::Duration::from_secs(5));
        if let Some(k) = self.api_key() {
            rb = rb.bearer_auth(k);
        }
        match rb.send().await {
            Ok(r) if r.status().is_success() => Health::up(format!("{url} ok")),
            Ok(r) => Health::down(format!("{url} -> {}", r.status())),
            Err(e) => Health::down(e.to_string()),
        }
    }

    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        let system = req.system.clone().or_else(|| self.cfg.system_prompt.clone());
        let body = json!({
            "model": self.cfg.model.clone().unwrap_or_else(|| "default".into()),
            "messages": messages(system.as_deref(), &req.full_prompt()),
            "temperature": 0.2,
        });
        let key = self.api_key();
        let (output, raw) =
            chat_completion(&self.client, self.cfg.base_url.as_deref().unwrap(), key.as_deref(), body).await?;
        Ok(AgentResponse {
            agent_id: self.info.id.clone(),
            output,
            elapsed_ms: start.elapsed().as_millis(),
            raw: Some(raw),
        })
    }
}

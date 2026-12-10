//! Claude via the native Anthropic Messages API (`POST /v1/messages`).
//!
//! Rust has no official Anthropic SDK, so this speaks raw HTTP:
//! `x-api-key` (or `Authorization: Bearer` for `ANTHROPIC_AUTH_TOKEN`),
//! `anthropic-version`, JSON body with top-level `system`. Defaults follow the
//! current API: model `claude-opus-5-5`, adaptive thinking (the model's default,
//! so no `thinking` field), explicit `output_config.effort`, no sampling params
//! (rejected on this API version), server-side refusal fallbacks enabled.

use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use super::{timeout_of, Agent, AgentInfo, AgentRequest, AgentResponse, Health};
use crate::config::AgentConfig;

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
pub const API_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MAX_RETRIES: u32 = 2;

pub struct AnthropicAgent {
    cfg: AgentConfig,
    info: AgentInfo,
    client: reqwest::Client,
}

enum Auth {
    ApiKey(String),
    Bearer(String),
}

impl AnthropicAgent {
    pub fn new(cfg: AgentConfig, info: AgentInfo) -> Result<Self> {
        // Opus 5.5 turns can take minutes; keep the default timeout generous.
        let client = reqwest::Client::builder().timeout(timeout_of(&cfg, 600)).build()?;
        Ok(Self { cfg, info, client })
    }

    fn base(&self) -> String {
        self.cfg.base_url.clone().unwrap_or_else(|| DEFAULT_BASE_URL.into()).trim_end_matches('/').to_string()
    }

    fn model(&self) -> String {
        self.cfg.model.clone().unwrap_or_else(|| DEFAULT_MODEL.into())
    }

    fn auth(&self) -> Option<Auth> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let key_env = self.cfg.api_key_env.clone().unwrap_or_else(|| "ANTHROPIC_API_KEY".into());
        env(&key_env).map(Auth::ApiKey).or_else(|| env("ANTHROPIC_AUTH_TOKEN").map(Auth::Bearer))
    }

    fn request(&self, rb: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder> {
        let rb = rb.header("anthropic-version", API_VERSION);
        Ok(match self.auth() {
            Some(Auth::ApiKey(k)) => rb.header("x-api-key", k),
            Some(Auth::Bearer(t)) => rb.bearer_auth(t),
            None => anyhow::bail!(
                "no Claude credentials: set {} (or ANTHROPIC_AUTH_TOKEN)",
                self.cfg.api_key_env.as_deref().unwrap_or("ANTHROPIC_API_KEY")
            ),
        })
    }

    /// Token usage from a Messages API response.
    pub fn usage_of(v: &Value, limits: Option<crate::usage::RateLimits>) -> crate::usage::Usage {
        let u = &v["usage"];
        let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        crate::usage::Usage {
            input_tokens: n("input_tokens") + n("cache_creation_input_tokens"),
            output_tokens: n("output_tokens"),
            cached_tokens: n("cache_read_input_tokens"),
            cost_usd: None,
            model: v.get("model").and_then(Value::as_str).map(str::to_string),
            limits,
        }
    }

    /// Request body for one turn.
    pub fn body(&self, req: &AgentRequest) -> Value {
        let mut body = json!({
            "model": self.model(),
            "max_tokens": self.cfg.max_tokens.unwrap_or(16_000),
            "messages": [{"role": "user", "content": req.full_prompt()}],
            "output_config": {"effort": self.cfg.effort.clone().unwrap_or_else(|| "high".into())},
            "fallbacks": "default",
        });
        if let Some(s) = req.system.as_ref().or(self.cfg.system_prompt.as_ref()).filter(|s| !s.is_empty()) {
            body["system"] = json!(s);
        }
        body
    }

    /// Concatenate the `text` blocks of a Messages response (thinking blocks are skipped).
    pub fn response_text(v: &Value) -> Result<String> {
        match v.get("stop_reason").and_then(Value::as_str) {
            Some("refusal") => {
                let cat = v.pointer("/stop_details/category").and_then(Value::as_str).unwrap_or("unspecified");
                let why = v.pointer("/stop_details/explanation").and_then(Value::as_str).unwrap_or("");
                return Err(anyhow!("Claude declined the request (refusal, category {cat}) {why}"));
            }
            Some("max_tokens") => tracing::warn!("Claude response hit max_tokens; output is truncated"),
            _ => {}
        }
        let text: Vec<&str> = v
            .get("content")
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        if text.is_empty() {
            return Err(anyhow!("no text in Claude response: {v}"));
        }
        Ok(text.join("\n"))
    }
}

fn retryable(status: u16) -> bool {
    matches!(status, 408 | 409 | 429 | 500 | 502 | 503 | 504 | 529)
}

#[async_trait]
impl Agent for AnthropicAgent {
    fn info(&self) -> AgentInfo {
        self.info.clone()
    }

    async fn health(&self) -> Health {
        let url = format!("{}/v1/models/{}", self.base(), self.model());
        let rb = match self.request(self.client.get(&url).timeout(Duration::from_secs(10))) {
            Ok(rb) => rb,
            Err(e) => return Health::down(e.to_string()),
        };
        match rb.send().await {
            Ok(r) if r.status().is_success() => Health::up(format!("{} available", self.model())),
            Ok(r) => Health::down(format!("{url} -> {}", r.status())),
            Err(e) => Health::down(e.to_string()),
        }
    }

    async fn models(&self) -> Result<Vec<String>> {
        let url = format!("{}/v1/models?limit=1000", self.base());
        let r = self.request(self.client.get(&url).timeout(Duration::from_secs(15)))?.send().await?;
        let status = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            anyhow::bail!("{url} -> {status}: {}", v["error"]["message"].as_str().unwrap_or(""));
        }
        Ok(super::model_ids(&v))
    }

    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        let url = format!("{}/v1/messages", self.base());
        let body = self.body(&req);
        let mut attempt = 0;
        loop {
            let rb = self.request(self.client.post(&url).header("anthropic-beta", FALLBACK_BETA).json(&body))?;
            let resp = rb.send().await.with_context(|| format!("POST {url}"))?;
            let status = resp.status().as_u16();
            if retryable(status) && attempt < MAX_RETRIES {
                let wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(1 << attempt)
                    .min(30);
                attempt += 1;
                tracing::warn!("Claude API returned {status}; retrying in {wait}s ({attempt}/{MAX_RETRIES})");
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            let limits = crate::usage::RateLimits::from_headers(resp.headers());
            let v: Value = resp.json().await.unwrap_or(Value::Null);
            if !(200..300).contains(&status) {
                let kind = v.pointer("/error/type").and_then(Value::as_str).unwrap_or("error");
                let msg = v.pointer("/error/message").and_then(Value::as_str).unwrap_or("");
                anyhow::bail!("Claude API {status} {kind}: {msg}");
            }
            let output = Self::response_text(&v)?;
            return Ok(AgentResponse {
                agent_id: self.info.id.clone(),
                output,
                elapsed_ms: start.elapsed().as_millis(),
                raw: Some(json!({"model": v.get("model"), "usage": v.get("usage"), "stop_reason": v.get("stop_reason")})),
                usage: Some(Self::usage_of(&v, limits)),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentKind;

    fn agent() -> AnthropicAgent {
        let mut cfg = AgentConfig::new("claude", AgentKind::Anthropic);
        cfg.system_prompt = Some("be brief".into());
        let info = AgentInfo::from_config(&cfg, "test");
        AnthropicAgent::new(cfg, info).unwrap()
    }

    #[test]
    fn body_uses_current_defaults() {
        let b = agent().body(&AgentRequest::text("hi"));
        assert_eq!(b["model"], "claude-opus-5-5");
        assert_eq!(b["system"], "be brief");
        assert_eq!(b["output_config"]["effort"], "high");
        assert_eq!(b["fallbacks"], "default");
        assert!(b.get("temperature").is_none() && b.get("thinking").is_none());
    }

    #[test]
    fn extracts_text_and_handles_refusal() {
        let ok = json!({"stop_reason": "end_turn", "content": [{"type": "thinking", "thinking": ""}, {"type": "text", "text": "Hello"}]});
        assert_eq!(AnthropicAgent::response_text(&ok).unwrap(), "Hello");
        let refused = json!({"stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "cyber", "explanation": null}, "content": []});
        assert!(AnthropicAgent::response_text(&refused).unwrap_err().to_string().contains("cyber"));
    }
}

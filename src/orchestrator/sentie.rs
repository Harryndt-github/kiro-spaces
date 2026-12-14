//! Runtime for the local orchestration model **Sentie1.0-3B.F16.gguf**.
//!
//! The GGUF file is served by llama.cpp's `llama-server` (OpenAI-compatible,
//! supports JSON-schema constrained output). The hub spawns and supervises it
//! on demand, or uses an existing server when `orchestrator.endpoint` is set
//! (e.g. a llama-server on a GPU box, LM Studio, Ollama with the GGUF imported).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::agents::openai::{chat_completion, messages};
use crate::agents::process::which;
use crate::config::OrchestratorConfig;

#[derive(Debug, Clone, Serialize)]
pub struct SentieStatus {
    pub endpoint: String,
    pub model_path: String,
    pub model_present: bool,
    pub model_size_bytes: Option<u64>,
    pub server_bin: String,
    pub server_bin_found: bool,
    pub managed_process: bool,
    pub reachable: bool,
    pub enabled: bool,
}

pub struct SentieRuntime {
    cfg: OrchestratorConfig,
    model_path: PathBuf,
    child: Mutex<Option<Child>>,
    client: reqwest::Client,
}

impl SentieRuntime {
    pub fn new(cfg: OrchestratorConfig, model_path: PathBuf) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(cfg.request_timeout_secs))
            .build()
            .expect("http client");
        Self { cfg, model_path, child: Mutex::new(None), client }
    }

    pub fn config(&self) -> &OrchestratorConfig {
        &self.cfg
    }

    /// Base URL of the OpenAI-compatible API (`.../v1`).
    pub fn endpoint(&self) -> String {
        match &self.cfg.endpoint {
            Some(e) if !e.is_empty() => e.trim_end_matches('/').to_string(),
            _ => format!("http://{}:{}/v1", self.cfg.host, self.cfg.port),
        }
    }

    fn server_root(&self) -> String {
        self.endpoint().trim_end_matches("/v1").to_string()
    }

    pub async fn reachable(&self) -> bool {
        let health = format!("{}/health", self.server_root());
        match self.client.get(&health).timeout(Duration::from_secs(3)).send().await {
            Ok(r) if r.status().is_success() => true,
            // servers without /health: fall back to /v1/models
            _ => matches!(
                self.client.get(format!("{}/models", self.endpoint())).timeout(Duration::from_secs(3)).send().await,
                Ok(r) if r.status().is_success()
            ),
        }
    }

    pub async fn status(&self) -> SentieStatus {
        let meta = std::fs::metadata(&self.model_path).ok();
        SentieStatus {
            endpoint: self.endpoint(),
            model_path: self.model_path.display().to_string(),
            model_present: meta.is_some(),
            model_size_bytes: meta.map(|m| m.len()),
            server_bin: self.cfg.llama_server_bin.clone(),
            server_bin_found: which(&self.cfg.llama_server_bin).is_some(),
            managed_process: self.child.lock().await.is_some(),
            reachable: self.reachable().await,
            enabled: self.cfg.enabled,
        }
    }

    /// llama-server command line for the configured GGUF.
    pub fn server_args(&self) -> Vec<String> {
        let mut a = vec![
            "-m".into(),
            self.model_path.display().to_string(),
            "--alias".into(),
            self.cfg.model_alias.clone(),
            "--host".into(),
            self.cfg.host.clone(),
            "--port".into(),
            self.cfg.port.to_string(),
            "-c".into(),
            self.cfg.ctx_size.to_string(),
            "-ngl".into(),
            self.cfg.gpu_layers.to_string(),
            "--jinja".into(),
        ];
        if let Some(t) = self.cfg.threads {
            a.push("-t".into());
            a.push(t.to_string());
        }
        a.extend(self.cfg.extra_args.iter().cloned());
        a
    }

    /// Make sure a server is answering, spawning llama-server if allowed.
    pub async fn ensure_started(&self) -> Result<()> {
        if !self.cfg.enabled {
            bail!("orchestrator model disabled in config");
        }
        if self.reachable().await {
            return Ok(());
        }
        if self.cfg.endpoint.as_deref().is_some_and(|e| !e.is_empty()) {
            bail!("orchestrator endpoint {} is not reachable", self.endpoint());
        }
        if !self.cfg.autostart {
            bail!("llama-server not running at {} and autostart is off", self.endpoint());
        }
        if !self.model_path.is_file() {
            bail!(
                "GGUF model not found at {} — download Sentie1.0-3B.F16.gguf there or set orchestrator.model_path",
                self.model_path.display()
            );
        }
        if which(&self.cfg.llama_server_bin).is_none() {
            bail!("'{}' not found — install llama.cpp (llama-server) or set orchestrator.endpoint", self.cfg.llama_server_bin);
        }
        let mut guard = self.child.lock().await;
        if guard.is_none() {
            tracing::info!(model = %self.model_path.display(), "starting llama-server for Sentie");
            let child = Command::new(crate::agents::process::resolve_program(&self.cfg.llama_server_bin))
                .args(self.server_args())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            *guard = Some(child);
        }
        drop(guard);
        let deadline = Instant::now() + Duration::from_secs(self.cfg.startup_timeout_secs);
        while Instant::now() < deadline {
            if self.reachable().await {
                return Ok(());
            }
            if let Some(c) = self.child.lock().await.as_mut() {
                if let Ok(Some(st)) = c.try_wait() {
                    *self.child.lock().await = None;
                    bail!("llama-server exited during startup ({st})");
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        bail!("llama-server did not become ready within {}s", self.cfg.startup_timeout_secs)
    }

    pub async fn stop(&self) {
        if let Some(mut c) = self.child.lock().await.take() {
            let _ = c.kill().await;
        }
    }

    /// Plain chat turn.
    pub async fn chat(&self, system: Option<&str>, user: &str) -> Result<String> {
        self.ensure_started().await?;
        let body = json!({
            "model": self.cfg.model_alias,
            "messages": messages(system, user),
            "temperature": self.cfg.temperature,
            "max_tokens": self.cfg.max_tokens,
        });
        Ok(chat_completion(&self.client, &self.endpoint(), None, body).await?.0)
    }

    /// Chat turn whose output is constrained to `schema` (llama.cpp turns it into a grammar).
    pub async fn chat_json(&self, system: &str, user: &str, schema: &Value) -> Result<Value> {
        self.ensure_started().await?;
        let body = json!({
            "model": self.cfg.model_alias,
            "messages": messages(Some(system), user),
            "temperature": self.cfg.temperature,
            "max_tokens": self.cfg.max_tokens,
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "plan", "strict": true, "schema": schema}
            }
        });
        let (text, _) = chat_completion(&self.client, &self.endpoint(), None, body).await?;
        parse_json_loose(&text)
    }
}

/// Parse JSON that a small model may wrap in prose or code fences.
pub fn parse_json_loose(text: &str) -> Result<Value> {
    if let Ok(v) = serde_json::from_str(text.trim()) {
        return Ok(v);
    }
    let start = text.find('{').ok_or_else(|| anyhow!("no JSON object in model output"))?;
    let end = text.rfind('}').ok_or_else(|| anyhow!("no JSON object in model output"))?;
    serde_json::from_str(&text[start..=end]).map_err(|e| anyhow!("invalid JSON from model: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loose_json() {
        let v = parse_json_loose("Sure!\n```json\n{\"a\": 1}\n```").unwrap();
        assert_eq!(v["a"], 1);
    }

    #[test]
    fn server_args_contain_model() {
        let rt = SentieRuntime::new(OrchestratorConfig::default(), "/m/Sentie1.0-3B.F16.gguf".into());
        let a = rt.server_args();
        assert!(a.windows(2).any(|w| w[0] == "-m" && w[1].ends_with("Sentie1.0-3B.F16.gguf")));
        assert!(a.contains(&"--jinja".to_string()));
        assert_eq!(rt.endpoint(), "http://127.0.0.1:8088/v1");
    }

    #[tokio::test]
    async fn missing_model_is_reported() {
        let cfg = OrchestratorConfig { port: 1, ..Default::default() }; // nothing listens on port 1
        let rt = SentieRuntime::new(cfg, "/nonexistent/Sentie1.0-3B.F16.gguf".into());
        let e = rt.ensure_started().await.unwrap_err().to_string();
        assert!(e.contains("GGUF model not found"), "{e}");
        assert!(!rt.status().await.model_present);
    }
}

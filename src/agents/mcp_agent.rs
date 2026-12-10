//! Agent backed by an MCP server (stdio or Streamable HTTP). The connection is
//! opened lazily, kept alive, and re-opened after a failure.

use std::time::Instant;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::{timeout_of, Agent, AgentInfo, AgentRequest, AgentResponse, Health, ToolInfo};
use crate::config::{AgentConfig, AgentKind};
use crate::mcp::client::McpClient;
use crate::mcp::content_text;

pub struct McpAgent {
    cfg: AgentConfig,
    info: AgentInfo,
    conn: Mutex<Option<std::sync::Arc<McpClient>>>,
}

impl McpAgent {
    pub fn new(cfg: AgentConfig, info: AgentInfo) -> Self {
        Self { cfg, info, conn: Mutex::new(None) }
    }

    async fn client(&self) -> Result<std::sync::Arc<McpClient>> {
        let mut g = self.conn.lock().await;
        if let Some(c) = g.as_ref() {
            return Ok(c.clone());
        }
        let timeout = timeout_of(&self.cfg, 300);
        let c = match self.cfg.kind {
            AgentKind::McpStdio => {
                let cmd = self.cfg.command.as_deref().ok_or_else(|| anyhow!("mcp-stdio agent needs command"))?;
                McpClient::connect_stdio(cmd, &self.cfg.args, &self.cfg.env, self.cfg.workdir.as_deref(), timeout).await?
            }
            AgentKind::McpHttp => {
                let url = self.cfg.url.as_deref().ok_or_else(|| anyhow!("mcp-http agent needs url"))?;
                let mut headers = std::collections::BTreeMap::new();
                if let Some(k) = self.cfg.api_key_env.as_ref().and_then(|e| std::env::var(e).ok()) {
                    headers.insert("Authorization".to_string(), format!("Bearer {k}"));
                }
                McpClient::connect_http(url, headers, timeout).await?
            }
            _ => unreachable!(),
        };
        let c = std::sync::Arc::new(c);
        *g = Some(c.clone());
        Ok(c)
    }

    async fn reset(&self) {
        if let Some(c) = self.conn.lock().await.take() {
            c.close().await;
        }
    }

    /// Choose the tool and arguments for a request.
    fn resolve_call(&self, req: &AgentRequest, tools: &[ToolInfo]) -> Result<(String, Value)> {
        let name = req
            .tool
            .clone()
            .or_else(|| self.cfg.tool.clone())
            .or_else(|| (tools.len() == 1).then(|| tools[0].name.clone()))
            .ok_or_else(|| {
                anyhow!(
                    "agent '{}' exposes {} tools; set `tool` in its config or in the request ({})",
                    self.cfg.id,
                    tools.len(),
                    tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ")
                )
            })?;
        let args = match &req.arguments {
            Some(a) => a.clone(),
            None => {
                // Pick the prompt argument: configured name, else the first
                // required string property, else `prompt`.
                let arg = self.cfg.prompt_arg.clone().unwrap_or_else(|| {
                    tools
                        .iter()
                        .find(|t| t.name == name)
                        .and_then(|t| t.input_schema.get("required")?.as_array()?.first()?.as_str().map(str::to_string))
                        .unwrap_or_else(|| "prompt".into())
                });
                let mut a = match &self.cfg.tool_args {
                    Some(Value::Object(o)) => Value::Object(o.clone()),
                    _ => json!({}),
                };
                a[arg] = json!(req.full_prompt());
                a
            }
        };
        Ok((name, args))
    }
}

#[async_trait]
impl Agent for McpAgent {
    fn info(&self) -> AgentInfo {
        self.info.clone()
    }

    async fn health(&self) -> Health {
        match self.tools().await {
            Ok(t) => Health::up(format!("{} tools", t.len())),
            Err(e) => Health::down(e.to_string()),
        }
    }

    async fn tools(&self) -> Result<Vec<ToolInfo>> {
        let c = self.client().await?;
        match c.list_tools().await {
            Ok(t) => Ok(t),
            Err(e) => {
                self.reset().await;
                Err(e)
            }
        }
    }

    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        let tools = self.tools().await?;
        let (name, args) = self.resolve_call(&req, &tools)?;
        let c = self.client().await?;
        let r = match c.call_tool(&name, args).await {
            Ok(r) => r,
            Err(e) => {
                self.reset().await;
                return Err(e);
            }
        };
        let text = content_text(&r);
        if r.get("isError").and_then(Value::as_bool).unwrap_or(false) {
            anyhow::bail!("tool '{name}' failed: {text}");
        }
        Ok(AgentResponse { agent_id: self.info.id.clone(), output: text, elapsed_ms: start.elapsed().as_millis(), raw: Some(r), usage: None })
    }

    async fn shutdown(&self) {
        self.reset().await;
    }
}

//! MCP server core. Transport-agnostic `handle()` plus a stdio loop; the HTTP
//! transport is mounted by the web server at `/mcp`.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use super::{error, result, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR};

/// What the server exposes. Implemented by the hub.
#[async_trait]
pub trait McpHost: Send + Sync {
    fn server_name(&self) -> String;
    fn server_title(&self) -> String {
        self.server_name()
    }
    fn instructions(&self) -> String;
    async fn tool_defs(&self) -> Vec<Value>;
    /// Returns a JSON value; strings are sent as-is, other values pretty-printed.
    async fn call_tool(&self, name: &str, args: Value) -> Result<Value>;
    async fn prompt_defs(&self) -> Vec<Value> {
        vec![]
    }
    async fn get_prompt(&self, _name: &str, _args: Value) -> Result<Value> {
        anyhow::bail!("no prompts")
    }
    async fn resource_defs(&self) -> Vec<Value> {
        vec![]
    }
    async fn read_resource(&self, _uri: &str) -> Result<Value> {
        anyhow::bail!("no resources")
    }
}

#[derive(Clone)]
pub struct McpServer {
    host: Arc<dyn McpHost>,
}

impl McpServer {
    pub fn new(host: Arc<dyn McpHost>) -> Self {
        Self { host }
    }

    /// Handle one JSON-RPC message (or batch). Returns `None` for notifications.
    pub async fn handle(&self, msg: Value) -> Option<Value> {
        if let Value::Array(batch) = msg {
            let mut out = Vec::new();
            for m in batch {
                if let Some(r) = Box::pin(self.handle(m)).await {
                    out.push(r);
                }
            }
            return (!out.is_empty()).then_some(Value::Array(out));
        }
        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            // a response from the client: nothing to do
            return id.is_none().then_some(error(Value::Null, INVALID_REQUEST, "missing method"));
        };
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let Some(id) = id else {
            return None; // notification (e.g. notifications/initialized)
        };
        Some(match self.dispatch(method, params).await {
            Ok(v) => result(id, v),
            Err((code, m)) => error(id, code, m),
        })
    }

    async fn dispatch(&self, method: &str, params: Value) -> Result<Value, (i64, String)> {
        match method {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(super::PROTOCOL_VERSION);
                let version = if super::SUPPORTED_VERSIONS.contains(&requested) {
                    requested
                } else {
                    super::PROTOCOL_VERSION
                };
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {"listChanged": false},
                        "prompts": {"listChanged": false},
                        "resources": {"listChanged": false, "subscribe": false}
                    },
                    "serverInfo": {"name": self.host.server_name(), "title": self.host.server_title(), "version": env!("CARGO_PKG_VERSION")},
                    "instructions": self.host.instructions()
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": self.host.tool_defs().await})),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or((INVALID_PARAMS, "missing tool name".to_string()))?;
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let known = self.host.tool_defs().await.iter().any(|t| t["name"] == name);
                if !known {
                    return Err((INVALID_PARAMS, format!("unknown tool '{name}'")));
                }
                // Tool failures are reported in-band so the model can react.
                Ok(match self.host.call_tool(name, args).await {
                    Ok(v) => {
                        let text = match &v {
                            Value::String(s) => s.clone(),
                            other => serde_json::to_string_pretty(other).unwrap_or_default(),
                        };
                        let mut r = json!({"content": [{"type": "text", "text": text}], "isError": false});
                        if v.is_object() {
                            r["structuredContent"] = v;
                        }
                        r
                    }
                    Err(e) => json!({"content": [{"type": "text", "text": format!("Error: {e:#}")}], "isError": true}),
                })
            }
            "prompts/list" => Ok(json!({"prompts": self.host.prompt_defs().await})),
            "prompts/get" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                self.host.get_prompt(name, args).await.map_err(|e| (INVALID_PARAMS, e.to_string()))
            }
            "resources/list" => Ok(json!({"resources": self.host.resource_defs().await})),
            "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str).unwrap_or_default();
                self.host.read_resource(uri).await.map_err(|e| (INVALID_PARAMS, e.to_string()))
            }
            "logging/setLevel" => Ok(json!({})),
            other => Err((METHOD_NOT_FOUND, format!("method '{other}' not found"))),
        }
    }

    /// Serve newline-delimited JSON-RPC over the given streams (stdio for Kiro).
    pub async fn serve<R, W>(&self, reader: R, mut writer: W) -> Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let reply = match serde_json::from_str::<Value>(&line) {
                Ok(msg) => self.handle(msg).await,
                Err(e) => Some(error(Value::Null, PARSE_ERROR, e.to_string())),
            };
            if let Some(r) = reply {
                writer.write_all(format!("{r}\n").as_bytes()).await?;
                writer.flush().await?;
            }
        }
        Ok(())
    }

    pub async fn serve_stdio(&self) -> Result<()> {
        self.serve(tokio::io::stdin(), tokio::io::stdout()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;
    #[async_trait]
    impl McpHost for Echo {
        fn server_name(&self) -> String {
            "echo".into()
        }
        fn instructions(&self) -> String {
            "test".into()
        }
        async fn tool_defs(&self) -> Vec<Value> {
            vec![json!({"name": "echo", "description": "echo", "inputSchema": {"type": "object"}})]
        }
        async fn call_tool(&self, _name: &str, args: Value) -> Result<Value> {
            if args.get("fail").is_some() {
                anyhow::bail!("boom")
            }
            Ok(json!({"echo": args}))
        }
    }

    #[tokio::test]
    async fn initialize_list_and_call() {
        let s = McpServer::new(Arc::new(Echo));
        let init = s
            .handle(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}))
            .await
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(s.handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await.is_none());
        let list = s.handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await.unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], "echo");
        let call = s
            .handle(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"a":1}}}))
            .await
            .unwrap();
        assert_eq!(call["result"]["structuredContent"]["echo"]["a"], 1);
        let fail = s
            .handle(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"echo","arguments":{"fail":1}}}))
            .await
            .unwrap();
        assert_eq!(fail["result"]["isError"], true);
        let missing = s.handle(json!({"jsonrpc":"2.0","id":5,"method":"nope"})).await.unwrap();
        assert_eq!(missing["error"]["code"], METHOD_NOT_FOUND);
    }
}

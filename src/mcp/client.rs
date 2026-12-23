//! MCP client over stdio (spawned process) or Streamable HTTP.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex};

use super::{notification, request, PROTOCOL_VERSION};
use crate::agents::ToolInfo;

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

enum Transport {
    Stdio { child: Mutex<Child>, stdin: Arc<Mutex<ChildStdin>>, pending: Pending },
    Http { url: String, client: reqwest::Client, session: Mutex<Option<String>>, headers: BTreeMap<String, String> },
}

pub struct McpClient {
    transport: Transport,
    next_id: AtomicU64,
    timeout: Duration,
    pub server_info: Value,
}

impl McpClient {
    /// Spawn an MCP server process and complete the initialize handshake.
    pub async fn connect_stdio(
        program: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        workdir: Option<&Path>,
        timeout: Duration,
    ) -> Result<Self> {
        let mut cmd = Command::new(crate::agents::process::resolve_program(program));
        cmd.args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some(d) = workdir {
            cmd.current_dir(d);
        }
        let mut child = cmd.spawn().with_context(|| format!("spawning MCP server '{program}'"))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
        let stdout = child.stdout.take().unwrap();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));

        let p2 = pending.clone();
        let stdin2 = stdin.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                let has_method = msg.get("method").is_some();
                match (msg.get("id").and_then(Value::as_u64), has_method) {
                    // response to one of our requests
                    (Some(id), false) => {
                        if let Some(tx) = p2.lock().await.remove(&id) {
                            let _ = tx.send(msg);
                        }
                    }
                    // server -> client request: answer ping, refuse the rest
                    (_, true) if msg.get("id").is_some() => {
                        let id = msg["id"].clone();
                        let reply = if msg["method"] == "ping" {
                            super::result(id, json!({}))
                        } else {
                            super::error(id, super::METHOD_NOT_FOUND, "client does not support this request")
                        };
                        let mut w = stdin2.lock().await;
                        let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
                        let _ = w.flush().await;
                    }
                    _ => {} // notifications
                }
            }
            // EOF: fail all waiters
            p2.lock().await.clear();
        });

        let mut client = Self {
            transport: Transport::Stdio { child: Mutex::new(child), stdin, pending },
            next_id: AtomicU64::new(1),
            timeout,
            server_info: Value::Null,
        };
        client.initialize().await?;
        Ok(client)
    }

    /// Connect to a Streamable HTTP MCP endpoint.
    pub async fn connect_http(url: &str, headers: BTreeMap<String, String>, timeout: Duration) -> Result<Self> {
        let client = reqwest::Client::builder().timeout(timeout).build()?;
        let mut c = Self {
            transport: Transport::Http { url: url.to_string(), client, session: Mutex::new(None), headers },
            next_id: AtomicU64::new(1),
            timeout,
            server_info: Value::Null,
        };
        c.initialize().await?;
        Ok(c)
    }

    async fn initialize(&mut self) -> Result<()> {
        let res = self
            .call(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "kiro-spaces", "title": "OrchestraAI", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        self.server_info = res;
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = notification(method, params);
        match &self.transport {
            Transport::Stdio { stdin, .. } => {
                let mut w = stdin.lock().await;
                w.write_all(format!("{msg}\n").as_bytes()).await?;
                w.flush().await?;
            }
            Transport::Http { .. } => {
                self.http_post(&msg).await?;
            }
        }
        Ok(())
    }

    /// Send a request and return its `result` (or an error for a JSON-RPC error).
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let msg = request(id, method, params);
        let resp = match &self.transport {
            Transport::Stdio { stdin, pending, .. } => {
                let (tx, rx) = oneshot::channel();
                pending.lock().await.insert(id, tx);
                {
                    let mut w = stdin.lock().await;
                    w.write_all(format!("{msg}\n").as_bytes()).await?;
                    w.flush().await?;
                }
                match tokio::time::timeout(self.timeout, rx).await {
                    Ok(Ok(v)) => v,
                    Ok(Err(_)) => return Err(anyhow!("MCP server closed the connection during '{method}'")),
                    Err(_) => {
                        pending.lock().await.remove(&id);
                        return Err(anyhow!("MCP '{method}' timed out"));
                    }
                }
            }
            Transport::Http { .. } => self.http_post(&msg).await?.ok_or_else(|| anyhow!("empty HTTP response"))?,
        };
        if let Some(err) = resp.get("error") {
            return Err(anyhow!("MCP error on '{method}': {err}"));
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn http_post(&self, msg: &Value) -> Result<Option<Value>> {
        let Transport::Http { url, client, session, headers } = &self.transport else { unreachable!() };
        let mut rb = client
            .post(url)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .json(msg);
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        if let Some(s) = session.lock().await.clone() {
            rb = rb.header("Mcp-Session-Id", s);
        }
        let resp = rb.send().await.with_context(|| format!("POST {url}"))?;
        if let Some(s) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            *session.lock().await = Some(s.to_string());
        }
        let status = resp.status();
        if status.as_u16() == 202 || status.as_u16() == 204 {
            return Ok(None);
        }
        let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let body = resp.text().await?;
        if !status.is_success() {
            anyhow::bail!("MCP HTTP {status}: {body}");
        }
        if ctype.starts_with("text/event-stream") {
            let want = msg.get("id").cloned();
            return Ok(parse_sse_for_id(&body, want.as_ref()));
        }
        if body.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str(&body)?))
    }

    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let r = self.call("tools/list", params).await?;
            if let Some(arr) = r.get("tools").and_then(Value::as_array) {
                for t in arr {
                    tools.push(serde_json::from_value(t.clone())?);
                }
            }
            cursor = r.get("nextCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        self.call("tools/call", json!({"name": name, "arguments": arguments})).await
    }

    pub async fn close(&self) {
        if let Transport::Stdio { child, .. } = &self.transport {
            let _ = child.lock().await.kill().await;
        }
    }
}

/// Find the JSON-RPC response with `id` inside an SSE body.
pub fn parse_sse_for_id(body: &str, id: Option<&Value>) -> Option<Value> {
    let mut data = String::new();
    let mut found = None;
    let mut flush = |data: &mut String| {
        if !data.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                let matches = match id {
                    Some(id) => v.get("id") == Some(id),
                    None => true,
                };
                if matches && found.is_none() {
                    found = Some(v);
                }
            }
            data.clear();
        }
    };
    for line in body.lines() {
        if let Some(d) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(d.trim_start());
        } else if line.trim().is_empty() {
            flush(&mut data);
        }
    }
    flush(&mut data);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parsing_finds_matching_id() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"ok\":true}}\n\n";
        let v = parse_sse_for_id(body, Some(&json!(3))).unwrap();
        assert_eq!(v["result"]["ok"], true);
    }
}

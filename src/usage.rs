//! Token / call accounting per agent, budgets, and provider rate limits.
//!
//! Every call through a [`Metered`] agent is appended to `usage.jsonl` in the
//! data dir, so `kspaces serve` and one-off CLI commands share one ledger.
//! Remaining capacity comes from two places:
//! * provider rate-limit headers (Anthropic / OpenAI API agents), and
//! * per-agent budgets you set in `kspaces.toml` — the only measure for
//!   subscription CLIs (Claude Code, Codex, Antigravity, NotebookLM), whose
//!   plan quotas are not exposed to other programs.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agents::{Agent, AgentInfo, AgentRequest, AgentResponse, Health, ToolInfo};

/// Tokens (and cost when known) of one call.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// Input tokens served from a prompt cache (subset of or in addition to input, per provider).
    #[serde(default)]
    pub cached_tokens: u64,
    /// USD. For subscription CLIs this is the list-price equivalent, not a charge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<RateLimits>,
}

impl Usage {
    pub fn tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cached_tokens
    }
}

/// Provider rate-limit snapshot from response headers.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RateLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_remaining: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_remaining: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_limit: Option<u64>,
    /// When the token window resets, as the provider reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<String>,
}

impl RateLimits {
    /// Anthropic `anthropic-ratelimit-*` or OpenAI `x-ratelimit-*` headers.
    pub fn from_headers(h: &reqwest::header::HeaderMap) -> Option<Self> {
        let num = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
        let text = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(str::to_string);
        let r = if h.keys().any(|k| k.as_str().starts_with("anthropic-ratelimit-")) {
            RateLimits {
                tokens_remaining: num("anthropic-ratelimit-tokens-remaining").or_else(|| num("anthropic-ratelimit-input-tokens-remaining")),
                tokens_limit: num("anthropic-ratelimit-tokens-limit").or_else(|| num("anthropic-ratelimit-input-tokens-limit")),
                requests_remaining: num("anthropic-ratelimit-requests-remaining"),
                requests_limit: num("anthropic-ratelimit-requests-limit"),
                reset: text("anthropic-ratelimit-tokens-reset").or_else(|| text("anthropic-ratelimit-input-tokens-reset")),
            }
        } else {
            RateLimits {
                tokens_remaining: num("x-ratelimit-remaining-tokens"),
                tokens_limit: num("x-ratelimit-limit-tokens"),
                requests_remaining: num("x-ratelimit-remaining-requests"),
                requests_limit: num("x-ratelimit-limit-requests"),
                reset: text("x-ratelimit-reset-tokens"),
            }
        };
        (r != RateLimits::default()).then_some(r)
    }
}

/// Limits you set per agent; every field is optional.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub calls_5h: Option<u64>,
    pub calls_24h: Option<u64>,
    pub tokens_5h: Option<u64>,
    pub tokens_24h: Option<u64>,
    pub tokens_30d: Option<u64>,
    pub usd_30d: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Event {
    ts: DateTime<Utc>,
    agent: String,
    ok: bool,
    #[serde(flatten)]
    usage: Usage,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Totals {
    pub calls: u64,
    pub failed: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub tokens: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Remaining {
    pub label: String,
    pub used: f64,
    pub limit: f64,
    pub remaining: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentUsage {
    pub agent: String,
    pub last_5h: Totals,
    pub last_24h: Totals,
    pub last_30d: Totals,
    pub budget: Option<Budget>,
    /// One entry per budget field that is set.
    pub remaining: Vec<Remaining>,
    /// Latest provider rate limits and when they were seen.
    pub limits: Option<RateLimits>,
    pub limits_at: Option<DateTime<Utc>>,
    pub last_call: Option<DateTime<Utc>>,
    /// Why the router skips this agent right now.
    pub exhausted: Option<String>,
    pub has_quota_command: bool,
}

pub struct UsageTracker {
    path: PathBuf,
    budgets: BTreeMap<String, Budget>,
    quota_commands: BTreeMap<String, Vec<String>>,
    lock: Mutex<()>,
}

const KEEP_DAYS: i64 = 31;

impl UsageTracker {
    pub fn new(
        path: PathBuf,
        budgets: BTreeMap<String, Budget>,
        quota_commands: BTreeMap<String, Vec<String>>,
    ) -> Arc<Self> {
        let t = Arc::new(Self { path, budgets, quota_commands, lock: Mutex::new(()) });
        t.prune();
        t
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    pub fn record(&self, agent: &str, ok: bool, usage: Usage) {
        let ev = Event { ts: Utc::now(), agent: agent.to_string(), ok, usage };
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let line = match serde_json::to_string(&ev) {
            Ok(l) => l,
            Err(_) => return,
        };
        let res = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut f| writeln!(f, "{line}"));
        if let Err(e) = res {
            tracing::warn!("usage ledger {}: {e}", self.path.display());
        }
    }

    fn events(&self) -> Vec<Event> {
        let cutoff = Utc::now() - Duration::days(KEEP_DAYS);
        std::fs::read_to_string(&self.path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Event>(l).ok())
            .filter(|e| e.ts >= cutoff)
            .collect()
    }

    /// Drop events older than the retention window.
    fn prune(&self) {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(text) = std::fs::read_to_string(&self.path) else { return };
        let cutoff = Utc::now() - Duration::days(KEEP_DAYS);
        let kept: Vec<&str> = text
            .lines()
            .filter(|l| serde_json::from_str::<Event>(l).map(|e| e.ts >= cutoff).unwrap_or(false))
            .collect();
        if kept.len() != text.lines().count() {
            let mut out = kept.join("\n");
            if !out.is_empty() {
                out.push('\n');
            }
            let _ = std::fs::write(&self.path, out);
        }
    }

    fn totals(events: &[&Event], since: DateTime<Utc>) -> Totals {
        let mut t = Totals::default();
        for e in events.iter().filter(|e| e.ts >= since) {
            t.calls += 1;
            if !e.ok {
                t.failed += 1;
            }
            t.input_tokens += e.usage.input_tokens;
            t.output_tokens += e.usage.output_tokens;
            t.cached_tokens += e.usage.cached_tokens;
            t.tokens += e.usage.tokens();
            t.cost_usd += e.usage.cost_usd.unwrap_or(0.0);
        }
        t
    }

    fn summarize(&self, agent: &str, evs: &[&Event], now: DateTime<Utc>) -> AgentUsage {
        let last_5h = Self::totals(evs, now - Duration::hours(5));
        let last_24h = Self::totals(evs, now - Duration::hours(24));
        let last_30d = Self::totals(evs, now - Duration::days(30));
        let budget = self.budgets.get(agent).cloned();
        let mut remaining = Vec::new();
        if let Some(b) = &budget {
            let mut push = |label: &str, used: f64, limit: Option<f64>| {
                if let Some(limit) = limit {
                    remaining.push(Remaining { label: label.into(), used, limit, remaining: (limit - used).max(0.0) });
                }
            };
            push("calls / 5h", last_5h.calls as f64, b.calls_5h.map(|v| v as f64));
            push("calls / 24h", last_24h.calls as f64, b.calls_24h.map(|v| v as f64));
            push("tokens / 5h", last_5h.tokens as f64, b.tokens_5h.map(|v| v as f64));
            push("tokens / 24h", last_24h.tokens as f64, b.tokens_24h.map(|v| v as f64));
            push("tokens / 30d", last_30d.tokens as f64, b.tokens_30d.map(|v| v as f64));
            push("USD / 30d", last_30d.cost_usd, b.usd_30d);
        }
        let latest = evs.iter().rev().find(|e| e.usage.limits.is_some());
        let limits = latest.and_then(|e| e.usage.limits.clone());
        let limits_at = latest.map(|e| e.ts);
        let mut exhausted = remaining.iter().find(|r| r.remaining <= 0.0).map(|r| format!("budget reached: {}", r.label));
        if exhausted.is_none() {
            // A provider that just told us it has nothing left.
            if let (Some(l), Some(at)) = (&limits, limits_at) {
                if now - at < Duration::minutes(1) && (l.tokens_remaining == Some(0) || l.requests_remaining == Some(0)) {
                    exhausted = Some(format!("provider rate limit reached (resets {})", l.reset.clone().unwrap_or_default()));
                }
            }
        }
        AgentUsage {
            agent: agent.to_string(),
            last_5h,
            last_24h,
            last_30d,
            budget,
            remaining,
            limits,
            limits_at,
            last_call: evs.last().map(|e| e.ts),
            exhausted,
            has_quota_command: self.quota_commands.contains_key(agent),
        }
    }

    /// Usage for every agent in `agents` plus any agent seen in the ledger.
    pub fn report(&self, agents: &[String]) -> Vec<AgentUsage> {
        let events = self.events();
        let now = Utc::now();
        let mut by: BTreeMap<String, Vec<&Event>> = agents.iter().map(|a| (a.clone(), Vec::new())).collect();
        for e in &events {
            by.entry(e.agent.clone()).or_default().push(e);
        }
        by.iter().map(|(a, evs)| self.summarize(a, evs, now)).collect()
    }

    pub fn agent(&self, agent: &str) -> AgentUsage {
        let events = self.events();
        let evs: Vec<&Event> = events.iter().filter(|e| e.agent == agent).collect();
        self.summarize(agent, &evs, Utc::now())
    }

    /// Agents the router should skip, with the reason.
    pub fn exhausted(&self, agents: &[String]) -> BTreeMap<String, String> {
        if self.budgets.is_empty() && !self.path.exists() {
            return BTreeMap::new();
        }
        self.report(agents).into_iter().filter_map(|u| u.exhausted.map(|r| (u.agent, r))).collect()
    }

    /// Run the agent's `quota_command` (e.g. `nlm usage`) and return its output.
    pub async fn provider_quota(&self, agent: &str) -> Result<String> {
        let cmd = self
            .quota_commands
            .get(agent)
            .ok_or_else(|| anyhow::anyhow!("agent '{agent}' has no quota_command"))?;
        let (prog, args) = cmd.split_first().ok_or_else(|| anyhow::anyhow!("empty quota_command"))?;
        let out = crate::agents::process::run_capture(prog, args, &BTreeMap::new(), None, None, std::time::Duration::from_secs(30)).await?;
        let text = crate::agents::strip_ansi(&format!("{}{}", out.stdout, out.stderr));
        if !out.success() {
            anyhow::bail!("{prog} exited with {:?}: {}", out.code, text.trim());
        }
        Ok(text.trim().to_string())
    }
}

/// Records every call of the wrapped agent in the ledger.
pub struct Metered {
    inner: Arc<dyn Agent>,
    tracker: Arc<UsageTracker>,
}

impl Metered {
    pub fn wrap(inner: Arc<dyn Agent>, tracker: Arc<UsageTracker>) -> Arc<dyn Agent> {
        Arc::new(Self { inner, tracker })
    }
}

#[async_trait]
impl Agent for Metered {
    fn info(&self) -> AgentInfo {
        self.inner.info()
    }
    async fn health(&self) -> Health {
        self.inner.health().await
    }
    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse> {
        let id = self.inner.info().id;
        match self.inner.invoke(req).await {
            Ok(r) => {
                self.tracker.record(&id, true, r.usage.clone().unwrap_or_default());
                Ok(r)
            }
            Err(e) => {
                self.tracker.record(&id, false, Usage::default());
                Err(e)
            }
        }
    }
    async fn tools(&self) -> Result<Vec<ToolInfo>> {
        self.inner.tools().await
    }
    async fn models(&self) -> Result<Vec<String>> {
        self.inner.models().await
    }
    async fn shutdown(&self) {
        self.inner.shutdown().await
    }
}

// ── parsers for CLI output ────────────────────────────────────────────────

/// Claude Code `-p --output-format json`: `{"result": ..., "usage": {...}, "total_cost_usd": ...}`.
pub fn parse_claude_json(stdout: &str) -> Option<(String, Usage)> {
    let v: Value = serde_json::from_str(stdout.trim()).ok()?;
    let text = v.get("result")?.as_str()?.to_string();
    let u = &v["usage"];
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let model = v["modelUsage"].as_object().and_then(|m| m.keys().next().cloned());
    Some((
        text,
        Usage {
            input_tokens: n("input_tokens") + n("cache_creation_input_tokens"),
            output_tokens: n("output_tokens"),
            cached_tokens: n("cache_read_input_tokens"),
            cost_usd: v.get("total_cost_usd").and_then(Value::as_f64),
            model,
            limits: None,
        },
    ))
}

/// Codex `exec --json` JSONL: last `item.completed` agent message + summed `turn.completed.usage`.
pub fn parse_codex_jsonl(stdout: &str) -> Option<(String, Usage)> {
    let mut text = None;
    let mut usage = Usage::default();
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
        match v["type"].as_str() {
            Some("item.completed") if v["item"]["type"] == "agent_message" => {
                text = v["item"]["text"].as_str().map(str::to_string).or(text);
            }
            Some("turn.completed") => {
                let u = &v["usage"];
                let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                let cached = n("cached_input_tokens");
                usage.input_tokens += n("input_tokens").saturating_sub(cached);
                usage.cached_tokens += cached;
                usage.output_tokens += n("output_tokens");
            }
            _ => {}
        }
    }
    text.map(|t| (t, usage))
}

/// Any JSON object: text from `response`/`result`/`text`/`output`/`answer`, tokens from
/// the usual key names found anywhere in the document (Gemini-style stats included).
pub fn parse_generic_json(stdout: &str) -> Option<(String, Usage)> {
    let v: Value = serde_json::from_str(stdout.trim()).ok()?;
    let text = ["response", "result", "text", "output", "answer", "content"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))?
        .to_string();
    let mut u = Usage::default();
    fn walk(v: &Value, u: &mut Usage) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    if let Some(n) = x.as_u64() {
                        match k.as_str() {
                            "input_tokens" | "prompt_tokens" | "promptTokenCount" | "prompt" | "input" => u.input_tokens += n,
                            "output_tokens" | "completion_tokens" | "candidatesTokenCount" | "candidates" | "output" => {
                                u.output_tokens += n
                            }
                            "cached_tokens" | "cachedContentTokenCount" | "cached" => u.cached_tokens += n,
                            _ => {}
                        }
                    } else {
                        walk(x, u);
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, u)),
            _ => {}
        }
    }
    walk(&v, &mut u);
    Some((text, u))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker(dir: &std::path::Path, budget: Option<Budget>) -> Arc<UsageTracker> {
        let mut b = BTreeMap::new();
        if let Some(x) = budget {
            b.insert("a".to_string(), x);
        }
        UsageTracker::new(dir.join("usage.jsonl"), b, BTreeMap::new())
    }

    #[test]
    fn budgets_and_exhaustion() {
        let d = tempfile::tempdir().unwrap();
        let t = tracker(d.path(), Some(Budget { calls_5h: Some(2), tokens_24h: Some(1000), ..Default::default() }));
        t.record("a", true, Usage { input_tokens: 300, output_tokens: 100, ..Default::default() });
        let u = t.agent("a");
        assert_eq!(u.last_5h.calls, 1);
        assert_eq!(u.last_24h.tokens, 400);
        assert!(u.exhausted.is_none());
        let tok = u.remaining.iter().find(|r| r.label == "tokens / 24h").unwrap();
        assert_eq!(tok.remaining, 600.0);
        t.record("a", false, Usage::default());
        let ex = t.exhausted(&["a".into(), "b".into()]);
        assert_eq!(ex.get("a").map(String::as_str), Some("budget reached: calls / 5h"));
        assert!(!ex.contains_key("b"));
        // another process sees the same ledger
        let t2 = tracker(d.path(), None);
        assert_eq!(t2.agent("a").last_24h.calls, 2);
        assert_eq!(t2.agent("a").last_24h.failed, 1);
    }

    #[test]
    fn provider_limit_marks_agent() {
        let d = tempfile::tempdir().unwrap();
        let t = tracker(d.path(), None);
        let limits = RateLimits { tokens_remaining: Some(0), reset: Some("2026-12-10T10:00:00Z".into()), ..Default::default() };
        t.record("a", true, Usage { limits: Some(limits), ..Default::default() });
        assert!(t.agent("a").exhausted.unwrap().contains("rate limit"));
    }

    #[test]
    fn headers() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("anthropic-ratelimit-tokens-remaining", "1234".parse().unwrap());
        h.insert("anthropic-ratelimit-tokens-limit", "80000".parse().unwrap());
        h.insert("anthropic-ratelimit-tokens-reset", "2026-12-10T10:00:00Z".parse().unwrap());
        let r = RateLimits::from_headers(&h).unwrap();
        assert_eq!((r.tokens_remaining, r.tokens_limit), (Some(1234), Some(80000)));
        let mut o = reqwest::header::HeaderMap::new();
        o.insert("x-ratelimit-remaining-tokens", "999".parse().unwrap());
        o.insert("x-ratelimit-reset-tokens", "6m0s".parse().unwrap());
        let r = RateLimits::from_headers(&o).unwrap();
        assert_eq!((r.tokens_remaining, r.reset.as_deref()), (Some(999), Some("6m0s")));
        assert!(RateLimits::from_headers(&reqwest::header::HeaderMap::new()).is_none());
    }

    #[test]
    fn cli_parsers() {
        let c = r#"{"type":"result","result":"OK","total_cost_usd":0.0168,"usage":{"input_tokens":2,"cache_creation_input_tokens":2080,"cache_read_input_tokens":649,"output_tokens":4},"modelUsage":{"claude-opus-5-5":{}}}"#;
        let (t, u) = parse_claude_json(c).unwrap();
        assert_eq!(t, "OK");
        assert_eq!((u.input_tokens, u.cached_tokens, u.output_tokens), (2082, 649, 4));
        assert_eq!(u.model.as_deref(), Some("claude-opus-5-5"));

        let x = "{\"type\":\"thread.started\",\"thread_id\":\"t\"}\n{\"type\":\"item.completed\",\"item\":{\"id\":\"i\",\"type\":\"agent_message\",\"text\":\"Hi\"}}\n{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":100,\"cached_input_tokens\":40,\"output_tokens\":7}}";
        let (t, u) = parse_codex_jsonl(x).unwrap();
        assert_eq!(t, "Hi");
        assert_eq!((u.input_tokens, u.cached_tokens, u.output_tokens), (60, 40, 7));

        let g = r#"{"response":"Yo","stats":{"models":{"m":{"tokens":{"prompt":12,"candidates":3,"total":15}}}}}"#;
        let (t, u) = parse_generic_json(g).unwrap();
        assert_eq!(t, "Yo");
        assert_eq!((u.input_tokens, u.output_tokens), (12, 3));
    }
}

//! End-to-end tests: mock Sentie (llama-server API) + mock Microsoft Graph
//! Copilot + fake kiro-cli, the real `kspaces mcp` binary over stdio, and the
//! HTTP server (MCP endpoint, Teams webhook, Space proxy).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use kiro_spaces::agents::AgentRequest;
use kiro_spaces::config::HubConfig;
use kiro_spaces::hub::Hub;
use kiro_spaces::integrations::teams;
use kiro_spaces::mcp::client::McpClient;
use kiro_spaces::orchestrator::{StepStatus, TaskStatus};
use serde_json::{json, Value};

#[derive(Clone, Default)]
struct Mock {
    chat: Arc<Mutex<Vec<Value>>>,
    graph: Arc<Mutex<Vec<(String, Value)>>>,
    teams: Arc<Mutex<Vec<Value>>>,
}

async fn chat(State(m): State<Mock>, Json(body): Json<Value>) -> Json<Value> {
    m.chat.lock().unwrap().push(body.clone());
    let content = if body.get("response_format").is_some() {
        // planning request: use the agent ids the schema allows
        let ids = body.pointer("/response_format/json_schema/schema/properties/subtasks/items/properties/agent/enum").cloned().unwrap();
        assert!(ids.as_array().unwrap().iter().any(|i| i == "kiro"));
        json!({
            "rationale": "Kiro implements, Copilot announces in Teams",
            "subtasks": [
                {"id": "impl", "title": "Implement", "instruction": "Implement the health endpoint", "agent": "kiro", "depends_on": []},
                {"id": "announce", "title": "Announce", "instruction": "Announce the change to the team", "agent": "copilot-teams", "depends_on": ["impl"]},
                {"id": "review", "title": "Review", "instruction": "Review the change", "agent": "ecc-code-reviewer", "depends_on": ["impl"]}
            ]
        })
        .to_string()
    } else {
        let sys = body.pointer("/messages/0/content").and_then(Value::as_str).unwrap_or("");
        if sys.contains("Approval Criteria") {
            "ECC reviewer: no CRITICAL issues. Verdict: Approve".to_string()
        } else {
            "SENTIE SUMMARY: implemented, reviewed and announced".to_string()
        }
    };
    Json(json!({"choices": [{"message": {"role": "assistant", "content": content}}]}))
}

async fn graph_conv(State(m): State<Mock>, headers: axum::http::HeaderMap, Json(b): Json<Value>) -> Json<Value> {
    assert_eq!(headers.get("authorization").unwrap(), "Bearer graph-test-token");
    m.graph.lock().unwrap().push(("create".into(), b));
    Json(json!({"id": "conv-1"}))
}

async fn graph_chat(State(m): State<Mock>, Json(b): Json<Value>) -> Json<Value> {
    m.graph.lock().unwrap().push(("chat".into(), b.clone()));
    let text = b.pointer("/message/text").and_then(Value::as_str).unwrap_or("").to_string();
    Json(json!({"id": "conv-1", "messages": [{"text": text}, {"text": "Copilot: posted the announcement in #eng"}]}))
}

async fn teams_in(State(m): State<Mock>, Json(b): Json<Value>) -> &'static str {
    m.teams.lock().unwrap().push(b);
    "1"
}

async fn start_mock() -> (String, Mock) {
    let m = Mock::default();
    let app = Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/v1/models", get(|| async { Json(json!({"data": [{"id": "sentie-1.0-3b"}]})) }))
        .route("/v1/chat/completions", post(chat))
        .route("/beta/copilot/conversations", post(graph_conv))
        .route("/beta/copilot/conversations/conv-1/chat", post(graph_chat))
        .route("/teams/incoming", post(teams_in))
        .with_state(m.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), m)
}

fn fake_kiro(dir: &Path) -> String {
    let bin = dir.join("kiro-cli");
    std::fs::write(&bin, "#!/bin/sh\nfor last; do :; done\necho \"KIRO DONE: $(echo \"$last\" | head -n1)\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin.display().to_string()
}

fn config(dir: &Path, mock: &str, extra: &str) -> String {
    let kiro = fake_kiro(dir);
    format!(
        r#"
[server]
bind = "127.0.0.1:0"
spaces_dir = "spaces"
data_dir = "data"

[orchestrator]
endpoint = "{mock}/v1"
model_path = "models/Sentie1.0-3B.F16.gguf"

[harness]
personas = ["code-reviewer", "build-error-resolver"]

[teams]
outgoing_secret_env = "KS_TEST_TEAMS_SECRET"
incoming_webhook_env = "KS_TEST_TEAMS_URL"

[[agents]]
id = "kiro"
kind = "kiro-cli"
command = "{kiro}"
capabilities = ["code"]

[[agents]]
id = "copilot-teams"
kind = "copilot-teams"
base_url = "{mock}/beta"
token_env = "KS_TEST_GRAPH_TOKEN"
capabilities = ["teams"]
{extra}
"#
    )
}

async fn hub_with(dir: &Path, cfg_text: &str) -> Arc<Hub> {
    std::fs::write(dir.join("kspaces.toml"), cfg_text).unwrap();
    let cfg = HubConfig::load(Some(&dir.join("kspaces.toml"))).unwrap();
    Hub::new(cfg).await.unwrap()
}

fn set_env() {
    // Tests only ever set these to the same values and never remove them.
    std::env::set_var("KS_TEST_GRAPH_TOKEN", "graph-test-token");
    std::env::set_var("KS_TEST_TEAMS_SECRET", base64::engine::general_purpose::STANDARD.encode(b"teams-shared-secret"));
}

#[tokio::test]
async fn sentie_plans_and_routes_across_kiro_copilot_and_ecc() {
    set_env();
    let (mock, m) = start_mock().await;
    let d = tempfile::tempdir().unwrap();
    let hub = hub_with(d.path(), &config(d.path(), &mock, "")).await;

    let ids: Vec<String> = hub.registry.list().await.into_iter().map(|a| a.id).collect();
    for want in ["sentie", "kiro", "copilot-teams", "ecc-code-reviewer", "ecc-build-error-resolver"] {
        assert!(ids.contains(&want.to_string()), "missing {want} in {ids:?}");
    }

    let rec = hub.submit("Add a /health endpoint, review it and tell the team in Teams", "test", None, true, false).await;
    let r = rec.read().await;
    let plan = r.plan.as_ref().unwrap();
    assert_eq!(plan.planner, "sentie", "fallback: {:?}", plan.fallback_reason);
    assert_eq!(r.steps["impl"].status, StepStatus::Done);
    assert_eq!(r.steps["impl"].output, "KIRO DONE: Implement the health endpoint");
    assert_eq!(r.steps["announce"].output, "Copilot: posted the announcement in #eng");
    assert!(r.steps["review"].output.contains("Verdict: Approve"));
    assert_eq!(r.status, TaskStatus::Done);
    assert_eq!(r.synthesized_by.as_deref(), Some("sentie"));
    assert!(r.answer.as_ref().unwrap().contains("SENTIE SUMMARY"));

    // Copilot got Kiro's output as context (dependency edge)
    let graph = m.graph.lock().unwrap().clone();
    let chat_body = &graph.iter().find(|(k, _)| k == "chat").unwrap().1;
    assert!(chat_body.pointer("/message/text").unwrap().as_str().unwrap().contains("KIRO DONE"));
    // the planning call was schema-constrained
    assert!(m.chat.lock().unwrap().iter().any(|b| b["response_format"]["type"] == "json_schema"));
    // task log persisted
    let log = std::fs::read_to_string(d.path().join("data/tasks.jsonl")).unwrap();
    assert!(log.contains("KIRO DONE"), "{log}");
    hub.shutdown().await;
}

#[tokio::test]
async fn heuristic_fallback_when_model_unreachable() {
    set_env();
    let (mock, _m) = start_mock().await;
    let d = tempfile::tempdir().unwrap();
    // orchestrator points at a dead port
    let text = config(d.path(), &mock, "").replace(&format!("endpoint = \"{mock}/v1\""), "endpoint = \"http://127.0.0.1:9/v1\"");
    let hub = hub_with(d.path(), &text).await;
    let p = hub.plan("Implement the parser in Rust, then summarize the change for the Teams channel", None).await;
    assert_eq!(p.planner, "heuristic");
    assert!(p.fallback_reason.unwrap().contains("not reachable"));
    let agents: Vec<_> = p.subtasks.iter().map(|s| s.agent.as_str()).collect();
    assert_eq!(agents, vec!["kiro", "copilot-teams"]);
}

#[tokio::test]
async fn harness_review_and_debug_through_hub() {
    set_env();
    let (mock, m) = start_mock().await;
    let d = tempfile::tempdir().unwrap();
    let hub = hub_with(d.path(), &config(d.path(), &mock, "")).await;
    let diff = "+++ b/src/api.ts\n@@ -1,1 +1,2 @@\n+const password = \"hunter2hunter2\";\n";
    let r = hub
        .review(kiro_spaces::hub::ReviewParams { diff: Some(diff.into()), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(r.verdict, kiro_spaces::harness::review::Verdict::Block);
    assert_eq!(r.llm_agent.as_deref(), Some("ecc-code-reviewer"));
    assert!(r.llm_review.unwrap().contains("ECC reviewer"));

    let dbg = hub
        .debug(kiro_spaces::hub::DebugParams {
            command: "printf 'error[E0425]: cannot find value `x` in this scope\\n  --> src/main.rs:2:5\\n' >&2; exit 101".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!dbg.success);
    assert_eq!(dbg.diagnostics[0].code.as_deref(), Some("E0425"));
    assert_eq!(dbg.llm_agent.as_deref(), Some("ecc-build-error-resolver"));
    // the resolver prompt carried the parsed diagnostic
    let last = m.chat.lock().unwrap().last().cloned().unwrap();
    assert!(last.to_string().contains("src/main.rs:2:5"));
}

#[tokio::test]
async fn mcp_stdio_binary_and_mcp_agent() {
    set_env();
    let (mock, _m) = start_mock().await;
    let d = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_kspaces");
    // The hub registers *another* kspaces process as an MCP agent.
    let extra = format!(
        "\n[[agents]]\nid = \"inner-hub\"\nkind = \"mcp-stdio\"\ncommand = \"{bin}\"\nargs = [\"mcp\", \"--config\", \"{cfg}\"]\ntool = \"ecc_catalog\"\nprompt_arg = \"query\"\ncapabilities = [\"tools\"]\n",
        cfg = d.path().join("inner.toml").display()
    );
    std::fs::write(d.path().join("inner.toml"), config(d.path(), &mock, "")).unwrap();
    let hub = hub_with(d.path(), &config(d.path(), &mock, &extra)).await;

    // 1. drive the real binary as Kiro would
    let client = McpClient::connect_stdio(
        bin,
        &["mcp".into(), "--config".into(), d.path().join("inner.toml").display().to_string()],
        &BTreeMap::new(),
        None,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    assert_eq!(client.server_info["serverInfo"]["name"], "kiro-spaces");
    assert_eq!(client.server_info["serverInfo"]["title"], "OrchestraAI");
    let tools: Vec<String> = client.list_tools().await.unwrap().into_iter().map(|t| t.name).collect();
    for t in ["agents_list", "orchestrate", "plan_task", "harness_review", "harness_debug", "ecc_catalog", "teams_notify"] {
        assert!(tools.contains(&t.to_string()), "{t} missing");
    }
    let r = client.call_tool("agents_list", json!({})).await.unwrap();
    assert!(r["structuredContent"]["agents"].as_array().unwrap().iter().any(|a| a["id"] == "copilot-teams"));
    let r = client.call_tool("orchestrate", json!({"task": "ship it"})).await.unwrap();
    assert_eq!(r["structuredContent"]["status"], "done");
    let prompts = client.call("prompts/list", json!({})).await.unwrap();
    assert!(prompts["prompts"].as_array().unwrap().iter().any(|p| p["name"] == "ecc-code-review"));
    let res = client.call("resources/read", json!({"uri": "ecc://agent/code-reviewer"})).await.unwrap();
    assert!(res["contents"][0]["text"].as_str().unwrap().contains("Approval Criteria"));
    client.close().await;

    // 2. the outer hub reaches it as an MCP agent
    let out = hub.registry.invoke("inner-hub", AgentRequest::text("reviewer")).await.unwrap();
    assert!(out.output.contains("code-reviewer"), "{}", out.output);
    let tools = hub.registry.get("inner-hub").await.unwrap().tools().await.unwrap();
    assert!(tools.len() >= 10);
    hub.shutdown().await;
}

#[tokio::test]
async fn http_server_mcp_teams_and_space_proxy() {
    set_env();
    let (mock, m) = start_mock().await;
    let d = tempfile::tempdir().unwrap();
    // a Space with an app (python http.server) and one with an agent
    let app_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let sp = d.path().join("spaces/static-site");
    std::fs::create_dir_all(&sp).unwrap();
    std::fs::write(sp.join("index.html"), "hello from a space").unwrap();
    std::fs::write(
        sp.join("space.toml"),
        format!("[space]\ntitle='Static'\nemoji='🌐'\n[app]\ncommand='python3'\nargs=['-m','http.server','{app_port}','--bind','127.0.0.1']\nport={app_port}\n"),
    )
    .unwrap();
    let ag = d.path().join("spaces/shouter");
    std::fs::create_dir_all(&ag).unwrap();
    std::fs::write(ag.join("space.toml"), "[space]\n[agent]\nkind='process'\ncommand='tr'\nargs=['a-z','A-Z']\n").unwrap();

    let text = config(d.path(), &mock, "");
    let hub = hub_with(d.path(), &text).await;
    // teams incoming webhook -> mock
    std::env::set_var("KS_TEST_TEAMS_URL", format!("{mock}/teams/incoming"));

    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let app = kiro_spaces::web::router(hub.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let http = reqwest::Client::new();

    let st: Value = http.get(format!("{base}/api/status")).send().await.unwrap().json().await.unwrap();
    assert_eq!(st["orchestrator"]["reachable"], true);
    assert!(st["agents"].as_u64().unwrap() >= 6);
    assert!(http.get(&base).send().await.unwrap().text().await.unwrap().contains("OrchestraAI"));

    // space agent invoke through REST
    let r: Value = http.post(format!("{base}/api/agents/shouter/invoke")).json(&json!({"prompt": "hi"})).send().await.unwrap().json().await.unwrap();
    assert_eq!(r["output"], "HI");

    // MCP over Streamable HTTP
    let c = McpClient::connect_http(&format!("{base}/mcp"), BTreeMap::new(), Duration::from_secs(10)).await.unwrap();
    let plan = c.call_tool("plan_task", json!({"task": "x"})).await.unwrap();
    assert_eq!(plan["structuredContent"]["planner"], "sentie");

    // Space app lifecycle + proxy
    let s: Value = http.post(format!("{base}/api/spaces/static-site/start")).send().await.unwrap().json().await.unwrap();
    assert!(s["status"] == "starting" || s["status"] == "running");
    let mut body = String::new();
    for _ in 0..40 {
        if let Ok(r) = http.get(format!("{base}/spaces/static-site/app/index.html")).send().await {
            if r.status().is_success() {
                body = r.text().await.unwrap();
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(body, "hello from a space");
    // the card's "Open" link uses the bare app root with a trailing slash
    let root = http.get(format!("{base}/spaces/static-site/app/")).send().await.unwrap();
    assert!(root.status().is_success());
    assert_eq!(root.text().await.unwrap(), "hello from a space", "app root serves index.html");
    http.post(format!("{base}/api/spaces/static-site/stop")).send().await.unwrap();

    // Teams outgoing webhook: bad signature rejected, good one accepted
    let activity = json!({"type": "message", "text": "<at>Hub</at> implement login then announce it in Teams", "from": {"name": "Linh"}});
    let raw = serde_json::to_vec(&activity).unwrap();
    let bad = http.post(format!("{base}/integrations/teams/outgoing")).header("Authorization", "HMAC AAAA").body(raw.clone()).send().await.unwrap();
    assert_eq!(bad.status(), 401);
    let sig = teams::sign(&std::env::var("KS_TEST_TEAMS_SECRET").unwrap(), &raw).unwrap();
    let ok: Value = http
        .post(format!("{base}/integrations/teams/outgoing"))
        .header("Authorization", sig)
        .header("Content-Type", "application/json")
        .body(raw)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ok["text"].as_str().unwrap().contains("accepted from Linh"), "{ok}");
    // result is posted back to Teams as an Adaptive Card
    for _ in 0..40 {
        if !m.teams.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let cards = m.teams.lock().unwrap().clone();
    assert_eq!(cards[0]["attachments"][0]["content"]["type"], "AdaptiveCard");
    hub.shutdown().await;
}

// ── Claude + OpenAI + Gemini ───────────────────────────────────────────────

#[derive(Clone, Default)]
struct Llm {
    calls: Arc<Mutex<Vec<(String, axum::http::HeaderMap, Value)>>>,
}

fn last_user(body: &Value) -> String {
    body["messages"].as_array().and_then(|m| m.last()).and_then(|m| m["content"].as_str()).unwrap_or("").to_string()
}

async fn anthropic_messages(
    State(l): State<Llm>,
    headers: axum::http::HeaderMap,
    Json(b): Json<Value>,
) -> ([(&'static str, &'static str); 3], Json<Value>) {
    l.calls.lock().unwrap().push(("anthropic".into(), headers, b.clone()));
    let system = b["system"].as_str().unwrap_or("");
    let text = if system.contains("JSON Schema") {
        json!({
            "rationale": "GPT writes the code, Gemini researches, Claude reviews the code",
            "subtasks": [
                {"id": "code", "title": "Write", "instruction": "Write a slugify function in Rust", "agent": "openai", "depends_on": []},
                {"id": "research", "title": "Research", "instruction": "Summarize Unicode slug rules", "agent": "gemini", "depends_on": []},
                {"id": "review", "title": "Review", "instruction": "Review the slugify code", "agent": "claude", "depends_on": ["code"]}
            ]
        })
        .to_string()
    } else if system.contains("merge results") {
        "CLAUDE SYNTHESIS".to_string()
    } else {
        format!("CLAUDE REVIEW of [{}]", last_user(&b).contains("GPT CODE"))
    };
    (
        [
            ("anthropic-ratelimit-tokens-remaining", "79000"),
            ("anthropic-ratelimit-tokens-limit", "80000"),
            ("anthropic-ratelimit-tokens-reset", "2026-12-10T10:00:00Z"),
        ],
        Json(json!({
            "id": "msg_test", "type": "message", "role": "assistant", "model": b["model"],
            "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 3}
        })),
    )
}

async fn compat_chat(State(l): State<Llm>, headers: axum::http::HeaderMap, Json(b): Json<Value>) -> Json<Value> {
    let who = if b["model"].as_str().unwrap_or("").starts_with("gemini") { "gemini" } else { "openai" };
    l.calls.lock().unwrap().push((who.into(), headers, b.clone()));
    let text = if who == "gemini" { "GEMINI RESEARCH" } else { "GPT CODE: fn slugify() {}" };
    Json(json!({
        "choices": [{"message": {"role": "assistant", "content": text}}],
        "model": b["model"],
        "usage": {"prompt_tokens": 20, "completion_tokens": 8, "prompt_tokens_details": {"cached_tokens": 4}}
    }))
}

#[tokio::test]
async fn claude_plans_gpt_and_gemini_work_claude_merges() {
    set_env();
    std::env::set_var("KS_TEST_ANTHROPIC_KEY", "sk-ant-test");
    std::env::set_var("KS_TEST_OPENAI_KEY", "sk-openai-test");
    std::env::set_var("KS_TEST_GEMINI_KEY", "gemini-test");
    let l = Llm::default();
    let app = Router::new()
        .route("/v1/messages", post(anthropic_messages))
        .route("/v1/chat/completions", post(compat_chat))
        .route("/gemini/chat/completions", post(compat_chat))
        .route("/v1/models", get(|| async { Json(json!({"object": "list", "data": [{"id": "gpt-5"}]})) }))
        .route("/v1/models/{model}", get(|| async { Json(json!({"id": "claude-opus-5-5", "type": "model"})) }))
        .route(
            "/gemini/models",
            get(|| async { Json(json!({"object": "list", "data": [{"id": "models/gemini-flash-latest"}, {"id": "models/gemini-pro-latest"}]})) }),
        )
        .with_state(l.clone());
    let lis = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock = format!("http://{}", lis.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(lis, app).await.unwrap() });

    let d = tempfile::tempdir().unwrap();
    let extra = format!(
        r#"
[[agents]]
id = "claude"
kind = "anthropic"
base_url = "{mock}"
model = "claude-opus-5-5"
api_key_env = "KS_TEST_ANTHROPIC_KEY"
capabilities = ["review"]

[[agents]]
id = "openai"
kind = "openai"
base_url = "{mock}/v1"
model = "gpt-5"
api_key_env = "KS_TEST_OPENAI_KEY"
capabilities = ["code"]

[[agents]]
id = "gemini"
kind = "gemini"
base_url = "{mock}/gemini"
model = "gemini-flash-latest"
api_key_env = "KS_TEST_GEMINI_KEY"
capabilities = ["research"]
"#
    );
    // Sentie is unreachable; Claude is the fallback planner.
    let text = config(d.path(), &mock, &extra).replace(
        &format!("endpoint = \"{mock}/v1\""),
        "endpoint = \"http://127.0.0.1:9/v1\"\nfallback_planner = \"claude\"",
    );
    let hub = hub_with(d.path(), &text).await;
    let gem_agent = hub.registry.get("gemini").await.unwrap();
    assert_eq!(gem_agent.models().await.unwrap(), vec!["gemini-flash-latest", "gemini-pro-latest"]);
    let only = Some(vec!["claude".to_string(), "openai".to_string(), "gemini".to_string()]);
    let rec = hub.submit("Write a slugify function, research slug rules, review it", "test", only, true, false).await;
    let r = rec.read().await;
    let plan = r.plan.as_ref().unwrap();
    assert_eq!(plan.planner, "claude");
    assert!(plan.fallback_reason.as_deref().unwrap().contains("not reachable"));
    assert_eq!(r.steps["code"].output, "GPT CODE: fn slugify() {}");
    assert_eq!(r.steps["research"].output, "GEMINI RESEARCH");
    assert_eq!(r.steps["review"].output, "CLAUDE REVIEW of [true]", "review got GPT's code as context");
    assert_eq!(r.status, TaskStatus::Done);
    assert_eq!(r.synthesized_by.as_deref(), Some("claude"));
    assert_eq!(r.answer.as_deref(), Some("CLAUDE SYNTHESIS"));

    let calls = l.calls.lock().unwrap().clone();
    let ant = calls.iter().find(|(w, _, _)| w == "anthropic").unwrap();
    assert_eq!(ant.1["x-api-key"], "sk-ant-test");
    assert_eq!(ant.1["anthropic-version"], "2026-10-21");
    assert_eq!(ant.2["output_config"]["effort"], "high");
    assert!(ant.2.get("temperature").is_none());
    let oai = calls.iter().find(|(w, _, _)| w == "openai").unwrap();
    assert_eq!(oai.1["authorization"], "Bearer sk-openai-test");
    assert!(oai.2.get("temperature").is_none(), "temperature only when configured");
    let gem = calls.iter().find(|(w, _, _)| w == "gemini").unwrap();
    assert_eq!(gem.1["authorization"], "Bearer gemini-test");

    // usage ledger: Claude planned + reviewed + merged (3 calls), GPT and Gemini once each
    let rep = hub.usage_report().await;
    let u = |id: &str| rep.iter().find(|u| u.agent == id).unwrap().clone();
    assert_eq!(u("claude").last_24h.calls, 3);
    assert_eq!(u("claude").last_24h.output_tokens, 15);
    assert_eq!(u("claude").last_24h.cached_tokens, 9);
    assert_eq!(u("claude").limits.as_ref().unwrap().tokens_remaining, Some(79000));
    assert_eq!(u("openai").last_24h.input_tokens, 16);
    assert_eq!(u("gemini").last_24h.output_tokens, 8);
    hub.shutdown().await;
}

#[tokio::test]
async fn planner_chain_skips_unusable_planner_and_uses_cli_agent() {
    set_env();
    let (mock, _m) = start_mock().await;
    let d = tempfile::tempdir().unwrap();
    // A CLI-style agent: plans when asked for JSON, otherwise answers.
    let script = d.path().join("fake-cli.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
input=$(cat)
case "$input" in
  *"JSON Schema"*) echo '{"rationale":"one step","subtasks":[{"id":"a","title":"A","instruction":"Say hi","agent":"fake-cli","depends_on":[]}]}' ;;
  *) echo "FAKE-CLI: $(printf '%s' "$input" | tail -n 1)" ;;
esac
"#,
    )
    .unwrap();
    let extra = format!(
        r#"
[[agents]]
id = "claude"
kind = "anthropic"
base_url = "http://127.0.0.1:9"
model = "claude-opus-5-5"
api_key_env = "KS_TEST_NO_SUCH_KEY"

[[agents]]
id = "fake-cli"
kind = "process"
command = "sh"
args = ["{}"]
health_command = ["sh", "-c", "echo '{{\"loggedIn\": true}}'"]
health_expect = '"loggedIn":\s*true'
"#,
        script.display()
    );
    let text = config(d.path(), &mock, &extra).replace(
        &format!("endpoint = \"{mock}/v1\""),
        "endpoint = \"http://127.0.0.1:9/v1\"\nfallback_planner = \"claude, fake-cli\"",
    );
    let hub = hub_with(d.path(), &text).await;
    let h = hub.registry.get("fake-cli").await.unwrap().health().await;
    assert!(h.detail.contains("loggedIn"), "{}", h.detail);
    let only = Some(vec!["claude".to_string(), "fake-cli".to_string()]);
    let rec = hub.submit("Say hi", "test", only, true, false).await;
    let r = rec.read().await;
    let plan = r.plan.as_ref().unwrap();
    assert_eq!(plan.planner, "fake-cli", "{:?}", plan.fallback_reason);
    assert!(plan.fallback_reason.as_deref().unwrap().contains("no Claude credentials"));
    assert_eq!(r.steps["a"].output, "FAKE-CLI: Say hi");
    assert_eq!(r.status, TaskStatus::Done);
    hub.shutdown().await;
}

#[tokio::test]
async fn router_skips_agent_over_budget() {
    set_env();
    let (mock, _m) = start_mock().await;
    let d = tempfile::tempdir().unwrap();
    let extra = r#"
[[agents]]
id = "writer-a"
kind = "process"
command = "sh"
args = ["-c", "echo A"]
capabilities = ["docs"]
budget = { calls_24h = 1 }

[[agents]]
id = "writer-b"
kind = "process"
command = "sh"
args = ["-c", "echo B"]
capabilities = ["docs"]
"#;
    let text = config(d.path(), &mock, extra).replace(&format!("endpoint = \"{mock}/v1\""), "endpoint = \"http://127.0.0.1:9/v1\"");
    let hub = hub_with(d.path(), &text).await;
    let only = || Some(vec!["writer-a".to_string(), "writer-b".to_string()]);
    let first = hub.plan("Write the docs", only().as_deref()).await;
    assert_eq!(first.subtasks[0].agent, "writer-a");
    hub.registry.invoke("writer-a", AgentRequest::text("x")).await.unwrap();
    let u = hub.usage.agent("writer-a");
    assert_eq!(u.exhausted.as_deref(), Some("budget reached: calls / 24h"));
    let second = hub.plan("Write the docs", only().as_deref()).await;
    assert_eq!(second.subtasks[0].agent, "writer-b", "exhausted agent must be skipped");
}

#[tokio::test]
async fn persona_falls_back_and_router_skips_down_agents() {
    set_env();
    let (mock, _m) = start_mock().await;
    let d = tempfile::tempdir().unwrap();
    // Sentie is unreachable; personas run on `sentie` by default.
    let extra = r#"
[[agents]]
id = "helper"
kind = "process"
command = "sh"
args = ["-c", "echo HELPED"]
capabilities = ["docs"]

[[agents]]
id = "broken"
kind = "process"
command = "definitely-not-installed-xyz"
capabilities = ["docs"]
"#;
    let text = config(d.path(), &mock, extra).replace(
        &format!("endpoint = \"{mock}/v1\""),
        "endpoint = \"http://127.0.0.1:9/v1\"\nfallback_planner = \"helper\"",
    );
    let hub = hub_with(d.path(), &text).await;

    // persona: backend sentie is down → falls back to `helper`
    let h = hub.registry.get("ecc-code-reviewer").await.unwrap().health().await;
    assert!(h.detail.contains("→ using 'helper'"), "{}", h.detail);
    let r = hub.registry.invoke("ecc-code-reviewer", AgentRequest::text("review this")).await.unwrap();
    assert_eq!(r.output, "HELPED");
    assert_eq!(r.agent_id, "ecc-code-reviewer");

    // router: `broken` is down, so docs work goes to `helper`
    let down = hub.down_agents(&["broken".to_string(), "helper".to_string()]).await;
    assert!(down.contains_key("broken") && !down.contains_key("helper"), "{down:?}");
    let only = Some(vec!["broken".to_string(), "helper".to_string()]);
    let p = hub.plan("Write the docs", only.as_deref()).await;
    assert!(p.subtasks.iter().all(|s| s.agent == "helper"), "{:?}", p.subtasks);
}

async fn poll_task(http: &reqwest::Client, base: &str, id: &str, f: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        let t: Value = http.get(format!("{base}/api/tasks/{id}")).send().await.unwrap().json().await.unwrap();
        if f(&t) {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("task {id} never reached the expected state");
}

#[tokio::test]
async fn interactive_task_plan_approval_review_loop_and_connections() {
    set_env();
    let (mock, _m) = start_mock().await;
    let d = tempfile::tempdir().unwrap();
    let extra = r#"
[[agents]]
id = "writer"
kind = "process"
command = "tr"
args = ["a-z", "A-Z"]
capabilities = ["docs"]

[[agents]]
id = "critic"
kind = "process"
command = "sh"
args = ["-c", "if grep -q 'REVIEW FROM'; then echo APPROVED; else echo 'CHANGES REQUESTED'; echo '1. cite sources'; fi"]
capabilities = ["review"]

[[agents]]
id = "api-claude"
kind = "anthropic"
api_key_env = "KS_TEST_ONLY_ANTHROPIC_KEY"
enabled = false
"#;
    let text = config(d.path(), &mock, extra).replace(&format!("endpoint = \"{mock}/v1\""), "endpoint = \"http://127.0.0.1:9/v1\"");
    let hub = hub_with(d.path(), &text).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let app = kiro_spaces::web::router(hub.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let http = reqwest::Client::new();
    let ctl = |id: &str, body: Value| {
        let (http, url) = (http.clone(), format!("{base}/api/tasks/{id}/control"));
        async move { http.post(url).json(&body).send().await.unwrap() }
    };

    // 1. plan waits for approval
    let t: Value = http
        .post(format!("{base}/api/tasks"))
        .json(&json!({"task": "Write the docs", "agents": ["writer", "critic"], "mode": "approve_plan"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = t["id"].as_str().unwrap().to_string();
    let t = poll_task(&http, &base, &id, |t| t["status"] == "awaiting_approval").await;
    assert_eq!(t["plan"]["subtasks"][0]["agent"], "writer");
    assert_eq!(t["steps"]["s1"]["status"], "pending");
    assert_eq!(t["thread"][0]["kind"], "plan");

    // 2. the user adds a reviewer and a note, then approves
    let r = ctl(&id, json!({"action": "edit_step", "step": "s1", "patch": {"review_by": "critic"}})).await;
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let r = ctl(&id, json!({"action": "edit_step", "step": "s1", "patch": {"agent": "nobody"}})).await;
    assert_eq!(r.status(), 400, "unknown agents are rejected");
    ctl(&id, json!({"action": "message", "text": "mention the API"})).await;
    let r = ctl(&id, json!({"action": "approve_plan"})).await;
    assert!(r.status().is_success());

    // 3. writer ↔ critic loop until approved
    let t = poll_task(&http, &base, &id, |t| t["status"] == "done").await;
    let s1 = &t["steps"]["s1"];
    assert_eq!(s1["rounds"], 2, "{s1}");
    assert_eq!(s1["review"], "approved");
    assert!(s1["output"].as_str().unwrap().contains("MENTION THE API"), "user note reached the writer");
    let reviews: Vec<&Value> = t["thread"].as_array().unwrap().iter().filter(|m| m["kind"] == "review").collect();
    assert_eq!(reviews.len(), 2);
    assert_eq!(reviews[0]["from"], "critic");
    assert_eq!(reviews[0]["to"], "writer");
    assert!(t["thread"].as_array().unwrap().iter().any(|m| m["kind"] == "answer"));

    // 4. a follow-up step re-opens the finished task and runs it
    let r = ctl(&id, json!({"action": "add_step", "step": {"id": "", "title": "", "instruction": "shorten it", "agent": "writer", "depends_on": ["s1"]}})).await;
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let t = poll_task(&http, &base, &id, |t| t["status"] == "done" && t["steps"]["s2"]["status"] == "done").await;
    assert!(t["steps"]["s2"]["output"].as_str().unwrap().contains("SHORTEN IT"));
    assert_eq!(t["steps"]["s1"]["attempts"], 1, "s1 was not re-run");

    // 5. connections: save a key (never echoed back) and enable the agent
    let conns: Value = http.get(format!("{base}/api/connections")).send().await.unwrap().json().await.unwrap();
    let row = |c: &Value, id: &str| c.as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap();
    let api = row(&conns, "api-claude");
    assert_eq!(api["auth"], "api_key");
    assert_eq!(api["enabled"], false);
    assert_eq!(api["key_source"], Value::Null);
    let r = http.put(format!("{base}/api/connections/api-claude/key")).json(&json!({"value": "sk-test-secret"})).send().await.unwrap();
    assert!(r.status().is_success());
    let r = http.post(format!("{base}/api/connections/api-claude/enabled")).json(&json!({"enabled": true})).send().await.unwrap();
    assert!(r.status().is_success());
    let raw = http.get(format!("{base}/api/connections")).send().await.unwrap().text().await.unwrap();
    assert!(!raw.contains("sk-test-secret"), "keys are never returned");
    let conns: Value = serde_json::from_str(&raw).unwrap();
    let api = row(&conns, "api-claude");
    assert_eq!(api["key_source"], "saved");
    assert_eq!(api["enabled"], true);
    assert_eq!(api["registered"], true);
    assert!(hub.registry.get("api-claude").await.is_some());
    let w = row(&conns, "writer");
    assert_eq!(w["auth"], "none");
    assert_eq!(w["health"]["state"], "up");
}

// ---------------------------------------------------------------------------
// Autopilot: a real headless Chromium driven by a scripted brain agent
// ---------------------------------------------------------------------------

async fn start_shop() -> String {
    use axum::extract::Query;
    use axum::response::Html;
    let page = |body: String| Html(format!("<!doctype html><html><head><title>Kettle Shop</title></head><body>{body}</body></html>"));
    let app = Router::new()
        .route("/", get(move || async move { page("<h1>Kettle Shop</h1><form action='/search'><label for=q>Search products</label> <input id=q name=q type=search><button>Go</button></form>".into()) }))
        .route(
            "/search",
            get(move |Query(q): Query<BTreeMap<String, String>>| async move {
                let q = q.get("q").cloned().unwrap_or_default();
                page(format!("<h1>Results for {q}</h1><ul><li><a href='/product/1'>Steel kettle</a></li><li><a href='/product/2'>Teapot</a></li></ul>"))
            }),
        )
        .route(
            "/product/1",
            get(move || async move { page("<h1>Steel kettle</h1><p>Price: $25</p><form method=post action='/order'><input type=hidden name=item value=1><button>Place order</button></form>".into()) }),
        )
        .route("/order", post(move || async move { page("<h1>Thank you</h1><p>Order #42 confirmed</p>".into()) }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    base
}

#[tokio::test]
async fn autopilot_drives_a_real_browser_with_approval_questions_and_recipes() {
    use kiro_spaces::autopilot::{Control, RunStatus, StartRun};
    if kiro_spaces::autopilot::cdp::find_chrome().is_none() {
        eprintln!("skipping: no Chrome/Chromium on this machine");
        return;
    }
    set_env();
    let (mock, _m) = start_mock().await;
    let shop = start_shop().await;
    let d = tempfile::tempdir().unwrap();
    let brain = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/autopilot_brain.py");
    let extra = format!(
        r#"
[autopilot]
brain = "shopper"
headless = true
max_steps = 12
allowed_domains = ["127.0.0.1"]

[[autopilot.recipes]]
name = "kettle_price"
task = "Find the price of the {{item}}"
params = ["item"]
start_url = "{shop}/"
output = {{ price = "number" }}

[[agents]]
id = "shopper"
kind = "process"
command = "python3"
args = ["{}"]
"#,
        brain.display()
    );
    let text = config(d.path(), &mock, &extra).replace(&format!("endpoint = \"{mock}/v1\""), "endpoint = \"http://127.0.0.1:9/v1\"");
    let hub = hub_with(d.path(), &text).await;
    let ap = hub.autopilot.clone();
    let wait_status = |run: kiro_spaces::autopilot::SharedRun, want: RunStatus| async move {
        for _ in 0..300 {
            let r = run.read().await.clone();
            if r.status == want {
                return r;
            }
            assert!(!r.status.is_finished(), "run ended early: {:?} {:?}\n{:#?}", r.status, r.error, r.steps);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("run never reached {want:?}: {:#?}", run.read().await.steps);
    };

    // 1. full purchase: search, open product, extract, ask the user, approve the order
    let run = hub.autopilot_start(StartRun { task: "Buy the steel kettle".into(), start_url: Some(format!("{shop}/")), ..Default::default() }).await.unwrap();
    let id = run.read().await.id.to_string();
    let r = wait_status(run.clone(), RunStatus::AwaitingInput).await;
    assert_eq!(r.question.as_deref(), Some("Where should I ship it?"));
    assert_eq!(r.data["price"], 25, "extract saved the price before asking");
    ap.control(&id, Control::Reply { text: "ship_to: Hanoi office".into() }).await.unwrap();
    let r = wait_status(run.clone(), RunStatus::AwaitingApproval).await;
    let p = r.pending.clone().unwrap();
    assert!(p.reason.contains("Place order"), "{p:?}");
    assert!(r.url.ends_with("/product/1"), "{}", r.url);
    ap.control(&id, Control::Approve).await.unwrap();
    let r = ap.wait(&run, Duration::from_secs(60)).await;
    assert_eq!(r.status, RunStatus::Done, "{:?} {:#?}", r.error, r.steps);
    assert_eq!(r.data["order"], "42");
    assert_eq!(r.data["price"], 25);
    assert_eq!(r.answer.as_deref(), Some("Ordered the kettle"));
    let actions: Vec<&str> = r.steps.iter().map(|s| s.action["action"].as_str().unwrap()).collect();
    assert_eq!(actions, vec!["type", "click", "extract", "ask_user", "click", "done"]);
    assert!(r.steps[0].result.contains("pressed Enter → now at"), "{}", r.steps[0].result);
    assert!(r.notes.iter().any(|n| n.contains("Hanoi office")));
    assert!(r.shots >= 6);
    let jpg = std::fs::read(ap.shot_path(&id, r.shots)).unwrap();
    assert_eq!(&jpg[..3], &[0xFF, 0xD8, 0xFF], "screenshots are JPEGs");

    // 2. the user denies the order: the brain is told and stops
    let run = hub.autopilot_start(StartRun { task: "Buy the steel kettle".into(), start_url: Some(format!("{shop}/")), ..Default::default() }).await.unwrap();
    let id2 = run.read().await.id.to_string();
    wait_status(run.clone(), RunStatus::AwaitingInput).await;
    ap.control(&id2, Control::Reply { text: "ship_to: home".into() }).await.unwrap();
    wait_status(run.clone(), RunStatus::AwaitingApproval).await;
    ap.control(&id2, Control::Deny { note: Some("too expensive".into()) }).await.unwrap();
    let r = ap.wait(&run, Duration::from_secs(60)).await;
    assert_eq!(r.status, RunStatus::Done);
    assert_eq!(r.data["declined"], true);
    assert!(r.steps.iter().any(|s| !s.ok && s.result.contains("did not allow this action: too expensive")));

    // 3. stop while waiting for an answer
    let run = hub.autopilot_start(StartRun { task: "Buy the steel kettle".into(), start_url: Some(format!("{shop}/")), ..Default::default() }).await.unwrap();
    let id3 = run.read().await.id.to_string();
    wait_status(run.clone(), RunStatus::AwaitingInput).await;
    ap.control(&id3, Control::Stop).await.unwrap();
    let r = ap.wait(&run, Duration::from_secs(20)).await;
    assert_eq!(r.status, RunStatus::Stopped);

    // 4. a recipe called like an API over HTTP, plus screenshots over HTTP
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let app = kiro_spaces::web::router(hub.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let http = reqwest::Client::new();
    let out: Value = http.post(format!("{base}/api/autopilot/recipes/kettle_price/run")).json(&json!({"params": {"item": "kettle"}})).send().await.unwrap().json().await.unwrap();
    assert_eq!(out["status"], "done", "{out}");
    assert_eq!(out["data"]["price"], 25);
    let r = http.post(format!("{base}/api/autopilot/recipes/kettle_price/run")).json(&json!({})).send().await.unwrap();
    assert_eq!(r.status(), 400, "missing parameter is rejected");
    let shot = http.get(format!("{base}/api/autopilot/runs/{id}/shot/latest")).send().await.unwrap();
    assert_eq!(shot.headers()["content-type"], "image/jpeg");

    // 5. outside the allowed domains is refused
    let e = hub.autopilot_start(StartRun { task: "x".into(), start_url: Some("https://example.com".into()), ..Default::default() }).await;
    assert!(e.is_err());
    hub.shutdown().await;
}

#[tokio::test]
async fn autopilot_driver_answers_dialogs_and_runs_time_out_without_an_answer() {
    use kiro_spaces::autopilot::cdp::{find_chrome, Browser, LaunchOptions};
    use kiro_spaces::autopilot::{RunStatus, StartRun};
    if find_chrome().is_none() {
        eprintln!("skipping: no Chrome/Chromium on this machine");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let b = Browser::start(&LaunchOptions { headless: true, user_data_dir: d.path().join("profile"), width: 800, height: 600, ..Default::default() }).await.unwrap();
    let page = b.new_page().await.unwrap();
    page.goto("data:text/html,<button id=b style='width:200px;height:80px' onclick=\"alert('hi');document.title=confirm('Really delete?')?'yes':'no'\">x</button>").await.unwrap();
    let click = || async {
        page.click_at(100.0, 40.0).await.unwrap();
        for _ in 0..50 {
            let t = page.eval("document.title").await.unwrap();
            if t == "yes" || t == "no" {
                return t;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("dialogs were not answered");
    };
    page.allow_confirm(false);
    assert_eq!(click().await, "no", "unapproved confirm() is dismissed");
    let log = page.take_dialogs();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(log[0].contains("alert") && log[0].contains("accepted"));
    assert!(log[1].contains("Really delete?") && log[1].contains("dismissed"));
    page.allow_confirm(true);
    assert_eq!(click().await, "yes", "approved confirm() is accepted");
    page.close().await;
    b.close().await;

    // a run that waits for an answer stops after wait_timeout_secs
    set_env();
    let (mock, _m) = start_mock().await;
    let shop = start_shop().await;
    let brain = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/autopilot_brain.py");
    let extra = format!("\n[autopilot]\nbrain = \"shopper\"\nheadless = true\nwait_timeout_secs = 2\n\n[[agents]]\nid = \"shopper\"\nkind = \"process\"\ncommand = \"python3\"\nargs = [\"{}\"]\n", brain.display());
    let text = config(d.path(), &mock, &extra).replace(&format!("endpoint = \"{mock}/v1\""), "endpoint = \"http://127.0.0.1:9/v1\"");
    let hub = hub_with(d.path(), &text).await;
    let run = hub.autopilot_start(StartRun { task: "Buy the steel kettle".into(), start_url: Some(format!("{shop}/")), ..Default::default() }).await.unwrap();
    let r = hub.autopilot.wait(&run, Duration::from_secs(60)).await;
    assert_eq!(r.status, RunStatus::Stopped, "{:?} {:#?}", r.error, r.steps);
    assert!(r.error.as_deref().unwrap_or("").contains("no answer from you"), "{:?}", r.error);
    hub.shutdown().await;
}

/// A stand-in for Microsoft 365 Copilot Chat: a message box, an echo of the
/// prompt, an answer streamed in pieces with a "Stop generating" button.
async fn start_copilot_page() -> String {
    use axum::response::{Html, Redirect};
    let chat = r#"<!doctype html><html><body><h1>Copilot</h1><div id="log"><p>How can I help?</p></div>
<button id="stop" style="display:none">Stop generating</button>
<textarea id="box" style="width:400px;height:60px"></textarea>
<script>
const box = document.getElementById('box'), log = document.getElementById('log'), stop = document.getElementById('stop');
box.addEventListener('keydown', e => {
  if (e.key !== 'Enter') return;
  e.preventDefault();
  const q = box.value; box.value = '';
  log.insertAdjacentHTML('beforeend', '<p class="me"></p>'); log.lastChild.textContent = q;
  const ans = document.createElement('p'); ans.className = 'copilot'; log.appendChild(ans);
  stop.style.display = 'inline';
  const words = ('Copilot answer: the request had ' + q.length + ' characters. Have a nice day.').split(' ');
  let i = 0;
  const t = setInterval(() => { ans.textContent += (i ? ' ' : '') + words[i++]; if (i >= words.length) { clearInterval(t); setTimeout(() => stop.style.display = 'none', 1500); } }, 250);
});
</script></body></html>"#;
    let app = Router::new()
        .route("/chat", get(move || async move { Html(chat) }))
        .route("/needs-login", get(|| async { Redirect::temporary("/login?next=chat") }))
        .route("/login", get(|| async { Html("<html><body><p>Sign in to your account</p></body></html>") }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn copilot_through_the_teams_chat_page_and_the_assistant_routes_messages() {
    use kiro_spaces::agents::{AgentRequest, HealthState};
    if kiro_spaces::autopilot::cdp::find_chrome().is_none() {
        eprintln!("skipping: no Chrome/Chromium on this machine");
        return;
    }
    set_env();
    let d = tempfile::tempdir().unwrap();
    let (mock, _m) = start_mock().await;
    let copilot = start_copilot_page().await;
    let shop = start_shop().await;
    std::env::set_var("KS_TEST_SHOP", &shop);
    let brain = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/assistant_brain.py");
    let extra = format!(
        "\n[autopilot]\nbrain = \"desk\"\nheadless = true\n\n[[agents]]\nid = \"desk\"\nkind = \"process\"\ncommand = \"python3\"\nargs = [\"{}\"]\n\n\
         [[agents]]\nid = \"copilot-web\"\nkind = \"copilot-teams\"\nmode = \"browser\"\nurl = \"{copilot}/chat\"\n\n\
         [[agents]]\nid = \"copilot-out\"\nkind = \"copilot-teams\"\nmode = \"browser\"\nurl = \"{copilot}/needs-login\"\ntimeout_secs = 20\n",
        brain.display()
    );
    let text = config(d.path(), &mock, &extra).replace(&format!("endpoint = \"{mock}/v1\""), "endpoint = \"http://127.0.0.1:9/v1\"");
    let hub = hub_with(d.path(), &text).await;

    // Copilot in browser mode: not signed in yet, answers, then reports signed in
    let cop = hub.registry.get("copilot-web").await.unwrap();
    assert_eq!(cop.health().await.state, HealthState::Down);
    let conns = hub.connections().await;
    let row = conns.iter().find(|c| c["id"] == "copilot-web").unwrap();
    assert_eq!(row["auth"], "browser", "{row}");
    let r = hub.registry.invoke("copilot-web", AgentRequest::text("Summarise the Q3 report")).await.unwrap();
    assert_eq!(r.output, "Copilot answer: the request had 23 characters. Have a nice day.", "{}", r.output);
    assert_eq!(cop.health().await.state, HealthState::Up);
    // a sign-in page is reported as such
    let e = hub.registry.invoke("copilot-out", AgentRequest::text("hi")).await.unwrap_err();
    assert!(format!("{e:#}").contains("not signed in"), "{e:#}");

    // Kiro Enterprise settings from the Connections page change its sign-in command
    hub.set_settings("kiro", kiro_spaces::hub::AgentSettings { kiro_start_url: Some("https://d-1.awsapps.com/start".into()), kiro_region: Some("eu-west-1".into()), mode: None }).await.unwrap();
    let conns = hub.connections().await;
    let kiro = conns.iter().find(|c| c["id"] == "kiro").unwrap();
    assert_eq!(kiro["login"]["command"][3], "pro", "{kiro}");
    assert_eq!(kiro["settings"]["kiro_region"], "eu-west-1");
    assert!(hub.set_settings("kiro", kiro_spaces::hub::AgentSettings { kiro_start_url: Some("http://evil".into()), ..Default::default() }).await.is_err());

    // the assistant: a reply, and a browser task that finishes with data
    let r = hub.assistant("hello", &[]).await.unwrap();
    assert_eq!(r["mode"], "reply");
    assert_eq!(r["router"], "desk");
    let r = hub.assistant("how much is the steel kettle?", &[]).await.unwrap();
    assert_eq!(r["mode"], "autopilot", "{r}");
    let run = hub.autopilot.get(r["run_id"].as_str().unwrap()).await.unwrap();
    let done = hub.autopilot.wait(&run, Duration::from_secs(60)).await;
    assert_eq!(done.data["price"], 25, "{:?}", done.error);
    let r = hub.assistant("write a summary", &[]).await.unwrap();
    assert_eq!(r["mode"], "orchestrate");
    assert!(hub.task(r["task_id"].as_str().unwrap()).await.is_some());
    hub.shutdown().await;
}

/// Copilot inside Teams: the chat is a cross-site iframe that opens from the
/// navigation, next to a message box for a person that must stay untouched.
#[tokio::test]
async fn copilot_app_in_teams_is_used_without_touching_other_chats() {
    use axum::response::Html;
    use kiro_spaces::agents::{AgentRequest, HealthState};
    if kiro_spaces::autopilot::cdp::find_chrome().is_none() {
        eprintln!("skipping: no Chrome/Chromium on this machine");
        return;
    }
    set_env();
    let copilot = Html(
        r#"<!doctype html><html><body><button id="new">New</button><div id="log">My earlier conversation</div>
<div id="box" contenteditable="true" role="textbox" aria-label="Message Copilot" style="width:300px;height:40px"></div><p>AI-generated content may be incorrect</p>
<script>
const box = document.getElementById('box'), log = document.getElementById('log'); let fresh = false;
document.getElementById('new').onclick = () => { log.textContent = ''; fresh = true; };
box.addEventListener('keydown', e => { if (e.key !== 'Enter') return; e.preventDefault();
  const q = box.innerText; box.innerText = ''; const a = document.createElement('p'), m = document.createElement('p');
  m.textContent = q; log.append(m, a); setTimeout(() => a.textContent = (fresh ? 'new chat' : 'OLD CHAT') + ', got ' + q.length, 700); });
</script></body></html>"#,
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let touched = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let t2 = touched.clone();
    // 127.0.0.1 and localhost are different sites, so the iframe gets its own process
    let teams = Html(format!(
        r#"<!doctype html><html><body style="margin:0"><button aria-label="Copilot" onclick="document.getElementById('app').innerHTML='<iframe src=http://localhost:{port}/copilot style=&quot;margin:60px 0 0 200px;width:600px;height:400px&quot;></iframe>'">C</button>
<div id="app"></div><div contenteditable="true" role="textbox" aria-label="Type a message to Lan" style="width:300px;height:40px" oninput="fetch('/touched')" onfocus="fetch('/touched')"></div></body></html>"#
    ));
    let app = Router::new()
        .route("/teams", get(move || async move { teams }))
        .route("/copilot", get(move || async move { copilot }))
        .route("/touched", get(move || async move { t2.fetch_add(1, std::sync::atomic::Ordering::SeqCst); "" }));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let d = tempfile::tempdir().unwrap();
    let (mock, _m) = start_mock().await;
    let extra = format!("\n[[agents]]\nid = \"cop-teams\"\nkind = \"copilot-teams\"\nmode = \"teams\"\nurl = \"http://127.0.0.1:{port}/teams\"\n");
    let text = config(d.path(), &mock, &extra).replace(&format!("endpoint = \"{mock}/v1\""), "endpoint = \"http://127.0.0.1:9/v1\"");
    let hub = hub_with(d.path(), &text).await;
    let r = hub.registry.invoke("cop-teams", AgentRequest::text("Summarise the Q3 report")).await.unwrap();
    assert_eq!(r.output, "new chat, got 23");
    assert_eq!(touched.load(std::sync::atomic::Ordering::SeqCst), 0, "the chat with a person was touched");
    assert_eq!(hub.registry.get("cop-teams").await.unwrap().health().await.state, HealthState::Up);
    hub.shutdown().await;
}

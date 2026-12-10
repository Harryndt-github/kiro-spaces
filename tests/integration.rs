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
    assert!(http.get(&base).send().await.unwrap().text().await.unwrap().contains("Kiro Spaces"));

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

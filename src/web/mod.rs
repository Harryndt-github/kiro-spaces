//! Web console + REST API + MCP Streamable HTTP endpoint + Teams webhook.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agents::AgentRequest;
use crate::harness::ecc::EccKind;
use crate::hub::{DebugParams, Hub, HubMcp, ReviewParams};
use crate::integrations::teams;
use crate::mcp::server::McpServer;

const INDEX_HTML: &str = include_str!("index.html");

#[derive(Clone)]
pub struct AppState {
    pub hub: Arc<Hub>,
    pub mcp: McpServer,
    pub token: Option<String>,
    pub proxy: reqwest::Client,
}

pub struct ApiError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        ApiError(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, Json(json!({"error": format!("{:#}", self.0)}))).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

pub fn router(hub: Arc<Hub>) -> Router {
    let token = hub.cfg.server.api_token_env.as_ref().and_then(|e| std::env::var(e).ok()).filter(|t| !t.is_empty());
    let state = AppState {
        mcp: McpServer::new(Arc::new(HubMcp(hub.clone()))),
        hub,
        token,
        proxy: reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("client"),
    };
    let protected = Router::new()
        .route("/api/status", get(status))
        .route("/api/reload", post(reload))
        .route("/api/agents", get(agents))
        .route("/api/agents/{id}/health", get(agent_health))
        .route("/api/agents/{id}/tools", get(agent_tools))
        .route("/api/agents/{id}/invoke", post(agent_invoke))
        .route("/api/usage", get(usage))
        .route("/api/usage/{id}/quota", get(usage_quota))
        .route("/api/spaces", get(spaces))
        .route("/api/spaces/{id}/start", post(space_start))
        .route("/api/spaces/{id}/stop", post(space_stop))
        .route("/api/spaces/{id}/logs", get(space_logs))
        .route("/api/plan", post(plan))
        .route("/api/tasks", get(tasks).post(submit))
        .route("/api/tasks/{id}", get(task))
        .route("/api/tasks/{id}/control", post(task_control))
        .route("/api/autopilot", get(autopilot_overview))
        .route("/api/autopilot/runs", post(autopilot_start))
        .route("/api/autopilot/runs/{id}", get(autopilot_run))
        .route("/api/autopilot/runs/{id}/control", post(autopilot_control))
        .route("/api/autopilot/runs/{id}/shot/{n}", get(autopilot_shot))
        .route("/api/autopilot/recipes", get(autopilot_recipes).post(autopilot_recipe_save))
        .route("/api/autopilot/recipes/{name}", axum::routing::delete(autopilot_recipe_delete))
        .route("/api/autopilot/recipes/{name}/run", post(autopilot_recipe_run))
        .route("/api/connections", get(connections))
        .route("/api/connections/{id}/enabled", post(connection_enabled))
        .route("/api/connections/{id}/key", axum::routing::put(connection_key_set).delete(connection_key_delete))
        .route("/api/connections/{id}/login", get(connection_login_get).post(connection_login_start))
        .route("/api/connections/{id}/login/input", post(connection_login_input))
        .route("/api/connections/{id}/login/cancel", post(connection_login_cancel))
        .route("/api/connections/{id}/settings", post(connection_settings))
        .route("/api/assistant", post(assistant_message))
        .route("/api/orchestrator", get(orch_status))
        .route("/api/orchestrator/start", post(orch_start))
        .route("/api/orchestrator/stop", post(orch_stop))
        .route("/api/ecc", get(ecc_list))
        .route("/api/ecc/{kind}/{name}", get(ecc_get))
        .route("/api/harness/review", post(review))
        .route("/api/harness/debug", post(debug))
        .route("/api/harness/eval", post(eval))
        .route("/api/kiro/export", post(kiro_export))
        .route("/api/teams/notify", post(teams_notify))
        .route("/mcp", post(mcp_post).get(mcp_get).delete(mcp_delete))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth));
    // Only expose the guided demo with the bundled fixture profile. In
    // particular, never offer a demo run against a user's fallback planner.
    let demo = state.hub.cfg.source.as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|s| s == include_str!("../../demo/local.toml"));
    let mut public = Router::new();
    if demo {
        public = public.route("/demo", get(|| async { Html(include_str!("demo.html")) }));
    }
    public
        .route("/mark.png", get(|| async {
            ([(header::CONTENT_TYPE, "image/png")], include_bytes!("../../docs/mark.png").as_slice())
        }))
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route("/healthz", get(|| async { "ok" }))
        .route("/integrations/teams/outgoing", post(teams_outgoing))
        .route("/spaces/{id}/app", any(proxy_root))
        .route("/spaces/{id}/app/", any(proxy_root))
        .route("/spaces/{id}/app/{*path}", any(proxy))
        .merge(protected)
        .with_state(state)
}

async fn auth(State(st): State<AppState>, req: Request, next: Next) -> Response {
    if let Some(t) = &st.token {
        let ok = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|v| constant_eq(v.as_bytes(), t.as_bytes()));
        if !ok {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "missing or invalid bearer token"}))).into_response();
        }
    }
    next.run(req).await
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn status(State(st): State<AppState>) -> ApiResult<Value> {
    let h = &st.hub;
    let ecc = h.ecc().await;
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "agents": h.registry.list().await.len(),
        "spaces": h.spaces.list().await.len(),
        "orchestrator": h.sentie.status().await,
        // Agents that plan when Sentie is offline, in order (registered and within budget).
        "fallback_planners": h.fallback_planners().await.iter().map(|a| a.info().id).collect::<Vec<_>>(),
        "ecc": {"source": ecc.root.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "bundled".into()), "counts": ecc.counts()},
        "teams": {"incoming_webhook": h.teams_webhook().is_some(), "outgoing_secret": h.teams_outgoing_secret().is_some()},
        "mcp_url": format!("http://{}/mcp", h.cfg.server.bind),
        "warnings": h.warnings().await,
    })))
}

async fn reload(State(st): State<AppState>) -> ApiResult<Value> {
    Ok(Json(json!({"warnings": st.hub.reload().await?})))
}

async fn agents(State(st): State<AppState>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.registry.list().await)))
}

async fn usage(State(st): State<AppState>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.usage_report().await)))
}

async fn usage_quota(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    Ok(Json(json!({"agent": id, "text": st.hub.usage.provider_quota(&id).await?})))
}

async fn agent_health(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    let a = st.hub.registry.get(&id).await.ok_or_else(|| anyhow::anyhow!("unknown agent '{id}'"))?;
    Ok(Json(json!(a.health().await)))
}

async fn agent_tools(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    let a = st.hub.registry.get(&id).await.ok_or_else(|| anyhow::anyhow!("unknown agent '{id}'"))?;
    Ok(Json(json!(a.tools().await?)))
}

async fn agent_invoke(State(st): State<AppState>, Path(id): Path<String>, Json(req): Json<AgentRequest>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.registry.invoke(&id, req).await?)))
}

async fn spaces(State(st): State<AppState>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.spaces.list().await)))
}

async fn space_start(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    Ok(Json(json!({"status": st.hub.spaces.start(&id).await?})))
}

async fn space_stop(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    st.hub.spaces.stop(&id).await?;
    Ok(Json(json!({"status": "stopped"})))
}

#[derive(Deserialize)]
struct LogsQ {
    last: Option<usize>,
}

async fn space_logs(State(st): State<AppState>, Path(id): Path<String>, Query(q): Query<LogsQ>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.spaces.logs(&id, q.last.unwrap_or(300)).await?)))
}

#[derive(Deserialize)]
struct TaskBody {
    task: String,
    #[serde(default)]
    agents: Option<Vec<String>>,
    #[serde(default)]
    wait: bool,
    #[serde(default)]
    notify_teams: bool,
    /// auto | approve_plan | step
    #[serde(default)]
    mode: Option<String>,
}

async fn plan(State(st): State<AppState>, Json(b): Json<TaskBody>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.plan(&b.task, b.agents.as_deref()).await)))
}

async fn submit(State(st): State<AppState>, Json(b): Json<TaskBody>) -> ApiResult<Value> {
    if b.task.trim().is_empty() {
        return Err(anyhow::anyhow!("task is empty").into());
    }
    let mode: crate::orchestrator::RunMode = b.mode.as_deref().unwrap_or("auto").parse().map_err(|e: String| anyhow::anyhow!(e))?;
    if b.wait && mode != crate::orchestrator::RunMode::Auto {
        return Err(anyhow::anyhow!("wait=true needs mode=auto (other modes wait for your approval)").into());
    }
    let rec = st.hub.submit_with(&b.task, "web", b.agents, b.wait, b.notify_teams, mode).await;
    let r = rec.read().await.clone();
    Ok(Json(json!(r)))
}

async fn tasks(State(st): State<AppState>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.tasks().await)))
}

async fn task(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    let t = st.hub.task(&id).await.ok_or_else(|| anyhow::anyhow!("unknown task"))?;
    Ok(Json(json!(t)))
}

/// Change a task while it runs: approve the plan or a step, pause, resume,
/// cancel, edit/add/skip/retry steps, or add a note for the agents.
/// Body: `{"action": "retry_step", "step": "s2", "feedback": "…"}` etc.
async fn task_control(State(st): State<AppState>, Path(id): Path<String>, Json(a): Json<crate::orchestrator::Action>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.control(&id, a).await?)))
}

// ----- Autopilot -----

async fn autopilot_overview(State(st): State<AppState>) -> ApiResult<Value> {
    let ap = &st.hub.autopilot;
    let brain = st.hub.autopilot_brain(None).await.ok();
    Ok(Json(json!({"status": ap.status(), "default_brain": brain, "runs": ap.runs().await.into_iter().map(|r| json!({
        "id": r.id, "task": r.task, "status": r.status, "brain": r.brain, "created_at": r.created_at, "steps": r.steps.len(), "recipe": r.recipe
    })).collect::<Vec<_>>()})))
}

async fn autopilot_start(State(st): State<AppState>, Json(b): Json<crate::autopilot::StartRun>) -> ApiResult<Value> {
    let run = st.hub.autopilot_start(b).await?;
    let r = run.read().await.clone();
    Ok(Json(json!(r)))
}

async fn autopilot_run(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    let run = st.hub.autopilot.get(&id).await.ok_or_else(|| anyhow::anyhow!("unknown run"))?;
    let r = run.read().await.clone();
    Ok(Json(json!(r)))
}

async fn autopilot_control(State(st): State<AppState>, Path(id): Path<String>, Json(c): Json<crate::autopilot::Control>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.autopilot.control(&id, c).await?)))
}

async fn autopilot_shot(State(st): State<AppState>, Path((id, n)): Path<(String, String)>) -> Response {
    let run = match st.hub.autopilot.get(&id).await {
        Some(r) => r,
        None => return (StatusCode::NOT_FOUND, "unknown run").into_response(),
    };
    let n: u32 = if n == "latest" { run.read().await.shots } else { n.parse().unwrap_or(0) };
    let id = run.read().await.id.to_string();
    match tokio::fs::read(st.hub.autopilot.shot_path(&id, n)).await {
        Ok(b) => ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")], b).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "no screenshot").into_response(),
    }
}

async fn autopilot_recipes(State(st): State<AppState>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.autopilot.recipes().into_iter().map(|(r, src)| { let mut v = json!(r); v["source"] = json!(src); v }).collect::<Vec<_>>())))
}

async fn autopilot_recipe_save(State(st): State<AppState>, Json(r): Json<crate::config::Recipe>) -> ApiResult<Value> {
    st.hub.autopilot.save_recipe(r)?;
    Ok(Json(json!({"ok": true})))
}

async fn autopilot_recipe_delete(State(st): State<AppState>, Path(name): Path<String>) -> ApiResult<Value> {
    st.hub.autopilot.delete_recipe(&name)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize, Default)]
struct RecipeRunBody {
    #[serde(default)]
    params: std::collections::BTreeMap<String, Value>,
    #[serde(default)]
    brain: Option<String>,
    /// Wait for the result (default true): the call then works like an API.
    #[serde(default)]
    wait: Option<bool>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

/// Run a recipe like an API call: `{"params": {...}}` → `{"status", "answer", "data"}`.
async fn autopilot_recipe_run(State(st): State<AppState>, Path(name): Path<String>, body: Option<Json<RecipeRunBody>>) -> ApiResult<Value> {
    let b = body.map(|Json(b)| b).unwrap_or_default();
    let params = b.params.into_iter().map(|(k, v)| (k, v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))).collect();
    let run = st.hub.autopilot_recipe(&name, &params, b.brain).await?;
    if !b.wait.unwrap_or(true) {
        let r = run.read().await.clone();
        return Ok(Json(json!({"run_id": r.id, "status": r.status})));
    }
    let r = st.hub.autopilot.wait(&run, std::time::Duration::from_secs(b.timeout_secs.unwrap_or(600).clamp(5, 3600))).await;
    Ok(Json(json!({"run_id": r.id, "status": r.status, "answer": r.answer, "data": r.data, "error": r.error, "steps": r.steps.len(), "pending": r.pending, "question": r.question})))
}

/// Sign-in and key endpoints change this machine: allow them only on a
/// loopback bind or behind the API token.
fn guard_admin(st: &AppState) -> Result<(), ApiError> {
    let bind = &st.hub.cfg.server.bind;
    let local = bind.starts_with("127.") || bind.starts_with("localhost") || bind.starts_with("[::1]");
    if local || st.token.is_some() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("the server listens on {bind} without an API token: set server.api_token_env to manage connections remotely").into())
    }
}

async fn connections(State(st): State<AppState>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.connections().await)))
}

#[derive(Deserialize)]
struct EnabledBody {
    enabled: bool,
}

async fn connection_enabled(State(st): State<AppState>, Path(id): Path<String>, Json(b): Json<EnabledBody>) -> ApiResult<Value> {
    guard_admin(&st)?;
    let warnings = st.hub.set_enabled(&id, b.enabled).await?;
    Ok(Json(json!({"ok": true, "warnings": warnings})))
}

#[derive(Deserialize)]
struct KeyBody {
    value: String,
}

async fn connection_key_set(State(st): State<AppState>, Path(id): Path<String>, Json(b): Json<KeyBody>) -> ApiResult<Value> {
    guard_admin(&st)?;
    if b.value.trim().is_empty() {
        return Err(anyhow::anyhow!("key is empty").into());
    }
    st.hub.set_api_key(&id, Some(&b.value)).await?;
    Ok(Json(json!({"ok": true})))
}

async fn connection_key_delete(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    guard_admin(&st)?;
    st.hub.set_api_key(&id, None).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize, Default)]
struct LoginBody {
    #[serde(default)]
    terminal: bool,
}

async fn connection_login_start(State(st): State<AppState>, Path(id): Path<String>, body: Option<Json<LoginBody>>) -> ApiResult<Value> {
    guard_admin(&st)?;
    let b = body.map(|Json(b)| b).unwrap_or_default();
    Ok(Json(st.hub.start_login(&id, b.terminal).await?))
}

async fn connection_settings(State(st): State<AppState>, Path(id): Path<String>, Json(b): Json<crate::hub::AgentSettings>) -> ApiResult<Value> {
    guard_admin(&st)?;
    let warnings = st.hub.set_settings(&id, b).await?;
    Ok(Json(json!({"ok": true, "warnings": warnings})))
}

#[derive(Deserialize)]
struct AssistantBody {
    message: String,
    #[serde(default)]
    history: Vec<crate::assistant::Turn>,
}

async fn assistant_message(State(st): State<AppState>, Json(b): Json<AssistantBody>) -> ApiResult<Value> {
    Ok(Json(st.hub.assistant(&b.message, &b.history).await?))
}

async fn connection_login_get(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.logins.get(&id).await)))
}

#[derive(Deserialize)]
struct InputBody {
    text: String,
}

async fn connection_login_input(State(st): State<AppState>, Path(id): Path<String>, Json(b): Json<InputBody>) -> ApiResult<Value> {
    guard_admin(&st)?;
    st.hub.logins.input(&id, &b.text).await?;
    Ok(Json(json!({"ok": true})))
}

async fn connection_login_cancel(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    guard_admin(&st)?;
    st.hub.logins.cancel(&id).await?;
    Ok(Json(json!({"ok": true})))
}

async fn orch_status(State(st): State<AppState>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.sentie.status().await)))
}

async fn orch_start(State(st): State<AppState>) -> ApiResult<Value> {
    st.hub.sentie.ensure_started().await?;
    Ok(Json(json!(st.hub.sentie.status().await)))
}

async fn orch_stop(State(st): State<AppState>) -> ApiResult<Value> {
    st.hub.sentie.stop().await;
    Ok(Json(json!(st.hub.sentie.status().await)))
}

#[derive(Deserialize)]
struct EccQ {
    kind: Option<String>,
    q: Option<String>,
}

async fn ecc_list(State(st): State<AppState>, Query(q): Query<EccQ>) -> ApiResult<Value> {
    let ecc = st.hub.ecc().await;
    let kind = q.kind.as_deref().and_then(EccKind::parse);
    let items: Vec<Value> = ecc
        .search(kind, q.q.as_deref())
        .into_iter()
        .map(|i| json!({"kind": i.kind, "name": i.name, "description": i.description, "tools": i.tools, "model": i.model}))
        .collect();
    Ok(Json(json!({"counts": ecc.counts(), "items": items})))
}

async fn ecc_get(State(st): State<AppState>, Path((kind, name)): Path<(String, String)>) -> ApiResult<Value> {
    let ecc = st.hub.ecc().await;
    let k = EccKind::parse(&kind).ok_or_else(|| anyhow::anyhow!("bad kind"))?;
    let item = ecc.get(k, &name).ok_or_else(|| anyhow::anyhow!("not found"))?;
    Ok(Json(json!({"item": item, "body": ecc.body(item)?})))
}

async fn review(State(st): State<AppState>, Json(p): Json<ReviewParams>) -> ApiResult<Value> {
    let r = st.hub.review(p).await?;
    Ok(Json(json!({"report": r, "markdown": r.to_markdown()})))
}

async fn debug(State(st): State<AppState>, Json(p): Json<DebugParams>) -> ApiResult<Value> {
    let r = st.hub.debug(p).await?;
    Ok(Json(json!({"report": r, "markdown": r.to_markdown()})))
}

#[derive(Deserialize)]
struct EvalBody {
    suite: String,
    agents: Vec<String>,
}

async fn eval(State(st): State<AppState>, Json(b): Json<EvalBody>) -> ApiResult<Value> {
    let r = st.hub.eval(&b.suite, &b.agents).await?;
    Ok(Json(json!({"report": r, "markdown": r.to_markdown()})))
}

#[derive(Deserialize)]
struct ExportBody {
    target: String,
    #[serde(default)]
    remote: bool,
}

async fn kiro_export(State(st): State<AppState>, Json(b): Json<ExportBody>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.kiro_export(&b.target, b.remote).await?)))
}

#[derive(Deserialize)]
struct NotifyBody {
    title: Option<String>,
    text: String,
}

async fn teams_notify(State(st): State<AppState>, Json(b): Json<NotifyBody>) -> ApiResult<Value> {
    st.hub.teams_notify_card(b.title.as_deref().unwrap_or("OrchestraAI"), &b.text, &[]).await?;
    Ok(Json(json!({"posted": true})))
}

// ----- MCP Streamable HTTP -----

async fn mcp_post(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, Json(crate::mcp::error(Value::Null, crate::mcp::PARSE_ERROR, e.to_string())))
                .into_response()
        }
    };
    let is_init = msg.get("method").and_then(Value::as_str) == Some("initialize");
    match st.mcp.handle(msg).await {
        Some(reply) => {
            let mut resp = Json(reply).into_response();
            // stateless server: hand out (or echo) a session id for clients that expect one
            let sid = headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .or_else(|| is_init.then(|| uuid::Uuid::new_v4().to_string()));
            if let Some(s) = sid.and_then(|s| s.parse().ok()) {
                resp.headers_mut().insert("mcp-session-id", s);
            }
            resp
        }
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn mcp_get() -> impl IntoResponse {
    // no server-initiated stream
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST, DELETE")])
}

async fn mcp_delete() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

// ----- Teams outgoing webhook -----

async fn teams_outgoing(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(secret) = st.hub.teams_outgoing_secret() else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(teams::reply("Teams outgoing webhook secret not configured on the hub."))).into_response();
    };
    let auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    if !teams::verify_outgoing(&secret, &body, auth) {
        return (StatusCode::UNAUTHORIZED, Json(teams::reply("Invalid HMAC signature."))).into_response();
    }
    let activity: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let text = teams::activity_text(&activity);
    if text.is_empty() || text.eq_ignore_ascii_case("help") {
        return Json(teams::reply(
            "OrchestraAI hub — mention me with a task, e.g. *review the auth module and summarize risks for the team*. \
             Commands: `agents`, `status <task-id>`, `autopilot <task>` (operate a browser), `recipe <name> key=value …`, \
             `approve <run-id>`, `deny <run-id> <reason>`, `answer <run-id> <text>`.",
        ))
        .into_response();
    }
    if text.eq_ignore_ascii_case("agents") {
        let list = st.hub.registry.list().await.iter().map(|a| format!("{} **{}** ({})", a.emoji, a.id, a.kind)).collect::<Vec<_>>().join("<br>");
        return Json(teams::reply(&list)).into_response();
    }
    if let Some(id) = text.strip_prefix("status ") {
        let msg = match st.hub.task(id.trim()).await {
            Some(t) => t.to_markdown(),
            None => "Unknown task id.".into(),
        };
        return Json(teams::reply(&msg)).into_response();
    }
    if let Some(reply) = teams_autopilot(&st, &text).await {
        return Json(teams::reply(&reply)).into_response();
    }
    let from = teams::sender_name(&activity);
    let notify = st.hub.teams_webhook().is_some();
    let rec = st.hub.submit(&text, &format!("teams:{from}"), None, false, notify).await;
    let id = rec.read().await.id;
    let follow = if notify { "I'll post the result in this channel." } else { "Reply `status <id>` to check progress." };
    Json(teams::reply(&format!("OrchestraAI · Task `{id}` accepted from {from}. {follow}"))).into_response()
}

/// Autopilot commands from Teams; None when `text` is not one.
async fn teams_autopilot(st: &AppState, text: &str) -> Option<String> {
    use crate::autopilot::Control;
    let (cmd, rest) = text.split_once(char::is_whitespace).map(|(a, b)| (a.to_lowercase(), b.trim().to_string())).unwrap_or((text.to_lowercase(), String::new()));
    let hub = &st.hub;
    let id_and = |rest: &str| -> (String, String) {
        let (id, more) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        (id.trim().to_string(), more.trim().to_string())
    };
    let follow = hub.teams_webhook().is_some();
    let done = |r: anyhow::Result<crate::autopilot::SharedRun>| async move {
        match r {
            Ok(run) => {
                let id = run.read().await.id;
                if follow {
                    hub.autopilot_follow_in_teams(run);
                }
                format!("Autopilot run `{id}` started.{}", if follow { " I'll post approvals and the result here." } else { "" })
            }
            Err(e) => format!("Autopilot: {e:#}"),
        }
    };
    Some(match cmd.as_str() {
        "autopilot" if !rest.is_empty() => done(hub.autopilot_start(crate::autopilot::StartRun { task: rest, ..Default::default() }).await).await,
        "recipe" if !rest.is_empty() => {
            let mut parts = rest.split_whitespace();
            let name = parts.next().unwrap_or("").to_string();
            let params = parts.filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
            done(hub.autopilot_recipe(&name, &params, None).await).await
        }
        "approve" | "deny" | "answer" if !rest.is_empty() => {
            let (id, more) = id_and(&rest);
            let c = match cmd.as_str() {
                "approve" => Control::Approve,
                "deny" => Control::Deny { note: Some(more) },
                _ => Control::Reply { text: more },
            };
            match hub.autopilot.control(&id, c).await {
                Ok(_) => format!("OK, {cmd} sent to run `{id}`."),
                Err(e) => format!("Autopilot: {e:#}"),
            }
        }
        _ => return None,
    })
}

// ----- Space app reverse proxy -----

async fn proxy_root(st: State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    forward(st, id, String::new(), req).await
}

async fn proxy(st: State<AppState>, Path((id, path)): Path<(String, String)>, req: Request) -> Response {
    forward(st, id, path, req).await
}

async fn forward(State(st): State<AppState>, id: String, path: String, req: Request) -> Response {
    let Some(port) = st.hub.spaces.port_of(&id).await else {
        return (StatusCode::NOT_FOUND, "space has no app port").into_response();
    };
    let query = req.uri().query().map(|q| format!("?{q}")).unwrap_or_default();
    let url = format!("http://127.0.0.1:{port}/{path}{query}");
    let method = Method::from_bytes(req.method().as_str().as_bytes()).unwrap_or(Method::GET);
    let mut headers = reqwest::header::HeaderMap::new();
    for (k, v) in req.headers() {
        if k != header::HOST && k != header::AUTHORIZATION {
            if let (Ok(k), Ok(v)) = (
                reqwest::header::HeaderName::from_bytes(k.as_str().as_bytes()),
                reqwest::header::HeaderValue::from_bytes(v.as_bytes()),
            ) {
                headers.insert(k, v);
            }
        }
    }
    let body = match axum::body::to_bytes(req.into_body(), 64 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let rm = reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap();
    match st.proxy.request(rm, &url).headers(headers).body(body.to_vec()).send().await {
        Ok(r) => {
            let status = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut builder = Response::builder().status(status);
            for (k, v) in r.headers() {
                if k.as_str() != "transfer-encoding" && k.as_str() != "connection" {
                    builder = builder.header(k.as_str(), v.as_bytes());
                }
            }
            builder.body(Body::from_stream(r.bytes_stream())).unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Err(e) => (StatusCode::BAD_GATEWAY, format!("space '{id}' not reachable: {e}")).into_response(),
    }
}

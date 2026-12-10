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
    Router::new()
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
}

async fn plan(State(st): State<AppState>, Json(b): Json<TaskBody>) -> ApiResult<Value> {
    Ok(Json(json!(st.hub.plan(&b.task, b.agents.as_deref()).await)))
}

async fn submit(State(st): State<AppState>, Json(b): Json<TaskBody>) -> ApiResult<Value> {
    if b.task.trim().is_empty() {
        return Err(anyhow::anyhow!("task is empty").into());
    }
    let rec = st.hub.submit(&b.task, "web", b.agents, b.wait, b.notify_teams).await;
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
    st.hub.teams_notify_card(b.title.as_deref().unwrap_or("Kiro Spaces"), &b.text, &[]).await?;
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
            "Kiro Spaces hub — mention me with a task, e.g. *review the auth module and summarize risks for the team*. \
             Commands: `agents`, `status <task-id>`.",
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
    let from = teams::sender_name(&activity);
    let notify = st.hub.teams_webhook().is_some();
    let rec = st.hub.submit(&text, &format!("teams:{from}"), None, false, notify).await;
    let id = rec.read().await.id;
    let follow = if notify { "I'll post the result in this channel." } else { "Reply `status <id>` to check progress." };
    Json(teams::reply(&format!("🛰️ Task `{id}` accepted from {from}. {follow}"))).into_response()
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

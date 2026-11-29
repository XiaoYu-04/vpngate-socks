//! Local HTTP control plane for M2.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{
    HeaderValue, StatusCode, header::AUTHORIZATION, header::CACHE_CONTROL, header::CONTENT_TYPE,
    header::WWW_AUTHENTICATE,
};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::alerts::{ALERT_CAPACITY, Alert, AlertStore, truncate_message};
use crate::db::Db;
use crate::logbuf::{self, LogRing};
use crate::model::{Node, NodeFilter, NodeRow, SortBy};
use crate::netns::{self, Instance, NetnsConfig};
use crate::openvpn::{self, NormalizedConfig};
use crate::pac::PacConfig;
use crate::shutdown;
use crate::socks5::{self, Credentials};
use crate::tunnel::Tunnel;

const START_TIMEOUT: Duration = Duration::from_secs(45);
const STOP_TIMEOUT: Duration = Duration::from_secs(25);
const HEALTH_INITIAL_DELAY: Duration = Duration::from_secs(3);
const HEALTH_INTERVAL: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const HEALTH_FAILURE_THRESHOLD: u32 = 2;
const MAX_REPLACEMENTS: u32 = 3;
const PREWARM_ATTEMPTS: u32 = 3;
const EWMA_ALPHA: f64 = 0.3;
const INITIAL_NODE_SCORE: f64 = 0.5;
const BLACKLIST_TTL_SECS: i64 = 600;
const DASHBOARD: &str = include_str!("../assets/dashboard.html");

type StopChannels = (Option<watch::Sender<bool>>, Option<oneshot::Receiver<()>>);

#[allow(clippy::too_many_arguments)]
pub async fn run(
    db_path: &Path,
    listen: SocketAddr,
    max_tunnels: usize,
    auth_file: Option<PathBuf>,
    pac_file: Option<PathBuf>,
    prewarm_count: usize,
    prewarm_countries: Vec<String>,
    instance_name: String,
    slot_base: u8,
    api_token_file: Option<PathBuf>,
) -> Result<()> {
    if !(1..=8).contains(&max_tunnels) {
        bail!("max_tunnels must be between 1 and 8");
    }
    if prewarm_count > max_tunnels {
        bail!("prewarm must not exceed max_tunnels");
    }
    let instance = Instance::new(&instance_name, slot_base, max_tunnels)
        .context("configure serve instance")?;
    let prewarm_countries = select_prewarm_countries(db_path, prewarm_count, prewarm_countries)?;
    let credentials = auth_file
        .as_deref()
        .map(socks5::load_credentials)
        .transpose()
        .context("load SOCKS5 auth file")?
        .map(Arc::new);
    let pac = pac_file
        .as_deref()
        .map(PacConfig::load)
        .transpose()
        .context("load PAC rules")?
        .map(Arc::new);
    let api_token = api_token_file.as_deref().map(load_api_token).transpose()?;

    match netns::reconcile_stale(&instance) {
        Ok(0) => {}
        Ok(count) => tracing::info!(
            instance = instance.name(),
            count,
            "reconciled stale tunnels"
        ),
        Err(error) => tracing::warn!(%error, "startup reconciliation failed"),
    }

    let manager = Arc::new(Manager::new_with_instance(
        db_path.to_path_buf(),
        max_tunnels,
        instance,
    ));
    let state = AppState {
        manager: manager.clone(),
        create_lock: Arc::new(AsyncMutex::new(())),
        fetch_lock: Arc::new(AsyncMutex::new(())),
        auth_file,
        credentials,
        pac,
        api_token,
    };
    let app = router(state.clone()).layer(middleware::from_fn_with_state(
        state.clone(),
        require_api_token,
    ));
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("bind HTTP listener on {listen}"))?;
    println!("serving on http://{listen}");

    let prewarm = (!prewarm_countries.is_empty()).then(|| {
        tracing::info!(?prewarm_countries, "prewarming tunnels");
        tokio::spawn(prewarm_tunnels(state, prewarm_countries))
    });
    let reaper = tokio::spawn(reap_loop(manager.clone()));
    let server_result = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = shutdown::wait().await;
        })
        .await;
    if let Some(task) = prewarm {
        task.abort();
    }
    reaper.abort();
    manager.shutdown_all().await;
    server_result.context("run HTTP server")?;
    Ok(())
}

fn load_api_token(path: &Path) -> Result<Arc<str>> {
    let token = std::fs::read_to_string(path)
        .with_context(|| format!("read API token file {}", path.display()))?;
    let token = token.trim();
    if token.is_empty() {
        bail!("API token file {} is empty", path.display());
    }
    if token.len() > 1024 {
        bail!("API token file {} is too large", path.display());
    }
    Ok(Arc::from(token))
}

async fn require_api_token(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let Some(token) = state.api_token.as_deref() else {
        return next.run(request).await;
    };
    if !path.starts_with("/v1/") || path == "/v1/pac" {
        return next.run(request).await;
    }
    let authorized = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), token.as_bytes()));
    if authorized {
        next.run(request).await
    } else {
        let mut response = (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "missing or invalid API token"})),
        )
            .into_response();
        response
            .headers_mut()
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        response
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

fn select_prewarm_countries(
    db_path: &Path,
    count: usize,
    requested: Vec<String>,
) -> Result<Vec<String>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let candidates = if requested.is_empty() {
        let db = Db::open(db_path).context("open database for prewarm")?;
        db.stats()
            .context("read countries for prewarm")?
            .by_country
            .into_iter()
            .map(|(country, _)| country)
            .collect()
    } else {
        requested
    };
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    for country in candidates {
        let country = country.trim().to_ascii_uppercase();
        if country.is_empty() || !seen.insert(country.clone()) {
            continue;
        }
        selected.push(country);
        if selected.len() == count {
            break;
        }
    }
    Ok(selected)
}

async fn reap_loop(manager: Arc<Manager>) {
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    loop {
        interval.tick().await;
        manager.reap_expired().await;
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(root))
        .route("/dashboard", get(dashboard))
        .route("/healthz", get(health))
        .route("/metrics", get(metrics))
        .route("/v1/pac", get(pac_script))
        .route("/v1/alerts", get(alerts))
        .route("/v1/nodes", get(nodes))
        .route("/v1/nodes/fetch", post(refresh_nodes))
        .route("/v1/nodes/{id}/latency", get(node_latency))
        .route("/v1/vpngate/latency", get(vpngate_latency))
        .route("/v1/subscription", get(subscription))
        .route("/v1/tunnels", get(list_tunnels).post(create_tunnel))
        .route("/v1/tunnels/{id}", delete(delete_tunnel))
        .route("/v1/tunnels/{id}/logs", get(tunnel_logs))
        .with_state(state)
}

#[derive(Clone)]
struct AppState {
    manager: Arc<Manager>,
    create_lock: Arc<AsyncMutex<()>>,
    fetch_lock: Arc<AsyncMutex<()>>,
    auth_file: Option<PathBuf>,
    credentials: Option<Arc<Credentials>>,
    pac: Option<Arc<PacConfig>>,
    api_token: Option<Arc<str>>,
}

async fn root() -> Redirect {
    Redirect::temporary("/dashboard")
}

async fn dashboard() -> Response {
    let mut response = Html(DASHBOARD).into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({"status": "ok"}))
}

async fn pac_script(State(state): State<AppState>) -> Result<Response, ApiError> {
    if state.credentials.is_some() {
        return Err(ApiError::conflict(
            "PAC is unavailable when RFC1929 authentication is enabled",
        ));
    }
    let config = state
        .pac
        .as_ref()
        .ok_or_else(|| ApiError::conflict("PAC rules are not configured; use --pac-file"))?;
    let mut response = config.render(&state.manager.endpoints()).into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-ns-proxy-autoconfig"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn metrics(State(state): State<AppState>) -> Response {
    let mut response = state.manager.metrics_text().into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    response
}

#[derive(Debug, Deserialize)]
struct NodesQuery {
    country: Option<String>,
    proto: Option<String>,
    min_speed: Option<i64>,
    max_ping: Option<i64>,
    sort: Option<String>,
    limit: Option<usize>,
}

async fn nodes(
    State(state): State<AppState>,
    Query(query): Query<NodesQuery>,
) -> Result<Json<Vec<NodeRow>>, ApiError> {
    let sort = match query.sort.as_deref() {
        None | Some("score") => SortBy::Score,
        Some("ping") => SortBy::Ping,
        Some("speed") => SortBy::Speed,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown sort `{other}`; use score, ping, or speed"
            )));
        }
    };
    let limit = match query.limit {
        None => Some(20),
        Some(0) => None,
        Some(value) => Some(value),
    };
    let filter = NodeFilter {
        country: query.country,
        proto: query.proto,
        min_speed: query.min_speed,
        max_ping: query.max_ping,
        sort,
        limit,
    };
    let db_path = state.manager.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || {
        let db = Db::open(&db_path)?;
        db.list(&filter)
    })
    .await
    .map_err(ApiError::join)?
    .map_err(ApiError::internal)?;

    Ok(Json(rows))
}

#[derive(Debug, Serialize)]
struct NodeFetchResult {
    node_count: i64,
    duration_ms: i64,
    fetched_at: i64,
    source: String,
}

async fn refresh_nodes(State(state): State<AppState>) -> Result<Json<NodeFetchResult>, ApiError> {
    let _guard = state.fetch_lock.lock().await;
    let source = crate::api::API_URL;
    let started = Instant::now();
    let nodes = crate::api::fetch_nodes(source, Duration::from_secs(30))
        .await
        .map_err(ApiError::internal)?;
    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let db_path = state.manager.db_path.clone();
    let source_owned = source.to_owned();
    let run = tokio::task::spawn_blocking(move || {
        let mut db = Db::open(&db_path)?;
        db.replace_all(&nodes, &source_owned, duration_ms)
    })
    .await
    .map_err(ApiError::join)?
    .map_err(ApiError::internal)?;
    Ok(Json(NodeFetchResult {
        node_count: run.node_count,
        duration_ms: run.duration_ms,
        fetched_at: run.fetched_at,
        source: run.source,
    }))
}

#[derive(Debug, Serialize)]
struct NodeLatency {
    node_id: String,
    latency_ms: Option<f64>,
    error: Option<String>,
}

async fn node_latency(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<NodeLatency>, ApiError> {
    let db_path = state.manager.db_path.clone();
    let id_for_db = id.clone();
    let node = tokio::task::spawn_blocking(move || {
        let db = Db::open(&db_path)?;
        db.get_node(&id_for_db)
    })
    .await
    .map_err(ApiError::join)?
    .map_err(ApiError::internal)?;
    let node = node.ok_or_else(|| ApiError::not_found(format!("node {id} not found")))?;
    if node.config.proto.as_deref() == Some("udp") {
        return Ok(Json(NodeLatency {
            node_id: id,
            latency_ms: None,
            error: Some("UDP 节点不支持 TCP 连接测试".to_owned()),
        }));
    }
    let ip: IpAddr = node
        .meta
        .ip
        .parse()
        .map_err(|_| ApiError::bad_request(format!("node {id} has an invalid IP")))?;
    let port = node
        .config
        .remote_port
        .ok_or_else(|| ApiError::bad_request(format!("node {id} has no remote port")))?;

    let started = Instant::now();
    let result = timeout(
        Duration::from_secs(2),
        TcpStream::connect(SocketAddr::new(ip, port)),
    )
    .await;
    let (latency_ms, error) = match result {
        Ok(Ok(stream)) => {
            drop(stream);
            (Some(started.elapsed().as_secs_f64() * 1000.0), None)
        }
        Ok(Err(error)) => (None, Some(error.to_string())),
        Err(_) => (None, Some("connection timed out".to_owned())),
    };
    Ok(Json(NodeLatency {
        node_id: id,
        latency_ms,
        error,
    }))
}

#[derive(Debug, Serialize)]
struct VpnGateLatency {
    target: &'static str,
    latency_ms: Option<f64>,
    status: Option<u16>,
    error: Option<String>,
}

async fn vpngate_latency() -> Json<VpnGateLatency> {
    let target = crate::api::API_URL;
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent(concat!("vpngate-socks/", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return Json(VpnGateLatency {
                target,
                latency_ms: None,
                status: None,
                error: Some(error.to_string()),
            });
        }
    };
    let started = Instant::now();
    let result = timeout(Duration::from_secs(6), client.get(target).send()).await;
    let (latency_ms, status, error) = match result {
        Ok(Ok(response)) => {
            let status = response.status().as_u16();
            drop(response);
            (
                Some(started.elapsed().as_secs_f64() * 1000.0),
                Some(status),
                None,
            )
        }
        Ok(Err(error)) => (None, None, Some(error.to_string())),
        Err(_) => (None, None, Some("VPN Gate request timed out".to_owned())),
    };
    Json(VpnGateLatency {
        target,
        latency_ms,
        status,
        error,
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTunnelRequest {
    node_id: Option<String>,
    country: Option<String>,
    proto: Option<String>,
    slot: Option<u8>,
    ttl_sec: Option<u64>,
}

async fn create_tunnel(
    State(state): State<AppState>,
    Json(request): Json<CreateTunnelRequest>,
) -> Result<(StatusCode, Json<TunnelDto>), ApiError> {
    let _create_guard = state.create_lock.lock().await;
    let dto = create_tunnel_locked(&state, request, true).await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn create_tunnel_locked(
    state: &AppState,
    request: CreateTunnelRequest,
    evict: bool,
) -> Result<TunnelDto, ApiError> {
    if request.node_id.is_none() && request.country.is_none() {
        return Err(ApiError::bad_request("node_id or country is required"));
    }

    if evict {
        state.manager.ensure_capacity().await?;
    } else if !state.manager.has_capacity() {
        return Err(ApiError::conflict("maximum tunnels reached"));
    }

    let active = state.manager.active_node_ids();
    let blacklist = state.manager.blacklist_snapshot();
    let scores = state.manager.node_scores();
    let db_path = state.manager.db_path.clone();
    let request_for_db = request.clone();
    let node = tokio::task::spawn_blocking(move || {
        load_node(&db_path, &request_for_db, &active, &blacklist, &scores)
    })
    .await
    .map_err(ApiError::join)?
    .map_err(ApiError::bad_request)?;

    let node_ip: Ipv4Addr = node
        .meta
        .ip
        .parse()
        .map_err(|_| ApiError::bad_request(format!("node {} is not IPv4", node.meta.id)))?;
    let port = node
        .config
        .remote_port
        .ok_or_else(|| ApiError::bad_request("node config has no remote port"))?;
    let normalized =
        openvpn::normalize(&node.config_b64, node_ip, port).map_err(ApiError::bad_request)?;
    let ttl_secs = ttl_seconds(request.ttl_sec)?;
    let activity = Arc::new(AtomicI64::new(now_unix()));

    let (stop_tx, stop_rx) = watch::channel(false);
    let (finished_tx, finished_rx) = oneshot::channel();
    let reserved = state.manager.reserve(
        &node,
        node_ip,
        request.slot,
        ttl_secs,
        activity.clone(),
        stop_tx,
        finished_rx,
    )?;

    let (ready_tx, ready_rx) = oneshot::channel();
    let manager = state.manager.clone();
    let task_id = reserved.id.clone();
    let auth_file = state.auth_file.clone();
    let credentials = state.credentials.clone();
    tokio::spawn(supervise(
        manager,
        task_id,
        reserved.slot,
        reserved.relay_port,
        reserved.logs,
        auth_file,
        credentials,
        node,
        normalized,
        activity,
        stop_rx,
        ready_tx,
        finished_tx,
    ));

    match timeout(START_TIMEOUT, ready_rx).await {
        Ok(Ok(Ok(_endpoint))) => {
            state
                .manager
                .metrics
                .created
                .fetch_add(1, Ordering::Relaxed);
            let dto = state
                .manager
                .dto(&reserved.id)
                .ok_or_else(|| ApiError::internal("tunnel exited before response"))?;
            Ok(dto)
        }
        Ok(Ok(Err(error))) => Err(error),
        Ok(Err(_)) => Err(ApiError::internal("tunnel start task dropped")),
        Err(_) => {
            state.manager.request_stop(&reserved.id);
            Err(ApiError::timeout("tunnel start timed out"))
        }
    }
}

async fn prewarm_tunnels(state: AppState, countries: Vec<String>) {
    for country in countries {
        if !state.manager.has_capacity() {
            tracing::warn!(%country, "prewarm stopped: maximum tunnels reached");
            return;
        }
        let mut warmed = false;
        for attempt in 1..=PREWARM_ATTEMPTS {
            let _create_guard = state.create_lock.lock().await;
            let request = CreateTunnelRequest {
                node_id: None,
                country: Some(country.clone()),
                proto: None,
                slot: None,
                ttl_sec: None,
            };
            match create_tunnel_locked(&state, request, false).await {
                Ok(dto) => {
                    tracing::info!(
                        tunnel = %dto.id,
                        %country,
                        relay_port = dto.relay_port,
                        "prewarmed tunnel"
                    );
                    warmed = true;
                    break;
                }
                Err(error) => {
                    tracing::warn!(%country, attempt, %error, "prewarm attempt failed");
                }
            }
        }
        if !warmed {
            state.manager.alert(
                "warning",
                "prewarm_exhausted",
                None,
                None,
                format!("prewarm exhausted {PREWARM_ATTEMPTS} attempts for {country}"),
            );
            tracing::warn!(%country, "prewarm exhausted attempts");
        }
    }
}

async fn list_tunnels(State(state): State<AppState>) -> Json<Vec<TunnelDto>> {
    Json(state.manager.list())
}

fn yaml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

async fn subscription(State(state): State<AppState>) -> Response {
    let tunnels = state.manager.list();
    let running: Vec<_> = tunnels
        .iter()
        .filter(|tunnel| tunnel.state == "running" && tunnel.socks5.is_some())
        .collect();
    let mut body = String::from("# vpngate-socks aggregate subscription\n");
    if running.is_empty() {
        body.push_str("proxies: []\n");
    } else {
        body.push_str("proxies:\n");
        for tunnel in running {
            let Some(endpoint) = tunnel
                .socks5
                .as_deref()
                .and_then(|value| value.parse::<SocketAddr>().ok())
            else {
                continue;
            };
            let name = format!("vpngate-{}-{}", tunnel.id, tunnel.country);
            body.push_str(&format!("  - name: {}\n", yaml_string(&name)));
            body.push_str("    type: socks5\n");
            body.push_str(&format!(
                "    server: {}\n",
                yaml_string(&endpoint.ip().to_string())
            ));
            body.push_str(&format!("    port: {}\n", endpoint.port()));
            body.push_str("    udp: true\n");
            if let Some(credentials) = state.credentials.as_deref() {
                let username = String::from_utf8_lossy(&credentials.username);
                let password = String::from_utf8_lossy(&credentials.password);
                body.push_str(&format!("    username: {}\n", yaml_string(&username)));
                body.push_str(&format!("    password: {}\n", yaml_string(&password)));
            }
        }
    }
    let mut response = body.into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/yaml; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Debug, Deserialize)]
struct AlertsQuery {
    limit: Option<usize>,
}

async fn alerts(
    State(state): State<AppState>,
    Query(query): Query<AlertsQuery>,
) -> Json<Vec<Alert>> {
    let limit = query.limit.unwrap_or(100).clamp(1, ALERT_CAPACITY);
    Json(state.manager.recent_alerts(limit))
}

#[derive(Debug, Deserialize)]
struct LogsQuery {
    limit: Option<usize>,
}

#[derive(Debug, Serialize)]
struct LogsDto {
    id: String,
    lines: Vec<String>,
}

async fn tunnel_logs(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<LogsQuery>,
) -> Result<Json<LogsDto>, ApiError> {
    let limit = query.limit.unwrap_or(200).clamp(1, logbuf::LOG_CAPACITY);
    let lines = state
        .manager
        .log_lines(&id, limit)
        .ok_or_else(|| ApiError::not_found(format!("tunnel {id} not found")))?;
    Ok(Json(LogsDto { id, lines }))
}

async fn delete_tunnel(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    let (shutdown, finished) = state.manager.begin_stop(&id)?;
    if let Some(sender) = shutdown {
        let _ = sender.send(true);
    }
    let finished =
        finished.ok_or_else(|| ApiError::internal("tunnel has no completion channel"))?;
    if timeout(STOP_TIMEOUT, finished).await.is_err() {
        return Err(ApiError::timeout("tunnel stop timed out"));
    }
    state
        .manager
        .metrics
        .deleted
        .fetch_add(1, Ordering::Relaxed);
    Ok(StatusCode::NO_CONTENT)
}

fn load_node(
    db_path: &Path,
    request: &CreateTunnelRequest,
    active: &HashSet<String>,
    blacklist: &HashSet<String>,
    scores: &HashMap<String, f64>,
) -> Result<Node> {
    let db = Db::open(db_path)?;

    let node_id = if let Some(node_id) = &request.node_id {
        if active.contains(node_id) {
            bail!("node {node_id} already has an active tunnel");
        }
        if blacklist.contains(node_id) {
            bail!("node {node_id} is temporarily blacklisted after a health failure");
        }
        node_id.clone()
    } else if let Some(country) = &request.country {
        let filter = NodeFilter {
            country: Some(country.clone()),
            proto: request.proto.clone(),
            sort: SortBy::Score,
            limit: Some(100),
            ..NodeFilter::default()
        };
        let mut best: Option<(String, f64)> = None;
        for row in db.list(&filter)? {
            if active.contains(&row.meta.id) || blacklist.contains(&row.meta.id) {
                continue;
            }
            let score = scores
                .get(&row.meta.id)
                .copied()
                .unwrap_or(INITIAL_NODE_SCORE);
            if best
                .as_ref()
                .is_none_or(|(_, best_score)| score > *best_score)
            {
                best = Some((row.meta.id, score));
            }
        }
        best.map(|(id, _)| id)
            .ok_or_else(|| anyhow!("no available node for country {country}"))?
    } else {
        bail!("node_id or country is required");
    };

    db.get_node(&node_id)?
        .ok_or_else(|| anyhow!("node {node_id} not found; run `nodes fetch` first"))
}

struct Manager {
    db_path: PathBuf,
    max_tunnels: usize,
    instance: Instance,
    metrics: Metrics,
    scores: NodeScores,
    alerts: AlertStore,
    state: Mutex<ManagerState>,
}

#[derive(Default)]
struct Metrics {
    created: AtomicU64,
    deleted: AtomicU64,
    evicted: AtomicU64,
    expired: AtomicU64,
    replacements: AtomicU64,
    probes: AtomicU64,
    probe_failures: AtomicU64,
}

#[derive(Default)]
struct TrafficCounters {
    rx_bytes: u64,
    tx_bytes: u64,
    last_rx_bytes: u64,
    last_tx_bytes: u64,
}

impl TrafficCounters {
    fn update(&mut self, rx_bytes: u64, tx_bytes: u64) {
        self.rx_bytes = self
            .rx_bytes
            .saturating_add(counter_delta(rx_bytes, self.last_rx_bytes));
        self.tx_bytes = self
            .tx_bytes
            .saturating_add(counter_delta(tx_bytes, self.last_tx_bytes));
        self.last_rx_bytes = rx_bytes;
        self.last_tx_bytes = tx_bytes;
    }
}

fn counter_delta(current: u64, previous: u64) -> u64 {
    current.checked_sub(previous).unwrap_or(current)
}

#[derive(Default)]
struct NodeScores {
    scores: Mutex<HashMap<String, f64>>,
}

impl NodeScores {
    #[cfg(test)]
    fn score(&self, node_id: &str) -> f64 {
        self.lock()
            .get(node_id)
            .copied()
            .unwrap_or(INITIAL_NODE_SCORE)
    }

    fn note(&self, node_id: &str, success: bool) {
        let mut scores = self.lock();
        let previous = scores.get(node_id).copied().unwrap_or(INITIAL_NODE_SCORE);
        let sample = if success { 1.0 } else { 0.0 };
        scores.insert(
            node_id.to_owned(),
            EWMA_ALPHA * sample + (1.0 - EWMA_ALPHA) * previous,
        );
    }

    fn snapshot(&self) -> HashMap<String, f64> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, f64>> {
        self.scores
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct ManagerState {
    tunnels: HashMap<String, TunnelRecord>,
    blacklist: HashMap<String, i64>,
}

struct TunnelRecord {
    id: String,
    slot: u8,
    relay_port: u16,
    node_id: String,
    node_ip: String,
    country: String,
    state: TunnelState,
    endpoint: Option<SocketAddr>,
    direct: SocketAddr,
    dns: Option<Ipv4Addr>,
    exit_ip: Option<String>,
    traffic: TrafficCounters,
    created_at: i64,
    expires_at: i64,
    activity: Arc<AtomicI64>,
    health_failures: u32,
    last_probe_at: Option<i64>,
    last_error: Option<String>,
    logs: Arc<LogRing>,
    shutdown: Option<watch::Sender<bool>>,
    finished: Option<oneshot::Receiver<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TunnelState {
    Starting,
    Running,
    Stopping,
}

impl TunnelState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct TunnelDto {
    id: String,
    state: &'static str,
    slot: u8,
    relay_port: u16,
    node_id: String,
    node_ip: String,
    country: String,
    socks5: Option<String>,
    direct: Option<String>,
    dns: Option<String>,
    exit_ip: Option<String>,
    rx_bytes: u64,
    tx_bytes: u64,
    created_at: i64,
    expires_at: i64,
    last_used_at: i64,
    health_failures: u32,
    last_probe_at: Option<i64>,
    last_error: Option<String>,
}

impl From<&TunnelRecord> for TunnelDto {
    fn from(record: &TunnelRecord) -> Self {
        Self {
            id: record.id.clone(),
            state: record.state.as_str(),
            slot: record.slot,
            relay_port: record.relay_port,
            node_id: record.node_id.clone(),
            node_ip: record.node_ip.clone(),
            country: record.country.clone(),
            socks5: record.endpoint.map(|endpoint| endpoint.to_string()),
            direct: Some(record.direct.to_string()),
            dns: record.dns.map(|dns| dns.to_string()),
            exit_ip: record.exit_ip.clone(),
            rx_bytes: record.traffic.rx_bytes,
            tx_bytes: record.traffic.tx_bytes,
            created_at: record.created_at,
            expires_at: record.expires_at,
            last_used_at: record
                .activity
                .load(Ordering::Relaxed)
                .max(record.created_at),
            health_failures: record.health_failures,
            last_probe_at: record.last_probe_at,
            last_error: record.last_error.clone(),
        }
    }
}

struct Reserved {
    id: String,
    slot: u8,
    relay_port: u16,
    logs: Arc<LogRing>,
}

impl Manager {
    #[cfg(test)]
    fn new(db_path: PathBuf, max_tunnels: usize) -> Self {
        Self::new_with_instance(db_path, max_tunnels, Instance::default())
    }

    fn new_with_instance(db_path: PathBuf, max_tunnels: usize, instance: Instance) -> Self {
        Self {
            db_path,
            max_tunnels,
            instance,
            metrics: Metrics::default(),
            scores: NodeScores::default(),
            alerts: AlertStore::new(),
            state: Mutex::new(ManagerState {
                tunnels: HashMap::new(),
                blacklist: HashMap::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ManagerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn ensure_capacity(&self) -> Result<(), ApiError> {
        let eviction = {
            let mut state = self.lock();
            if state.tunnels.len() < self.max_tunnels {
                return Ok(());
            }
            let entries: Vec<(String, i64)> = state
                .tunnels
                .iter()
                .filter(|(_, record)| record.state == TunnelState::Running)
                .map(|(id, record)| {
                    (
                        id.clone(),
                        record
                            .activity
                            .load(Ordering::Relaxed)
                            .max(record.created_at),
                    )
                })
                .collect();
            let Some(id) = choose_lru(&entries) else {
                drop(state);
                self.alert(
                    "warning",
                    "capacity_blocked",
                    None,
                    None,
                    "maximum tunnels reached and no running tunnel can be evicted",
                );
                return Err(ApiError::conflict(
                    "maximum tunnels reached and no running tunnel can be evicted",
                ));
            };
            let record = state
                .tunnels
                .get_mut(&id)
                .ok_or_else(|| ApiError::internal("LRU tunnel record disappeared"))?;
            record.state = TunnelState::Stopping;
            (id, record.shutdown.take(), record.finished.take())
        };

        let (id, shutdown, finished) = eviction;
        if let Some(sender) = shutdown {
            let _ = sender.send(true);
        }
        let finished =
            finished.ok_or_else(|| ApiError::internal("LRU tunnel has no completion channel"))?;
        match timeout(STOP_TIMEOUT, finished).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(ApiError::internal(error)),
            Err(_) => return Err(ApiError::timeout("LRU eviction timed out")),
        }
        self.metrics.evicted.fetch_add(1, Ordering::Relaxed);
        self.alert(
            "warning",
            "capacity_eviction",
            Some(&id),
            None,
            format!(
                "maximum tunnels reached ({}); evicted least recently used tunnel",
                self.max_tunnels
            ),
        );
        tracing::info!(tunnel = %id, "evicted LRU tunnel");
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn reserve(
        &self,
        node: &Node,
        node_ip: Ipv4Addr,
        requested_slot: Option<u8>,
        ttl_secs: i64,
        activity: Arc<AtomicI64>,
        shutdown: watch::Sender<bool>,
        finished: oneshot::Receiver<()>,
    ) -> Result<Reserved, ApiError> {
        let mut state = self.lock();
        if state.tunnels.len() >= self.max_tunnels {
            return Err(ApiError::conflict(format!(
                "maximum of {} tunnels reached",
                self.max_tunnels
            )));
        }
        if state
            .tunnels
            .values()
            .any(|record| record.node_id == node.meta.id)
        {
            return Err(ApiError::conflict(format!(
                "node {} already has an active tunnel",
                node.meta.id
            )));
        }

        let used_ns = netns::used_slots().map_err(ApiError::internal)?;
        let used_records: HashSet<u8> = state.tunnels.values().map(|record| record.slot).collect();
        let slot = choose_slot(requested_slot, &used_ns, &used_records, &self.instance)?;
        let relay_port = 20_000 + u16::from(slot);
        netns::check_relay_port(relay_port).map_err(ApiError::conflict)?;

        let id = format!("t{slot}");
        let direct = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, slot, 2)), 1080);
        let created_at = now_unix();
        let logs = Arc::new(LogRing::new(logbuf::LOG_CAPACITY));
        state.tunnels.insert(
            id.clone(),
            TunnelRecord {
                id: id.clone(),
                slot,
                relay_port,
                node_id: node.meta.id.clone(),
                node_ip: node_ip.to_string(),
                country: node.meta.country_short.clone(),
                state: TunnelState::Starting,
                endpoint: None,
                direct,
                dns: None,
                exit_ip: None,
                traffic: TrafficCounters::default(),
                created_at,
                expires_at: created_at.saturating_add(ttl_secs),
                activity,
                health_failures: 0,
                last_probe_at: None,
                last_error: None,
                logs: logs.clone(),
                shutdown: Some(shutdown),
                finished: Some(finished),
            },
        );

        Ok(Reserved {
            id,
            slot,
            relay_port,
            logs,
        })
    }

    fn mark_running(&self, id: &str, endpoint: SocketAddr, dns: Ipv4Addr) -> Result<(), ApiError> {
        let mut state = self.lock();
        let record = state
            .tunnels
            .get_mut(id)
            .ok_or_else(|| ApiError::internal(format!("tunnel {id} record disappeared")))?;
        record.endpoint = Some(endpoint);
        record.dns = Some(dns);
        record.health_failures = 0;
        record.last_probe_at = None;
        record.last_error = None;
        if record.state == TunnelState::Stopping {
            return Err(ApiError::conflict("tunnel was cancelled"));
        }
        record.state = TunnelState::Running;
        Ok(())
    }

    fn mark_replacing(&self, id: &str, node: &Node) -> Result<(), ApiError> {
        let mut state = self.lock();
        let record = state
            .tunnels
            .get_mut(id)
            .ok_or_else(|| ApiError::internal(format!("tunnel {id} record disappeared")))?;
        if record.state == TunnelState::Stopping {
            return Err(ApiError::conflict("tunnel was cancelled"));
        }
        record.node_id = node.meta.id.clone();
        record.node_ip = node.meta.ip.clone();
        record.country = node.meta.country_short.clone();
        record.state = TunnelState::Starting;
        record.health_failures = 0;
        record.last_probe_at = None;
        record.last_error = None;
        record.exit_ip = None;
        Ok(())
    }

    fn note_probe(&self, id: &str, ok: bool, exit_ip: Option<String>, error: Option<String>) {
        self.metrics.probes.fetch_add(1, Ordering::Relaxed);
        if !ok {
            self.metrics.probe_failures.fetch_add(1, Ordering::Relaxed);
        }

        let mut exit_change = None;
        let mut exit_mismatch = None;
        let mut health_alert = None;
        let mut probed_node = None;
        {
            let mut state = self.lock();
            if let Some(record) = state.tunnels.get_mut(id) {
                let node_id = record.node_id.clone();
                let node_ip = record.node_ip.clone();
                probed_node = Some(node_id.clone());
                if let Some(exit_ip) = exit_ip {
                    let first_observation = record.exit_ip.is_none();
                    if first_observation && exit_ip != node_ip {
                        exit_mismatch = Some((node_id.clone(), exit_ip.clone(), node_ip));
                    }
                    if let Some(previous) = &record.exit_ip {
                        if previous != &exit_ip {
                            exit_change =
                                Some((node_id.clone(), previous.clone(), exit_ip.clone()));
                        }
                    }
                    record.exit_ip = Some(exit_ip);
                }
                record.health_failures = if ok {
                    0
                } else {
                    record.health_failures.saturating_add(1)
                };
                record.last_probe_at = Some(now_unix());
                let message = error.clone().unwrap_or_else(|| "probe failed".to_owned());
                record.last_error = error;
                if !ok && record.health_failures == HEALTH_FAILURE_THRESHOLD {
                    health_alert = Some((node_id, message));
                }
            }
        }

        if let Some(node) = probed_node {
            self.note_node_score(&node, ok);
        }
        if let Some((node, observed, expected)) = exit_mismatch {
            self.alert(
                "warning",
                "exit_ip_mismatch",
                Some(id),
                Some(&node),
                format!(
                    "observed exit IP {observed} differs from node IP {expected} (possible NAT)"
                ),
            );
        }
        if let Some((node, previous, current)) = exit_change {
            self.alert(
                "warning",
                "exit_ip_changed",
                Some(id),
                Some(&node),
                format!("exit IP changed from {previous} to {current}"),
            );
        }
        if let Some((node, message)) = health_alert {
            self.alert(
                "warning",
                "health_failures",
                Some(id),
                Some(&node),
                format!(
                    "{} consecutive health failures: {message}",
                    HEALTH_FAILURE_THRESHOLD
                ),
            );
        }
    }

    fn blacklist(&self, node_id: &str, ttl_secs: i64) {
        let mut state = self.lock();
        state
            .blacklist
            .insert(node_id.to_owned(), now_unix().saturating_add(ttl_secs));
    }

    fn blacklist_snapshot(&self) -> HashSet<String> {
        let now = now_unix();
        let mut state = self.lock();
        state.blacklist.retain(|_, expires| *expires > now);
        state.blacklist.keys().cloned().collect()
    }

    async fn replacement(
        &self,
        current: &str,
        country: &str,
        proto: &str,
    ) -> Result<(Node, NormalizedConfig)> {
        let active = self.active_node_ids();
        let blacklist = self.blacklist_snapshot();
        let scores = self.node_scores();
        let db_path = self.db_path.clone();
        let current = current.to_owned();
        let country = country.to_owned();
        let proto = proto.to_owned();

        let node = tokio::task::spawn_blocking(move || {
            let db = Db::open(&db_path)?;
            let filter = NodeFilter {
                country: Some(country),
                proto: Some(proto),
                sort: SortBy::Score,
                limit: Some(100),
                ..NodeFilter::default()
            };
            let mut best: Option<(String, f64)> = None;
            for row in db.list(&filter)? {
                if row.meta.id == current
                    || active.contains(&row.meta.id)
                    || blacklist.contains(&row.meta.id)
                {
                    continue;
                }
                let score = scores
                    .get(&row.meta.id)
                    .copied()
                    .unwrap_or(INITIAL_NODE_SCORE);
                if best
                    .as_ref()
                    .is_none_or(|(_, best_score)| score > *best_score)
                {
                    best = Some((row.meta.id, score));
                }
            }
            let (node_id, _) = best.ok_or_else(|| anyhow!("no replacement node available"))?;
            db.get_node(&node_id)?
                .ok_or_else(|| anyhow!("replacement node {node_id} disappeared"))
        })
        .await??;

        let node_ip: Ipv4Addr = node
            .meta
            .ip
            .parse()
            .with_context(|| format!("node {} is not IPv4", node.meta.id))?;
        let port = node
            .config
            .remote_port
            .context("replacement node has no remote port")?;
        let normalized = openvpn::normalize(&node.config_b64, node_ip, port)
            .context("normalize replacement OpenVPN config")?;
        Ok((node, normalized))
    }

    fn begin_stop(&self, id: &str) -> Result<StopChannels, ApiError> {
        let mut state = self.lock();
        let record = state
            .tunnels
            .get_mut(id)
            .ok_or_else(|| ApiError::not_found(format!("tunnel {id} not found")))?;
        if record.state == TunnelState::Stopping {
            return Err(ApiError::conflict(format!(
                "tunnel {id} is already stopping"
            )));
        }
        record.state = TunnelState::Stopping;
        Ok((record.shutdown.take(), record.finished.take()))
    }

    fn request_stop(&self, id: &str) {
        let mut state = self.lock();
        if let Some(record) = state.tunnels.get_mut(id) {
            if record.state != TunnelState::Stopping {
                record.state = TunnelState::Stopping;
                if let Some(sender) = record.shutdown.take() {
                    let _ = sender.send(true);
                }
            }
        }
    }

    fn finish(&self, id: &str) {
        let mut state = self.lock();
        state.tunnels.remove(id);
    }

    fn list(&self) -> Vec<TunnelDto> {
        let state = self.lock();
        let mut records: Vec<&TunnelRecord> = state.tunnels.values().collect();
        records.sort_by_key(|record| record.slot);
        records.into_iter().map(TunnelDto::from).collect()
    }

    fn dto(&self, id: &str) -> Option<TunnelDto> {
        let state = self.lock();
        state.tunnels.get(id).map(TunnelDto::from)
    }

    fn has_capacity(&self) -> bool {
        self.lock().tunnels.len() < self.max_tunnels
    }

    fn node_scores(&self) -> HashMap<String, f64> {
        self.scores.snapshot()
    }

    fn note_node_score(&self, node_id: &str, success: bool) {
        self.scores.note(node_id, success);
    }

    fn note_traffic(&self, id: &str, rx_bytes: u64, tx_bytes: u64) {
        let mut state = self.lock();
        if let Some(record) = state.tunnels.get_mut(id) {
            record.traffic.update(rx_bytes, tx_bytes);
        }
    }

    fn alert(
        &self,
        severity: &'static str,
        code: &'static str,
        tunnel: Option<&str>,
        node: Option<&str>,
        message: impl Into<String>,
    ) {
        let message = truncate_message(message);
        self.alerts
            .push(severity, code, tunnel, node, message.clone());
        tracing::warn!(severity, code, tunnel, node, message, "alert");
    }

    fn recent_alerts(&self, limit: usize) -> Vec<Alert> {
        self.alerts.snapshot(limit)
    }

    fn endpoints(&self) -> HashMap<String, SocketAddr> {
        let state = self.lock();
        state
            .tunnels
            .iter()
            .filter(|(_, record)| record.state == TunnelState::Running)
            .filter_map(|(id, record)| record.endpoint.map(|endpoint| (id.clone(), endpoint)))
            .collect()
    }

    fn log_lines(&self, id: &str, limit: usize) -> Option<Vec<String>> {
        let state = self.lock();
        state
            .tunnels
            .get(id)
            .map(|record| record.logs.snapshot(limit))
    }

    fn metrics_text(&self) -> String {
        let blacklisted = self.blacklist_snapshot().len();
        let (starting, running, stopping) = {
            let state = self.lock();
            let mut starting = 0;
            let mut running = 0;
            let mut stopping = 0;
            for record in state.tunnels.values() {
                match record.state {
                    TunnelState::Starting => starting += 1,
                    TunnelState::Running => running += 1,
                    TunnelState::Stopping => stopping += 1,
                }
            }
            (starting, running, stopping)
        };

        let mut out = String::new();
        out.push_str("# HELP vpngate_socks_tunnels Current tunnels by state\n");
        out.push_str("# TYPE vpngate_socks_tunnels gauge\n");
        out.push_str(&format!(
            "vpngate_socks_tunnels{{state=\"starting\"}} {starting}\n"
        ));
        out.push_str(&format!(
            "vpngate_socks_tunnels{{state=\"running\"}} {running}\n"
        ));
        out.push_str(&format!(
            "vpngate_socks_tunnels{{state=\"stopping\"}} {stopping}\n"
        ));
        out.push_str("# HELP vpngate_socks_blacklisted_nodes Nodes in the health blacklist\n");
        out.push_str("# TYPE vpngate_socks_blacklisted_nodes gauge\n");
        out.push_str(&format!("vpngate_socks_blacklisted_nodes {blacklisted}\n"));
        out.push_str("# HELP vpngate_socks_alerts_total Alerts emitted\n");
        out.push_str("# TYPE vpngate_socks_alerts_total counter\n");
        out.push_str(&format!(
            "vpngate_socks_alerts_total {}\n",
            self.alerts.total()
        ));
        let traffic: Vec<_> = {
            let state = self.lock();
            let mut traffic: Vec<_> = state
                .tunnels
                .values()
                .map(|record| {
                    (
                        record.id.clone(),
                        record.traffic.rx_bytes,
                        record.traffic.tx_bytes,
                    )
                })
                .collect();
            traffic.sort_by(|left, right| left.0.cmp(&right.0));
            traffic
        };
        out.push_str(
            "# HELP vpngate_socks_tunnel_bytes_total Bytes observed through tun0, accumulated across replacements\n",
        );
        out.push_str("# TYPE vpngate_socks_tunnel_bytes_total counter\n");
        for (id, rx_bytes, tx_bytes) in traffic {
            out.push_str(&format!(
                "vpngate_socks_tunnel_bytes_total{{tunnel=\"{id}\",direction=\"rx\"}} {rx_bytes}\n"
            ));
            out.push_str(&format!(
                "vpngate_socks_tunnel_bytes_total{{tunnel=\"{id}\",direction=\"tx\"}} {tx_bytes}\n"
            ));
        }
        for (name, help, value) in [
            (
                "vpngate_socks_tunnels_created_total",
                "Tunnels successfully created",
                self.metrics.created.load(Ordering::Relaxed),
            ),
            (
                "vpngate_socks_tunnels_deleted_total",
                "Tunnels explicitly deleted",
                self.metrics.deleted.load(Ordering::Relaxed),
            ),
            (
                "vpngate_socks_tunnels_evicted_total",
                "Tunnels evicted by LRU",
                self.metrics.evicted.load(Ordering::Relaxed),
            ),
            (
                "vpngate_socks_tunnels_expired_total",
                "Tunnels stopped by TTL",
                self.metrics.expired.load(Ordering::Relaxed),
            ),
            (
                "vpngate_socks_tunnel_replacements_total",
                "Tunnels rebuilt on a replacement node",
                self.metrics.replacements.load(Ordering::Relaxed),
            ),
            (
                "vpngate_socks_health_probes_total",
                "Health probes attempted",
                self.metrics.probes.load(Ordering::Relaxed),
            ),
            (
                "vpngate_socks_health_probe_failures_total",
                "Health probes that failed",
                self.metrics.probe_failures.load(Ordering::Relaxed),
            ),
        ] {
            out.push_str(&format!("# HELP {name} {help}\n"));
            out.push_str(&format!("# TYPE {name} counter\n"));
            out.push_str(&format!("{name} {value}\n"));
        }
        out
    }

    fn active_node_ids(&self) -> HashSet<String> {
        let state = self.lock();
        state
            .tunnels
            .values()
            .map(|record| record.node_id.clone())
            .collect()
    }

    async fn reap_expired(&self) {
        let expired = {
            let mut state = self.lock();
            let now = now_unix();
            let ids: Vec<String> = state
                .tunnels
                .iter()
                .filter(|(_, record)| {
                    record.state != TunnelState::Stopping && record.expires_at <= now
                })
                .map(|(id, _)| id.clone())
                .collect();
            let mut expired = Vec::new();
            for id in ids {
                if let Some(record) = state.tunnels.get_mut(&id) {
                    record.state = TunnelState::Stopping;
                    if let (Some(shutdown), Some(finished)) =
                        (record.shutdown.take(), record.finished.take())
                    {
                        expired.push((id, shutdown, finished));
                    }
                }
            }
            expired
        };

        for (id, shutdown, finished) in expired {
            tracing::info!(tunnel = %id, "tunnel TTL expired");
            let _ = shutdown.send(true);
            let _ = timeout(STOP_TIMEOUT, finished).await;
            self.metrics.expired.fetch_add(1, Ordering::Relaxed);
        }
    }

    async fn shutdown_all(&self) {
        let pairs = {
            let mut state = self.lock();
            let mut pairs = Vec::new();
            for record in state.tunnels.values_mut() {
                if record.state != TunnelState::Stopping {
                    record.state = TunnelState::Stopping;
                }
                if let (Some(shutdown), Some(finished)) =
                    (record.shutdown.take(), record.finished.take())
                {
                    pairs.push((shutdown, finished));
                }
            }
            pairs
        };

        for (shutdown, _) in &pairs {
            let _ = shutdown.send(true);
        }
        let mut waits = JoinSet::new();
        for (_, finished) in pairs {
            waits.spawn(async move {
                let _ = timeout(STOP_TIMEOUT, finished).await;
            });
        }
        while waits.join_next().await.is_some() {}
    }
}

enum RunOutcome {
    Exited(Result<()>),
    Stopped,
    Unhealthy,
}

#[allow(clippy::too_many_arguments)]
async fn supervise(
    manager: Arc<Manager>,
    id: String,
    slot: u8,
    relay_port: u16,
    logs: Arc<LogRing>,
    auth_file: Option<PathBuf>,
    credentials: Option<Arc<Credentials>>,
    mut node: Node,
    mut normalized: NormalizedConfig,
    activity: Arc<AtomicI64>,
    stop_rx: watch::Receiver<bool>,
    ready_tx: oneshot::Sender<Result<SocketAddr, ApiError>>,
    finished_tx: oneshot::Sender<()>,
) {
    let mut ready_tx = Some(ready_tx);
    let mut replacements = 0u32;
    let mut initial = true;

    loop {
        if *stop_rx.borrow() {
            if let Some(sender) = ready_tx.take() {
                let _ = sender.send(Err(ApiError::conflict("tunnel was cancelled")));
            }
            break;
        }

        let node_ip = match node.meta.ip.parse::<Ipv4Addr>() {
            Ok(ip) => ip,
            Err(error) => {
                if let Some(sender) = ready_tx.take() {
                    let _ = sender.send(Err(ApiError::bad_request(error)));
                }
                break;
            }
        };
        let config = match NetnsConfig::detect(slot, node_ip, relay_port) {
            Ok(config) => config,
            Err(error) => {
                if let Some(sender) = ready_tx.take() {
                    let _ = sender.send(Err(ApiError::internal(error)));
                }
                break;
            }
        };

        match Tunnel::start(
            config,
            &normalized,
            activity.clone(),
            logs.clone(),
            manager.instance.run_root().to_path_buf(),
            auth_file.clone(),
        )
        .await
        {
            Ok(mut tunnel) => {
                if *stop_rx.borrow() {
                    if let Some(sender) = ready_tx.take() {
                        let _ = sender.send(Err(ApiError::conflict("tunnel was cancelled")));
                    }
                    tunnel.cleanup(true).await;
                    break;
                }

                let endpoint = tunnel.endpoint();
                let direct = tunnel.direct();
                let dns = tunnel.dns();
                let stats_path = tunnel.stats_path();
                if let Err(error) = manager.mark_running(&id, endpoint, dns) {
                    if let Some(sender) = ready_tx.take() {
                        let _ = sender.send(Err(error));
                    }
                    tunnel.cleanup(true).await;
                    break;
                }
                if let Some(sender) = ready_tx.take() {
                    let _ = sender.send(Ok(endpoint));
                }
                initial = false;

                let (health_tx, health_rx) = oneshot::channel();
                let health = tokio::spawn(health_loop(
                    manager.clone(),
                    id.clone(),
                    direct,
                    stats_path,
                    stop_rx.clone(),
                    credentials.clone(),
                    health_tx,
                ));
                let outcome = tokio::select! {
                    result = tunnel.run() => RunOutcome::Exited(result),
                    _ = wait_stop(stop_rx.clone()) => RunOutcome::Stopped,
                    _ = health_rx => RunOutcome::Unhealthy,
                };
                health.abort();

                let should_replace = matches!(outcome, RunOutcome::Unhealthy)
                    || matches!(outcome, RunOutcome::Exited(Err(_)));
                let keep_logs = should_replace;
                if let RunOutcome::Exited(Err(error)) = &outcome {
                    tracing::warn!(tunnel = %id, %error, "tunnel exited");
                }
                tunnel.cleanup(keep_logs).await;

                if !should_replace {
                    break;
                }
                manager.blacklist(&node.meta.id, BLACKLIST_TTL_SECS);
                replacements += 1;
                if replacements > MAX_REPLACEMENTS {
                    manager.alert(
                        "critical",
                        "replacement_limit",
                        Some(&id),
                        Some(&node.meta.id),
                        "replacement limit reached",
                    );
                    tracing::warn!(tunnel = %id, "replacement limit reached");
                    break;
                }
                match replacement_for(&manager, &id, &node).await {
                    Some((new_node, new_normalized)) => {
                        node = new_node;
                        normalized = new_normalized;
                    }
                    None => break,
                }
            }
            Err(error) => {
                if initial {
                    manager.note_node_score(&node.meta.id, false);
                    manager.alert(
                        "warning",
                        "node_start_failed",
                        Some(&id),
                        Some(&node.meta.id),
                        error.to_string(),
                    );
                    manager.blacklist(&node.meta.id, BLACKLIST_TTL_SECS);
                    if let Some(sender) = ready_tx.take() {
                        let _ = sender.send(Err(ApiError::internal(error)));
                    }
                    break;
                }
                manager.blacklist(&node.meta.id, BLACKLIST_TTL_SECS);
                replacements += 1;
                if replacements > MAX_REPLACEMENTS {
                    manager.alert(
                        "critical",
                        "replacement_limit",
                        Some(&id),
                        Some(&node.meta.id),
                        "replacement limit reached",
                    );
                    break;
                }
                match replacement_for(&manager, &id, &node).await {
                    Some((new_node, new_normalized)) => {
                        node = new_node;
                        normalized = new_normalized;
                    }
                    None => break,
                }
            }
        }
    }

    manager.finish(&id);
    let _ = finished_tx.send(());
}

async fn replacement_for(
    manager: &Manager,
    id: &str,
    node: &Node,
) -> Option<(Node, NormalizedConfig)> {
    let proto = node.config.proto.as_deref().unwrap_or("tcp");
    match manager
        .replacement(&node.meta.id, &node.meta.country_short, proto)
        .await
    {
        Ok((new_node, new_normalized)) => {
            if let Err(error) = manager.mark_replacing(id, &new_node) {
                if error.status != StatusCode::CONFLICT {
                    manager.alert(
                        "warning",
                        "replacement_failed",
                        Some(id),
                        Some(&new_node.meta.id),
                        error.to_string(),
                    );
                }
                tracing::warn!(tunnel = %id, %error, "tunnel disappeared before replacement");
                return None;
            }
            manager.metrics.replacements.fetch_add(1, Ordering::Relaxed);
            manager.alert(
                "warning",
                "node_replaced",
                Some(id),
                Some(&node.meta.id),
                format!(
                    "replacing unhealthy node {} with {}",
                    node.meta.id, new_node.meta.id
                ),
            );
            tracing::info!(
                tunnel = %id,
                old = %node.meta.id,
                new = %new_node.meta.id,
                "replacing unhealthy tunnel"
            );
            Some((new_node, new_normalized))
        }
        Err(error) => {
            manager.alert(
                "critical",
                "replacement_exhausted",
                Some(id),
                Some(&node.meta.id),
                error.to_string(),
            );
            tracing::warn!(tunnel = %id, %error, "no replacement node available");
            None
        }
    }
}

async fn health_loop(
    manager: Arc<Manager>,
    id: String,
    probe_addr: SocketAddr,
    stats_path: PathBuf,
    stop_rx: watch::Receiver<bool>,
    credentials: Option<Arc<Credentials>>,
    fail_tx: oneshot::Sender<()>,
) {
    sleep(HEALTH_INITIAL_DELAY).await;
    let mut failures = 0u32;

    loop {
        if *stop_rx.borrow() {
            return;
        }

        if let Ok((rx_bytes, tx_bytes)) = read_agent_stats(&stats_path).await {
            manager.note_traffic(&id, rx_bytes, tx_bytes);
        }

        let result = timeout(PROBE_TIMEOUT, probe(probe_addr, credentials.as_deref())).await;
        let (ok, exit_ip, error) = match result {
            Ok(Ok(exit_ip)) => (true, exit_ip.map(|ip| ip.to_string()), None),
            Ok(Err(error)) => (false, None, Some(error.to_string())),
            Err(_) => (false, None, Some("probe timed out".to_owned())),
        };
        manager.note_probe(&id, ok, exit_ip, error);

        if ok {
            failures = 0;
        } else {
            failures += 1;
            if failures >= HEALTH_FAILURE_THRESHOLD {
                let _ = fail_tx.send(());
                return;
            }
        }

        tokio::select! {
            _ = sleep(HEALTH_INTERVAL) => {}
            _ = wait_stop(stop_rx.clone()) => return,
        }
    }
}

async fn read_agent_stats(path: &Path) -> Result<(u64, u64)> {
    let mut stream = timeout(Duration::from_secs(2), UnixStream::connect(path)).await??;
    let mut body = String::new();
    timeout(Duration::from_secs(2), stream.read_to_string(&mut body)).await??;
    let rx_bytes =
        stats_value(&body, "rx_bytes").ok_or_else(|| anyhow!("agent stats missing rx_bytes"))?;
    let tx_bytes =
        stats_value(&body, "tx_bytes").ok_or_else(|| anyhow!("agent stats missing tx_bytes"))?;
    Ok((rx_bytes, tx_bytes))
}

fn stats_value(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        line.strip_prefix(key)?
            .strip_prefix('=')?
            .trim()
            .parse()
            .ok()
    })
}

async fn probe(endpoint: SocketAddr, credentials: Option<&Credentials>) -> Result<Option<IpAddr>> {
    match probe_http(endpoint, credentials).await {
        Ok(exit_ip) => Ok(exit_ip),
        Err(http_error) => {
            probe_connect(endpoint, credentials, 443)
                .await
                .with_context(|| format!("HTTP exit-IP probe failed: {http_error}"))?;
            Ok(None)
        }
    }
}

async fn probe_http(
    endpoint: SocketAddr,
    credentials: Option<&Credentials>,
) -> Result<Option<IpAddr>> {
    let mut stream = open_proxy(endpoint, credentials, 80).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: api.ipify.org\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = Vec::new();
    match timeout(Duration::from_secs(3), stream.read_to_end(&mut response)).await {
        Ok(Ok(_)) => {}
        _ => return Ok(None),
    }
    let text = String::from_utf8_lossy(&response);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    Ok(body
        .split_whitespace()
        .find_map(|token| token.parse::<IpAddr>().ok()))
}

async fn probe_connect(
    endpoint: SocketAddr,
    credentials: Option<&Credentials>,
    port: u16,
) -> Result<()> {
    let _ = open_proxy(endpoint, credentials, port).await?;
    Ok(())
}

async fn open_proxy(
    endpoint: SocketAddr,
    credentials: Option<&Credentials>,
    target_port: u16,
) -> Result<TcpStream> {
    let mut stream = TcpStream::connect(endpoint).await?;
    let method = if credentials.is_some() { 0x02 } else { 0x00 };
    stream.write_all(&[5, 1, method]).await?;
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await?;
    if reply != [5, method] {
        bail!("SOCKS5 method was rejected");
    }
    if let Some(credentials) = credentials {
        let mut auth =
            Vec::with_capacity(3 + credentials.username.len() + credentials.password.len());
        auth.push(1);
        auth.push(credentials.username.len() as u8);
        auth.extend_from_slice(&credentials.username);
        auth.push(credentials.password.len() as u8);
        auth.extend_from_slice(&credentials.password);
        stream.write_all(&auth).await?;
        let mut status = [0u8; 2];
        stream.read_exact(&mut status).await?;
        if status != [1, 0] {
            bail!("SOCKS5 authentication failed");
        }
    }

    let domain = b"api.ipify.org";
    let mut request = Vec::with_capacity(7 + domain.len());
    request.extend_from_slice(&[5, 1, 0, 3, domain.len() as u8]);
    request.extend_from_slice(domain);
    request.extend_from_slice(&target_port.to_be_bytes());
    stream.write_all(&request).await?;

    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    if header[0] != 5 {
        bail!("unexpected SOCKS5 version {}", header[0]);
    }
    if header[1] != 0 {
        bail!("SOCKS5 CONNECT failed with code {}", header[1]);
    }
    let address_len = match header[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut length = [0u8; 1];
            stream.read_exact(&mut length).await?;
            length[0] as usize
        }
        other => bail!("unexpected SOCKS5 address type {other}"),
    };
    let mut rest = vec![0u8; address_len + 2];
    stream.read_exact(&mut rest).await?;
    Ok(stream)
}

async fn wait_stop(mut rx: watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn ttl_seconds(value: Option<u64>) -> Result<i64, ApiError> {
    let value = value.unwrap_or(3_600);
    if !(1..=86_400).contains(&value) {
        return Err(ApiError::bad_request(
            "ttl_sec must be between 1 and 86400 seconds",
        ));
    }
    i64::try_from(value).map_err(|_| ApiError::bad_request("ttl_sec is too large"))
}

fn choose_lru(entries: &[(String, i64)]) -> Option<String> {
    entries
        .iter()
        .min_by_key(|(_, last_used)| *last_used)
        .map(|(id, _)| id.clone())
}

fn choose_slot(
    requested: Option<u8>,
    used_ns: &HashSet<u8>,
    used_records: &HashSet<u8>,
    instance: &Instance,
) -> Result<u8, ApiError> {
    let (base, end) = (instance.slot_base(), instance.slot_end());
    if let Some(slot) = requested {
        if !instance.contains_slot(slot) {
            return Err(ApiError::bad_request(format!(
                "slot must be between {base} and {end} for this instance"
            )));
        }
        if used_ns.contains(&slot) || used_records.contains(&slot) {
            return Err(ApiError::conflict(format!("slot {slot} is in use")));
        }
        return Ok(slot);
    }

    for slot in base..=end {
        if !used_ns.contains(&slot) && !used_records.contains(&slot) {
            return Ok(slot);
        }
    }
    Err(ApiError::conflict("no free tunnel slot"))
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.to_string(),
        }
    }

    fn not_found(message: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.to_string(),
        }
    }

    fn conflict(message: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: message.to_string(),
        }
    }

    fn timeout(message: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::GATEWAY_TIMEOUT,
            message: message.to_string(),
        }
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: error.to_string(),
        }
    }

    fn join(error: tokio::task::JoinError) -> Self {
        Self::internal(error)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"error": self.message}))).into_response()
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_the_least_recently_used_tunnel() {
        let entries = vec![
            ("t1".to_owned(), 100),
            ("t2".to_owned(), 50),
            ("t3".to_owned(), 200),
        ];
        assert_eq!(choose_lru(&entries).as_deref(), Some("t2"));
    }

    #[test]
    fn blacklist_expires() {
        let manager = Manager::new(PathBuf::from("unused.db"), 8);
        manager.blacklist("node", 60);
        assert!(manager.blacklist_snapshot().contains("node"));
        manager.blacklist("node", -1);
        assert!(!manager.blacklist_snapshot().contains("node"));
    }

    #[test]
    fn validates_ttl() {
        assert_eq!(ttl_seconds(None).unwrap(), 3_600);
        assert_eq!(ttl_seconds(Some(10)).unwrap(), 10);
        assert!(ttl_seconds(Some(0)).is_err());
        assert!(ttl_seconds(Some(86_401)).is_err());
    }

    #[test]
    fn chooses_the_first_free_slot() {
        let used_ns = HashSet::new();
        let used_records = HashSet::new();
        assert_eq!(
            choose_slot(None, &used_ns, &used_records, &Instance::default()).unwrap(),
            1
        );
    }

    #[test]
    fn skips_used_slots() {
        let used_ns = HashSet::from([1, 3]);
        let used_records = HashSet::from([2, 4]);
        assert_eq!(
            choose_slot(None, &used_ns, &used_records, &Instance::default()).unwrap(),
            5
        );
    }

    #[test]
    fn respects_a_requested_slot() {
        let used_ns = HashSet::from([1]);
        let used_records = HashSet::new();
        assert_eq!(
            choose_slot(Some(7), &used_ns, &used_records, &Instance::default()).unwrap(),
            7
        );
        assert!(choose_slot(Some(1), &used_ns, &used_records, &Instance::default()).is_err());
        assert!(choose_slot(Some(0), &used_ns, &used_records, &Instance::default()).is_err());
    }

    #[test]
    fn traffic_counters_handle_counter_reset() {
        let mut traffic = TrafficCounters::default();
        traffic.update(100, 200);
        assert_eq!((traffic.rx_bytes, traffic.tx_bytes), (100, 200));
        traffic.update(150, 250);
        assert_eq!((traffic.rx_bytes, traffic.tx_bytes), (150, 250));
        traffic.update(10, 20);
        assert_eq!((traffic.rx_bytes, traffic.tx_bytes), (160, 270));
        traffic.update(0, 0);
        assert_eq!((traffic.rx_bytes, traffic.tx_bytes), (160, 270));
        traffic.update(5, 7);
        assert_eq!((traffic.rx_bytes, traffic.tx_bytes), (165, 277));
    }

    #[test]
    fn parses_agent_stats_fields() {
        let text = "active=0\nlast_error=\nrx_bytes=123\ntx_bytes=456\n";
        assert_eq!(stats_value(text, "rx_bytes"), Some(123));
        assert_eq!(stats_value(text, "tx_bytes"), Some(456));
        assert_eq!(stats_value(text, "rx_bytes_extra"), None);
    }

    #[test]
    fn compares_api_tokens_without_early_exit() {
        assert!(constant_time_eq(b"token-123", b"token-123"));
        assert!(!constant_time_eq(b"token-123", b"token-124"));
        assert!(!constant_time_eq(b"token", b"token-123"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn ewma_moves_toward_probe_outcomes() {
        let scores = NodeScores::default();
        assert_eq!(scores.score("node"), INITIAL_NODE_SCORE);
        scores.note("node", true);
        assert!((scores.score("node") - 0.65).abs() < 1e-9);
        scores.note("node", false);
        assert!((scores.score("node") - 0.455).abs() < 1e-9);
    }

    #[test]
    fn respects_instance_slot_range() {
        let instance = Instance::new("second", 9, 2).unwrap();
        let used_ns = HashSet::new();
        let used_records = HashSet::new();
        assert_eq!(
            choose_slot(None, &used_ns, &used_records, &instance).unwrap(),
            9
        );
        assert!(choose_slot(Some(1), &used_ns, &used_records, &instance).is_err());
        assert!(choose_slot(Some(9), &used_ns, &used_records, &instance).is_ok());
        assert!(choose_slot(Some(11), &used_ns, &used_records, &instance).is_err());
    }
}

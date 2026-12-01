//! Local HTTP control plane for M2.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{
    HeaderMap, HeaderValue, StatusCode, header::AUTHORIZATION, header::CACHE_CONTROL,
    header::CONTENT_TYPE, header::HOST, header::WWW_AUTHENTICATE, uri::Authority,
};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream, UdpSocket, UnixStream};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::alerts::{ALERT_CAPACITY, Alert, AlertStore, truncate_message};
use crate::db::Db;
use crate::logbuf::{self, LogRing};
use crate::model::{Node, NodeCheck, NodeFilter, NodeRow, SortBy};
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
const GATEWAY_PORT_START: u16 = 31_000;
const GATEWAY_PORT_COUNT: u16 = 254;
const VLESS_PORT_START: u16 = 32_000;
const SCAN_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const RESIDENTIAL_PROBE_URL: &str = "https://my.ippure.com/v1/info";
const DASHBOARD: &str = include_str!("../assets/dashboard.html");

type StopChannels = (Option<watch::Sender<bool>>, Option<oneshot::Receiver<()>>);

#[allow(clippy::too_many_arguments)]
pub async fn run(
    db_path: &Path,
    listen: SocketAddr,
    max_tunnels: usize,
    scan_concurrency: usize,
    auth_file: Option<PathBuf>,
    pac_file: Option<PathBuf>,
    prewarm_count: usize,
    prewarm_countries: Vec<String>,
    instance_name: String,
    slot_base: u8,
    api_token_file: Option<PathBuf>,
    vless_uuid: Option<String>,
) -> Result<()> {
    if !(1..=254).contains(&max_tunnels) {
        bail!("max_tunnels must be between 1 and 254");
    }
    if !(1..=8).contains(&scan_concurrency) {
        bail!("scan_concurrency must be between 1 and 8");
    }
    let scan_concurrency = scan_concurrency.min(max_tunnels);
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
    let vless = Arc::new(match vless_uuid.as_deref() {
        Some(value) => VlessConfig::parse(value)?,
        None => VlessConfig::generate(),
    });
    tracing::info!("VLESS TCP gateway enabled");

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
        scan: Arc::new(ScanStore::default()),
        scan_lock: Arc::new(AsyncMutex::new(())),
        scan_concurrency: Arc::new(AtomicUsize::new(scan_concurrency)),
        gateway_ports: Arc::new(Mutex::new(HashMap::new())),
        vless,
    };
    {
        let mut status = state.scan.lock();
        status.concurrency = scan_concurrency;
        status.max_tunnels = max_tunnels;
    }
    if let Err(error) = refresh_gateway_ports(&state).await {
        tracing::warn!(%error, "gateway port assignment failed");
    }
    start_gateway(state.clone(), listen.ip()).await;
    start_vless_gateway(state.clone(), listen.ip()).await;
    let app = router(state.clone()).layer(middleware::from_fn_with_state(
        state.clone(),
        require_api_token,
    ));
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("bind HTTP listener on {listen}"))?;
    println!("serving on http://{listen}");

    let scan_state = state.clone();
    let prewarm = (!prewarm_countries.is_empty()).then(|| {
        tracing::info!(?prewarm_countries, "prewarming tunnels");
        tokio::spawn(prewarm_tunnels(state, prewarm_countries))
    });
    let reaper = tokio::spawn(reap_loop(manager.clone()));
    let scanner = tokio::spawn(scan_loop(scan_state));
    let server_result = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = shutdown::wait().await;
        })
        .await;
    if let Some(task) = prewarm {
        task.abort();
    }
    reaper.abort();
    scanner.abort();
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
        .route("/v1/residential", get(residential_nodes))
        .route("/v1/scan/status", get(scan_status))
        .route("/v1/scan", post(trigger_scan))
        .route("/v1/scan/concurrency", post(set_scan_concurrency))
        .route("/v1/nodes", get(nodes))
        .route("/v1/nodes/fetch", post(refresh_nodes))
        .route("/v1/nodes/{id}/subscription", get(node_subscription))
        .route("/v1/nodes/{id}/latency", get(node_latency))
        .route("/v1/vpngate/latency", get(vpngate_latency))
        .route("/v1/subscription", get(subscription))
        .route("/v1/subscription/clash", get(clash_subscription))
        .route("/v1/subscription/vless", get(vless_subscription))
        .route(
            "/v1/subscription/clash-vless",
            get(clash_vless_subscription),
        )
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
    scan: Arc<ScanStore>,
    scan_lock: Arc<AsyncMutex<()>>,
    scan_concurrency: Arc<AtomicUsize>,
    gateway_ports: Arc<Mutex<HashMap<u16, String>>>,
    vless: Arc<VlessConfig>,
}

struct VlessConfig {
    bytes: [u8; 16],
    text: Arc<str>,
}

impl VlessConfig {
    fn parse(value: &str) -> Result<Self> {
        let hex: String = value
            .chars()
            .filter(|character| *character != '-')
            .collect();
        if hex.len() != 32 || !hex.chars().all(|character| character.is_ascii_hexdigit()) {
            bail!("vless_uuid must be a 32-hex-digit UUID");
        }
        let mut bytes = [0u8; 16];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)?;
        }
        Ok(Self {
            bytes,
            text: Arc::from(format!(
                "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                bytes[0],
                bytes[1],
                bytes[2],
                bytes[3],
                bytes[4],
                bytes[5],
                bytes[6],
                bytes[7],
                bytes[8],
                bytes[9],
                bytes[10],
                bytes[11],
                bytes[12],
                bytes[13],
                bytes[14],
                bytes[15]
            )),
        })
    }

    fn generate() -> Self {
        let mut bytes = [0u8; 16];
        if File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut bytes))
            .is_err()
        {
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0);
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = ((seed >> ((index % 16) * 8)) & 0xff) as u8;
            }
        }
        let text = format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            bytes[0],
            bytes[1],
            bytes[2],
            bytes[3],
            bytes[4],
            bytes[5],
            bytes[6],
            bytes[7],
            bytes[8],
            bytes[9],
            bytes[10],
            bytes[11],
            bytes[12],
            bytes[13],
            bytes[14],
            bytes[15]
        );
        Self {
            bytes,
            text: Arc::from(text),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ScanStatus {
    running: bool,
    phase: &'static str,
    total: usize,
    completed: usize,
    residential: usize,
    concurrency: usize,
    max_tunnels: usize,
    current: Option<String>,
    last_run_at: Option<i64>,
    last_error: Option<String>,
}

impl Default for ScanStatus {
    fn default() -> Self {
        Self {
            running: false,
            phase: "idle",
            total: 0,
            completed: 0,
            residential: 0,
            concurrency: 6,
            max_tunnels: 254,
            current: None,
            last_run_at: None,
            last_error: None,
        }
    }
}

#[derive(Default)]
struct ScanStore {
    status: Mutex<ScanStatus>,
}

impl ScanStore {
    fn lock(&self) -> MutexGuard<'_, ScanStatus> {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn snapshot(&self) -> ScanStatus {
        self.lock().clone()
    }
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
    let ip: IpAddr = node
        .meta
        .ip
        .parse()
        .map_err(|_| ApiError::bad_request(format!("node {id} has an invalid IP")))?;
    let port = node
        .config
        .remote_port
        .ok_or_else(|| ApiError::bad_request(format!("node {id} has no remote port")))?;

    let (latency_ms, error) = if node.config.proto.as_deref() == Some("udp") {
        probe_udp_latency(ip, port).await
    } else {
        let started = Instant::now();
        match timeout(
            Duration::from_secs(2),
            TcpStream::connect(SocketAddr::new(ip, port)),
        )
        .await
        {
            Ok(Ok(stream)) => {
                drop(stream);
                (Some(started.elapsed().as_secs_f64() * 1000.0), None)
            }
            Ok(Err(error)) => (None, Some(error.to_string())),
            Err(_) => (None, Some("connection timed out".to_owned())),
        }
    };
    Ok(Json(NodeLatency {
        node_id: id,
        latency_ms,
        error,
    }))
}

/// UDP nodes have no TCP listener by design. Probe the OpenVPN control channel
/// with a hard-reset packet and measure the server's reset response. VPN Gate
/// configs do not use tls-auth/tls-crypt, so the reset is answered directly.
async fn probe_udp_latency(ip: IpAddr, port: u16) -> (Option<f64>, Option<String>) {
    let bind = if ip.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let socket = match UdpSocket::bind(bind).await {
        Ok(socket) => socket,
        Err(error) => return (None, Some(error.to_string())),
    };
    if let Err(error) = socket.connect(SocketAddr::new(ip, port)).await {
        return (None, Some(error.to_string()));
    }
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos() as u64)
        .unwrap_or(0);
    let packet = openvpn_hard_reset_packet(seed);
    let started = Instant::now();
    if let Err(error) = socket.send(&packet).await {
        return (None, Some(error.to_string()));
    }
    let mut buffer = [0u8; 256];
    match timeout(Duration::from_secs(2), socket.recv(&mut buffer)).await {
        Ok(Ok(length)) if openvpn_hard_reset_reply(&buffer[..length]) => {
            (Some(started.elapsed().as_secs_f64() * 1000.0), None)
        }
        Ok(Ok(_)) => (None, Some("unexpected UDP response".to_owned())),
        Ok(Err(error)) => (None, Some(error.to_string())),
        Err(_) => (None, Some("UDP probe timed out".to_owned())),
    }
}

fn openvpn_hard_reset_packet(session_id: u64) -> Vec<u8> {
    let mut packet = Vec::with_capacity(14);
    packet.push(7 << 3); // P_CONTROL_HARD_RESET_CLIENT_V2, key id 0
    packet.extend_from_slice(&session_id.to_be_bytes());
    packet.extend_from_slice(&0u32.to_be_bytes());
    packet.push(0); // empty ACK array
    packet
}

fn openvpn_hard_reset_reply(packet: &[u8]) -> bool {
    packet.len() >= 14 && matches!(packet[0] >> 3, 2 | 8)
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

#[derive(Debug, Serialize)]
struct ResidentialNodeDto {
    node: NodeRow,
    check: NodeCheck,
    port: Option<u16>,
}

async fn residential_nodes(
    State(state): State<AppState>,
) -> Result<Json<Vec<ResidentialNodeDto>>, ApiError> {
    let db_path = state.manager.db_path.clone();
    let ports = state
        .gateway_ports
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let mut rows = tokio::task::spawn_blocking(move || {
        let db = Db::open(&db_path)?;
        let checks = db.checks()?;
        let nodes = db.list(&NodeFilter {
            limit: None,
            ..NodeFilter::default()
        })?;
        let ports_by_node: HashMap<String, u16> = ports
            .iter()
            .map(|(port, node)| (node.clone(), *port))
            .collect();
        let mut rows = Vec::new();
        for node in nodes {
            let Some(check) = checks.get(&node.meta.id) else {
                continue;
            };
            if !check.residential {
                continue;
            }
            rows.push(ResidentialNodeDto {
                port: ports_by_node.get(&node.meta.id).copied(),
                node,
                check: check.clone(),
            });
        }
        rows.sort_by(|left, right| {
            left.node
                .meta
                .country_short
                .cmp(&right.node.meta.country_short)
                .then_with(|| left.node.meta.ip.cmp(&right.node.meta.ip))
        });
        let mut seen = HashSet::new();
        rows.retain(|row| seen.insert(row.node.meta.ip.clone()));
        Ok::<_, anyhow::Error>(rows)
    })
    .await
    .map_err(ApiError::join)?
    .map_err(ApiError::internal)?;
    rows.retain(|row| row.port.is_some());
    Ok(Json(rows))
}

async fn scan_status(State(state): State<AppState>) -> Json<ScanStatus> {
    Json(state.scan.snapshot())
}

#[derive(Debug, Deserialize)]
struct ScanConcurrencyRequest {
    value: usize,
}

async fn set_scan_concurrency(
    State(state): State<AppState>,
    Json(request): Json<ScanConcurrencyRequest>,
) -> Result<Json<ScanStatus>, ApiError> {
    let max_tunnels = state.manager.max_tunnels;
    if !(1..=max_tunnels.min(8)).contains(&request.value) {
        return Err(ApiError::bad_request(format!(
            "scan concurrency must be between 1 and {}",
            max_tunnels.min(8)
        )));
    }
    state
        .scan_concurrency
        .store(request.value, Ordering::Relaxed);
    {
        let mut status = state.scan.lock();
        status.concurrency = request.value;
    }
    Ok(Json(state.scan.snapshot()))
}

async fn trigger_scan(State(state): State<AppState>) -> Json<ScanStatus> {
    if !state.scan.lock().running {
        let task_state = state.clone();
        tokio::spawn(async move {
            if let Err(error) = run_scan(&task_state).await {
                tracing::warn!(%error, "residential scan failed");
            }
        });
    }
    Json(state.scan.snapshot())
}

async fn scan_loop(state: AppState) {
    loop {
        if let Err(error) = run_scan(&state).await {
            tracing::warn!(%error, "residential scan failed");
        }
        sleep(SCAN_INTERVAL).await;
    }
}

async fn run_scan(state: &AppState) -> Result<()> {
    let _scan_guard = state.scan_lock.lock().await;
    {
        let mut status = state.scan.lock();
        status.running = true;
        status.phase = "fetching";
        status.total = 0;
        status.completed = 0;
        status.residential = 0;
        status.current = None;
        status.last_error = None;
    }
    let result = run_scan_inner(state).await;
    if let Err(error) = &result {
        let mut status = state.scan.lock();
        status.running = false;
        status.phase = "error";
        status.current = None;
        status.last_error = Some(error.to_string());
    }
    result
}

async fn run_scan_inner(state: &AppState) -> Result<()> {
    let source = crate::api::API_URL;
    let fetched = crate::api::fetch_nodes(source, Duration::from_secs(30))
        .await
        .context("fetch VPN Gate catalog")?;
    let node_count = fetched.len();
    let db_path = state.manager.db_path.clone();
    let source_owned = source.to_owned();
    let fetched_for_db = fetched.clone();
    tokio::task::spawn_blocking(move || {
        let mut db = Db::open(&db_path)?;
        db.replace_all(&fetched_for_db, &source_owned, 0)?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|error| anyhow!("scan database task failed: {error}"))??;
    if let Err(error) = refresh_gateway_ports(state).await {
        tracing::warn!(%error, "gateway refresh after fetch failed");
    }

    let concurrency = state
        .scan_concurrency
        .load(Ordering::Relaxed)
        .clamp(1, state.manager.max_tunnels);
    {
        let mut status = state.scan.lock();
        status.phase = "verifying";
        status.total = node_count;
        status.current = Some(format!("{concurrency} 并发"));
    }

    let semaphore = Arc::new(Semaphore::new(concurrency));
    let mut tasks = JoinSet::new();
    for node in fetched {
        let node_id = node.meta.id;
        let task_state = state.clone();
        let permit = semaphore.clone();
        tasks.spawn(async move {
            let _permit = permit
                .acquire_owned()
                .await
                .expect("scan semaphore should stay open");
            let check = scan_node(&task_state, &node_id).await;
            (node_id, check)
        });
    }

    let mut completed = 0usize;
    while let Some(result) = tasks.join_next().await {
        let (node_id, check) = match result {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, "residential scan task failed");
                continue;
            }
        };
        let residential = check.residential;
        let db_path = state.manager.db_path.clone();
        let check_for_db = check.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = Db::open(&db_path)?;
            db.save_check(&check_for_db)
        })
        .await
        .map_err(|error| anyhow!("scan database task failed: {error}"))?
        .context("save residential check")?;
        completed += 1;
        {
            let mut status = state.scan.lock();
            status.completed = completed;
            status.residential += usize::from(residential);
        }
        if completed % concurrency == 0 {
            if let Err(error) = refresh_gateway_ports(state).await {
                tracing::warn!(%error, node_id, "gateway refresh during scan failed");
            }
        }
    }

    if let Err(error) = refresh_gateway_ports(state).await {
        tracing::warn!(%error, "gateway refresh after scan failed");
    }
    {
        let mut status = state.scan.lock();
        status.running = false;
        status.phase = "ready";
        status.current = None;
        status.last_run_at = Some(now_unix());
    }
    Ok(())
}

async fn scan_node(state: &AppState, node_id: &str) -> NodeCheck {
    let mut temporary_id = None;
    let endpoint = match wait_for_node_endpoint(state, node_id, 2).await {
        Some(endpoint) => Some(endpoint),
        None => {
            let request = CreateTunnelRequest {
                node_id: Some(node_id.to_owned()),
                country: None,
                proto: None,
                slot: None,
                ttl_sec: Some(300),
            };
            let created = create_tunnel_locked(state, request, false, TunnelOrigin::Scan).await;
            match created {
                Ok(dto) => {
                    temporary_id = Some(dto.id);
                    dto.socks5.and_then(|value| value.parse().ok())
                }
                Err(error) => {
                    if let Some(endpoint) = wait_for_node_endpoint(state, node_id, 90).await {
                        Some(endpoint)
                    } else {
                        return failed_check(node_id, format!("start tunnel: {error}"));
                    }
                }
            }
        }
    };

    let Some(endpoint) = endpoint else {
        if let Some(id) = temporary_id {
            stop_scan_tunnel(state, &id).await;
        }
        return failed_check(node_id, "tunnel has no SOCKS5 endpoint".to_owned());
    };

    let result = probe_residential(endpoint).await;
    if let Some(id) = temporary_id {
        stop_scan_tunnel(state, &id).await;
    }
    match result {
        Ok(info) => NodeCheck {
            node_id: node_id.to_owned(),
            checked_at: now_unix(),
            reachable: true,
            residential: info.is_residential.unwrap_or(false),
            egress_ip: info.ip,
            country: info.country,
            asn: info.asn,
            organization: info.as_organization,
            fraud_score: info.fraud_score,
            error: None,
        },
        Err(error) => failed_check(node_id, error.to_string()),
    }
}

fn failed_check(node_id: &str, error: String) -> NodeCheck {
    NodeCheck {
        node_id: node_id.to_owned(),
        checked_at: now_unix(),
        reachable: false,
        residential: false,
        egress_ip: None,
        country: None,
        asn: None,
        organization: None,
        fraud_score: None,
        error: Some(error),
    }
}

async fn stop_scan_tunnel(state: &AppState, tunnel_id: &str) {
    let Ok((shutdown, finished)) = state.manager.begin_stop(tunnel_id) else {
        return;
    };
    if let Some(sender) = shutdown {
        let _ = sender.send(true);
    }
    if let Some(finished) = finished {
        let _ = timeout(STOP_TIMEOUT, finished).await;
    }
}

async fn wait_for_node_endpoint(
    state: &AppState,
    node_id: &str,
    attempts: u32,
) -> Option<SocketAddr> {
    for attempt in 0..attempts {
        let dto = state.manager.dto_by_node(node_id)?;
        if dto.state == "running" {
            return dto.socks5.and_then(|value| value.parse().ok());
        }
        if dto.state != "starting" {
            return None;
        }
        if attempt + 1 < attempts {
            sleep(Duration::from_millis(500)).await;
        }
    }
    None
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResidentialInfo {
    ip: Option<String>,
    country: Option<String>,
    asn: Option<i64>,
    as_organization: Option<String>,
    fraud_score: Option<i64>,
    is_residential: Option<bool>,
}

async fn probe_residential(endpoint: SocketAddr) -> Result<ResidentialInfo> {
    let proxy = reqwest::Proxy::all(format!("socks5h://{endpoint}"))
        .context("build residential probe proxy")?;
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(Duration::from_secs(20))
        .user_agent(concat!("vpngate-socks/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("build residential probe client")?;
    let response = client
        .get(RESIDENTIAL_PROBE_URL)
        .send()
        .await
        .context("request residential probe")?;
    if !response.status().is_success() {
        bail!("residential probe returned HTTP {}", response.status());
    }
    response
        .json()
        .await
        .context("parse residential probe response")
}

async fn refresh_gateway_ports(state: &AppState) -> Result<HashMap<String, u16>> {
    let db_path = state.manager.db_path.clone();
    let mapping = tokio::task::spawn_blocking(move || {
        let mut db = Db::open(&db_path)?;
        let checks = db.checks()?;
        let nodes = db.list(&NodeFilter {
            limit: None,
            ..NodeFilter::default()
        })?;
        let current: HashSet<String> = nodes.into_iter().map(|node| node.meta.id).collect();
        let mut ids: Vec<String> = checks
            .values()
            .filter(|check| check.residential && current.contains(&check.node_id))
            .map(|check| check.node_id.clone())
            .collect();
        ids.sort();
        db.assign_gateway_ports(&ids)
    })
    .await
    .map_err(|error| anyhow!("gateway port task failed: {error}"))??;
    let reverse = mapping
        .iter()
        .map(|(node_id, port)| (*port, node_id.clone()))
        .collect();
    *state
        .gateway_ports
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = reverse;
    Ok(mapping)
}

async fn start_gateway(state: AppState, bind: IpAddr) {
    for offset in 0..GATEWAY_PORT_COUNT {
        let port = GATEWAY_PORT_START + offset;
        let listener = match TcpListener::bind(SocketAddr::new(bind, port)).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(port, %error, "gateway port bind failed");
                continue;
            }
        };
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((client, _peer)) = listener.accept().await else {
                    return;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let node_id = state
                        .gateway_ports
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&port)
                        .cloned();
                    let Some(node_id) = node_id else {
                        return;
                    };
                    let Some(endpoint) = gateway_endpoint(&state, &node_id).await else {
                        return;
                    };
                    let Ok(mut upstream) = TcpStream::connect(endpoint).await else {
                        return;
                    };
                    let mut client = client;
                    let _ = copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
    }
}

async fn start_vless_gateway(state: AppState, bind: IpAddr) {
    for offset in 0..GATEWAY_PORT_COUNT {
        let socks_port = GATEWAY_PORT_START + offset;
        let port = VLESS_PORT_START + offset;
        let listener = match TcpListener::bind(SocketAddr::new(bind, port)).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(port, %error, "VLESS port bind failed");
                continue;
            }
        };
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((client, _peer)) = listener.accept().await else {
                    return;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let node_id = state
                        .gateway_ports
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&socks_port)
                        .cloned();
                    let Some(node_id) = node_id else {
                        return;
                    };
                    if let Err(error) = vless_connection(&state, &node_id, client).await {
                        tracing::debug!(%error, node_id, "VLESS connection failed");
                    }
                });
            }
        });
    }
}

enum VlessTarget {
    Ipv4([u8; 4]),
    Domain(Vec<u8>),
    Ipv6([u8; 16]),
}

impl VlessTarget {
    fn socks_request(&self, port: u16) -> Vec<u8> {
        let mut request = vec![5, 1, 0];
        match self {
            Self::Ipv4(address) => {
                request.push(1);
                request.extend_from_slice(address);
            }
            Self::Domain(address) => {
                request.push(3);
                request.push(address.len() as u8);
                request.extend_from_slice(address);
            }
            Self::Ipv6(address) => {
                request.push(4);
                request.extend_from_slice(address);
            }
        }
        request.extend_from_slice(&port.to_be_bytes());
        request
    }
}

async fn vless_connection(state: &AppState, node_id: &str, mut client: TcpStream) -> Result<()> {
    let (target, target_port) = timeout(
        Duration::from_secs(10),
        read_vless_target(&mut client, &state.vless.bytes),
    )
    .await
    .context("VLESS header timeout")??;
    let endpoint = gateway_endpoint(state, node_id)
        .await
        .context("start tunnel for VLESS client")?;
    let upstream = TcpStream::connect(endpoint)
        .await
        .context("connect to tunnel SOCKS5 relay")?;
    let mut upstream =
        socks5_connect(upstream, &target, target_port, state.credentials.as_deref()).await?;
    client
        .write_all(&[0, 0])
        .await
        .context("write VLESS response")?;
    copy_bidirectional(&mut client, &mut upstream)
        .await
        .context("relay VLESS traffic")?;
    Ok(())
}

async fn read_vless_target(
    stream: &mut TcpStream,
    expected_uuid: &[u8; 16],
) -> Result<(VlessTarget, u16)> {
    let mut version = [0u8; 1];
    stream.read_exact(&mut version).await?;
    if version[0] != 0 {
        bail!("unsupported VLESS version");
    }
    let mut uuid = [0u8; 16];
    stream.read_exact(&mut uuid).await?;
    if !constant_time_eq(&uuid, expected_uuid) {
        bail!("invalid VLESS UUID");
    }
    let mut addon_length = [0u8; 1];
    stream.read_exact(&mut addon_length).await?;
    if addon_length[0] > 0 {
        let mut addons = vec![0u8; usize::from(addon_length[0])];
        stream.read_exact(&mut addons).await?;
    }
    let mut command = [0u8; 1];
    stream.read_exact(&mut command).await?;
    if command[0] != 1 {
        bail!("only VLESS TCP commands are supported");
    }
    let mut port = [0u8; 2];
    stream.read_exact(&mut port).await?;
    let target_port = u16::from_be_bytes(port);
    let mut address_type = [0u8; 1];
    stream.read_exact(&mut address_type).await?;
    let target = match address_type[0] {
        1 => {
            let mut address = [0u8; 4];
            stream.read_exact(&mut address).await?;
            VlessTarget::Ipv4(address)
        }
        2 => {
            let mut length = [0u8; 1];
            stream.read_exact(&mut length).await?;
            let mut address = vec![0u8; usize::from(length[0])];
            stream.read_exact(&mut address).await?;
            VlessTarget::Domain(address)
        }
        3 => {
            let mut address = [0u8; 16];
            stream.read_exact(&mut address).await?;
            VlessTarget::Ipv6(address)
        }
        _ => bail!("unsupported VLESS address type"),
    };
    Ok((target, target_port))
}

async fn socks5_connect(
    mut stream: TcpStream,
    target: &VlessTarget,
    port: u16,
    credentials: Option<&Credentials>,
) -> Result<TcpStream> {
    if let Some(credentials) = credentials {
        stream.write_all(&[5, 1, 2]).await?;
        let mut method = [0u8; 2];
        stream.read_exact(&mut method).await?;
        if method != [5, 2] {
            bail!("tunnel SOCKS5 did not accept username/password auth");
        }
        let mut auth = vec![1u8, credentials.username.len() as u8];
        auth.extend_from_slice(&credentials.username);
        auth.push(credentials.password.len() as u8);
        auth.extend_from_slice(&credentials.password);
        stream.write_all(&auth).await?;
        let mut response = [0u8; 2];
        stream.read_exact(&mut response).await?;
        if response[1] != 0 {
            bail!("tunnel SOCKS5 authentication failed");
        }
    } else {
        stream.write_all(&[5, 1, 0]).await?;
        let mut method = [0u8; 2];
        stream.read_exact(&mut method).await?;
        if method != [5, 0] {
            bail!("tunnel SOCKS5 did not accept no-auth");
        }
    }

    stream.write_all(&target.socks_request(port)).await?;
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[0] != 5 || head[1] != 0 {
        bail!("tunnel SOCKS5 CONNECT failed with status {}", head[1]);
    }
    let extra = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut length = [0u8; 1];
            stream.read_exact(&mut length).await?;
            usize::from(length[0])
        }
        _ => bail!("tunnel SOCKS5 returned an unsupported address type"),
    };
    let mut discard = vec![0u8; extra + 2];
    stream.read_exact(&mut discard).await?;
    Ok(stream)
}

async fn gateway_endpoint(state: &AppState, node_id: &str) -> Option<SocketAddr> {
    // Tunnels are created explicitly from the dashboard (POST /v1/tunnels).
    // A gateway client can only use a manually connected node.
    for attempt in 0..4 {
        let dto = state.manager.dto_by_node(node_id)?;
        if dto.origin != "manual" {
            return None;
        }
        if dto.state == "running" {
            return dto.socks5.and_then(|value| value.parse().ok());
        }
        if dto.state != "starting" {
            return None;
        }
        if attempt < 3 {
            sleep(Duration::from_millis(500)).await;
        }
    }
    None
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
    let dto = create_tunnel_locked(&state, request, true, TunnelOrigin::Manual).await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn create_tunnel_locked(
    state: &AppState,
    request: CreateTunnelRequest,
    evict: bool,
    origin: TunnelOrigin,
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
        origin,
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
            match create_tunnel_locked(&state, request, false, TunnelOrigin::Prewarm).await {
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

fn share_fragment(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn advertised_host(headers: &HeaderMap) -> String {
    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Authority>().ok())
        .map(|authority| authority.host().to_owned())
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_owned())
}

fn uri_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

fn share_uri(port: u16, node: &NodeRow, host: &str) -> String {
    let name = format!("{}-{}", node.meta.country_short, node.meta.ip);
    format!(
        "socks://{}:{port}#{}",
        uri_host(host),
        share_fragment(&name)
    )
}

async fn residential_share_rows(
    state: &AppState,
) -> Result<Vec<(NodeRow, NodeCheck, u16)>, ApiError> {
    let db_path = state.manager.db_path.clone();
    let ports = state
        .gateway_ports
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    tokio::task::spawn_blocking(move || {
        let db = Db::open(&db_path)?;
        let checks = db.checks()?;
        let nodes = db.list(&NodeFilter {
            limit: None,
            ..NodeFilter::default()
        })?;
        let ports_by_node: HashMap<String, u16> = ports
            .iter()
            .map(|(port, node)| (node.clone(), *port))
            .collect();
        let mut rows = Vec::new();
        for node in nodes {
            let Some(check) = checks.get(&node.meta.id) else {
                continue;
            };
            let Some(port) = ports_by_node.get(&node.meta.id).copied() else {
                continue;
            };
            if check.residential {
                rows.push((node, check.clone(), port));
            }
        }
        rows.sort_by(|left, right| {
            left.0
                .meta
                .country_short
                .cmp(&right.0.meta.country_short)
                .then_with(|| left.0.meta.ip.cmp(&right.0.meta.ip))
        });
        let mut seen = HashSet::new();
        rows.retain(|row| seen.insert(row.0.meta.ip.clone()));
        Ok::<_, anyhow::Error>(rows)
    })
    .await
    .map_err(ApiError::join)?
    .map_err(ApiError::internal)
}

async fn active_share_rows(state: &AppState) -> Result<Vec<(NodeRow, NodeCheck, u16)>, ApiError> {
    let active: HashSet<String> = state
        .manager
        .list()
        .into_iter()
        .filter(|tunnel| tunnel.state == "running" && tunnel.origin == "manual")
        .map(|tunnel| tunnel.node_id)
        .collect();
    if active.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = residential_share_rows(state).await?;
    rows.retain(|(node, _, _)| active.contains(&node.meta.id));
    Ok(rows)
}

async fn subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let rows = active_share_rows(&state).await?;
    let host = advertised_host(&headers);
    let body = rows
        .iter()
        .map(|(node, _, port)| share_uri(*port, node, &host))
        .collect::<Vec<_>>()
        .join("\n");
    let encoded = BASE64_STANDARD.encode(body);
    let mut response = encoded.into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn clash_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let rows = active_share_rows(&state).await?;
    let host = advertised_host(&headers);
    let mut body = if rows.is_empty() {
        String::from("proxies: []\n")
    } else {
        String::from("proxies:\n")
    };
    let mut names = Vec::new();
    for (node, _, port) in &rows {
        let name = format!("{}-{}", node.meta.country_short, node.meta.ip);
        body.push_str(&format!(
            "  - name: {}\n    type: socks5\n    server: {}\n    port: {port}\n    udp: false\n",
            yaml_string(&name),
            yaml_string(&host)
        ));
        names.push(name);
    }
    if !names.is_empty() {
        body.push_str("proxy-groups:\n  - name: \"住宅节点\"\n    type: select\n    proxies:\n");
        for name in &names {
            body.push_str(&format!("      - {}\n", yaml_string(name)));
        }
        body.push_str("rules:\n  - \"MATCH,住宅节点\"\n");
    }
    let mut response = body.into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/yaml; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn vless_port(socks_port: u16) -> Option<u16> {
    let offset = socks_port.checked_sub(GATEWAY_PORT_START)?;
    (offset < GATEWAY_PORT_COUNT).then(|| VLESS_PORT_START + offset)
}

fn share_vless_uri(port: u16, node: &NodeRow, host: &str, uuid: &str) -> String {
    let name = format!("{}-{}", node.meta.country_short, node.meta.ip);
    format!(
        "vless://{uuid}@{}:{port}?encryption=none&security=none&type=tcp&headerType=none#{}",
        uri_host(host),
        share_fragment(&name)
    )
}

async fn vless_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let rows = active_share_rows(&state).await?;
    let host = advertised_host(&headers);
    let body = rows
        .iter()
        .filter_map(|(node, _, socks_port)| {
            let vless_port = vless_port(*socks_port)?;
            Some(share_vless_uri(vless_port, node, &host, &state.vless.text))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let encoded = BASE64_STANDARD.encode(body);
    let mut response = encoded.into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn clash_vless_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let rows = active_share_rows(&state).await?;
    let host = advertised_host(&headers);
    let mut body = if rows.is_empty() {
        String::from("proxies: []\n")
    } else {
        String::from("proxies:\n")
    };
    let mut names = Vec::new();
    for (node, _, socks_port) in &rows {
        let Some(port) = vless_port(*socks_port) else {
            continue;
        };
        let name = format!("VLESS-{}-{}", node.meta.country_short, node.meta.ip);
        body.push_str(&format!(
            "  - name: {}\n    type: vless\n    server: {}\n    port: {port}\n    uuid: {}\n    network: tcp\n    tls: false\n    udp: false\n",
            yaml_string(&name),
            yaml_string(&host),
            yaml_string(&state.vless.text)
        ));
        names.push(name);
    }
    if !names.is_empty() {
        body.push_str("proxy-groups:\n  - name: \"VLESS 住宅\"\n    type: select\n    proxies:\n");
        for name in &names {
            body.push_str(&format!("      - {}\n", yaml_string(name)));
        }
        body.push_str("rules:\n  - \"MATCH,VLESS 住宅\"\n");
    }
    let mut response = body.into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/yaml; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn yaml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

async fn node_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    let rows = active_share_rows(&state).await?;
    let host = advertised_host(&headers);
    let (node, _, port) = rows
        .into_iter()
        .find(|(node, _, _)| node.meta.id == id)
        .ok_or_else(|| ApiError::not_found(format!("residential node {id} not found")))?;
    let mut response = share_uri(port, &node, &host).into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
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
    origin: TunnelOrigin,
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
enum TunnelOrigin {
    Manual,
    Scan,
    Prewarm,
}

impl TunnelOrigin {
    fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Scan => "scan",
            Self::Prewarm => "prewarm",
        }
    }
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
    origin: &'static str,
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
            origin: record.origin.as_str(),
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
        origin: TunnelOrigin,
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
                origin,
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

    fn dto_by_node(&self, node_id: &str) -> Option<TunnelDto> {
        let state = self.lock();
        state
            .tunnels
            .values()
            .find(|record| record.node_id == node_id)
            .map(TunnelDto::from)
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
    fn parses_vless_uuid_and_maps_ports() {
        let config = VlessConfig::parse("fd9ea966-1804-493f-9103-ab34e8bb7eaf").unwrap();
        assert_eq!(config.text.as_ref(), "fd9ea966-1804-493f-9103-ab34e8bb7eaf");
        assert!(VlessConfig::parse("not-a-uuid").is_err());
        assert_eq!(vless_port(31_000), Some(32_000));
        assert_eq!(vless_port(31_253), Some(32_253));
        assert_eq!(vless_port(30_999), None);
    }

    #[test]
    fn derives_subscription_host_from_request() {
        let mut headers = HeaderMap::new();
        headers.insert(HOST, HeaderValue::from_static("203.0.113.10:8080"));
        assert_eq!(advertised_host(&headers), "203.0.113.10");
        assert_eq!(uri_host("203.0.113.10"), "203.0.113.10");
        assert_eq!(uri_host("2001:db8::1"), "[2001:db8::1]");
        assert_eq!(uri_host("[2001:db8::1]"), "[2001:db8::1]");
        assert_eq!(advertised_host(&HeaderMap::new()), "127.0.0.1");
    }

    #[test]
    fn builds_and_checks_openvpn_hard_reset_probe_packets() {
        let packet = openvpn_hard_reset_packet(0x0102_0304_0506_0708);
        assert_eq!(packet.len(), 14);
        assert_eq!(packet[0] >> 3, 7);
        assert_eq!(&packet[1..9], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&packet[9..13], &[0, 0, 0, 0]);
        assert_eq!(packet[13], 0);

        let mut reply = packet.clone();
        reply[0] = 8 << 3;
        assert!(openvpn_hard_reset_reply(&reply));
        assert!(!openvpn_hard_reset_reply(&reply[..13]));
        reply[0] = 1 << 3;
        assert!(!openvpn_hard_reset_reply(&reply));
    }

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

//! Data types shared by the API parser, database, CLI, and HTTP API.

use serde::{Deserialize, Serialize};

/// The parts of an embedded OpenVPN configuration that are useful for
/// filtering and diagnostics. The raw configuration is kept separately.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ConfigMeta {
    pub proto: Option<String>,
    pub remote_host: Option<String>,
    pub remote_port: Option<u16>,
    pub cipher: Option<String>,
}

/// Node metadata as returned by the VPN Gate API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeMeta {
    pub id: String,
    pub hostname: String,
    pub ip: String,
    pub country_long: String,
    pub country_short: String,
    pub score: i64,
    pub ping: i64,
    pub speed: i64,
    pub num_vpn_sessions: i64,
    pub uptime: i64,
    pub total_users: i64,
    pub total_traffic: i64,
    pub log_type: String,
    pub operator: String,
    pub message: String,
}

/// A parsed node, including its raw OpenVPN configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub meta: NodeMeta,
    pub config: ConfigMeta,
    pub config_b64: String,
}

/// A node read from the cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeRow {
    pub meta: NodeMeta,
    pub config: ConfigMeta,
    pub fetched_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortBy {
    #[default]
    Score,
    Ping,
    Speed,
}

#[derive(Debug, Clone, Default)]
pub struct NodeFilter {
    pub country: Option<String>,
    pub proto: Option<String>,
    pub min_speed: Option<i64>,
    pub max_ping: Option<i64>,
    pub sort: SortBy,
    /// `None` or `Some(0)` means no limit.
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCheck {
    pub node_id: String,
    pub checked_at: i64,
    pub reachable: bool,
    pub residential: bool,
    pub egress_ip: Option<String>,
    pub country: Option<String>,
    pub asn: Option<i64>,
    pub organization: Option<String>,
    pub fraud_score: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRun {
    pub fetched_at: i64,
    pub source: String,
    pub node_count: i64,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stats {
    pub total: i64,
    pub by_country: Vec<(String, i64)>,
    pub by_proto: Vec<(Option<String>, i64)>,
    pub last_fetch: Option<FetchRun>,
}

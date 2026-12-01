//! Command-line interface for M0.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::model::SortBy;

#[derive(Debug, Parser)]
#[command(
    name = "vpngate-socks",
    version,
    about = "VPN Gate node catalog and local SOCKS5 tunnel"
)]
pub struct Cli {
    /// SQLite database path
    #[arg(
        long,
        global = true,
        env = "VPNGATE_SOCKS_DB",
        default_value = "vpngate.db",
        value_name = "PATH"
    )]
    pub db: PathBuf,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Manage the cached VPN Gate node catalog
    Nodes {
        #[command(subcommand)]
        command: NodesCommand,
    },

    /// Run the local HTTP control plane
    Serve {
        /// HTTP listen address
        #[arg(long, default_value = "127.0.0.1:8080", value_name = "ADDR")]
        listen: String,

        /// Maximum concurrent tunnels (1..=254; 254 is effectively unlimited)
        #[arg(long, default_value_t = 254, value_name = "N")]
        max_tunnels: usize,

        /// Concurrent residential checks per scan (1..=8, capped by max-tunnels)
        #[arg(
            long,
            default_value_t = 6,
            env = "VPNGATE_SOCKS_SCAN_CONCURRENCY",
            value_name = "N"
        )]
        scan_concurrency: usize,

        /// Optional RFC1929 credentials file (username:password)
        #[arg(long, env = "VPNGATE_SOCKS_AUTH_FILE", value_name = "PATH")]
        auth_file: Option<PathBuf>,

        /// Optional PAC rules JSON (domain suffix to tunnel id)
        #[arg(long, env = "VPNGATE_SOCKS_PAC_FILE", value_name = "PATH")]
        pac_file: Option<PathBuf>,

        /// Prewarm this many top-country tunnels at startup
        #[arg(
            long,
            default_value_t = 0,
            env = "VPNGATE_SOCKS_PREWARM",
            value_name = "N"
        )]
        prewarm: usize,

        /// Countries to prewarm instead of top-N (comma-separated)
        #[arg(
            long = "prewarm-country",
            value_delimiter = ',',
            env = "VPNGATE_SOCKS_PREWARM_COUNTRIES",
            value_name = "CC"
        )]
        prewarm_countries: Vec<String>,

        /// Instance name for independent run directory/reconciliation
        #[arg(
            long,
            env = "VPNGATE_SOCKS_INSTANCE",
            default_value = "default",
            value_name = "NAME"
        )]
        instance: String,

        /// First global slot owned by this instance
        #[arg(
            long,
            env = "VPNGATE_SOCKS_SLOT_BASE",
            default_value_t = 1,
            value_name = "N"
        )]
        slot_base: u8,

        /// Optional bearer token file for /v1 API authentication
        #[arg(long, env = "VPNGATE_SOCKS_API_TOKEN_FILE", value_name = "PATH")]
        api_token_file: Option<PathBuf>,

        /// Optional UUID for the VLESS TCP gateway; generated when omitted
        #[arg(long, env = "VPNGATE_SOCKS_VLESS_UUID", value_name = "UUID")]
        vless_uuid: Option<String>,
    },

    /// Create a foreground VPN tunnel and local SOCKS5 endpoint
    Tunnel {
        #[command(subcommand)]
        command: TunnelCommand,
    },

    /// Internal SOCKS5 data-plane agent
    #[command(hide = true)]
    Agent {
        /// Listen address inside the tunnel namespace
        #[arg(long, value_name = "ADDR")]
        listen: String,

        /// Upstream DNS resolver
        #[arg(long, value_name = "IP")]
        dns: String,

        /// Optional stats Unix socket
        #[arg(long, value_name = "PATH")]
        stats: Option<PathBuf>,

        /// UDP ASSOCIATE listen address inside the tunnel namespace
        #[arg(long, value_name = "ADDR")]
        udp_listen: Option<String>,

        /// Public UDP relay address returned to SOCKS5 clients
        #[arg(long, value_name = "ADDR")]
        udp_public: Option<String>,

        /// Optional RFC1929 credentials file (username:password)
        #[arg(long, value_name = "PATH")]
        auth_file: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum NodesCommand {
    /// Fetch the API and atomically replace the catalog
    Fetch {
        /// API URL
        #[arg(
            long,
            default_value = "https://www.vpngate.net/api/iphone/",
            value_name = "URL"
        )]
        source: String,

        /// HTTP timeout in seconds
        #[arg(long, default_value_t = 30, value_name = "SECS")]
        timeout: u64,
    },

    /// List cached nodes
    List {
        /// ISO country code, case-insensitive (e.g. JP)
        #[arg(long, value_name = "CC")]
        country: Option<String>,

        /// Filter by tunnel protocol
        #[arg(long, value_enum, value_name = "PROTO")]
        proto: Option<Proto>,

        /// Minimum API Speed value (relative, not a byte rate)
        #[arg(long, value_name = "N")]
        min_speed: Option<i64>,

        /// Maximum API Ping value in milliseconds
        #[arg(long, value_name = "MS")]
        max_ping: Option<i64>,

        /// Sort order
        #[arg(long, value_enum, default_value = "score", value_name = "FIELD")]
        sort: SortArg,

        /// Maximum rows; 0 means all
        #[arg(long, default_value_t = 20, value_name = "N")]
        limit: usize,
    },

    /// Show catalog statistics
    Stats,

    /// Show one cached node and its normalized OpenVPN config
    Show {
        /// Node ID from `nodes list` (ip:port)
        #[arg(value_name = "NODE_ID")]
        node_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum TunnelCommand {
    /// Create a tunnel in the foreground; Ctrl-C tears it down
    Up {
        /// Node ID from `nodes list` (ip:port)
        #[arg(value_name = "NODE_ID")]
        node_id: String,

        /// Namespace/slot number, 1..254
        #[arg(long, value_name = "N")]
        slot: Option<u8>,

        /// Loopback relay port; defaults to 20000 + slot
        #[arg(long, value_name = "PORT")]
        relay_port: Option<u16>,

        /// Optional RFC1929 credentials file (username:password)
        #[arg(long, env = "VPNGATE_SOCKS_AUTH_FILE", value_name = "PATH")]
        auth_file: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SortArg {
    Score,
    Ping,
    Speed,
}

impl From<SortArg> for SortBy {
    fn from(value: SortArg) -> Self {
        match value {
            SortArg::Score => Self::Score,
            SortArg::Ping => Self::Ping,
            SortArg::Speed => Self::Speed,
        }
    }
}

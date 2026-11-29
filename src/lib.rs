//! vpngate-socks — VPN Gate node catalog (M0).
//!
//! M0 fetches the VPN Gate API, parses node metadata and embedded OpenVPN
//! configurations, and caches them in SQLite. Tunnel orchestration and SOCKS5
//! serving are documented but implemented in later milestones.

pub mod api;
pub mod cli;
pub mod db;
pub mod model;
pub mod netns;
pub mod openvpn;
pub mod output;
pub mod relay;
pub mod socks5;
pub mod tunnel;

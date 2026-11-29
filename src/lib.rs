//! vpngate-socks — VPN Gate node catalog and local SOCKS5 tunnel.
//!
//! M0 fetches the VPN Gate API, parses node metadata and embedded OpenVPN
//! configurations, and caches them in SQLite. M1 adds a foreground single
//! tunnel: netns + openvpn + a SOCKS5 agent behind a loopback relay. M3 adds
//! IPv4 UDP ASSOCIATE through the same relay port.

pub mod alerts;
pub mod api;
pub mod cli;
pub mod db;
pub mod logbuf;
pub mod model;
pub mod netns;
pub mod openvpn;
pub mod output;
pub mod pac;
pub mod relay;
pub mod serve;
pub mod shutdown;
pub mod socks5;
pub mod tunnel;

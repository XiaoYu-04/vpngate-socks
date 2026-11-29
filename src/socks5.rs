//! SOCKS5 CONNECT and IPv4 UDP ASSOCIATE agent.
//!
//! M1 supports no-auth SOCKS5 CONNECT with IPv4, IPv6, and domain targets.
//! M3 adds IPv4 UDP ASSOCIATE with `FRAG=0` and one association per tunnel.
//! Domain lookups use an explicit DNS server (the VPN-pushed resolver), so the
//! agent never falls back to the host's `/etc/resolv.conf`.

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use hickory_resolver::TokioAsyncResolver;
use hickory_resolver::config::{NameServerConfigGroup, ResolverConfig, ResolverOpts};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::timeout;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const REPLY_SUCCESS: u8 = 0x00;
const REPLY_GENERAL_FAILURE: u8 = 0x01;
const REPLY_NETWORK_UNREACHABLE: u8 = 0x03;
const REPLY_HOST_UNREACHABLE: u8 = 0x04;
const REPLY_CONNECTION_REFUSED: u8 = 0x05;
const REPLY_COMMAND_NOT_SUPPORTED: u8 = 0x07;
const REPLY_ADDRESS_TYPE_NOT_SUPPORTED: u8 = 0x08;

#[derive(Clone)]
pub(crate) struct Credentials {
    pub(crate) username: Vec<u8>,
    pub(crate) password: Vec<u8>,
}

pub(crate) fn load_credentials(path: &Path) -> Result<Credentials> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read auth file {}", path.display()))?;
    let text = text.trim_end_matches(['\r', '\n']);
    if text.contains(['\r', '\n']) {
        return Err(anyhow::anyhow!(
            "auth file {} must contain exactly one username:password line",
            path.display()
        ));
    }
    let (username, password) = text.split_once(':').with_context(|| {
        format!(
            "auth file {} must contain username:password",
            path.display()
        )
    })?;
    if username.is_empty() || password.is_empty() {
        return Err(anyhow::anyhow!(
            "auth file {} has an empty username or password",
            path.display()
        ));
    }
    if username.len() > 255 || password.len() > 255 {
        return Err(anyhow::anyhow!(
            "auth file {} username/password exceeds 255 bytes",
            path.display()
        ));
    }
    Ok(Credentials {
        username: username.as_bytes().to_vec(),
        password: password.as_bytes().to_vec(),
    })
}

pub(crate) fn validate_auth_file(path: &Path) -> Result<()> {
    load_credentials(path).map(|_| ())
}

pub struct Agent {
    listener: TcpListener,
    resolver: TokioAsyncResolver,
    stats: Arc<Stats>,
    stats_path: Option<PathBuf>,
    udp_listen: Option<SocketAddr>,
    udp_public: Option<SocketAddr>,
    credentials: Option<Arc<Credentials>>,
}

impl Agent {
    pub async fn bind(
        listen: SocketAddr,
        dns: IpAddr,
        stats_path: Option<PathBuf>,
        udp_listen: Option<SocketAddr>,
        udp_public: Option<SocketAddr>,
        auth_file: Option<PathBuf>,
    ) -> Result<Self> {
        let credentials = auth_file
            .as_deref()
            .map(load_credentials)
            .transpose()?
            .map(Arc::new);
        let config = ResolverConfig::from_parts(
            None,
            Vec::new(),
            NameServerConfigGroup::from_ips_clear(&[dns], 53, true),
        );
        let resolver = TokioAsyncResolver::tokio(config, ResolverOpts::default());
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("bind SOCKS5 listener on {listen}"))?;

        Ok(Self {
            listener,
            resolver,
            stats: Arc::new(Stats::default()),
            stats_path,
            udp_listen,
            udp_public,
            credentials,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener
            .local_addr()
            .context("read SOCKS5 listener address")
    }

    pub async fn run(self) -> Result<()> {
        #[cfg(unix)]
        if let Some(path) = self.stats_path.clone() {
            let stats = self.stats.clone();
            tokio::spawn(async move {
                if let Err(error) = serve_stats(path, stats).await {
                    tracing::warn!(%error, "agent stats listener stopped");
                }
            });
        }

        loop {
            let (stream, peer) = self
                .listener
                .accept()
                .await
                .context("accept SOCKS5 client")?;
            let resolver = self.resolver.clone();
            let stats = self.stats.clone();
            let udp_listen = self.udp_listen;
            let udp_public = self.udp_public;
            let credentials = self.credentials.clone();

            tokio::spawn(async move {
                if let Err(error) = handle_client(
                    stream,
                    resolver,
                    stats.clone(),
                    udp_listen,
                    udp_public,
                    credentials,
                )
                .await
                {
                    stats.set_error(&error.to_string());
                    tracing::warn!(%peer, %error, "SOCKS5 client failed");
                }
            });
        }
    }
}

async fn handle_client(
    mut client: TcpStream,
    resolver: TokioAsyncResolver,
    stats: Arc<Stats>,
    udp_listen: Option<SocketAddr>,
    udp_public: Option<SocketAddr>,
    credentials: Option<Arc<Credentials>>,
) -> Result<(), SocksError> {
    let _guard = stats.enter();
    client.set_nodelay(true).map_err(SocksError::io)?;

    timeout(
        HANDSHAKE_TIMEOUT,
        read_greeting(&mut client, credentials.as_deref()),
    )
    .await
    .map_err(|_| SocksError::new(REPLY_GENERAL_FAILURE, "SOCKS5 greeting timed out"))??;

    let request = match timeout(HANDSHAKE_TIMEOUT, read_request(&mut client)).await {
        Ok(Ok(request)) => request,
        Ok(Err(error)) => {
            let _ = send_reply(&mut client, error.code).await;
            return Err(error);
        }
        Err(_) => {
            let error = SocksError::new(REPLY_GENERAL_FAILURE, "SOCKS5 request timed out");
            let _ = send_reply(&mut client, error.code).await;
            return Err(error);
        }
    };

    if request.command == 3 {
        return handle_udp_associate(client, resolver, udp_listen, udp_public).await;
    }

    let mut upstream = match connect_target(&request, &resolver).await {
        Ok(stream) => stream,
        Err(error) => {
            let _ = send_reply(&mut client, error.code).await;
            return Err(error);
        }
    };

    send_reply(&mut client, REPLY_SUCCESS)
        .await
        .map_err(SocksError::io)?;

    copy_bidirectional(&mut client, &mut upstream)
        .await
        .map_err(SocksError::io)?;
    Ok(())
}

async fn read_greeting(
    client: &mut TcpStream,
    credentials: Option<&Credentials>,
) -> Result<(), SocksError> {
    let mut header = [0u8; 2];
    client
        .read_exact(&mut header)
        .await
        .map_err(SocksError::io)?;
    if header[0] != 5 {
        return Err(SocksError::new(
            REPLY_GENERAL_FAILURE,
            "unsupported SOCKS version",
        ));
    }

    let method_count = header[1] as usize;
    if method_count == 0 {
        return Err(SocksError::new(
            REPLY_GENERAL_FAILURE,
            "no auth methods offered",
        ));
    }

    let mut methods = vec![0u8; method_count];
    client
        .read_exact(&mut methods)
        .await
        .map_err(SocksError::io)?;

    let (required_method, description) = if credentials.is_some() {
        (0x02, "no username/password auth method offered")
    } else {
        (0x00, "no supported auth method")
    };
    if !methods.contains(&required_method) {
        client.write_all(&[5, 0xFF]).await.map_err(SocksError::io)?;
        return Err(SocksError::new(REPLY_GENERAL_FAILURE, description));
    }
    client
        .write_all(&[5, required_method])
        .await
        .map_err(SocksError::io)?;

    if let Some(credentials) = credentials {
        authenticate(client, credentials).await?;
    }
    Ok(())
}

async fn authenticate(client: &mut TcpStream, credentials: &Credentials) -> Result<(), SocksError> {
    let mut header = [0u8; 2];
    client
        .read_exact(&mut header)
        .await
        .map_err(SocksError::io)?;
    if header[0] != 1 {
        let _ = client.write_all(&[1, 1]).await;
        return Err(SocksError::new(
            REPLY_GENERAL_FAILURE,
            "unsupported RFC1929 auth version",
        ));
    }

    let username_length = header[1] as usize;
    if username_length == 0 {
        let _ = client.write_all(&[1, 1]).await;
        return Err(SocksError::new(
            REPLY_GENERAL_FAILURE,
            "empty RFC1929 username",
        ));
    }
    let mut username = vec![0u8; username_length];
    client
        .read_exact(&mut username)
        .await
        .map_err(SocksError::io)?;

    let mut password_length = [0u8; 1];
    client
        .read_exact(&mut password_length)
        .await
        .map_err(SocksError::io)?;
    let password_length = password_length[0] as usize;
    if password_length == 0 {
        let _ = client.write_all(&[1, 1]).await;
        return Err(SocksError::new(
            REPLY_GENERAL_FAILURE,
            "empty RFC1929 password",
        ));
    }
    let mut password = vec![0u8; password_length];
    client
        .read_exact(&mut password)
        .await
        .map_err(SocksError::io)?;

    let username_ok = constant_time_eq(&username, &credentials.username);
    let password_ok = constant_time_eq(&password, &credentials.password);
    let ok = username_ok & password_ok;
    client
        .write_all(&[1, if ok { 0 } else { 1 }])
        .await
        .map_err(SocksError::io)?;
    if ok {
        Ok(())
    } else {
        Err(SocksError::new(
            REPLY_GENERAL_FAILURE,
            "RFC1929 authentication failed",
        ))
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

async fn read_request(client: &mut TcpStream) -> Result<Request, SocksError> {
    let mut header = [0u8; 4];
    client
        .read_exact(&mut header)
        .await
        .map_err(SocksError::io)?;
    if header[0] != 5 {
        return Err(SocksError::new(
            REPLY_GENERAL_FAILURE,
            "unsupported SOCKS version",
        ));
    }
    if header[1] != 1 && header[1] != 3 {
        return Err(SocksError::new(
            REPLY_COMMAND_NOT_SUPPORTED,
            "only CONNECT and UDP ASSOCIATE are supported",
        ));
    }

    let address = match header[3] {
        1 => {
            let mut bytes = [0u8; 4];
            client
                .read_exact(&mut bytes)
                .await
                .map_err(SocksError::io)?;
            Address::Ip(IpAddr::from(bytes))
        }
        3 => {
            let mut length = [0u8; 1];
            client
                .read_exact(&mut length)
                .await
                .map_err(SocksError::io)?;
            let length = length[0] as usize;
            if length == 0 {
                return Err(SocksError::new(REPLY_GENERAL_FAILURE, "empty domain name"));
            }
            let mut bytes = vec![0u8; length];
            client
                .read_exact(&mut bytes)
                .await
                .map_err(SocksError::io)?;
            let domain = String::from_utf8(bytes)
                .map_err(|_| SocksError::new(REPLY_GENERAL_FAILURE, "domain name is not UTF-8"))?;
            Address::Domain(domain)
        }
        4 => {
            let mut bytes = [0u8; 16];
            client
                .read_exact(&mut bytes)
                .await
                .map_err(SocksError::io)?;
            Address::Ip(IpAddr::from(bytes))
        }
        other => {
            return Err(SocksError::new(
                REPLY_ADDRESS_TYPE_NOT_SUPPORTED,
                format!("unsupported address type {other}"),
            ));
        }
    };

    let mut port = [0u8; 2];
    client.read_exact(&mut port).await.map_err(SocksError::io)?;

    Ok(Request {
        command: header[1],
        address,
        port: u16::from_be_bytes(port),
    })
}

async fn connect_target(
    request: &Request,
    resolver: &TokioAsyncResolver,
) -> Result<TcpStream, SocksError> {
    let target = resolve_target(request, resolver).await?;
    timeout(CONNECT_TIMEOUT, TcpStream::connect(target))
        .await
        .map_err(|_| {
            SocksError::new(
                REPLY_HOST_UNREACHABLE,
                format!("connect to {target} timed out"),
            )
        })?
        .map_err(|error| {
            SocksError::new(reply_code(&error), format!("connect to {target}: {error}"))
        })
}

async fn resolve_target(
    request: &Request,
    resolver: &TokioAsyncResolver,
) -> Result<SocketAddr, SocksError> {
    match &request.address {
        Address::Ip(ip) => Ok(SocketAddr::new(*ip, request.port)),
        Address::Domain(domain) => {
            let response = resolver.lookup_ip(domain.as_str()).await.map_err(|error| {
                SocksError::new(REPLY_HOST_UNREACHABLE, format!("resolve {domain}: {error}"))
            })?;
            let ip = response
                .iter()
                .find(|ip| ip.is_ipv4())
                .or_else(|| response.iter().next())
                .ok_or_else(|| {
                    SocksError::new(REPLY_HOST_UNREACHABLE, format!("no addresses for {domain}"))
                })?;
            Ok(SocketAddr::new(ip, request.port))
        }
    }
}

async fn send_reply(client: &mut TcpStream, code: u8) -> io::Result<()> {
    let reply = [5, code, 0, 1, 0, 0, 0, 0, 0, 0];
    client.write_all(&reply).await
}

async fn handle_udp_associate(
    mut client: TcpStream,
    resolver: TokioAsyncResolver,
    udp_listen: Option<SocketAddr>,
    udp_public: Option<SocketAddr>,
) -> Result<(), SocksError> {
    let (Some(udp_listen), Some(udp_public)) = (udp_listen, udp_public) else {
        let error = SocksError::new(
            REPLY_COMMAND_NOT_SUPPORTED,
            "UDP ASSOCIATE is not configured",
        );
        let _ = send_reply(&mut client, error.code).await;
        return Err(error);
    };

    let udp = match UdpSocket::bind(udp_listen).await {
        Ok(socket) => socket,
        Err(error) => {
            let error = SocksError::new(
                REPLY_GENERAL_FAILURE,
                format!("bind UDP listener {udp_listen}: {error}"),
            );
            let _ = send_reply(&mut client, error.code).await;
            return Err(error);
        }
    };
    let target = match UdpSocket::bind(SocketAddr::new(
        IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        0,
    ))
    .await
    {
        Ok(socket) => socket,
        Err(error) => {
            let error = SocksError::new(
                REPLY_GENERAL_FAILURE,
                format!("bind UDP target socket: {error}"),
            );
            let _ = send_reply(&mut client, error.code).await;
            return Err(error);
        }
    };

    tracing::info!(%udp_listen, %udp_public, "UDP ASSOCIATE opened");
    send_bound_reply(&mut client, REPLY_SUCCESS, udp_public)
        .await
        .map_err(SocksError::io)?;
    let result = handle_udp_loop(client, udp, target, resolver).await;
    tracing::info!(?result, "UDP ASSOCIATE closed");
    result
}

async fn handle_udp_loop(
    mut control: TcpStream,
    udp: UdpSocket,
    target: UdpSocket,
    resolver: TokioAsyncResolver,
) -> Result<(), SocksError> {
    let mut control_buf = [0u8; 1];
    let mut packet = vec![0u8; 65_535];
    let mut response = vec![0u8; 65_535];
    let mut peer: Option<SocketAddr> = None;

    loop {
        tokio::select! {
            result = control.read(&mut control_buf) => {
                if result.map_err(SocksError::io)? == 0 {
                    return Ok(());
                }
            }
            result = udp.recv_from(&mut packet) => {
                let (length, from) = result.map_err(SocksError::io)?;
                peer = Some(from);
                tracing::debug!(%from, length, "UDP datagram from relay");
                let parsed = timeout(
                    CONNECT_TIMEOUT,
                    parse_udp_packet(&packet[..length], &resolver),
                )
                .await
                .ok()
                .flatten();
                let Some((target_addr, payload)) = parsed else {
                    tracing::debug!(%from, length, "dropping malformed or unsupported UDP datagram");
                    continue;
                };
                tracing::debug!(%target_addr, payload = payload.len(), "UDP target send");
                if let Err(error) = target.send_to(&payload, target_addr).await {
                    tracing::debug!(%target_addr, %error, "UDP target send failed");
                }
            }
            result = target.recv_from(&mut response) => {
                let (length, from) = result.map_err(SocksError::io)?;
                tracing::debug!(%from, length, "UDP target reply");
                if let Some(peer) = peer {
                    let datagram = encode_udp_packet(from, &response[..length]);
                    if let Err(error) = udp.send_to(&datagram, peer).await {
                        tracing::debug!(%peer, %error, "UDP client reply failed");
                    }
                }
            }
        }
    }
}

async fn parse_udp_packet(
    packet: &[u8],
    resolver: &TokioAsyncResolver,
) -> Option<(SocketAddr, Vec<u8>)> {
    if packet.len() < 4 || packet[0] != 0 || packet[1] != 0 || packet[2] != 0 {
        return None;
    }
    let (address, offset) = parse_udp_address(packet, 3)?;
    if packet.len() < offset + 2 {
        return None;
    }
    let port = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
    let target = resolve_target(
        &Request {
            command: 3,
            address,
            port,
        },
        resolver,
    )
    .await
    .ok()?;
    if target.is_ipv6() {
        return None;
    }
    Some((target, packet[offset + 2..].to_vec()))
}

fn parse_udp_address(packet: &[u8], offset: usize) -> Option<(Address, usize)> {
    match *packet.get(offset)? {
        1 => {
            let bytes: [u8; 4] = packet.get(offset + 1..offset + 5)?.try_into().ok()?;
            Some((Address::Ip(IpAddr::from(bytes)), offset + 5))
        }
        3 => {
            let length = *packet.get(offset + 1)? as usize;
            if length == 0 {
                return None;
            }
            let domain = packet.get(offset + 2..offset + 2 + length)?;
            let domain = String::from_utf8(domain.to_vec()).ok()?;
            Some((Address::Domain(domain), offset + 2 + length))
        }
        4 => {
            let bytes: [u8; 16] = packet.get(offset + 1..offset + 17)?.try_into().ok()?;
            Some((Address::Ip(IpAddr::from(bytes)), offset + 17))
        }
        _ => None,
    }
}

fn encode_udp_packet(from: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(22 + payload.len());
    packet.extend_from_slice(&[0, 0, 0]);
    match from.ip() {
        IpAddr::V4(ip) => {
            packet.push(1);
            packet.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            packet.push(4);
            packet.extend_from_slice(&ip.octets());
        }
    }
    packet.extend_from_slice(&from.port().to_be_bytes());
    packet.extend_from_slice(payload);
    packet
}

async fn send_bound_reply(client: &mut TcpStream, code: u8, address: SocketAddr) -> io::Result<()> {
    let mut reply = Vec::with_capacity(22);
    reply.extend_from_slice(&[5, code, 0]);
    match address.ip() {
        IpAddr::V4(ip) => {
            reply.push(1);
            reply.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            reply.push(4);
            reply.extend_from_slice(&ip.octets());
        }
    }
    reply.extend_from_slice(&address.port().to_be_bytes());
    client.write_all(&reply).await
}

fn reply_code(error: &io::Error) -> u8 {
    match error.kind() {
        io::ErrorKind::ConnectionRefused => REPLY_CONNECTION_REFUSED,
        io::ErrorKind::NetworkUnreachable => REPLY_NETWORK_UNREACHABLE,
        io::ErrorKind::HostUnreachable | io::ErrorKind::TimedOut => REPLY_HOST_UNREACHABLE,
        _ => REPLY_GENERAL_FAILURE,
    }
}

#[derive(Debug)]
struct Request {
    command: u8,
    address: Address,
    port: u16,
}

#[derive(Debug, Clone)]
enum Address {
    Ip(IpAddr),
    Domain(String),
}

#[derive(Debug)]
struct SocksError {
    code: u8,
    message: String,
}

impl SocksError {
    fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn io(error: io::Error) -> Self {
        Self::new(REPLY_GENERAL_FAILURE, error.to_string())
    }
}

impl fmt::Display for SocksError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SocksError {}

#[derive(Default)]
struct Stats {
    active: AtomicUsize,
    last_error: Mutex<Option<String>>,
}

impl Stats {
    fn enter(self: &Arc<Self>) -> ActiveGuard {
        self.active.fetch_add(1, Ordering::Relaxed);
        ActiveGuard {
            stats: self.clone(),
        }
    }

    fn set_error(&self, message: &str) {
        if let Ok(mut slot) = self.last_error.lock() {
            *slot = Some(message.to_owned());
        }
    }

    fn render(&self) -> String {
        let active = self.active.load(Ordering::Relaxed);
        let last_error = self
            .last_error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_default();
        let (rx_bytes, tx_bytes) = tun_bytes();
        format!(
            "active={active}\nlast_error={last_error}\nrx_bytes={rx_bytes}\ntx_bytes={tx_bytes}\n"
        )
    }
}

fn tun_bytes() -> (u64, u64) {
    std::fs::read_to_string("/proc/net/dev")
        .ok()
        .and_then(|contents| parse_tun_bytes(&contents))
        .unwrap_or((0, 0))
}

fn parse_tun_bytes(contents: &str) -> Option<(u64, u64)> {
    for line in contents.lines() {
        let Some((name, values)) = line.split_once(':') else {
            continue;
        };
        if name.trim() != "tun0" {
            continue;
        }
        let fields: Vec<_> = values.split_whitespace().collect();
        let rx_bytes = fields.first()?.parse().ok()?;
        let tx_bytes = fields.get(8)?.parse().ok()?;
        return Some((rx_bytes, tx_bytes));
    }
    None
}

struct ActiveGuard {
    stats: Arc<Stats>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.stats.active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(unix)]
async fn serve_stats(path: PathBuf, stats: Arc<Stats>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    let _ = tokio::fs::remove_file(&path).await;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("bind agent stats socket {}", path.display()))?;
    tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await?;

    loop {
        let (mut stream, _) = listener.accept().await?;
        let stats = stats.clone();
        tokio::spawn(async move {
            let _ = stream.write_all(stats.render().as_bytes()).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn_echo() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.into_split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        address
    }

    async fn start_agent() -> SocketAddr {
        start_agent_with_udp(None, None).await
    }

    async fn start_agent_with_udp(
        udp_listen: Option<SocketAddr>,
        udp_public: Option<SocketAddr>,
    ) -> SocketAddr {
        start_agent_with_options(udp_listen, udp_public, None).await
    }

    async fn start_agent_with_options(
        udp_listen: Option<SocketAddr>,
        udp_public: Option<SocketAddr>,
        auth_file: Option<PathBuf>,
    ) -> SocketAddr {
        let agent = Agent::bind(
            "127.0.0.1:0".parse().unwrap(),
            "1.1.1.1".parse().unwrap(),
            None,
            udp_listen,
            udp_public,
            auth_file,
        )
        .await
        .unwrap();
        let address = agent.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = agent.run().await;
        });
        address
    }

    static AUTH_FILE_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn write_auth_file(username: &str, password: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "vpngate-socks-auth-{}-{}.txt",
            std::process::id(),
            AUTH_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, format!("{username}:{password}\n")).unwrap();
        path
    }

    async fn spawn_udp_echo() -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 2048];
            loop {
                let (length, peer) = socket.recv_from(&mut buffer).await.unwrap();
                socket.send_to(&buffer[..length], peer).await.unwrap();
            }
        });
        address
    }

    async fn read_reply(stream: &mut TcpStream) -> u8 {
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.unwrap();
        assert_eq!(header[0], 5);
        let address_length = match header[3] {
            1 => 4,
            4 => 16,
            3 => {
                let mut length = [0u8; 1];
                stream.read_exact(&mut length).await.unwrap();
                length[0] as usize
            }
            other => panic!("unexpected address type {other}"),
        };
        let mut rest = vec![0u8; address_length + 2];
        stream.read_exact(&mut rest).await.unwrap();
        header[1]
    }

    async fn read_reply_address(stream: &mut TcpStream) -> (u8, SocketAddr) {
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.unwrap();
        assert_eq!(header[0], 5);
        let address = match header[3] {
            1 => {
                let mut bytes = [0u8; 4];
                stream.read_exact(&mut bytes).await.unwrap();
                IpAddr::from(bytes)
            }
            4 => {
                let mut bytes = [0u8; 16];
                stream.read_exact(&mut bytes).await.unwrap();
                IpAddr::from(bytes)
            }
            other => panic!("unexpected address type {other}"),
        };
        let mut port = [0u8; 2];
        stream.read_exact(&mut port).await.unwrap();
        (
            header[1],
            SocketAddr::new(address, u16::from_be_bytes(port)),
        )
    }

    async fn request(agent: SocketAddr, target: SocketAddr, command: u8) -> (TcpStream, u8) {
        let mut stream = TcpStream::connect(agent).await.unwrap();
        stream.write_all(&[5, 1, 0]).await.unwrap();
        let mut method = [0u8; 2];
        stream.read_exact(&mut method).await.unwrap();
        assert_eq!(method, [5, 0]);

        let mut request = vec![5, command, 0, 1];
        match target.ip() {
            IpAddr::V4(ip) => request.extend(ip.octets()),
            IpAddr::V6(ip) => request.extend(ip.octets()),
        }
        request.extend(target.port().to_be_bytes());
        stream.write_all(&request).await.unwrap();

        let code = read_reply(&mut stream).await;
        (stream, code)
    }

    #[tokio::test]
    async fn connects_ipv4_target() {
        let echo = spawn_echo().await;
        let agent = start_agent().await;
        let (mut client, code) = request(agent, echo, 1).await;

        assert_eq!(code, REPLY_SUCCESS);
        client.write_all(b"hello").await.unwrap();
        let mut echoed = [0u8; 5];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello");
    }

    #[tokio::test]
    async fn rejects_unsupported_command() {
        let echo = spawn_echo().await;
        let agent = start_agent().await;
        let (_client, code) = request(agent, echo, 2).await;
        assert_eq!(code, REPLY_COMMAND_NOT_SUPPORTED);
    }

    #[tokio::test]
    async fn udp_associate_relays_datagrams() {
        let echo = spawn_udp_echo().await;
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let bound = probe.local_addr().unwrap();
        drop(probe);
        let agent = start_agent_with_udp(Some(bound), Some(bound)).await;

        let mut control = TcpStream::connect(agent).await.unwrap();
        control.write_all(&[5, 1, 0]).await.unwrap();
        let mut method = [0u8; 2];
        control.read_exact(&mut method).await.unwrap();
        assert_eq!(method, [5, 0]);

        let mut request = vec![5, 3, 0, 1, 0, 0, 0, 0];
        request.extend([0, 0]);
        control.write_all(&request).await.unwrap();
        let (code, reply_addr) = read_reply_address(&mut control).await;
        assert_eq!(code, REPLY_SUCCESS);
        assert_eq!(reply_addr, bound);

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut datagram = vec![0, 0, 0, 1];
        match echo.ip() {
            IpAddr::V4(ip) => datagram.extend(ip.octets()),
            IpAddr::V6(ip) => datagram.extend(ip.octets()),
        }
        datagram.extend(echo.port().to_be_bytes());
        datagram.extend_from_slice(b"udp");
        client.send_to(&datagram, reply_addr).await.unwrap();

        let mut response = [0u8; 2048];
        let (length, from) = timeout(Duration::from_secs(2), client.recv_from(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(from, reply_addr);
        let (address, offset) = parse_udp_address(&response[..length], 3).unwrap();
        let port = u16::from_be_bytes([response[offset], response[offset + 1]]);
        match address {
            Address::Ip(ip) => assert_eq!(ip, echo.ip()),
            Address::Domain(domain) => panic!("unexpected domain {domain}"),
        }
        assert_eq!(port, echo.port());
        assert_eq!(&response[offset + 2..length], b"udp");
    }

    #[test]
    fn parses_tun_bytes_from_proc_net_dev() {
        let sample = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:     120       2    0    0    0     0          0         0      120       2    0    0    0     0       0          0
  tun0:    1234       9    0    0    0     0          0         0     5678      10    0    0    0     0       0          0
";
        assert_eq!(parse_tun_bytes(sample), Some((1234, 5678)));
        assert_eq!(parse_tun_bytes("  eth0: 1 2 3\n"), None);
    }

    #[tokio::test]
    async fn rejects_unsupported_auth_method() {
        let agent = start_agent().await;
        let mut client = TcpStream::connect(agent).await.unwrap();
        client.write_all(&[5, 1, 2]).await.unwrap();
        let mut reply = [0u8; 2];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [5, 0xFF]);
    }

    #[tokio::test]
    async fn requires_rfc1929_credentials() {
        let echo = spawn_echo().await;
        let auth_file = write_auth_file("alice", "s3:cret");
        let agent = start_agent_with_options(None, None, Some(auth_file.clone())).await;

        let mut no_auth = TcpStream::connect(agent).await.unwrap();
        no_auth.write_all(&[5, 1, 0]).await.unwrap();
        let mut method = [0u8; 2];
        no_auth.read_exact(&mut method).await.unwrap();
        assert_eq!(method, [5, 0xFF]);
        drop(no_auth);

        let mut client = TcpStream::connect(agent).await.unwrap();
        client.write_all(&[5, 1, 2]).await.unwrap();
        client.read_exact(&mut method).await.unwrap();
        assert_eq!(method, [5, 2]);
        let auth = [
            1, 5, b'a', b'l', b'i', b'c', b'e', 7, b's', b'3', b':', b'c', b'r', b'e', b't',
        ];
        client.write_all(&auth).await.unwrap();
        let mut status = [0u8; 2];
        client.read_exact(&mut status).await.unwrap();
        assert_eq!(status, [1, 0]);

        let mut request = vec![5, 1, 0, 1];
        match echo.ip() {
            IpAddr::V4(ip) => request.extend(ip.octets()),
            IpAddr::V6(ip) => request.extend(ip.octets()),
        }
        request.extend(echo.port().to_be_bytes());
        client.write_all(&request).await.unwrap();
        assert_eq!(read_reply(&mut client).await, REPLY_SUCCESS);
        client.write_all(b"auth").await.unwrap();
        let mut echoed = [0u8; 4];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"auth");

        let mut wrong = TcpStream::connect(agent).await.unwrap();
        wrong.write_all(&[5, 1, 2]).await.unwrap();
        wrong.read_exact(&mut method).await.unwrap();
        assert_eq!(method, [5, 2]);
        let bad = [
            1, 5, b'a', b'l', b'i', b'c', b'e', 7, b'w', b'r', b'o', b'n', b'g', b'!', b'!',
        ];
        wrong.write_all(&bad).await.unwrap();
        wrong.read_exact(&mut status).await.unwrap();
        assert_eq!(status, [1, 1]);

        drop(client);
        drop(wrong);
        let _ = std::fs::remove_file(auth_file);
    }
}

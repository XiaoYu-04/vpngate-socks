//! Minimal SOCKS5 CONNECT agent.
//!
//! M1 supports no-auth SOCKS5 CONNECT with IPv4, IPv6, and domain targets.
//! Domain lookups use an explicit DNS server (the VPN-pushed resolver), so the
//! agent never falls back to the host's `/etc/resolv.conf`.

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use hickory_resolver::TokioAsyncResolver;
use hickory_resolver::config::{NameServerConfigGroup, ResolverConfig, ResolverOpts};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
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

pub struct Agent {
    listener: TcpListener,
    resolver: TokioAsyncResolver,
    stats: Arc<Stats>,
    stats_path: Option<PathBuf>,
}

impl Agent {
    pub async fn bind(
        listen: SocketAddr,
        dns: IpAddr,
        stats_path: Option<PathBuf>,
    ) -> Result<Self> {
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

            tokio::spawn(async move {
                if let Err(error) = handle_client(stream, resolver, stats.clone()).await {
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
) -> Result<(), SocksError> {
    let _guard = stats.enter();
    client.set_nodelay(true).map_err(SocksError::io)?;

    timeout(HANDSHAKE_TIMEOUT, read_greeting(&mut client))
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

async fn read_greeting(client: &mut TcpStream) -> Result<(), SocksError> {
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

    if methods.contains(&0x00) {
        client.write_all(&[5, 0]).await.map_err(SocksError::io)?;
        Ok(())
    } else {
        client.write_all(&[5, 0xFF]).await.map_err(SocksError::io)?;
        Err(SocksError::new(
            REPLY_GENERAL_FAILURE,
            "no supported auth method",
        ))
    }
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
    if header[1] != 1 {
        return Err(SocksError::new(
            REPLY_COMMAND_NOT_SUPPORTED,
            "only CONNECT is supported",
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
    address: Address,
    port: u16,
}

#[derive(Debug)]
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
        format!("active={active}\nlast_error={last_error}\n")
    }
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
        let agent = Agent::bind(
            "127.0.0.1:0".parse().unwrap(),
            "1.1.1.1".parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        let address = agent.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = agent.run().await;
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
        let (_client, code) = request(agent, echo, 3).await;
        assert_eq!(code, REPLY_COMMAND_NOT_SUPPORTED);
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
}

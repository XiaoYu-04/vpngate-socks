//! Local TCP/UDP relay from a loopback port to the in-namespace SOCKS5 agent.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Relay {
    listener: TcpListener,
    upstream: SocketAddr,
    udp_client: Option<UdpSocket>,
    udp_upstream: Option<SocketAddr>,
    udp_source: Option<SocketAddr>,
    activity: Arc<AtomicI64>,
}

impl Relay {
    pub async fn bind(
        listen: SocketAddr,
        upstream: SocketAddr,
        udp_upstream: Option<SocketAddr>,
        udp_source: Option<SocketAddr>,
        activity: Arc<AtomicI64>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("bind relay on {listen}"))?;
        let listener_addr = listener.local_addr().context("read relay address")?;
        let udp_client = match (udp_upstream, udp_source) {
            (None, None) => None,
            (Some(_), Some(_)) => Some(
                UdpSocket::bind(listener_addr)
                    .await
                    .with_context(|| format!("bind UDP relay on {listener_addr}"))?,
            ),
            _ => bail!("udp_upstream and udp_source must be provided together"),
        };
        Ok(Self {
            listener,
            upstream,
            udp_client,
            udp_upstream,
            udp_source,
            activity,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener.local_addr().context("read relay address")
    }

    pub async fn run(self) -> Result<()> {
        let Self {
            listener,
            upstream,
            udp_client,
            udp_upstream,
            udp_source,
            activity,
        } = self;

        let _udp_guard = if let (Some(udp_client), Some(udp_upstream), Some(udp_source)) =
            (udp_client, udp_upstream, udp_source)
        {
            let activity = activity.clone();
            Some(AbortOnDrop(tokio::spawn(async move {
                if let Err(error) = run_udp(udp_client, udp_upstream, udp_source, activity).await {
                    tracing::warn!(%error, "UDP relay stopped");
                }
            })))
        } else {
            None
        };

        loop {
            let (mut client, peer) = listener.accept().await.context("accept relay client")?;
            activity.store(now_unix(), Ordering::Relaxed);

            tokio::spawn(async move {
                match timeout(CONNECT_TIMEOUT, TcpStream::connect(upstream)).await {
                    Ok(Ok(mut target)) => {
                        if let Err(error) = copy_bidirectional(&mut client, &mut target).await {
                            tracing::debug!(%peer, %upstream, %error, "relay closed");
                        }
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%peer, %upstream, %error, "relay connect failed");
                    }
                    Err(_) => {
                        tracing::warn!(%peer, %upstream, "relay connect timed out");
                    }
                }
            });
        }
    }
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn run_udp(
    client: UdpSocket,
    upstream: SocketAddr,
    source: SocketAddr,
    activity: Arc<AtomicI64>,
) -> Result<()> {
    let agent = UdpSocket::bind(source)
        .await
        .with_context(|| format!("bind UDP relay source {source}"))?;
    let mut client_buf = vec![0u8; 65_535];
    let mut agent_buf = vec![0u8; 65_535];
    let mut last_client: Option<SocketAddr> = None;

    loop {
        tokio::select! {
            result = client.recv_from(&mut client_buf) => {
                let (length, peer) = result.context("receive UDP client datagram")?;
                activity.store(now_unix(), Ordering::Relaxed);
                last_client = Some(peer);
                tracing::debug!(%peer, %upstream, length, "UDP relay client datagram");
                if let Err(error) = agent.send_to(&client_buf[..length], upstream).await {
                    tracing::debug!(%peer, %upstream, %error, "UDP relay forward failed");
                }
            }
            result = agent.recv_from(&mut agent_buf) => {
                let (length, from) = result.context("receive UDP agent datagram")?;
                if from != upstream {
                    tracing::debug!(%from, %upstream, "ignoring unexpected UDP relay source");
                    continue;
                }
                tracing::debug!(%from, length, "UDP relay agent reply");
                if let Some(peer) = last_client {
                    if let Err(error) = client.send_to(&agent_buf[..length], peer).await {
                        tracing::debug!(%peer, %error, "UDP relay reply failed");
                    }
                }
            }
        }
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    #[tokio::test]
    async fn relays_bytes() {
        let echo = spawn_echo().await;
        let activity = Arc::new(AtomicI64::new(0));
        let relay = Relay::bind(
            "127.0.0.1:0".parse().unwrap(),
            echo,
            None,
            None,
            activity.clone(),
        )
        .await
        .unwrap();
        let address = relay.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = relay.run().await;
        });

        let mut client = TcpStream::connect(address).await.unwrap();
        client.write_all(b"relay").await.unwrap();
        let mut echoed = [0u8; 5];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"relay");
        assert!(activity.load(Ordering::Relaxed) > 0);
    }

    #[tokio::test]
    async fn relays_udp_datagrams() {
        let echo = spawn_udp_echo().await;
        let activity = Arc::new(AtomicI64::new(0));
        let relay = Relay::bind(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:9".parse().unwrap(),
            Some(echo),
            Some("127.0.0.1:0".parse().unwrap()),
            activity.clone(),
        )
        .await
        .unwrap();
        let address = relay.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = relay.run().await;
        });

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"udp-relay", address).await.unwrap();
        let mut echoed = [0u8; 16];
        let (length, _) = timeout(Duration::from_secs(2), client.recv_from(&mut echoed))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&echoed[..length], b"udp-relay");
        assert!(activity.load(Ordering::Relaxed) > 0);
    }
}

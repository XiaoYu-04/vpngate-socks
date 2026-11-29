//! Local TCP relay from a loopback port to the in-namespace SOCKS5 agent.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Relay {
    listener: TcpListener,
    upstream: SocketAddr,
    activity: Arc<AtomicI64>,
}

impl Relay {
    pub async fn bind(
        listen: SocketAddr,
        upstream: SocketAddr,
        activity: Arc<AtomicI64>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("bind relay on {listen}"))?;
        Ok(Self {
            listener,
            upstream,
            activity,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener.local_addr().context("read relay address")
    }

    pub async fn run(self) -> Result<()> {
        loop {
            let (mut client, peer) = self
                .listener
                .accept()
                .await
                .context("accept relay client")?;
            self.activity.store(now_unix(), Ordering::Relaxed);
            let upstream = self.upstream;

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

    #[tokio::test]
    async fn relays_bytes() {
        let echo = spawn_echo().await;
        let activity = Arc::new(AtomicI64::new(0));
        let relay = Relay::bind("127.0.0.1:0".parse().unwrap(), echo, activity.clone())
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
}

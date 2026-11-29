//! Foreground tunnel: netns + openvpn + SOCKS5 agent + TCP/UDP relay.

use std::fs::{self, File};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::db::Db;
use crate::logbuf::{self, LogRing};
use crate::netns::{self, NetnsConfig};
use crate::openvpn::{self, NormalizedConfig};
use crate::relay::Relay;
use crate::shutdown;
use crate::socks5;

const MANAGEMENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const VPN_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const AGENT_READY_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const AGENT_UDP_PORT: u16 = 1081;

pub async fn up(
    db_path: &Path,
    node_id: &str,
    slot: Option<u8>,
    relay_port: Option<u16>,
    auth_file: Option<PathBuf>,
) -> Result<()> {
    netns::preflight()?;
    if let Some(path) = &auth_file {
        socks5::validate_auth_file(path).context("validate SOCKS5 auth file")?;
    }

    let db = Db::open(db_path).with_context(|| format!("open database {}", db_path.display()))?;
    let node = db
        .get_node(node_id)
        .with_context(|| format!("load node {node_id}"))?
        .with_context(|| format!("node {node_id} not found; run `nodes fetch` first"))?;
    let node_ip: Ipv4Addr = node
        .meta
        .ip
        .parse()
        .with_context(|| format!("node {} is not IPv4", node.meta.id))?;
    let port = node
        .config
        .remote_port
        .context("node config has no remote port")?;
    let normalized =
        openvpn::normalize(&node.config_b64, node_ip, port).context("normalize OpenVPN config")?;

    let slot = netns::pick_slot(slot)?;
    let relay_port = relay_port.unwrap_or_else(|| 20_000 + u16::from(slot));
    netns::check_relay_port(relay_port)?;
    let config = NetnsConfig::detect(slot, node_ip, relay_port)?;
    let activity = Arc::new(AtomicI64::new(now_unix()));
    let logs = Arc::new(LogRing::new(logbuf::LOG_CAPACITY));

    let mut tunnel = Tunnel::start(
        config,
        &normalized,
        activity,
        logs,
        PathBuf::from("/run/vpngate-socks"),
        auth_file,
    )
    .await?;
    println!("tunnel up: slot {}", tunnel.config.slot);
    println!(
        "node: {} ({}) proto {}",
        node.meta.id, node.meta.country_short, normalized.proto
    );
    println!("socks5: {}", tunnel.endpoint());
    println!("direct: {}", tunnel.direct());
    println!("dns: {} ({})", tunnel.dns, tunnel.dns_source);
    println!("logs: {}", tunnel.dir.display());
    println!("press Ctrl-C to stop");

    let result = tokio::select! {
        result = tunnel.run() => result,
        _ = shutdown::wait() => Ok(()),
    };
    tunnel.cleanup(result.is_err()).await;
    if result.is_ok() {
        println!("tunnel down: slot {}", tunnel.config.slot);
    }
    result
}

pub(crate) struct Tunnel {
    config: NetnsConfig,
    activity: Arc<AtomicI64>,
    run_root: PathBuf,
    dir: PathBuf,
    openvpn_log: PathBuf,
    agent_log: PathBuf,
    openvpn: Option<ManagedChild>,
    agent: Option<ManagedChild>,
    relay: Option<JoinHandle<()>>,
    relay_addr: Option<SocketAddr>,
    logs: Arc<LogRing>,
    auth_file: Option<PathBuf>,
    log_task: Option<JoinHandle<()>>,
    exit_tx: mpsc::Sender<ExitEvent>,
    exit_rx: mpsc::Receiver<ExitEvent>,
    dns: Ipv4Addr,
    dns_source: &'static str,
}

impl Tunnel {
    pub(crate) async fn start(
        config: NetnsConfig,
        normalized: &NormalizedConfig,
        activity: Arc<AtomicI64>,
        logs: Arc<LogRing>,
        run_root: PathBuf,
        auth_file: Option<PathBuf>,
    ) -> Result<Self> {
        let dir = run_root.join("t").join(config.slot.to_string());
        let (exit_tx, exit_rx) = mpsc::channel(4);
        let mut tunnel = Self {
            config,
            activity,
            run_root,
            dir: dir.clone(),
            openvpn_log: dir.join("openvpn.log"),
            agent_log: dir.join("agent.log"),
            openvpn: None,
            agent: None,
            relay: None,
            relay_addr: None,
            logs,
            auth_file,
            log_task: None,
            exit_tx,
            exit_rx,
            dns: Ipv4Addr::new(1, 1, 1, 1),
            dns_source: "fallback",
        };

        if let Err(error) = tunnel.setup(normalized).await {
            tunnel.cleanup(true).await;
            return Err(error);
        }
        Ok(tunnel)
    }

    async fn setup(&mut self, normalized: &NormalizedConfig) -> Result<()> {
        let root = &self.run_root;
        fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod {}", root.display()))?;
        if self.dir.exists() {
            fs::remove_dir_all(&self.dir)
                .with_context(|| format!("remove stale {}", self.dir.display()))?;
        }
        fs::create_dir_all(&self.dir).with_context(|| format!("create {}", self.dir.display()))?;
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod {}", self.dir.display()))?;

        self.config.setup().context("set up network namespace")?;

        let config_path = self.dir.join("client.ovpn");
        fs::write(&config_path, &normalized.text)
            .with_context(|| format!("write {}", config_path.display()))?;
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod {}", config_path.display()))?;

        let mgmt_path = self.dir.join("mgmt.sock");
        let _ = fs::remove_file(&mgmt_path);
        let _ = fs::remove_file(&self.openvpn_log);
        let _ = fs::remove_file(&self.agent_log);

        let mut openvpn_command = Command::new("ip");
        openvpn_command
            .args(["netns", "exec"])
            .arg(&self.config.ns)
            .arg("openvpn")
            .arg("--config")
            .arg(&config_path)
            .args([
                "--dev",
                "tun0",
                "--route-nopull",
                "--script-security",
                "1",
                "--management",
            ])
            .arg(&mgmt_path)
            .arg("unix")
            .arg("--log")
            .arg(&self.openvpn_log)
            .args(["--verb", "3"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        self.openvpn =
            Some(ManagedChild::spawn(openvpn_command, "openvpn", self.exit_tx.clone()).await?);
        self.log_task = Some(logbuf::spawn_log_pump(
            vec![
                ("openvpn", self.openvpn_log.clone()),
                ("agent", self.agent_log.clone()),
            ],
            self.logs.clone(),
        ));

        wait_for_management(&mgmt_path, &mut self.exit_rx, &self.openvpn_log).await?;
        let _ = fs::set_permissions(&mgmt_path, fs::Permissions::from_mode(0o600));

        self.config.add_default_route()?;

        let log = fs::read_to_string(&self.openvpn_log).unwrap_or_default();
        if let Some(dns) = extract_dns(&log) {
            self.dns = dns;
            self.dns_source = "pushed";
        } else {
            println!("warning: no pushed DNS found; using 1.1.1.1 through the tunnel");
        }

        let exe = std::env::current_exe().context("resolve current executable")?;
        let stats_path = self.dir.join("agent.sock");
        let _ = fs::remove_file(&stats_path);
        let agent_log = File::create(&self.agent_log).context("create agent log file")?;
        let agent_err = agent_log.try_clone().context("clone agent log file")?;

        let mut agent_command = Command::new("ip");
        agent_command
            .args(["netns", "exec"])
            .arg(&self.config.ns)
            .arg(&exe)
            .args(["agent", "--listen"])
            .arg(format!("{}:1080", self.config.ns_ip))
            .args(["--dns"])
            .arg(self.dns.to_string())
            .args(["--udp-listen"])
            .arg(format!("{}:{AGENT_UDP_PORT}", self.config.ns_ip))
            .args(["--udp-public"])
            .arg(self.config.relay_addr().to_string());
        if let Some(auth_file) = &self.auth_file {
            agent_command.args(["--auth-file"]).arg(auth_file);
        }
        agent_command
            .args(["--stats"])
            .arg(&stats_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(agent_log))
            .stderr(Stdio::from(agent_err));
        self.agent = Some(ManagedChild::spawn(agent_command, "agent", self.exit_tx.clone()).await?);

        wait_for_agent(&stats_path, &mut self.exit_rx, &self.agent_log).await?;

        let relay = Relay::bind(
            self.config.relay_addr(),
            self.config.ns_addr(),
            Some(SocketAddr::new(
                IpAddr::V4(self.config.ns_ip),
                AGENT_UDP_PORT,
            )),
            Some(SocketAddr::new(IpAddr::V4(self.config.host_ip), 0)),
            self.activity.clone(),
        )
        .await?;
        let relay_addr = relay.local_addr()?;
        let handle = tokio::spawn(async move {
            if let Err(error) = relay.run().await {
                tracing::warn!(%error, "relay stopped");
            }
        });
        self.relay = Some(handle);
        self.relay_addr = Some(relay_addr);
        Ok(())
    }

    pub(crate) async fn run(&mut self) -> Result<()> {
        match self.exit_rx.recv().await {
            Some(event) => bail!("{} exited: {:?}", event.name, event.status),
            None => bail!("process monitor channel closed"),
        }
    }

    pub(crate) fn endpoint(&self) -> SocketAddr {
        self.relay_addr
            .expect("relay is bound before Tunnel::start returns")
    }

    pub(crate) fn direct(&self) -> SocketAddr {
        self.config.ns_addr()
    }

    pub(crate) fn dns(&self) -> Ipv4Addr {
        self.dns
    }

    pub(crate) fn stats_path(&self) -> PathBuf {
        self.dir.join("agent.sock")
    }

    pub(crate) async fn cleanup(&mut self, keep_logs: bool) {
        if let Some(task) = self.log_task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(relay) = self.relay.take() {
            relay.abort();
            let _ = relay.await;
        }
        if let Some(agent) = self.agent.take() {
            agent.stop().await;
        }
        if let Some(openvpn) = self.openvpn.take() {
            openvpn.stop().await;
        }
        self.config.cleanup();

        if keep_logs {
            eprintln!("logs kept at {}", self.dir.display());
        } else {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

struct ManagedChild {
    name: &'static str,
    pgid: u32,
    monitor: JoinHandle<()>,
}

#[derive(Debug)]
struct ExitEvent {
    name: &'static str,
    status: std::io::Result<ExitStatus>,
}

impl ManagedChild {
    async fn spawn(
        mut command: Command,
        name: &'static str,
        exit_tx: mpsc::Sender<ExitEvent>,
    ) -> Result<Self> {
        command.process_group(0);
        let mut child = command.spawn().with_context(|| format!("spawn {name}"))?;
        let pgid = child.id().context("read child pid")?;
        let monitor = tokio::spawn(async move {
            let status = child.wait().await;
            let _ = exit_tx.send(ExitEvent { name, status }).await;
        });
        Ok(Self {
            name,
            pgid,
            monitor,
        })
    }

    async fn stop(mut self) {
        if self.monitor.is_finished() {
            let _ = self.monitor.await;
            return;
        }
        tracing::debug!(name = self.name, pgid = self.pgid, "stopping process group");
        kill_group(self.pgid, "TERM");
        if timeout(STOP_TIMEOUT, &mut self.monitor).await.is_err() {
            kill_group(self.pgid, "KILL");
            let _ = timeout(STOP_TIMEOUT, &mut self.monitor).await;
        }
    }
}

fn kill_group(pgid: u32, signal: &str) {
    let _ = std::process::Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(format!("-{pgid}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

async fn wait_for_management(
    path: &Path,
    exit_rx: &mut mpsc::Receiver<ExitEvent>,
    log_path: &Path,
) -> Result<()> {
    let deadline = Instant::now() + MANAGEMENT_CONNECT_TIMEOUT;
    let mut stream = loop {
        match UnixStream::connect(path).await {
            Ok(stream) => break stream,
            Err(error) => {
                if let Ok(event) = exit_rx.try_recv() {
                    bail!(
                        "openvpn exited before management became ready: {:?}\n{}",
                        event.status,
                        log_tail(log_path)
                    );
                }
                if Instant::now() >= deadline {
                    bail!(
                        "management socket {} not ready: {error}\n{}",
                        path.display(),
                        log_tail(log_path)
                    );
                }
                sleep(Duration::from_millis(100)).await;
            }
        }
    };

    stream
        .write_all(b"state on\n")
        .await
        .context("enable management state")?;
    let mut reader = BufReader::new(stream);
    let deadline = Instant::now() + VPN_HANDSHAKE_TIMEOUT;
    let mut line = String::new();

    loop {
        line.clear();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("OpenVPN handshake timed out\n{}", log_tail(log_path));
        }
        let read = timeout(remaining, reader.read_line(&mut line))
            .await
            .map_err(|_| anyhow!("OpenVPN handshake timed out\n{}", log_tail(log_path)))??;
        if read == 0 {
            bail!(
                "management socket closed before CONNECTED\n{}",
                log_tail(log_path)
            );
        }
        if line.contains("CONNECTED,SUCCESS") {
            return Ok(());
        }
        if line.contains("AUTH_FAILED") || line.contains("EXITING") {
            bail!("OpenVPN failed: {}\n{}", line.trim(), log_tail(log_path));
        }
    }
}

async fn wait_for_agent(
    stats_path: &Path,
    exit_rx: &mut mpsc::Receiver<ExitEvent>,
    log_path: &Path,
) -> Result<()> {
    let deadline = Instant::now() + AGENT_READY_TIMEOUT;
    loop {
        match UnixStream::connect(stats_path).await {
            Ok(mut stream) => {
                let mut buffer = [0u8; 128];
                let _ = stream.read(&mut buffer).await;
                return Ok(());
            }
            Err(error) => {
                if let Ok(event) = exit_rx.try_recv() {
                    bail!(
                        "agent exited before becoming ready: {:?}\n{}",
                        event.status,
                        log_tail(log_path)
                    );
                }
                if Instant::now() >= deadline {
                    bail!(
                        "agent stats socket {} not ready: {error}\n{}",
                        stats_path.display(),
                        log_tail(log_path)
                    );
                }
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

fn extract_dns(log: &str) -> Option<Ipv4Addr> {
    for line in log.lines().rev() {
        let Some(index) = line.find("dhcp-option DNS ") else {
            continue;
        };
        let rest = &line[index + "dhcp-option DNS ".len()..];
        if let Some(token) = rest
            .split(|character: char| character == ',' || character.is_whitespace())
            .next()
        {
            if let Ok(ip) = token.parse::<Ipv4Addr>() {
                return Some(ip);
            }
        }
    }
    None
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn log_tail(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(20);
    let tail = lines[start..].join("\n");
    if tail.is_empty() {
        "(empty log)".to_owned()
    } else {
        tail
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_pushed_dns() {
        let log = "PUSH: Received control message: 'PUSH_REPLY,redirect-gateway def1,dhcp-option DNS 10.8.0.1,route-gateway 10.8.0.1'\n";
        assert_eq!(extract_dns(log), Some(Ipv4Addr::new(10, 8, 0, 1)));
    }

    #[test]
    fn ignores_missing_dns() {
        assert_eq!(extract_dns("no pushed options here"), None);
    }

    #[test]
    fn takes_the_last_dns_option() {
        let log = "dhcp-option DNS 10.8.0.1\ndhcp-option DNS 10.8.0.2,route-gateway 10.8.0.1\n";
        assert_eq!(extract_dns(log), Some(Ipv4Addr::new(10, 8, 0, 2)));
    }
}

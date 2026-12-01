use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;

use vpngate_socks::api;
use vpngate_socks::cli::{Cli, Command, NodesCommand, TunnelCommand};
use vpngate_socks::db::Db;
use vpngate_socks::model::NodeFilter;
use vpngate_socks::openvpn;
use vpngate_socks::output;
use vpngate_socks::serve;
use vpngate_socks::socks5;
use vpngate_socks::tunnel;

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();

    let Cli {
        db: db_path,
        command,
    } = Cli::parse();
    match command {
        Command::Nodes { command } => match command {
            NodesCommand::Fetch { source, timeout } => {
                let started = Instant::now();
                let nodes = api::fetch_nodes(&source, Duration::from_secs(timeout.max(1)))
                    .await
                    .context("fetch VPN Gate nodes")?;
                let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);

                let mut db = Db::open(db_path.as_path())
                    .with_context(|| format!("open database {}", db_path.display()))?;
                let run = db
                    .replace_all(&nodes, &source, duration_ms)
                    .context("replace cached node catalog")?;

                println!("fetched {} nodes in {} ms", run.node_count, run.duration_ms);
                println!("cached to {}", db_path.display());
            }
            NodesCommand::List {
                country,
                proto,
                min_speed,
                max_ping,
                sort,
                limit,
            } => {
                let db = Db::open(db_path.as_path())
                    .with_context(|| format!("open database {}", db_path.display()))?;
                let filter = NodeFilter {
                    country,
                    proto: proto.map(|proto| proto.as_str().to_owned()),
                    min_speed,
                    max_ping,
                    sort: sort.into(),
                    limit: if limit == 0 { None } else { Some(limit) },
                };
                let rows = db.list(&filter).context("list cached nodes")?;
                output::print_nodes(&rows);
            }
            NodesCommand::Stats => {
                let db = Db::open(db_path.as_path())
                    .with_context(|| format!("open database {}", db_path.display()))?;
                let stats = db.stats().context("read catalog statistics")?;
                output::print_stats(&stats, db_path.as_path());
            }
            NodesCommand::Show { node_id } => {
                let db = Db::open(db_path.as_path())
                    .with_context(|| format!("open database {}", db_path.display()))?;
                let node = db
                    .get_node(&node_id)
                    .with_context(|| format!("load node {node_id}"))?
                    .with_context(|| format!("node {node_id} not found"))?;
                let ip: Ipv4Addr = node
                    .meta
                    .ip
                    .parse()
                    .with_context(|| format!("node {} is not IPv4", node.meta.id))?;
                let port = node
                    .config
                    .remote_port
                    .context("node config has no remote port")?;
                let normalized = openvpn::normalize(&node.config_b64, ip, port)
                    .context("normalize OpenVPN config")?;
                output::print_node(&node, &normalized);
            }
        },
        Command::Serve {
            listen,
            max_tunnels,
            scan_concurrency,
            auth_file,
            pac_file,
            prewarm,
            prewarm_countries,
            instance,
            slot_base,
            api_token_file,
            vless_uuid,
        } => {
            let listen: SocketAddr = listen.parse().context("parse --listen")?;
            serve::run(
                db_path.as_path(),
                listen,
                max_tunnels,
                scan_concurrency,
                auth_file,
                pac_file,
                prewarm,
                prewarm_countries,
                instance,
                slot_base,
                api_token_file,
                vless_uuid,
            )
            .await?;
        }
        Command::Tunnel { command } => match command {
            TunnelCommand::Up {
                node_id,
                slot,
                relay_port,
                auth_file,
            } => {
                tunnel::up(db_path.as_path(), &node_id, slot, relay_port, auth_file).await?;
            }
        },
        Command::Agent {
            listen,
            dns,
            stats,
            udp_listen,
            udp_public,
            auth_file,
        } => {
            let listen: SocketAddr = listen.parse().context("parse --listen")?;
            let dns: IpAddr = dns.parse().context("parse --dns")?;
            let udp_listen = udp_listen
                .map(|address| address.parse::<SocketAddr>())
                .transpose()
                .context("parse --udp-listen")?;
            let udp_public = udp_public
                .map(|address| address.parse::<SocketAddr>())
                .transpose()
                .context("parse --udp-public")?;
            socks5::Agent::bind(listen, dns, stats, udp_listen, udp_public, auth_file)
                .await?
                .run()
                .await?;
        }
    }

    Ok(())
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;

use vpngate_socks::api;
use vpngate_socks::cli::{Cli, Command, NodesCommand};
use vpngate_socks::db::Db;
use vpngate_socks::model::NodeFilter;
use vpngate_socks::output;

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
        },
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

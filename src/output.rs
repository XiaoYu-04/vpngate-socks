//! Human-readable CLI output.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::model::{Node, NodeRow, Stats};
use crate::openvpn::NormalizedConfig;

pub fn print_node(node: &Node, normalized: &NormalizedConfig) {
    let meta = &node.meta;
    println!("id: {}", meta.id);
    println!("host: {}", meta.hostname);
    println!("ip: {}", meta.ip);
    println!("country: {} ({})", meta.country_long, meta.country_short);
    println!("proto: {}:{}", normalized.proto, normalized.remote_port);
    println!(
        "score/ping/speed: {} / {} / {}",
        meta.score, meta.ping, meta.speed
    );
    println!("operator: {}", meta.operator);
    println!();
    print!("{}", normalized.text);
}

pub fn print_nodes(rows: &[NodeRow]) {
    if rows.is_empty() {
        println!("no nodes matched");
        return;
    }

    println!(
        "{:<21} {:<2} {:<5} {:>6} {:>12} {:>10} {:>6}  HOST",
        "ID", "CC", "PROTO", "PING", "SPEED", "SCORE", "SESS"
    );
    for row in rows {
        let meta = &row.meta;
        println!(
            "{:<21} {:<2} {:<5} {:>6} {:>12} {:>10} {:>6}  {}",
            meta.id,
            meta.country_short,
            row.config.proto.as_deref().unwrap_or("-"),
            meta.ping,
            meta.speed,
            meta.score,
            meta.num_vpn_sessions,
            meta.hostname
        );
    }
}

pub fn print_stats(stats: &Stats, db_path: &Path) {
    println!("database: {}", db_path.display());
    println!("nodes: {}", stats.total);

    match &stats.last_fetch {
        Some(run) => {
            let age = human_age(now_unix().saturating_sub(run.fetched_at));
            println!(
                "last fetch: {} ({} ago), {} nodes, {} ms, {}",
                run.fetched_at, age, run.node_count, run.duration_ms, run.source
            );
        }
        None => println!("last fetch: never"),
    }

    if stats.by_country.is_empty() {
        println!("by country: (none)");
    } else {
        let countries = stats
            .by_country
            .iter()
            .map(|(country, count)| format!("{country} {count}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("by country: {countries}");
    }

    if stats.by_proto.is_empty() {
        println!("by proto: (none)");
    } else {
        let protos = stats
            .by_proto
            .iter()
            .map(|(proto, count)| format!("{} {count}", proto.as_deref().unwrap_or("unknown")))
            .collect::<Vec<_>>()
            .join(", ");
        println!("by proto: {protos}");
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn human_age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 60 * 60 {
        format!("{}m", seconds / 60)
    } else if seconds < 24 * 60 * 60 {
        format!("{}h", seconds / (60 * 60))
    } else {
        format!("{}d", seconds / (24 * 60 * 60))
    }
}

#[cfg(test)]
mod tests {
    use super::human_age;

    #[test]
    fn formats_ages() {
        assert_eq!(human_age(0), "0s");
        assert_eq!(human_age(59), "59s");
        assert_eq!(human_age(60), "1m");
        assert_eq!(human_age(3_600), "1h");
        assert_eq!(human_age(90_000), "1d");
    }
}

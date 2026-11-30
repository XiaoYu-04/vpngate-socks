//! SQLite cache for the node catalog.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::model::{
    ConfigMeta, FetchRun, Node, NodeCheck, NodeFilter, NodeMeta, NodeRow, SortBy, Stats,
};

const SCHEMA_VERSION: i64 = 2;
const GATEWAY_PORT_START: u16 = 31_000;
const GATEWAY_PORT_COUNT: u16 = 254;

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create database directory {}", parent.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open SQLite database {}", path.display()))?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))
            .context("set SQLite busy timeout")?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("enable SQLite WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .context("set SQLite synchronous mode")?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .context("enable SQLite foreign keys")?;
        init_schema(&conn)?;
        Ok(Self { conn })
    }

    #[cfg(test)]
    fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    /// Atomically replace the catalog. An empty input is rejected so a broken
    /// API response cannot wipe a good cache.
    pub fn replace_all(
        &mut self,
        nodes: &[Node],
        source: &str,
        duration_ms: i64,
    ) -> Result<FetchRun> {
        if nodes.is_empty() {
            bail!("refusing to replace the node catalog with zero nodes");
        }

        let fetched_at = now_unix();
        let tx = self
            .conn
            .transaction()
            .context("begin catalog transaction")?;
        tx.execute("DELETE FROM nodes", [])
            .context("clear cached nodes")?;

        {
            let mut node_stmt = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO nodes (
                        id, hostname, ip, country_long, country_short,
                        score, ping, speed, num_vpn_sessions, uptime,
                        total_users, total_traffic, log_type, operator, message,
                        proto, remote_host, remote_port, cipher, fetched_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                              ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                )
                .context("prepare node insert")?;
            let mut config_stmt = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO node_configs (node_id, config_b64)
                     VALUES (?1, ?2)",
                )
                .context("prepare config insert")?;

            for node in nodes {
                let meta = &node.meta;
                node_stmt
                    .execute(params![
                        meta.id,
                        meta.hostname,
                        meta.ip,
                        meta.country_long,
                        meta.country_short,
                        meta.score,
                        meta.ping,
                        meta.speed,
                        meta.num_vpn_sessions,
                        meta.uptime,
                        meta.total_users,
                        meta.total_traffic,
                        meta.log_type,
                        meta.operator,
                        meta.message,
                        node.config.proto.as_deref(),
                        node.config.remote_host.as_deref(),
                        node.config.remote_port.map(i64::from),
                        node.config.cipher.as_deref(),
                        fetched_at,
                    ])
                    .with_context(|| format!("insert node {}", meta.id))?;
                config_stmt
                    .execute(params![meta.id, node.config_b64])
                    .with_context(|| format!("insert config for node {}", meta.id))?;
            }
        }

        let node_count = i64::try_from(nodes.len()).unwrap_or(i64::MAX);
        tx.execute(
            "INSERT INTO fetch_runs (fetched_at, source, node_count, duration_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![fetched_at, source, node_count, duration_ms],
        )
        .context("record fetch run")?;
        tx.commit().context("commit catalog transaction")?;

        Ok(FetchRun {
            fetched_at,
            source: source.to_owned(),
            node_count,
            duration_ms,
        })
    }

    pub fn list(&self, filter: &NodeFilter) -> Result<Vec<NodeRow>> {
        let order = match filter.sort {
            SortBy::Score => "score DESC, ping ASC, speed DESC",
            SortBy::Ping => "ping ASC, score DESC",
            SortBy::Speed => "speed DESC, ping ASC",
        };
        let sql = format!(
            "SELECT id, hostname, ip, country_long, country_short,
                    score, ping, speed, num_vpn_sessions, uptime,
                    total_users, total_traffic, log_type, operator, message,
                    proto, remote_host, remote_port, cipher, fetched_at
             FROM nodes
             WHERE (?1 IS NULL OR UPPER(country_short) = UPPER(?1))
               AND (?2 IS NULL OR proto = ?2)
               AND (?3 IS NULL OR speed >= ?3)
               AND (?4 IS NULL OR ping <= ?4)
             ORDER BY {order}
             LIMIT ?5"
        );
        let limit = match filter.limit {
            None | Some(0) => -1_i64,
            Some(value) => i64::try_from(value).unwrap_or(i64::MAX),
        };

        let mut stmt = self.conn.prepare(&sql).context("prepare node list query")?;
        let rows = stmt
            .query_map(
                params![
                    filter.country.as_deref(),
                    filter.proto.as_deref(),
                    filter.min_speed,
                    filter.max_ping,
                    limit,
                ],
                |row| {
                    let meta = NodeMeta {
                        id: row.get(0)?,
                        hostname: row.get(1)?,
                        ip: row.get(2)?,
                        country_long: row.get(3)?,
                        country_short: row.get(4)?,
                        score: row.get(5)?,
                        ping: row.get(6)?,
                        speed: row.get(7)?,
                        num_vpn_sessions: row.get(8)?,
                        uptime: row.get(9)?,
                        total_users: row.get(10)?,
                        total_traffic: row.get(11)?,
                        log_type: row.get(12)?,
                        operator: row.get(13)?,
                        message: row.get(14)?,
                    };
                    let config = ConfigMeta {
                        proto: row.get(15)?,
                        remote_host: row.get(16)?,
                        remote_port: row
                            .get::<_, Option<i64>>(17)?
                            .and_then(|value| u16::try_from(value).ok()),
                        cipher: row.get(18)?,
                    };
                    Ok(NodeRow {
                        meta,
                        config,
                        fetched_at: row.get(19)?,
                    })
                },
            )
            .context("run node list query")?;

        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read node list rows")
    }

    pub fn save_check(&mut self, check: &NodeCheck) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO node_checks (
                    node_id, checked_at, reachable, residential, egress_ip,
                    country, asn, organization, fraud_score, error
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    check.node_id,
                    check.checked_at,
                    i64::from(check.reachable),
                    i64::from(check.residential),
                    check.egress_ip,
                    check.country,
                    check.asn,
                    check.organization,
                    check.fraud_score,
                    check.error,
                ],
            )
            .with_context(|| format!("save check for node {}", check.node_id))?;
        Ok(())
    }

    pub fn checks(&self) -> Result<HashMap<String, NodeCheck>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT node_id, checked_at, reachable, residential, egress_ip,
                        country, asn, organization, fraud_score, error
                 FROM node_checks",
            )
            .context("prepare node checks query")?;
        let rows = stmt
            .query_map([], |row| {
                Ok(NodeCheck {
                    node_id: row.get(0)?,
                    checked_at: row.get(1)?,
                    reachable: row.get::<_, i64>(2)? != 0,
                    residential: row.get::<_, i64>(3)? != 0,
                    egress_ip: row.get(4)?,
                    country: row.get(5)?,
                    asn: row.get(6)?,
                    organization: row.get(7)?,
                    fraud_score: row.get(8)?,
                    error: row.get(9)?,
                })
            })
            .context("run node checks query")?;
        rows.map(|row| row.map(|check| (check.node_id.clone(), check)))
            .collect::<rusqlite::Result<HashMap<_, _>>>()
            .context("read node checks")
    }

    /// Assign a stable local gateway port to each residential node. Mappings
    /// for nodes outside the current residential set are removed.
    pub fn assign_gateway_ports(&mut self, node_ids: &[String]) -> Result<HashMap<String, u16>> {
        let wanted: HashSet<&str> = node_ids.iter().map(String::as_str).collect();
        let mut existing = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT node_id, port FROM gateway_ports")
                .context("prepare gateway port query")?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .context("run gateway port query")?;
            for row in rows {
                let (node_id, port) = row.context("read gateway port row")?;
                if wanted.contains(node_id.as_str()) {
                    if let Ok(port) = u16::try_from(port) {
                        existing.insert(node_id, port);
                    }
                }
            }
        }

        let mut used: HashSet<u16> = existing.values().copied().collect();
        let mut mapping = HashMap::new();
        let mut next_port = GATEWAY_PORT_START;
        let mut ordered = node_ids.to_vec();
        ordered.sort();
        ordered.dedup();
        for node_id in ordered {
            let port = if let Some(port) = existing.get(&node_id) {
                *port
            } else {
                while used.contains(&next_port)
                    && u32::from(next_port) < u32::from(GATEWAY_PORT_START + GATEWAY_PORT_COUNT)
                {
                    next_port += 1;
                }
                if u32::from(next_port) >= u32::from(GATEWAY_PORT_START + GATEWAY_PORT_COUNT) {
                    bail!("no gateway ports available");
                }
                let port = next_port;
                used.insert(port);
                next_port += 1;
                port
            };
            mapping.insert(node_id, port);
        }

        let tx = self
            .conn
            .transaction()
            .context("begin gateway port transaction")?;
        tx.execute("DELETE FROM gateway_ports", [])
            .context("clear gateway ports")?;
        {
            let mut stmt = tx
                .prepare_cached("INSERT INTO gateway_ports (node_id, port) VALUES (?1, ?2)")
                .context("prepare gateway port insert")?;
            for (node_id, port) in &mapping {
                stmt.execute(params![node_id, i64::from(*port)])
                    .with_context(|| format!("insert gateway port for node {node_id}"))?;
            }
        }
        tx.commit().context("commit gateway port transaction")?;
        Ok(mapping)
    }

    pub fn node_config(&self, node_id: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT config_b64 FROM node_configs WHERE node_id = ?1",
                params![node_id],
                |row| row.get(0),
            )
            .optional()
            .with_context(|| format!("read config for node {node_id}"))
    }

    pub fn get_node(&self, node_id: &str) -> Result<Option<Node>> {
        self.conn
            .query_row(
                "SELECT n.id, n.hostname, n.ip, n.country_long, n.country_short,
                        n.score, n.ping, n.speed, n.num_vpn_sessions, n.uptime,
                        n.total_users, n.total_traffic, n.log_type, n.operator, n.message,
                        n.proto, n.remote_host, n.remote_port, n.cipher, c.config_b64
                 FROM nodes n
                 JOIN node_configs c ON c.node_id = n.id
                 WHERE n.id = ?1",
                params![node_id],
                |row| {
                    let meta = NodeMeta {
                        id: row.get(0)?,
                        hostname: row.get(1)?,
                        ip: row.get(2)?,
                        country_long: row.get(3)?,
                        country_short: row.get(4)?,
                        score: row.get(5)?,
                        ping: row.get(6)?,
                        speed: row.get(7)?,
                        num_vpn_sessions: row.get(8)?,
                        uptime: row.get(9)?,
                        total_users: row.get(10)?,
                        total_traffic: row.get(11)?,
                        log_type: row.get(12)?,
                        operator: row.get(13)?,
                        message: row.get(14)?,
                    };
                    let config = ConfigMeta {
                        proto: row.get(15)?,
                        remote_host: row.get(16)?,
                        remote_port: row
                            .get::<_, Option<i64>>(17)?
                            .and_then(|value| u16::try_from(value).ok()),
                        cipher: row.get(18)?,
                    };
                    Ok(Node {
                        meta,
                        config,
                        config_b64: row.get(19)?,
                    })
                },
            )
            .optional()
            .with_context(|| format!("read node {node_id}"))
    }

    pub fn stats(&self) -> Result<Stats> {
        let total = self
            .conn
            .query_row("SELECT COUNT(*) FROM nodes", [], |row| row.get(0))
            .context("count nodes")?;

        let mut country_stmt = self
            .conn
            .prepare(
                "SELECT country_short, COUNT(*)
                 FROM nodes
                 GROUP BY country_short
                 ORDER BY COUNT(*) DESC, country_short",
            )
            .context("prepare country stats query")?;
        let by_country = country_stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .context("run country stats query")?
            .collect::<rusqlite::Result<Vec<(String, i64)>>>()
            .context("read country stats")?;

        let mut proto_stmt = self
            .conn
            .prepare(
                "SELECT proto, COUNT(*)
                 FROM nodes
                 GROUP BY proto
                 ORDER BY COUNT(*) DESC, proto",
            )
            .context("prepare proto stats query")?;
        let by_proto = proto_stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .context("run proto stats query")?
            .collect::<rusqlite::Result<Vec<(Option<String>, i64)>>>()
            .context("read proto stats")?;

        let last_fetch = self
            .conn
            .query_row(
                "SELECT fetched_at, source, node_count, duration_ms
                 FROM fetch_runs
                 ORDER BY id DESC
                 LIMIT 1",
                [],
                |row| {
                    Ok(FetchRun {
                        fetched_at: row.get(0)?,
                        source: row.get(1)?,
                        node_count: row.get(2)?,
                        duration_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .context("read last fetch run")?;

        Ok(Stats {
            total,
            by_country,
            by_proto,
            last_fetch,
        })
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .context("read database schema version")?;
    if version > SCHEMA_VERSION {
        bail!("database schema version {version} is newer than supported version {SCHEMA_VERSION}");
    }

    if version < 1 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS nodes (
                id TEXT PRIMARY KEY,
                hostname TEXT NOT NULL,
                ip TEXT NOT NULL,
                country_long TEXT NOT NULL,
                country_short TEXT NOT NULL,
                score INTEGER NOT NULL,
                ping INTEGER NOT NULL,
                speed INTEGER NOT NULL,
                num_vpn_sessions INTEGER NOT NULL,
                uptime INTEGER NOT NULL,
                total_users INTEGER NOT NULL,
                total_traffic INTEGER NOT NULL,
                log_type TEXT NOT NULL,
                operator TEXT NOT NULL,
                message TEXT NOT NULL,
                proto TEXT,
                remote_host TEXT,
                remote_port INTEGER,
                cipher TEXT,
                fetched_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS node_configs (
                node_id TEXT PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE,
                config_b64 TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS fetch_runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                fetched_at INTEGER NOT NULL,
                source TEXT NOT NULL,
                node_count INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_nodes_country ON nodes(country_short);
            CREATE INDEX IF NOT EXISTS idx_nodes_proto ON nodes(proto);
            CREATE INDEX IF NOT EXISTS idx_nodes_score ON nodes(score DESC);
            CREATE INDEX IF NOT EXISTS idx_nodes_ping ON nodes(ping ASC);",
        )
        .context("create database schema")?;
    }

    if version < 2 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS node_checks (
                node_id TEXT PRIMARY KEY,
                checked_at INTEGER NOT NULL,
                reachable INTEGER NOT NULL,
                residential INTEGER NOT NULL,
                egress_ip TEXT,
                country TEXT,
                asn INTEGER,
                organization TEXT,
                fraud_score INTEGER,
                error TEXT
            );
            CREATE TABLE IF NOT EXISTS gateway_ports (
                node_id TEXT PRIMARY KEY,
                port INTEGER NOT NULL UNIQUE
            );",
        )
        .context("create node checks schema")?;
    }

    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
        .context("set database schema version")?;

    Ok(())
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

    fn sample_node(
        ip: &str,
        country: &str,
        proto: Option<&str>,
        score: i64,
        ping: i64,
        speed: i64,
    ) -> Node {
        let port = 443;
        Node {
            meta: NodeMeta {
                id: format!("{ip}:{port}"),
                hostname: format!("host-{ip}"),
                ip: ip.to_owned(),
                country_long: country.to_owned(),
                country_short: country.to_owned(),
                score,
                ping,
                speed,
                num_vpn_sessions: 1,
                uptime: 1,
                total_users: 1,
                total_traffic: 1,
                log_type: "2weeks".to_owned(),
                operator: "test".to_owned(),
                message: String::new(),
            },
            config: ConfigMeta {
                proto: proto.map(ToOwned::to_owned),
                remote_host: Some(ip.to_owned()),
                remote_port: Some(port),
                cipher: Some("AES-128-CBC".to_owned()),
            },
            config_b64: format!("cfg-{ip}"),
        }
    }

    fn seeded_db() -> Db {
        let mut db = Db::open_in_memory().unwrap();
        let nodes = vec![
            sample_node("203.0.113.1", "JP", Some("tcp"), 100, 20, 1000),
            sample_node("203.0.113.2", "KR", Some("udp"), 200, 10, 2000),
            sample_node("203.0.113.3", "JP", None, 50, 30, 500),
        ];
        db.replace_all(&nodes, "test", 123).unwrap();
        db
    }

    #[test]
    fn replaces_and_lists() {
        let db = seeded_db();
        let rows = db.list(&NodeFilter::default()).unwrap();

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].meta.ip, "203.0.113.2");
        assert_eq!(rows[1].meta.ip, "203.0.113.1");
        assert_eq!(rows[2].meta.ip, "203.0.113.3");
        assert!(rows[0].fetched_at > 0);
    }

    #[test]
    fn filters_country_proto_speed_and_ping() {
        let db = seeded_db();

        let by_country = db
            .list(&NodeFilter {
                country: Some("jp".to_owned()),
                ..NodeFilter::default()
            })
            .unwrap();
        assert_eq!(by_country.len(), 2);

        let by_proto = db
            .list(&NodeFilter {
                proto: Some("udp".to_owned()),
                ..NodeFilter::default()
            })
            .unwrap();
        assert_eq!(by_proto.len(), 1);
        assert_eq!(by_proto[0].meta.ip, "203.0.113.2");

        let by_speed = db
            .list(&NodeFilter {
                min_speed: Some(1000),
                ..NodeFilter::default()
            })
            .unwrap();
        assert_eq!(by_speed.len(), 2);

        let by_ping = db
            .list(&NodeFilter {
                max_ping: Some(20),
                ..NodeFilter::default()
            })
            .unwrap();
        assert_eq!(by_ping.len(), 2);
    }

    #[test]
    fn sorts_and_limits() {
        let db = seeded_db();

        let by_ping = db
            .list(&NodeFilter {
                sort: SortBy::Ping,
                ..NodeFilter::default()
            })
            .unwrap();
        assert_eq!(by_ping[0].meta.ip, "203.0.113.2");

        let by_speed = db
            .list(&NodeFilter {
                sort: SortBy::Speed,
                ..NodeFilter::default()
            })
            .unwrap();
        assert_eq!(by_speed[0].meta.ip, "203.0.113.2");

        let limited = db
            .list(&NodeFilter {
                limit: Some(2),
                ..NodeFilter::default()
            })
            .unwrap();
        assert_eq!(limited.len(), 2);

        let unlimited = db
            .list(&NodeFilter {
                limit: Some(0),
                ..NodeFilter::default()
            })
            .unwrap();
        assert_eq!(unlimited.len(), 3);
    }

    #[test]
    fn stores_and_replaces_configs() {
        let mut db = seeded_db();
        let old_id = "203.0.113.1:443";

        assert_eq!(
            db.node_config(old_id).unwrap().as_deref(),
            Some("cfg-203.0.113.1")
        );
        assert_eq!(db.node_config("missing").unwrap(), None);

        db.replace_all(
            &[sample_node("203.0.113.9", "US", Some("tcp"), 1, 1, 1)],
            "test",
            1,
        )
        .unwrap();

        assert_eq!(db.node_config(old_id).unwrap(), None);
        assert_eq!(
            db.node_config("203.0.113.9:443").unwrap().as_deref(),
            Some("cfg-203.0.113.9")
        );
    }

    #[test]
    fn reads_single_node() {
        let db = seeded_db();
        let node = db.get_node("203.0.113.1:443").unwrap().unwrap();

        assert_eq!(node.meta.ip, "203.0.113.1");
        assert_eq!(node.config.proto.as_deref(), Some("tcp"));
        assert_eq!(node.config.remote_port, Some(443));
        assert_eq!(node.config_b64, "cfg-203.0.113.1");
        assert!(db.get_node("missing").unwrap().is_none());
    }

    fn sample_check(node_id: &str, residential: bool) -> NodeCheck {
        NodeCheck {
            node_id: node_id.to_owned(),
            checked_at: 1,
            reachable: true,
            residential,
            egress_ip: Some("198.51.100.1".to_owned()),
            country: Some("JP".to_owned()),
            asn: Some(1),
            organization: Some("Example".to_owned()),
            fraud_score: Some(5),
            error: None,
        }
    }

    #[test]
    fn stores_checks_and_keeps_gateway_ports_stable() {
        let mut db = seeded_db();
        db.save_check(&sample_check("203.0.113.1:443", true))
            .unwrap();
        db.save_check(&sample_check("203.0.113.2:443", true))
            .unwrap();
        let checks = db.checks().unwrap();
        assert!(checks["203.0.113.1:443"].residential);

        let ids = vec!["203.0.113.1:443".to_owned(), "203.0.113.2:443".to_owned()];
        let first = db.assign_gateway_ports(&ids).unwrap();
        let second = db.assign_gateway_ports(&ids).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 2);
        assert!(first.values().all(|port| *port >= 31_000));

        let trimmed = db
            .assign_gateway_ports(&["203.0.113.2:443".to_owned()])
            .unwrap();
        assert_eq!(trimmed.len(), 1);
        assert_eq!(trimmed["203.0.113.2:443"], first["203.0.113.2:443"]);
    }

    #[test]
    fn rejects_empty_replacement() {
        let mut db = seeded_db();
        assert!(db.replace_all(&[], "test", 1).is_err());
        assert_eq!(db.stats().unwrap().total, 3);
    }

    #[test]
    fn reports_stats() {
        let db = seeded_db();
        let stats = db.stats().unwrap();

        assert_eq!(stats.total, 3);
        assert_eq!(stats.by_country[0], ("JP".to_owned(), 2));
        assert!(stats.by_proto.contains(&(Some("tcp".to_owned()), 1)));
        assert!(stats.by_proto.contains(&(Some("udp".to_owned()), 1)));

        let run = stats.last_fetch.unwrap();
        assert_eq!(run.source, "test");
        assert_eq!(run.node_count, 3);
        assert_eq!(run.duration_ms, 123);
    }

    #[test]
    fn rejects_newer_schema() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", 999_i64).unwrap();
        assert!(Db::from_connection(conn).is_err());
    }
}

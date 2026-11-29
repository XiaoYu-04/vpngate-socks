//! VPN Gate API fetching and CSV/config parsing.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use csv::StringRecord;

use crate::model::{ConfigMeta, Node, NodeMeta};

pub const API_URL: &str = "https://www.vpngate.net/api/iphone/";
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const NODE_COLUMNS: usize = 15;

/// Fetch and parse the VPN Gate API.
pub async fn fetch_nodes(source: &str, timeout: Duration) -> Result<Vec<Node>> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(concat!(
            "vpngate-socks/",
            env!("CARGO_PKG_VERSION")
        )),
    );

    let client = reqwest::Client::builder()
        .timeout(timeout)
        .default_headers(headers)
        .build()
        .context("build HTTP client")?;

    let response = client
        .get(source)
        .send()
        .await
        .with_context(|| format!("GET {source}"))?
        .error_for_status()
        .with_context(|| format!("HTTP error from {source}"))?;

    let body = response.bytes().await.context("read API response body")?;
    if body.len() > MAX_RESPONSE_BYTES {
        bail!(
            "API response is {} bytes, above the {} byte limit",
            body.len(),
            MAX_RESPONSE_BYTES
        );
    }

    let nodes = parse_api_csv(&body).context("parse VPN Gate API response")?;
    if nodes.is_empty() {
        bail!("API returned no parseable nodes; refusing to replace the cache");
    }
    if nodes.len() < 10 {
        tracing::warn!(count = nodes.len(), "API returned very few nodes");
    }
    Ok(nodes)
}

/// Parse the VPN Gate CSV format.
///
/// The response starts with `*vpn_servers`, has a `#`-prefixed header, and ends
/// with `*`. Data rows have 15 columns; the last one is the base64-encoded
/// OpenVPN configuration. Quoted fields are handled by the CSV reader.
pub fn parse_api_csv(input: &[u8]) -> Result<Vec<Node>> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(input);

    let mut nodes = Vec::new();
    let mut skipped = 0usize;

    for (index, record) in reader.records().enumerate() {
        let record = record.with_context(|| format!("invalid CSV record at line {}", index + 1))?;
        if record.len() < NODE_COLUMNS {
            skipped += 1;
            continue;
        }

        let hostname = field(&record, 0);
        if hostname.is_empty() || hostname.starts_with('*') || hostname.starts_with('#') {
            skipped += 1;
            continue;
        }

        let ip = field(&record, 1);
        if ip.is_empty() {
            skipped += 1;
            continue;
        }

        let config_b64 = record.get(record.len() - 1).unwrap_or("").trim();
        if config_b64.is_empty() {
            skipped += 1;
            continue;
        }

        let config = match decode_config_meta(config_b64) {
            Ok(meta) => meta,
            Err(error) => {
                tracing::warn!(
                    %ip,
                    %hostname,
                    %error,
                    "failed to parse embedded OpenVPN config"
                );
                ConfigMeta::default()
            }
        };

        let id = format!("{ip}:{}", config.remote_port.unwrap_or(0));
        let meta = NodeMeta {
            id,
            hostname: hostname.to_owned(),
            ip: ip.to_owned(),
            country_long: field(&record, 5).to_owned(),
            country_short: field(&record, 6).to_owned(),
            score: parse_i64(field(&record, 2)),
            ping: parse_i64(field(&record, 3)),
            speed: parse_i64(field(&record, 4)),
            num_vpn_sessions: parse_i64(field(&record, 7)),
            uptime: parse_i64(field(&record, 8)),
            total_users: parse_i64(field(&record, 9)),
            total_traffic: parse_i64(field(&record, 10)),
            log_type: field(&record, 11).to_owned(),
            operator: field(&record, 12).to_owned(),
            message: field(&record, 13).to_owned(),
        };

        nodes.push(Node {
            meta,
            config,
            config_b64: config_b64.to_owned(),
        });
    }

    tracing::debug!(parsed = nodes.len(), skipped, "parsed VPN Gate CSV");
    Ok(nodes)
}

fn field(record: &StringRecord, index: usize) -> &str {
    record.get(index).unwrap_or("").trim()
}

fn parse_i64(value: &str) -> i64 {
    value.trim().parse::<i64>().unwrap_or(0)
}

pub fn decode_config_text(config_b64: &str) -> Result<String> {
    let cleaned: String = config_b64
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .collect();
    let bytes = STANDARD
        .decode(cleaned.as_bytes())
        .context("base64 decode")?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn decode_config_meta(config_b64: &str) -> Result<ConfigMeta> {
    let text = decode_config_text(config_b64)?;

    let mut meta = ConfigMeta::default();
    let mut in_block = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with("</") {
            in_block = false;
            continue;
        }
        if line.starts_with('<') {
            in_block = true;
            continue;
        }
        if in_block {
            continue;
        }

        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        match key {
            "proto" => {
                if let Some(value) = parts.next() {
                    let value = value.to_ascii_lowercase();
                    if value == "tcp" || value == "udp" {
                        meta.proto = Some(value);
                    }
                }
            }
            "remote" => {
                meta.remote_host = parts.next().map(ToOwned::to_owned);
                meta.remote_port = parts.next().and_then(|value| value.parse::<u16>().ok());
            }
            "cipher" => {
                meta.cipher = parts.next().map(ToOwned::to_owned);
            }
            _ => {}
        }
    }

    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "#HostName,IP,Score,Ping,Speed,CountryLong,CountryShort,NumVpnSessions,Uptime,TotalUsers,TotalTraffic,LogType,Operator,Message,OpenVPN_ConfigData_Base64";

    fn encode(text: &str) -> String {
        STANDARD.encode(text.as_bytes())
    }

    fn sample_config(proto: &str, remote: &str, port: u16) -> String {
        format!(
            "dev tun\nproto {proto}\nremote {remote} {port}\ncipher AES-128-CBC\n<ca>\nAAAA\n</ca>\n"
        )
    }

    fn csv_with(rows: &[String]) -> String {
        let mut out = String::from("*vpn_servers\n");
        out.push_str(HEADER);
        out.push('\n');
        for row in rows {
            out.push_str(row);
            out.push('\n');
        }
        out.push_str("*\n");
        out
    }

    fn data_row(ip: &str, config: &str) -> String {
        format!("node-{ip},{ip},100,20,1000,Japan,JP,3,1000,4,5000,2weeks,Owner,,{config}")
    }

    #[test]
    fn parses_node_and_config() {
        let config = encode(&sample_config("tcp", "203.0.113.7", 443));
        let input = csv_with(&[data_row("203.0.113.7", &config)]);
        let nodes = parse_api_csv(input.as_bytes()).unwrap();

        assert_eq!(nodes.len(), 1);
        let node = &nodes[0];
        assert_eq!(node.meta.id, "203.0.113.7:443");
        assert_eq!(node.meta.hostname, "node-203.0.113.7");
        assert_eq!(node.meta.country_short, "JP");
        assert_eq!(node.meta.score, 100);
        assert_eq!(node.meta.ping, 20);
        assert_eq!(node.config.proto.as_deref(), Some("tcp"));
        assert_eq!(node.config.remote_host.as_deref(), Some("203.0.113.7"));
        assert_eq!(node.config.remote_port, Some(443));
        assert_eq!(node.config.cipher.as_deref(), Some("AES-128-CBC"));
    }

    #[test]
    fn parses_quoted_operator_comma() {
        let config = encode(&sample_config("udp", "203.0.113.8", 1194));
        let row =
            format!("node,203.0.113.8,1,2,3,Japan,JP,0,0,0,0,2weeks,\"Owner, Inc.\",,{config}");
        let input = csv_with(&[row]);
        let nodes = parse_api_csv(input.as_bytes()).unwrap();

        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].meta.operator, "Owner, Inc.");
        assert_eq!(nodes[0].config.proto.as_deref(), Some("udp"));
    }

    #[test]
    fn skips_empty_config() {
        let row = "node,203.0.113.9,1,2,3,Japan,JP,0,0,0,0,2weeks,Owner,,";
        let input = csv_with(&[row.to_string()]);
        assert!(parse_api_csv(input.as_bytes()).unwrap().is_empty());
    }

    #[test]
    fn keeps_node_when_config_is_not_base64() {
        let input = csv_with(&[data_row("203.0.113.10", "not-base64!")]);
        let nodes = parse_api_csv(input.as_bytes()).unwrap();

        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].meta.id, "203.0.113.10:0");
        assert_eq!(nodes[0].config, ConfigMeta::default());
    }

    #[test]
    fn ignores_directives_inside_inline_blocks() {
        let config = encode(
            "dev tun\nproto udp\nremote 198.51.100.9 1194\n<ca>\nremote 203.0.113.99 443\nproto tcp\n</ca>\n<cert>\nAAAA\n</cert>\n",
        );
        let input = csv_with(&[data_row("198.51.100.9", &config)]);
        let nodes = parse_api_csv(input.as_bytes()).unwrap();

        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].config.proto.as_deref(), Some("udp"));
        assert_eq!(nodes[0].config.remote_host.as_deref(), Some("198.51.100.9"));
        assert_eq!(nodes[0].config.remote_port, Some(1194));
    }

    #[test]
    fn accepts_crlf_and_header_only() {
        let config = encode(&sample_config("tcp", "203.0.113.11", 995));
        let input = format!(
            "*vpn_servers\r\n{HEADER}\r\n{}\r\n*\r\n",
            data_row("203.0.113.11", &config)
        );
        assert_eq!(parse_api_csv(input.as_bytes()).unwrap().len(), 1);

        let only_header = format!("*vpn_servers\n{HEADER}\n*\n");
        assert!(parse_api_csv(only_header.as_bytes()).unwrap().is_empty());
    }
}

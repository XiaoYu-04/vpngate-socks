//! PAC generation for domain suffix to tunnel mapping.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

const FAIL_CLOSED_PROXY: &str = "SOCKS5 127.0.0.1:1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PacConfig {
    default: PacTarget,
    rules: Vec<PacRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PacTarget {
    Direct,
    Tunnel(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PacRule {
    domain: String,
    tunnel: String,
}

#[derive(Debug, Deserialize)]
struct RawPacConfig {
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    rules: Vec<RawPacRule>,
}

#[derive(Debug, Deserialize)]
struct RawPacRule {
    domain: String,
    tunnel: String,
}

impl PacConfig {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read PAC rules {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parse PAC rules {}", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let raw: RawPacConfig = serde_json::from_str(text).context("parse PAC rules as JSON")?;
        let default = match raw.default {
            Some(value) => PacTarget::parse(&value)?,
            None => PacTarget::Direct,
        };
        let mut rules = Vec::with_capacity(raw.rules.len());
        for rule in raw.rules {
            rules.push(PacRule {
                domain: normalize_domain(&rule.domain)?,
                tunnel: normalize_tunnel(&rule.tunnel)?,
            });
        }
        Ok(Self { default, rules })
    }

    pub(crate) fn render(&self, endpoints: &HashMap<String, SocketAddr>) -> String {
        let mut script =
            String::from("function FindProxyForURL(url, host) {\n  host = host.toLowerCase();\n");
        for rule in &self.rules {
            let proxy = endpoints
                .get(&rule.tunnel)
                .map(|endpoint| format!("SOCKS5 {endpoint}"))
                .unwrap_or_else(|| FAIL_CLOSED_PROXY.to_owned());
            script.push_str(&format!(
                "  if (host === \"{0}\" || dnsDomainIs(host, \".{0}\")) return \"{1}\";\n",
                rule.domain, proxy
            ));
        }
        let fallback = match &self.default {
            PacTarget::Direct => "DIRECT".to_owned(),
            PacTarget::Tunnel(id) => endpoints
                .get(id)
                .map(|endpoint| format!("SOCKS5 {endpoint}"))
                .unwrap_or_else(|| FAIL_CLOSED_PROXY.to_owned()),
        };
        script.push_str(&format!("  return \"{fallback}\";\n}}\n"));
        script
    }
}

impl PacTarget {
    fn parse(value: &str) -> Result<Self> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("DIRECT") {
            Ok(Self::Direct)
        } else {
            Ok(Self::Tunnel(normalize_tunnel(value)?))
        }
    }
}

fn normalize_tunnel(value: &str) -> Result<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty()
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
    {
        bail!("invalid PAC tunnel id `{value}`");
    }
    Ok(value)
}

fn normalize_domain(value: &str) -> Result<String> {
    let mut domain = value.trim().to_ascii_lowercase();
    if let Some(stripped) = domain.strip_prefix("*.") {
        domain = stripped.to_owned();
    } else if let Some(stripped) = domain.strip_prefix('.') {
        domain = stripped.to_owned();
    }
    if domain.is_empty()
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
        || !domain.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '.'
        })
    {
        bail!("invalid PAC domain `{value}`");
    }
    Ok(domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[test]
    fn renders_suffix_rules_and_direct_fallback() {
        let config = PacConfig::parse(
            r#"{
                "default": "DIRECT",
                "rules": [
                    {"domain": "*.Example.COM", "tunnel": "T1"},
                    {"domain": "jp.example", "tunnel": "t2"}
                ]
            }"#,
        )
        .unwrap();
        let endpoints = HashMap::from([
            ("t1".to_owned(), endpoint(20_001)),
            ("t2".to_owned(), endpoint(20_002)),
        ]);
        let script = config.render(&endpoints);
        assert!(script.contains("host === \"example.com\""));
        assert!(script.contains("dnsDomainIs(host, \".example.com\")"));
        assert!(script.contains("SOCKS5 127.0.0.1:20001"));
        assert!(script.contains("SOCKS5 127.0.0.1:20002"));
        assert!(script.contains("return \"DIRECT\";"));
    }

    #[test]
    fn fails_closed_for_inactive_tunnel() {
        let config = PacConfig::parse(
            r#"{"default":"t2","rules":[{"domain":"example.com","tunnel":"t1"}]}"#,
        )
        .unwrap();
        let script = config.render(&HashMap::new());
        assert_eq!(script.matches(FAIL_CLOSED_PROXY).count(), 2);
    }

    #[test]
    fn rejects_malformed_domains() {
        assert!(PacConfig::parse(r#"{"rules":[{"domain":"*.","tunnel":"t1"}]}"#).is_err());
        assert!(PacConfig::parse(r#"{"rules":[{"domain":"bad/domain","tunnel":"t1"}]}"#).is_err());
    }
}

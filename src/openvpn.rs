//! OpenVPN configuration normalization.
//!
//! A node-provided `.ovpn` is untrusted input. M1 parses it, allows only a
//! small directive set, rewrites the remote endpoint to the catalog IP, and
//! rejects scripts, plugins, management directives, and unknown options.

use std::fmt::Write;
use std::net::Ipv4Addr;

use anyhow::{Context, Result, bail};

use crate::api;

const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const DEFAULT_CIPHER: &str = "AES-128-CBC";
const DEFAULT_AUTH: &str = "SHA1";
const ALLOWED_CIPHERS: &[&str] = &[
    "AES-128-CBC",
    "AES-256-CBC",
    "AES-128-GCM",
    "AES-256-GCM",
    "CHACHA20-POLY1305",
];
const ALLOWED_AUTHS: &[&str] = &["SHA1", "SHA256", "SHA512"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedConfig {
    pub text: String,
    pub proto: String,
    pub remote_port: u16,
}

#[derive(Debug, Default)]
struct Parsed {
    client: bool,
    proto: Option<String>,
    cipher: Option<String>,
    data_ciphers: Option<String>,
    auth: Option<String>,
    remote_cert_tls: bool,
    ca: Option<String>,
    cert: Option<String>,
    key: Option<String>,
}

/// Normalize a base64 `.ovpn` for a specific catalog node and remote port.
pub fn normalize(raw_b64: &str, node_ip: Ipv4Addr, remote_port: u16) -> Result<NormalizedConfig> {
    if remote_port == 0 {
        bail!("node has no usable remote port");
    }

    let raw = api::decode_config_text(raw_b64).context("decode OpenVPN config")?;
    if raw.len() > MAX_CONFIG_BYTES {
        bail!("OpenVPN config is larger than {MAX_CONFIG_BYTES} bytes");
    }
    let parsed = parse(&raw)?;

    if !parsed.client {
        bail!("OpenVPN config is missing `client`");
    }
    let proto = parsed.proto.context("OpenVPN config is missing `proto`")?;
    if proto != "tcp" && proto != "udp" {
        bail!("unsupported OpenVPN proto `{proto}`");
    }

    let cipher = parsed
        .cipher
        .or_else(|| first_data_cipher(parsed.data_ciphers.as_deref()))
        .unwrap_or_else(|| DEFAULT_CIPHER.to_owned());
    validate_cipher(&cipher)?;

    let data_ciphers = parsed.data_ciphers.unwrap_or_else(|| cipher.clone());
    for value in data_ciphers.split(':') {
        validate_cipher(value)?;
    }

    let auth = parsed.auth.unwrap_or_else(|| DEFAULT_AUTH.to_owned());
    if !ALLOWED_AUTHS.contains(&auth.as_str()) {
        bail!("unsupported OpenVPN auth `{auth}`");
    }

    let ca = parsed.ca.context("OpenVPN config is missing <ca>")?;
    let cert = parsed.cert.context("OpenVPN config is missing <cert>")?;
    let key = parsed.key.context("OpenVPN config is missing <key>")?;

    let mut text = String::new();
    text.push_str("# normalized by vpngate-socks; do not edit\n");
    text.push_str("client\n");
    text.push_str("dev tun0\n");
    writeln!(text, "proto {proto}").expect("write to String");
    writeln!(text, "remote {node_ip} {remote_port}").expect("write to String");
    text.push_str("nobind\n");
    text.push_str("persist-key\n");
    text.push_str("persist-tun\n");
    text.push_str("resolv-retry infinite\n");
    text.push_str("route-nopull\n");
    writeln!(text, "cipher {cipher}").expect("write to String");
    writeln!(text, "data-ciphers {data_ciphers}").expect("write to String");
    writeln!(text, "auth {auth}").expect("write to String");
    if parsed.remote_cert_tls {
        text.push_str("remote-cert-tls server\n");
    }
    text.push_str("verb 3\n\n");

    for block in [ca, cert, key] {
        text.push_str(&block);
        if !block.ends_with('\n') {
            text.push('\n');
        }
        text.push('\n');
    }

    Ok(NormalizedConfig {
        text,
        proto,
        remote_port,
    })
}

fn parse(raw: &str) -> Result<Parsed> {
    let lines: Vec<&str> = raw.lines().collect();
    let mut parsed = Parsed::default();
    let mut index = 0;

    while index < lines.len() {
        let line = lines[index].trim();
        index += 1;

        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with("</") {
            bail!("unexpected closing tag `{line}`");
        }
        if let Some(name) = open_block_name(line) {
            if !matches!(name, "ca" | "cert" | "key") {
                bail!("OpenVPN config block <{name}> is not allowed");
            }

            let closing = format!("</{name}>");
            let mut block = String::new();
            block.push_str(line);
            block.push('\n');
            let mut closed = false;

            while index < lines.len() {
                let content = lines[index];
                index += 1;
                let trimmed = content.trim();
                if trimmed.starts_with('<') && trimmed != closing {
                    bail!("unexpected tag inside <{name}> block");
                }
                block.push_str(content);
                block.push('\n');
                if trimmed == closing {
                    closed = true;
                    break;
                }
            }
            if !closed {
                bail!("unclosed <{name}> block");
            }

            match name {
                "ca" => set_once(&mut parsed.ca, block, "ca")?,
                "cert" => set_once(&mut parsed.cert, block, "cert")?,
                "key" => set_once(&mut parsed.key, block, "key")?,
                _ => unreachable!(),
            }
            continue;
        }
        if line.starts_with('<') {
            bail!("unexpected tag `{line}`");
        }

        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let value = parts.collect::<Vec<_>>().join(" ");

        match key {
            "client" => parsed.client = true,
            "proto" => {
                let proto = value.to_ascii_lowercase();
                if proto != "tcp" && proto != "udp" {
                    bail!("unsupported OpenVPN proto `{value}`");
                }
                parsed.proto = Some(proto);
            }
            "cipher" => parsed.cipher = Some(value),
            "data-ciphers" => parsed.data_ciphers = Some(value),
            "auth" => parsed.auth = Some(value.to_ascii_uppercase()),
            "remote-cert-tls" => {
                if value != "server" {
                    bail!("unsupported remote-cert-tls value `{value}`");
                }
                parsed.remote_cert_tls = true;
            }
            "dev" | "remote" | "nobind" | "persist-key" | "persist-tun" | "resolv-retry"
            | "verb" => {}
            other => bail!("OpenVPN config directive `{other}` is not allowed"),
        }
    }

    Ok(parsed)
}

fn open_block_name(line: &str) -> Option<&str> {
    let name = line.strip_prefix('<')?.strip_suffix('>')?;
    if name.is_empty() || name.starts_with('/') {
        return None;
    }
    Some(name)
}

fn set_once(slot: &mut Option<String>, value: String, name: &str) -> Result<()> {
    if slot.is_some() {
        bail!("duplicate <{name}> block");
    }
    *slot = Some(value);
    Ok(())
}

fn first_data_cipher(value: Option<&str>) -> Option<String> {
    value?
        .split(':')
        .next()
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn validate_cipher(value: &str) -> Result<()> {
    if ALLOWED_CIPHERS.contains(&value) {
        Ok(())
    } else {
        bail!("unsupported OpenVPN cipher `{value}`");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    fn encode(raw: &str) -> String {
        STANDARD.encode(raw.as_bytes())
    }

    fn raw_config(extra: &str) -> String {
        format!(
            "dev tun\nproto tcp\nremote 192.0.2.1 1194\ncipher AES-128-CBC\nauth SHA1\nclient\n<ca>\nCA\n</ca>\n<cert>\nCERT\n</cert>\n<key>\nKEY\n</key>\n{extra}"
        )
    }

    fn normalize_raw(raw: &str) -> Result<NormalizedConfig> {
        normalize(&encode(raw), "203.0.113.7".parse().unwrap(), 443)
    }

    #[test]
    fn rewrites_remote_and_preserves_blocks() {
        let normalized = normalize_raw(&raw_config("")).unwrap();

        assert_eq!(normalized.proto, "tcp");
        assert_eq!(normalized.remote_port, 443);
        assert!(normalized.text.contains("remote 203.0.113.7 443"));
        assert!(!normalized.text.contains("192.0.2.1"));
        assert!(normalized.text.contains("dev tun0"));
        assert!(normalized.text.contains("route-nopull"));
        assert!(normalized.text.contains("<ca>\nCA\n</ca>"));
        assert!(normalized.text.contains("<cert>\nCERT\n</cert>"));
        assert!(normalized.text.contains("<key>\nKEY\n</key>"));
    }

    #[test]
    fn rejects_dangerous_directives() {
        for directive in [
            "plugin /tmp/x.so",
            "up /tmp/x",
            "down /tmp/x",
            "script-security 2",
            "management 127.0.0.1 1",
            "config /tmp/x",
        ] {
            let error = normalize_raw(&raw_config(directive)).unwrap_err();
            let message = error.to_string();
            assert!(message.contains("not allowed"), "{directive}: {message}");
        }
    }

    #[test]
    fn rejects_unknown_blocks() {
        let error = normalize_raw(&raw_config("<tls-auth>\nKEY\n</tls-auth>\n")).unwrap_err();
        assert!(error.to_string().contains("<tls-auth>"));
    }

    #[test]
    fn rejects_unclosed_blocks() {
        let raw = "client\ndev tun\nproto udp\nremote 192.0.2.1 1194\n<ca>\nCA\n";
        let error = normalize_raw(raw).unwrap_err();
        assert!(error.to_string().contains("unclosed <ca>"));
    }

    #[test]
    fn rejects_missing_key() {
        let raw = "client\ndev tun\nproto udp\nremote 192.0.2.1 1194\ncipher AES-128-CBC\n<ca>\nCA\n</ca>\n<cert>\nCERT\n</cert>\n";
        let error = normalize_raw(raw).unwrap_err();
        assert!(error.to_string().contains("missing <key>"));
    }

    #[test]
    fn rejects_bad_cipher_and_auth() {
        let bad_cipher = raw_config("").replace("AES-128-CBC", "BF-CBC");
        assert!(
            normalize_raw(&bad_cipher)
                .unwrap_err()
                .to_string()
                .contains("unsupported OpenVPN cipher")
        );

        let bad_auth = raw_config("").replace("SHA1", "MD5");
        assert!(
            normalize_raw(&bad_auth)
                .unwrap_err()
                .to_string()
                .contains("unsupported OpenVPN auth")
        );
    }

    #[test]
    fn accepts_remote_cert_tls() {
        let normalized = normalize_raw(&raw_config("remote-cert-tls server\n")).unwrap();
        assert!(normalized.text.contains("remote-cert-tls server"));
    }

    #[test]
    fn defaults_missing_cipher() {
        let raw = "client\ndev tun\nproto udp\nremote 192.0.2.1 1194\n<ca>\nCA\n</ca>\n<cert>\nCERT\n</cert>\n<key>\nKEY\n</key>\n";
        let normalized = normalize_raw(raw).unwrap();
        assert!(normalized.text.contains("cipher AES-128-CBC"));
        assert!(normalized.text.contains("data-ciphers AES-128-CBC"));
    }

    #[test]
    fn rejects_zero_port_and_bad_base64() {
        let raw = raw_config("");
        let error = normalize(&encode(&raw), "203.0.113.7".parse().unwrap(), 0).unwrap_err();
        assert!(error.to_string().contains("remote port"));

        let error = normalize("not-base64!", "203.0.113.7".parse().unwrap(), 443).unwrap_err();
        assert!(error.to_string().contains("decode"));
    }
}

//! Linux network namespace, veth, route, and NAT helpers for one tunnel.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub struct NetnsConfig {
    pub slot: u8,
    pub ns: String,
    pub host_veth: String,
    pub host_ip: Ipv4Addr,
    pub ns_ip: Ipv4Addr,
    pub node_ip: Ipv4Addr,
    pub wan: String,
    pub relay_port: u16,
}

impl NetnsConfig {
    pub fn new(
        slot: u8,
        node_ip: Ipv4Addr,
        relay_port: u16,
        wan: impl Into<String>,
    ) -> Result<Self> {
        if !(1..=254).contains(&slot) {
            bail!("slot must be between 1 and 254");
        }
        if relay_port == 0 {
            bail!("relay port must be non-zero");
        }
        Ok(Self {
            slot,
            ns: format!("vg{slot}"),
            host_veth: format!("vg{slot}"),
            host_ip: Ipv4Addr::new(10, 200, slot, 1),
            ns_ip: Ipv4Addr::new(10, 200, slot, 2),
            node_ip,
            wan: wan.into(),
            relay_port,
        })
    }

    pub fn detect(slot: u8, node_ip: Ipv4Addr, relay_port: u16) -> Result<Self> {
        let wan = default_interface()?;
        Self::new(slot, node_ip, relay_port, wan)
    }

    pub fn ns_addr(&self) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(self.ns_ip), 1080)
    }

    pub fn relay_addr(&self) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), self.relay_port)
    }

    pub fn subnet(&self) -> String {
        format!("10.200.{}.0/30", self.slot)
    }
}

pub fn preflight() -> Result<()> {
    let uid = run("id", &["-u"]).context("run id")?;
    if uid.trim() != "0" {
        bail!("tunnel up requires root (CAP_NET_ADMIN + CAP_SYS_ADMIN)");
    }
    if !Path::new("/dev/net/tun").exists() {
        bail!("/dev/net/tun is missing");
    }
    run("openvpn", &["--version"]).context("openvpn is not installed")?;
    run("iptables", &["--version"]).context("iptables is not installed")?;
    run("ip", &["netns", "list"]).context("ip netns failed; need CAP_SYS_ADMIN")?;
    Ok(())
}

pub fn pick_slot(requested: Option<u8>) -> Result<u8> {
    let output = run("ip", &["netns", "list"])?;
    let used: HashSet<String> = output
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(ToOwned::to_owned))
        .collect();

    if let Some(slot) = requested {
        if !(1..=254).contains(&slot) {
            bail!("slot must be between 1 and 254");
        }
        if used.contains(&format!("vg{slot}")) {
            bail!("slot {slot} is already in use");
        }
        return Ok(slot);
    }

    for slot in 1..=254u16 {
        if !used.contains(&format!("vg{slot}")) {
            return Ok(slot as u8);
        }
    }

    bail!("no free tunnel slot (1..=254)")
}

pub fn used_slots() -> Result<HashSet<u8>> {
    let output = run("ip", &["netns", "list"])?;
    Ok(output
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter_map(|name| name.strip_prefix("vg"))
        .filter_map(|slot| slot.parse::<u8>().ok())
        .filter(|slot| (1..=254).contains(slot))
        .collect())
}

pub fn check_relay_port(port: u16) -> Result<()> {
    if port == 0 {
        bail!("relay port must be non-zero");
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("relay port 127.0.0.1:{port} is in use"))?;
    drop(listener);
    Ok(())
}

impl NetnsConfig {
    pub fn setup(&self) -> Result<()> {
        let ns = self.ns.as_str();
        let host_veth = self.host_veth.as_str();
        let wan = self.wan.as_str();
        let host_prefix = format!("{}/30", self.host_ip);
        let ns_prefix = format!("{}/30", self.ns_ip);
        let node_route = format!("{}/32", self.node_ip);
        let host_ip = self.host_ip.to_string();
        let subnet = self.subnet();

        run("ip", &["netns", "add", ns])?;
        run(
            "ip",
            &[
                "link", "add", host_veth, "type", "veth", "peer", "name", "eth0", "netns", ns,
            ],
        )?;
        run(
            "ip",
            &["addr", "add", host_prefix.as_str(), "dev", host_veth],
        )?;
        run("ip", &["link", "set", host_veth, "up"])?;
        run(
            "ip",
            &["netns", "exec", ns, "ip", "link", "set", "lo", "up"],
        )?;
        run(
            "ip",
            &[
                "netns",
                "exec",
                ns,
                "ip",
                "addr",
                "add",
                ns_prefix.as_str(),
                "dev",
                "eth0",
            ],
        )?;
        run(
            "ip",
            &["netns", "exec", ns, "ip", "link", "set", "eth0", "up"],
        )?;
        run(
            "ip",
            &[
                "netns",
                "exec",
                ns,
                "ip",
                "route",
                "add",
                node_route.as_str(),
                "via",
                host_ip.as_str(),
            ],
        )?;
        run_ignore(
            "ip",
            &[
                "netns",
                "exec",
                ns,
                "sysctl",
                "-w",
                "net.ipv6.conf.all.disable_ipv6=1",
            ],
        );

        let forward = run("sysctl", &["-n", "net.ipv4.ip_forward"])?;
        if forward.trim() != "1" {
            run("sysctl", &["-w", "net.ipv4.ip_forward=1"])?;
        }

        ensure_rule(
            &[
                "-t",
                "nat",
                "-C",
                "POSTROUTING",
                "-s",
                subnet.as_str(),
                "-o",
                wan,
                "-j",
                "MASQUERADE",
            ],
            &[
                "-t",
                "nat",
                "-A",
                "POSTROUTING",
                "-s",
                subnet.as_str(),
                "-o",
                wan,
                "-j",
                "MASQUERADE",
            ],
        )?;
        ensure_rule(
            &["-C", "FORWARD", "-i", host_veth, "-o", wan, "-j", "ACCEPT"],
            &[
                "-I", "FORWARD", "1", "-i", host_veth, "-o", wan, "-j", "ACCEPT",
            ],
        )?;
        ensure_rule(
            &[
                "-C",
                "FORWARD",
                "-i",
                wan,
                "-o",
                host_veth,
                "-m",
                "conntrack",
                "--ctstate",
                "RELATED,ESTABLISHED",
                "-j",
                "ACCEPT",
            ],
            &[
                "-I",
                "FORWARD",
                "1",
                "-i",
                wan,
                "-o",
                host_veth,
                "-m",
                "conntrack",
                "--ctstate",
                "RELATED,ESTABLISHED",
                "-j",
                "ACCEPT",
            ],
        )?;
        ensure_rule(
            &["-C", "INPUT", "-i", host_veth, "-j", "ACCEPT"],
            &["-I", "INPUT", "1", "-i", host_veth, "-j", "ACCEPT"],
        )?;
        ensure_rule(
            &["-C", "OUTPUT", "-o", host_veth, "-j", "ACCEPT"],
            &["-I", "OUTPUT", "1", "-o", host_veth, "-j", "ACCEPT"],
        )?;
        Ok(())
    }

    pub fn add_default_route(&self) -> Result<()> {
        let ns = self.ns.as_str();
        run(
            "ip",
            &[
                "netns", "exec", ns, "ip", "route", "add", "default", "dev", "tun0",
            ],
        )?;

        let routes = run(
            "ip",
            &["netns", "exec", ns, "ip", "route", "show", "default"],
        )?;
        for line in routes.lines() {
            let mut parts = line.split_whitespace();
            while let Some(part) = parts.next() {
                if part == "dev" && parts.next() == Some("eth0") {
                    bail!("leak: namespace has a default route via eth0");
                }
            }
        }
        Ok(())
    }

    pub fn cleanup(&self) {
        let host_veth = self.host_veth.as_str();
        let wan = self.wan.as_str();
        let subnet = self.subnet();

        del_rule(&["-D", "OUTPUT", "-o", host_veth, "-j", "ACCEPT"]);
        del_rule(&["-D", "INPUT", "-i", host_veth, "-j", "ACCEPT"]);
        del_rule(&[
            "-D",
            "FORWARD",
            "-i",
            wan,
            "-o",
            host_veth,
            "-m",
            "conntrack",
            "--ctstate",
            "RELATED,ESTABLISHED",
            "-j",
            "ACCEPT",
        ]);
        del_rule(&["-D", "FORWARD", "-i", host_veth, "-o", wan, "-j", "ACCEPT"]);
        del_rule(&[
            "-t",
            "nat",
            "-D",
            "POSTROUTING",
            "-s",
            subnet.as_str(),
            "-o",
            wan,
            "-j",
            "MASQUERADE",
        ]);

        run_ignore("ip", &["link", "del", host_veth]);
        run_ignore("ip", &["netns", "del", self.ns.as_str()]);
    }
}

fn ensure_rule(check: &[&str], add: &[&str]) -> Result<()> {
    if iptables(check).is_err() {
        iptables(add).with_context(|| format!("add iptables rule: {}", add.join(" ")))?;
    }
    Ok(())
}

fn iptables(args: &[&str]) -> Result<String> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.push("-w");
    full.push("5");
    full.extend_from_slice(args);
    run("iptables", &full)
}

fn del_rule(args: &[&str]) {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.push("-w");
    full.push("5");
    full.extend_from_slice(args);
    run_ignore("iptables", &full);
}

fn default_interface() -> Result<String> {
    let output = run("ip", &["-4", "route", "show", "default"])?;
    parse_default_interface(&output).with_context(|| format!("no IPv4 default route in `{output}`"))
}

fn parse_default_interface(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        while let Some(part) = parts.next() {
            if part == "dev" {
                return parts.next().map(ToOwned::to_owned);
            }
        }
        None
    })
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("run {program} {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_ignore(program: &str, args: &[&str]) {
    let _ = Command::new(program).args(args).output();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> NetnsConfig {
        NetnsConfig::new(7, "203.0.113.9".parse().unwrap(), 20007, "eth0").unwrap()
    }

    #[test]
    fn plans_addresses() {
        let config = config();
        assert_eq!(config.ns, "vg7");
        assert_eq!(config.host_ip, Ipv4Addr::new(10, 200, 7, 1));
        assert_eq!(config.ns_ip, Ipv4Addr::new(10, 200, 7, 2));
        assert_eq!(config.subnet(), "10.200.7.0/30");
        assert_eq!(config.ns_addr(), "10.200.7.2:1080".parse().unwrap());
        assert_eq!(config.relay_addr(), "127.0.0.1:20007".parse().unwrap());
    }

    #[test]
    fn rejects_bad_slots_and_ports() {
        assert!(NetnsConfig::new(0, "203.0.113.9".parse().unwrap(), 20007, "eth0").is_err());
        assert!(NetnsConfig::new(255, "203.0.113.9".parse().unwrap(), 20007, "eth0").is_err());
        assert!(NetnsConfig::new(1, "203.0.113.9".parse().unwrap(), 0, "eth0").is_err());
    }

    #[test]
    fn parses_default_route() {
        assert_eq!(
            parse_default_interface("default via 192.0.2.1 dev eth0 proto dhcp src 192.0.2.2"),
            Some("eth0".to_owned())
        );
        assert_eq!(parse_default_interface("unreachable"), None);
    }
}

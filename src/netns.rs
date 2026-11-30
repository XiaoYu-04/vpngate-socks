//! Linux network namespace, veth, route, and NAT helpers for one tunnel.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub struct Instance {
    name: String,
    run_root: PathBuf,
    slot_base: u8,
    slot_count: u8,
}

impl Instance {
    pub fn new(name: &str, slot_base: u8, max_tunnels: usize) -> Result<Self> {
        if name.is_empty()
            || name.len() > 32
            || !name.chars().all(|character| {
                character.is_ascii_alphanumeric() || character == '_' || character == '-'
            })
        {
            bail!("instance name must be 1..32 chars of ASCII letters, digits, '-' or '_'");
        }
        if !(1..=254).contains(&max_tunnels) {
            bail!("max_tunnels must be between 1 and 254");
        }
        if slot_base == 0 || usize::from(slot_base) + max_tunnels - 1 > 254 {
            bail!("slot range must be within 1..=254");
        }
        let run_root = if name == "default" {
            PathBuf::from("/run/vpngate-socks")
        } else {
            PathBuf::from("/run/vpngate-socks")
                .join("instances")
                .join(name)
        };
        Ok(Self {
            name: name.to_owned(),
            run_root,
            slot_base,
            slot_count: u8::try_from(max_tunnels).unwrap_or(8),
        })
    }

    pub fn run_root(&self) -> &Path {
        &self.run_root
    }

    pub fn slot_base(&self) -> u8 {
        self.slot_base
    }

    pub fn slot_end(&self) -> u8 {
        self.slot_base.saturating_add(self.slot_count - 1)
    }

    pub fn contains_slot(&self, slot: u8) -> bool {
        (self.slot_base..=self.slot_end()).contains(&slot)
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Default for Instance {
    fn default() -> Self {
        Self {
            name: "default".to_owned(),
            run_root: PathBuf::from("/run/vpngate-socks"),
            slot_base: 1,
            slot_count: 8,
        }
    }
}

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

pub fn reconcile_stale(instance: &Instance) -> Result<usize> {
    let mut slots = HashSet::new();

    if let Ok(output) = run("ip", &["netns", "list"]) {
        for line in output.lines() {
            if let Some(slot) = line.split_whitespace().next().and_then(parse_slot_name) {
                if instance.contains_slot(slot) {
                    slots.insert(slot);
                }
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir(instance.run_root().join("t")) {
        for entry in entries.flatten() {
            if let Some(slot) = parse_slot_name(&entry.file_name().to_string_lossy()) {
                if instance.contains_slot(slot) {
                    slots.insert(slot);
                }
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
            if let Some(slot) = slot_from_cmdline_in(&cmdline, instance.run_root()) {
                if instance.contains_slot(slot) {
                    slots.insert(slot);
                    let _ = pid;
                }
            }
        }
    }

    for slot in &slots {
        kill_slot_processes(*slot, instance);
    }

    let wan = default_interface().ok();
    for slot in &slots {
        if let Some(wan) = &wan {
            if let Ok(config) = NetnsConfig::new(
                *slot,
                Ipv4Addr::UNSPECIFIED,
                20_000 + u16::from(*slot),
                wan.clone(),
            ) {
                config.cleanup();
            }
        } else {
            run_ignore("ip", &["link", "del", &format!("vg{slot}")]);
            run_ignore("ip", &["netns", "del", &format!("vg{slot}")]);
        }
        let _ = std::fs::remove_dir_all(instance.run_root().join("t").join(slot.to_string()));
    }

    Ok(slots.len())
}

fn kill_slot_processes(slot: u8, instance: &Instance) {
    let mut pids = HashSet::new();
    if let Ok(output) = run("ip", &["netns", "pids", &format!("vg{slot}")]) {
        for line in output.lines() {
            if let Ok(pid) = line.trim().parse::<u32>() {
                pids.insert(pid);
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
            if slot_from_cmdline_in(&cmdline, instance.run_root()) == Some(slot) {
                pids.insert(pid);
            }
        }
    }

    for pid in &pids {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    std::thread::sleep(Duration::from_millis(500));
    for pid in &pids {
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn parse_slot_name(name: &str) -> Option<u8> {
    name.strip_prefix("vg")
        .and_then(|slot| slot.parse::<u8>().ok())
        .filter(|slot| (1..=254).contains(slot))
}

#[cfg(test)]
fn slot_from_cmdline(cmdline: &str) -> Option<u8> {
    slot_from_cmdline_in(cmdline, Path::new("/run/vpngate-socks"))
}

fn slot_from_cmdline_in(cmdline: &str, run_root: &Path) -> Option<u8> {
    let marker = format!("{}/t/", run_root.display());
    let rest = &cmdline[cmdline.find(&marker)? + marker.len()..];
    let digits: String = rest
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    digits
        .parse::<u8>()
        .ok()
        .filter(|slot| (1..=254).contains(slot))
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
    fn parses_slot_names_and_cmdlines() {
        assert_eq!(parse_slot_name("vg12"), Some(12));
        assert_eq!(parse_slot_name("vg0"), None);
        assert_eq!(parse_slot_name("vg255"), None);
        assert_eq!(parse_slot_name("other"), None);
        assert_eq!(
            slot_from_cmdline("openvpn --config /run/vpngate-socks/t/7/client.ovpn"),
            Some(7)
        );
        assert_eq!(slot_from_cmdline("vpngate-socks serve"), None);
    }

    #[test]
    fn scopes_instance_slots_and_paths() {
        let instance = Instance::new("second", 9, 2).unwrap();
        assert_eq!(
            instance.run_root(),
            Path::new("/run/vpngate-socks/instances/second")
        );
        assert!(instance.contains_slot(9));
        assert!(instance.contains_slot(10));
        assert!(!instance.contains_slot(1));
        assert!(!instance.contains_slot(11));
        assert_eq!(
            slot_from_cmdline_in(
                "openvpn --config /run/vpngate-socks/instances/second/t/10/client.ovpn",
                instance.run_root()
            ),
            Some(10)
        );
        assert_eq!(
            slot_from_cmdline_in(
                "openvpn --config /run/vpngate-socks/t/10/client.ovpn",
                instance.run_root()
            ),
            None
        );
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

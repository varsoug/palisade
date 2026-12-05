//! Live details of an established tunnel, read from the OS rather than from
//! backend output, so they are the same for openconnect and gpclient:
//! routes (split or full tunnel), DNS, MTU, the local path to the gateway
//! and traffic counters.

use std::net::Ipv4Addr;

use serde::Deserialize;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct NetInfo {
    pub interface: String,
    pub ip: String,
    pub prefix: u8,
    pub mtu: u32,
    /// Every IPv4 route on the tunnel interface, as `a.b.c.d/len`.
    pub routes: Vec<String>,
    pub dns: Vec<String>,
    pub dns_suffix: String,
    /// Source address and interface used to reach the gateway.
    pub local_ip: String,
    pub local_interface: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// IPv4 subnets of the other adapters (Wi-Fi, WSL, Docker, ...).
    pub other_subnets: Vec<LocalSubnet>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct LocalSubnet {
    pub interface: String,
    /// The adapter's address with its prefix, `a.b.c.d/len`.
    pub cidr: String,
}

impl NetInfo {
    /// Everything goes through the tunnel: a default route, or the
    /// 0.0.0.0/1 + 128.0.0.0/1 pair that overrides the physical one.
    pub fn full_tunnel(&self) -> bool {
        let has = |r: &str| self.routes.iter().any(|x| x == r);
        has("0.0.0.0/0") || (has("0.0.0.0/1") && has("128.0.0.0/1"))
    }

    /// Routes pushed by the gateway: the interface's own address, subnet,
    /// broadcast and multicast entries are left out.
    pub fn vpn_routes(&self) -> Vec<&str> {
        let own = parse_v4(&self.ip);
        let own_mask = mask(self.prefix);
        self.routes
            .iter()
            .map(String::as_str)
            .filter(|r| {
                let Some((addr, len)) = parse_cidr(r) else {
                    return false;
                };
                if addr >> 28 == 0xE || addr == u32::MAX {
                    return false;
                }
                // Only the on-link entries Windows/Linux add for the
                // interface itself; pushed routes inside its subnet stay.
                match own {
                    Some(ip) if len == 32 => addr != ip && addr != ip | !own_mask,
                    Some(ip) if len == self.prefix => addr & own_mask != ip & own_mask,
                    _ => true,
                }
            })
            .collect()
    }
}

impl NetInfo {
    /// VPN routes that overlap another adapter's subnet, as
    /// `(route, subnet)`. The more specific route wins, so either the VPN
    /// or the local network becomes partly unreachable.
    pub fn subnet_conflicts(&self) -> Vec<(&str, &LocalSubnet)> {
        if self.full_tunnel() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for route in self.vpn_routes() {
            let Some((addr, len)) = parse_cidr(route) else {
                continue;
            };
            for local in &self.other_subnets {
                let Some((ip, plen)) = parse_cidr(&local.cidr) else {
                    continue;
                };
                let m = mask(len.min(plen));
                if addr & m == ip & m {
                    out.push((route, local));
                }
            }
        }
        out
    }

    /// A WSL virtual adapter is present.
    pub fn has_wsl(&self) -> bool {
        self.other_subnets
            .iter()
            .any(|s| s.interface.contains("WSL"))
    }
}

fn parse_v4(s: &str) -> Option<u32> {
    s.parse::<Ipv4Addr>().ok().map(u32::from)
}

fn parse_cidr(s: &str) -> Option<(u32, u8)> {
    let (addr, len) = s.split_once('/')?;
    Some((parse_v4(addr)?, len.parse().ok().filter(|l| *l <= 32)?))
}

fn mask(prefix: u8) -> u32 {
    match prefix {
        0 => 0,
        p => u32::MAX << (32 - u32::from(p.min(32))),
    }
}

/// Look up the tunnel interface by `tunnel_ip` (empty for gpclient, which
/// does not print it: the first Wintun/TAP/tun adapter is used) and the local
/// path to `gateway_ip` (may be empty). Blocking, a few hundred ms on
/// Windows: call it off the UI thread.
pub fn probe(tunnel_ip: &str, gateway_ip: &str) -> Option<NetInfo> {
    // Dual-stack tunnels report "10.1.2.3 + 2001:db8::1".
    let tunnel_ip = tunnel_ip.split(" + ").next().unwrap_or("").trim();
    probe_os(tunnel_ip, gateway_ip)
}

#[cfg(windows)]
const PS_PROBE: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$a = $null
if ($env:RUSTYCONNECT_TUNNEL_IP) {
  $a = Get-NetIPAddress -AddressFamily IPv4 -IPAddress $env:RUSTYCONNECT_TUNNEL_IP | Select-Object -First 1
}
if (-not $a) {
  $ad = Get-NetAdapter | Where-Object { $_.Status -eq 'Up' -and $_.InterfaceDescription -match 'Wintun|TAP-Windows|OpenConnect' } | Select-Object -First 1
  if ($ad) { $a = Get-NetIPAddress -AddressFamily IPv4 -InterfaceIndex $ad.ifIndex | Select-Object -First 1 }
}
if (-not $a) { exit }
$i = $a.InterfaceIndex
$st = Get-NetAdapterStatistics -Name $a.InterfaceAlias
$o = [ordered]@{
  interface = [string]$a.InterfaceAlias
  ip = [string]$a.IPAddress
  prefix = [int]$a.PrefixLength
  mtu = [int](Get-NetIPInterface -InterfaceIndex $i -AddressFamily IPv4).NlMtu
  routes = @(Get-NetRoute -InterfaceIndex $i -AddressFamily IPv4 | ForEach-Object { [string]$_.DestinationPrefix })
  dns = @((Get-DnsClientServerAddress -InterfaceIndex $i -AddressFamily IPv4).ServerAddresses | Where-Object { $_ })
  dns_suffix = [string](Get-DnsClient -InterfaceIndex $i).ConnectionSpecificSuffix
  local_ip = ''
  local_interface = ''
  rx_bytes = [uint64]$st.ReceivedBytes
  tx_bytes = [uint64]$st.SentBytes
  other_subnets = @(Get-NetIPAddress -AddressFamily IPv4 | Where-Object {
      $_.InterfaceIndex -ne $i -and $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*'
    } | ForEach-Object { [ordered]@{ interface = [string]$_.InterfaceAlias; cidr = "$($_.IPAddress)/$($_.PrefixLength)" } })
}
if ($env:RUSTYCONNECT_GATEWAY_IP) {
  $r = Find-NetRoute -RemoteIPAddress $env:RUSTYCONNECT_GATEWAY_IP | Where-Object { $_.IPAddress } | Select-Object -First 1
  if ($r) { $o.local_ip = [string]$r.IPAddress; $o.local_interface = [string]$r.InterfaceAlias }
}
$o | ConvertTo-Json -Compress -Depth 4
"#;

#[cfg(windows)]
fn probe_os(tunnel_ip: &str, gateway_ip: &str) -> Option<NetInfo> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // Full path: RustyConnect runs elevated.
    let ps = std::path::PathBuf::from(
        std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()),
    )
    .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let out = std::process::Command::new(ps)
        .args(["-NoProfile", "-NonInteractive", "-Command", PS_PROBE])
        // Passed as env vars, never spliced into the script text.
        .env("RUSTYCONNECT_TUNNEL_IP", tunnel_ip)
        .env("RUSTYCONNECT_GATEWAY_IP", gateway_ip)
        .stdin(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let info: NetInfo = serde_json::from_slice(out.stdout.trim_ascii()).ok()?;
    (!info.interface.is_empty()).then_some(info)
}

#[cfg(not(windows))]
fn probe_os(tunnel_ip: &str, gateway_ip: &str) -> Option<NetInfo> {
    use serde_json::Value;
    let ip_json = |args: &[&str]| -> Option<Value> {
        let out = std::process::Command::new("ip").args(args).output().ok()?;
        serde_json::from_slice(&out.stdout).ok()
    };
    let addrs = ip_json(&["-j", "-4", "addr", "show"])?;
    let ifc = addrs.as_array()?.iter().find(|i| {
        let name = i["ifname"].as_str().unwrap_or("");
        if tunnel_ip.is_empty() {
            name.starts_with("tun") || name.starts_with("gpd")
        } else {
            i["addr_info"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x["local"] == tunnel_ip))
        }
    })?;
    let name = ifc["ifname"].as_str()?.to_string();
    let addr = &ifc["addr_info"][0];
    let mut info = NetInfo {
        interface: name.clone(),
        ip: addr["local"].as_str().unwrap_or("").into(),
        prefix: addr["prefixlen"].as_u64().unwrap_or(0) as u8,
        mtu: ifc["mtu"].as_u64().unwrap_or(0) as u32,
        ..NetInfo::default()
    };
    if let Some(Value::Array(routes)) = ip_json(&["-j", "-4", "route", "show", "dev", &name]) {
        info.routes = routes
            .iter()
            .filter_map(|r| r["dst"].as_str())
            .map(|d| match d {
                "default" => "0.0.0.0/0".to_string(),
                d if d.contains('/') => d.to_string(),
                d => format!("{d}/32"),
            })
            .collect();
    }
    if !gateway_ip.is_empty() {
        if let Some(r) = ip_json(&["-j", "route", "get", gateway_ip]) {
            info.local_ip = r[0]["prefsrc"].as_str().unwrap_or("").into();
            info.local_interface = r[0]["dev"].as_str().unwrap_or("").into();
        }
    }
    let stat = |f: &str| {
        std::fs::read_to_string(format!("/sys/class/net/{name}/statistics/{f}"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    };
    info.other_subnets = addrs
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["ifname"] != name.as_str() && i["ifname"] != "lo")
        .flat_map(|i| {
            let ifname = i["ifname"].as_str().unwrap_or("").to_string();
            i["addr_info"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(move |a| {
                    Some(LocalSubnet {
                        interface: ifname.clone(),
                        cidr: format!("{}/{}", a["local"].as_str()?, a["prefixlen"].as_u64()?),
                    })
                })
        })
        .collect();
    info.rx_bytes = stat("rx_bytes");
    info.tx_bytes = stat("tx_bytes");
    Some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(routes: &[&str]) -> NetInfo {
        NetInfo {
            ip: "172.16.24.203".into(),
            prefix: 24,
            routes: routes.iter().map(|r| r.to_string()).collect(),
            ..NetInfo::default()
        }
    }

    #[test]
    fn split_tunnel_routes_skip_own_subnet_and_multicast() {
        let n = net(&[
            "10.0.0.0/8",
            "10.50.11.5/32",
            "172.16.24.0/24",
            "172.16.24.203/32",
            "172.16.24.255/32",
            "224.0.0.0/4",
            "255.255.255.255/32",
        ]);
        assert!(!n.full_tunnel());
        assert_eq!(n.vpn_routes(), ["10.0.0.0/8", "10.50.11.5/32"]);
        let inside = net(&["172.16.24.0/24", "172.16.24.128/25"]);
        assert_eq!(inside.vpn_routes(), ["172.16.24.128/25"]);
    }

    #[test]
    fn subnet_conflicts_and_wsl() {
        let mut n = net(&["10.0.0.0/8", "10.50.11.5/32"]);
        n.other_subnets = vec![
            LocalSubnet {
                interface: "vEthernet (WSL)".into(),
                cidr: "172.19.0.1/20".into(),
            },
            LocalSubnet {
                interface: "Docker".into(),
                cidr: "10.50.0.1/16".into(),
            },
        ];
        let c = n.subnet_conflicts();
        assert_eq!(c.len(), 2);
        assert!(c.iter().all(|(_, s)| s.interface == "Docker"));
        assert!(n.has_wsl());
    }

    #[test]
    fn full_tunnel_detection() {
        assert!(net(&["0.0.0.0/0"]).full_tunnel());
        assert!(net(&["0.0.0.0/1", "128.0.0.0/1"]).full_tunnel());
        assert!(!net(&["0.0.0.0/1"]).full_tunnel());
    }

    #[test]
    fn powershell_json_parses() {
        let j = r#"{"interface":"OpenConnect","ip":"172.16.24.203","prefix":32,"mtu":1400,
            "routes":["10.0.0.0/8"],"dns":["10.0.0.1"],"dns_suffix":"etsp.ru",
            "local_ip":"192.168.3.27","local_interface":"Wi-Fi","rx_bytes":1,"tx_bytes":2}"#;
        let n: NetInfo = serde_json::from_str(j).unwrap();
        assert_eq!(n.mtu, 1400);
        assert_eq!(n.vpn_routes(), ["10.0.0.0/8"]);
    }
}

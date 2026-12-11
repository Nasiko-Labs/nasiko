//! `MCP_PRIVATE_NETWORKS`: the private address ranges, each with one port, that an operator lets
//! the MCP gateway reach.
//!
//! The gateway refuses every private, loopback and link-local address by default, so an MCP
//! server on the operator's own network can't be registered. This list opens exactly the ranges
//! and ports named, and nothing else:
//!
//! ```text
//! MCP_PRIVATE_NETWORKS=10.20.0.0/16:8000,10.30.1.5:443,[fd12:3456::/48]:443
//! ```
//!
//! Each entry is an IPv4 or IPv6 range (a bare address is a single host) and the one port it
//! opens; a range needed on two ports is written twice. Hostnames are not entries: a hostname is
//! reachable when it resolves into a listed range. Unset or blank is an empty list, which keeps
//! the gateway public-only.
//!
//! An entry that overlaps a range in [`ALWAYS_DENIED`] fails startup (`0.0.0.0/0`, `127.0.0.0/8`,
//! `169.254.0.0/16`, ...), since no MCP server belongs there. The single cloud-metadata hosts in
//! that list are the exception: a range that merely contains one (`100.64.0.0/10` holds Alibaba's
//! `100.100.100.200`) is accepted, and the gateway still refuses that one address.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// An IPv4 or IPv6 address range in CIDR form: the network address and its prefix length.
/// The network address has no host bits set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IpRange {
    network: IpAddr,
    prefix_len: u8,
}

impl IpRange {
    /// An IPv4 range. For constants; the caller guarantees no host bits are set.
    pub const fn v4(octets: [u8; 4], prefix_len: u8) -> Self {
        let [a, b, c, d] = octets;
        Self {
            network: IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
            prefix_len,
        }
    }

    /// An IPv6 range. For constants; the caller guarantees no host bits are set.
    pub const fn v6(segments: [u16; 8], prefix_len: u8) -> Self {
        let [a, b, c, d, e, f, g, h] = segments;
        Self {
            network: IpAddr::V6(Ipv6Addr::new(a, b, c, d, e, f, g, h)),
            prefix_len,
        }
    }

    /// The range holding only `ip`.
    pub fn host(ip: IpAddr) -> Self {
        Self {
            network: ip,
            prefix_len: max_prefix_len(ip),
        }
    }

    /// Parse `10.0.0.0/8`, `fd12::/48`, or a bare address (a single host).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let (addr, prefix) = match raw.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (raw, None),
        };
        let network: IpAddr = addr.parse().map_err(|_| {
            format!(
                "{addr:?} is not an IP address (hostnames are not supported; list the range it \
                 resolves to)"
            )
        })?;
        let max = max_prefix_len(network);
        let prefix_len =
            match prefix {
                None => max,
                Some(p) => p.parse::<u8>().ok().filter(|p| *p <= max).ok_or_else(|| {
                    format!("prefix length {p:?} must be a number from 0 to {max}")
                })?,
            };
        let range = Self {
            network,
            prefix_len,
        };
        let start = range.masked(network);
        if start != network {
            return Err(format!(
                "{raw} has host bits set; the range starting there is {}",
                Self {
                    network: start,
                    prefix_len
                }
            ));
        }
        Ok(range)
    }

    pub fn network(&self) -> IpAddr {
        self.network
    }

    pub fn prefix_len(&self) -> u8 {
        self.prefix_len
    }

    /// Whether the range is one address (`/32`, `/128`).
    pub fn is_single_host(&self) -> bool {
        self.prefix_len == max_prefix_len(self.network)
    }

    /// Whether `ip` is in the range. An address of the other family never is: callers unwrap
    /// IPv4-mapped IPv6 addresses (`::ffff:10.0.0.1`) first.
    pub fn contains(&self, ip: IpAddr) -> bool {
        same_family(self.network, ip) && self.masked(ip) == self.network
    }

    /// Whether the two ranges share any address.
    pub fn overlaps(&self, other: &IpRange) -> bool {
        if !same_family(self.network, other.network) {
            return false;
        }
        let shorter = if self.prefix_len <= other.prefix_len {
            self
        } else {
            other
        };
        shorter.masked(self.network) == shorter.masked(other.network)
    }

    /// `ip` with every bit past this range's prefix cleared.
    fn masked(&self, ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V4(v4) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix_len))
                    .unwrap_or(0);
                IpAddr::V4(Ipv4Addr::from(u32::from(v4) & mask))
            }
            IpAddr::V6(v6) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix_len))
                    .unwrap_or(0);
                IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask))
            }
        }
    }
}

impl fmt::Display for IpRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix_len)
    }
}

fn max_prefix_len(ip: IpAddr) -> u8 {
    match ip {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

fn same_family(a: IpAddr, b: IpAddr) -> bool {
    a.is_ipv4() == b.is_ipv4()
}

/// Addresses the gateway never reaches, whatever `MCP_PRIVATE_NETWORKS` says: the host itself,
/// link-local (where every cloud's metadata server lives), the cloud metadata hosts outside it,
/// unspecified, multicast and reserved space. The gateway's public-only check refuses every one
/// of them too, so this list only ever narrows what an allowlist opens.
pub const ALWAYS_DENIED: [IpRange; 12] = [
    // "This network": Linux connects 0.x to the host itself.
    IpRange::v4([0, 0, 0, 0], 8),
    IpRange::v4([127, 0, 0, 0], 8),
    // Link-local: the AWS, GCP, Azure and OCI metadata servers.
    IpRange::v4([169, 254, 0, 0], 16),
    // Alibaba Cloud metadata.
    IpRange::v4([100, 100, 100, 200], 32),
    IpRange::v4([224, 0, 0, 0], 4),
    // Reserved, including the broadcast address.
    IpRange::v4([240, 0, 0, 0], 4),
    IpRange::v6([0, 0, 0, 0, 0, 0, 0, 0], 128),
    IpRange::v6([0, 0, 0, 0, 0, 0, 0, 1], 128),
    IpRange::v6([0xfe80, 0, 0, 0, 0, 0, 0, 0], 10),
    IpRange::v6([0xff00, 0, 0, 0, 0, 0, 0, 0], 8),
    // AWS metadata over IPv6.
    IpRange::v6([0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254], 128),
    // GCP metadata over IPv6.
    IpRange::v6([0xfd20, 0x00ce, 0, 0, 0, 0, 0, 0x0254], 128),
];

/// IPv6 forms of IPv4 addresses. The gateway reads an IPv4-mapped address as the IPv4 address it
/// carries and never treats a NAT64 address as private, so an entry here would never match; the
/// IPv4 range is written instead.
const IPV4_IN_IPV6: [IpRange; 2] = [
    IpRange::v6([0, 0, 0, 0, 0, 0xffff, 0, 0], 96),
    IpRange::v6([0x64, 0xff9b, 0, 0, 0, 0, 0, 0], 96),
];

/// One `MCP_PRIVATE_NETWORKS` entry: a range and the one port it opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PrivateNetwork {
    pub range: IpRange,
    pub port: u16,
}

impl PrivateNetwork {
    /// Whether this entry opens `ip` on `port`.
    pub fn allows(&self, ip: IpAddr, port: u16) -> bool {
        self.port == port && self.range.contains(ip)
    }
}

impl fmt::Display for PrivateNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.range.network {
            IpAddr::V4(_) => write!(f, "{}:{}", self.range, self.port),
            IpAddr::V6(_) => write!(f, "[{}]:{}", self.range, self.port),
        }
    }
}

/// `MCP_PRIVATE_NETWORKS` as read from `raw`: empty when unset or blank. Fails on the first
/// entry that is malformed, repeated, or overlaps [`ALWAYS_DENIED`], naming it.
pub fn parse_private_networks(raw: Option<&str>) -> Result<Vec<PrivateNetwork>, String> {
    let mut networks: Vec<PrivateNetwork> = Vec::new();
    for entry in raw.unwrap_or_default().split(',').map(str::trim) {
        if entry.is_empty() {
            continue;
        }
        let network =
            parse_entry(entry).map_err(|e| format!("MCP_PRIVATE_NETWORKS entry {entry:?}: {e}"))?;
        if networks.contains(&network) {
            return Err(format!(
                "MCP_PRIVATE_NETWORKS lists {network} more than once"
            ));
        }
        networks.push(network);
    }
    Ok(networks)
}

fn parse_entry(entry: &str) -> Result<PrivateNetwork, String> {
    let (range, port) = split_port(entry)?;
    let range = IpRange::parse(range)?;
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| format!("port {port:?} must be a number from 1 to 65535"))?;
    if let Some(form) = IPV4_IN_IPV6.iter().find(|f| f.overlaps(&range)) {
        return Err(format!(
            "{range} is in {form}, the IPv6 form of IPv4 addresses; list the IPv4 range instead"
        ));
    }
    if let Some(denied) = ALWAYS_DENIED
        .iter()
        .find(|d| !d.is_single_host() && d.overlaps(&range))
    {
        return Err(format!(
            "{range} overlaps {denied}, which the gateway never reaches (loopback, link-local, \
             cloud metadata, multicast or reserved addresses)"
        ));
    }
    if let Some(host) = ALWAYS_DENIED
        .iter()
        .find(|d| d.is_single_host() && d.overlaps(&range))
        && range.is_single_host()
    {
        return Err(format!(
            "{range} is {}, which the gateway never reaches (cloud metadata)",
            host.network()
        ));
    }
    Ok(PrivateNetwork { range, port })
}

/// Split `10.0.0.0/8:8000` or `[fd12::/48]:443` into the range and the port.
fn split_port(entry: &str) -> Result<(&str, &str), String> {
    const NEEDS_PORT: &str =
        "needs a port: write RANGE:PORT, e.g. 10.20.0.0/16:8000 or [fd12::/48]:443";
    if let Some(rest) = entry.strip_prefix('[') {
        let (range, after) = rest
            .split_once(']')
            .ok_or("an IPv6 range opened with '[' needs a closing ']'")?;
        let port = after.strip_prefix(':').ok_or(NEEDS_PORT)?;
        return Ok((range, port));
    }
    let (range, port) = entry.rsplit_once(':').ok_or(NEEDS_PORT)?;
    if range.contains(':') {
        return Err("put an IPv6 range in brackets: [fd12::/48]:443".to_owned());
    }
    Ok((range, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn parse_one(entry: &str) -> Result<PrivateNetwork, String> {
        parse_private_networks(Some(entry)).map(|mut v| v.remove(0))
    }

    #[test]
    fn unset_or_blank_is_empty() {
        assert_eq!(parse_private_networks(None), Ok(vec![]));
        assert_eq!(parse_private_networks(Some("")), Ok(vec![]));
        assert_eq!(parse_private_networks(Some("  , ,")), Ok(vec![]));
    }

    #[test]
    fn reads_ranges_single_hosts_and_ipv6() {
        let networks = parse_private_networks(Some(
            " 10.20.0.0/16:8000, 10.30.1.5:443 ,[fd12:3456::/48]:443,",
        ))
        .unwrap();
        let shown: Vec<String> = networks.iter().map(ToString::to_string).collect();
        assert_eq!(
            shown,
            [
                "10.20.0.0/16:8000",
                "10.30.1.5/32:443",
                "[fd12:3456::/48]:443"
            ]
        );
        assert!(networks[1].range.is_single_host());
    }

    #[test]
    fn the_same_range_on_two_ports_is_two_entries() {
        let networks = parse_private_networks(Some("10.20.0.0/16:8000,10.20.0.0/16:8443")).unwrap();
        assert_eq!(networks.len(), 2);
        assert!(networks[0].allows(ip("10.20.1.1"), 8000));
        assert!(!networks[0].allows(ip("10.20.1.1"), 8443));
        assert!(networks[1].allows(ip("10.20.1.1"), 8443));
        assert!(!networks[1].allows(ip("10.21.0.1"), 8443));
    }

    #[test]
    fn every_entry_needs_a_valid_port() {
        for entry in [
            "10.20.0.0/16",
            "10.20.0.0/16:",
            "10.20.0.0/16:0",
            "10.20.0.0/16:65536",
            "10.20.0.0/16:http",
            "[fd12::/48]",
            "[fd12::/48]443",
        ] {
            let err = parse_one(entry).unwrap_err();
            assert!(err.contains(entry), "{entry}: {err}");
        }
    }

    #[test]
    fn hostnames_and_bad_ranges_are_refused() {
        let cases = [
            ("mcp.corp.internal:443", "hostnames are not supported"),
            ("10.20.0.0/33:443", "prefix length"),
            ("10.20.0.0/x:443", "prefix length"),
            ("fd12::/48:443", "brackets"),
            ("[fd12::/48:443", "closing ']'"),
            (
                "10.20.0.5/16:443",
                "the range starting there is 10.20.0.0/16",
            ),
            ("[fd12::1/48]:443", "the range starting there is fd12::/48"),
        ];
        for (entry, why) in cases {
            let err = parse_one(entry).unwrap_err();
            assert!(err.contains(why), "{entry}: {err}");
        }
    }

    #[test]
    fn ranges_the_gateway_never_reaches_fail() {
        for entry in [
            "0.0.0.0/0:443",
            "127.0.0.1:8080",
            "169.254.169.254:80",
            "169.0.0.0/8:80",
            "224.0.0.1:443",
            "255.255.255.255:443",
            "100.100.100.200:80",
            "[::1]:443",
            "[::/0]:443",
            "[fe80::/64]:443",
            "[fd00:ec2::254]:80",
            "[fd20:ce::254]:80",
        ] {
            let err = parse_one(entry).unwrap_err();
            assert!(
                err.contains("never reaches") || err.contains("IPv6 form"),
                "{entry}: {err}"
            );
        }
    }

    #[test]
    fn ipv6_forms_of_ipv4_must_be_written_as_ipv4() {
        for entry in ["[::ffff:10.0.0.0/104]:443", "[64:ff9b::a00:0/104]:443"] {
            let err = parse_one(entry).unwrap_err();
            assert!(
                err.contains("list the IPv4 range instead"),
                "{entry}: {err}"
            );
        }
    }

    #[test]
    fn a_range_around_a_single_metadata_host_is_accepted() {
        // The gateway still refuses 100.100.100.200 (Alibaba metadata) itself.
        let network = parse_one("100.64.0.0/10:443").unwrap();
        assert!(network.range.contains(ip("100.100.100.200")));
        assert!(parse_one("[fd00::/8]:443").is_ok());
        // And GCP's IPv6 metadata host inside an opened range.
        assert!(parse_one("[fd20::/16]:80").is_ok());
    }

    #[test]
    fn a_repeated_entry_fails() {
        let err = parse_private_networks(Some("10.0.0.0/8:443,10.0.0.0/8:443")).unwrap_err();
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn contains_is_exact_at_the_edges() {
        let range = IpRange::parse("172.16.0.0/12").unwrap();
        assert!(!range.contains(ip("172.15.255.255")));
        assert!(range.contains(ip("172.16.0.0")));
        assert!(range.contains(ip("172.31.255.255")));
        assert!(!range.contains(ip("172.32.0.0")));
        assert!(!range.contains(ip("::ffff:172.16.0.1")), "other family");

        let all = IpRange::parse("0.0.0.0/0").unwrap();
        assert!(all.contains(ip("8.8.8.8")));
        let host = IpRange::parse("10.0.0.1").unwrap();
        assert!(host.contains(ip("10.0.0.1")) && !host.contains(ip("10.0.0.2")));
        assert_eq!(IpRange::host(ip("10.0.0.1")), host);

        let v6 = IpRange::parse("fd12:3456::/48").unwrap();
        assert!(v6.contains(ip("fd12:3456:0:ffff::1")));
        assert!(!v6.contains(ip("fd12:3457::1")));
    }

    #[test]
    fn overlaps_either_way_and_only_within_a_family() {
        let big = IpRange::parse("10.0.0.0/8").unwrap();
        let small = IpRange::parse("10.20.0.0/16").unwrap();
        let other = IpRange::parse("11.0.0.0/8").unwrap();
        assert!(big.overlaps(&small) && small.overlaps(&big));
        assert!(!big.overlaps(&other));
        assert!(!big.overlaps(&IpRange::parse("::/0").unwrap()));
    }

    #[test]
    fn the_constant_ranges_have_no_host_bits() {
        for range in ALWAYS_DENIED.iter().chain(IPV4_IN_IPV6.iter()) {
            assert_eq!(
                IpRange::parse(&range.to_string()),
                Ok(*range),
                "{range} must parse back to itself"
            );
        }
    }
}

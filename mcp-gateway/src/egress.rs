//! Which addresses the gateway may reach for an MCP server: public ones, and the private ranges
//! an operator opened with `MCP_PRIVATE_NETWORKS` (`nasiko_config::private_networks`).
//!
//! [`EgressPolicy::reach`] answers for one address and port:
//!
//! 1. An address in [`ALWAYS_DENIED`] (loopback, link-local, cloud metadata, ...) or a platform
//!    address carved out of an opened range (Postgres, Redis, the Kubernetes API) is
//!    [`Reach::Denied`], whatever the allowlist says.
//! 2. An address [`is_blocked_ip`] passes is [`Reach::Public`].
//! 3. A private address inside an opened range, on that entry's port, is [`Reach::Private`].
//! 4. Anything else is [`Reach::Denied`].
//!
//! With no private networks configured, the answer is exactly [`is_blocked_ip`]'s: `Public` or
//! `Denied`, never `Private`.
//!
//! An IPv4-mapped IPv6 address (`::ffff:10.0.0.1`) is judged as the IPv4 address it carries. A
//! NAT64 address (`64:ff9b::/96`) is never `Private`: the connection goes to a NAT64 gateway, not
//! to the operator's network.

use std::net::{IpAddr, ToSocketAddrs};

use nasiko_config::Config;
use nasiko_config::private_networks::{ALWAYS_DENIED, IpRange, PrivateNetwork};

use crate::net::is_blocked_ip;

/// Whether the gateway may connect to an address, and on what grounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// A public address: any connector may use it.
    Public,
    /// A private address inside an opened range, on its port.
    Private,
    /// Never reachable.
    Denied,
}

/// The gateway's egress rules for MCP servers. `Default` is public-only.
#[derive(Debug, Clone, Default)]
pub struct EgressPolicy {
    allowed: Vec<PrivateNetwork>,
    /// Platform addresses inside an opened range, refused one by one.
    carved_out: Vec<IpRange>,
    /// Lets `127.0.0.0/8` be opened like a private range. Only
    /// [`Self::opening_loopback_for_tests`] sets it, and that exists only with the
    /// `test-support` feature, which production builds never enable.
    loopback_opened: bool,
}

impl EgressPolicy {
    /// A policy opening `allowed`, minus each of `platform_addrs` that falls inside an opened
    /// range. Platform addresses outside every range need no carve-out: a private one is refused
    /// anyway, and a public one is any connector's to reach.
    pub fn new(
        allowed: Vec<PrivateNetwork>,
        platform_addrs: impl IntoIterator<Item = IpAddr>,
    ) -> Self {
        let mut carved_out: Vec<IpRange> = Vec::new();
        for addr in platform_addrs.into_iter().map(unmap) {
            let opened = allowed.iter().any(|n| n.range.contains(addr));
            let host = IpRange::host(addr);
            if opened && is_blocked_ip(addr) && !carved_out.contains(&host) {
                carved_out.push(host);
            }
        }
        Self {
            allowed,
            carved_out,
            loopback_opened: false,
        }
    }

    /// A policy opening `allowed`, which may name `127.0.0.1` (built directly, since
    /// `parse_private_networks` refuses loopback): integration tests run their "private" MCP
    /// servers on loopback. Every other always-denied address stays denied.
    #[cfg(any(test, feature = "test-support"))]
    pub fn opening_loopback_for_tests(allowed: Vec<PrivateNetwork>) -> Self {
        Self {
            allowed,
            carved_out: Vec::new(),
            loopback_opened: true,
        }
    }

    /// The policy for this deployment: `MCP_PRIVATE_NETWORKS`, minus the addresses of the
    /// platform's own Postgres, Redis and Kubernetes API. Those hosts are resolved only when the
    /// allowlist is not empty, so a public-only gateway looks nothing up.
    pub fn for_platform(config: &Config) -> Self {
        if config.mcp_private_networks.is_empty() {
            return Self::default();
        }
        let hosts = platform_hosts(
            &config.database_url,
            &config.redis_url,
            std::env::var("KUBERNETES_SERVICE_HOST").ok().as_deref(),
        );
        // A platform host that doesn't resolve can't be carved out, and an opened range might
        // then expose it, so startup stops rather than run without the carve-out.
        let addrs: Vec<IpAddr> = hosts
            .iter()
            .flat_map(|host| {
                resolve(host).unwrap_or_else(|why| panic!("MCP_PRIVATE_NETWORKS: {why}"))
            })
            .collect();
        let policy = Self::new(config.mcp_private_networks.clone(), addrs);
        let opened: Vec<String> = policy.allowed.iter().map(ToString::to_string).collect();
        let carved_out: Vec<String> = policy.carved_out.iter().map(ToString::to_string).collect();
        tracing::info!(
            opened = %opened.join(","),
            carved_out = %carved_out.join(","),
            "MCP gateway may reach these private networks (MCP_PRIVATE_NETWORKS), except the \
             platform's own addresses inside them"
        );
        policy
    }

    /// The opened ranges, as configured.
    pub fn allowed(&self) -> &[PrivateNetwork] {
        &self.allowed
    }

    /// Whether no private range is opened.
    pub fn is_public_only(&self) -> bool {
        self.allowed.is_empty()
    }

    /// Whether any opened range is opened on `port`. For a private connector whose address was
    /// checked when it was saved: its port may have been closed since.
    pub fn opens_port(&self, port: u16) -> bool {
        self.allowed.iter().any(|network| network.port == port)
    }

    /// Whether the gateway may connect to `ip` on `port`.
    pub fn reach(&self, ip: IpAddr, port: u16) -> Reach {
        self.decide(ip, |network, ip| network.allows(ip, port))
    }

    /// [`Self::reach`] for a caller that can't see the port (a DNS resolver): an opened range
    /// counts on any of its ports, so the caller must check the port where it can.
    pub fn reach_any_port(&self, ip: IpAddr) -> Reach {
        self.decide(ip, |network, ip| network.range.contains(ip))
    }

    fn decide(&self, ip: IpAddr, opens: impl Fn(&PrivateNetwork, IpAddr) -> bool) -> Reach {
        let ip = unmap(ip);
        let loopback_exempt = self.loopback_opened && ip.is_loopback() && ip.is_ipv4();
        let denied = ALWAYS_DENIED.iter().chain(&self.carved_out);
        if !loopback_exempt && denied.into_iter().any(|range| range.contains(ip)) {
            return Reach::Denied;
        }
        if !is_blocked_ip(ip) {
            return Reach::Public;
        }
        if self.allowed.iter().any(|network| opens(network, ip)) {
            Reach::Private
        } else {
            Reach::Denied
        }
    }
}

/// `ip`, or the IPv4 address an IPv4-mapped IPv6 address carries.
fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// The hosts of the platform's own services that an opened range must not expose: the
/// database's and Redis's (from their URLs, or the `host` query parameter Postgres URLs may use
/// instead) and the Kubernetes API's. A Unix socket path names none.
fn platform_hosts(
    database_url: &str,
    redis_url: &str,
    kubernetes_host: Option<&str>,
) -> Vec<String> {
    // `postgres://user@/db?host=10.1.2.3` has an empty authority, which `Url` refuses, so the
    // query parameter is read from the raw string.
    let query_host = |raw: &str| {
        raw.split_once('?')?
            .1
            .split('&')
            .find_map(|pair| pair.strip_prefix("host="))
            .filter(|host| !host.starts_with('/'))
            .map(str::to_owned)
    };
    let url_host = |raw: &str| {
        reqwest::Url::parse(raw)
            .ok()
            .and_then(|url| url.host_str().filter(|h| !h.is_empty()).map(str::to_owned))
            .or_else(|| query_host(raw))
    };
    [
        url_host(database_url),
        url_host(redis_url),
        kubernetes_host.map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .map(|host| {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned()
    })
    .filter(|host| !host.is_empty())
    .collect()
}

/// Every address `host` resolves to (itself, for an IP literal). Runs once at startup, and
/// only with private networks configured.
fn resolve(host: &str) -> Result<Vec<IpAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }
    (host, 0)
        .to_socket_addrs()
        .map(|addrs| addrs.map(|sa| sa.ip()).collect())
        .map_err(|e| {
            format!(
                "could not resolve the platform host {host} to keep it out of the opened ranges: {e}"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_config::parse_private_networks;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn policy(networks: &str, platform: &[&str]) -> EgressPolicy {
        EgressPolicy::new(
            parse_private_networks(Some(networks)).unwrap(),
            platform.iter().map(|a| ip(a)),
        )
    }

    #[test]
    fn with_nothing_opened_the_answer_is_the_public_only_check() {
        let public_only = EgressPolicy::default();
        assert!(public_only.is_public_only());
        for addr in [
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "64:ff9b::5db8:d822",
            "::ffff:8.8.8.8",
            "10.0.0.5",
            "127.0.0.1",
            "169.254.169.254",
            "100.100.100.200",
            "192.168.1.1",
            "fd12::1",
            "fe80::1",
            "::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a9fe:a9fe",
        ] {
            let expected = if is_blocked_ip(ip(addr)) {
                Reach::Denied
            } else {
                Reach::Public
            };
            assert_eq!(public_only.reach(ip(addr), 443), expected, "{addr}");
            assert_eq!(public_only.reach_any_port(ip(addr)), expected, "{addr}");
        }
    }

    #[test]
    fn an_opened_range_is_private_on_its_port_only() {
        let p = policy("10.20.0.0/16:8000", &[]);
        assert_eq!(p.reach(ip("10.20.1.5"), 8000), Reach::Private);
        assert_eq!(p.reach(ip("10.20.1.5"), 8001), Reach::Denied);
        assert_eq!(p.reach_any_port(ip("10.20.1.5")), Reach::Private);
        assert_eq!(p.reach(ip("10.21.0.1"), 8000), Reach::Denied);
        assert_eq!(p.reach_any_port(ip("10.21.0.1")), Reach::Denied);
        assert_eq!(p.reach(ip("8.8.8.8"), 8000), Reach::Public);
        assert_eq!(p.reach(ip("8.8.8.8"), 1), Reach::Public);
    }

    #[test]
    fn range_edges_are_exact() {
        let p = policy("172.16.0.0/12:443", &[]);
        assert_eq!(p.reach(ip("172.15.255.255"), 443), Reach::Public);
        assert_eq!(p.reach(ip("172.16.0.0"), 443), Reach::Private);
        assert_eq!(p.reach(ip("172.31.255.255"), 443), Reach::Private);
        assert_eq!(p.reach(ip("172.32.0.0"), 443), Reach::Public);
    }

    #[test]
    fn ipv6_ranges_open_ipv6_addresses() {
        let p = policy("[fd12:3456::/48]:443", &[]);
        assert_eq!(p.reach(ip("fd12:3456::7"), 443), Reach::Private);
        assert_eq!(p.reach(ip("fd12:3457::7"), 443), Reach::Denied);
        assert_eq!(p.reach(ip("fd00:ec2::254"), 443), Reach::Denied);
    }

    #[test]
    fn an_ipv4_mapped_address_is_judged_as_its_ipv4_address() {
        let p = policy("10.20.0.0/16:8000", &[]);
        assert_eq!(p.reach(ip("::ffff:10.20.1.5"), 8000), Reach::Private);
        assert_eq!(p.reach(ip("::ffff:10.21.1.5"), 8000), Reach::Denied);
        assert_eq!(p.reach(ip("::ffff:169.254.169.254"), 80), Reach::Denied);
    }

    #[test]
    fn a_nat64_address_is_never_private() {
        // 64:ff9b::a14:105 carries 10.20.1.5.
        let p = policy("10.20.0.0/16:8000", &[]);
        assert_eq!(p.reach(ip("64:ff9b::a14:105"), 8000), Reach::Denied);
    }

    #[test]
    fn a_metadata_host_inside_an_opened_range_stays_denied() {
        let p = policy("100.64.0.0/10:443", &[]);
        assert_eq!(p.reach(ip("100.64.0.1"), 443), Reach::Private);
        assert_eq!(p.reach(ip("100.100.100.200"), 443), Reach::Denied);
        assert_eq!(p.reach_any_port(ip("100.100.100.200")), Reach::Denied);
    }

    #[test]
    fn platform_addresses_inside_an_opened_range_are_carved_out() {
        let p = policy(
            "10.0.0.0/8:5432,10.0.0.0/8:6379",
            &[
                "10.1.2.3",
                "::ffff:10.1.2.4",
                "192.168.0.9",
                "8.8.8.8",
                "10.1.2.3",
            ],
        );
        assert_eq!(p.reach(ip("10.1.2.3"), 5432), Reach::Denied);
        assert_eq!(p.reach(ip("10.1.2.4"), 6379), Reach::Denied);
        assert_eq!(p.reach(ip("10.1.2.5"), 5432), Reach::Private);
        // Outside every range: refused, or public, without a carve-out.
        assert_eq!(p.reach(ip("192.168.0.9"), 5432), Reach::Denied);
        assert_eq!(p.reach(ip("8.8.8.8"), 5432), Reach::Public);
        let carved: Vec<String> = p.carved_out.iter().map(ToString::to_string).collect();
        assert_eq!(carved, ["10.1.2.3/32", "10.1.2.4/32"]);
    }

    #[test]
    fn opens_port_names_the_ports_of_every_entry() {
        let p = policy("10.20.0.0/16:8000,[fd12::/48]:443", &[]);
        assert!(p.opens_port(8000) && p.opens_port(443));
        assert!(!p.opens_port(80));
        assert!(!EgressPolicy::default().opens_port(443));
    }

    #[test]
    fn the_test_policy_opens_ipv4_loopback_and_nothing_else_it_denies() {
        let p = EgressPolicy::opening_loopback_for_tests(vec![PrivateNetwork {
            range: IpRange::parse("127.0.0.1").unwrap(),
            port: 9000,
        }]);
        assert_eq!(p.reach(ip("127.0.0.1"), 9000), Reach::Private);
        assert_eq!(p.reach(ip("127.0.0.1"), 9001), Reach::Denied);
        assert_eq!(p.reach(ip("127.0.0.2"), 9000), Reach::Denied);
        assert_eq!(p.reach(ip("169.254.169.254"), 9000), Reach::Denied);
        // A production policy never opens loopback, whatever its list holds.
        let built = EgressPolicy::new(
            vec![PrivateNetwork {
                range: IpRange::parse("127.0.0.1").unwrap(),
                port: 9000,
            }],
            [],
        );
        assert_eq!(built.reach(ip("127.0.0.1"), 9000), Reach::Denied);
    }

    #[test]
    fn platform_hosts_come_from_the_service_urls_and_kubernetes() {
        assert_eq!(
            platform_hosts(
                "postgres://user:secret@db.internal:5432/nasiko?sslmode=require",
                "redis://[fd00::5]:6379/0",
                Some("10.96.0.1"),
            ),
            ["db.internal", "fd00::5", "10.96.0.1"]
        );
        assert_eq!(
            platform_hosts(
                "postgres:///nasiko?host=/var/run/postgresql",
                "not a url",
                None
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            platform_hosts("postgres://user@/nasiko?host=10.1.2.3", "", None),
            ["10.1.2.3"]
        );
    }

    #[test]
    fn an_ip_literal_resolves_to_itself() {
        assert_eq!(resolve("10.96.0.1").unwrap(), [ip("10.96.0.1")]);
        assert_eq!(resolve("fd00::5").unwrap(), [ip("fd00::5")]);
    }

    #[test]
    fn a_platform_host_that_does_not_resolve_is_an_error() {
        let err = resolve("no-such-host.invalid").unwrap_err();
        assert!(err.contains("no-such-host.invalid"), "{err}");
    }

    #[test]
    fn gcp_ipv6_metadata_is_denied_inside_an_opened_range() {
        let p = policy("[fd20::/16]:80", &[]);
        assert_eq!(p.reach(ip("fd20:ce::254"), 80), Reach::Denied);
        assert_eq!(p.reach(ip("fd20:ce::253"), 80), Reach::Private);
    }
}

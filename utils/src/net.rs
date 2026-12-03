//! Host classification for transport decisions.
//!
//! One definition of "this address is private", shared by everything that has
//! to decide whether plaintext is acceptable on a given hop. Kept together
//! because the answers must not drift: a range that counts as private when a
//! config file is validated has to count as private when the CLI later talks
//! to that same host.

use std::net::{IpAddr, ToSocketAddrs};

/// Whether an address is one plaintext can be tolerated for: loopback, or a
/// range that cannot be routed across the public internet.
///
/// Covers RFC1918, link-local (including the cloud metadata address), CGNAT —
/// where a managed Kubernetes provider's node network commonly lives — and
/// IPv6 unique-local.
pub fn is_private_ip(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_link_local()
                || a == 10
                || (a == 172 && (16..32).contains(&b))
                || (a == 192 && b == 168)
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Whether a request made on a customer's behalf must never reach `ip`: the
/// [`is_private_ip`] ranges, plus `0.0.0.0/8`, benchmarking (`198.18.0.0/15`),
/// reserved `240.0.0.0/4` (broadcast included), multicast, the unspecified
/// address, IPv6 link-local, local-use NAT64 (`64:ff9b:1::/48`), and an IPv6
/// address that carries an IPv4 one — mapped, compatible, NAT64
/// (`64:ff9b::/96`), 6to4 (`2002::/16`) or Teredo — judged as that IPv4: a
/// DNS64 resolver or a relay delivers it there.
pub fn is_never_public_ip(ip: IpAddr) -> bool {
    if is_private_ip(ip) || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 0 || a >= 240 || (a == 198 && (b & 0xfe) == 18)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let local_nat64 = s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1;
            (s[0] & 0xffc0) == 0xfe80
                || local_nat64
                || embedded_ipv4(v6).is_some_and(|v4| is_never_public_ip(IpAddr::V4(v4)))
        }
    }
}

/// The IPv4 address an IPv6 one delivers to, for the forms that embed one:
/// IPv4-mapped and -compatible (`::ffff:a.b.c.d`, `::a.b.c.d`), well-known
/// NAT64 (`64:ff9b::/96`), 6to4 (`2002:aabb:ccdd::/48`) and Teredo
/// (`2001:0::/32`, the client address stored inverted in the last 32 bits).
fn embedded_ipv4(v6: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    let s = v6.segments();
    let from = |hi: u16, lo: u16| std::net::Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    if let Some(v4) = v6.to_ipv4() {
        return Some(v4);
    }
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return Some(from(s[6], s[7]));
    }
    if s[0] == 0x2002 {
        return Some(from(s[1], s[2]));
    }
    if s[0] == 0x2001 && s[1] == 0 {
        return Some(from(!s[6], !s[7]));
    }
    None
}

/// Whether a host (optionally `host:port`) is a loopback name or a literal
/// private address.
///
/// Deliberately narrow: only `localhost` is accepted as a *name*, so the
/// exemption cannot be widened by pointing a DNS record at a private IP and
/// then moving it later. Callers that can afford to resolve — because they
/// are about to connect anyway, and a failure is immediate and visible — want
/// [`resolves_only_private`] instead.
pub fn is_non_routable_host(host: &str) -> bool {
    let name = strip_port(host);
    if name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    name.parse::<IpAddr>().is_ok_and(is_private_ip)
}

/// Whether a host resolves, and every address it resolves to is private.
///
/// "Every" rather than "any": a name that answers with both a private and a
/// public address would otherwise let plaintext out onto the internet
/// depending on which record a resolver happened to return first.
///
/// Returns `false` when the name does not resolve at all — an unreachable
/// host is not a private one, and failing closed keeps a typo from being
/// treated as an intranet address.
pub fn resolves_only_private(host: &str) -> bool {
    let name = strip_port(host);
    if let Ok(ip) = name.parse::<IpAddr>() {
        return is_private_ip(ip);
    }
    // Port 0 is fine — only the address family matters here.
    match (name, 0u16).to_socket_addrs() {
        Ok(addrs) => {
            let mut any = false;
            for addr in addrs {
                any = true;
                if !is_private_ip(addr.ip()) {
                    return false;
                }
            }
            any
        }
        Err(_) => false,
    }
}

/// Strips an optional `:port` and IPv6 brackets, leaving the bare host.
fn strip_port(host: &str) -> &str {
    // `[::1]:8080` / `[::1]` — the brackets delimit the host unambiguously.
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    // A bare IPv6 literal has more than one colon and cannot carry a port;
    // splitting on the last one turns `::1` into `::`, which parses as the
    // unspecified address and is not loopback.
    if host.matches(':').count() > 1 {
        return host;
    }
    host.rsplit_once(':').map_or(host, |(n, p)| {
        if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) {
            n
        } else {
            host
        }
    })
}

#[cfg(test)]
mod tests {
    use super::is_never_public_ip;

    #[test]
    fn never_public_covers_every_internal_and_reserved_range() {
        for blocked in [
            "127.0.0.1",
            "10.1.2.3",
            "172.20.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "0.1.2.3",
            "198.18.0.1",
            "198.19.255.254",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "240.0.0.1",
            "250.1.2.3",
            // IPv4-compatible, NAT64, local-use NAT64, 6to4 and Teredo forms of internal addresses.
            "::a9fe:a9fe",
            "::10.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::8.8.8.8",
            "2002:a9fe:a9fe::1",
            "2002:0a00:0001::",
            "2001:0:4136:e378:8000:63bf:5601:5601",
        ] {
            assert!(is_never_public_ip(blocked.parse().unwrap()), "{blocked}");
        }
        for public in [
            "8.8.8.8",
            "1.1.1.1",
            "198.20.0.1",
            "223.1.1.1",
            "2606:4700:4700::1111",
            "64:ff9b::808:808",
            "2002:0808:0808::1",
            "2001:0:4136:e378:8000:63bf:f7f7:f7f7",
        ] {
            assert!(!is_never_public_ip(public.parse().unwrap()), "{public}");
        }
    }

    use super::*;

    #[test]
    fn private_literals_and_loopback_names_are_non_routable() {
        for host in [
            "localhost",
            "127.0.0.1",
            "::1",
            "10.0.0.5",
            "172.16.3.4",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.169.254",
            "10.0.0.5:30080",
            "[fd00::1]",
        ] {
            assert!(is_non_routable_host(host), "{host} should be non-routable");
        }
    }

    #[test]
    fn public_addresses_and_names_are_routable() {
        for host in [
            "example.com",
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "nasiko.10.0.0.5.nip.io",
        ] {
            assert!(!is_non_routable_host(host), "{host} should be routable");
        }
    }

    #[test]
    fn resolves_only_private_accepts_literals_without_dns() {
        assert!(resolves_only_private("10.1.2.3"));
        assert!(resolves_only_private("10.1.2.3:30080"));
        assert!(!resolves_only_private("93.184.216.34"));
    }

    #[test]
    fn unresolvable_names_are_not_private() {
        // Reserved for exactly this: guaranteed never to resolve.
        assert!(!resolves_only_private("nasiko-does-not-exist.invalid"));
    }
}

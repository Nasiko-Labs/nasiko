//! The TCP ports listening in the sandbox, read from the kernel's socket tables
//! (`/proc/net/tcp`, `/proc/net/tcp6`), for `GET /control/ports`.
//!
//! The tables are the sandbox's network namespace: every socket in it, whoever opened it. Where
//! they do not exist (not Linux), nothing is listening as far as the shim can tell.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::Serialize;

/// The kernel's socket tables, IPv4 first, so a port listening on both is reported by its IPv4
/// address.
const SOCKET_TABLES: [&str; 2] = ["/proc/net/tcp", "/proc/net/tcp6"];
/// The `st` column's value for a listening socket (`TCP_LISTEN`).
const STATE_LISTEN: &str = "0A";

/// One listening port and the address it listens on (`0.0.0.0`, `::`, `127.0.0.1`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ListeningPort {
    pub(crate) port: u16,
    pub(crate) address: IpAddr,
}

/// Every port listening in the sandbox, once each, in port order, for which `keep` holds.
pub(crate) fn listening(keep: impl Fn(u16) -> bool) -> Vec<ListeningPort> {
    let tables: Vec<String> = SOCKET_TABLES
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect();
    from_tables(tables.iter().map(String::as_str), keep)
}

/// The listening ports in `tables` (each the text of one socket table), once each.
fn from_tables<'a>(
    tables: impl Iterator<Item = &'a str>,
    keep: impl Fn(u16) -> bool,
) -> Vec<ListeningPort> {
    let mut by_port = BTreeMap::new();
    for found in tables.flat_map(|table| table.lines().filter_map(listening_socket)) {
        if keep(found.port) {
            by_port.entry(found.port).or_insert(found);
        }
    }
    by_port.into_values().collect()
}

/// The socket a table line describes, when it is listening. Lines look like
/// `0: 0100007F:1F90 00000000:0000 0A ...`: slot, local `address:port`, remote, state.
fn listening_socket(line: &str) -> Option<ListeningPort> {
    let mut columns = line.split_whitespace();
    let local = columns.nth(1)?;
    let state = columns.nth(1)?;
    if state != STATE_LISTEN {
        return None;
    }
    let (address, port) = local.split_once(':')?;
    Some(ListeningPort {
        port: u16::from_str_radix(port, 16).ok()?,
        address: kernel_address(address)?,
    })
}

/// An address as the kernel prints it: each 32-bit word in hex, in the machine's byte order.
fn kernel_address(hex: &str) -> Option<IpAddr> {
    let words: Vec<[u8; 4]> = (0..hex.len())
        .step_by(8)
        .map(|at| hex.get(at..at + 8).and_then(word_bytes))
        .collect::<Option<_>>()?;
    match words.as_slice() {
        [word] => Some(IpAddr::V4(Ipv4Addr::from(*word))),
        [a, b, c, d] => {
            let mut octets = [0u8; 16];
            for (chunk, word) in octets.chunks_exact_mut(4).zip([a, b, c, d]) {
                chunk.copy_from_slice(word);
            }
            Some(IpAddr::V6(Ipv6Addr::from(octets)))
        }
        _ => None,
    }
}

fn word_bytes(hex: &str) -> Option<[u8; 4]> {
    u32::from_str_radix(hex, 16).ok().map(u32::to_ne_bytes)
}

#[cfg(all(test, target_endian = "little"))]
mod tests {
    use super::*;

    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:1B58 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1001 1 0000000000000000 100 0 0 10 0
   1: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1002 1 0000000000000000 100 0 0 10 0
   2: 0100007F:1F90 0100007F:D3C2 01 00000000:00000000 00:00000000 00000000  1000        0 1003 1 0000000000000000 20 4 30 10 -1
   3: 0A00000A:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1004 1 0000000000000000 100 0 0 10 0
";

    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:1435 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 2001 1 0000000000000000 100 0 0 10 0
   1: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 2002 1 0000000000000000 100 0 0 10 0
   2: 00000000000000000000000001000000:0BB8 00000000000000000000000001000000:E0A2 01 00000000:00000000 00:00000000 00000000  1000        0 2003 1 0000000000000000 20 4 30 10 -1
";

    fn ports(found: &[ListeningPort]) -> Vec<(u16, String)> {
        found
            .iter()
            .map(|p| (p.port, p.address.to_string()))
            .collect()
    }

    #[test]
    fn listening_sockets_are_read_from_both_tables_once_per_port() {
        let found = from_tables([TCP, TCP6].into_iter(), |_| true);
        assert_eq!(
            ports(&found),
            [
                (3000, "10.0.0.10".to_owned()),
                (5173, "::".to_owned()),
                (7000, "0.0.0.0".to_owned()),
                (8080, "127.0.0.1".to_owned()),
            ],
            "the connected sockets on 8080 and 3000 are not listening; 8080 is listed once, by its \
             IPv4 address"
        );
    }

    #[test]
    fn an_ipv6_loopback_listener_reads_as_colon_colon_one() {
        let found = from_tables([TCP6].into_iter(), |port| port == 8080);
        assert_eq!(ports(&found), [(8080, "::1".to_owned())]);
    }

    #[test]
    fn ports_the_caller_excludes_are_left_out() {
        let found = from_tables([TCP, TCP6].into_iter(), |port| port != 7000 && port >= 1024);
        assert_eq!(
            found.iter().map(|p| p.port).collect::<Vec<_>>(),
            [3000, 5173, 8080]
        );
    }

    #[test]
    fn malformed_lines_and_headers_are_skipped() {
        let junk = "header line\n   0: zz:1F90 00000000:0000 0A\n   1: 0100007F:XYZ 0:0 0A\n\n";
        assert!(from_tables([junk].into_iter(), |_| true).is_empty());
    }
}

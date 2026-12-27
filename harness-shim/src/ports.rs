//! The TCP ports listening in the sandbox, read from the kernel's socket tables
//! (`/proc/net/tcp`, `/proc/net/tcp6`), for `GET /control/ports`.
//!
//! The tables are the sandbox's network namespace: every socket in it, whoever opened it. Where
//! they do not exist (not Linux), nothing is listening as far as the shim can tell. A shim that
//! shares its sandbox with other sessions tells its own sockets apart by their inodes, which the
//! `/proc/<pid>/fd` links of the shim and its process tree name. The same links of the harness's
//! own process name the ports it serves itself (OpenCode's internal server), which are no app of
//! the session's and are left out in every sandbox ([`SocketOwners`]).

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Once;

use serde::Serialize;

use crate::procstats;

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

/// Whose listening sockets count, by inode. The default: everyone's.
#[derive(Default)]
pub(crate) struct SocketOwners {
    /// The sockets of the shim and its process tree, when only those count.
    tree: Option<HashSet<u64>>,
    /// The sockets the harness's own process holds: the ports they listen on never count.
    harness: HashSet<u64>,
}

impl SocketOwners {
    /// Reads `/proc`: with `own_only`, the shim's process tree; and the process `harness`, the
    /// command the shim spawned, when it runs.
    pub(crate) fn read(own_only: bool, harness: Option<u32>) -> Self {
        Self {
            tree: own_only.then(own_socket_inodes).flatten(),
            harness: harness
                .and_then(|pid| inodes_of(fd_targets(pid), std::iter::empty()))
                .unwrap_or_default(),
        }
    }

    /// Whether only the shim's own sockets count, and they are known.
    pub(crate) fn knows_tree(&self) -> bool {
        self.tree.is_some()
    }

    fn is_harness(&self, inode: Option<u64>) -> bool {
        inode.is_some_and(|inode| self.harness.contains(&inode))
    }

    fn counts(&self, inode: Option<u64>) -> bool {
        self.tree
            .as_ref()
            .is_none_or(|tree| inode.is_some_and(|inode| tree.contains(&inode)))
    }
}

/// The kernel's socket tables as read at one moment. Read them before [`SocketOwners`]: a
/// server of the session's that binds in between is then simply not in them yet, where the other
/// order would show its socket as someone else's.
pub(crate) struct SocketTables(Vec<String>);

impl SocketTables {
    pub(crate) fn read() -> Self {
        Self(
            SOCKET_TABLES
                .iter()
                .filter_map(|path| std::fs::read_to_string(path).ok())
                .collect(),
        )
    }

    /// Every port listening in the sandbox, once each, in port order, for which `keep` holds.
    /// Only the ports at least one of whose listeners counts for `owners`, and none the harness
    /// itself listens on.
    pub(crate) fn listening(
        &self,
        keep: impl Fn(u16) -> bool,
        owners: &SocketOwners,
    ) -> Vec<ListeningPort> {
        from_tables(self.0.iter().map(String::as_str), keep, owners)
    }

    /// Whether anyone in the sandbox listens on `port`.
    pub(crate) fn anyone_listens(&self, port: u16) -> bool {
        !self
            .listening(|found| found == port, &SocketOwners::default())
            .is_empty()
    }
}

/// The listening ports in `tables` (each the text of one socket table), once each. A port that
/// another session listens on too (on another address, say) is still listed by the listener that
/// counts, so that neither side loses it; a connection to it may then reach the other. One the
/// harness listens on is dropped whoever else does: a connection could reach the harness.
fn from_tables<'a>(
    tables: impl Iterator<Item = &'a str>,
    keep: impl Fn(u16) -> bool,
    owners: &SocketOwners,
) -> Vec<ListeningPort> {
    let mut by_port = BTreeMap::new();
    let mut harness_ports = HashSet::new();
    for (found, inode) in tables.flat_map(|table| table.lines().filter_map(listening_socket)) {
        if owners.is_harness(inode) {
            harness_ports.insert(found.port);
        } else if owners.counts(inode) && keep(found.port) {
            by_port.entry(found.port).or_insert(found);
        }
    }
    by_port.retain(|port, _| !harness_ports.contains(port));
    by_port.into_values().collect()
}

/// The socket a table line describes and its inode, when it is listening. Lines look like
/// `0: 0100007F:1F90 00000000:0000 0A ...`: slot, local `address:port`, remote, state, and in
/// the tenth column the inode.
fn listening_socket(line: &str) -> Option<(ListeningPort, Option<u64>)> {
    let mut columns = line.split_whitespace();
    let local = columns.nth(1)?;
    let state = columns.nth(1)?;
    if state != STATE_LISTEN {
        return None;
    }
    let (address, port) = local.split_once(':')?;
    let found = ListeningPort {
        port: u16::from_str_radix(port, 16).ok()?,
        address: kernel_address(address)?,
    };
    Some((found, columns.nth(5).and_then(|inode| inode.parse().ok())))
}

/// The inodes of the sockets held by the shim and its process tree. `None` when `/proc` itself
/// cannot be read (not Linux, or a sandbox that hides it), which is logged once.
fn own_socket_inodes() -> Option<HashSet<u64>> {
    static UNREADABLE: Once = Once::new();
    let shim = std::process::id();
    let inodes = procstats::descendant_processes(shim).and_then(|tree| {
        inodes_of(
            fd_targets(shim),
            tree.iter().map(|process| fd_targets(process.pid)),
        )
    });
    if inodes.is_none() {
        UNREADABLE.call_once(|| {
            tracing::warn!(
                "cannot read the shim's own open files in /proc: previews reach every port in the sandbox"
            );
        });
    }
    inodes
}

/// What each of a process's file descriptors links to.
fn fd_targets(pid: u32) -> io::Result<Vec<String>> {
    let links = std::fs::read_dir(format!("/proc/{pid}/fd"))?;
    Ok(links
        // A descriptor can close between listing and reading; it is simply skipped.
        .filter_map(|link| std::fs::read_link(link.ok()?.path()).ok())
        .filter_map(|target| target.into_os_string().into_string().ok())
        .collect())
}

/// The socket inodes among the fd targets of a process (the shim, or the harness alone) and of
/// each of `descendants`. `None` only when that process's cannot be read, which its own always can. A descendant that cannot be
/// read (it exited, or refuses) contributes nothing: its ports then count as someone else's.
fn inodes_of(
    process: io::Result<Vec<String>>,
    descendants: impl Iterator<Item = io::Result<Vec<String>>>,
) -> Option<HashSet<u64>> {
    let targets = process
        .ok()?
        .into_iter()
        .chain(descendants.flatten().flatten());
    Some(targets.filter_map(|target| socket_inode(&target)).collect())
}

/// The inode in an fd link that reads `socket:[<inode>]`.
fn socket_inode(target: &str) -> Option<u64> {
    target
        .strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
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
        let found = from_tables([TCP, TCP6].into_iter(), |_| true, &SocketOwners::default());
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
    fn a_shim_sharing_its_sandbox_lists_the_ports_it_listens_on() {
        // 3000 (1004) and 5173 (2001) are this session's, as is the IPv4 listener on 8080
        // (1002) but not the IPv6 one (2002); nothing on 7000 is. The last link is no socket.
        let tree = inodes_of(
            Ok(vec![]),
            [Ok(vec![
                "socket:[1002]".to_owned(),
                "socket:[1004]".to_owned(),
                "socket:[2001]".to_owned(),
                "pipe:[1001]".to_owned(),
            ])]
            .into_iter(),
        );
        let owners = SocketOwners {
            tree,
            harness: HashSet::new(),
        };
        let found = from_tables([TCP, TCP6].into_iter(), |_| true, &owners);
        assert_eq!(
            found.iter().map(|p| p.port).collect::<Vec<_>>(),
            [3000, 5173, 8080]
        );
    }

    /// The harness holds the IPv6 listener on 8080 (2002); the IPv4 one (1002), 3000 (1004) and
    /// 5173 (2001) are a descendant's.
    #[test]
    fn a_port_the_harness_itself_listens_on_is_left_out_and_a_descendants_is_kept() {
        let harness = HashSet::from([2002]);
        let tree = HashSet::from([1002, 1004, 2001, 2002]);
        for (tree, kept) in [
            (Some(tree), vec![3000, 5173]),
            (None, vec![3000, 5173, 7000]),
        ] {
            let owners = SocketOwners {
                tree,
                harness: harness.clone(),
            };
            let found = from_tables([TCP, TCP6].into_iter(), |_| true, &owners);
            assert_eq!(found.iter().map(|p| p.port).collect::<Vec<_>>(), kept);
        }
    }

    #[test]
    fn a_descendant_that_cannot_be_read_contributes_no_port_rather_than_opening_all() {
        let refused = || io::Error::from(io::ErrorKind::PermissionDenied);
        let owned = inodes_of(
            Ok(vec!["socket:[1001]".to_owned()]),
            [Err(refused())].into_iter(),
        );
        assert_eq!(owned, Some(HashSet::from([1001])));
        assert_eq!(inodes_of(Err(refused()), std::iter::empty()), None);
    }

    #[test]
    fn an_ipv6_loopback_listener_reads_as_colon_colon_one() {
        let found = from_tables(
            [TCP6].into_iter(),
            |port| port == 8080,
            &SocketOwners::default(),
        );
        assert_eq!(ports(&found), [(8080, "::1".to_owned())]);
    }

    #[test]
    fn ports_the_caller_excludes_are_left_out() {
        let found = from_tables(
            [TCP, TCP6].into_iter(),
            |port| port != 7000 && port >= 1024,
            &SocketOwners::default(),
        );
        assert_eq!(
            found.iter().map(|p| p.port).collect::<Vec<_>>(),
            [3000, 5173, 8080]
        );
    }

    #[test]
    fn malformed_lines_and_headers_are_skipped() {
        let junk = "header line\n   0: zz:1F90 00000000:0000 0A\n   1: 0100007F:XYZ 0:0 0A\n\n";
        assert!(from_tables([junk].into_iter(), |_| true, &SocketOwners::default()).is_empty());
    }
}

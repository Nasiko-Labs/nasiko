//! The HTTP client the server calls agents with: the agent proxy, A2A dispatch, the
//! orchestrator's agent tool calls, MAF steps and HITL resume deliveries.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use nasiko_mcp_gateway::net::is_blocked_ip;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// How long opening a connection to an agent may take. A pod killed a moment ago can still be the
/// address resolved for it, and a vanished address can hold a connect for minutes; an agent that
/// answers takes milliseconds, so failing fast here lets the caller resolve again.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Builds the client for server-to-agent calls.
///
/// It keeps no idle connections: each request opens its own connection, so a load
/// balancer in front of several agent replicas can spread requests across them. A
/// pooled connection would carry every later request to the replica it first
/// reached, and a replica added under load would get almost none of it.
///
/// `timeout` applies to a call that sets none of its own; most agent calls set their
/// own per request.
///
/// It follows no redirects: an agent's answer, 3xx included, goes back as it is. A
/// member can register an agent by URL, and only that URL is checked
/// (`catalog::routes::agent_url_to_store`); following a `302` from it to
/// `http://169.254.169.254/...` would hand the cloud metadata server's answer to
/// the member, as the MCP gateway's guarded client once did (its redirect policy,
/// `nasiko_mcp_gateway::net`).
///
/// Unless `allow_private` (`AGENT_ALLOW_PRIVATE_URLS`) is set, it also checks every
/// address a host name resolves to, at connect time ([`AgentResolver`]). The save-time
/// check resolves the name once; a name the member controls can resolve to a public
/// address then and to `169.254.169.254` a minute later (DNS rebinding).
///
/// With the check on, the client also ignores the proxy settings in the environment
/// (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`). A request sent through a proxy is
/// resolved and connected by the proxy, never by this client, so the check above would
/// not run, and an egress proxy can reach the same internal addresses the server can.
pub fn build(timeout: Duration, allow_private: bool) -> reqwest::Client {
    let builder = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    let builder = if allow_private {
        builder
    } else {
        builder.no_proxy().dns_resolver(Arc::new(AgentResolver))
    };
    builder
        .build()
        .expect("failed to build the agent http client")
}

/// Resolves agent host names and drops the addresses the server must not reach for a
/// member. reqwest connects to exactly the addresses returned here, so the check and
/// the connection share one lookup.
///
/// One client serves both kinds of agent, so the rule goes by the shape of the name:
///
/// - **A platform name** (one label, such as a Docker container name or `localhost`,
///   or a name under `.cluster.local`, a Kubernetes Service) is how the runtime
///   addresses the agents it deployed. Private addresses are expected there; only
///   link-local ones (the cloud metadata server) are dropped.
/// - **Any other name** is one a member registered. Every non-public address is
///   dropped, as `check_public_url` refuses it at save.
///
/// A member cannot register a platform name: at save it resolves to a private address
/// or to nothing, and `check_public_url` refuses both. An IP literal never reaches a
/// resolver; a registered one was checked at save and cannot change.
#[derive(Debug, Default)]
struct AgentResolver;

impl Resolve for AgentResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let addrs: Addrs = Box::new(allowed_addresses(&host, resolved)?.into_iter());
            Ok(addrs)
        })
    }
}

/// The addresses `host` resolved to that the client may connect to; `Err` when none.
fn allowed_addresses(
    host: &str,
    resolved: impl Iterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, String> {
    let platform = is_platform_name(host);
    let allowed: Vec<SocketAddr> = resolved
        .filter(|address| address_allowed(address.ip(), platform))
        .collect();
    if allowed.is_empty() {
        return Err(format!(
            "agent host '{host}' did not resolve to an address the server may reach"
        ));
    }
    Ok(allowed)
}

/// Whether `host` is a name the platform's runtimes give their agents: one label, or
/// a Kubernetes cluster name.
fn is_platform_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    !host.contains('.') || host.ends_with(".cluster.local")
}

/// Whether the client may connect to `ip` for a host of the given kind.
fn address_allowed(ip: IpAddr, platform_name: bool) -> bool {
    if platform_name {
        !is_link_local(ip)
    } else {
        !is_blocked_ip(ip)
    }
}

/// 169.254.0.0/16 and fe80::/10, and the IPv4-mapped form: where the cloud metadata
/// server lives. No runtime places an agent there.
fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.is_link_local(),
            None => (v6.segments()[0] & 0xffc0) == 0xfe80,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    const RESPONSE: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";

    /// A local HTTP/1.1 listener that answers every request on a connection with a
    /// keep-alive response, and counts the connections it accepted.
    async fn counting_listener() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    // One read per request: the test's requests are tiny GETs.
                    while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {
                        if socket.write_all(RESPONSE).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, accepted)
    }

    async fn get_twice(client: &reqwest::Client, url: &str) {
        for _ in 0..2 {
            let body = client.get(url).send().await.unwrap().text().await.unwrap();
            assert_eq!(body, "ok");
        }
    }

    #[tokio::test]
    async fn every_agent_request_opens_its_own_connection() {
        let (url, accepted) = counting_listener().await;
        get_twice(&build(Duration::from_secs(5), true), &url).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_redirect_from_an_agent_is_returned_not_followed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let reply = b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/computeMetadata/v1/\r\nContent-Length: 0\r\n\r\n";
                    let _ = socket.write_all(reply).await;
                });
            }
        });
        let response = build(Duration::from_secs(5), true)
            .post(&url)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    }

    #[test]
    fn platform_names_are_one_label_or_cluster_local() {
        for host in [
            "localhost",
            "agent-1234",
            "nasiko-agent-x.nasiko-agents.svc.cluster.local",
            "svc.CLUSTER.local.",
        ] {
            assert!(is_platform_name(host), "{host} should be a platform name");
        }
        for host in [
            "agent.example.com",
            "metadata.google.internal",
            "printer.local",
            "cluster.local.evil.com",
        ] {
            assert!(
                !is_platform_name(host),
                "{host} should not be a platform name"
            );
        }
    }

    #[test]
    fn a_registered_name_reaches_public_addresses_only() {
        for ip in [
            "10.0.0.5",
            "127.0.0.1",
            "169.254.169.254",
            "::ffff:10.0.0.5",
            "fd00::1",
        ] {
            assert!(!address_allowed(ip.parse().unwrap(), false), "{ip}");
        }
        assert!(address_allowed("93.184.216.34".parse().unwrap(), false));
    }

    #[test]
    fn a_platform_name_reaches_private_addresses_but_never_link_local() {
        for ip in ["10.0.0.5", "127.0.0.1", "172.18.0.4", "::1"] {
            assert!(address_allowed(ip.parse().unwrap(), true), "{ip}");
        }
        for ip in ["169.254.169.254", "::ffff:169.254.169.254", "fe80::1"] {
            assert!(!address_allowed(ip.parse().unwrap(), true), "{ip}");
        }
    }

    /// `localhost` is a platform name (the Docker runtime's), so the guarded client
    /// still reaches a local agent.
    #[tokio::test]
    async fn the_guarded_client_reaches_a_platform_name() {
        let (url, accepted) = counting_listener().await;
        let url = url.replace("127.0.0.1", "localhost");
        let body = build(Duration::from_secs(5), false)
            .get(&url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "ok");
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    /// A registered name that rebinds to the metadata server keeps no address, so the
    /// request fails before any connection is opened.
    #[test]
    fn a_rebound_registered_name_keeps_no_address() {
        let rebound = [
            "169.254.169.254:0".parse().unwrap(),
            "10.0.0.5:0".parse().unwrap(),
        ];
        assert!(allowed_addresses("agent.example.com", rebound.into_iter()).is_err());

        let mixed = [
            "10.0.0.5:0".parse().unwrap(),
            "93.184.216.34:0".parse().unwrap(),
        ];
        let kept = allowed_addresses("agent.example.com", mixed.into_iter()).unwrap();
        assert_eq!(kept, vec!["93.184.216.34:0".parse::<SocketAddr>().unwrap()]);
    }

    /// Set in the child process [`the_guarded_client_ignores_proxy_settings`] starts.
    const PROXY_TEST_CHILD: &str = "NASIKO_AGENT_CLIENT_PROXY_TEST_CHILD";

    /// A proxy set in the environment would resolve and connect for the client, so the
    /// guarded client must not use one. The control (an unguarded client) shows the
    /// proxy setting is read, so the guarded client's zero is its own doing.
    ///
    /// Proxy settings are read from the environment when a client is built, and setting
    /// one in this process would reach every test running beside it. So the test runs
    /// itself again in a child process, alone, and sets the variable there.
    #[test]
    fn the_guarded_client_ignores_proxy_settings() {
        if std::env::var_os(PROXY_TEST_CHILD).is_some() {
            proxy_check_in_child();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "agent_client::tests::the_guarded_client_ignores_proxy_settings",
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(PROXY_TEST_CHILD, "1")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn proxy_check_in_child() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (proxy, proxied) = counting_listener().await;
                let (target, reached) = counting_listener().await;
                let target = target.replace("127.0.0.1", "localhost");
                // SAFETY: this process runs this one test, on one thread, and nothing
                // else reads the environment while it is set.
                unsafe { std::env::set_var("HTTP_PROXY", &proxy) };
                let guarded = build(Duration::from_secs(5), false);
                let unguarded = build(Duration::from_secs(5), true);

                guarded.get(&target).send().await.unwrap();
                assert_eq!(proxied.load(Ordering::SeqCst), 0, "guarded used the proxy");
                assert_eq!(reached.load(Ordering::SeqCst), 1);

                unguarded.get(&target).send().await.unwrap();
                assert_eq!(
                    proxied.load(Ordering::SeqCst),
                    1,
                    "control ignored the proxy"
                );
            });
    }

    /// The control: the same listener sees a pooled client reuse one connection, so
    /// the count above is the client's doing, not the listener's.
    #[tokio::test]
    async fn a_pooled_client_reuses_its_connection() {
        let (url, accepted) = counting_listener().await;
        get_twice(&reqwest::Client::new(), &url).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }
}

//! A preview's host: `<session>-<port>.<PREVIEW_BASE_DOMAIN>`, one origin per session and port.
//! The label is the session's sandbox id as 32 hex digits, a dash and the port: at most 38
//! characters, inside DNS's 63.

use axum::extract::Request;
use axum::http::header;
use nasiko_config::PreviewDomain;
use uuid::Uuid;

/// One preview: which session's sandbox, and which port in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Site {
    pub(super) sandbox: Uuid,
    pub(super) port: u16,
}

impl Site {
    /// The site `authority` (`host[:port]`, as a request names it) is, when it is exactly a
    /// preview label in front of the domain.
    pub(super) fn of(domain: &PreviewDomain, authority: &str) -> Option<Self> {
        let authority = authority.to_ascii_lowercase();
        let label = authority
            .strip_suffix(domain.authority())?
            .strip_suffix('.')?;
        let (sandbox, port) = label.split_once('-')?;
        if sandbox.len() != 32 || !sandbox.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self {
            sandbox: Uuid::parse_str(sandbox).ok()?,
            port: port.parse().ok().filter(|p: &u16| p.to_string() == port)?,
        })
    }

    /// The site's DNS label, `<32 hex>-<port>`.
    pub(super) fn label(&self) -> String {
        format!("{}-{}", self.sandbox.simple(), self.port)
    }

    /// `scheme://<label>.<domain>`.
    pub(super) fn origin(&self, domain: &PreviewDomain) -> String {
        format!(
            "{}://{}.{}",
            domain.scheme(),
            self.label(),
            domain.authority()
        )
    }
}

/// The authority a request is addressed to: its URI's (HTTP/2) or its `Host` header's.
pub(super) fn authority_of(request: &Request) -> Option<&str> {
    request
        .uri()
        .authority()
        .map(|authority| authority.as_str())
        .or_else(|| {
            request
                .headers()
                .get(header::HOST)
                .and_then(|host| host.to_str().ok())
        })
}

/// An authority's host name, without its port.
pub(super) fn host_of(authority: &str) -> &str {
    if authority.starts_with('[') {
        return authority
            .split_once(']')
            .map_or(authority, |(host, _)| &host[1..]);
    }
    authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domain(raw: &str) -> PreviewDomain {
        PreviewDomain::parse(raw).unwrap()
    }

    const SANDBOX: &str = "0f3c2a54-9d1e-4b7a-8c6f-2e5d4a3b1c09";

    #[test]
    fn a_site_round_trips_through_its_host() {
        let site = Site {
            sandbox: SANDBOX.parse().unwrap(),
            port: 5173,
        };
        let local = domain("preview.localhost:8082");
        assert_eq!(
            site.origin(&local),
            "http://0f3c2a549d1e4b7a8c6f2e5d4a3b1c09-5173.preview.localhost:8082"
        );
        assert!(site.label().len() <= 63);
        let authority = site.origin(&local).replace("http://", "");
        assert_eq!(Site::of(&local, &authority), Some(site));
        assert_eq!(Site::of(&local, &authority.to_uppercase()), Some(site));
        let prod = domain("preview.example.com");
        assert_eq!(
            Site::of(&prod, &format!("{}.preview.example.com", site.label())),
            Some(site)
        );
    }

    #[test]
    fn hosts_that_are_not_exactly_a_label_on_the_domain_are_no_site() {
        let local = domain("preview.localhost:8082");
        let label = "0f3c2a549d1e4b7a8c6f2e5d4a3b1c09-5173";
        for authority in [
            "preview.localhost:8082".to_owned(),
            format!("{label}.preview.localhost"),
            format!("{label}.preview.localhost:8080"),
            format!("a.{label}.preview.localhost:8082"),
            format!("{label}x.preview.localhost:8082"),
            "0f3c2a549d1e4b7a8c6f2e5d4a3b1c0-5173.preview.localhost:8082".to_owned(),
            "0f3c2a549d1e4b7a8c6f2e5d4a3b1c09-05173.preview.localhost:8082".to_owned(),
            "0f3c2a549d1e4b7a8c6f2e5d4a3b1c09-99999.preview.localhost:8082".to_owned(),
            "0f3c2a549d1e4b7a8c6f2e5d4a3b1c09.preview.localhost:8082".to_owned(),
            format!("{label}.evilpreview.localhost:8082"),
        ] {
            assert_eq!(Site::of(&local, &authority), None, "{authority}");
        }
    }

    #[test]
    fn an_authoritys_host_drops_its_port() {
        assert_eq!(host_of("a.preview.localhost:8082"), "a.preview.localhost");
        assert_eq!(host_of("preview.example.com"), "preview.example.com");
        assert_eq!(host_of("[::1]:8080"), "::1");
    }
}

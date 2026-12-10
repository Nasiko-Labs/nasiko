//! `PREVIEW_BASE_DOMAIN`: where a coding session's app previews are served. Each preview is its
//! own origin, `<label>.<domain>`, never the dashboard's: the previewed app is code an agent wrote.
//! Unset, previews are off.

/// The longest host name DNS allows.
const MAX_HOST_LEN: usize = 253;
/// The longest DNS label.
const MAX_LABEL_LEN: usize = 63;
/// Room kept in front of the domain for the longest preview label and its dot.
const PREVIEW_LABEL_ROOM: usize = MAX_LABEL_LEN + 1;

/// The domain each session preview gets a host under, as `PREVIEW_BASE_DOMAIN` names it:
/// `preview.example.com`, `preview.localhost:8082`, or either with an `http://` or `https://`
/// prefix. Without a prefix the scheme is `http` for a `localhost` domain (browsers resolve every
/// `*.localhost` name to the loopback) and `https` for any other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewDomain {
    scheme: Scheme,
    /// `host[:port]`, lower-cased.
    authority: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Http,
    Https,
}

impl PreviewDomain {
    /// Parses a `PREVIEW_BASE_DOMAIN` value; the error says what is wrong with it.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim().trim_end_matches('/').to_ascii_lowercase();
        let (scheme, authority) = match raw.split_once("://") {
            Some(("http", rest)) => (Some(Scheme::Http), rest),
            Some(("https", rest)) => (Some(Scheme::Https), rest),
            Some(_) => return Err(invalid(&raw, "the scheme must be http or https")),
            None => (None, raw.as_str()),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        valid_host(host).map_err(|reason| invalid(&raw, reason))?;
        if let Some(port) = port
            && !port.parse::<u16>().is_ok_and(|p| p > 0)
        {
            return Err(invalid(&raw, "the port must be a number from 1 to 65535"));
        }
        let scheme = scheme.unwrap_or(if is_localhost(host) {
            Scheme::Http
        } else {
            Scheme::Https
        });
        Ok(Self {
            scheme,
            authority: authority.to_owned(),
        })
    }

    /// `http` or `https`.
    pub fn scheme(&self) -> &'static str {
        match self.scheme {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }

    /// Whether previews are served over TLS, so their cookies can be `Secure`.
    pub fn is_https(&self) -> bool {
        self.scheme == Scheme::Https
    }

    /// `host[:port]`: what a preview's host ends with.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// The domain's host name, without its port.
    pub fn host(&self) -> &str {
        self.authority
            .rsplit_once(':')
            .map_or(self.authority.as_str(), |(host, _)| host)
    }

    /// Whether `host` (a host name without a port) is this domain's or under it: a page served
    /// there is a preview, never trusted by the dashboard.
    pub fn covers_host(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').as_bytes();
        let own = self.host().as_bytes();
        match host.len().checked_sub(own.len()) {
            Some(0) => host.eq_ignore_ascii_case(own),
            Some(dot) => host[dot - 1] == b'.' && host[dot..].eq_ignore_ascii_case(own),
            None => false,
        }
    }
}

/// Fails startup when an origin the dashboard trusts with its cookie (`CORS_ALLOWED_ORIGINS`) is
/// a preview's: a previewed app would then write to the API as the user.
pub(crate) fn validate_trusted_origins(
    domain: Option<&PreviewDomain>,
    trusted_origins: &[String],
) -> Result<(), String> {
    let Some(domain) = domain else {
        return Ok(());
    };
    let preview = trusted_origins
        .iter()
        .find(|origin| origin_host(origin).is_some_and(|host| domain.covers_host(host)));
    match preview {
        Some(origin) => Err(format!(
            "CORS_ALLOWED_ORIGINS lists `{origin}`, which is under PREVIEW_BASE_DOMAIN `{}`: a \
             previewed app must never be trusted by the dashboard",
            domain.authority()
        )),
        None => Ok(()),
    }
}

/// The host of an origin (`scheme://host[:port]`), without its port.
fn origin_host(origin: &str) -> Option<&str> {
    let (_, authority) = origin.split_once("://")?;
    let authority = authority.split('/').next()?;
    if authority.starts_with('[') {
        return authority.split_once(']').map(|(host, _)| &host[1..]);
    }
    Some(authority.split(':').next().unwrap_or(authority))
}

fn invalid(raw: &str, reason: &str) -> String {
    format!("PREVIEW_BASE_DOMAIN `{raw}` is invalid: {reason}")
}

fn is_localhost(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost")
}

/// A DNS name that can carry one more label in front: labels of letters, digits and inner
/// hyphens, not an IP address (which has no subdomains).
fn valid_host(host: &str) -> Result<(), &'static str> {
    if host.is_empty() || host.len() + PREVIEW_LABEL_ROOM > MAX_HOST_LEN {
        return Err("the domain must be a host name short enough to put a preview label in front");
    }
    let labels: Vec<&str> = host.split('.').collect();
    let label_ok = |label: &&str| {
        (1..=MAX_LABEL_LEN).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    if !labels.iter().all(label_ok) {
        return Err("the domain must be a host name, like preview.example.com, with no path");
    }
    if labels
        .iter()
        .all(|label| label.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("the domain must be a host name, not an IP address");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_domain_is_https_unless_it_is_localhost() {
        let prod = PreviewDomain::parse("Preview.App.Example.com").unwrap();
        assert_eq!(
            (prod.scheme(), prod.authority()),
            ("https", "preview.app.example.com")
        );
        assert!(prod.is_https());
        let local = PreviewDomain::parse("preview.localhost:8082").unwrap();
        assert_eq!(
            (local.scheme(), local.authority(), local.host()),
            ("http", "preview.localhost:8082", "preview.localhost")
        );
        assert!(!local.is_https());
    }

    #[test]
    fn an_explicit_scheme_wins() {
        let plain = PreviewDomain::parse("http://preview.internal:9000/").unwrap();
        assert_eq!(
            (plain.scheme(), plain.authority()),
            ("http", "preview.internal:9000")
        );
        let tls = PreviewDomain::parse("https://preview.localhost").unwrap();
        assert_eq!(tls.scheme(), "https");
    }

    #[test]
    fn what_is_not_a_domain_is_refused() {
        for raw in [
            "",
            "ftp://preview.example.com",
            "preview.example.com/path",
            "preview..example.com",
            "-preview.example.com",
            "preview_example.com",
            "10.0.0.1",
            "preview.example.com:0",
            "preview.example.com:99999",
            "preview.example.com:",
            &format!("{}.com", "a".repeat(200)),
        ] {
            assert!(PreviewDomain::parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn the_domain_covers_itself_and_its_subdomains_only() {
        let domain = PreviewDomain::parse("preview.example.com").unwrap();
        assert!(domain.covers_host("preview.example.com"));
        assert!(domain.covers_host("abc-5173.Preview.Example.com"));
        assert!(domain.covers_host("a.b.preview.example.com."));
        assert!(!domain.covers_host("example.com"));
        assert!(!domain.covers_host("evilpreview.example.com"));
        assert!(!domain.covers_host("preview.example.com.evil.net"));
    }

    #[test]
    fn a_trusted_origin_under_the_preview_domain_fails_startup() {
        let domain = PreviewDomain::parse("preview.app.example.com").unwrap();
        let trusted = |origins: &[&str]| {
            let origins: Vec<String> = origins.iter().map(|o| (*o).to_owned()).collect();
            validate_trusted_origins(Some(&domain), &origins)
        };
        assert!(trusted(&["https://app.example.com", "http://localhost:5173"]).is_ok());
        assert!(trusted(&["https://abc-3000.preview.app.example.com"]).is_err());
        assert!(trusted(&["http://preview.app.example.com:8443"]).is_err());
        assert!(validate_trusted_origins(None, &["https://x".to_owned()]).is_ok());
    }
}

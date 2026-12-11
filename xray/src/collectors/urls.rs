//! Reading `http(s)://` addresses out of string literals, for the rules about
//! where an agent's calls go.

/// The host and path of an `http://` or `https://` string, or `None` for any
/// other string.
pub(crate) fn host_and_path(s: &str) -> Option<(&str, &str)> {
    let rest = s
        .strip_prefix("http://")
        .or_else(|| s.strip_prefix("https://"))?;
    let (authority, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    (!host.is_empty()).then_some((host, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_host_and_path() {
        assert_eq!(
            host_and_path("https://api.openai.com/v1/chat"),
            Some(("api.openai.com", "/v1/chat"))
        );
        assert_eq!(
            host_and_path("http://user:pw@weather-agent:8000"),
            Some(("weather-agent", ""))
        );
        assert_eq!(host_and_path("/data/x"), None);
        assert_eq!(host_and_path("http://"), None);
    }
}

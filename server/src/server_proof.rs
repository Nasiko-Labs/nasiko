//! `/health`, and the server's proof that it holds `SERVER_PROOF_KEY`.
//!
//! A client that started this server with a key (the desktop app, for its local stack) sends a random
//! challenge in [`CHALLENGE_HEADER`] and checks [`PROOF_HEADER`] before it sends credentials: whatever else
//! answers on the server's port (another program that took it while the server was down) cannot compute
//! the proof. The key never crosses the wire. Without a configured key, or without a challenge, `/health`
//! answers as it always has.

use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, Mac};
use sha2::Sha256;

pub const CHALLENGE_HEADER: &str = "x-nasiko-proof-challenge";
pub const PROOF_HEADER: &str = "x-nasiko-proof";

/// Longest challenge answered. A client sends 32 hex characters.
const MAX_CHALLENGE_LEN: usize = 128;

pub async fn health(key: Option<String>, headers: HeaderMap) -> Response {
    let challenge = headers
        .get(CHALLENGE_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|c| !c.is_empty() && c.len() <= MAX_CHALLENGE_LEN);
    let mut resp = "ok".into_response();
    if let (Some(key), Some(challenge)) = (key.as_deref(), challenge)
        && let Some(v) = proof(key, challenge).and_then(|p| HeaderValue::from_str(&p).ok())
    {
        resp.headers_mut().insert(PROOF_HEADER, v);
    }
    resp
}

/// Hex HMAC-SHA256 of `challenge` under `key`. HMAC takes a key of any length, so `None` never happens in
/// practice; the response then just carries no proof, which the client refuses.
pub fn proof(key: &str, challenge: &str) -> Option<String> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key.as_bytes()).ok()?;
    mac.update(challenge.as_bytes());
    Some(hex::encode(mac.finalize().into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn challenged(c: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(CHALLENGE_HEADER, HeaderValue::from_str(c).unwrap());
        h
    }

    #[tokio::test]
    async fn a_server_with_a_key_answers_the_challenge_with_its_proof() {
        let resp = health(Some("k".repeat(32)), challenged("abc")).await;
        assert_eq!(
            resp.headers()[PROOF_HEADER],
            proof(&"k".repeat(32), "abc").unwrap()
        );
        assert_ne!(proof(&"k".repeat(32), "abc"), proof(&"j".repeat(32), "abc"));
        assert_ne!(proof(&"k".repeat(32), "abc"), proof(&"k".repeat(32), "abd"));
    }

    #[tokio::test]
    async fn without_a_key_or_a_challenge_health_is_unchanged() {
        for resp in [
            health(None, challenged("abc")).await,
            health(Some("k".into()), HeaderMap::new()).await,
            health(
                Some("k".into()),
                challenged(&"c".repeat(MAX_CHALLENGE_LEN + 1)),
            )
            .await,
        ] {
            assert!(resp.status().is_success());
            assert!(resp.headers().get(PROOF_HEADER).is_none());
        }
    }

    #[test]
    fn the_proof_is_hmac_sha256() {
        // RFC 4231 test case 2.
        assert_eq!(
            proof("Jefe", "what do ya want for nothing?").as_deref(),
            Some("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
    }
}

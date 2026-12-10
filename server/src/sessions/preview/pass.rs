//! A preview's credentials. A *ticket* rides in the entry URL: good for [`TICKET_TTL_SECS`] and
//! spent on first use. A *pass* is what a ticket is traded for, the preview host's cookie, good
//! for [`PASS_TTL_SECS`]. Both name one user, session and port, and are
//! `base64url(json).base64url(HMAC-SHA256)` under a key derived from `AGENT_JWT_SECRET`, the
//! secret that already signs a session's sandbox and shim credentials.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use uuid::Uuid;

use super::site::Site;

/// How long an entry URL can be opened.
pub(super) const TICKET_TTL_SECS: i64 = 60;
/// How long a preview stays open in a browser before the user opens it from Nasiko again.
pub(super) const PASS_TTL_SECS: i64 = 8 * 3600;
/// Separates the preview key from every other use of the secret.
const KEY_CONTEXT: &[u8] = b"nasiko-preview-pass-v1";

/// The key tickets and passes are signed with.
#[derive(Clone)]
pub(super) struct PassKey(Vec<u8>);

impl PassKey {
    /// `HMAC-SHA256(secret, context)`: a key of its own, so a preview credential can never pass
    /// for any other value signed with the secret. (HMAC takes a key of any length, so `None`
    /// is only the type's.)
    pub(super) fn derive(secret: &str) -> Option<Self> {
        let mut mac = hmac_with(secret.as_bytes())?;
        mac.update(KEY_CONTEXT);
        Some(Self(mac.finalize().into_bytes().to_vec()))
    }

    fn mac(&self) -> Option<Hmac<Sha256>> {
        hmac_with(&self.0)
    }
}

fn hmac_with(key: &[u8]) -> Option<Hmac<Sha256>> {
    <Hmac<Sha256> as Mac>::new_from_slice(key).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Ticket,
    Pass,
}

/// What a preview credential lets in: one user to one session's port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Grantee {
    pub(super) user: Uuid,
    /// The session id as stored (a client-minted contextId need not be a UUID).
    pub(super) session: String,
    /// The session's sandbox id, which the preview's host names.
    pub(super) sandbox: Uuid,
    pub(super) port: u16,
}

impl Grantee {
    /// Whether this is a grant for `site`.
    pub(super) fn is_for(&self, site: &Site) -> bool {
        self.sandbox == site.sandbox && self.port == site.port
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Grant {
    kind: Kind,
    #[serde(flatten)]
    grantee: Grantee,
    /// Unix seconds after which it is refused.
    exp: i64,
    /// A ticket's one-time id; a pass has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
}

/// A ticket for `grantee`, valid from `now` for [`TICKET_TTL_SECS`], with a one-time id of its
/// own.
pub(super) fn issue_ticket(key: &PassKey, grantee: Grantee, now: i64) -> Option<String> {
    let grant = Grant {
        kind: Kind::Ticket,
        grantee,
        exp: now + TICKET_TTL_SECS,
        nonce: Some(Uuid::new_v4().simple().to_string()),
    };
    seal(key, &grant)
}

/// A valid ticket's grantee and one-time id, or `None` (forged, expired, or not a ticket).
pub(super) fn open_ticket(key: &PassKey, token: &str, now: i64) -> Option<(Grantee, String)> {
    let grant = open(key, token, Kind::Ticket, now)?;
    Some((grant.grantee, grant.nonce?))
}

/// A pass for `grantee`, valid from `now` for [`PASS_TTL_SECS`].
pub(super) fn issue_pass(key: &PassKey, grantee: Grantee, now: i64) -> Option<String> {
    seal(
        key,
        &Grant {
            kind: Kind::Pass,
            grantee,
            exp: now + PASS_TTL_SECS,
            nonce: None,
        },
    )
}

/// A valid pass's grantee, or `None` (forged, expired, or not a pass).
pub(super) fn open_pass(key: &PassKey, token: &str, now: i64) -> Option<Grantee> {
    open(key, token, Kind::Pass, now).map(|grant| grant.grantee)
}

fn seal(key: &PassKey, grant: &Grant) -> Option<String> {
    let payload = serde_json::to_vec(grant).ok()?;
    let mut mac = key.mac()?;
    mac.update(&payload);
    Some(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&payload),
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    ))
}

/// The grant `token` carries, when its signature holds (checked in constant time), it is of
/// `kind`, and it has not expired at `now`.
fn open(key: &PassKey, token: &str, kind: Kind, now: i64) -> Option<Grant> {
    let (payload, signature) = token.split_once('.')?;
    let payload = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    let mut mac = key.mac()?;
    mac.update(&payload);
    mac.verify_slice(&signature).ok()?;
    let grant: Grant = serde_json::from_slice(&payload).ok()?;
    (grant.kind == kind && now < grant.exp).then_some(grant)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn grantee() -> Grantee {
        Grantee {
            user: Uuid::new_v4(),
            session: "ctx-1".into(),
            sandbox: Uuid::new_v4(),
            port: 5173,
        }
    }

    fn key() -> PassKey {
        PassKey::derive("agent-jwt-secret").unwrap()
    }

    #[test]
    fn a_ticket_opens_until_it_expires_and_carries_a_one_time_id() {
        let who = grantee();
        let ticket = issue_ticket(&key(), who.clone(), NOW).unwrap();
        let (opened, nonce) = open_ticket(&key(), &ticket, NOW + 59).unwrap();
        assert_eq!(opened, who);
        assert_eq!(nonce.len(), 32);
        assert!(open_ticket(&key(), &ticket, NOW + TICKET_TTL_SECS).is_none());
        let again = issue_ticket(&key(), who, NOW).unwrap();
        assert_ne!(
            open_ticket(&key(), &again, NOW).unwrap().1,
            nonce,
            "every ticket is its own"
        );
    }

    #[test]
    fn a_pass_lasts_eight_hours() {
        let who = grantee();
        let pass = issue_pass(&key(), who.clone(), NOW).unwrap();
        assert_eq!(open_pass(&key(), &pass, NOW + PASS_TTL_SECS - 1), Some(who));
        assert_eq!(open_pass(&key(), &pass, NOW + PASS_TTL_SECS), None);
    }

    #[test]
    fn a_ticket_is_no_pass_and_a_pass_no_ticket() {
        let ticket = issue_ticket(&key(), grantee(), NOW).unwrap();
        assert!(open_pass(&key(), &ticket, NOW).is_none());
        let pass = issue_pass(&key(), grantee(), NOW).unwrap();
        assert!(open_ticket(&key(), &pass, NOW).is_none());
    }

    #[test]
    fn a_tampered_or_foreign_credential_is_refused() {
        let pass = issue_pass(&key(), grantee(), NOW).unwrap();
        let foreign = PassKey::derive("another-secret").unwrap();
        assert!(open_pass(&foreign, &pass, NOW).is_none());

        let (payload, signature) = pass.split_once('.').unwrap();
        let mut grant: Grant =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        grant.grantee.port = 3000;
        let forged = format!(
            "{}.{signature}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&grant).unwrap())
        );
        assert!(open_pass(&key(), &forged, NOW).is_none());
        for junk in ["", ".", "abc", "abc.def", &format!("{payload}.")] {
            assert!(open_pass(&key(), junk, NOW).is_none(), "{junk}");
        }
    }

    #[test]
    fn a_grant_is_for_the_site_of_its_session_and_port_only() {
        let who = grantee();
        let site = Site {
            sandbox: who.sandbox,
            port: who.port,
        };
        assert!(who.is_for(&site));
        assert!(!who.is_for(&Site { port: 3000, ..site }));
        assert!(!who.is_for(&Site {
            sandbox: Uuid::new_v4(),
            ..site
        }));
    }
}

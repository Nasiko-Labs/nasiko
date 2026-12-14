//! Attested decisions: what a paired phone signs, and how the server checks it.
//!
//! A mobile approval is two things bound together: *which request* (its
//! [`request_hash`], a digest of everything the phone rendered) and *what was
//! decided* (the [`DecisionPayload`]), signed by a P-256 key that lives in the
//! phone's secure hardware (the platform decides what unlocks it; see
//! ui/docs/adr/0002-mobile-host.md, "Signed-device approval"). The server verifies the
//! signature against the public key registered at pairing, then applies the
//! decision through the ordinary one-shot resolve. Replay is harmless by
//! construction: the payload names one `request_id`, and a request resolves at
//! most once.

use base64::prelude::*;
use chrono::{DateTime, SecondsFormat, Utc};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::canonical::{canonical_json, sha256_b64url};
use crate::types::HitlRequest;

/// Version tag of both the request-hash input and the decision payload.
/// Bump when a covered field is added or removed; old clients then fail
/// verification instead of silently signing a different document.
pub const ATTEST_VERSION: &str = "1";
/// `purpose` of a decision payload; a refresh proof uses [`PURPOSE_REFRESH`].
pub const PURPOSE_RESOLVE: &str = "hitl.resolve";
/// `purpose` of the proof a device sends to renew its token.
pub const PURPOSE_REFRESH: &str = "device.refresh";
/// `purpose` of a phone's signed replacement of a custom provider's API key.
pub const PURPOSE_PROVIDER_KEY: &str = "provider.key";

/// RFC 3339 with microseconds and a literal `Z` — the one timestamp spelling
/// every hashed document uses, so a reader does not depend on serde's
/// default `DateTime` format.
pub fn hashed_timestamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// Everything about a request a person could act on, as one canonical
/// document (see `canonical_json`), hashed. Returned on every request DTO so
/// the phone can bind its signature to exactly this; recomputed at resolve
/// time so a request that changed since it was listed is refused.
///
/// Covered, in canonical key order: `agent_id`, `arguments_hash`,
/// `connector_id`, `context_id`, `created_at`, `expires_at`, `id`, `kind`,
/// `origin`, `owner_user_id`, `question`, `task_id`, `tool_name`, `v`.
/// Deliberately *not* covered: `status`, `resume_*`, `human_response`,
/// `resolved_*`, `updated_at`, `consumed_at` — they change as the request is
/// handled and would break the hash without changing what was asked.
pub fn request_hash(row: &HitlRequest) -> String {
    let doc = request_hash_document(row);
    sha256_b64url(canonical_json(&doc).as_bytes())
}

/// The exact document [`request_hash`] digests. Public so a client-side
/// implementation (and the tests pinning the format) can be checked against it.
pub fn request_hash_document(row: &HitlRequest) -> Value {
    json!({
        "v": ATTEST_VERSION,
        "id": row.id,
        "kind": row.kind.as_str(),
        "origin": row.origin.as_str(),
        "agent_id": row.agent_id,
        "owner_user_id": row.owner_user_id,
        "task_id": row.task_id,
        "context_id": row.context_id,
        "connector_id": row.connector_id,
        "tool_name": row.tool_name,
        "arguments_hash": row.arguments_hash,
        "question": row.question,
        "created_at": hashed_timestamp(row.created_at),
        "expires_at": row.expires_at.map(hashed_timestamp),
    })
}

/// The document a phone signs when it decides a request. String-valued
/// throughout, so its canonical form is identical in every JSON library.
///
/// `signed_at` is kept as the client's own string rather than re-formatted:
/// the signature covers the bytes the client produced, and the server only
/// needs to parse it to check freshness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionPayload {
    pub v: String,
    pub purpose: String,
    pub request_id: Uuid,
    pub request_hash: String,
    /// `approve` | `reject` (tool approvals), `answer` (input), `auth`
    /// (auth-required confirm).
    pub decision: String,
    /// Grant scope on an approval (`once` | `session`); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// `sha256_b64url(canonical_json(answer))` for `answer` decisions, so the
    /// signature covers the text the person typed; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_hash: Option<String>,
    pub user_id: Uuid,
    pub device_id: Uuid,
    pub signed_at: String,
}

impl DecisionPayload {
    /// The bytes the phone signed.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let value = serde_json::to_value(self).expect("a string-valued struct always serializes");
        canonical_json(&value).into_bytes()
    }
}

/// `answer_hash` for an `input_required` decision over the resolve body's
/// `answer` JSON (a string or an array of strings) plus `custom_answer`.
pub fn answer_hash(answer: &Value, custom_answer: Option<&str>) -> String {
    let doc = json!({ "answer": answer, "custom_answer": custom_answer });
    sha256_b64url(canonical_json(&doc).as_bytes())
}

/// A decision as the phone submits it: the payload it signed and the DER
/// ECDSA signature its secure hardware produced.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SignedDecision {
    pub payload: DecisionPayload,
    /// `base64` (standard, padded) of the DER-encoded ECDSA-SHA256 signature.
    pub signature: String,
}

/// What the server expects the signed payload to say, built from the request
/// row, the resolve body and the caller's device-bound session.
#[derive(Debug, Clone)]
pub struct ExpectedDecision {
    pub request_id: Uuid,
    pub request_hash: String,
    pub decision: String,
    pub scope: Option<String>,
    pub answer_hash: Option<String>,
    pub user_id: Uuid,
    pub device_id: Uuid,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AttestError {
    /// The signed payload says something other than what the request body
    /// asks for, or names another request, person or device.
    #[error("signed payload does not match the request: {0}")]
    PayloadMismatch(&'static str),
    /// `signed_at` is unparseable or outside the freshness window.
    #[error("signed_at is not within the accepted window")]
    Stale,
    /// The registered public key is not a valid P-256 SubjectPublicKeyInfo.
    #[error("registered device key is unusable")]
    BadKey,
    /// The signature is malformed or does not verify.
    #[error("signature does not verify against the registered device key")]
    BadSignature,
}

/// Verifies a signed decision end to end: payload fields against
/// `expected`, freshness of `signed_at` within `max_skew` of `now`, and the
/// ECDSA-SHA256 signature against `pubkey_spki_der`.
pub fn verify_decision(
    signed: &SignedDecision,
    expected: &ExpectedDecision,
    pubkey_spki_der: &[u8],
    now: DateTime<Utc>,
    max_skew: chrono::Duration,
) -> Result<(), AttestError> {
    let p = &signed.payload;
    if p.v != ATTEST_VERSION {
        return Err(AttestError::PayloadMismatch("v"));
    }
    if p.purpose != PURPOSE_RESOLVE {
        return Err(AttestError::PayloadMismatch("purpose"));
    }
    if p.request_id != expected.request_id {
        return Err(AttestError::PayloadMismatch("request_id"));
    }
    if p.request_hash != expected.request_hash {
        return Err(AttestError::PayloadMismatch("request_hash"));
    }
    if p.decision != expected.decision {
        return Err(AttestError::PayloadMismatch("decision"));
    }
    if p.scope != expected.scope {
        return Err(AttestError::PayloadMismatch("scope"));
    }
    if p.answer_hash != expected.answer_hash {
        return Err(AttestError::PayloadMismatch("answer_hash"));
    }
    if p.user_id != expected.user_id {
        return Err(AttestError::PayloadMismatch("user_id"));
    }
    if p.device_id != expected.device_id {
        return Err(AttestError::PayloadMismatch("device_id"));
    }
    check_fresh(&p.signed_at, now, max_skew)?;
    verify_signature(pubkey_spki_der, &p.canonical_bytes(), &signed.signature)
}

/// The document a device signs to renew its token: proves it still holds the
/// key the token was bound to. Replay-bounded by `signed_at` and by the old
/// token being revoked on success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshPayload {
    pub v: String,
    pub purpose: String,
    pub device_id: Uuid,
    pub signed_at: String,
}

impl RefreshPayload {
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let value = serde_json::to_value(self).expect("a string-valued struct always serializes");
        canonical_json(&value).into_bytes()
    }
}

/// Verifies a refresh proof for `device_id`.
pub fn verify_refresh(
    payload: &RefreshPayload,
    signature_b64: &str,
    device_id: Uuid,
    pubkey_spki_der: &[u8],
    now: DateTime<Utc>,
    max_skew: chrono::Duration,
) -> Result<(), AttestError> {
    if payload.v != ATTEST_VERSION {
        return Err(AttestError::PayloadMismatch("v"));
    }
    if payload.purpose != PURPOSE_REFRESH {
        return Err(AttestError::PayloadMismatch("purpose"));
    }
    if payload.device_id != device_id {
        return Err(AttestError::PayloadMismatch("device_id"));
    }
    check_fresh(&payload.signed_at, now, max_skew)?;
    verify_signature(pubkey_spki_der, &payload.canonical_bytes(), signature_b64)
}

fn check_fresh(
    signed_at: &str,
    now: DateTime<Utc>,
    max_skew: chrono::Duration,
) -> Result<(), AttestError> {
    let at = DateTime::parse_from_rfc3339(signed_at)
        .map_err(|_| AttestError::Stale)?
        .with_timezone(&Utc);
    let delta = (now - at).abs();
    if delta > max_skew {
        return Err(AttestError::Stale);
    }
    Ok(())
}

/// What a phone signs to replace a custom provider's API key: which provider,
/// a digest of the new key (the key itself is never in the signed document,
/// so a stored or logged payload does not carry the secret), who and which
/// device. Replaying it within the freshness window can only set the same key
/// again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderKeyPayload {
    pub v: String,
    pub purpose: String,
    pub provider_id: Uuid,
    /// [`key_hash`] of the new key.
    pub key_hash: String,
    pub user_id: Uuid,
    pub device_id: Uuid,
    pub signed_at: String,
}

impl ProviderKeyPayload {
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let value = serde_json::to_value(self).expect("a string-valued struct always serializes");
        canonical_json(&value).into_bytes()
    }
}

/// `sha256_b64url` of the key as it will be stored (surrounding whitespace
/// trimmed, as the provider endpoints trim it).
pub fn key_hash(api_key: &str) -> String {
    sha256_b64url(api_key.trim().as_bytes())
}

/// Verifies a signed key replacement: the payload names this provider, this
/// key, this person and this device, `signed_at` is fresh, and the signature
/// verifies against the device's registered key.
#[allow(clippy::too_many_arguments)]
pub fn verify_provider_key(
    payload: &ProviderKeyPayload,
    signature_b64: &str,
    provider_id: Uuid,
    api_key: &str,
    user_id: Uuid,
    device_id: Uuid,
    pubkey_spki_der: &[u8],
    now: DateTime<Utc>,
    max_skew: chrono::Duration,
) -> Result<(), AttestError> {
    if payload.v != ATTEST_VERSION {
        return Err(AttestError::PayloadMismatch("v"));
    }
    if payload.purpose != PURPOSE_PROVIDER_KEY {
        return Err(AttestError::PayloadMismatch("purpose"));
    }
    if payload.provider_id != provider_id {
        return Err(AttestError::PayloadMismatch("provider_id"));
    }
    if payload.key_hash != key_hash(api_key) {
        return Err(AttestError::PayloadMismatch("key_hash"));
    }
    if payload.user_id != user_id {
        return Err(AttestError::PayloadMismatch("user_id"));
    }
    if payload.device_id != device_id {
        return Err(AttestError::PayloadMismatch("device_id"));
    }
    check_fresh(&payload.signed_at, now, max_skew)?;
    verify_signature(pubkey_spki_der, &payload.canonical_bytes(), signature_b64)
}

/// ECDSA-SHA256 over `message` with a DER signature, against a P-256
/// SubjectPublicKeyInfo.
pub fn verify_signature(
    pubkey_spki_der: &[u8],
    message: &[u8],
    signature_b64: &str,
) -> Result<(), AttestError> {
    let key =
        VerifyingKey::from_public_key_der(pubkey_spki_der).map_err(|_| AttestError::BadKey)?;
    let der = BASE64_STANDARD
        .decode(signature_b64)
        .map_err(|_| AttestError::BadSignature)?;
    let sig = Signature::from_der(&der).map_err(|_| AttestError::BadSignature)?;
    key.verify(message, &sig)
        .map_err(|_| AttestError::BadSignature)
}

/// `base64url(sha256(spki_der))`: how a registered key is named in the chain
/// and in device listings.
pub fn key_fingerprint(pubkey_spki_der: &[u8]) -> String {
    sha256_b64url(pubkey_spki_der)
}

/// Parses and re-encodes a registered key so only a well-formed P-256 SPKI is
/// ever stored. Returns the DER bytes.
pub fn parse_pubkey_spki(spki_der: &[u8]) -> Result<Vec<u8>, AttestError> {
    VerifyingKey::from_public_key_der(spki_der).map_err(|_| AttestError::BadKey)?;
    Ok(spki_der.to_vec())
}

#[cfg(test)]
pub(crate) mod test_keys {
    //! A fixed P-256 key pair for tests: hermetic (no RNG), and the public
    //! half is exactly what a phone would register (SPKI DER).
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};
    use p256::pkcs8::EncodePublicKey;

    pub fn signing_key() -> SigningKey {
        let mut bytes = [0u8; 32];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        SigningKey::from_slice(&bytes).expect("a fixed non-zero scalar is a valid key")
    }

    pub fn other_signing_key() -> SigningKey {
        SigningKey::from_slice(&[0x42u8; 32]).expect("valid scalar")
    }

    pub fn spki_der(key: &SigningKey) -> Vec<u8> {
        key.verifying_key()
            .to_public_key_der()
            .expect("encode")
            .into_vec()
    }

    pub fn sign_b64(key: &SigningKey, message: &[u8]) -> String {
        use base64::prelude::*;
        let sig: Signature = key.sign(message);
        BASE64_STANDARD.encode(sig.to_der())
    }
}

#[cfg(test)]
mod provider_key_tests {
    use super::test_keys::*;
    use super::*;
    use chrono::TimeZone;

    fn ids() -> (Uuid, Uuid, Uuid) {
        (
            Uuid::parse_str("44444444-4444-4444-8444-444444444444").unwrap(),
            Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap(),
            Uuid::parse_str("55555555-5555-4555-8555-555555555555").unwrap(),
        )
    }

    fn payload(key: &str) -> ProviderKeyPayload {
        let (provider, user, device) = ids();
        ProviderKeyPayload {
            v: ATTEST_VERSION.into(),
            purpose: PURPOSE_PROVIDER_KEY.into(),
            provider_id: provider,
            key_hash: key_hash(key),
            user_id: user,
            device_id: device,
            signed_at: "2026-12-14T10:00:00Z".into(),
        }
    }

    fn check(p: &ProviderKeyPayload, sig: &str, key: &str) -> Result<(), AttestError> {
        let (provider, user, device) = ids();
        let now = Utc.with_ymd_and_hms(2026, 12, 14, 10, 1, 0).unwrap();
        verify_provider_key(
            p,
            sig,
            provider,
            key,
            user,
            device,
            &spki_der(&signing_key()),
            now,
            chrono::Duration::minutes(5),
        )
    }

    #[test]
    fn the_signed_document_names_the_key_by_its_hash_only() {
        let p = payload("sk-new");
        let doc = String::from_utf8(p.canonical_bytes()).unwrap();
        assert!(!doc.contains("sk-new"), "{doc}");
        assert!(doc.starts_with(r#"{"device_id":"#), "keys sorted: {doc}");
        assert_eq!(
            key_hash("  sk-new\n"),
            key_hash("sk-new"),
            "trimmed like the endpoints"
        );
        // The phone app pins the same bytes in its own tests, so both sides must change together.
        assert_eq!(
            key_hash("sk-new"),
            "jamn7-5RzoYV_kD4kbsz7Q2hcq-rIkrkw_Q03tvfz-M"
        );
        assert_eq!(
            doc,
            concat!(
                r#"{"device_id":"55555555-5555-4555-8555-555555555555","#,
                r#""key_hash":"jamn7-5RzoYV_kD4kbsz7Q2hcq-rIkrkw_Q03tvfz-M","#,
                r#""provider_id":"44444444-4444-4444-8444-444444444444","purpose":"provider.key","#,
                r#""signed_at":"2026-12-14T10:00:00Z","user_id":"33333333-3333-4333-8333-333333333333","v":"1"}"#
            )
        );
    }

    #[test]
    fn a_key_signed_by_the_device_verifies_and_anything_else_is_refused() {
        let p = payload("sk-new");
        let sig = sign_b64(&signing_key(), &p.canonical_bytes());
        assert_eq!(check(&p, &sig, "sk-new"), Ok(()));
        assert_eq!(
            check(&p, &sig, "sk-other"),
            Err(AttestError::PayloadMismatch("key_hash")),
            "a signature for one key does not carry another"
        );
        let other = sign_b64(&other_signing_key(), &p.canonical_bytes());
        assert_eq!(check(&p, &other, "sk-new"), Err(AttestError::BadSignature));
        let mut hitl = p.clone();
        hitl.purpose = PURPOSE_RESOLVE.into();
        let sig = sign_b64(&signing_key(), &hitl.canonical_bytes());
        assert_eq!(
            check(&hitl, &sig, "sk-new"),
            Err(AttestError::PayloadMismatch("purpose"))
        );
        let mut old = p.clone();
        old.signed_at = "2026-12-14T09:00:00Z".into();
        let sig = sign_b64(&signing_key(), &old.canonical_bytes());
        assert_eq!(check(&old, &sig, "sk-new"), Err(AttestError::Stale));
    }
}

#[cfg(test)]
mod tests {
    use super::test_keys::*;
    use super::*;
    use crate::types::{HitlKind, HitlOrigin, HitlStatus, ResumeStatus};
    use chrono::TimeZone;

    fn fixed_row() -> HitlRequest {
        HitlRequest {
            id: Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap(),
            kind: HitlKind::ToolApproval,
            origin: HitlOrigin::McpTool,
            status: HitlStatus::Pending,
            resume_status: ResumeStatus::NotStarted,
            agent_id: Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap(),
            owner_user_id: Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap(),
            resolved_by: None,
            task_id: None,
            context_id: Some("ctx-1".into()),
            chat_session_id: None,
            maf_execution_id: None,
            maf_step_index: None,
            connector_id: Some(Uuid::parse_str("44444444-4444-4444-8444-444444444444").unwrap()),
            tool_name: Some("send_wire_transfer".into()),
            arguments_hash: Some("abc".into()),
            consumed_at: None,
            question: json!({"tool_name": "send_wire_transfer", "args": {"amount": 10, "to": "x"}}),
            human_response: None,
            resume_state: json!({}),
            resume_claimed_at: None,
            resume_dispatch_attempts: 0,
            resume_last_error: None,
            created_at: Utc.with_ymd_and_hms(2026, 11, 4, 10, 0, 0).unwrap(),
            updated_at: Utc.with_ymd_and_hms(2026, 11, 4, 10, 0, 0).unwrap(),
            expires_at: Some(Utc.with_ymd_and_hms(2026, 11, 11, 10, 0, 0).unwrap()),
            resolved_at: None,
        }
    }

    /// Pins the hashed document byte for byte: a client implementation can be
    /// checked against this string, and any change to the covered fields
    /// shows up here first.
    #[test]
    fn request_hash_document_is_pinned() {
        let doc = canonical_json(&request_hash_document(&fixed_row()));
        assert_eq!(
            doc,
            concat!(
                r#"{"agent_id":"22222222-2222-4222-8222-222222222222","arguments_hash":"abc","#,
                r#""connector_id":"44444444-4444-4444-8444-444444444444","context_id":"ctx-1","#,
                r#""created_at":"2026-11-04T10:00:00.000000Z","expires_at":"2026-11-11T10:00:00.000000Z","#,
                r#""id":"11111111-1111-4111-8111-111111111111","kind":"tool_approval","origin":"mcp_tool","#,
                r#""owner_user_id":"33333333-3333-4333-8333-333333333333","#,
                r#""question":{"args":{"amount":10,"to":"x"},"tool_name":"send_wire_transfer"},"#,
                r#""task_id":null,"tool_name":"send_wire_transfer","v":"1"}"#
            )
        );
    }

    #[test]
    fn request_hash_ignores_handling_state_but_not_content() {
        let base = fixed_row();
        let hash = request_hash(&base);

        let mut handled = base.clone();
        handled.status = HitlStatus::Resolved;
        handled.resolved_by = Some(Uuid::new_v4());
        handled.human_response = Some(json!({"decision": "approve"}));
        handled.resume_dispatch_attempts = 3;
        handled.updated_at = Utc::now();
        assert_eq!(
            request_hash(&handled),
            hash,
            "handling state is not covered"
        );

        let mut changed = base.clone();
        changed.question["args"]["amount"] = json!(11);
        assert_ne!(request_hash(&changed), hash, "the question is covered");

        let mut other_tool = base;
        other_tool.tool_name = Some("delete_everything".into());
        assert_ne!(request_hash(&other_tool), hash, "the tool is covered");
    }

    fn payload(row: &HitlRequest, device: Uuid, signed_at: &str) -> DecisionPayload {
        DecisionPayload {
            v: ATTEST_VERSION.into(),
            purpose: PURPOSE_RESOLVE.into(),
            request_id: row.id,
            request_hash: request_hash(row),
            decision: "approve".into(),
            scope: Some("once".into()),
            answer_hash: None,
            user_id: row.owner_user_id,
            device_id: device,
            signed_at: signed_at.into(),
        }
    }

    fn expected(row: &HitlRequest, device: Uuid) -> ExpectedDecision {
        ExpectedDecision {
            request_id: row.id,
            request_hash: request_hash(row),
            decision: "approve".into(),
            scope: Some("once".into()),
            answer_hash: None,
            user_id: row.owner_user_id,
            device_id: device,
        }
    }

    #[test]
    fn decision_payload_canonical_form_is_pinned() {
        let row = fixed_row();
        let device = Uuid::parse_str("55555555-5555-4555-8555-555555555555").unwrap();
        let bytes = payload(&row, device, "2026-11-04T10:12:03Z").canonical_bytes();
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(
            text,
            format!(
                concat!(
                    r#"{{"decision":"approve","device_id":"55555555-5555-4555-8555-555555555555","#,
                    r#""purpose":"hitl.resolve","request_hash":"{}","#,
                    r#""request_id":"11111111-1111-4111-8111-111111111111","scope":"once","#,
                    r#""signed_at":"2026-11-04T10:12:03Z","#,
                    r#""user_id":"33333333-3333-4333-8333-333333333333","v":"1"}}"#
                ),
                request_hash(&row)
            )
        );
        assert!(
            !text.contains("answer_hash"),
            "absent optionals are omitted, not null"
        );
    }

    #[test]
    fn a_correctly_signed_decision_verifies() {
        let row = fixed_row();
        let device = Uuid::new_v4();
        let key = signing_key();
        let now = Utc.with_ymd_and_hms(2026, 11, 4, 10, 12, 10).unwrap();
        let p = payload(&row, device, "2026-11-04T10:12:03Z");
        let signed = SignedDecision {
            signature: sign_b64(&key, &p.canonical_bytes()),
            payload: p,
        };
        let r = verify_decision(
            &signed,
            &expected(&row, device),
            &spki_der(&key),
            now,
            chrono::Duration::minutes(5),
        );
        assert_eq!(r, Ok(()));
    }

    #[test]
    fn signature_by_another_key_is_refused() {
        let row = fixed_row();
        let device = Uuid::new_v4();
        let now = Utc.with_ymd_and_hms(2026, 11, 4, 10, 12, 10).unwrap();
        let p = payload(&row, device, "2026-11-04T10:12:03Z");
        let signed = SignedDecision {
            signature: sign_b64(&other_signing_key(), &p.canonical_bytes()),
            payload: p,
        };
        let r = verify_decision(
            &signed,
            &expected(&row, device),
            &spki_der(&signing_key()),
            now,
            chrono::Duration::minutes(5),
        );
        assert_eq!(r, Err(AttestError::BadSignature));
    }

    #[test]
    fn a_payload_that_differs_from_the_request_body_is_refused_before_crypto() {
        let row = fixed_row();
        let device = Uuid::new_v4();
        let key = signing_key();
        let now = Utc.with_ymd_and_hms(2026, 11, 4, 10, 12, 10).unwrap();
        let mut p = payload(&row, device, "2026-11-04T10:12:03Z");
        p.decision = "reject".into();
        let signed = SignedDecision {
            signature: sign_b64(&key, &p.canonical_bytes()),
            payload: p,
        };
        let r = verify_decision(
            &signed,
            &expected(&row, device),
            &spki_der(&key),
            now,
            chrono::Duration::minutes(5),
        );
        assert_eq!(r, Err(AttestError::PayloadMismatch("decision")));
    }

    #[test]
    fn a_stale_or_future_signed_at_is_refused() {
        let row = fixed_row();
        let device = Uuid::new_v4();
        let key = signing_key();
        let now = Utc.with_ymd_and_hms(2026, 11, 4, 10, 30, 0).unwrap();
        for at in ["2026-11-04T10:12:03Z", "2026-11-04T10:40:00Z", "not-a-time"] {
            let p = payload(&row, device, at);
            let signed = SignedDecision {
                signature: sign_b64(&key, &p.canonical_bytes()),
                payload: p,
            };
            let r = verify_decision(
                &signed,
                &expected(&row, device),
                &spki_der(&key),
                now,
                chrono::Duration::minutes(5),
            );
            assert_eq!(r, Err(AttestError::Stale), "signed_at={at}");
        }
    }

    #[test]
    fn a_tampered_payload_fails_the_signature() {
        let row = fixed_row();
        let device = Uuid::new_v4();
        let key = signing_key();
        let now = Utc.with_ymd_and_hms(2026, 11, 4, 10, 12, 10).unwrap();
        let p = payload(&row, device, "2026-11-04T10:12:03Z");
        let signature = sign_b64(&key, &p.canonical_bytes());
        // Signed as `once`, submitted as `session`: the body and payload agree
        // with each other, but not with what was signed.
        let mut tampered = p;
        tampered.scope = Some("session".into());
        let signed = SignedDecision {
            payload: tampered,
            signature,
        };
        let mut exp = expected(&row, device);
        exp.scope = Some("session".into());
        let r = verify_decision(
            &signed,
            &exp,
            &spki_der(&key),
            now,
            chrono::Duration::minutes(5),
        );
        assert_eq!(r, Err(AttestError::BadSignature));
    }

    #[test]
    fn refresh_proof_verifies_only_for_its_device() {
        let device = Uuid::new_v4();
        let key = signing_key();
        let now = Utc.with_ymd_and_hms(2026, 11, 4, 10, 0, 30).unwrap();
        let p = RefreshPayload {
            v: ATTEST_VERSION.into(),
            purpose: PURPOSE_REFRESH.into(),
            device_id: device,
            signed_at: "2026-11-04T10:00:00Z".into(),
        };
        let sig = sign_b64(&key, &p.canonical_bytes());
        let skew = chrono::Duration::minutes(5);
        assert_eq!(
            verify_refresh(&p, &sig, device, &spki_der(&key), now, skew),
            Ok(())
        );
        assert_eq!(
            verify_refresh(&p, &sig, Uuid::new_v4(), &spki_der(&key), now, skew),
            Err(AttestError::PayloadMismatch("device_id"))
        );
    }

    #[test]
    fn a_garbage_key_is_rejected_at_registration() {
        assert_eq!(parse_pubkey_spki(b"nope"), Err(AttestError::BadKey));
        assert!(parse_pubkey_spki(&spki_der(&signing_key())).is_ok());
    }
}

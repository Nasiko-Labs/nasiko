//! The approval chain: one append-only row per decided request, hash-linked
//! per agent.
//!
//! Every terminal transition of a `hitl_requests` row — a person's approve,
//! reject, answer or auth confirm, a cancel, or the expiry sweep — appends a
//! `hitl_decisions` row **in the same transaction** as the status change, so a
//! decision cannot exist without its record or the record without the
//! decision. Rows for one agent form a chain: each carries `prev_hash` (the
//! previous row's `row_hash`) and its own `row_hash` over its content, so a
//! mutated or deleted row breaks every link after it. [`verify`] walks a
//! chain and reports the first broken link.
//!
//! Concurrency: appenders for the same agent serialize on that agent's
//! `hitl_chain_heads` row (an `INSERT … ON CONFLICT DO UPDATE` takes the row
//! lock), so `seq` is contiguous and `prev_hash` always names the row that
//! committed before. Different agents never contend.

use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::attest::{ATTEST_VERSION, hashed_timestamp, request_hash};
use crate::canonical::{canonical_json, sha256_b64url};
use crate::store::HitlError;
use crate::types::{HitlKind, HitlRequest, HitlStatus};

/// Where a decision was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSurface {
    /// A browser or desktop session (cookie or plain bearer token).
    Web,
    /// A paired phone (device-bound token), signed or not.
    Mobile,
    /// The platform itself: expiry, a mirrored row auto-resolved alongside
    /// its twin, a bulk re-auth resolve.
    System,
}

impl DecisionSurface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Mobile => "mobile",
            Self::System => "system",
        }
    }
}

/// What was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainDecision {
    Approve,
    Reject,
    Answer,
    Auth,
    Cancel,
    Expire,
}

impl ChainDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
            Self::Answer => "answer",
            Self::Auth => "auth",
            Self::Cancel => "cancel",
            Self::Expire => "expire",
        }
    }

    /// The chain decision a resolve records, from the row's kind and the
    /// status the resolve set: a tool approval is approve/reject by status,
    /// the other kinds have one affirmative outcome each.
    pub fn for_resolve(kind: HitlKind, status: HitlStatus) -> Self {
        match (kind, status) {
            (HitlKind::ToolApproval, HitlStatus::Rejected) => Self::Reject,
            (HitlKind::ToolApproval, _) => Self::Approve,
            (HitlKind::InputRequired, _) => Self::Answer,
            (HitlKind::AuthRequired, _) => Self::Auth,
        }
    }
}

/// The signed material a mobile decision carries into its chain row: the
/// exact payload the device signed, its DER signature (base64) and the
/// fingerprint of the key that signed it. Verified before it gets here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRecord {
    pub payload: Value,
    pub signature: String,
    pub pubkey_fpr: String,
}

/// Who decided, from where, with what proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionProvenance {
    pub surface: DecisionSurface,
    pub device_id: Option<Uuid>,
    pub signed: Option<SignedRecord>,
}

impl DecisionProvenance {
    /// A decision the platform made (expiry, mirror, bulk re-auth).
    pub fn system() -> Self {
        Self {
            surface: DecisionSurface::System,
            device_id: None,
            signed: None,
        }
    }

    /// A browser/desktop session's decision.
    pub fn web() -> Self {
        Self {
            surface: DecisionSurface::Web,
            device_id: None,
            signed: None,
        }
    }
}

/// One chain row as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct DecisionRecord {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub seq: i64,
    pub request_id: Uuid,
    pub user_id: Uuid,
    pub device_id: Option<Uuid>,
    pub surface: String,
    pub decision: String,
    pub scope: Option<String>,
    pub request_hash: String,
    pub signed_payload: Option<Value>,
    pub signature: Option<String>,
    pub pubkey_fpr: Option<String>,
    pub prev_hash: Option<String>,
    pub row_hash: String,
    pub decided_at: DateTime<Utc>,
}

/// Fields a row's hash covers — everything stored except `id` (a surrogate)
/// and `row_hash` itself. Pinned by `row_hash_document_is_pinned`.
fn row_hash_document(r: &DecisionRecord) -> Value {
    json!({
        "v": ATTEST_VERSION,
        "agent_id": r.agent_id,
        "seq": r.seq,
        "request_id": r.request_id,
        "user_id": r.user_id,
        "device_id": r.device_id,
        "surface": r.surface,
        "decision": r.decision,
        "scope": r.scope,
        "request_hash": r.request_hash,
        "signed_payload": r.signed_payload,
        "signature": r.signature,
        "pubkey_fpr": r.pubkey_fpr,
        "prev_hash": r.prev_hash,
        "decided_at": hashed_timestamp(r.decided_at),
    })
}

/// `row_hash` of a record, recomputed from its columns (`row_hash` and `id`
/// are not covered, so a record built before insertion hashes the same as
/// the one read back).
pub fn row_hash_of(r: &DecisionRecord) -> String {
    sha256_b64url(canonical_json(&row_hash_document(r)).as_bytes())
}

/// Postgres stores `timestamptz` to the microsecond; hash what will be read
/// back, not the nanoseconds that are about to be dropped.
fn to_micros(t: DateTime<Utc>) -> DateTime<Utc> {
    let nanos = (t.nanosecond() / 1_000) * 1_000;
    t.with_nanosecond(nanos)
        .expect("truncating to microseconds keeps a valid timestamp")
}

/// Appends the chain row for `row`, whose terminal status the caller has just
/// written in the same transaction. `user_id` is who decided (the owner for
/// an expiry). Returns the stored record.
pub async fn append(
    conn: &mut PgConnection,
    row: &HitlRequest,
    decision: ChainDecision,
    user_id: Uuid,
    provenance: &DecisionProvenance,
) -> Result<DecisionRecord, HitlError> {
    // Serializes every appender for this agent: the upsert takes the row lock
    // (or creates the head) and holds it until the transaction ends.
    let (head_seq, head_hash): (i64, String) = sqlx::query_as(
        "INSERT INTO hitl_chain_heads (agent_id, seq, row_hash) VALUES ($1, 0, '')
         ON CONFLICT (agent_id) DO UPDATE SET seq = hitl_chain_heads.seq
         RETURNING seq, row_hash",
    )
    .bind(row.agent_id)
    .fetch_one(&mut *conn)
    .await?;
    let seq = head_seq + 1;
    let prev_hash = (head_seq > 0).then_some(head_hash);

    let scope = row
        .human_response
        .as_ref()
        .and_then(|h| h.get("scope"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let (signed_payload, signature, pubkey_fpr) = match &provenance.signed {
        Some(s) => (
            Some(s.payload.clone()),
            Some(s.signature.clone()),
            Some(s.pubkey_fpr.clone()),
        ),
        None => (None, None, None),
    };
    let mut pending = DecisionRecord {
        id: Uuid::nil(),
        agent_id: row.agent_id,
        seq,
        request_id: row.id,
        user_id,
        device_id: provenance.device_id,
        surface: provenance.surface.as_str().to_owned(),
        decision: decision.as_str().to_owned(),
        scope,
        request_hash: request_hash(row),
        signed_payload,
        signature,
        pubkey_fpr,
        prev_hash,
        row_hash: String::new(),
        decided_at: to_micros(Utc::now()),
    };
    pending.row_hash = row_hash_of(&pending);

    let record: DecisionRecord = sqlx::query_as(
        "INSERT INTO hitl_decisions
            (agent_id, seq, request_id, user_id, device_id, surface, decision, scope,
             request_hash, signed_payload, signature, pubkey_fpr, prev_hash, row_hash, decided_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
         RETURNING *",
    )
    .bind(pending.agent_id)
    .bind(pending.seq)
    .bind(pending.request_id)
    .bind(pending.user_id)
    .bind(pending.device_id)
    .bind(&pending.surface)
    .bind(&pending.decision)
    .bind(&pending.scope)
    .bind(&pending.request_hash)
    .bind(&pending.signed_payload)
    .bind(&pending.signature)
    .bind(&pending.pubkey_fpr)
    .bind(&pending.prev_hash)
    .bind(&pending.row_hash)
    .bind(pending.decided_at)
    .fetch_one(&mut *conn)
    .await?;

    sqlx::query("UPDATE hitl_chain_heads SET seq = $2, row_hash = $3 WHERE agent_id = $1")
        .bind(pending.agent_id)
        .bind(pending.seq)
        .bind(&pending.row_hash)
        .execute(&mut *conn)
        .await?;
    Ok(record)
}

/// A page of an agent's chain, newest first. `before_seq` continues from an
/// earlier page.
pub async fn list(
    pool: &PgPool,
    agent_id: Uuid,
    before_seq: Option<i64>,
    limit: i64,
) -> Result<Vec<DecisionRecord>, HitlError> {
    let rows = sqlx::query_as(
        "SELECT * FROM hitl_decisions
          WHERE agent_id = $1 AND ($2::bigint IS NULL OR seq < $2)
          ORDER BY seq DESC
          LIMIT $3",
    )
    .bind(agent_id)
    .bind(before_seq)
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// The chain row for one request, if it has been decided.
pub async fn for_request(
    pool: &PgPool,
    request_id: Uuid,
) -> Result<Option<DecisionRecord>, HitlError> {
    let row = sqlx::query_as("SELECT * FROM hitl_decisions WHERE request_id = $1")
        .bind(request_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Result of walking one agent's chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChainReport {
    pub agent_id: Uuid,
    pub rows: i64,
    pub intact: bool,
    /// The first row whose hash or link does not hold, when `!intact`.
    pub first_broken_seq: Option<i64>,
    /// Why that row is broken, when `!intact`.
    pub reason: Option<String>,
}

/// Recomputes every `row_hash`, checks every `prev_hash` link and `seq`
/// contiguity, and that the head names the last row. Reads the chain in one
/// pass; sized for an agent's own history, not a fleet-wide audit.
pub async fn verify(pool: &PgPool, agent_id: Uuid) -> Result<ChainReport, HitlError> {
    let rows: Vec<DecisionRecord> =
        sqlx::query_as("SELECT * FROM hitl_decisions WHERE agent_id = $1 ORDER BY seq ASC")
            .bind(agent_id)
            .fetch_all(pool)
            .await?;
    let head: Option<(i64, String)> =
        sqlx::query_as("SELECT seq, row_hash FROM hitl_chain_heads WHERE agent_id = $1")
            .bind(agent_id)
            .fetch_optional(pool)
            .await?;

    let mut prev: Option<&str> = None;
    for (i, r) in rows.iter().enumerate() {
        let expected_seq = i as i64 + 1;
        let broken = if r.seq != expected_seq {
            Some(format!("seq {} where {expected_seq} was expected", r.seq))
        } else if r.prev_hash.as_deref() != prev {
            Some("prev_hash does not name the previous row".to_owned())
        } else if row_hash_of(r) != r.row_hash {
            Some("row_hash does not match the row's content".to_owned())
        } else {
            None
        };
        if let Some(reason) = broken {
            return Ok(ChainReport {
                agent_id,
                rows: rows.len() as i64,
                intact: false,
                first_broken_seq: Some(r.seq),
                reason: Some(reason),
            });
        }
        prev = Some(&r.row_hash);
    }
    let last = rows.last();
    let head_ok = match (head, last) {
        (None, None) => true,
        (Some((seq, hash)), Some(l)) => seq == l.seq && hash == l.row_hash,
        (Some((0, _)), None) => true,
        _ => false,
    };
    Ok(ChainReport {
        agent_id,
        rows: rows.len() as i64,
        intact: head_ok,
        first_broken_seq: (!head_ok).then(|| last.map_or(0, |l| l.seq)),
        reason: (!head_ok).then(|| "chain head does not name the last row".to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn row_hash_document_is_pinned() {
        let r = DecisionRecord {
            id: Uuid::nil(),
            agent_id: Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap(),
            seq: 7,
            request_id: Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap(),
            user_id: Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap(),
            device_id: None,
            surface: "web".into(),
            decision: "approve".into(),
            scope: Some("once".into()),
            request_hash: "RH".into(),
            signed_payload: None,
            signature: None,
            pubkey_fpr: None,
            prev_hash: Some("PREV".into()),
            row_hash: "ignored".into(),
            decided_at: Utc.with_ymd_and_hms(2026, 11, 4, 10, 0, 0).unwrap(),
        };
        assert_eq!(
            canonical_json(&row_hash_document(&r)),
            concat!(
                r#"{"agent_id":"22222222-2222-4222-8222-222222222222","decided_at":"2026-11-04T10:00:00.000000Z","#,
                r#""decision":"approve","device_id":null,"prev_hash":"PREV","pubkey_fpr":null,"#,
                r#""request_hash":"RH","request_id":"11111111-1111-4111-8111-111111111111","scope":"once","#,
                r#""seq":7,"signature":null,"signed_payload":null,"surface":"web","#,
                r#""user_id":"33333333-3333-4333-8333-333333333333","v":"1"}"#
            )
        );
        // Neither the surrogate id nor the stored hash feed the hash.
        let mut other = r.clone();
        other.id = Uuid::new_v4();
        other.row_hash = "x".into();
        assert_eq!(row_hash_of(&other), row_hash_of(&r));
    }

    #[test]
    fn microsecond_truncation_matches_what_postgres_stores() {
        let t = Utc.with_ymd_and_hms(2026, 11, 4, 10, 0, 0).unwrap()
            + chrono::Duration::nanoseconds(123_456_789);
        assert_eq!(
            hashed_timestamp(to_micros(t)),
            "2026-11-04T10:00:00.123456Z"
        );
    }

    #[test]
    fn resolve_decisions_follow_kind_and_status() {
        assert_eq!(
            ChainDecision::for_resolve(HitlKind::ToolApproval, HitlStatus::Resolved),
            ChainDecision::Approve
        );
        assert_eq!(
            ChainDecision::for_resolve(HitlKind::ToolApproval, HitlStatus::Rejected),
            ChainDecision::Reject
        );
        assert_eq!(
            ChainDecision::for_resolve(HitlKind::InputRequired, HitlStatus::Resolved),
            ChainDecision::Answer
        );
        assert_eq!(
            ChainDecision::for_resolve(HitlKind::AuthRequired, HitlStatus::Resolved),
            ChainDecision::Auth
        );
    }
}

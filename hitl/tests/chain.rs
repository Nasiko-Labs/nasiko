//! The approval chain (`oss/hitl/src/chain.rs`) against a real Postgres: one decision per
//! request under concurrent resolves, contiguous and verifiable chains under concurrent appends
//! for one agent, chain rows for every terminal transition, and the append-only guarantee.
//!
//!   cargo test -p nasiko-hitl --test chain -- --test-threads=1
//!
//! Needs infra up (`just infra`; `TEST_PG_URL` overrides the admin connection).

mod common;

use common::TestDb;
use nasiko_hitl::{
    ChainDecision, DecisionProvenance, DecisionSurface, HitlKind, HitlStatus, HitlStore,
    NewHitlRequest, PgHitlStore, ResolveDecision, ResolveOutcome, SignedRecord, chain,
};
use serde_json::json;
use uuid::Uuid;

async fn pending_input(db: &TestDb, store: &PgHitlStore, tag: &str) -> Uuid {
    store
        .create(NewHitlRequest::direct_chat(
            HitlKind::InputRequired,
            db.agent_id,
            db.owner_user_id,
            format!("task-{tag}-{}", Uuid::new_v4()),
            format!("ctx-{tag}-{}", Uuid::new_v4()),
            json!({"message": tag}),
        ))
        .await
        .expect("create pending row")
        .id
}

async fn decision_rows(db: &TestDb, request_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM hitl_decisions WHERE request_id = $1")
        .bind(request_id)
        .fetch_one(&db.pool)
        .await
        .expect("count")
}

#[tokio::test]
async fn concurrent_resolves_apply_exactly_once_and_record_one_chain_row() {
    let db = TestDb::new("chain_race").await;
    let store = std::sync::Arc::new(PgHitlStore::new(db.pool.clone()));
    let id = pending_input(&db, &store, "race").await;

    let mut tasks = Vec::new();
    for i in 0..16 {
        let store = store.clone();
        let owner = db.owner_user_id;
        tasks.push(tokio::spawn(async move {
            store
                .resolve_with_provenance(
                    id,
                    json!({"answer": format!("answer {i}")}),
                    owner,
                    HitlStatus::Resolved,
                    DecisionProvenance::web(),
                )
                .await
                .expect("resolve")
        }));
    }
    let mut applied = 0;
    let mut already = 0;
    for t in tasks {
        match t.await.expect("join") {
            ResolveOutcome::Applied(_) => applied += 1,
            ResolveOutcome::AlreadyDecided(row) => {
                assert_eq!(row.status, HitlStatus::Resolved);
                already += 1;
            }
        }
    }
    assert_eq!((applied, already), (1, 15), "exactly one resolve wins");
    assert_eq!(
        decision_rows(&db, id).await,
        1,
        "one chain row for one decision"
    );
    let record = chain::for_request(&db.pool, id)
        .await
        .expect("read")
        .expect("decided");
    assert_eq!(record.decision, "answer");
    assert_eq!(record.surface, "web");
    assert_eq!(record.seq, 1);
    assert_eq!(record.prev_hash, None);
}

#[tokio::test]
async fn concurrent_decisions_for_one_agent_form_a_contiguous_verified_chain() {
    let db = TestDb::new("chain_concurrent").await;
    let store = std::sync::Arc::new(PgHitlStore::new(db.pool.clone()));
    let mut ids = Vec::new();
    for i in 0..24 {
        ids.push(pending_input(&db, &store, &format!("c{i}")).await);
    }

    let mut tasks = Vec::new();
    for id in ids.iter().copied() {
        let store = store.clone();
        let owner = db.owner_user_id;
        tasks.push(tokio::spawn(async move {
            store
                .resolve_with_provenance(
                    id,
                    json!({"answer": "ok"}),
                    owner,
                    HitlStatus::Resolved,
                    DecisionProvenance::web(),
                )
                .await
                .expect("resolve")
        }));
    }
    for t in tasks {
        assert!(matches!(t.await.expect("join"), ResolveOutcome::Applied(_)));
    }

    let report = chain::verify(&db.pool, db.agent_id).await.expect("verify");
    assert!(report.intact, "{report:?}");
    assert_eq!(report.rows, 24);

    let rows = chain::list(&db.pool, db.agent_id, None, 100)
        .await
        .expect("list");
    let seqs: Vec<i64> = rows.iter().map(|r| r.seq).collect();
    assert_eq!(
        seqs,
        (1..=24).rev().collect::<Vec<_>>(),
        "contiguous, newest first"
    );
    for pair in rows.windows(2) {
        assert_eq!(
            pair[0].prev_hash.as_deref(),
            Some(pair[1].row_hash.as_str()),
            "each row names the one before it"
        );
        assert_eq!(chain::row_hash_of(&pair[0]), pair[0].row_hash);
    }

    let page = chain::list(&db.pool, db.agent_id, Some(5), 10)
        .await
        .expect("page");
    assert_eq!(
        page.iter().map(|r| r.seq).collect::<Vec<_>>(),
        vec![4, 3, 2, 1]
    );
}

#[tokio::test]
async fn cancel_expiry_and_mirror_resolves_all_append_chain_rows() {
    let db = TestDb::new("chain_kinds").await;
    let store = PgHitlStore::new(db.pool.clone());

    let canceled = pending_input(&db, &store, "cancel").await;
    let outcome = store
        .cancel_with_provenance(canceled, db.owner_user_id, DecisionProvenance::web())
        .await
        .expect("cancel");
    assert!(matches!(outcome, ResolveOutcome::Applied(_)));

    let expired = pending_input(&db, &store, "expire").await;
    sqlx::query("UPDATE hitl_requests SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(expired)
        .execute(&db.pool)
        .await
        .expect("age the row");
    assert_eq!(store.expire_stale().await.expect("sweep"), 1);
    assert_eq!(store.expire_stale().await.expect("sweep again"), 0);

    let mirrored = pending_input(&db, &store, "mirror").await;
    let row = nasiko_hitl::repo::resolve(
        &db.pool,
        mirrored,
        ResolveDecision::Approve,
        db.owner_user_id,
        json!({"auth_outcome": "confirmed"}),
    )
    .await
    .expect("repo resolve")
    .expect("applied");
    assert_eq!(row.status, HitlStatus::Resolved);

    let rows = chain::list(&db.pool, db.agent_id, None, 10)
        .await
        .expect("list");
    let by_request = |id: Uuid| rows.iter().find(|r| r.request_id == id).expect("chain row");
    assert_eq!(by_request(canceled).decision, "cancel");
    assert_eq!(by_request(canceled).surface, "web");
    assert_eq!(by_request(expired).decision, "expire");
    assert_eq!(by_request(expired).surface, "system");
    assert_eq!(by_request(expired).user_id, db.owner_user_id);
    assert_eq!(by_request(mirrored).decision, "answer");
    assert_eq!(by_request(mirrored).surface, "system");
    assert!(
        chain::verify(&db.pool, db.agent_id)
            .await
            .expect("verify")
            .intact
    );
}

#[tokio::test]
async fn a_signed_mobile_decision_is_recorded_with_its_proof() {
    let db = TestDb::new("chain_signed").await;
    let store = PgHitlStore::new(db.pool.clone());
    let id = pending_input(&db, &store, "signed").await;
    let device_id = Uuid::new_v4();
    let provenance = DecisionProvenance {
        surface: DecisionSurface::Mobile,
        device_id: Some(device_id),
        signed: Some(SignedRecord {
            payload: json!({"request_id": id, "decision": "answer"}),
            signature: "MEUCIQ...".into(),
            pubkey_fpr: "fpr".into(),
        }),
    };
    store
        .resolve_with_provenance(
            id,
            json!({"answer": "yes"}),
            db.owner_user_id,
            HitlStatus::Resolved,
            provenance,
        )
        .await
        .expect("resolve");
    let record = chain::for_request(&db.pool, id)
        .await
        .expect("read")
        .expect("decided");
    assert_eq!(record.surface, "mobile");
    assert_eq!(record.device_id, Some(device_id));
    assert_eq!(record.signature.as_deref(), Some("MEUCIQ..."));
    assert_eq!(record.pubkey_fpr.as_deref(), Some("fpr"));
    assert_eq!(
        record.signed_payload,
        Some(json!({"request_id": id, "decision": "answer"}))
    );
    assert_eq!(chain::row_hash_of(&record), record.row_hash);
}

#[tokio::test]
async fn chain_rows_cannot_be_updated_or_deleted_and_tampering_is_detected() {
    let db = TestDb::new("chain_tamper").await;
    let store = PgHitlStore::new(db.pool.clone());
    let id = pending_input(&db, &store, "tamper").await;
    store
        .resolve_with_provenance(
            id,
            json!({"answer": "yes"}),
            db.owner_user_id,
            HitlStatus::Resolved,
            DecisionProvenance::web(),
        )
        .await
        .expect("resolve");

    let updated =
        sqlx::query("UPDATE hitl_decisions SET decision = 'reject' WHERE request_id = $1")
            .bind(id)
            .execute(&db.pool)
            .await
            .expect("update is a no-op, not an error")
            .rows_affected();
    let deleted = sqlx::query("DELETE FROM hitl_decisions WHERE request_id = $1")
        .bind(id)
        .execute(&db.pool)
        .await
        .expect("delete is a no-op")
        .rows_affected();
    assert_eq!((updated, deleted), (0, 0), "append-only");
    assert_eq!(decision_rows(&db, id).await, 1);

    // A forged row appended outside the store (seq 2, hash not over its content) breaks the
    // chain at that row, and the head no longer names the last row.
    let forged_agent = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO hitl_decisions
            (agent_id, seq, request_id, user_id, surface, decision, request_hash, row_hash, decided_at)
         VALUES ($1, 1, $2, $3, 'system', 'expire', 'rh', 'not-a-real-hash', now())",
    )
    .bind(forged_agent)
    .bind(Uuid::new_v4())
    .bind(db.owner_user_id)
    .execute(&db.pool)
    .await
    .expect("forge");
    let report = chain::verify(&db.pool, forged_agent).await.expect("verify");
    assert!(!report.intact);
    assert_eq!(report.first_broken_seq, Some(1));
    assert!(report.reason.unwrap().contains("row_hash"));

    assert!(
        chain::verify(&db.pool, db.agent_id)
            .await
            .expect("verify")
            .intact
    );
    assert_eq!(
        ChainDecision::for_resolve(HitlKind::InputRequired, HitlStatus::Resolved),
        ChainDecision::Answer
    );
}

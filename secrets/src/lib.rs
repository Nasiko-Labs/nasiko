//! AES-256-GCM encryption for platform secrets, with per-scope key derivation.
//!
//! ## Key model
//!
//! A single **master key** (`SECRETS_ENCRYPTION_KEY`, base64-encoded 32 bytes) is
//! the platform root of trust. From it, per-scope derived keys are produced with
//! HKDF-SHA256 (RFC 5869):
//!
//! ```text
//! derived_key = HKDF-SHA256(
//!     ikm  = master_key,
//!     salt = (none — master key is already random and high-entropy),
//!     info = scope_bytes,      // e.g. agent UUID bytes or user UUID bytes
//! )
//! ```
//!
//! **Why HKDF instead of reusing the master key directly?**
//! - A ciphertext oracle against one agent's secrets cannot be used to attack
//!   another agent's secrets — each scope gets a cryptographically independent key.
//! - No extra database column or KMS call: the derived key is computed on the fly
//!   from the master key + entity UUID, both already available at call sites.
//! - The master key never leaves memory; only derived keys reach the AES-GCM cipher.
//!
//! ## Wire format
//!
//! `encrypt()` outputs `base64(12-byte-random-nonce || AES-256-GCM-ciphertext)`.
//! The nonce is freshly sampled from the OS CSPRNG on every call, so encrypting the
//! same plaintext twice produces different ciphertexts (IND-CPA security).
//!
//! ## Constructors
//!
//! Only the scope-derived constructors are public: [`SecretsCrypto::for_user`] /
//! [`SecretsCrypto::for_agent`] (panic on a missing/invalid master key, for startup
//! paths) and the fallible [`SecretsCrypto::try_for_user`] / [`try_for_agent`] for
//! request-path callers that must fail-closed with a proper error rather than panic.
//! There is intentionally **no** master-key-only constructor: such ciphertext would
//! be unreadable by every per-scope reader.

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, OsRng, Payload},
};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use hkdf::Hkdf;
use sha2::Sha256;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    #[error("encryption key not configured")]
    MissingKey,
    #[error("invalid key length (expected 32 bytes)")]
    InvalidKeyLength,
    #[error("encryption failed: {0}")]
    EncryptionFailed(String),
    #[error("decryption failed: {0}")]
    DecryptionFailed(String),
}

/// HKDF `info` label for the platform/system scope. Distinct from the 16-byte UUID
/// scopes used by `for_user`/`for_agent`, so the derived key is independent from them.
const SYSTEM_SCOPE: &[u8] = b"nasiko-system";

/// HKDF `info` label for singleton platform-wide settings secrets. Distinct from
/// [`SYSTEM_SCOPE`] and the UUID scopes; must not change or stored ciphertext becomes
/// undecryptable.
const PLATFORM_SETTINGS_SCOPE: &[u8] = b"platform-settings-v1";

/// HKDF `info` label for the tenant-backup-restore canary check
/// (the tenant stop/start lifecycle). Distinct from every other
/// scope so it can never collide with a real secret.
const BACKUP_CANARY_SCOPE: &[u8] = b"nasiko-backup-canary-v1";

/// HKDF `info` prefix for an agent's durable state (task snapshots and key-value
/// entries); the agent's UUID bytes follow it. Keeps that key independent from the
/// agent's secrets key (`for_agent`, whose `info` is the bare UUID), so a ciphertext
/// can never be carried from one domain into the other. Must not change, or stored
/// state becomes undecryptable.
const AGENT_STATE_SCOPE_PREFIX: &[u8] = b"agent-state-v1";
/// HKDF `info` prefix of the sandbox-token key scope. Like its siblings it must never change:
/// every `chat_sessions.sandbox_token_enc` is sealed under it, and a new value would leave them
/// unreadable (each session's sandbox would be rebuilt with a new token).
const SANDBOX_TOKEN_SCOPE_PREFIX: &[u8] = b"sandbox-token-v1";

pub struct SecretsCrypto {
    cipher: Aes256Gcm,
}

impl SecretsCrypto {
    // ── Constructors (scope-derived) ────────────────────────────────────────

    /// Derive an agent-scoped key from the master key. Use for every read/write to
    /// agent-scoped secrets. Panics if the master key is missing/invalid (startup
    /// paths); use [`try_for_agent`](Self::try_for_agent) on the request path.
    pub fn for_agent(agent_id: Uuid) -> Self {
        Self::derive(agent_id.as_bytes())
    }

    /// Derive the key for one agent's durable state (task snapshots, key-value
    /// entries). Distinct from [`for_agent`](Self::for_agent)'s key for the same agent:
    /// HKDF `info` is [`AGENT_STATE_SCOPE_PREFIX`] followed by the agent's UUID bytes.
    /// Fallible, for the request path. Pair it with
    /// [`encrypt_with_aad`](Self::encrypt_with_aad) to bind each ciphertext to its row.
    pub fn try_for_agent_state(agent_id: Uuid) -> Result<Self, SecretsError> {
        Self::try_derive(&agent_state_info(agent_id))
    }

    /// Derive the key for the session-token a harness sandbox carries
    /// (`chat_sessions.sandbox_token_enc`). Distinct from the agent's secrets key and its state
    /// key: HKDF `info` is [`SANDBOX_TOKEN_SCOPE_PREFIX`] followed by the agent's UUID bytes, so
    /// a ciphertext of one scope never opens under another. Pair it with
    /// [`encrypt_with_aad`](Self::encrypt_with_aad) to bind the token to its session.
    pub fn try_for_sandbox_token(agent_id: Uuid) -> Result<Self, SecretsError> {
        Self::try_derive(&sandbox_token_info(agent_id))
    }

    /// Derive a user-scoped key from the master key. Use for every read/write to
    /// `user_secrets.encrypted_value`. Panics if the master key is missing/invalid.
    pub fn for_user(user_id: Uuid) -> Self {
        Self::derive(user_id.as_bytes())
    }

    /// Fallible [`for_agent`](Self::for_agent) — surfaces a missing/invalid master
    /// key as [`SecretsError`] instead of panicking. For request-path callers.
    pub fn try_for_agent(agent_id: Uuid) -> Result<Self, SecretsError> {
        Self::try_derive(agent_id.as_bytes())
    }

    /// Fallible [`for_user`](Self::for_user) — surfaces a missing/invalid master key
    /// as [`SecretsError`] instead of panicking. For request-path callers.
    pub fn try_for_user(user_id: Uuid) -> Result<Self, SecretsError> {
        Self::try_derive(user_id.as_bytes())
    }

    /// Derive a connector-scoped key from the master key. Use for every read/write
    /// to `mcp_connectors.build_secrets_env` — the connector-identity analog of
    /// `agents.secrets_env`. Panics if the master key is missing/invalid.
    pub fn for_connector(connector_id: Uuid) -> Self {
        Self::derive(connector_id.as_bytes())
    }

    /// Derive a tenant-scoped key from the master key. Used by the multi-tenant
    /// control plane to encrypt a tenant cluster's FinOps-poller service-account
    /// credential at rest. Panics if the master key is missing/invalid; use
    /// [`try_for_tenant`](Self::try_for_tenant) on the request path.
    pub fn for_tenant(tenant_id: Uuid) -> Self {
        Self::derive(tenant_id.as_bytes())
    }

    /// Fallible [`for_tenant`](Self::for_tenant) — surfaces a missing/invalid
    /// master key as [`SecretsError`] instead of panicking. For request-path
    /// callers.
    pub fn try_for_tenant(tenant_id: Uuid) -> Result<Self, SecretsError> {
        Self::try_derive(tenant_id.as_bytes())
    }

    /// Derive a platform/system-scoped key from the master key. Use for secrets that
    /// belong to the platform itself rather than a specific user or agent (e.g. encrypted
    /// infra provisioning outputs). The scope label is distinct from any UUID scope, so
    /// this key is cryptographically independent from every user/agent key. Panics if the
    /// master key is missing/invalid; use [`try_for_system`](Self::try_for_system) on the
    /// request path.
    pub fn for_system() -> Self {
        Self::derive(SYSTEM_SCOPE)
    }

    /// Fallible [`for_system`](Self::for_system) — surfaces a missing/invalid master key
    /// as [`SecretsError`] instead of panicking. For request-path callers.
    pub fn try_for_system() -> Result<Self, SecretsError> {
        Self::try_derive(SYSTEM_SCOPE)
    }

    /// Derive the key for singleton platform-wide settings (e.g.
    /// `settings.oidc_client_secret_encrypted`) — there's exactly one such row, so the
    /// scope is a fixed label rather than a per-entity UUID. The label is distinct from
    /// [`SYSTEM_SCOPE`], keeping this key independent from `for_system`. Panics if the
    /// master key is missing/invalid.
    pub fn for_platform_settings() -> Self {
        Self::derive(PLATFORM_SETTINGS_SCOPE)
    }

    /// Derive a cipher from an EXPLICIT master key (base64, 32 bytes) rather
    /// than this process's own `SECRETS_ENCRYPTION_KEY` env var.
    ///
    /// Every other constructor derives from the calling process's own master
    /// key; this one exists for the tenant stop/start lifecycle, which works
    /// with a DIFFERENT cluster's key material — captured from its
    /// `nasiko-secrets` Secret before teardown and never installed into this
    /// process's environment. Used to encrypt/decrypt a small canary value at
    /// backup/restore time, proving the restored key actually decrypts
    /// before the caller trusts it with real secrets.
    pub fn for_backup_canary(master_key_b64: &str) -> Result<Self, SecretsError> {
        let bytes = BASE64
            .decode(master_key_b64)
            .map_err(|_| SecretsError::InvalidKeyLength)?;
        if bytes.len() != 32 {
            return Err(SecretsError::InvalidKeyLength);
        }
        Ok(Self::derive_with_master(BACKUP_CANARY_SCOPE, &bytes))
    }

    // ── Encrypt / decrypt ───────────────────────────────────────────────────

    /// Encrypt `plaintext` → `base64(nonce || ciphertext)`. Infallible in practice
    /// (AES-GCM only fails on absurd input sizes).
    pub fn encrypt(&self, plaintext: &str) -> String {
        self.encrypt_with_aad(plaintext, &[])
    }

    /// [`encrypt`](Self::encrypt), binding the ciphertext to `associated_data`: it
    /// decrypts only when the same bytes are presented again, so a ciphertext copied
    /// to a place that names different associated data fails authentication. The
    /// associated data is not stored; the caller rebuilds it from where the
    /// ciphertext lives. Empty associated data is exactly [`encrypt`](Self::encrypt).
    pub fn encrypt_with_aad(&self, plaintext: &str, associated_data: &[u8]) -> String {
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let payload = Payload {
            msg: plaintext.as_bytes(),
            aad: associated_data,
        };
        let ciphertext = self
            .cipher
            .encrypt(nonce, payload)
            .expect("AES-256-GCM encryption failed");

        let mut combined = nonce_bytes.to_vec();
        combined.extend_from_slice(&ciphertext);
        BASE64.encode(&combined)
    }

    /// Decrypt `base64(nonce || ciphertext)` → plaintext.
    pub fn decrypt(&self, encrypted: &str) -> Result<String, SecretsError> {
        self.decrypt_with_aad(encrypted, &[])
    }

    /// Decrypt what [`encrypt_with_aad`](Self::encrypt_with_aad) produced. Fails
    /// unless `associated_data` is the same bytes it was sealed with.
    pub fn decrypt_with_aad(
        &self,
        encrypted: &str,
        associated_data: &[u8],
    ) -> Result<String, SecretsError> {
        let combined = BASE64
            .decode(encrypted)
            .map_err(|e| SecretsError::DecryptionFailed(format!("invalid base64: {e}")))?;
        if combined.len() < 12 {
            return Err(SecretsError::DecryptionFailed(
                "ciphertext too short".into(),
            ));
        }
        let (nonce_bytes, ciphertext) = combined.split_at(12);
        let nonce = Nonce::from_slice(nonce_bytes);

        let payload = Payload {
            msg: ciphertext,
            aad: associated_data,
        };
        let plaintext = self
            .cipher
            .decrypt(nonce, payload)
            .map_err(|_| SecretsError::DecryptionFailed("decryption failed".into()))?;

        String::from_utf8(plaintext)
            .map_err(|e| SecretsError::DecryptionFailed(format!("invalid utf-8: {e}")))
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    fn derive(info: &[u8]) -> Self {
        Self::derive_with_master(info, &load_master_key())
    }

    fn try_derive(info: &[u8]) -> Result<Self, SecretsError> {
        Ok(Self::derive_with_master(info, &try_load_master_key()?))
    }

    /// Derive a 32-byte AES-256-GCM key with HKDF-SHA256 (`salt = None`, `info` =
    /// scope bytes). The derivation is the stored-ciphertext contract — do not change.
    fn derive_with_master(info: &[u8], master: &[u8]) -> Self {
        let hk = Hkdf::<Sha256>::new(None, master);
        let mut derived = [0u8; 32];
        hk.expand(info, &mut derived)
            .expect("HKDF expand failed — info too long");
        let cipher = Aes256Gcm::new_from_slice(&derived).expect("derived key is 32 bytes");
        Self { cipher }
    }

    /// Test-only deterministic constructor — derive a user-scoped cipher from an
    /// explicit master key, so tests need not mutate the global env.
    #[cfg(test)]
    fn for_user_with_master(user_id: Uuid, master: &[u8]) -> Self {
        Self::derive_with_master(user_id.as_bytes(), master)
    }

    /// Same as [`for_user_with_master`](Self::for_user_with_master), for the
    /// agent state scope.
    #[cfg(test)]
    fn for_agent_state_with_master(agent_id: Uuid, master: &[u8]) -> Self {
        Self::derive_with_master(&agent_state_info(agent_id), master)
    }

    /// Same as [`for_user_with_master`](Self::for_user_with_master), for the
    /// sandbox token scope.
    #[cfg(test)]
    fn for_sandbox_token_with_master(agent_id: Uuid, master: &[u8]) -> Self {
        Self::derive_with_master(&sandbox_token_info(agent_id), master)
    }

    /// Same as [`for_user_with_master`](Self::for_user_with_master), for the
    /// tenant scope.
    #[cfg(test)]
    fn for_tenant_with_master(tenant_id: Uuid, master: &[u8]) -> Self {
        Self::derive_with_master(tenant_id.as_bytes(), master)
    }
}

/// A 32-byte key for a MAC (an HMAC that pseudonymises or authenticates data), derived from the
/// master key with HKDF-SHA256 under `label`, the way the scope keys are. Use one fixed label per
/// purpose, never a UUID or a label another scope uses, so the key is independent from every
/// encryption key; it is never an AES key. Fallible, for the request path.
pub fn derive_mac_key(label: &[u8]) -> Result<[u8; 32], SecretsError> {
    let master = try_load_master_key()?;
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, &master)
        .expand(label, &mut key)
        .expect("HKDF-SHA256 expands 32 bytes for any label");
    Ok(key)
}

fn agent_state_info(agent_id: Uuid) -> Vec<u8> {
    [AGENT_STATE_SCOPE_PREFIX, agent_id.as_bytes().as_slice()].concat()
}

fn sandbox_token_info(agent_id: Uuid) -> Vec<u8> {
    [SANDBOX_TOKEN_SCOPE_PREFIX, agent_id.as_bytes().as_slice()].concat()
}

fn try_load_master_key() -> Result<Vec<u8>, SecretsError> {
    let b64 = std::env::var("SECRETS_ENCRYPTION_KEY").map_err(|_| SecretsError::MissingKey)?;
    let bytes = BASE64
        .decode(&b64)
        .map_err(|_| SecretsError::InvalidKeyLength)?;
    if bytes.len() != 32 {
        return Err(SecretsError::InvalidKeyLength);
    }
    Ok(bytes)
}

fn load_master_key() -> Vec<u8> {
    try_load_master_key().expect("SECRETS_ENCRYPTION_KEY must be set (base64-encoded 32-byte key)")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: [u8; 32] = [1u8; 32];
    const VECTOR_UUID: &str = "11111111-1111-1111-1111-111111111111";
    const VECTOR_PLAINTEXT: &str = "sk-ant-test-PLAINTEXT-12345";
    // Ciphertext produced by the PRE-consolidation server `for_user` (the per-scope
    // crypto from commit 4dd0e37, before it was moved here), with `key = [1u8;32]`,
    // `user_id = 1111…1111`. Frozen to guarantee the consolidated crate still
    // decrypts secrets already written to the database. If this test ever fails, the
    // HKDF derivation or wire format drifted — existing rows would be unreadable.
    const VECTOR: &str =
        "ibgQSoOAiQea/DV1+9KFIvsCBCVET2mt76URYaUDi9BTFF92NzxlHEBDFhtVoWdbQCK7nzlgGQ==";

    #[test]
    fn decrypts_pre_consolidation_for_user_ciphertext() {
        let uuid = Uuid::parse_str(VECTOR_UUID).unwrap();
        let plaintext = SecretsCrypto::for_user_with_master(uuid, &MASTER)
            .decrypt(VECTOR)
            .expect("byte-compat: consolidated crate must decrypt old server ciphertext");
        assert_eq!(plaintext, VECTOR_PLAINTEXT);
    }

    #[test]
    fn round_trips_per_scope() {
        let uuid = Uuid::parse_str(VECTOR_UUID).unwrap();
        let crypto = SecretsCrypto::for_user_with_master(uuid, &MASTER);
        let ct = crypto.encrypt("hello-secret");
        assert_eq!(crypto.decrypt(&ct).unwrap(), "hello-secret");
    }

    #[test]
    fn different_scope_cannot_decrypt() {
        let a = Uuid::parse_str(VECTOR_UUID).unwrap();
        let b = Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap();
        let ct = SecretsCrypto::for_user_with_master(a, &MASTER).encrypt("x");
        // Same master, different scope ⇒ independent key ⇒ GCM auth fails.
        assert!(
            SecretsCrypto::for_user_with_master(b, &MASTER)
                .decrypt(&ct)
                .is_err()
        );
    }

    #[test]
    fn associated_data_must_match_to_decrypt() {
        let agent = Uuid::parse_str(VECTOR_UUID).unwrap();
        let crypto = SecretsCrypto::for_agent_state_with_master(agent, &MASTER);
        let ct = crypto.encrypt_with_aad("state", b"row-a");
        assert_eq!(crypto.decrypt_with_aad(&ct, b"row-a").unwrap(), "state");
        assert!(crypto.decrypt_with_aad(&ct, b"row-b").is_err());
        assert!(
            crypto.decrypt(&ct).is_err(),
            "no associated data is different data"
        );
    }

    #[test]
    fn empty_associated_data_is_plain_encryption() {
        let uuid = Uuid::parse_str(VECTOR_UUID).unwrap();
        let crypto = SecretsCrypto::for_user_with_master(uuid, &MASTER);
        assert_eq!(
            crypto.decrypt_with_aad(VECTOR, &[]).unwrap(),
            VECTOR_PLAINTEXT
        );
        let ct = crypto.encrypt_with_aad("x", &[]);
        assert_eq!(crypto.decrypt(&ct).unwrap(), "x");
    }

    #[test]
    fn a_sandbox_token_key_is_its_own_scope() {
        let agent = Uuid::parse_str(VECTOR_UUID).unwrap();
        let ct = SecretsCrypto::for_sandbox_token_with_master(agent, &MASTER).encrypt("x");
        assert!(
            SecretsCrypto::for_agent_state_with_master(agent, &MASTER)
                .decrypt(&ct)
                .is_err()
        );
        assert!(
            SecretsCrypto::for_user_with_master(agent, &MASTER)
                .decrypt(&ct)
                .is_err()
        );
        assert_eq!(
            SecretsCrypto::for_sandbox_token_with_master(agent, &MASTER)
                .decrypt(&ct)
                .unwrap(),
            "x"
        );
    }

    #[test]
    fn an_agents_state_key_is_not_its_secrets_key() {
        let agent = Uuid::parse_str(VECTOR_UUID).unwrap();
        let ct = SecretsCrypto::for_agent_state_with_master(agent, &MASTER).encrypt("x");
        // `for_agent` derives from the bare UUID, which is what `for_user_with_master`
        // computes for the same bytes.
        assert!(
            SecretsCrypto::for_user_with_master(agent, &MASTER)
                .decrypt(&ct)
                .is_err()
        );
        let other = Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap();
        assert!(
            SecretsCrypto::for_agent_state_with_master(other, &MASTER)
                .decrypt(&ct)
                .is_err()
        );
    }

    #[test]
    fn for_tenant_round_trips() {
        let tenant_id = Uuid::parse_str(VECTOR_UUID).unwrap();
        let crypto = SecretsCrypto::for_tenant_with_master(tenant_id, &MASTER);
        let ct = crypto.encrypt("tenant-secret");
        assert_eq!(crypto.decrypt(&ct).unwrap(), "tenant-secret");
    }

    #[test]
    fn for_backup_canary_round_trips() {
        let master_b64 = BASE64.encode(MASTER);
        let crypto = SecretsCrypto::for_backup_canary(&master_b64).unwrap();
        let ct = crypto.encrypt("nasiko-tenant-backup-canary-v1");
        assert_eq!(
            crypto.decrypt(&ct).unwrap(),
            "nasiko-tenant-backup-canary-v1"
        );
    }

    #[test]
    fn for_backup_canary_different_master_keys_cannot_decrypt_each_other() {
        let a = BASE64.encode([1u8; 32]);
        let b = BASE64.encode([2u8; 32]);
        let ct = SecretsCrypto::for_backup_canary(&a).unwrap().encrypt("x");
        assert!(
            SecretsCrypto::for_backup_canary(&b)
                .unwrap()
                .decrypt(&ct)
                .is_err()
        );
    }

    #[test]
    fn for_backup_canary_rejects_a_malformed_key() {
        assert!(SecretsCrypto::for_backup_canary("not-base64!!!").is_err());
        assert!(SecretsCrypto::for_backup_canary(&BASE64.encode([1u8; 16])).is_err());
    }

    #[test]
    fn for_tenant_different_uuids_cannot_decrypt_each_other() {
        let a = Uuid::parse_str(VECTOR_UUID).unwrap();
        let b = Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap();
        let ct = SecretsCrypto::for_tenant_with_master(a, &MASTER).encrypt("x");
        assert!(
            SecretsCrypto::for_tenant_with_master(b, &MASTER)
                .decrypt(&ct)
                .is_err()
        );
    }
}

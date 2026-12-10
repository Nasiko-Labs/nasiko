//! Deterministic encodings for everything a phone signs or a chain hashes.
//!
//! Two byte strings have to be reproducible by a different implementation (the
//! mobile app, an auditor's script) from the same logical content:
//!
//! - [`canonical_json`]: a JSON value with every object's keys sorted
//!   (byte-wise, ascending) and no insignificant whitespace. For the values
//!   this crate hashes — UUIDs, enum names, RFC 3339 timestamps, agent-authored
//!   `question` objects — this is the RFC 8785 (JCS) form, with one deliberate
//!   restriction: non-integer numbers are serialized as `serde_json` prints
//!   them, so a `question` carrying a float is reproducible from this crate but
//!   not necessarily byte-identical across every JSON library. The signed
//!   decision payload ([`crate::attest::DecisionPayload`]) contains strings
//!   only, so it is never affected.
//! - [`sha256_b64url`]: SHA-256, base64url without padding — the one digest
//!   format every hash in this crate uses (`request_hash`, chain `row_hash`,
//!   device key fingerprints).

use base64::prelude::*;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Compact JSON with recursively sorted object keys. Never fails: every
/// `serde_json::Value` is serializable.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            // `serde_json::Map` is a BTreeMap unless `preserve_order` is on;
            // sorting explicitly keeps this correct under either build.
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(&Value::String((*key).clone()), out);
                out.push(':');
                write_canonical(&map[*key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        // Scalars: `serde_json`'s compact form is already canonical for
        // strings (minimal escaping), booleans, null and integers.
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// `base64url(sha256(bytes))`, no padding.
pub fn sha256_b64url(bytes: &[u8]) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(bytes))
}

/// The hash of a tool call's arguments, as stored on a one-time approval and compared when the
/// gateway claims it. Missing arguments (`null`) hash as `{}`, which is what the gateway
/// treats them as. Both sides must call this, never hash on their own.
pub fn arguments_hash(arguments: &Value) -> String {
    let empty = Value::Object(serde_json::Map::new());
    let arguments = if arguments.is_null() {
        &empty
    } else {
        arguments
    };
    sha256_b64url(canonical_json(arguments).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_are_sorted_recursively_and_whitespace_dropped() {
        let v = json!({"b": {"z": 1, "a": [true, null, {"k": "v"}]}, "a": "x"});
        assert_eq!(
            canonical_json(&v),
            r#"{"a":"x","b":{"a":[true,null,{"k":"v"}],"z":1}}"#
        );
    }

    #[test]
    fn key_order_in_the_input_does_not_change_the_output() {
        let a = canonical_json(&json!({"x": 1, "y": 2}));
        let b = canonical_json(&json!({"y": 2, "x": 1}));
        assert_eq!(a, b);
    }

    #[test]
    fn strings_keep_json_escaping() {
        assert_eq!(canonical_json(&json!("a\"b\n")), r#""a\"b\n""#);
    }

    #[test]
    fn sha256_b64url_is_unpadded_url_safe() {
        // sha256("") = e3b0c442...; base64url of it ends without '='.
        let h = sha256_b64url(b"");
        assert_eq!(h, "47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU");
        assert!(!h.contains('='));
    }

    #[test]
    fn arguments_hash_ignores_key_order_and_reads_missing_arguments_as_empty() {
        assert_eq!(
            arguments_hash(&json!({"b": 1, "a": {"y": 2, "x": 3}})),
            arguments_hash(&json!({"a": {"x": 3, "y": 2}, "b": 1}))
        );
        assert_eq!(arguments_hash(&Value::Null), arguments_hash(&json!({})));
        assert_ne!(
            arguments_hash(&json!({"id": 1})),
            arguments_hash(&json!({"id": 2}))
        );
    }
}

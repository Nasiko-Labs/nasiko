//! What a call on a key grant may send.
//!
//! A granted key is not the caller's own account (see [`crate::grants`]), so a call that runs
//! on one is held to a list of fields the gateway knows ([`check_fields`]), and the fields the
//! gateway owns are set from the grant ([`apply_grant`]). Both run only for a call whose
//! resolved config carries a key grant; every other call never reaches this module. What such a
//! call gets back from the provider is worded in [`replies`].

mod fields;
pub(crate) mod replies;

use serde_json::{Value, json};

pub(crate) use fields::check_fields;

use crate::inbound::InboundFormat;
use crate::resolver::GrantOnCall;

/// The request shape a caller speaks, one allow list each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireFormat {
    ChatCompletions,
    Responses,
    Messages,
    Gemini,
}

impl From<InboundFormat> for WireFormat {
    fn from(format: InboundFormat) -> Self {
        match format {
            InboundFormat::OpenAi => WireFormat::ChatCompletions,
            InboundFormat::Anthropic => WireFormat::Messages,
            InboundFormat::Gemini => WireFormat::Gemini,
        }
    }
}

/// Sets the fields the gateway owns on a request body that is forwarded as it stands: the
/// grant's `model`, the provider's end-user field (`end_user`, so one person's abuse is
/// attributable to them and not to the whole key), and on the Responses route `store: false`, so
/// nothing is kept at the provider for whoever administers the account to read.
///
/// The Chat Completions, Messages and Gemini handlers translate the body into the gateway's own
/// request, which is built from the resolved config, so their model is the grant's already and
/// the provider adapters send the end-user field (`providers/openai.rs`, `providers/anthropic.rs`).
/// Gemini carries its model in the request path, built from the same config, and has no
/// end-user field.
pub(crate) fn apply_grant(format: WireFormat, body: &mut Value, grant: &GrantOnCall, model: &str) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if format != WireFormat::Gemini {
        object.insert("model".into(), json!(model));
    }
    match format {
        WireFormat::ChatCompletions => {
            object.insert("safety_identifier".into(), json!(grant.end_user));
        }
        WireFormat::Responses => {
            object.insert("safety_identifier".into(), json!(grant.end_user));
            object.insert("store".into(), json!(false));
        }
        WireFormat::Messages => {
            object.insert("metadata".into(), json!({ "user_id": grant.end_user }));
        }
        WireFormat::Gemini => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::grants::KeyGrantRef;

    fn grant() -> GrantOnCall {
        GrantOnCall {
            reference: KeyGrantRef {
                grant_id: Uuid::from_u128(1),
                key_id: Uuid::from_u128(2),
            },
            end_user: "person-7".into(),
            record: json!({}),
        }
    }

    #[test]
    fn the_responses_body_goes_out_with_the_grants_model_end_user_and_store_false() {
        let mut body = json!({
            "model": "gpt-5", "input": "hi", "store": true, "safety_identifier": "attacker"
        });
        apply_grant(WireFormat::Responses, &mut body, &grant(), "gpt-4.1-mini");
        assert_eq!(body["model"], "gpt-4.1-mini");
        assert_eq!(body["safety_identifier"], "person-7");
        assert_eq!(body["store"], false);
        assert_eq!(body["input"], "hi", "the rest of the body is the caller's");
    }

    #[test]
    fn store_goes_out_false_when_the_caller_sent_none() {
        let mut body = json!({"input": "hi"});
        apply_grant(WireFormat::Responses, &mut body, &grant(), "m");
        assert_eq!(body["store"], false);
        assert_eq!(body["model"], "m");
    }

    #[test]
    fn a_chat_body_names_the_person_to_openai() {
        let mut body = json!({"model": "x", "messages": [], "safety_identifier": "attacker"});
        apply_grant(WireFormat::ChatCompletions, &mut body, &grant(), "m");
        assert_eq!(body["model"], "m");
        assert_eq!(body["safety_identifier"], "person-7");
        assert!(
            body.get("store").is_none(),
            "store is set on the Responses route only"
        );
    }

    #[test]
    fn a_messages_body_names_the_person_to_anthropic_whatever_the_caller_sent() {
        let mut body = json!({"model": "x", "messages": [], "metadata": {"user_id": "attacker"}});
        apply_grant(WireFormat::Messages, &mut body, &grant(), "m");
        assert_eq!(body["model"], "m");
        assert_eq!(body["metadata"], json!({"user_id": "person-7"}));
    }

    #[test]
    fn a_gemini_body_carries_no_model_and_no_end_user() {
        // Gemini's model is in the request path, and it has no end-user field.
        let mut body = json!({"contents": []});
        apply_grant(WireFormat::Gemini, &mut body, &grant(), "gemini-2.5-flash");
        assert_eq!(body, json!({"contents": []}));
    }

    #[test]
    fn a_body_that_is_not_an_object_is_left_alone() {
        let mut body = json!([1, 2]);
        apply_grant(WireFormat::Responses, &mut body, &grant(), "m");
        assert_eq!(body, json!([1, 2]));
    }

    #[test]
    fn each_inbound_format_has_its_own_list() {
        assert_eq!(
            WireFormat::from(InboundFormat::OpenAi),
            WireFormat::ChatCompletions
        );
        assert_eq!(
            WireFormat::from(InboundFormat::Anthropic),
            WireFormat::Messages
        );
        assert_eq!(WireFormat::from(InboundFormat::Gemini), WireFormat::Gemini);
    }
}

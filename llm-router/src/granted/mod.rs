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

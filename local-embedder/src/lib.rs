//! The local embedding model, run in the process on the pure-Rust `tract` engine.
//!
//! [`TractLocalModel`] implements [`LocalModel`]. It names no model: the caller hands it the ONNX
//! bytes, the tokenizer and the [`LocalModelSettings`] from the asset manifest. `tract` builds like
//! any Rust crate, so this links into a static binary with no native library.

use std::sync::Arc;

use nasiko_embedder::{EmbedRole, LocalModel, LocalModelError, LocalModelSettings, normalize};
use tokenizers::{Encoding, Tokenizer, TruncationParams};
use tract_onnx::prelude::*;

/// Characters kept per token of the limit before a text is tokenized. Tokenizing costs time in
/// the length of the whole text, though only `max_tokens` are kept, so a long text is cut first;
/// no token is this long, so the cut never changes which tokens are kept.
const MAX_CHARS_PER_TOKEN: usize = 16;

/// An encoder input, matched by its name in the model.
#[derive(Debug, Clone, Copy)]
enum ModelInput {
    TokenIds,
    AttentionMask,
    TokenTypes,
}

impl ModelInput {
    fn named(name: &str) -> Option<Self> {
        match name {
            "input_ids" => Some(Self::TokenIds),
            "attention_mask" => Some(Self::AttentionMask),
            "token_type_ids" => Some(Self::TokenTypes),
            _ => None,
        }
    }

    fn values(self, encoding: &Encoding) -> &[u32] {
        match self {
            Self::TokenIds => encoding.get_ids(),
            Self::AttentionMask => encoding.get_attention_mask(),
            Self::TokenTypes => encoding.get_type_ids(),
        }
    }
}

/// An ONNX encoder and its tokenizer, ready to embed. Built once; every call reuses the
/// optimised plan, and calls may run at the same time.
pub struct TractLocalModel {
    plan: Arc<TypedRunnableModel>,
    tokenizer: Tokenizer,
    inputs: Vec<ModelInput>,
    settings: LocalModelSettings,
}

impl TractLocalModel {
    /// Reads the tokenizer and the model, and optimises the model for one text of any length.
    pub fn from_bytes(
        model: &[u8],
        tokenizer_json: &[u8],
        settings: LocalModelSettings,
    ) -> Result<Self, LocalModelError> {
        let tokenizer = load_tokenizer(tokenizer_json, settings.max_tokens)?;
        let mut graph = tract_onnx::onnx()
            .model_for_read(&mut &model[..])
            .map_err(failed("read the model"))?;
        let inputs = graph
            .input_outlets()
            .map_err(failed("list the model's inputs"))?
            .iter()
            .map(|outlet| {
                let name = &graph.node(outlet.node).name;
                ModelInput::named(name)
                    .ok_or_else(|| LocalModelError(format!("unexpected model input {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let sequence = graph.symbols.sym("S");
        for index in 0..inputs.len() {
            graph
                .set_input_fact(index, i64::fact([1.to_dim(), sequence.to_dim()]).into())
                .map_err(failed("shape the model's inputs"))?;
        }
        let plan = graph
            .into_optimized()
            .map_err(failed("optimise the model"))?
            .into_runnable()
            .map_err(failed("prepare the model"))?;
        Ok(Self {
            plan,
            tokenizer,
            inputs,
            settings,
        })
    }

    /// The first token's output (CLS pooling), scaled to length 1.
    fn embed_one(&self, text: &str) -> Result<Vec<f32>, LocalModelError> {
        let text = first_chars(text, self.settings.max_tokens * MAX_CHARS_PER_TOKEN);
        let encoding = self
            .tokenizer
            .encode(text, true)
            .map_err(failed("tokenize a text"))?;
        let length = encoding.get_ids().len();
        // A text that tokenizes to nothing (a tokenizer that adds no [CLS]) has no first token to
        // pool, and the engine panics on an empty sequence.
        if length == 0 {
            return Err(LocalModelError(
                "the text has no tokens for the model to read".into(),
            ));
        }
        let tensors = self
            .inputs
            .iter()
            .map(|input| {
                let values = input
                    .values(&encoding)
                    .iter()
                    .map(|&v| i64::from(v))
                    .collect();
                tract_ndarray::Array2::from_shape_vec((1, length), values)
                    .map(|array| array.into_tensor().into())
                    .map_err(failed("shape a text's tokens"))
            })
            .collect::<Result<TVec<TValue>, _>>()?;
        let outputs = self.plan.run(tensors).map_err(failed("run the model"))?;
        let hidden = outputs[0].clone().into_tensor();
        if hidden.shape().last() != Some(&self.settings.dim) {
            return Err(LocalModelError(format!(
                "the model's output is {:?}, not {} numbers per token",
                hidden.shape(),
                self.settings.dim
            )));
        }
        let view = hidden
            .try_as_plain_ram()
            .map_err(failed("read the model's output"))?;
        let values = view
            .as_slice::<f32>()
            .map_err(failed("read the model's output"))?;
        let first_token = values
            .get(..self.settings.dim)
            .ok_or_else(|| LocalModelError("the model returned no token".into()))?;
        Ok(normalize(first_token.to_vec()))
    }
}

/// `text` cut to its first `limit` characters, on a character boundary.
fn first_chars(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

impl LocalModel for TractLocalModel {
    fn embed(&self, texts: &[String], role: EmbedRole) -> Result<Vec<Vec<f32>>, LocalModelError> {
        texts
            .iter()
            .map(|text| match role {
                EmbedRole::Query => {
                    self.embed_one(&format!("{}{text}", self.settings.query_prefix))
                }
                EmbedRole::Item => self.embed_one(text),
            })
            .collect()
    }
}

fn load_tokenizer(json: &[u8], max_tokens: usize) -> Result<Tokenizer, LocalModelError> {
    let mut tokenizer = Tokenizer::from_bytes(json).map_err(failed("read the tokenizer"))?;
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: max_tokens,
            ..Default::default()
        }))
        .map_err(failed("set the token limit"))?;
    tokenizer.with_padding(None);
    Ok(tokenizer)
}

fn failed<E: std::fmt::Display>(step: &'static str) -> impl Fn(E) -> LocalModelError {
    move |error| LocalModelError(format!("couldn't {step}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-word tokenizer, enough to reach the model step.
    const TINY_TOKENIZER: &str = r#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],
        "normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,"decoder":null,
        "model":{"type":"WordLevel","vocab":{"[UNK]":0,"hello":1},"unk_token":"[UNK]"}}"#;

    fn settings() -> LocalModelSettings {
        LocalModelSettings {
            query_prefix: "query: ".into(),
            max_tokens: 512,
            dim: 384,
        }
    }

    #[test]
    fn a_broken_tokenizer_is_refused() {
        let error = TractLocalModel::from_bytes(b"", b"not json", settings())
            .err()
            .expect("refused");
        assert!(error.0.contains("tokenizer"), "{}", error.0);
    }

    #[test]
    fn a_broken_model_is_refused() {
        let error =
            TractLocalModel::from_bytes(b"not a model", TINY_TOKENIZER.as_bytes(), settings())
                .err()
                .expect("refused");
        assert!(error.0.contains("read the model"), "{}", error.0);
    }

    #[test]
    fn a_long_text_is_cut_on_a_character_boundary() {
        assert_eq!(first_chars("héllo", 2), "hé");
        assert_eq!(first_chars("héllo", 5), "héllo");
        assert_eq!(first_chars("héllo", 9), "héllo");
        assert_eq!(first_chars("", 3), "");
    }
}

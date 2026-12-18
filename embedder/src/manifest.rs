//! The manifest that ships with the assets: what each file is and how to check it.

use serde::Deserialize;

pub(crate) const ROLE_LOCAL_MODEL: &str = "local_model";
pub(crate) const ROLE_LOCAL_TOKENIZER: &str = "local_model_tokenizer";
pub(crate) const ROLE_SHRINK_PREFIX: &str = "shrink_";
pub(crate) const ROLE_ROTATION_PREFIX: &str = "rotation_";
/// What the local model's identity starts with: no provider's does.
pub(crate) const LOCAL_IDENTITY_PREFIX: &str = "local/";
/// The only pooling supported: the first token's output is the text's vector.
pub(crate) const POOLING_CLS: &str = "cls";

#[derive(Debug, Deserialize)]
pub(crate) struct Manifest {
    pub(crate) files: Vec<ManifestEntry>,
}

/// One file. Fields beyond `name`, `role`, `bytes` and `sha256` apply to the matrices only.
#[derive(Debug, Deserialize)]
pub(crate) struct ManifestEntry {
    pub(crate) name: String,
    pub(crate) role: String,
    pub(crate) bytes: usize,
    pub(crate) sha256: String,
    pub(crate) shape: Option<[usize; 2]>,
    pub(crate) dtype: Option<String>,
    pub(crate) quantization: Option<Quantization>,
    /// The `provider/model` identity of the vectors a shrink matrix applies to.
    pub(crate) source_identity: Option<String>,
    /// sha256 of the shrink matrix decoded to float32 (row-major, little-endian), as the
    /// exporter computed it: a loader that decodes differently can't pass.
    pub(crate) dequantized_sha256: Option<String>,
    /// For a rotation: the shrink file and local model it was fitted on.
    pub(crate) fitted_on: Option<FittedOn>,
    /// For the local model: the `local/<name>` identity of the vectors it makes, which names the
    /// rows lifted from them.
    pub(crate) identity: Option<String>,
    /// For the local model: text put before every question.
    pub(crate) query_prefix: Option<String>,
    /// For the local model: tokens kept per text; the rest is cut.
    pub(crate) max_tokens: Option<usize>,
    /// For the local model: how its token outputs become one vector (`cls`: the first token's).
    pub(crate) pooling: Option<String>,
    /// For the local model: numbers per vector.
    pub(crate) dim: Option<usize>,
    /// For a shrink matrix or a rotation: the agent shortlist's floor for a question shrunk by it
    /// (provider up) or turned by it (local model): below it, no agent counts as a match.
    pub(crate) score_floor: Option<f32>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Quantization {
    pub(crate) bits: u32,
    pub(crate) group: usize,
    pub(crate) scale_dtype: String,
    pub(crate) symmetric: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FittedOn {
    pub(crate) shrink: String,
    pub(crate) local_model: String,
}

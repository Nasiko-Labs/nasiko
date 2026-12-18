//! Small, valid assets for tests, here and in crates that use the embedder (feature `testing`):
//! one 4-number space over 64-number stored vectors, a full-rank 4-bit shrink matrix, a rotation,
//! and placeholder model files.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::assets::{AssetError, EmbeddingAssets};
use crate::matrix::{INT4_GROUP, INT4_NIBBLE_OFFSET, decode_int4};

/// The provider identity the tiny space shrinks.
pub const TINY_SOURCE_IDENTITY: &str = "openai/text-embedding-3-small";
/// The local model's identity in the sample manifest.
pub const TINY_LOCAL_IDENTITY: &str = "local/tiny";
/// Numbers per stored vector in the tiny space.
pub const TINY_STORED_DIM: usize = 64;
/// Numbers per vector in the tiny space (and from its local model).
pub const TINY_DIM: usize = 4;
/// The tiny space's shortlist floor for a shrunk provider question.
pub const TINY_SHRUNK_FLOOR: f32 = 0.24;
/// The tiny space's shortlist floor for a rotated local question.
pub const TINY_ROTATED_FLOOR: f32 = 0.27;
/// `0.5` as float16: the scale of every weight group.
const HALF_SCALE_BITS: u16 = 0x3800;

/// A full-rank `4 × 64` shrink matrix's integer weights (`q` in `-7..=7`; each weight is `q × 0.5`).
pub fn sample_q() -> Vec<Vec<i8>> {
    (0..TINY_DIM)
        .map(|i| {
            (0..TINY_STORED_DIM)
                .map(|j| ((i * 5 + j * 3 + i * j) % 15) as i8 - 7)
                .collect()
        })
        .collect()
}

/// A signed permutation, row-major: orthogonal, so it keeps lengths and dot products.
pub fn sample_rotation() -> Vec<f32> {
    vec![
        0.0, 1.0, 0.0, 0.0, //
        -1.0, 0.0, 0.0, 0.0, //
        0.0, 0.0, 0.0, 1.0, //
        0.0, 0.0, 1.0, 0.0,
    ]
}

/// Packs integer weights (`-7..=7`) with one scale per group of 32, in the exporter's layout.
pub fn encode_int4(q: &[Vec<i8>], scale_bits: u16) -> Vec<u8> {
    let mut bytes: Vec<u8> = q
        .iter()
        .flat_map(|row| {
            row.as_chunks::<2>().0.iter().map(|[even, odd]| {
                let low = (even + INT4_NIBBLE_OFFSET) as u8;
                let high = (odd + INT4_NIBBLE_OFFSET) as u8;
                low | (high << 4)
            })
        })
        .collect();
    let scales = q.len() * (q[0].len() / INT4_GROUP);
    for _ in 0..scales {
        bytes.extend_from_slice(&scale_bits.to_le_bytes());
    }
    bytes
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The tiny asset set's manifest and files, editable before loading.
pub struct TinyAssets {
    pub manifest: Value,
    pub files: Vec<(&'static str, Vec<u8>)>,
}

impl Default for TinyAssets {
    fn default() -> Self {
        Self::new()
    }
}

impl TinyAssets {
    pub fn new() -> Self {
        let model = b"model bytes".to_vec();
        let tokenizer = b"tokenizer bytes".to_vec();
        let shrink = encode_int4(&sample_q(), HALF_SCALE_BITS);
        let dequantized = decode_int4(&shrink, TINY_DIM, TINY_STORED_DIM)
            .expect("valid sample")
            .to_le_bytes();
        let rotation: Vec<u8> = sample_rotation()
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let manifest = json!({ "files": [
            { "name": "model.onnx", "role": "local_model", "bytes": model.len(), "sha256": sha256_hex(&model),
              "identity": TINY_LOCAL_IDENTITY, "query_prefix": "query: ", "max_tokens": 512, "pooling": "cls", "dim": TINY_DIM },
            { "name": "tokenizer.json", "role": "local_model_tokenizer", "bytes": tokenizer.len(),
              "sha256": sha256_hex(&tokenizer) },
            { "name": "P_openai.bin", "role": "shrink_openai", "bytes": shrink.len(), "sha256": sha256_hex(&shrink),
              "shape": [TINY_DIM, TINY_STORED_DIM], "dtype": "int4",
              "quantization": { "bits": 4, "group": 32, "scale_dtype": "float16", "symmetric": true },
              "source_identity": TINY_SOURCE_IDENTITY, "dequantized_sha256": sha256_hex(&dequantized),
              "score_floor": TINY_SHRUNK_FLOOR },
            { "name": "R_O.bin", "role": "rotation_openai", "bytes": rotation.len(), "sha256": sha256_hex(&rotation),
              "shape": [TINY_DIM, TINY_DIM], "dtype": "float32",
              "fitted_on": { "shrink": sha256_hex(&shrink), "local_model": sha256_hex(&model) },
              "score_floor": TINY_ROTATED_FLOOR },
        ]});
        Self {
            manifest,
            files: vec![
                ("model.onnx", model),
                ("tokenizer.json", tokenizer),
                ("P_openai.bin", shrink),
                ("R_O.bin", rotation),
            ],
        }
    }

    /// The manifest entry for `name`, to edit before [`Self::load`].
    pub fn entry(&mut self, name: &str) -> &mut Value {
        self.manifest["files"]
            .as_array_mut()
            .expect("files array")
            .iter_mut()
            .find(|entry| entry["name"] == name)
            .expect("sample entry")
    }

    /// Loads the set through [`EmbeddingAssets::from_bytes`]. The file bytes are leaked, as the
    /// compiled-in assets are `'static`.
    pub fn load(self) -> Result<EmbeddingAssets, AssetError> {
        let files: Vec<(&str, &'static [u8])> = self
            .files
            .into_iter()
            .map(|(name, bytes)| (name, &*Box::leak(bytes.into_boxed_slice())))
            .collect();
        EmbeddingAssets::from_bytes(&self.manifest.to_string(), files)
    }
}

/// The tiny asset set, loaded.
pub fn tiny_assets() -> EmbeddingAssets {
    TinyAssets::new().load().expect("the tiny assets are valid")
}

//! Loading the asset files: every file is checked against the manifest before it's used.

use std::collections::{HashMap, HashSet};

use sha2::{Digest, Sha256};

use crate::local::LocalModelSettings;
use crate::manifest::{
    Manifest, ManifestEntry, POOLING_CLS, Quantization, ROLE_LOCAL_MODEL, ROLE_LOCAL_TOKENIZER,
    ROLE_ROTATION_PREFIX, ROLE_SHRINK_PREFIX,
};
use crate::matrix::{INT4_GROUP, Matrix, decode_f32, decode_int4};
use crate::space::{ProviderSpace, SpaceError, SpaceParts};

/// Why the assets were refused. Any of these stops startup: a wrong file must never reach search.
#[derive(Debug, thiserror::Error)]
pub enum AssetError {
    #[error("the asset manifest is not valid: {0}")]
    Manifest(#[from] serde_json::Error),
    #[error("{0} is listed in the manifest but was not provided")]
    MissingFile(String),
    #[error("{0} was provided but is not in the manifest")]
    UnlistedFile(String),
    #[error("{name} is {actual} bytes; the manifest says {expected}")]
    Size {
        name: String,
        expected: usize,
        actual: usize,
    },
    #[error("{name} does not match its manifest sha256")]
    Checksum { name: String },
    #[error("the manifest has no file with role {0}")]
    MissingRole(String),
    #[error("the manifest has more than one file with role {0}")]
    DuplicateRole(String),
    #[error("{name}: {reason}")]
    Format { name: String, reason: String },
    #[error("{name} decodes to different weights than the exporter computed")]
    Decoding { name: String },
    #[error("{name}: {reason}")]
    Rotation { name: String, reason: String },
    #[error("{name} lacks full row rank, so it has no pseudo-inverse")]
    Singular { name: String },
    #[error(
        "{name}: a lifted vector shrinks back at cosine {cosine} to its rotation, below the required minimum"
    )]
    LiftCheck { name: String, cosine: f32 },
}

/// The verified assets: one [`ProviderSpace`] per shrink matrix, and the local model's files and
/// settings.
#[derive(Debug)]
pub struct EmbeddingAssets {
    spaces: Vec<ProviderSpace>,
    local_model: &'static [u8],
    local_tokenizer: &'static [u8],
    local_model_settings: LocalModelSettings,
}

impl EmbeddingAssets {
    /// Checks every file against `manifest_json` (size, sha256, shape, encoding), pairs each
    /// shrink matrix with the rotation fitted on it and the local model, and builds the spaces.
    ///
    /// Blocking, about a second of CPU (the model's sha256 and each space's lift): call it once
    /// at startup, from a blocking thread in async code, never while serving a request.
    pub fn from_bytes<'a>(
        manifest_json: &str,
        files: impl IntoIterator<Item = (&'a str, &'static [u8])>,
    ) -> Result<Self, AssetError> {
        let manifest: Manifest = serde_json::from_str(manifest_json)?;
        let files = verified_files(&manifest, files)?;
        let local_model = single_role(&manifest, ROLE_LOCAL_MODEL)?;
        let local_tokenizer = single_role(&manifest, ROLE_LOCAL_TOKENIZER)?;
        let local_model_settings = local_model_settings(local_model)?;
        check_rotations_have_a_shrink(&manifest)?;
        let spaces = manifest
            .files
            .iter()
            .filter(|entry| entry.role.starts_with(ROLE_SHRINK_PREFIX))
            .map(|shrink| build_space(&manifest, &files, shrink, &local_model.sha256))
            .collect::<Result<Vec<_>, _>>()?;
        check_unique_sources(&spaces)?;
        if let Some(space) = spaces
            .iter()
            .find(|space| space.dim() != local_model_settings.dim)
        {
            return Err(format_error(
                local_model,
                &format!(
                    "makes {}-number vectors, but the {} space is {} wide",
                    local_model_settings.dim,
                    space.source_identity(),
                    space.dim()
                ),
            ));
        }
        Ok(Self {
            spaces,
            local_model: files[&local_model.name],
            local_tokenizer: files[&local_tokenizer.name],
            local_model_settings,
        })
    }

    pub fn spaces(&self) -> &[ProviderSpace] {
        &self.spaces
    }

    /// The space that shrinks stored vectors with this identity: a provider's own, or one lifted
    /// into it. `None` for any other model, which keeps today's behaviour.
    pub fn space_storing(&self, identity: &str) -> Option<&ProviderSpace> {
        self.spaces.iter().find(|space| space.stores(identity))
    }

    /// The local model, as ONNX bytes.
    pub fn local_model(&self) -> &'static [u8] {
        self.local_model
    }

    /// The local model's tokenizer, as `tokenizer.json` bytes.
    pub fn local_tokenizer(&self) -> &'static [u8] {
        self.local_tokenizer
    }

    /// How to call the local model.
    pub fn local_model_settings(&self) -> &LocalModelSettings {
        &self.local_model_settings
    }
}

fn local_model_settings(entry: &ManifestEntry) -> Result<LocalModelSettings, AssetError> {
    if entry.pooling.as_deref() != Some(POOLING_CLS) {
        return Err(format_error(entry, "has no pooling, or one other than cls"));
    }
    Ok(LocalModelSettings {
        query_prefix: entry
            .query_prefix
            .clone()
            .ok_or_else(|| format_error(entry, "has no query_prefix"))?,
        max_tokens: entry
            .max_tokens
            .filter(|tokens| *tokens > 0)
            .ok_or_else(|| format_error(entry, "has no max_tokens"))?,
        dim: entry
            .dim
            .filter(|dim| *dim > 0)
            .ok_or_else(|| format_error(entry, "has no dim"))?,
    })
}

fn verified_files<'a>(
    manifest: &Manifest,
    files: impl IntoIterator<Item = (&'a str, &'static [u8])>,
) -> Result<HashMap<String, &'static [u8]>, AssetError> {
    let provided: HashMap<String, &'static [u8]> = files
        .into_iter()
        .map(|(name, bytes)| (name.to_owned(), bytes))
        .collect();
    if let Some(unlisted) = provided
        .keys()
        .find(|name| !manifest.files.iter().any(|entry| &entry.name == *name))
    {
        return Err(AssetError::UnlistedFile(unlisted.clone()));
    }
    for entry in &manifest.files {
        let bytes = provided
            .get(&entry.name)
            .ok_or_else(|| AssetError::MissingFile(entry.name.clone()))?;
        if bytes.len() != entry.bytes {
            return Err(AssetError::Size {
                name: entry.name.clone(),
                expected: entry.bytes,
                actual: bytes.len(),
            });
        }
        if sha256_hex(bytes) != entry.sha256 {
            return Err(AssetError::Checksum {
                name: entry.name.clone(),
            });
        }
    }
    Ok(provided)
}

fn single_role<'m>(manifest: &'m Manifest, role: &str) -> Result<&'m ManifestEntry, AssetError> {
    let mut matching = manifest.files.iter().filter(|entry| entry.role == role);
    let entry = matching
        .next()
        .ok_or_else(|| AssetError::MissingRole(role.to_owned()))?;
    if matching.next().is_some() {
        return Err(AssetError::DuplicateRole(role.to_owned()));
    }
    Ok(entry)
}

fn check_rotations_have_a_shrink(manifest: &Manifest) -> Result<(), AssetError> {
    let shrink_shas: HashSet<&str> = manifest
        .files
        .iter()
        .filter(|entry| entry.role.starts_with(ROLE_SHRINK_PREFIX))
        .map(|entry| entry.sha256.as_str())
        .collect();
    for rotation in manifest
        .files
        .iter()
        .filter(|entry| entry.role.starts_with(ROLE_ROTATION_PREFIX))
    {
        let fitted_on_a_listed_shrink = rotation
            .fitted_on
            .as_ref()
            .is_some_and(|fitted| shrink_shas.contains(fitted.shrink.as_str()));
        if !fitted_on_a_listed_shrink {
            return Err(rotation_error(
                rotation,
                "was not fitted on any shrink matrix in the manifest",
            ));
        }
    }
    Ok(())
}

fn build_space(
    manifest: &Manifest,
    files: &HashMap<String, &'static [u8]>,
    shrink_entry: &ManifestEntry,
    local_model_sha256: &str,
) -> Result<ProviderSpace, AssetError> {
    let source_identity = shrink_entry
        .source_identity
        .clone()
        .ok_or_else(|| format_error(shrink_entry, "has no source_identity"))?;
    let shrink = decode_shrink(shrink_entry, files[&shrink_entry.name])?;
    let rotation_entry = rotation_fitted_on(manifest, shrink_entry, local_model_sha256)?;
    let rotation = decode_rotation(rotation_entry, files[&rotation_entry.name], shrink.rows)?;
    let parts = SpaceParts {
        source_identity,
        shrink,
        shrink_sha256: shrink_entry.sha256.clone(),
        rotation,
        rotation_name: file_stem(&rotation_entry.name).to_owned(),
        rotation_sha256: rotation_entry.sha256.clone(),
    };
    ProviderSpace::new(parts).map_err(|error| match error {
        SpaceError::Singular => AssetError::Singular {
            name: shrink_entry.name.clone(),
        },
        SpaceError::LiftCheckFailed { cosine } => AssetError::LiftCheck {
            name: shrink_entry.name.clone(),
            cosine,
        },
    })
}

fn decode_shrink(entry: &ManifestEntry, bytes: &[u8]) -> Result<Matrix, AssetError> {
    let supported = Quantization {
        bits: 4,
        group: INT4_GROUP,
        scale_dtype: "float16".to_owned(),
        symmetric: true,
    };
    if entry.dtype.as_deref() != Some("int4") || entry.quantization.as_ref() != Some(&supported) {
        return Err(format_error(
            entry,
            "is not a 4-bit matrix with float16 scales per 32 inputs",
        ));
    }
    let [rows, cols] = entry
        .shape
        .ok_or_else(|| format_error(entry, "has no shape"))?;
    let matrix = decode_int4(bytes, rows, cols)
        .ok_or_else(|| format_error(entry, "doesn't fit its shape in the 4-bit layout"))?;
    let expected = entry
        .dequantized_sha256
        .as_deref()
        .ok_or_else(|| format_error(entry, "has no dequantized_sha256"))?;
    if sha256_hex(&matrix.to_le_bytes()) != expected {
        return Err(AssetError::Decoding {
            name: entry.name.clone(),
        });
    }
    Ok(matrix)
}

fn rotation_fitted_on<'m>(
    manifest: &'m Manifest,
    shrink_entry: &ManifestEntry,
    local_model_sha256: &str,
) -> Result<&'m ManifestEntry, AssetError> {
    let mut fitted = manifest.files.iter().filter(|entry| {
        entry.role.starts_with(ROLE_ROTATION_PREFIX)
            && entry
                .fitted_on
                .as_ref()
                .is_some_and(|fitted| fitted.shrink == shrink_entry.sha256)
    });
    let rotation = fitted
        .next()
        .ok_or_else(|| rotation_error(shrink_entry, "has no rotation fitted on it"))?;
    if fitted.next().is_some() {
        return Err(rotation_error(
            shrink_entry,
            "has more than one rotation fitted on it",
        ));
    }
    let same_model = rotation
        .fitted_on
        .as_ref()
        .is_some_and(|fitted| fitted.local_model == local_model_sha256);
    if !same_model {
        return Err(rotation_error(
            rotation,
            "was fitted on a different local model",
        ));
    }
    Ok(rotation)
}

fn decode_rotation(entry: &ManifestEntry, bytes: &[u8], dim: usize) -> Result<Matrix, AssetError> {
    if entry.dtype.as_deref() != Some("float32") {
        return Err(format_error(entry, "is not a float32 matrix"));
    }
    if entry.shape != Some([dim, dim]) {
        return Err(format_error(
            entry,
            &format!("is not {dim} × {dim}, the width of its space"),
        ));
    }
    decode_f32(bytes, dim, dim).ok_or_else(|| format_error(entry, "doesn't fit its shape"))
}

fn check_unique_sources(spaces: &[ProviderSpace]) -> Result<(), AssetError> {
    let mut seen = HashSet::new();
    for space in spaces {
        if !seen.insert(space.source_identity()) {
            return Err(AssetError::DuplicateRole(format!(
                "shrink for {}",
                space.source_identity()
            )));
        }
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn file_stem(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

fn format_error(entry: &ManifestEntry, reason: &str) -> AssetError {
    AssetError::Format {
        name: entry.name.clone(),
        reason: reason.to_owned(),
    }
}

fn rotation_error(entry: &ManifestEntry, reason: &str) -> AssetError {
    AssetError::Rotation {
        name: entry.name.clone(),
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matrix::tests::encode_int4;
    use crate::space::tests::{sample_q, sample_rotation};
    use serde_json::{Value, json};

    const OPENAI: &str = "openai/text-embedding-3-small";
    const HALF_SCALE_BITS: u16 = 0x3800;

    struct Sample {
        manifest: Value,
        files: Vec<(&'static str, Vec<u8>)>,
    }

    impl Sample {
        fn new() -> Self {
            let model = b"model bytes".to_vec();
            let tokenizer = b"tokenizer bytes".to_vec();
            let shrink = encode_int4(&sample_q(), HALF_SCALE_BITS);
            let dequantized = decode_int4(&shrink, 4, 64)
                .expect("valid sample")
                .to_le_bytes();
            let rotation: Vec<u8> = sample_rotation()
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            let manifest = json!({ "files": [
                { "name": "model.onnx", "role": "local_model", "bytes": model.len(), "sha256": sha256_hex(&model),
                  "query_prefix": "query: ", "max_tokens": 512, "pooling": "cls", "dim": 4 },
                { "name": "tokenizer.json", "role": "local_model_tokenizer", "bytes": tokenizer.len(),
                  "sha256": sha256_hex(&tokenizer) },
                { "name": "P_openai.bin", "role": "shrink_openai", "bytes": shrink.len(), "sha256": sha256_hex(&shrink),
                  "shape": [4, 64], "dtype": "int4",
                  "quantization": { "bits": 4, "group": 32, "scale_dtype": "float16", "symmetric": true },
                  "source_identity": OPENAI, "dequantized_sha256": sha256_hex(&dequantized) },
                { "name": "R_O.bin", "role": "rotation_openai", "bytes": rotation.len(), "sha256": sha256_hex(&rotation),
                  "shape": [4, 4], "dtype": "float32",
                  "fitted_on": { "shrink": sha256_hex(&shrink), "local_model": sha256_hex(&model) } },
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

        fn entry(&mut self, name: &str) -> &mut Value {
            self.manifest["files"]
                .as_array_mut()
                .expect("files array")
                .iter_mut()
                .find(|entry| entry["name"] == name)
                .expect("sample entry")
        }

        fn load(self) -> Result<EmbeddingAssets, AssetError> {
            let files: Vec<(&str, &'static [u8])> = self
                .files
                .into_iter()
                .map(|(name, bytes)| (name, &*Box::leak(bytes.into_boxed_slice())))
                .collect();
            EmbeddingAssets::from_bytes(&self.manifest.to_string(), files)
        }
    }

    #[test]
    fn a_valid_set_loads_into_one_space_per_shrink_matrix() {
        let assets = Sample::new().load().expect("valid sample");
        assert_eq!(assets.spaces().len(), 1);
        let space = assets.space_storing(OPENAI).expect("openai space");
        assert_eq!(
            space
                .rotated_identity()
                .split(" via ")
                .nth(1)
                .map(|r| &r[..4]),
            Some("R_O:")
        );
        assert!(assets.space_storing(space.lifted_identity()).is_some());
        assert!(
            assets
                .space_storing("gemini/gemini-embedding-001")
                .is_none()
        );
        assert_eq!(assets.local_model(), b"model bytes");
        assert_eq!(assets.local_tokenizer(), b"tokenizer bytes");
        assert_eq!(
            assets.local_model_settings(),
            &LocalModelSettings {
                query_prefix: "query: ".into(),
                max_tokens: 512,
                dim: 4,
            }
        );
    }

    #[test]
    fn a_local_model_of_another_width_or_pooling_is_refused() {
        let mut wider = Sample::new();
        wider.entry("model.onnx")["dim"] = json!(8);
        assert!(
            matches!(wider.load(), Err(AssetError::Format { name, .. }) if name == "model.onnx")
        );

        let mut mean_pooled = Sample::new();
        mean_pooled.entry("model.onnx")["pooling"] = json!("mean");
        assert!(matches!(mean_pooled.load(), Err(AssetError::Format { .. })));

        let mut no_prefix = Sample::new();
        no_prefix.entry("model.onnx")["query_prefix"] = Value::Null;
        assert!(matches!(no_prefix.load(), Err(AssetError::Format { .. })));
    }

    #[test]
    fn a_changed_file_is_refused() {
        let mut sample = Sample::new();
        sample.files[0].1[0] ^= 1;
        assert!(
            matches!(sample.load(), Err(AssetError::Checksum { name }) if name == "model.onnx")
        );
    }

    #[test]
    fn a_file_of_the_wrong_size_is_refused() {
        let mut sample = Sample::new();
        sample.files[1].1.push(0);
        assert!(matches!(sample.load(), Err(AssetError::Size { .. })));
    }

    #[test]
    fn a_missing_or_unlisted_file_is_refused() {
        let mut missing = Sample::new();
        missing.files.pop();
        assert!(matches!(missing.load(), Err(AssetError::MissingFile(name)) if name == "R_O.bin"));

        let mut unlisted = Sample::new();
        unlisted.files.push(("extra.bin", vec![1]));
        assert!(
            matches!(unlisted.load(), Err(AssetError::UnlistedFile(name)) if name == "extra.bin")
        );
    }

    #[test]
    fn a_shrink_matrix_that_decodes_differently_is_refused() {
        let mut sample = Sample::new();
        sample.entry("P_openai.bin")["dequantized_sha256"] = json!("0".repeat(64));
        assert!(matches!(sample.load(), Err(AssetError::Decoding { .. })));
    }

    #[test]
    fn an_unsupported_quantization_is_refused() {
        let mut sample = Sample::new();
        sample.entry("P_openai.bin")["quantization"]["bits"] = json!(8);
        assert!(matches!(sample.load(), Err(AssetError::Format { .. })));
    }

    #[test]
    fn a_rotation_fitted_on_another_model_or_matrix_is_refused() {
        let mut other_model = Sample::new();
        other_model.entry("R_O.bin")["fitted_on"]["local_model"] = json!("f".repeat(64));
        assert!(
            matches!(other_model.load(), Err(AssetError::Rotation { name, .. }) if name == "R_O.bin")
        );

        let mut other_matrix = Sample::new();
        other_matrix.entry("R_O.bin")["fitted_on"]["shrink"] = json!("f".repeat(64));
        assert!(matches!(
            other_matrix.load(),
            Err(AssetError::Rotation { .. })
        ));
    }
}

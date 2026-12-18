//! One provider's 384-number search space: how its vectors are shrunk, how local vectors are
//! turned into it, and how a local vector is lifted to be stored beside its vectors.

use sha2::{Digest, Sha256};

use crate::matrix::{Matrix, dot, normalize, pseudo_inverse_times};

/// Characters of a sha256 kept in an identity.
const IDENTITY_SHA_CHARS: usize = 8;
/// The lowest cosine allowed between `shrink(lift(a))` and `rotate(a)` on the startup check.
/// The two are equal in exact arithmetic; float32 storage costs less than `1e-6`.
pub(crate) const LIFT_MIN_COSINE: f32 = 0.9999;

/// A vector had the wrong number of entries for the step it was given to.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected a vector of {expected} numbers, got {actual}")]
pub struct VectorLengthError {
    pub expected: usize,
    pub actual: usize,
}

/// The shrink matrix, rotation and lift of one provider, with the identities of what each makes.
#[derive(Debug)]
pub struct ProviderSpace {
    source_identity: String,
    index_identity: String,
    rotated_identity: String,
    lifted_identity: String,
    shrink: Matrix,
    rotation: Matrix,
    lift: Matrix,
    shrunk_floor: f32,
    rotated_floor: f32,
}

/// What [`ProviderSpace::new`] is built from: the decoded matrices and the manifest facts that
/// name them.
pub(crate) struct SpaceParts {
    pub(crate) source_identity: String,
    /// The local model's `local/<name>` identity.
    pub(crate) local_identity: String,
    pub(crate) shrink: Matrix,
    pub(crate) shrink_sha256: String,
    pub(crate) rotation: Matrix,
    pub(crate) rotation_name: String,
    pub(crate) rotation_sha256: String,
    /// The shortlist floor for a provider question shrunk into this space.
    pub(crate) shrunk_floor: f32,
    /// The shortlist floor for a local question turned into this space.
    pub(crate) rotated_floor: f32,
}

/// Why a space couldn't be built from otherwise valid files.
#[derive(Debug)]
pub(crate) enum SpaceError {
    /// The shrink matrix lacks full row rank, so it has no pseudo-inverse.
    Singular,
    /// Shrinking a lifted check vector didn't give back its rotation.
    LiftCheckFailed { cosine: f32 },
}

impl ProviderSpace {
    /// Computes the lift and checks it on a fixed vector before the space is used.
    pub(crate) fn new(parts: SpaceParts) -> Result<Self, SpaceError> {
        let lift =
            pseudo_inverse_times(&parts.shrink, &parts.rotation).ok_or(SpaceError::Singular)?;
        let index_identity = format!(
            "{}+p{}:{}",
            parts.source_identity,
            parts.shrink.rows,
            short_sha(&parts.shrink_sha256)
        );
        let space = Self {
            rotated_identity: format!(
                "{index_identity} via {}:{}",
                parts.rotation_name,
                short_sha(&parts.rotation_sha256)
            ),
            // The local model it came from and the provider it was lifted into, so a lifted row
            // can never pass for a provider's. Named by the hashes of the two files the lift is
            // computed from, not of the computed matrix: float results can differ in the last bit
            // between CPUs, and every replica must give stored lifted rows the same identity.
            lifted_identity: format!(
                "{}+lift-into:{}:{}",
                parts.local_identity,
                parts.source_identity,
                short_sha(&hex::encode(Sha256::digest(format!(
                    "{}:{}",
                    parts.shrink_sha256, parts.rotation_sha256
                ))))
            ),
            index_identity,
            source_identity: parts.source_identity,
            shrink: parts.shrink,
            rotation: parts.rotation,
            lift,
            shrunk_floor: parts.shrunk_floor,
            rotated_floor: parts.rotated_floor,
        };
        space.check_lift()?;
        Ok(space)
    }

    fn check_lift(&self) -> Result<(), SpaceError> {
        let probe = normalize(
            (0..self.dim())
                .map(|i| ((i * 37 + 11) % 97) as f32 - 48.0)
                .collect(),
        );
        let shrunk_lift = normalize(self.shrink.apply(&self.lift.apply(&probe)));
        let rotated = normalize(self.rotation.apply(&probe));
        let cosine = dot(&shrunk_lift, &rotated);
        if cosine < LIFT_MIN_COSINE {
            return Err(SpaceError::LiftCheckFailed { cosine });
        }
        Ok(())
    }

    /// The `provider/model` identity of the stored vectors this space shrinks.
    pub fn source_identity(&self) -> &str {
        &self.source_identity
    }

    /// The identity of a shrunk provider vector: the source identity, the width and the shrink
    /// matrix's hash.
    pub fn index_identity(&self) -> &str {
        &self.index_identity
    }

    /// The identity of a local vector turned into this space: the index identity and the
    /// rotation's hash.
    pub fn rotated_identity(&self) -> &str {
        &self.rotated_identity
    }

    /// The identity a lifted vector is stored under, which tells it apart from a provider vector:
    /// `<local model>+lift-into:<provider/model>:<hash of the shrink matrix and rotation>`.
    pub fn lifted_identity(&self) -> &str {
        &self.lifted_identity
    }

    /// Whether a stored vector with this identity is shrunk by this space: a provider vector, or
    /// a local vector lifted into it.
    pub fn stores(&self, identity: &str) -> bool {
        identity == self.source_identity || identity == self.lifted_identity
    }

    /// The agent shortlist's floor for a question in this space: a provider question shrunk into
    /// it, or a local one turned into it (`local`). Shrinking and rotating shift scores, so each has
    /// its own, calibrated on off-topic questions.
    pub fn score_floor(&self, local: bool) -> f32 {
        if local {
            self.rotated_floor
        } else {
            self.shrunk_floor
        }
    }

    /// The width of the space (384).
    pub fn dim(&self) -> usize {
        self.shrink.rows
    }

    /// The width of a stored provider vector (1536 for OpenAI, 3072 for Gemini).
    pub fn stored_dim(&self) -> usize {
        self.shrink.cols
    }

    /// `P · x / ‖P · x‖`: a stored or provider vector, real or lifted, as searched.
    pub fn shrink(&self, stored: &[f32]) -> Result<Vec<f32>, VectorLengthError> {
        check_length(stored, self.stored_dim())?;
        Ok(normalize(self.shrink.apply(stored)))
    }

    /// `R · a`, scaled to length 1: a local vector turned into this space.
    pub fn rotate(&self, local: &[f32]) -> Result<Vec<f32>, VectorLengthError> {
        check_length(local, self.dim())?;
        Ok(normalize(self.rotation.apply(local)))
    }

    /// `P⁺ · R · a`: a local vector at the stored width, to be saved under
    /// [`Self::lifted_identity`]. [`Self::shrink`] gives back [`Self::rotate`] of it.
    ///
    /// It is not a provider vector and is not of length 1, so it is only searched after
    /// [`Self::shrink`]: a search at the provider's full width (the fallback switched off) must
    /// leave out or re-embed every row stored under [`Self::lifted_identity`].
    pub fn lift(&self, local: &[f32]) -> Result<Vec<f32>, VectorLengthError> {
        check_length(local, self.dim())?;
        Ok(self.lift.apply(local))
    }
}

fn check_length(vector: &[f32], expected: usize) -> Result<(), VectorLengthError> {
    if vector.len() == expected {
        Ok(())
    } else {
        Err(VectorLengthError {
            expected,
            actual: vector.len(),
        })
    }
}

fn short_sha(sha256_hex: &str) -> &str {
    &sha256_hex[..IDENTITY_SHA_CHARS.min(sha256_hex.len())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{sample_q, sample_rotation};

    fn matrix(rows: usize, cols: usize, values: Vec<f32>) -> Matrix {
        Matrix { rows, cols, values }
    }

    fn space() -> ProviderSpace {
        let shrink: Vec<f32> = sample_q()
            .iter()
            .flatten()
            .map(|q| f32::from(*q) * 0.5)
            .collect();
        ProviderSpace::new(SpaceParts {
            source_identity: "openai/text-embedding-3-small".into(),
            local_identity: "local/arctic-v2".into(),
            shrink: matrix(4, 64, shrink),
            shrink_sha256: "a".repeat(64),
            rotation: matrix(4, 4, sample_rotation()),
            rotation_name: "R_O".into(),
            rotation_sha256: "b".repeat(64),
            shrunk_floor: 0.24,
            rotated_floor: 0.27,
        })
        .expect("full-rank sample")
    }

    fn cosine(a: &[f32], b: &[f32]) -> f32 {
        dot(a, b) / (dot(a, a).sqrt() * dot(b, b).sqrt())
    }

    #[test]
    fn shrink_ignores_the_input_length() {
        let space = space();
        let x: Vec<f32> = (0..64).map(|j| (j as f32).sin()).collect();
        let scaled: Vec<f32> = x.iter().map(|v| v * 7.5).collect();
        let shrunk = space.shrink(&x).unwrap();
        assert!((dot(&shrunk, &shrunk) - 1.0).abs() < 1e-6);
        assert!(cosine(&shrunk, &space.shrink(&scaled).unwrap()) > 0.999_999);
    }

    #[test]
    fn rotation_keeps_dot_products() {
        let space = space();
        let a = normalize(vec![0.1, -0.4, 0.7, 0.2]);
        let b = normalize(vec![0.5, 0.3, -0.1, 0.6]);
        let turned = dot(&space.rotate(&a).unwrap(), &space.rotate(&b).unwrap());
        assert!((turned - dot(&a, &b)).abs() < 1e-6);
    }

    #[test]
    fn a_lifted_vector_shrinks_back_to_its_rotation() {
        let space = space();
        let a = normalize(vec![0.3, -0.2, 0.9, 0.1]);
        let lifted = space.lift(&a).unwrap();
        assert_eq!(lifted.len(), space.stored_dim());
        assert!(cosine(&space.shrink(&lifted).unwrap(), &space.rotate(&a).unwrap()) > 0.999_999);
    }

    #[test]
    fn identities_name_the_files_they_come_from() {
        let space = space();
        assert_eq!(
            space.index_identity(),
            "openai/text-embedding-3-small+p4:aaaaaaaa"
        );
        assert_eq!(
            space.rotated_identity(),
            "openai/text-embedding-3-small+p4:aaaaaaaa via R_O:bbbbbbbb"
        );
        let lift_sha = hex::encode(Sha256::digest(format!(
            "{}:{}",
            "a".repeat(64),
            "b".repeat(64)
        )));
        assert_eq!(
            space.lifted_identity(),
            format!(
                "local/arctic-v2+lift-into:openai/text-embedding-3-small:{}",
                &lift_sha[..IDENTITY_SHA_CHARS]
            )
        );
        assert!(space.stores("openai/text-embedding-3-small"));
        assert!(space.stores(space.lifted_identity()));
        assert!(!space.stores("gemini/gemini-embedding-001"));
    }

    #[test]
    fn provider_and_local_questions_have_their_own_floor() {
        let space = space();
        assert_eq!(space.score_floor(false), 0.24);
        assert_eq!(space.score_floor(true), 0.27);
    }

    #[test]
    fn a_vector_of_the_wrong_width_is_refused() {
        let space = space();
        assert_eq!(
            space.shrink(&[1.0; 63]),
            Err(VectorLengthError {
                expected: 64,
                actual: 63
            })
        );
        assert!(space.rotate(&[1.0; 5]).is_err());
        assert!(space.lift(&[1.0; 3]).is_err());
    }

    #[test]
    fn a_rank_deficient_shrink_matrix_is_refused() {
        let mut values: Vec<f32> = (0..64).map(|j| j as f32).collect();
        values.extend((0..64).map(|j| 2.0 * j as f32));
        values.extend((0..64).map(|j| (j % 7) as f32));
        values.extend((0..64).map(|j| (j % 5) as f32));
        let parts = SpaceParts {
            source_identity: "openai/text-embedding-3-small".into(),
            local_identity: "local/arctic-v2".into(),
            shrink: matrix(4, 64, values),
            shrink_sha256: "a".repeat(64),
            rotation: matrix(4, 4, sample_rotation()),
            rotation_name: "R_O".into(),
            rotation_sha256: "b".repeat(64),
            shrunk_floor: 0.24,
            rotated_floor: 0.27,
        };
        assert!(matches!(
            ProviderSpace::new(parts),
            Err(SpaceError::Singular)
        ));
    }
}

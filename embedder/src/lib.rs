//! Search at 384 numbers, and a local-model fallback for when the embedding provider is down.
//!
//! Stored provider vectors keep their full size: [`ProviderSpace::shrink`] turns one into 384
//! numbers with a trained matrix when it's loaded or searched with. During an outage a local
//! model embeds the text instead, and [`ProviderSpace::rotate`] turns its vector into the same
//! 384 space, so one index serves both. An item saved during an outage is stored at the
//! provider's size through [`ProviderSpace::lift`], and shrinks back to exactly its rotation.
//!
//! The matrices and the local model are not part of this crate: a caller hands their bytes and
//! manifest to [`EmbeddingAssets::from_bytes`], which verifies every file before anything runs.

mod assets;
mod breaker;
mod local;
mod manifest;
mod matrix;
mod provider;
mod space;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use assets::{AssetError, EmbeddingAssets};
pub use breaker::Breaker;
pub use local::{EmbedRole, LocalModel, LocalModelError, LocalModelSettings};
pub use matrix::normalize;
pub use provider::{
    EmbedFailure, EmbedFailureKind, SearchEmbeddings, StoredEmbeddings, TwoStepSearchEmbeddings,
};
pub use space::{ProviderSpace, VectorLengthError};

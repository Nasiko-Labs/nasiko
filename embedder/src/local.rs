//! The contract for the in-process model used while the provider is down.

/// What a text is: a question searched with, or an item stored and searched for. The local model
/// adds its query prefix to questions only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedRole {
    Query,
    Item,
}

/// A model that runs inside the server. Implemented outside this crate, so this crate never links
/// a model runtime.
pub trait LocalModel: Send + Sync {
    /// One vector per text, in input order, each of the space's width and length 1. Blocking: an
    /// async caller runs it on a blocking thread.
    fn embed(&self, texts: &[String], role: EmbedRole) -> Result<Vec<Vec<f32>>, LocalModelError>;
}

/// The local model couldn't embed a text.
#[derive(Debug, thiserror::Error)]
#[error("local embedding model failed: {0}")]
pub struct LocalModelError(pub String);

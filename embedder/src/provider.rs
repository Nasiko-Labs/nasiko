//! What an embedding call to a provider returns: a sorted failure, or vectors for searching or
//! storing.

/// What an embedding failure says about the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedFailureKind {
    /// The provider couldn't answer: a timeout, a failed connection, 408, 409, 429 or a 5xx.
    /// It may answer again soon.
    Outage,
    /// The provider answered that our setup is wrong: 401, 402, 403 or 404 (a bad key, no access,
    /// an unknown model). It won't pass on its own; someone has to fix the setup.
    Setup,
    /// The provider refused this request: any other 4xx (400, 413, 422...). The request is at
    /// fault, not the provider.
    Request,
}

impl EmbedFailureKind {
    /// The kind of failure an HTTP status from the provider means.
    pub fn from_status(status: u16) -> Self {
        match status {
            408 | 409 | 429 => Self::Outage,
            401..=404 => Self::Setup,
            400..=499 => Self::Request,
            _ => Self::Outage,
        }
    }
}

/// A failed embedding call, sorted by [`EmbedFailureKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedFailure {
    pub kind: EmbedFailureKind,
    pub message: String,
}

impl EmbedFailure {
    pub fn new(kind: EmbedFailureKind, message: String) -> Self {
        Self { kind, message }
    }

    /// A failure nothing sorted: it counts as an outage.
    pub fn unsorted(message: String) -> Self {
        Self::new(EmbedFailureKind::Outage, message)
    }
}

/// Vectors to search with: in the search space, or the provider's own when there is none.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchEmbeddings {
    pub vectors: Vec<Vec<f32>>,
    /// The provider was down and a local model made them. They are as comparable as the
    /// provider's, but a little less accurate, so callers don't cache them.
    pub local: bool,
}

/// Vectors for a search in two steps, from one embedding call.
#[derive(Debug, Clone, PartialEq)]
pub struct TwoStepSearchEmbeddings {
    /// At the stored width, to compare with stored vectors as they are: the first pass.
    pub stored: Vec<Vec<f32>>,
    /// In the search space, to re-rank the first pass's results once they are turned into it.
    /// `None` when there is no separate search space: the first pass is the whole search.
    pub search: Option<Vec<Vec<f32>>>,
    /// As [`SearchEmbeddings::local`].
    pub local: bool,
}

/// Vectors to store, with the identity to store them under.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredEmbeddings {
    pub vectors: Vec<Vec<f32>>,
    /// The identity to store them under: the provider's, or one that marks them as made while
    /// the provider was down.
    pub identity: String,
}

#[cfg(test)]
mod tests {
    use super::EmbedFailureKind::{self, Outage, Request, Setup};

    #[test]
    fn statuses_sort_into_outage_setup_and_request() {
        for (status, kind) in [
            (408, Outage),
            (409, Outage),
            (429, Outage),
            (500, Outage),
            (503, Outage),
            (401, Setup),
            (402, Setup),
            (403, Setup),
            (404, Setup),
            (400, Request),
            (413, Request),
            (422, Request),
        ] {
            assert_eq!(EmbedFailureKind::from_status(status), kind, "{status}");
        }
    }
}

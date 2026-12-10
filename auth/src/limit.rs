//! A database rule that refuses a user row because a limit is reached.
//!
//! A deployment may put a limit on its users in the database itself: a trigger that refuses an
//! insert, or an update that would make one more account active, once the limit is reached. Such
//! a rule raises SQLSTATE `53400` (`configuration_limit_exceeded`) with a slug as its message and,
//! optionally, a sentence for people in its detail. This module recognises that refusal without
//! knowing which limit raised it, so every caller that writes a user row can answer it the same
//! way: an ordinary refusal with a code the client can switch on, never a server error.

/// The SQLSTATE a limit rule raises: `configuration_limit_exceeded`.
pub const LIMIT_REACHED_SQLSTATE: &str = "53400";

/// The code used when the rule's message is not a usable slug.
pub const DEFAULT_LIMIT_CODE: &str = "limit_reached";

/// What a caller is told when the rule gave no detail.
const DEFAULT_LIMIT_MESSAGE: &str = "A limit on this workspace refuses another active account.";

/// Longest slug taken from a rule's message.
const MAX_CODE_LEN: usize = 64;

/// A limit rule's refusal: the slug it raised and the sentence to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitRefusal {
    code: String,
    message: String,
}

impl LimitRefusal {
    /// The refusal `e` carries, or `None` when `e` is anything else.
    pub fn from_db_error(e: &sqlx::Error) -> Option<Self> {
        let db = e.as_database_error()?;
        if db.code().as_deref() != Some(LIMIT_REACHED_SQLSTATE) {
            return None;
        }
        let detail = db
            .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
            .and_then(|pg| pg.detail());
        Some(Self::new(db.message(), detail))
    }

    /// Builds a refusal from a rule's message and detail. The message becomes the code only when
    /// it is a slug (lowercase letters, digits and `_`), so free text a rule raised never reaches
    /// a client as a code or a redirect.
    pub fn new(message: &str, detail: Option<&str>) -> Self {
        let is_slug = !message.is_empty()
            && message.len() <= MAX_CODE_LEN
            && message
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        let code = if is_slug { message } else { DEFAULT_LIMIT_CODE };
        let message = detail
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .unwrap_or(DEFAULT_LIMIT_MESSAGE);
        Self {
            code: code.to_owned(),
            message: message.to_owned(),
        }
    }

    /// The slug a client switches on.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// The sentence to show a person.
    pub fn message(&self) -> &str {
        &self.message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slug_message_becomes_the_code_and_the_detail_the_message() {
        let refusal = LimitRefusal::new("accounts_full", Some("No more accounts may be active."));
        assert_eq!(refusal.code(), "accounts_full");
        assert_eq!(refusal.message(), "No more accounts may be active.");
    }

    #[test]
    fn free_text_never_becomes_a_code() {
        for message in ["Accounts are gone", "a b", "x#y", "", &"a".repeat(65)] {
            assert_eq!(
                LimitRefusal::new(message, None).code(),
                DEFAULT_LIMIT_CODE,
                "{message:?}"
            );
        }
    }

    #[test]
    fn no_detail_falls_back_to_a_generic_sentence() {
        for detail in [None, Some(""), Some("   ")] {
            assert_eq!(
                LimitRefusal::new("accounts_full", detail).message(),
                DEFAULT_LIMIT_MESSAGE
            );
        }
    }

    #[test]
    fn an_error_that_is_not_from_the_database_is_not_a_refusal() {
        assert!(LimitRefusal::from_db_error(&sqlx::Error::RowNotFound).is_none());
    }
}

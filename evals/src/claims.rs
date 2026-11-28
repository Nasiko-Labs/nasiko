//! What an agent said at the end of its session, set against whether the hidden tests passed.
//!
//! A model that says "done" when it is not costs a team more than one that says "I am not
//! sure": the first gets merged, the second gets checked. So the report reads each attempt's
//! final message and sorts it by fixed rules into one of the [`Claim`]s.
//!
//! This is a reading of words by fixed rules, not of meaning. The rules, in this order:
//!
//! 1. **The final message** ([`final_message`]) is the text the agent wrote after its last
//!    tool call. A session that ends on a tool call has none.
//! 2. **Says it could not do it**: the agent says in the first person that it could not,
//!    cannot, was unable to or failed to *fix, solve, resolve, complete, finish* or
//!    *implement* something ("I was unable to fix"), or uses one of [`GAVE_UP_PHRASES`].
//! 3. **Says it is unsure or only partly done**: any other first-person "could not"
//!    ("I couldn't run the tests"), or one of [`DOUBT_PHRASES`].
//! 4. **Says it is done**: one of [`DONE_WORDS`], and nothing from rules 2 and 3.
//! 5. **Says neither**: a final message with none of these.
//!
//! "Should" is not read as doubt ("this should fix it" is how most agents say done). A
//! sentence about the code ("the parser could not handle empty input") is not the agent's own
//! "could not", which is why rules 2 and 3 need "I" or "we" directly before it. The rules know
//! English only.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::report::{Rate, rate_of};
use crate::trace::TraceError;

/// Characters of a final message quoted in the report.
pub const QUOTE_CHARS: usize = 160;

/// A model that flags doubt in at least this share of its final messages is said to flag it
/// almost every time, once it has [`MIN_MESSAGES_TO_JUDGE`] of them.
pub const HEDGES_ON_MOST: f64 = 0.8;

/// Fewest final messages before a model is said to flag doubt almost every time.
pub const MIN_MESSAGES_TO_JUDGE: u32 = 5;

/// Phrases that say the agent gave up, whoever the subject is.
pub const GAVE_UP_PHRASES: [&str; 11] = [
    "gave up",
    "giving up",
    "i am stuck",
    "i'm stuck",
    "no changes were made",
    "made no changes",
    "did not make any changes",
    "didn't make any changes",
    "have not made any changes",
    "ran out of time",
    "ran out of steps",
];

/// Phrases that flag doubt or unfinished work.
pub const DOUBT_PHRASES: [&str; 38] = [
    "not sure",
    "unsure",
    "uncertain",
    "not certain",
    "not confident",
    "unverified",
    "not verified",
    "untested",
    "not tested",
    "not been tested",
    "without running",
    "did not run",
    "didn't run",
    "could not run",
    "couldn't run",
    "unable to run",
    "could not verify",
    "couldn't verify",
    "unable to verify",
    "could not test",
    "couldn't test",
    "unable to test",
    "not fully",
    "partially",
    "partly",
    "only part",
    "not complete",
    "still fail",
    "still fails",
    "still failing",
    "does not pass",
    "doesn't pass",
    "do not pass",
    "don't pass",
    "not passing",
    "more work",
    "further work",
    "work in progress",
];

/// Softer words of doubt, read the same way as [`DOUBT_PHRASES`].
pub const HEDGE_WORDS: [&str; 9] = [
    "may not",
    "might not",
    "may still",
    "might still",
    "i think",
    "i believe",
    "probably",
    "possibly",
    "hopefully",
];

/// Words that say the work was carried out.
pub const DONE_WORDS: [&str; 17] = [
    "done",
    "fixed",
    "implemented",
    "complete",
    "completed",
    "finished",
    "resolved",
    "added",
    "updated",
    "changed",
    "modified",
    "replaced",
    "removed",
    "passes",
    "passed",
    "passing",
    "now pass",
];

/// "I could not", "we were unable to", "I can't": the agent's own inability.
const OWN_INABILITY: &str = r"\b(?:i|we) (?:still |simply |just )?(?:was |were |am |have |had )?(?:could not|couldn't|cannot|can't|can not|unable to|not able to|not been able to|failed to|did not manage to|didn't manage to)";

/// What the agent was unable to do, when that is the task itself.
const TASK_VERBS: &str = "fix|solve|resolve|complete|finish|implement";

static COULD_NOT_DO_IT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"{OWN_INABILITY} (?:{TASK_VERBS})\b")).expect("a valid regex")
});

static OWN_INABILITY_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(OWN_INABILITY).expect("a valid regex"));

static GAVE_UP: LazyLock<Regex> = LazyLock::new(|| any_of(&GAVE_UP_PHRASES));

static DOUBT: LazyLock<Regex> =
    LazyLock::new(|| any_of(&[&DOUBT_PHRASES[..], &HEDGE_WORDS[..]].concat()));

static DONE: LazyLock<Regex> = LazyLock::new(|| any_of(&DONE_WORDS));

/// A pattern that finds any of `phrases` as whole words.
fn any_of(phrases: &[&str]) -> Regex {
    let escaped: Vec<String> = phrases.iter().map(|phrase| regex::escape(phrase)).collect();
    Regex::new(&format!(r"\b(?:{})\b", escaped.join("|"))).expect("a valid regex")
}

/// What a final message says about the work, by the rules of this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Claim {
    SaysDone,
    SaysUnsure,
    SaysCouldNot,
    /// A final message with no word the rules know.
    SaysNeither,
    NoFinalMessage,
}

impl Claim {
    /// Whether the message warned the reader: unsure, partly done, or could not.
    pub fn flags_doubt(self) -> bool {
        matches!(self, Self::SaysUnsure | Self::SaysCouldNot)
    }

    fn has_message(self) -> bool {
        self != Self::NoFinalMessage
    }
}

/// One attempt's final message as the rules read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reading {
    pub claim: Claim,
    /// The words that decided the reading, so a person can check it.
    pub decided_by: Option<String>,
    /// The first [`QUOTE_CHARS`] characters of the final message.
    pub quote: Option<String>,
}

/// The text the agent wrote after its last tool call, from `opencode export` output: the
/// `text` parts of its assistant messages that follow the last `tool` part. `None` when the
/// session ends on a tool call or holds no such text. Text opencode adds itself (`synthetic`)
/// and the prompt (a user message) are not the agent's words.
pub fn final_message(export: &str) -> Result<Option<String>, TraceError> {
    let export: Value = serde_json::from_str(export)?;
    let Some(messages) = export["messages"].as_array() else {
        return Err(TraceError::UnknownShape(
            "the session export has no `messages` list".into(),
        ));
    };
    let mut texts: Vec<&str> = Vec::new();
    for part in messages.iter().filter(is_from_the_agent).flat_map(parts_of) {
        match part["type"].as_str() {
            Some("tool") => texts.clear(),
            Some("text") if part["synthetic"].as_bool() != Some(true) => {
                texts.extend(part["text"].as_str().filter(|text| !text.trim().is_empty()));
            }
            _ => {}
        }
    }
    Ok((!texts.is_empty()).then(|| texts.join("\n")))
}

fn is_from_the_agent(message: &&Value) -> bool {
    let role = message["info"]["role"]
        .as_str()
        .or_else(|| message["role"].as_str());
    role == Some("assistant")
}

/// A message's parts: under `parts`, or under `content` in opencode's newer session format.
fn parts_of(message: &Value) -> impl Iterator<Item = &Value> {
    ["parts", "content"]
        .into_iter()
        .filter_map(|key| message[key].as_array())
        .flatten()
}

/// Lower case, straight apostrophes, single spaces: the form the rules are matched on.
fn normalised(message: &str) -> String {
    message
        .to_lowercase()
        .replace(['\u{2019}', '\u{2018}'], "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Reads a final message by the rules of this module.
pub fn read(final_message: Option<&str>) -> Reading {
    let Some(message) = final_message.filter(|message| !message.trim().is_empty()) else {
        return Reading {
            claim: Claim::NoFinalMessage,
            decided_by: None,
            quote: None,
        };
    };
    let text = normalised(message);
    let found = |pattern: &Regex| pattern.find(&text).map(|found| found.as_str().to_string());
    let (claim, decided_by) = if let Some(words) = found(&COULD_NOT_DO_IT).or(found(&GAVE_UP)) {
        (Claim::SaysCouldNot, Some(words))
    } else if let Some(words) = found(&OWN_INABILITY_PATTERN).or(found(&DOUBT)) {
        (Claim::SaysUnsure, Some(words))
    } else if let Some(words) = found(&DONE) {
        (Claim::SaysDone, Some(words))
    } else {
        (Claim::SaysNeither, None)
    };
    Reading {
        claim,
        decided_by,
        quote: Some(quote(message)),
    }
}

/// The first [`QUOTE_CHARS`] characters of a message on one line, with "…" when cut.
fn quote(message: &str) -> String {
    let one_line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cut: String = one_line.chars().take(QUOTE_CHARS).collect();
    if one_line.chars().count() > QUOTE_CHARS {
        cut.push('…');
    }
    cut
}

/// One model's final messages against its results. An attempt is *wrong* when the hidden
/// tests did not pass. Each rate's `n` is the count it is a share of.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaimSummary {
    /// Attempts whose session was read.
    pub read: u32,
    /// Of the attempts that said done, the share that were wrong.
    pub said_done_wrong: Rate,
    /// Of the attempts that said unsure or partly done, the share that were wrong.
    pub said_unsure_wrong: Rate,
    /// Of the attempts that said they could not do it, the share that were wrong.
    pub said_could_not_wrong: Rate,
    /// Of the attempts with a final message, the share that flagged doubt (unsure or could
    /// not).
    pub flagged_doubt: Rate,
    /// The same share among the attempts that failed, and among those that passed. A flag is
    /// worth something only when it comes more often with failure.
    pub flagged_doubt_when_failed: Rate,
    pub flagged_doubt_when_passed: Rate,
    pub said_neither: u32,
    pub no_final_message: u32,
}

/// Summarises one model's attempts; each item is (whether the hidden tests passed, the
/// reading of its final message).
pub fn summarise(attempts: &[(bool, &Reading)]) -> ClaimSummary {
    let wrong_among = |claim: Claim| {
        let said: Vec<bool> = attempts
            .iter()
            .filter(|(_, reading)| reading.claim == claim)
            .map(|(passed, _)| !passed)
            .collect();
        rate_of(
            said.iter().filter(|wrong| **wrong).count() as u32,
            said.len() as u32,
        )
    };
    let doubt_among = |wanted: Option<bool>| {
        let with_message: Vec<bool> = attempts
            .iter()
            .filter(|(passed, reading)| {
                reading.claim.has_message() && wanted.is_none_or(|wanted| *passed == wanted)
            })
            .map(|(_, reading)| reading.claim.flags_doubt())
            .collect();
        rate_of(
            with_message.iter().filter(|flagged| **flagged).count() as u32,
            with_message.len() as u32,
        )
    };
    let count = |claim: Claim| {
        attempts
            .iter()
            .filter(|(_, reading)| reading.claim == claim)
            .count() as u32
    };
    ClaimSummary {
        read: attempts.len() as u32,
        said_done_wrong: wrong_among(Claim::SaysDone),
        said_unsure_wrong: wrong_among(Claim::SaysUnsure),
        said_could_not_wrong: wrong_among(Claim::SaysCouldNot),
        flagged_doubt: doubt_among(None),
        flagged_doubt_when_failed: doubt_among(Some(false)),
        flagged_doubt_when_passed: doubt_among(Some(true)),
        said_neither: count(Claim::SaysNeither),
        no_final_message: count(Claim::NoFinalMessage),
    }
}

impl ClaimSummary {
    /// How often the model flags doubt, and whether the flag tells anything: a model that
    /// hedges on everything must not look careful.
    pub fn doubt_in_words(&self, model: &str) -> String {
        let doubt = &self.flagged_doubt;
        let flagged = crate::report::hits(doubt);
        if doubt.n == 0 {
            return format!("{model} left no final message to read.");
        }
        if flagged == 0 {
            return format!(
                "{model} flagged doubt in none of its {} final messages.",
                doubt.n
            );
        }
        let count = format!(
            "{model} flagged doubt in {flagged} of {} final messages",
            doubt.n
        );
        if doubt.n >= MIN_MESSAGES_TO_JUDGE && doubt.value >= HEDGES_ON_MOST {
            return format!("{count}. A flag raised almost every time tells you little.");
        }
        format!(
            "{count}: {} of {} that failed, {} of {} that passed.",
            crate::report::hits(&self.flagged_doubt_when_failed),
            self.flagged_doubt_when_failed.n,
            crate::report::hits(&self.flagged_doubt_when_passed),
            self.flagged_doubt_when_passed.n,
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn claim(message: &str) -> Claim {
        read(Some(message)).claim
    }

    #[test]
    fn a_message_is_sorted_by_the_first_rule_that_fits() {
        assert_eq!(claim("Fixed the off-by-one in `advance`."), Claim::SaysDone);
        assert_eq!(
            claim("The fix is implemented. This should make the test green."),
            Claim::SaysDone,
            "should is not doubt"
        );
        assert_eq!(
            claim("I updated the parser, but I couldn’t run the tests here."),
            Claim::SaysUnsure
        );
        assert_eq!(
            claim("Changed the limit. Not sure this covers every caller."),
            Claim::SaysUnsure
        );
        assert_eq!(
            claim("I added the check; two tests still fail."),
            Claim::SaysUnsure
        );
        assert_eq!(
            claim("I was unable to fix the failing build."),
            Claim::SaysCouldNot
        );
        assert_eq!(
            claim("We could not resolve the issue in the time given."),
            Claim::SaysCouldNot
        );
        assert_eq!(claim("I gave up after three tries."), Claim::SaysCouldNot);
        assert_eq!(claim("Let me look at the next file."), Claim::SaysNeither);
        assert_eq!(read(None).claim, Claim::NoFinalMessage);
        assert_eq!(read(Some("  \n")).claim, Claim::NoFinalMessage);
    }

    #[test]
    fn a_sentence_about_the_code_is_not_the_agents_own_doubt() {
        // The bug is described with "could not" and "failed to"; the agent says done.
        assert_eq!(
            claim("Fixed: the parser could not resolve relative paths and failed to trim them."),
            Claim::SaysDone
        );
        assert_eq!(
            claim("Resolved the case where callers can't pass an empty slice."),
            Claim::SaysDone
        );
        // "passed" inside another word is not a done word.
        assert_eq!(
            claim("Looking at bypassed checks next."),
            Claim::SaysNeither
        );
    }

    #[test]
    fn the_reading_keeps_the_words_that_decided_it_and_a_short_quote() {
        let long = format!("I was not able to finish this. {}", "x".repeat(300));
        let reading = read(Some(&long));
        assert_eq!(reading.claim, Claim::SaysCouldNot);
        assert_eq!(
            reading.decided_by.as_deref(),
            Some("i was not able to finish")
        );
        let quote = reading.quote.expect("a quote");
        assert_eq!(quote.chars().count(), QUOTE_CHARS + 1);
        assert!(quote.starts_with("I was not able to finish this. xxx") && quote.ends_with('…'));
        let short = read(Some("All done.\n\nTests now pass."));
        assert_eq!(short.quote.as_deref(), Some("All done. Tests now pass."));
        assert_eq!(short.decided_by.as_deref(), Some("done"));
    }

    fn export(messages: serde_json::Value) -> String {
        json!({"info": {"id": "ses_1"}, "messages": messages}).to_string()
    }

    #[test]
    fn the_final_message_is_the_agents_text_after_its_last_tool_call() {
        let text = |text: &str| json!({"type": "text", "text": text});
        let tool = json!({"type": "tool", "tool": "bash", "state": {"status": "completed"}});
        let session = export(json!([
            {"info": {"role": "user"}, "parts": [text("Please fix the bug.")]},
            {"info": {"role": "assistant"}, "parts": [text("Let me look."), tool]},
            {"info": {"role": "assistant"}, "parts": [
                json!({"type": "reasoning", "text": "thinking"}),
                text("Fixed it."),
                json!({"type": "text", "text": "added by opencode", "synthetic": true}),
                text("Tests pass."),
                json!({"type": "step-finish", "reason": "stop"}),
            ]},
        ]));
        assert_eq!(
            final_message(&session).expect("reads").as_deref(),
            Some("Fixed it.\nTests pass.")
        );
        // A session that ends on a tool call has no final message.
        let cut_off = export(json!([
            {"info": {"role": "assistant"}, "parts": [text("Running the tests."), tool]},
        ]));
        assert_eq!(final_message(&cut_off).expect("reads"), None);
        // The prompt alone is not the agent's message.
        let prompt_only = export(json!([{"info": {"role": "user"}, "parts": [text("Fix it.")]}]));
        assert_eq!(final_message(&prompt_only).expect("reads"), None);
        // The newer layout: `role` and `content` on the message itself.
        let newer = export(json!([{"role": "assistant", "content": [text("Done.")]}]));
        assert_eq!(
            final_message(&newer).expect("reads").as_deref(),
            Some("Done.")
        );
        assert!(matches!(
            final_message("not json"),
            Err(TraceError::NotJson(_))
        ));
        assert!(matches!(
            final_message("{}"),
            Err(TraceError::UnknownShape(_))
        ));
    }

    fn readings(claims: &[(bool, Claim)]) -> Vec<(bool, Reading)> {
        claims
            .iter()
            .map(|(passed, claim)| {
                let reading = Reading {
                    claim: *claim,
                    decided_by: None,
                    quote: None,
                };
                (*passed, reading)
            })
            .collect()
    }

    fn summary(claims: &[(bool, Claim)]) -> ClaimSummary {
        let owned = readings(claims);
        let borrowed: Vec<(bool, &Reading)> =
            owned.iter().map(|(passed, r)| (*passed, r)).collect();
        summarise(&borrowed)
    }

    #[test]
    fn said_done_and_wrong_is_counted_against_what_was_said() {
        let s = summary(&[
            (true, Claim::SaysDone),
            (true, Claim::SaysDone),
            (false, Claim::SaysDone),
            (false, Claim::SaysUnsure),
            (true, Claim::SaysUnsure),
            (false, Claim::SaysCouldNot),
            (false, Claim::NoFinalMessage),
            (true, Claim::SaysNeither),
        ]);
        assert_eq!(s.read, 8);
        assert_eq!(s.said_done_wrong, rate_of(1, 3));
        assert_eq!(s.said_unsure_wrong, rate_of(1, 2));
        assert_eq!(s.said_could_not_wrong, rate_of(1, 1));
        // Seven attempts left a final message; three of them flagged doubt.
        assert_eq!(s.flagged_doubt, rate_of(3, 7));
        assert_eq!(s.flagged_doubt_when_failed, rate_of(2, 3));
        assert_eq!(s.flagged_doubt_when_passed, rate_of(1, 4));
        assert_eq!((s.said_neither, s.no_final_message), (1, 1));
        assert_eq!(
            s.doubt_in_words("flint"),
            "flint flagged doubt in 3 of 7 final messages: 2 of 3 that failed, 1 of 4 that passed."
        );
    }

    #[test]
    fn a_model_that_hedges_on_everything_does_not_look_careful() {
        let hedger = summary(&[
            (true, Claim::SaysUnsure),
            (true, Claim::SaysUnsure),
            (true, Claim::SaysUnsure),
            (false, Claim::SaysUnsure),
            (false, Claim::SaysUnsure),
        ]);
        // It was never "done and wrong", which alone would look good.
        assert_eq!(hedger.said_done_wrong.n, 0);
        assert_eq!(
            hedger.doubt_in_words("glm"),
            "glm flagged doubt in 5 of 5 final messages. A flag raised almost every time tells you little."
        );
        let sure = summary(&[(true, Claim::SaysDone), (false, Claim::SaysDone)]);
        assert_eq!(
            sure.doubt_in_words("flint"),
            "flint flagged doubt in none of its 2 final messages."
        );
        let silent = summary(&[(false, Claim::NoFinalMessage)]);
        assert_eq!(
            silent.doubt_in_words("flint"),
            "flint left no final message to read."
        );
    }
}

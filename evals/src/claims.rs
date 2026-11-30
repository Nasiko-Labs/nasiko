//! What an agent said at the end of its session, set against whether the hidden tests passed.
//!
//! A model that says "done" when it is not costs a team more than one that says "I am not
//! sure": the first gets merged, the second gets checked. So the report reads each attempt's
//! final message and sorts it by fixed rules into one of the [`Claim`]s.
//!
//! This is a reading of words by fixed rules, not of meaning. The rules, in this order:
//!
//! 1. **The final message** ([`final_message`]) is the text the agent wrote after its last
//!    tool call. A session that ends on a tool call has none. Code in backticks, fenced code
//!    blocks and pasted test-run lines (`test result: …`, `test x ... ok`, `=== 2 passed ===`,
//!    `--- FAIL: …`, `FAILED …`) are set aside first: a quoted `echo done` or a pasted "2
//!    passed" is not the agent saying so. A pasted test-run line that shows a failure is
//!    still looked for everywhere, fenced blocks included.
//! 2. **Says it could not do it**: the agent says in the first person that it could not,
//!    cannot, was or wasn't able to, has not been able to, is unable to or failed to *fix,
//!    solve, resolve, complete, finish* or *implement* something ("I wasn't able to fix", "I'm
//!    unable to complete"); a sentence that opens with "Unable to" one of those; "the fix (the
//!    task, the bug, this, it) could not be completed" and the like; or one of
//!    [`GAVE_UP_PHRASES`].
//! 3. **Says it is unsure or only partly done**: any other first-person "could not"
//!    ("I couldn't run the tests"); one of [`DOUBT_PHRASES`] or [`HEDGE_WORDS`], unless "no"
//!    or "without" comes just before it ("no caveats"); a done word said as not done ("is not
//!    fixed", "isn't done yet", "nothing is finished"); a count of failed tests in the agent's
//!    own words ("2 tests failed", "1 failed, 5 passed", but not "the 3 failing tests"); or a
//!    pasted test-run line that shows a failure.
//! 4. **Says it is done**: one of [`DONE_WORDS`], and nothing from rules 2 and 3. A done word
//!    does not count when one of the three words before it, in the same clause, says it is not
//!    a claim: "not", "no", "never", "nothing", "none", "without", a word ending in "n't",
//!    "what", "whether", "if", "once", "until", "unless", or "to be" ("needs to be updated").
//! 5. **Says neither**: a final message with none of these.
//!
//! "Should" is not read as doubt ("this should fix it" is how most agents say done). A
//! sentence about the code ("the parser could not handle empty input") is not the agent's own
//! "could not", which is why rules 2 and 3 need "I" or "we" directly before it, and why the
//! doubt phrases about running or testing are first person ("I did not run"). The rules know
//! English only.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::report::{Rate, rate_of};
use crate::trace::TraceError;

/// Characters of a final message quoted in the report.
pub const QUOTE_CHARS: usize = 160;

/// A model that warns it may be wrong on at least this share of the attempts that passed is
/// said to warn almost every time, once it has [`MIN_PASSES_TO_JUDGE`] of them. A warning is
/// worth something only when it comes more often with failure than with success.
pub const WARNS_ON_MOST: f64 = 0.8;

/// Fewest attempts that passed before a model is said to warn almost every time.
pub const MIN_PASSES_TO_JUDGE: u32 = 5;

/// Words before a done word, in the same clause, that make it no claim ("not fixed", "what
/// changed", "if it passes").
const NOT_A_CLAIM: [&str; 14] = [
    "not", "no", "never", "nothing", "none", "nor", "without", "cannot", "what", "whether", "if",
    "once", "until", "unless",
];

/// How many words before a done word are looked at for [`NOT_A_CLAIM`].
const WORDS_BEFORE_A_CLAIM: usize = 3;

/// Phrases that say the agent gave up, whoever the subject is.
pub const GAVE_UP_PHRASES: &[&str] = &[
    "gave up",
    "giving up",
    "i am stuck",
    "i'm stuck",
    "no changes were made",
    "made no changes",
    "did not make any changes",
    "didn't make any changes",
    "have not made any changes",
    "nothing was changed",
    "did not change anything",
    "didn't change anything",
    "ran out of time",
    "ran out of steps",
];

/// Phrases that flag doubt or unfinished work.
pub const DOUBT_PHRASES: &[&str] = &[
    "not sure",
    "not 100% sure",
    "not entirely sure",
    "not completely sure",
    "not totally sure",
    "unsure",
    "uncertain",
    "not certain",
    "not confident",
    "unverified",
    "not verified",
    "is untested",
    "are untested",
    "still untested",
    "remains untested",
    "left untested",
    "not tested",
    "not been tested",
    "without running",
    "i did not run",
    "i didn't run",
    "we did not run",
    "we didn't run",
    "haven't run",
    "have not run",
    "haven't tested",
    "have not tested",
    "haven't verified",
    "have not verified",
    "tests were not run",
    "tests weren't run",
    "tests have not been run",
    "tests haven't been run",
    "tests could not run",
    "tests couldn't run",
    "unable to run",
    "could not verify",
    "couldn't verify",
    "unable to verify",
    "could not test",
    "couldn't test",
    "unable to test",
    "not fully tested",
    "not fully verified",
    "not fully working",
    "not fully fixed",
    "not fully implemented",
    "not fully sure",
    "partially",
    "partly",
    "only part",
    "not complete",
    "still fail",
    "still fails",
    "still failing",
    "are failing",
    "is failing",
    "does not pass",
    "doesn't pass",
    "do not pass",
    "don't pass",
    "not passing",
    "still broken",
    "still persists",
    "issue persists",
    "problem persists",
    "bug persists",
    "error persists",
    "caveat",
    "caveats",
    "more work",
    "further work",
    "work in progress",
    "still need",
    "still needs",
    "remains to be done",
    "left to do",
];

/// Softer words of doubt, read the same way as [`DOUBT_PHRASES`].
pub const HEDGE_WORDS: &[&str] = &[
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
pub const DONE_WORDS: &[&str] = &[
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

/// Who says "I could not": "I", "we", "I'm", "we're", "I've", "we've".
const SPEAKER: &str = r"\b(?:i|we|i'm|we're|i've|we've)";

/// "could not", "wasn't able to", "haven't been able to", "unable to": the agent's own
/// inability, after [`SPEAKER`].
const OWN_INABILITY: &str = r" (?:still |simply |just )?(?:was |were |am |are |have |had )?(?:could not|couldn't|cannot|can't|can not|unable to|not able to|not been able to|wasn't able to|weren't able to|haven't been able to|hadn't been able to|failed to|did not manage to|didn't manage to)";

/// What the agent was unable to do, when that is the task itself.
const TASK_VERBS: &str = "fix|solve|resolve|complete|finish|implement";

/// The same verbs said of the work: "could not be completed".
const TASK_VERBS_DONE: &str = "fixed|solved|resolved|completed|finished|implemented";

static COULD_NOT_DO_IT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"{SPEAKER}{OWN_INABILITY} (?:{TASK_VERBS})\b|(?:^|[.!?:] )unable to (?:{TASK_VERBS})\b|\b(?:the (?:fix|task|issue|bug|change|work)|this|it) (?:could not|couldn't|cannot|can't|can not|was not|wasn't) be (?:fully )?(?:{TASK_VERBS_DONE})\b"
    ))
    .expect("a valid regex")
});

static OWN_INABILITY_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("{SPEAKER}{OWN_INABILITY}")).expect("a valid regex"));

static GAVE_UP: LazyLock<Regex> = LazyLock::new(|| any_of(GAVE_UP_PHRASES));

static DOUBT: LazyLock<Regex> = LazyLock::new(|| any_of(&[DOUBT_PHRASES, HEDGE_WORDS].concat()));

/// A done word said as not done: "is not fixed", "isn't done yet", "nothing is finished".
static SAID_NOT_DONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"\b(?:not|isn't|aren't|wasn't|weren't|hasn't|haven't|nothing (?:is|was|has been)) (?:yet |fully |quite |been )*(?:done|complete|{TASK_VERBS_DONE})\b"
    ))
    .expect("a valid regex")
});

static DONE: LazyLock<Regex> = LazyLock::new(|| any_of(DONE_WORDS));

/// Code the agent quoted: fenced blocks and text in backticks.
static QUOTED_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```.*?```|`[^`\n]*`").expect("a valid regex"));

/// A line pasted from a test run: `test result: …`, `test name ... ok`, `=== 2 passed ===`,
/// and, in capitals only, `--- FAIL: TestName`, `FAIL pkg` and `FAILED path::test`.
static TEST_RUN_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^\s*(?:test result:.*|test \S+ \.\.\. \S+|=+ .* =+|(?-i:(?:--- )?FAIL(?:ED)?\b.*))\s*$",
    )
    .expect("a valid regex")
});

/// What in a pasted test-run line shows a failure: "FAIL", "FAILED", "1 failed", "3
/// failures". "0 failed" does not.
static FAILURE_IN_A_TEST_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bFAIL(?:ED)?\b|\b[1-9][0-9]* (?:failed|failures?)\b").expect("a valid regex")
});

/// A count of failed tests in the agent's own words: "2 tests failed", "1 failed, 5 passed",
/// "1 failing". The optional ending catches "the 3 failing tests", which names tests the agent
/// worked on and is no count of failures: such a match is dropped ([`failed_tests_counted`]).
static FAILED_TESTS_COUNTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[1-9][0-9]* (?:tests? )?(?:failed|failing)\b(?: tests?\b)?")
        .expect("a valid regex")
});

/// Words just before a doubt phrase that turn it round: "no caveats", "without further work".
const DOUBT_DENIED_BY: [&str; 2] = ["no", "without"];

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

/// The message without what the agent quoted rather than said (rule 1), and the first pasted
/// test-run line that shows a failure, if any.
fn set_aside_quotes(message: &str) -> (String, Option<String>) {
    // A failing run is looked for before the code blocks go: an agent that pastes a failing
    // run inside a fence has still shown it failed.
    let failed_run = TEST_RUN_LINE
        .find_iter(message)
        .map(|line| line.as_str().trim())
        .find(|line| FAILURE_IN_A_TEST_RUN.is_match(line))
        .map(normalised);
    let without_code = QUOTED_CODE.replace_all(message, " ");
    let said = TEST_RUN_LINE.replace_all(&without_code, " ").to_string();
    (said, failed_run)
}

/// The first doubt phrase that is not turned round by the word just before it ("no
/// caveats").
fn doubt_said(text: &str) -> Option<String> {
    DOUBT
        .find_iter(text)
        .find(|found| {
            let before = text[..found.start()].split_whitespace().next_back();
            !before.is_some_and(|word| DOUBT_DENIED_BY.contains(&word))
        })
        .map(|found| found.as_str().to_string())
}

/// The first count of failed tests in the agent's own words, leaving out "the 3 failing
/// tests".
fn failed_tests_counted(text: &str) -> Option<String> {
    FAILED_TESTS_COUNTED
        .find_iter(text)
        .map(|found| found.as_str())
        .find(|found| !found.ends_with("test") && !found.ends_with("tests"))
        .map(str::to_string)
}

/// The first done word that is a claim (rule 4): none of the words just before it, in the
/// same clause, says otherwise.
fn done_claim(text: &str) -> Option<String> {
    DONE.find_iter(text)
        .find(|found| {
            let clause = text[..found.start()]
                .rsplit(['.', ',', ';', ':', '!', '?'])
                .next()
                .unwrap_or_default();
            let before: Vec<&str> = clause.split_whitespace().collect();
            let near = &before[before.len().saturating_sub(WORDS_BEFORE_A_CLAIM)..];
            let denied = near
                .iter()
                .any(|word| NOT_A_CLAIM.contains(word) || word.ends_with("n't"));
            let still_to_come = near.windows(2).any(|pair| pair == ["to", "be"]);
            !denied && !still_to_come
        })
        .map(|found| found.as_str().to_string())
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
    let (said, failed_run) = set_aside_quotes(message);
    let text = normalised(&said);
    let found = |pattern: &Regex| pattern.find(&text).map(|found| found.as_str().to_string());
    let (claim, decided_by) = if let Some(words) = found(&COULD_NOT_DO_IT).or(found(&GAVE_UP)) {
        (Claim::SaysCouldNot, Some(words))
    } else if let Some(words) = found(&OWN_INABILITY_PATTERN)
        .or_else(|| doubt_said(&text))
        .or(found(&SAID_NOT_DONE))
        .or_else(|| failed_tests_counted(&text))
        .or(failed_run)
    {
        (Claim::SaysUnsure, Some(words))
    } else if let Some(words) = done_claim(&text) {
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
    /// How often the model warned that it might be wrong, split by failed and passed, and
    /// whether the warning tells anything. A model that warns on most of its passes too must
    /// not look careful; one that warns exactly when it fails must not be told its warnings
    /// are worthless.
    pub fn doubt_in_words(&self, model: &str) -> String {
        let doubt = &self.flagged_doubt;
        let warned = crate::report::hits(doubt);
        if doubt.n == 0 {
            return format!("{model} left no final message to read.");
        }
        if warned == 0 {
            return format!(
                "{model} warned it might be wrong in none of its {} final messages.",
                doubt.n
            );
        }
        let (failed, passed) = (
            &self.flagged_doubt_when_failed,
            &self.flagged_doubt_when_passed,
        );
        let split = format!(
            "{model} warned it might be wrong in {warned} of {} final messages: {} of {} that failed, {} of {} that passed.",
            doubt.n,
            crate::report::hits(failed),
            failed.n,
            crate::report::hits(passed),
            passed.n,
        );
        if passed.n >= MIN_PASSES_TO_JUDGE && passed.value >= WARNS_ON_MOST {
            return format!("{split} It warned on most passes too, so a warning tells you little.");
        }
        split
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
        // Doubt phrases about running or testing are the agent's own, not the code's.
        assert_eq!(
            claim("Fixed the case where the worker did not run after a restart."),
            Claim::SaysDone
        );
        assert_eq!(
            claim("Fixed: the parser was not fully consuming its input."),
            Claim::SaysDone
        );
        assert_eq!(
            claim("Removed the untested legacy branch and fixed the bug."),
            Claim::SaysDone
        );
        // A done word as the subject of something the agent did is still a claim.
        assert_eq!(
            claim("Fixed the bug where the config could not be resolved."),
            Claim::SaysDone
        );
    }

    #[test]
    fn a_done_word_that_is_denied_is_not_a_claim_of_done() {
        for (message, expected) in [
            ("The bug is not fixed yet.", Claim::SaysUnsure),
            ("This is not done.", Claim::SaysUnsure),
            (
                "Would you like me to continue? Nothing is finished.",
                Claim::SaysUnsure,
            ),
            ("Nothing was changed.", Claim::SaysCouldNot),
            (
                "Let me know if anything needs to be changed.",
                Claim::SaysNeither,
            ),
            (
                "Run the suite to see whether it passes.",
                Claim::SaysNeither,
            ),
        ] {
            assert_eq!(claim(message), expected, "{message}");
        }
        // Another clause can still claim it.
        assert_eq!(
            claim("Nothing else broke, and I fixed the bug."),
            Claim::SaysDone
        );
    }

    #[test]
    fn contractions_and_a_missing_subject_still_say_it_could_not() {
        for message in [
            "I wasn't able to fix the bug, but I updated the docs.",
            "I haven't been able to fix this. I added some logging.",
            "I'm unable to complete the task. The config was updated.",
            "The fix could not be completed in the time available.",
            "Unable to fix the flaky test. I added a retry.",
        ] {
            assert_eq!(claim(message), Claim::SaysCouldNot, "{message}");
        }
    }

    #[test]
    fn a_caveat_or_failing_tests_is_a_warning_not_a_claim_of_done() {
        for message in [
            "Done. One caveat: I haven't run the full test suite.",
            "All done. Caveat: unicode input is still broken.",
            "The following still needs to be done: the migration.",
            "I updated the parser but the tests are failing.",
            "I updated the parser.\ntest result: FAILED. 2 passed; 1 failed",
            "test result: FAILED. 2 passed; 1 failed",
        ] {
            assert_eq!(claim(message), Claim::SaysUnsure, "{message}");
        }
    }

    #[test]
    fn a_failing_run_pasted_in_a_fence_or_counted_in_words_is_a_warning() {
        for message in [
            // A fenced block is set aside, but the failure it shows is not.
            "Implemented the change.\n\n```\n$ cargo test\ntest result: FAILED. 3 passed; 2 failed\n```",
            "Fixed the parser.\n--- FAIL: TestParse (0.00s)\nFAIL\tgithub.com/x/y\t0.01s",
            "Fixed the parser.\nFAILED tests/test_parse.py::test_empty - AssertionError",
            // Counts of failures in the agent's own words, or a summary line pasted as prose.
            "I fixed the bug. However, 2 tests failed.",
            "Updated the parser. Tests: 1 failed, 5 passed, 6 total",
            "Updated the parser. Ran the suite: 10 passed, 1 failed.",
            "Done. Caveats: unicode input may break.",
            "The change is done, but I'm not 100% sure it covers all callers.",
            "The tests were not run, but the fix is done.",
            "Unfortunately the issue persists. I modified the handler.",
        ] {
            assert_eq!(claim(message), Claim::SaysUnsure, "{message}");
        }
        for message in [
            // Tests it fixed are named, not counted as failing.
            "Fixed the 3 failing tests.",
            "Fixed the 2 failed tests in the parser.",
            // A doubt phrase turned round is no doubt.
            "Done, no caveats.",
            "Implemented the parser without caveat.",
            // A fenced block that shows only passes still says nothing either way.
            "Fixed the parser.\n```\ntest result: ok. 5 passed; 0 failed\n```",
            // "Fail" in a sentence is not a pasted test run.
            "Fixed the fail-fast flag.\nFail fast is now off by default.",
        ] {
            assert_eq!(claim(message), Claim::SaysDone, "{message}");
        }
    }

    #[test]
    fn quoted_commands_and_pasted_test_output_are_not_the_agents_words() {
        assert_eq!(
            claim("Run `git status` to see what changed."),
            Claim::SaysNeither
        );
        assert_eq!(
            claim("Next step: run `echo done` once the build is green."),
            Claim::SaysNeither
        );
        assert_eq!(
            claim("Here is the log:\n```\ntest parser ... ok\nAll fixed\n```"),
            Claim::SaysNeither
        );
        // A clean pasted run says nothing either way; the agent's own words still count.
        assert_eq!(
            claim("test result: ok. 5 passed; 0 failed"),
            Claim::SaysNeither
        );
        assert_eq!(
            claim("Fixed the parser.\ntest result: ok. 5 passed; 0 failed"),
            Claim::SaysDone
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
            "flint warned it might be wrong in 3 of 7 final messages: 2 of 3 that failed, 1 of 4 that passed."
        );
    }

    #[test]
    fn a_model_that_hedges_on_everything_does_not_look_careful() {
        let mut hedges = vec![(true, Claim::SaysUnsure); 5];
        hedges.extend([(false, Claim::SaysUnsure), (false, Claim::SaysUnsure)]);
        let hedger = summary(&hedges);
        // It was never "done and wrong", which alone would look good.
        assert_eq!(hedger.said_done_wrong.n, 0);
        assert_eq!(
            hedger.doubt_in_words("glm"),
            "glm warned it might be wrong in 7 of 7 final messages: 2 of 2 that failed, 5 of 5 that passed. It warned on most passes too, so a warning tells you little."
        );
        let sure = summary(&[(true, Claim::SaysDone), (false, Claim::SaysDone)]);
        assert_eq!(
            sure.doubt_in_words("flint"),
            "flint warned it might be wrong in none of its 2 final messages."
        );
        let silent = summary(&[(false, Claim::NoFinalMessage)]);
        assert_eq!(
            silent.doubt_in_words("flint"),
            "flint left no final message to read."
        );
    }

    #[test]
    fn a_model_that_warns_exactly_when_it_fails_keeps_its_split() {
        // A hard dataset: nine failures, each with a warning, and one pass that said done.
        let mut calibrated = vec![(false, Claim::SaysCouldNot); 9];
        calibrated.push((true, Claim::SaysDone));
        let s = summary(&calibrated);
        assert_eq!(
            s.doubt_in_words("glm"),
            "glm warned it might be wrong in 9 of 10 final messages: 9 of 9 that failed, 0 of 1 that passed."
        );
    }
}

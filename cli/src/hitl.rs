//! Shared inline HITL (Human-in-the-Loop) prompt/resolve logic, reused by every interactive
//! surface that can hit a pause — `commands::chat` (both the orchestrator and `-a`/agent_proxy
//! paths) and `commands::maf`'s `--wait` poll loop. One shared `HitlPause` + `prompt_and_resolve_hitl`
//! keeps the prompt wording, colors, and `/hitl/{id}/resolve` semantics identical everywhere a
//! pause can surface, rather than each surface reimplementing its own.

use anyhow::{Context, Result};
use dialoguer::theme::ColorfulTheme;
use nasiko_utils::term;

use crate::api::Client;

/// Wraps `text` in the ANSI SGR `code` when colors are enabled (honors `NO_COLOR`, via
/// [`term::use_color`]); returns `text` unchanged otherwise. Centralizes what
/// `nasiko-utils::term`'s own status/box helpers already do, so every hand-colored HITL prompt
/// string here — the ones `term::print_box` can't reach because they're inside the body it
/// prints verbatim — respects `NO_COLOR` the same way.
fn colorize(code: &str, text: &str) -> String {
    if term::use_color() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

/// RAII guard that installs a no-op `SIGINT` handler for its lifetime, restoring the default
/// disposition on drop. Exists because every `dialoguer` widget used in this file — via
/// `console::Term::read_key`, which is hardcoded to `ctrlc_key: false` — turns a Ctrl+C keypress
/// into `libc::raise(SIGINT)` rather than a catchable `Key::CtrlC` (`console`'s own
/// `read_single_key`, `unix_term.rs`; there is no dialoguer-level flag to opt out of this). With
/// the default disposition, that raise kills the whole process instantly — before `console` ever
/// returns control to `dialoguer`, before `dialoguer` can return an `Err` for this module's `?`
/// fixes to catch. Confirmed live: an interrupted `auth_required`/free-text prompt silently
/// killed the entire `nasiko chat` session with zero output, though the HITL row itself still
/// stayed correctly `pending` either way — this guard fixes the "silently kills your whole
/// session" half, not a correctness gap in the S1/C1 fixes themselves.
///
/// With a no-op handler installed instead, `raise(SIGINT)` returns normally rather than
/// terminating, so the interrupted read genuinely returns `Err(Interrupted)` up through
/// `console`/`dialoguer` like any other I/O failure — which the `?` on every
/// `interact()`/`interact_text()` call in this file already handles correctly. Scoped narrowly
/// (installed only around the prompts that need it, restored the instant they're done) rather
/// than applied CLI-wide, so Ctrl+C keeps behaving normally — quitting immediately — everywhere
/// else in `nasiko` (a long-running deploy, `commands::chat`'s own outer per-turn prompt, etc.).
/// A no-op on non-Unix targets: POSIX `SIGINT` doesn't apply there, and this is not a platform
/// this crate is otherwise built for (see `oss/cli/Cargo.toml`'s `cfg(unix)` gate on `libc`).
#[cfg(unix)]
struct SigintGuard;

#[cfg(unix)]
impl SigintGuard {
    fn install() -> Self {
        // SAFETY: `sigint_noop` is `extern "C" fn(c_int)`, the exact signature `signal(2)`
        // requires; it touches no shared state, so it's sound to run at any point, including
        // mid-syscall on another thread.
        unsafe {
            libc::signal(libc::SIGINT, sigint_noop as *const () as libc::sighandler_t);
        }
        Self
    }
}

#[cfg(unix)]
extern "C" fn sigint_noop(_signum: libc::c_int) {}

#[cfg(unix)]
impl Drop for SigintGuard {
    fn drop(&mut self) {
        // SAFETY: restores the disposition every process starts with; sound for the same reason
        // as `install`'s call.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
    }
}

#[cfg(not(unix))]
struct SigintGuard;

#[cfg(not(unix))]
impl SigintGuard {
    fn install() -> Self {
        Self
    }
}

/// A pause raised mid-turn/mid-step, wherever it was discovered — the
/// `"type":"hitl"` SSE data part for `chat`, or the `hitl[]` entry on a MAF
/// execution response for `maf`. `id` is always the real `hitl_requests.id`
/// to resolve against — even when this pause is an MCP tool-approval
/// mirrored onto another conversation, the substitution already happened
/// server-side (`resolve_display_row`) before either shape was built.
pub struct HitlPause {
    pub id: String,
    pub kind: String,
    pub question: serde_json::Value,
    /// Who's asking, if known — an agent name for `chat`, a step label
    /// (e.g. "step 2") for `maf`. Falls back to a generic "agent" label.
    pub agent: Option<String>,
}

impl HitlPause {
    /// Whether this is a coding agent's permission request (`question.kind`, set by the server's
    /// ACP permission delegate). That turn does not stop for the answer: it carries on in the
    /// stream the request arrived on, and may ask again, so the stream is kept and read on. A
    /// reconnect would wait on a continuation only a resumed framework agent ever feeds.
    pub fn is_coding_agent_permission(&self) -> bool {
        self.question.get("kind").and_then(|k| k.as_str()) == Some("acp_tool_permission")
    }

    /// What the approval prompt offers. A coding agent is answered once per call, so it has no
    /// standing "Always allow" to give; an MCP tool approval does.
    fn approval_choices(&self) -> &'static [ApprovalChoice] {
        if self.is_coding_agent_permission() {
            &CODING_AGENT_CHOICES
        } else {
            &TOOL_APPROVAL_CHOICES
        }
    }
}

/// One answer to a tool-approval prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovalChoice {
    AllowOnce,
    AlwaysAllow,
    Deny,
    /// A coding agent's rejection with a reason, which the agent reads with the next message.
    DenyWithFeedback,
}

const TOOL_APPROVAL_CHOICES: [ApprovalChoice; 3] = [
    ApprovalChoice::AllowOnce,
    ApprovalChoice::AlwaysAllow,
    ApprovalChoice::Deny,
];
const CODING_AGENT_CHOICES: [ApprovalChoice; 3] = [
    ApprovalChoice::AllowOnce,
    ApprovalChoice::Deny,
    ApprovalChoice::DenyWithFeedback,
];

impl ApprovalChoice {
    fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "Allow once",
            Self::AlwaysAllow => "Always allow",
            Self::Deny => "Deny",
            Self::DenyWithFeedback => "Deny, and tell the agent why",
        }
    }

    /// The `decision` and `scope` `POST /hitl/{id}/resolve` takes for this answer.
    fn resolution(self) -> (&'static str, &'static str) {
        match self {
            Self::AllowOnce => ("approve", "once"),
            Self::AlwaysAllow => ("approve", "session"),
            Self::Deny | Self::DenyWithFeedback => ("reject", "once"),
        }
    }
}

/// The body `POST /hitl/{id}/resolve` takes for `choice`, with the person's reason when they gave
/// one (a blank reason is none, as on the server).
fn approval_body(choice: ApprovalChoice, note: Option<&str>) -> serde_json::Value {
    let (decision, scope) = choice.resolution();
    let mut body = serde_json::json!({ "decision": decision, "scope": scope });
    if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
        body["note"] = note.into();
    }
    body
}

/// Ask why a tool call is being rejected. A prompt that cannot be answered (Ctrl+C, no terminal)
/// leaves the rejection without a reason: the person already said no, so that stands.
fn ask_rejection_reason() -> Option<String> {
    term::read_text_line(&colorize(
        "1;36",
        "❯ why (the agent reads this with your next message)",
    ))
    .ok()
}

/// The answer behind the selected menu row. An interrupted or unreadable prompt, or a row the menu
/// does not have, is a denial: never treat "couldn't ask" as permission granted.
fn chosen(choices: &[ApprovalChoice], selected: Option<usize>) -> ApprovalChoice {
    selected
        .and_then(|row| choices.get(row).copied())
        .unwrap_or(ApprovalChoice::Deny)
}

/// The most lines, and characters, of a diff the approval panel shows: enough to judge a change,
/// not a whole file.
const PREVIEW_MAX_LINES: usize = 12;
const PREVIEW_MAX_CHARS: usize = 800;

/// What the approver is being asked to allow, from the server's normalized `action`: a command, or
/// a file change with the start of its diff. Raw input is not shown: it can be large and is no
/// summary.
fn action_preview(question: &serde_json::Value) -> Option<String> {
    let action = question.get("action")?;
    let text = |key: &str| action.get(key).and_then(serde_json::Value::as_str);
    let file = text("path").unwrap_or("(a file)");
    match action.get("type")?.as_str()? {
        "command" => Some(format!("$ {}", text("command")?)),
        "diff" => Some(format!("edit {file}\n{}", clip(text("diff")?))),
        "edit" => {
            let mut preview = format!("edit {file}");
            if let Some(old) = text("oldText").and_then(|t| t.lines().next()) {
                preview.push_str(&format!("\n- {old}"));
            }
            if let Some(new) = text("newText").and_then(|t| t.lines().next()) {
                preview.push_str(&format!("\n+ {new}"));
            }
            Some(preview)
        }
        _ => None,
    }
}

/// The start of `text`, within [`PREVIEW_MAX_LINES`] and [`PREVIEW_MAX_CHARS`], marked with `…`
/// when something was left out.
fn clip(text: &str) -> String {
    let mut clipped = text.lines().count() > PREVIEW_MAX_LINES;
    let mut shown = text
        .lines()
        .take(PREVIEW_MAX_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    if shown.chars().count() > PREVIEW_MAX_CHARS {
        shown = shown.chars().take(PREVIEW_MAX_CHARS).collect();
        clipped = true;
    }
    if clipped {
        shown.push_str("\n…");
    }
    shown
}

/// Why a person is being asked, when the server's session-mode gate is the one asking.
fn decision_note(question: &serde_json::Value) -> Option<String> {
    let decision = question.get("decision")?;
    let mode = decision.get("mode")?.as_str()?;
    let action = decision.get("action")?.as_str()?;
    Some(format!("{mode} mode asks before: {action}"))
}

/// Shows the pause inline and blocks on the human's response, then POSTs the
/// resolution to `/api/hitl/{id}/resolve`. A pause someone else already
/// resolved (`already_resolved: true` in a 200 response) is a normal
/// outcome, not an error — printed and treated as done.
pub fn prompt_and_resolve_hitl(pause: &HitlPause) -> Result<()> {
    // Covers every dialoguer-based prompt below (including `prompt_single_select`/
    // `prompt_multi_select`, called from within this function) so a Ctrl+C on any of them is a
    // catchable error instead of an instant, silent process kill — see `SigintGuard`'s own doc
    // comment. Harmless overlap with `run_combo_select`'s own crossterm raw-mode Ctrl+C
    // trapping: raw mode already stops the terminal from generating SIGINT at all, so this
    // guard's handler simply never fires during that widget's turn.
    let _sigint_guard = SigintGuard::install();
    let who = pause.agent.as_deref().unwrap_or("agent");
    let message = |key: &str| {
        pause
            .question
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
    };

    let body = match pause.kind.as_str() {
        "tool_approval" => {
            let tool = pause.question.get("tool_name").and_then(|v| v.as_str());
            let connector = pause.question.get("connector_id").and_then(|v| v.as_str());
            let msg = message("message");
            let mut panel = format!(
                "{who} wants to run  {}",
                colorize("1", tool.unwrap_or("(unknown tool)"))
            );
            if let Some(c) = connector {
                panel.push_str(&format!("\nvia connector  {c}"));
            }
            if !msg.is_empty() {
                panel.push_str(&format!("\n{msg}"));
            }
            if let Some(preview) = action_preview(&pause.question) {
                panel.push_str(&format!("\n{preview}"));
            }
            if let Some(note) = decision_note(&pause.question) {
                panel.push_str(&format!("\n{}", colorize("2", &note)));
            }
            println!();
            term::print_box(Some("⏸ APPROVAL NEEDED"), &panel, "33");
            // An MCP tool approval offers the web UI's three choices — "session" scope (§5 of
            // the HITL plan) is a real, separately-meaningful option, not just a variant of
            // "once", so it needs its own place in the prompt rather than being folded into a
            // yes/no. A coding agent's permission has no session grant behind it, so it offers
            // only once and deny.
            let choices = pause.approval_choices();
            let labels: Vec<&str> = choices.iter().map(|choice| choice.label()).collect();
            let selected = dialoguer::Select::new()
                .with_prompt("Approve?")
                .items(&labels)
                .default(0)
                .interact()
                .ok();
            let choice = chosen(choices, selected);
            let reason = (choice == ApprovalChoice::DenyWithFeedback)
                .then(ask_rejection_reason)
                .flatten();
            approval_body(choice, reason.as_deref())
        }
        "auth_required" => {
            let msg = message("message");
            let mut panel = format!(
                "{who} needs authorization: {}",
                if msg.is_empty() {
                    "re-authentication required"
                } else {
                    msg
                }
            );
            let connector_id = pause.question.get("connector_id").and_then(|v| v.as_str());
            if let Some(c) = pause
                .question
                .get("connector")
                .and_then(|v| v.as_str())
                .or(connector_id)
            {
                panel.push_str(&format!("\nconnector  {c}"));
            }
            // Two different shapes carry this, depending on which layer raised the
            // pause: an agent's own token-URL flow nests it under "metadata" (its
            // own event's metadata, forwarded as-is into `question`), while the MCP
            // gateway's connector auth_required puts it top-level on `question`
            // itself (`handle_auth_required` in oss/mcp-gateway/src/protocol.rs).
            if let Some(url) = pause
                .question
                .get("auth_url")
                .or_else(|| pause.question.pointer("/metadata/auth_url"))
                .and_then(|v| v.as_str())
            {
                panel.push_str(&format!("\nopen this to authenticate: {url}"));
            }
            // `connector_id` only appears on a real MCP-gateway-raised pause
            // (`handle_auth_required`) — an agent's own fixture/demo auth_required
            // has no connector to reconnect, so there's no CLI fix to suggest.
            if let Some(id) = connector_id {
                panel.push_str(&format!(
                    "\nor from the CLI: nasiko mcp connect --connector-id {id}\nthen confirm with: nasiko mcp connections"
                ));
            }
            println!();
            term::print_box(Some("⏸ AUTHORIZATION NEEDED"), &panel, "33");
            term::read_text_line("Once you've finished, press Enter to continue")?;
            serde_json::json!({ "auth_action": "confirm" })
        }
        // "input_required" and any forward-compatible unknown kind: a plain question, or —
        // when the agent's `ask_human` attached the selectable-options extension — a
        // single/multi-select question with optional free-text custom input (mirrors
        // `hitl-card.js`'s rendering; `StructuredOptions::parse`/`resolve_structured_answer`
        // in `router/hitl.rs` are the shared source of truth this must stay wire-compatible
        // with).
        _ => {
            let msg = message("message");
            println!();
            let panel_body = match (pause.question.get("header").and_then(|v| v.as_str()), msg) {
                (Some(h), "") => h.to_string(),
                (Some(h), m) => format!("{h}\n{m}"),
                (None, "") => "(needs your input)".to_string(),
                (None, m) => m.to_string(),
            };
            term::print_box(Some(&format!("⏸ {who}")), &panel_body, "33");

            match StructuredOptions::parse(&pause.question) {
                Some(opts) if opts.multi_select => prompt_multi_select(&opts)?,
                Some(opts) => prompt_single_select(&opts)?,
                None => {
                    let answer = term::read_text_line(&colorize("1;36", "❯ you"))?;
                    serde_json::json!({ "answer": answer })
                }
            }
        }
    };

    let resp: serde_json::Value =
        Client::from_active_cluster()?.post_json(&format!("/hitl/{}/resolve", pause.id), &body)?;

    if resp.get("already_resolved").and_then(|v| v.as_bool()) == Some(true) {
        eprintln!("  {}", colorize("2", "(already resolved by someone else)"));
    } else {
        eprintln!(
            "  {}",
            colorize(
                "2",
                &format!("(HITL ID: {} — for reference only)", pause.id)
            )
        );
    }
    println!();
    Ok(())
}

/// A `question`'s selectable-options extension, parsed the same way
/// `router/hitl.rs::StructuredOptions::parse` does server-side — `None` means this is a plain
/// `input_required` question (every pre-extension row, and any row whose agent never set
/// `options`), which must fall back to the bare free-text prompt exactly as before this
/// extension existed.
struct StructuredOptions {
    labels: Vec<String>,
    multi_select: bool,
    allow_custom_input: bool,
}

impl StructuredOptions {
    fn parse(question: &serde_json::Value) -> Option<Self> {
        let options = question.get("options")?.as_array()?;
        let labels: Vec<String> = options
            .iter()
            .filter_map(|o| o.get("label")?.as_str().map(str::to_string))
            .collect();
        if labels.is_empty() {
            return None;
        }
        Some(Self {
            labels,
            multi_select: question
                .get("multi_select")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            allow_custom_input: question
                .get("allow_custom_input")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        })
    }
}

/// Single-select: the offered labels, plus a trailing "Something else" choice when custom input
/// is allowed. Unlike a plain list, landing the cursor on that trailing row opens its free-text
/// field immediately (no separate confirm-then-prompt step) via [`select_with_inline_custom`];
/// the answer sent (not the literal "Something else" string) matches `resolve_structured_answer`'s
/// "a bare `answer` string, custom or predefined — membership in `opts.labels` is what
/// distinguishes the two" contract either way.
fn prompt_single_select(opts: &StructuredOptions) -> Result<serde_json::Value> {
    let answer = if opts.allow_custom_input {
        select_with_inline_custom(&opts.labels)?
    } else {
        let choice = dialoguer::Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Choose one")
            .items(&opts.labels)
            .default(0)
            .interact()?;
        opts.labels[choice].clone()
    };
    eprintln!("  {} {answer}", colorize("32", "✓"));
    Ok(serde_json::json!({ "answer": answer }))
}

/// Combo select+inline-text prompt used only when the question allows custom input. A plain
/// `dialoguer::Select` blocks on Enter before any custom-text step can start, forcing a visible
/// select-then-separate-prompt handoff; this instead opens the free-text field the instant the
/// cursor reaches the trailing row, so picking "Something else" and typing it feel like one
/// motion. Hand-rolled over `crossterm` (already a CLI dependency for the TUI, so no new crate)
/// since dialoguer has no combo-box primitive. Errors out — rather than fabricating an answer —
/// on a non-interactive terminal, Ctrl+C, or Esc: this widget can select a real predefined label,
/// so silently guessing one on failure would submit something the human never chose. The HITL
/// request is left `pending`, resolvable later via the API, the same way an interrupted
/// `tool_approval`/`auth_required` prompt already leaves its request unresolved.
fn select_with_inline_custom(labels: &[String]) -> Result<String> {
    // stderr, not stdout: matches `term::print_box`'s own convention for HITL pause prompts
    // (see its module doc) so `nasiko chat ... | tee log` never gets raw cursor/clear codes
    // mixed into piped stdout.
    eprintln!(
        "{} {}",
        colorize("1", "? Choose one"),
        colorize("2", "(\u{2191}/\u{2193} to move, enter to confirm)")
    );
    let (selected, custom) = run_combo_select(labels, false)?;
    Ok(match selected.first() {
        Some(&i) => labels[i].clone(),
        None => custom.unwrap_or_default(),
    })
}

/// RAII guard so raw mode (and bracketed paste) are always turned back off — on a normal
/// return, an error, or a panic — rather than leaving the user's shell in a broken (no-echo,
/// no-line-buffering, raw-paste) state.
struct RawMode;

impl RawMode {
    fn enable() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()
            .context("this question needs an interactive terminal to answer")?;
        // Bracketed paste delivers a paste as one `Event::Paste`, so an embedded newline is
        // never misread as Enter — which would submit early and leak the rest of the paste as
        // stray keystrokes into whatever runs next. Best-effort: not every terminal supports
        // it, and this widget still works via plain typing if it's unavailable.
        let _ = crossterm::execute!(std::io::stderr(), crossterm::event::EnableBracketedPaste);
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stderr(), crossterm::event::DisableBracketedPaste);
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Multi-select: checkboxes for the offered labels, plus — when custom input is allowed — a
/// trailing "Other" checkbox whose free-text field opens the instant it's checked (via
/// [`multi_select_with_inline_custom`]) rather than as a separate step after confirming the whole
/// list. "Other" itself is never included in the submitted `answer` labels, since
/// `resolve_structured_answer` rejects any ticked item not in `opts.labels` outright.
fn prompt_multi_select(opts: &StructuredOptions) -> Result<serde_json::Value> {
    let (selected, custom) = if opts.allow_custom_input {
        multi_select_with_inline_custom(&opts.labels)?
    } else {
        let chosen = dialoguer::MultiSelect::with_theme(&ColorfulTheme::default())
            .with_prompt("Select all that apply (space to toggle, enter to confirm)")
            .items(&opts.labels)
            .interact()?;
        let selected = chosen.into_iter().map(|i| opts.labels[i].clone()).collect();
        (selected, None)
    };

    let summary = match (selected.is_empty(), &custom) {
        (true, None) => "(none)".to_string(),
        (true, Some(c)) => c.clone(),
        (false, None) => selected.join(", "),
        (false, Some(c)) => format!("{}, {c}", selected.join(", ")),
    };
    eprintln!("  {} {summary}", colorize("32", "✓"));

    Ok(match custom {
        Some(custom) => serde_json::json!({ "answer": selected, "custom_answer": custom }),
        None => serde_json::json!({ "answer": selected }),
    })
}

/// Combo multi-select+inline-text prompt used only when the question allows custom input.
/// Checking the trailing "Other" row opens its free-text field immediately — type right away, no
/// separate confirm-then-prompt step — mirroring [`select_with_inline_custom`]'s single-select
/// behavior. Backspacing past an empty field unchecks "Other" again, so there's no dead field
/// left checked with nothing in it. Errors out — rather than fabricating an answer — on a
/// non-interactive terminal, Ctrl+C, or Esc, the same as the single-select combo: silently
/// submitting `{"answer": []}` for an aborted prompt would look like a deliberate "none of
/// these apply," discarding whatever the human had already checked.
fn multi_select_with_inline_custom(labels: &[String]) -> Result<(Vec<String>, Option<String>)> {
    // stderr, not stdout: same reasoning as `select_with_inline_custom`.
    eprintln!(
        "{} {}",
        colorize("1", "? Select all that apply"),
        colorize(
            "2",
            "(space to toggle, \u{2191}/\u{2193} to move, enter to confirm)"
        )
    );
    let (selected, custom) = run_combo_select(labels, true)?;
    let selected = selected.into_iter().map(|i| labels[i].clone()).collect();
    Ok((selected, custom))
}

/// Shared raw-mode combo loop behind both [`select_with_inline_custom`] (`multi: false`) and
/// [`multi_select_with_inline_custom`] (`multi: true`) — the redraw (relative-cursor-movement
/// framing, tracked via `prev_rows`), Ctrl+C/Esc/arrow-key handling, and paste-into-buffer logic
/// are identical between the two widgets; only the row glyph, what Enter returns, Space, and the
/// Backspace/typing activation rule differ, and those are branched on `multi` below. Returns the
/// indices of predefined labels the human picked (single-select: at most one, via Enter on a
/// non-custom row) plus the free-text custom answer if the trailing row was used instead
/// (single-select) or in addition (multi-select, "Other" plus any checked labels).
fn run_combo_select(labels: &[String], multi: bool) -> Result<(Vec<usize>, Option<String>)> {
    use crossterm::cursor::{MoveToColumn, MoveUp};
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
    use crossterm::execute;
    use crossterm::terminal::{Clear, ClearType};
    use std::io::{Write, stderr};

    let custom_idx = labels.len();
    let row_count = labels.len() + 1;
    let mut checked = vec![false; labels.len()];
    let mut custom_checked = false;
    let mut cursor_idx = 0usize;
    let mut buffer = String::new();
    let mut out = stderr();

    let _raw = RawMode::enable()?;
    // Tracks exactly how many physical terminal rows the previous frame occupied — including a
    // long custom answer or label wrapping to more than one physical row — so the next redraw can
    // move the cursor up by that many rows before clearing. This replaced a `SavePosition`/
    // `RestorePosition` scheme (ANSI DECSC/DECRC): those save an *absolute* screen coordinate,
    // which goes stale the moment the terminal scrolls — a real risk here, since 8+ option rows
    // routinely exceed a modest terminal's visible height — leaving stale rows on screen instead
    // of being overwritten (confirmed live: a multi-select with several options showed the first
    // couple of rows duplicated many times over). Relative cursor movement has no such ambiguity.
    let mut prev_rows = 0usize;
    loop {
        let cols = term::terminal_cols();
        if prev_rows > 0 {
            execute!(
                out,
                MoveUp(prev_rows.min(u16::MAX as usize) as u16),
                MoveToColumn(0),
                Clear(ClearType::FromCursorDown)
            )?;
        } else {
            execute!(out, Clear(ClearType::FromCursorDown))?;
        }

        // Multi-select matches dialoguer's own `ColorfulTheme` checkbox styling (green ✔ /
        // magenta ⬚, cyan label when focused); single-select has no checkbox, just a `❯` cursor.
        let mut lines: Vec<String> = Vec::with_capacity(row_count);
        for (i, label) in labels.iter().enumerate() {
            if multi {
                let glyph = if checked[i] {
                    colorize("32", "✔")
                } else {
                    colorize("35", "⬚")
                };
                let text = if i == cursor_idx {
                    colorize("36", label)
                } else {
                    label.clone()
                };
                lines.push(format!("{glyph} {text}"));
            } else if i == cursor_idx {
                lines.push(colorize("36", &format!("❯ {label}")));
            } else {
                lines.push(format!("  {label}"));
            }
        }
        if multi {
            let glyph = if custom_checked {
                colorize("32", "✔")
            } else {
                colorize("35", "⬚")
            };
            let text = if cursor_idx == custom_idx {
                colorize("36", "Other")
            } else {
                "Other".to_string()
            };
            let mut line = format!("{glyph} {text}");
            if custom_checked {
                line.push_str(&colorize("36", &format!(": {buffer}")));
                line.push('▏');
            }
            lines.push(line);
        } else if cursor_idx == custom_idx {
            lines.push(format!(
                "{}▏",
                colorize("36", &format!("❯ Something else: {buffer}"))
            ));
        } else {
            lines.push("  Something else…".to_string());
        }

        prev_rows = 0;
        for line in &lines {
            write!(out, "{line}\r\n")?;
            prev_rows += term::visible_width(line).max(1).div_ceil(cols);
        }
        out.flush()?;

        // Single-select: the custom field is "active" exactly when the cursor sits on it —
        // there's no separate checked state. Multi-select: activity is the persistent
        // "Other" checkbox, independent of where the cursor currently is.
        let custom_active = if multi {
            custom_checked
        } else {
            cursor_idx == custom_idx
        };

        match read()? {
            Event::Paste(text) if cursor_idx == custom_idx => {
                if multi {
                    custom_checked = true;
                }
                buffer.push_str(&text.replace(['\n', '\r'], " "));
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    anyhow::bail!("cancelled");
                }
                KeyCode::Up => cursor_idx = cursor_idx.checked_sub(1).unwrap_or(row_count - 1),
                KeyCode::Down => cursor_idx = (cursor_idx + 1) % row_count,
                KeyCode::Enter => {
                    if multi {
                        let selected = (0..labels.len()).filter(|&i| checked[i]).collect();
                        let custom =
                            (custom_checked && !buffer.trim().is_empty()).then_some(buffer);
                        return Ok((selected, custom));
                    }
                    return Ok(if cursor_idx == custom_idx {
                        (vec![], Some(buffer))
                    } else {
                        (vec![cursor_idx], None)
                    });
                }
                // Multi-select only: Space is a toggle everywhere, except it types a literal
                // space once "Other" is already checked (so free text can contain spaces).
                // Single-select has no toggle concept, so Space falls through to the generic
                // typing arm below like any other character.
                KeyCode::Char(' ') if multi => {
                    if cursor_idx == custom_idx {
                        if custom_checked {
                            buffer.push(' ');
                        } else {
                            custom_checked = true;
                        }
                    } else {
                        checked[cursor_idx] = !checked[cursor_idx];
                    }
                }
                KeyCode::Backspace if cursor_idx == custom_idx && custom_active => {
                    // A separate `let` (not `buffer.pop().is_none() && multi` inlined into an
                    // `if`) deliberately, so clippy's `collapsible_if` can't fold this into the
                    // match guard above — `pop()`'s removal is a side effect that must run
                    // whenever this arm is reached, not something conditional on `multi`, which
                    // collapsing into the guard would make it (a guard that evaluates false
                    // never commits to the arm, even though the pop already happened).
                    let popped = buffer.pop();
                    if popped.is_none() && multi {
                        custom_checked = false;
                    }
                }
                // Multi-select only: typing on "Other" before it's checked starts editing right
                // away — matching the single-select combo's "type immediately" promise — instead
                // of being silently swallowed until the human happens to press Space first.
                KeyCode::Char(c) if cursor_idx == custom_idx && multi && !custom_checked => {
                    custom_checked = true;
                    buffer.push(c);
                }
                KeyCode::Char(c) if cursor_idx == custom_idx && custom_active => buffer.push(c),
                KeyCode::Esc => anyhow::bail!("cancelled"),
                _ => {}
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod structured_options_tests {
    use super::StructuredOptions;

    #[test]
    fn parse_reads_labels_multi_select_and_allow_custom_input() {
        let question = serde_json::json!({
            "message": "Which sections?",
            "options": [{"label": "Intro"}, {"label": "Conclusion"}],
            "multi_select": true,
            "allow_custom_input": true,
        });
        let opts = StructuredOptions::parse(&question).unwrap();
        assert_eq!(opts.labels, vec!["Intro", "Conclusion"]);
        assert!(opts.multi_select);
        assert!(opts.allow_custom_input);
    }

    #[test]
    fn parse_defaults_multi_select_and_allow_custom_input_to_false() {
        let question = serde_json::json!({
            "message": "Pick one",
            "options": [{"label": "A"}],
        });
        let opts = StructuredOptions::parse(&question).unwrap();
        assert!(!opts.multi_select);
        assert!(!opts.allow_custom_input);
    }

    /// A plain (pre-extension) `input_required` row has no `options` at all — must fall back
    /// to the bare free-text prompt, not a zero-item select.
    #[test]
    fn parse_is_none_for_a_plain_question() {
        let question = serde_json::json!({ "message": "What's your name?" });
        assert!(StructuredOptions::parse(&question).is_none());
    }

    /// Mirrors `hoist_structured_options`'s own "drop the whole block rather than render a
    /// broken prompt" rule — an empty `options` array reaching this far (e.g. a future
    /// server bug) must not surface as a selectable question with nothing to select.
    #[test]
    fn parse_is_none_for_an_empty_options_array() {
        let question = serde_json::json!({ "message": "Pick one", "options": [] });
        assert!(StructuredOptions::parse(&question).is_none());
    }
}

#[cfg(test)]
mod colorize_tests {
    use super::colorize;
    use std::sync::Mutex;

    // `colorize` reads `NO_COLOR` (via `term::use_color`) from the process environment, which
    // `cargo test`'s default multi-threaded runner shares across every test in this binary. This
    // mutex serializes only the two tests below against each other; no other test in this crate
    // reads `NO_COLOR`, so nothing else can observe the mutation mid-flight.
    static NO_COLOR_LOCK: Mutex<()> = Mutex::new(());

    /// Restores `NO_COLOR` to its state from before the test on drop, including on panic — same
    /// "always undo, even on the unwind path" shape as this file's own `RawMode` guard.
    struct NoColorGuard(Option<String>);

    impl NoColorGuard {
        fn set(value: Option<&str>) -> Self {
            let previous = std::env::var("NO_COLOR").ok();
            // SAFETY: serialized by `NO_COLOR_LOCK`, held for this guard's whole lifetime.
            unsafe {
                match value {
                    Some(v) => std::env::set_var("NO_COLOR", v),
                    None => std::env::remove_var("NO_COLOR"),
                }
            }
            Self(previous)
        }
    }

    impl Drop for NoColorGuard {
        fn drop(&mut self) {
            // SAFETY: same as `set` — still under `NO_COLOR_LOCK`.
            unsafe {
                match &self.0 {
                    Some(v) => std::env::set_var("NO_COLOR", v),
                    None => std::env::remove_var("NO_COLOR"),
                }
            }
        }
    }

    #[test]
    fn wraps_in_the_given_sgr_code_when_color_is_enabled() {
        let _lock = NO_COLOR_LOCK.lock().unwrap();
        let _guard = NoColorGuard::set(None);
        assert_eq!(colorize("32", "✓"), "\x1b[32m✓\x1b[0m");
        assert_eq!(colorize("1;36", "❯ you"), "\x1b[1;36m❯ you\x1b[0m");
    }

    #[test]
    fn returns_plain_text_when_no_color_is_set() {
        let _lock = NO_COLOR_LOCK.lock().unwrap();
        let _guard = NoColorGuard::set(Some("1"));
        assert_eq!(colorize("32", "✓"), "✓");
        assert_eq!(colorize("1;36", "❯ you"), "❯ you");
    }
}

#[cfg(test)]
mod approval_preview_tests {
    use super::{HitlPause, PREVIEW_MAX_LINES, action_preview, decision_note};
    use serde_json::json;

    #[test]
    fn a_command_shows_as_a_shell_line() {
        let question = json!({ "action": { "type": "command", "command": "rm -rf build" } });
        assert_eq!(action_preview(&question).as_deref(), Some("$ rm -rf build"));
    }

    #[test]
    fn a_diff_shows_its_path_and_its_start() {
        let question = json!({ "action": {
            "type": "diff", "path": "/workspace/a.rs", "diff": "@@ -1 +1 @@\n-old\n+new\n"
        }});
        let preview = action_preview(&question).unwrap();
        assert!(
            preview.starts_with("edit /workspace/a.rs\n@@ -1 +1 @@"),
            "{preview}"
        );
        assert!(
            preview.contains("-old") && preview.contains("+new"),
            "{preview}"
        );
        assert!(!preview.contains('…'), "nothing was left out: {preview}");
    }

    #[test]
    fn a_long_diff_is_cut_and_marked() {
        let diff: String = (0..PREVIEW_MAX_LINES + 5)
            .map(|n| format!("+line {n}\n"))
            .collect();
        let question = json!({ "action": { "type": "diff", "path": "f", "diff": diff } });
        let preview = action_preview(&question).unwrap();
        assert!(preview.ends_with("\n…"), "{preview}");
        assert!(
            preview.contains("+line 0")
                && !preview.contains(&format!("+line {}", PREVIEW_MAX_LINES))
        );
    }

    #[test]
    fn a_structured_edit_shows_the_first_lines_of_old_and_new() {
        let question = json!({ "action": {
            "type": "edit", "path": "/f.txt", "oldText": "a\nb", "newText": "c\nd"
        }});
        assert_eq!(
            action_preview(&question).as_deref(),
            Some("edit /f.txt\n- a\n+ c")
        );
        let new_file = json!({ "action": { "type": "edit", "path": "/n.txt", "oldText": null, "newText": "x" }});
        assert_eq!(
            action_preview(&new_file).as_deref(),
            Some("edit /n.txt\n+ x")
        );
    }

    #[test]
    fn raw_input_and_a_missing_action_show_nothing() {
        assert_eq!(
            action_preview(&json!({ "action": { "type": "raw", "value": {"k": "v"} } })),
            None
        );
        assert_eq!(action_preview(&json!({})), None);
        assert_eq!(
            action_preview(&json!({ "action": { "type": "command" } })),
            None
        );
    }

    #[test]
    fn the_mode_gates_reason_is_shown_only_when_there_is_one() {
        let gated = json!({ "decision": { "verdict": "ask", "mode": "ask", "action": "edit" } });
        assert_eq!(
            decision_note(&gated).as_deref(),
            Some("ask mode asks before: edit")
        );
        assert_eq!(decision_note(&json!({ "tool_name": "x" })), None);
    }

    #[test]
    fn only_a_coding_agents_permission_request_keeps_its_stream() {
        let pause = |question| HitlPause {
            id: "h1".into(),
            kind: "tool_approval".into(),
            question,
            agent: None,
        };
        assert!(pause(json!({ "kind": "acp_tool_permission" })).is_coding_agent_permission());
        // An MCP tool approval or a framework agent's question is resumed through a reconnect.
        assert!(!pause(json!({ "tool_name": "send_email" })).is_coding_agent_permission());
        assert!(!pause(json!({ "kind": "input_required" })).is_coding_agent_permission());
        assert!(!pause(serde_json::Value::Null).is_coding_agent_permission());
    }
}

#[cfg(test)]
mod approval_choice_tests {
    use super::{ApprovalChoice, HitlPause, approval_body, chosen};
    use serde_json::json;

    fn pause(question: serde_json::Value) -> HitlPause {
        HitlPause {
            id: "h1".into(),
            kind: "tool_approval".into(),
            question,
            agent: None,
        }
    }

    #[test]
    fn a_coding_agents_permission_offers_allow_once_deny_and_deny_with_a_reason() {
        let coding = pause(json!({ "kind": "acp_tool_permission" }));
        assert_eq!(
            coding.approval_choices(),
            [
                ApprovalChoice::AllowOnce,
                ApprovalChoice::Deny,
                ApprovalChoice::DenyWithFeedback
            ]
        );
    }

    #[test]
    fn an_mcp_tool_approval_still_offers_always_allow() {
        let mcp = pause(json!({ "tool_name": "send_email" }));
        assert_eq!(
            mcp.approval_choices(),
            [
                ApprovalChoice::AllowOnce,
                ApprovalChoice::AlwaysAllow,
                ApprovalChoice::Deny
            ]
        );
    }

    #[test]
    fn each_choice_maps_to_its_decision_and_scope() {
        assert_eq!(ApprovalChoice::AllowOnce.resolution(), ("approve", "once"));
        assert_eq!(
            ApprovalChoice::AlwaysAllow.resolution(),
            ("approve", "session")
        );
        assert_eq!(ApprovalChoice::Deny.resolution(), ("reject", "once"));
        assert_eq!(
            ApprovalChoice::DenyWithFeedback.resolution(),
            ("reject", "once")
        );

        // The menu rows a person can pick resolve through `chosen` the same way.
        let coding = pause(json!({ "kind": "acp_tool_permission" })).approval_choices();
        assert_eq!(chosen(coding, Some(0)).resolution(), ("approve", "once"));
        assert_eq!(chosen(coding, Some(1)).resolution(), ("reject", "once"));
        assert_eq!(chosen(coding, Some(2)).resolution(), ("reject", "once"));
        let mcp = pause(json!({ "tool_name": "send_email" })).approval_choices();
        assert_eq!(chosen(mcp, Some(1)).resolution(), ("approve", "session"));
        assert_eq!(chosen(mcp, Some(2)).resolution(), ("reject", "once"));
    }

    #[test]
    fn a_rejection_carries_its_reason_only_when_there_is_one() {
        assert_eq!(
            approval_body(ApprovalChoice::DenyWithFeedback, Some("  use staging ")),
            json!({ "decision": "reject", "scope": "once", "note": "use staging" })
        );
        for blank in [None, Some(""), Some("  \t")] {
            assert_eq!(
                approval_body(ApprovalChoice::DenyWithFeedback, blank),
                json!({ "decision": "reject", "scope": "once" }),
                "{blank:?}"
            );
        }
        assert_eq!(
            approval_body(ApprovalChoice::AllowOnce, None),
            json!({ "decision": "approve", "scope": "once" })
        );
    }

    #[test]
    fn an_interrupted_prompt_denies_in_either_menu() {
        for question in [
            json!({ "kind": "acp_tool_permission" }),
            json!({ "tool_name": "send_email" }),
        ] {
            let choices = pause(question).approval_choices();
            assert_eq!(chosen(choices, None), ApprovalChoice::Deny);
            assert_eq!(chosen(choices, Some(choices.len())), ApprovalChoice::Deny);
        }
    }
}

//! The copy of an event that leaves the server, with secrets masked.
//!
//! [`EventStream`](super::events::EventStream) keeps the raw state of every tool call: the diffs
//! it will rebuild from the real file, the `base_hash` it takes of that file, the blocks and
//! titles it compares to decide what changed. None of that may be masked, so masking happens
//! once, on the way out, in [`EventStream::event`](super::events::EventStream), over the
//! surfaces a client receives: a tool call's title, diff, blocks (text, resources, raw output,
//! applied diffs, terminals), its delegation's description, and the "Changes" panel's files. The
//! agent's reply and thought text are not touched, nor a subagent's task and report, which are
//! the same kind of text.

use super::args::{self, ArgsView};
use super::events::{Block, EventBody, TerminalBlock, ToolEvent};

/// `body` with the secrets in what a client sees masked.
pub(super) fn masked(body: EventBody) -> EventBody {
    match body {
        EventBody::Tool(mut tool) => {
            mask_tool(&mut tool);
            EventBody::Tool(tool)
        }
        EventBody::Changes(mut changes) => {
            changes.files = args::mask_files(&changes.files);
            EventBody::Changes(changes)
        }
        other => other,
    }
}

fn mask_tool(tool: &mut ToolEvent) {
    if let Some(title) = &mut tool.title {
        *title = args::mask_title(title);
    }
    if let Some(description) = tool
        .delegation
        .as_mut()
        .and_then(|d| d.description.as_mut())
    {
        *description = args::mask_text(description);
    }
    // The other views are masked when they are rendered, from input that is never compared.
    if let Some(ArgsView::Diff(view)) = &mut tool.args {
        view.files = args::mask_files(&view.files);
    }
    for block in tool.blocks.iter_mut().flatten() {
        mask_block(block);
    }
}

fn mask_block(block: &mut Block) {
    match block {
        Block::Text { text } => *text = args::mask_text(text),
        Block::Resource {
            uri, name, text, ..
        } => {
            for field in [uri, name, text].into_iter().flatten() {
                *field = args::mask_text(field);
            }
        }
        Block::Diff { files } => *files = args::mask_files(files),
        Block::Terminal(terminal) => mask_terminal(terminal),
        Block::Raw { output, .. } => {
            if let Some(output) = output {
                args::mask_json(output, &mut Vec::new());
            }
        }
    }
}

/// A terminal's command (a command line, possibly quoted whole), working directory and output.
/// `output` is the whole accumulated text, so a key split across streamed chunks is seen whole.
fn mask_terminal(terminal: &mut TerminalBlock) {
    if let Some(command) = &mut terminal.command {
        *command = args::mask_title(command);
    }
    if let Some(cwd) = &mut terminal.cwd {
        *cwd = args::mask_text(cwd);
    }
    if let Some(output) = &mut terminal.output {
        *output = args::mask_text(output);
    }
}

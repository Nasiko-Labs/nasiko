//! Agent X-ray and Doctor before `nasiko upload` and `nasiko deploy` send a folder (PRD 009,
//! Phase 2). X-ray reads the local files with the same crate the server runs. When it finds a
//! problem that stops the agent on Nasiko and Doctor can fix it, the developer is asked once: let
//! Doctor fix it, fix it themselves, or send the folder as it is. Doctor writes its fixes into the
//! developer's own files and shows the diff, then the upload carries on.
//!
//! Without a terminal (CI) nothing is asked and no file changes, unless `--fix` says to let Doctor
//! fix. A problem never stops a send on its own: blocking uploads is decided after the TRD's
//! one-month gate. Not the `nasiko doctor` command, which checks the developer's own setup.

use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Context, Result};
use nasiko_utils::term;
use nasiko_xray::AnalysisContext;
use nasiko_xray::doctor::{self, Proposal};
use nasiko_xray::rules::{self, DoctorHelp};
use nasiko_xray::schema::{Finding, XrayReport};

/// Whether the send goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Send,
    /// Doctor changed the folder: an image built from it before is out of date.
    SendChanged,
    /// The developer will fix the agent themselves: nothing is sent.
    Stop,
}

/// The developer's answer to the one question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Doctor,
    Myself,
    AsItIs,
}

/// Checks the folder about to be sent to an agent routed on `ports`, and asks the question when
/// Doctor can fix something that stops it. `fix` is `--fix`: Doctor fixes without asking.
pub fn before_sending(dir: &Path, ports: &[u16], fix: bool) -> Result<Next> {
    let context = AnalysisContext::local_on(ports.to_vec());
    let report = nasiko_xray::analyze(dir, &context);
    let blocking: Vec<&Finding> = report
        .effective_findings()
        .filter(|f| f.blocks_running())
        .collect();
    if blocking.is_empty() {
        term::print_success("X-ray: nothing found that stops this agent from running on Nasiko");
        return Ok(Next::Send);
    }
    print_problems(&blocking);

    let proposals = doctor::propose(dir, &report, &context);
    let fixes: Vec<&Proposal> = proposals
        .iter()
        .filter(|p| p.kind == DoctorHelp::Fix)
        .collect();
    if fixes.is_empty() {
        print_steps(&proposals, &report);
        term::print_note("Doctor has no fix it can make for these. Sending the folder as it is.");
        return Ok(Next::Send);
    }
    print_fixes(&fixes);

    let interactive = std::io::stdin().is_terminal();
    let choice = match choice_without_asking(fix, interactive) {
        Some(choice) => choice,
        None => ask()?,
    };
    match choice {
        Choice::Doctor => Ok(if apply_fixes(dir, &context)? {
            Next::SendChanged
        } else {
            Next::Send
        }),
        Choice::Myself => {
            print_steps(&proposals, &report);
            term::print_note("Nothing was sent. Fix the agent, then run the command again.");
            Ok(Next::Stop)
        }
        Choice::AsItIs => {
            if !interactive {
                term::print_note(
                    "Your files were not changed (no terminal to ask). Run again with --fix to let \
                     Doctor fix them.",
                );
            }
            Ok(Next::Send)
        }
    }
}

/// The answer when no one can be asked: `--fix` lets Doctor fix, and without a terminal the folder
/// goes as it is. `None` means ask.
fn choice_without_asking(fix: bool, interactive: bool) -> Option<Choice> {
    if fix {
        Some(Choice::Doctor)
    } else if !interactive {
        Some(Choice::AsItIs)
    } else {
        None
    }
}

fn ask() -> Result<Choice> {
    const CHOICES: [(&str, Choice); 3] = [
        ("Let Doctor fix it (changes your files)", Choice::Doctor),
        ("I'll fix it myself (send nothing now)", Choice::Myself),
        ("Send it as it is", Choice::AsItIs),
    ];
    let picked = dialoguer::Select::new()
        .with_prompt("How do you want to fix this agent?")
        .items(&CHOICES.map(|(label, _)| label))
        .default(0)
        .interact()
        .context("could not read your choice")?;
    Ok(CHOICES[picked].1)
}

fn rule_message(rule_id: &str) -> &str {
    rules::rule(rule_id).map_or(rule_id, |spec| spec.message)
}

fn place(proposal_or_finding: Option<&nasiko_xray::schema::Location>) -> String {
    proposal_or_finding
        .map(|at| format!(" ({}:{})", at.file, at.line))
        .unwrap_or_default()
}

fn print_problems(blocking: &[&Finding]) {
    term::print_warning(&format!(
        "X-ray found {} problem{} that will stop this agent on Nasiko:",
        blocking.len(),
        if blocking.len() == 1 { "" } else { "s" }
    ));
    for finding in blocking {
        println!(
            "  - {}{}",
            rule_message(&finding.rule_id),
            term::dim(&place(finding.location.as_ref()))
        );
        println!("    {}", term::dim(&finding.detail));
    }
}

fn print_fixes(fixes: &[&Proposal]) {
    println!(
        "\nDoctor can fix {}. Nothing changes until you choose:",
        if fixes.len() == 1 {
            "this".to_string()
        } else {
            format!("these {}", fixes.len())
        }
    );
    for fix in fixes {
        println!(
            "  - {}{}",
            rule_message(&fix.rule_id),
            term::dim(&place(fix.location.as_ref()))
        );
    }
}

/// What to do by hand for each problem that stops the agent, and any draft Doctor wrote for it.
fn print_steps(proposals: &[Proposal], report: &XrayReport) {
    let stops: Vec<&Proposal> = proposals
        .iter()
        .filter(|p| {
            report
                .effective_findings()
                .any(|f| f.rule_id == p.rule_id && f.detail == p.detail && f.blocks_running())
        })
        .collect();
    if stops.is_empty() {
        return;
    }
    println!("\nTo fix by hand:");
    for proposal in stops {
        println!("  {}", term::bold(rule_message(&proposal.rule_id)));
        for (n, step) in proposal.steps.iter().enumerate() {
            println!("    {}. {step}", n + 1);
        }
        if proposal.kind == DoctorHelp::Draft
            && let Some(diff) = &proposal.diff
        {
            println!("    Doctor drafted this change for you to finish and apply:");
            print_diff(diff, "    ");
        }
    }
}

/// Whether Doctor changed any file.
fn apply_fixes(dir: &Path, context: &AnalysisContext) -> Result<bool> {
    let run = doctor::fix_all(dir, context).context("Doctor could not fix the files")?;
    if run.changed_files.is_empty() {
        term::print_note("Doctor changed nothing: the files no longer need these fixes.");
        return Ok(false);
    }
    println!();
    print_diff(&run.diff, "");
    term::print_success(&format!(
        "Doctor fixed {} problem{} in {}. Review the change with git diff.",
        run.fixed.len(),
        if run.fixed.len() == 1 { "" } else { "s" },
        run.changed_files.join(", ")
    ));
    Ok(true)
}

fn print_diff(diff: &str, indent: &str) {
    for line in diff.lines() {
        let shown = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@")
        {
            term::dim(line)
        } else if line.starts_with('+') {
            term::green(line)
        } else if line.starts_with('-') {
            term::red(line)
        } else {
            line.to_string()
        };
        println!("{indent}{shown}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn agent(main_py: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("main.py"), main_py).unwrap();
        fs::write(
            dir.path().join("Dockerfile"),
            "FROM python:3.12\nCOPY . .\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("AgentCard.json"),
            r#"{"name":"a","protocolVersion":"0.3.0","preferredTransport":"JSONRPC","skills":[{"id":"s"}]}"#,
        )
        .unwrap();
        dir
    }

    const BROKEN: &str = "import uvicorn\nuvicorn.run(app, host=\"127.0.0.1\", port=5000)\n";

    #[test]
    fn nobody_is_asked_without_a_terminal_unless_fix_says_so() {
        assert_eq!(choice_without_asking(true, false), Some(Choice::Doctor));
        assert_eq!(choice_without_asking(true, true), Some(Choice::Doctor));
        assert_eq!(choice_without_asking(false, false), Some(Choice::AsItIs));
        assert_eq!(choice_without_asking(false, true), None);
    }

    #[test]
    fn fix_lets_doctor_fix_the_local_files_and_the_send_goes_on() {
        let dir = agent(BROKEN);
        assert_eq!(
            before_sending(dir.path(), &[8000], true).unwrap(),
            Next::SendChanged
        );
        let main = fs::read_to_string(dir.path().join("main.py")).unwrap();
        assert!(main.contains("host=\"0.0.0.0\", port=8000"), "{main}");
    }

    /// Tests run without a terminal: the folder goes as it is.
    #[test]
    fn without_a_terminal_the_files_are_never_changed() {
        let dir = agent(BROKEN);
        assert_eq!(
            before_sending(dir.path(), &[8000], false).unwrap(),
            Next::Send
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("main.py")).unwrap(),
            BROKEN
        );
    }

    #[test]
    fn the_port_doctor_writes_is_the_one_the_agent_is_deployed_on() {
        let dir = agent(BROKEN);
        before_sending(dir.path(), &[9100], true).unwrap();
        let main = fs::read_to_string(dir.path().join("main.py")).unwrap();
        assert!(main.contains("port=9100"), "{main}");
    }

    #[test]
    fn an_agent_with_nothing_blocking_is_sent_untouched() {
        let fine = "import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=8000)\n";
        let dir = agent(fine);
        assert_eq!(
            before_sending(dir.path(), &[8000], true).unwrap(),
            Next::Send
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("main.py")).unwrap(),
            fine
        );
    }
}

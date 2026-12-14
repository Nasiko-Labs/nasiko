//! A harness turn whose subagents work on after its answer, through the real driver: the agent is a
//! fake that replays an adapter's recorded traffic (`tests/fixtures/adapter_captures`) as raw
//! JSON-RPC, the database is never reached (its writes fail fast and are logged), and the clock is
//! paused, so the phase's timers cost nothing.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::{FutureExt, StreamExt};
use nasiko_acp_client::sdk::v1::schema::{InitializeResponse, NewSessionResponse};
use nasiko_acp_client::sdk::{Channel, RawJsonRpcId, RawJsonRpcMessage, TransportFrame};
use nasiko_acp_client::{
    AcpConnectConfig, AcpConnection, PermissionPolicy, ProtocolVersion, SessionId, SessionUpdate,
    TurnEvent,
};
use nasiko_config::HarnessRunLimits;
use nasiko_types::session_mode::SessionMode;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::end::{CYCLE_SAFETY_NET, ROOT_QUIET, RootRule};
use super::{
    BackgroundEntry, BackgroundOutlet, Backlog, EndRequest, drain_backlog, split_at_terminal,
};
use crate::coding::forced_end_tests::MemoryHitlStore;
use crate::coding::lifecycle::TurnLease;
use crate::coding::modes::gate::ModeGate;
use crate::coding::modes::scope::WorkspaceRoots;
use crate::coding::permission::HitlPermissionDelegate;
use crate::coding::questions::TurnQuestions;
use crate::coding::subagents::TurnSubagents;
use crate::coding::turn::{CodingTurnEvent, DriveTurn};

const CLAUDE_BACKGROUND: &str =
    include_str!("../../../tests/fixtures/adapter_captures/claude-code/subagents/background.json");
const CODEX_SPAWN_AGENT: &str =
    include_str!("../../../tests/fixtures/adapter_captures/codex/subagents/spawn_agent.json");
const CLAUDE_TASKS: &str = include_str!(
    "../../../tests/fixtures/adapter_captures/claude-code/async_tasks/background_shells.json"
);
const CODEX_TASKS: &str = include_str!(
    "../../../tests/fixtures/adapter_captures/codex/async_tasks/background_terminals.json"
);
const CODEX_UNDECLARED: &str = include_str!(
    "../../../tests/fixtures/adapter_captures/codex/async_tasks/background_terminals_undeclared.json"
);

/// Longer than anything here should take, on the paused clock.
const TEST_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);
/// The session id of the made-up conversations below.
const ROOT: &str = "root-session";

#[tokio::test(start_paused = true)]
async fn a_claude_turn_hands_its_connection_to_a_phase_that_ends_after_the_agents_own_cycle() {
    let recorded = Recording::of(CLAUDE_BACKGROUND);
    let run = Run::of(&recorded, "claude-code", SessionMode::Auto, roomy_limits()).await;

    // The turn ends at the prompt's answer, naming the phase that follows.
    let task_id = run
        .background_task()
        .expect("the turn names its background phase");
    assert!(matches!(
        run.turn.last(),
        Some(CodingTurnEvent::Turn(TurnEvent::Finished(_)))
    ));
    assert!(
        !run.turn_says("SCOUT-REPORT") && !run.turn_says("FOLLOWUP"),
        "nothing after the answer is the turn's"
    );

    // The phase gets everything after the answer, in order, the title notice included.
    assert!(matches!(
        run.outlet.first(),
        Some(CodingTurnEvent::Background { task_id: named, .. }) if *named == task_id
    ));
    assert_arrived_in_order(
        &run.outlet_updates(&recorded.root),
        &recorded.updates_after_the_answer(..=26),
    );

    // The child's two requests were answered by the session's mode.
    let answers = run.permission_answers();
    assert_eq!(answers.len(), 2);
    for answer in answers {
        assert_eq!(
            answer["result"]["outcome"]["optionId"], "allow-once",
            "{answer}"
        );
    }

    // The agent's own cycle closed with its task-notification usage, before the root could fall
    // quiet: the phase ended on the harness's word, then let the connection go.
    assert!(run.outlet_says("FOLLOWUP: the scout has reported."));
    assert!(run.ended_after < ROOT_QUIET, "{:?}", run.ended_after);
    assert!(run.cancelled().is_empty());

    // Its stream marks the cycle as it opens and as it is saved, and ends saying why.
    let opened = run.outlet.iter().position(|event| {
        matches!(event, CodingTurnEvent::CycleOpened { update, .. }
            if serde_json::to_string(update).unwrap().contains("FOLLOWUP"))
    });
    let saved = run.outlet.iter().position(|event| {
        matches!(event, CodingTurnEvent::CycleSaved { origin, .. } if origin.as_str() == "task-notification")
    });
    assert!(opened.is_some() && opened < saved, "{opened:?} {saved:?}");
    assert!(matches!(
        run.outlet.last(),
        Some(CodingTurnEvent::BackgroundEnded {
            reason: crate::coding::turn::BackgroundEnd::Done
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_running_background_task_holds_the_phase_open_past_the_idle_cap_and_its_follow_up() {
    // Claude's recorded run: two background shells, the answer, the build's end and the cycle it
    // started (frames to 21); then the quiet shell runs on, silent, for ten minutes before it ends
    // (22). The idle cap is two.
    let recorded = Recording::of(CLAUDE_TASKS);
    let mut script = recorded.script();
    script.truncate(22);
    script.push(Step::Wait(Duration::from_secs(600)));
    let quiet_ends = recorded.frames[22]["update"].clone();
    script.push(Step::OwnedUpdate(Some(recorded.root.clone()), quiet_ends));
    let limits = HarnessRunLimits {
        background_idle_secs: 120,
        ..roomy_limits()
    };
    let run = Turn {
        root: recorded.root.clone(),
        limits,
        ..Turn::of("claude-code")
    }
    .run(script)
    .await;

    // No subagent worked at the answer: the shells alone make the phase.
    assert!(run.background_task().is_some());
    let started = |events: &[CodingTurnEvent]| -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                CodingTurnEvent::Task {
                    update: nasiko_acp_client::AsyncTaskUpdate::Spawned { id, .. },
                    ..
                } => Some(id.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(started(&run.turn), ["b0denx6a0", "b8lxm9egi"]);

    // The phase streams each shell's end and the follow-up the build's end started, and ends only
    // after the quiet shell does, however long it ran silent.
    let ended = |id: &str, state: &str| {
        run.outlet.iter().position(|event| {
            matches!(event, CodingTurnEvent::Task {
                update: nasiko_acp_client::AsyncTaskUpdate::State { id: ended, state: said, .. },
                ..
            } if ended == id && said == state)
        })
    };
    let build_done = ended("b0denx6a0", "completed").expect("the build's end");
    let quiet_stopped = ended("b8lxm9egi", "stopped").expect("the quiet shell's end");
    assert!(run.outlet_says("FOLLOWUP: the build finished."));
    let follow_up_saved = run
        .outlet
        .iter()
        .position(|event| matches!(event, CodingTurnEvent::CycleSaved { origin, .. } if origin.as_str() == "task-notification"))
        .expect("the follow-up is saved as its own message");
    assert!(build_done < follow_up_saved && follow_up_saved < quiet_stopped);
    assert!(
        run.ended_after >= Duration::from_secs(600),
        "held past the idle cap while the shell ran: {:?}",
        run.ended_after
    );
    assert!(matches!(
        run.outlet.last(),
        Some(CodingTurnEvent::BackgroundEnded { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_codex_turn_answered_with_its_calls_open_follows_them_as_its_own_not_as_a_cycle() {
    // Codex's recorded run: two commands left running, the answer, then each announced and ended;
    // the answer to the recorder's own stop request (24) is left out.
    let recorded = Recording::of(CODEX_TASKS);
    let mut script = recorded.script();
    script.remove(24);
    let run = Turn {
        root: recorded.root.clone(),
        // Recorded with tasks asked for; the server no longer asks Codex (`reports_async_tasks`).
        async_tasks: Some(true),
        ..Turn::of("codex")
    }
    .run(script)
    .await;
    assert!(
        run.background_task().is_some(),
        "its open calls make the phase"
    );
    let tasks: Vec<String> = run
        .outlet
        .iter()
        .filter_map(|event| match event {
            CodingTurnEvent::Task { update, .. } => Some(format!("{update:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(tasks.len(), 4, "two announced, two ended: {tasks:?}");
    assert!(
        !run.outlet.iter().any(|event| matches!(
            event,
            CodingTurnEvent::CycleOpened { .. } | CodingTurnEvent::CycleSaved { .. }
        )),
        "the turn's calls going on are no work of the agent's own"
    );
    let turn_calls = run
        .outlet
        .iter()
        .filter(|event| matches!(event, CodingTurnEvent::TurnCall(_)))
        .count();
    assert_eq!(
        turn_calls, 5,
        "each update of the turn's open calls goes on as the turn's"
    );
    assert!(matches!(
        run.outlet.last(),
        Some(CodingTurnEvent::BackgroundEnded {
            reason: crate::coding::turn::BackgroundEnd::Done
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_stop_ends_at_once_a_phase_held_only_by_an_open_call_and_a_task() {
    // A Codex turn answered with a command left running: its call open, then its task announced.
    let script = vec![
        Step::Update(Some(ROOT), root_call("call_1", "in_progress")),
        Step::Answer,
        Step::Update(
            Some(ROOT),
            json!({
                "sessionUpdate": "async_task_spawned", "asyncTaskId": "call_1", "name": "sleep 600",
                "taskType": "shell", "toolCallId": "call_1"
            }),
        ),
        Step::Wait(Duration::from_secs(3600)),
    ];
    let run = Turn {
        session: "ses_background_stop_tasks".to_owned(),
        end_requests: vec![(Duration::from_secs(10), EndRequest::Stop)],
        // Its frames are Codex's with tasks asked for, which the server no longer asks for.
        async_tasks: Some(true),
        ..Turn::of("codex")
    }
    .run(script)
    .await;
    assert!(run.background_task().is_some());
    assert!(
        run.ended_after < Duration::from_secs(30),
        "no cycle or command is waited for: {:?}",
        run.ended_after
    );
    assert!(matches!(
        run.outlet.last(),
        Some(CodingTurnEvent::BackgroundEnded {
            reason: crate::coding::turn::BackgroundEnd::Stopped
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_stop_lets_the_cycle_under_way_close_before_the_phase_ends() {
    // A Claude turn answered with a background shell, which ends; Claude's follow-up cycle about
    // it is under way when the stop comes (8 s), and closes at 10 s.
    let script = vec![
        Step::Update(
            Some(ROOT),
            json!({
                "sessionUpdate": "async_task_spawned", "asyncTaskId": "t1", "name": "Build",
                "taskType": "shell", "toolCallId": "call-1"
            }),
        ),
        Step::Answer,
        Step::Update(
            Some(ROOT),
            json!({ "sessionUpdate": "async_task_state_update", "asyncTaskId": "t1", "state": "completed" }),
        ),
        Step::Update(Some(ROOT), chunk("FOLLOWUP: the build")),
        Step::Wait(Duration::from_secs(10)),
        Step::Update(Some(ROOT), chunk(" finished.")),
        Step::Update(Some(ROOT), cycle_marker()),
        Step::Wait(Duration::from_secs(3600)),
    ];
    let run = Turn {
        session: "ses_background_stop_mid_cycle".to_owned(),
        end_requests: vec![(Duration::from_secs(8), EndRequest::Stop)],
        ..Turn::of("claude-code")
    }
    .run(script)
    .await;
    assert!(run.background_task().is_some());
    assert!(
        run.outlet_says(" finished."),
        "the cycle is heard whole, not cut at the stop"
    );
    assert!(
        run.outlet.iter().any(|event| matches!(event, CodingTurnEvent::CycleSaved { origin, .. } if origin.as_str() == "task-notification")),
        "saved as the harness named it, once it closed"
    );
    assert!(
        run.ended_after >= Duration::from_secs(10) && run.ended_after < Duration::from_secs(13),
        "{:?}",
        run.ended_after
    );
    assert!(matches!(
        run.outlet.last(),
        Some(CodingTurnEvent::BackgroundEnded {
            reason: crate::coding::turn::BackgroundEnd::Stopped
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn codexs_commands_left_running_are_tasks_of_their_open_calls() {
    // Codex not asked for its tasks, as the server runs it: two commands open at the answer, then
    // the build's call ends (exit 0); `sleep 600` runs on until the phase's cap.
    let recorded = Recording::of(CODEX_UNDECLARED);
    let run = Turn {
        root: recorded.root.clone(),
        limits: HarnessRunLimits {
            background_max_secs: 600,
            ..roomy_limits()
        },
        ..Turn::of("codex")
    }
    .run(recorded.script())
    .await;

    // Announced at the answer, whole, and in what the launching reply keeps (the phase's seed is
    // the reply's record).
    let announced: Vec<(String, String, String)> = run
        .turn
        .iter()
        .filter_map(|event| match event {
            CodingTurnEvent::TaskKnown(task) => {
                Some((task.id.clone(), task.name.clone(), task.state.clone()))
            }
            _ => None,
        })
        .collect();
    let running = |id: &str, name: &str| (id.to_owned(), name.to_owned(), "running".to_owned());
    assert_eq!(
        announced,
        [
            running("call_build", "sleep 10; echo BUILD-OK"),
            running("call_quiet", "sleep 600")
        ]
    );
    let kept: Vec<String> = run
        .outlet
        .iter()
        .find_map(|event| match event {
            CodingTurnEvent::Background { seed, .. } => {
                Some(seed.tasks.iter().map(|task| task.id.clone()).collect())
            }
            _ => None,
        })
        .expect("a phase follows");
    assert_eq!(kept, ["call_build", "call_quiet"]);

    // The build's call ended: its task completed; the other still runs when the cap ends the phase.
    let ended: Vec<String> = run
        .outlet
        .iter()
        .filter_map(|event| match event {
            CodingTurnEvent::Task {
                update: nasiko_acp_client::AsyncTaskUpdate::State { id, state, .. },
                ..
            } => Some(format!("{id} {state}")),
            _ => None,
        })
        .collect();
    assert_eq!(ended, ["call_build completed"]);
    assert!(matches!(
        run.outlet.last(),
        Some(CodingTurnEvent::BackgroundEnded {
            reason: crate::coding::turn::BackgroundEnd::TimedOut
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn without_the_harnesss_word_the_phase_ends_once_the_root_has_been_quiet() {
    // The same traffic, read by a harness with no word for an idle root.
    let recorded = Recording::of(CLAUDE_BACKGROUND);
    let run = Run::of(&recorded, "opencode", SessionMode::Auto, roomy_limits()).await;
    assert!(run.outlet_says("FOLLOWUP: the scout has reported."));
    assert!(run.ended_after >= ROOT_QUIET, "{:?}", run.ended_after);
    assert!(run.ended_after < ROOT_QUIET * 3, "{:?}", run.ended_after);
}

#[tokio::test(start_paused = true)]
async fn a_childs_request_in_the_background_is_held_to_the_sessions_mode() {
    let recorded = Recording::of(CLAUDE_BACKGROUND);
    let run = Run::of(&recorded, "claude-code", SessionMode::Plan, roomy_limits()).await;
    let answers = run.permission_answers();
    assert!(!answers.is_empty());
    let last = answers.last().unwrap();
    assert_eq!(
        last["result"]["outcome"]["optionId"], "reject",
        "plan mode runs no command: {last}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_codex_phase_ends_once_its_child_is_idle_and_its_thread_said_idle() {
    let recorded = Recording::of(CODEX_SPAWN_AGENT);
    let run = Run::of(&recorded, "codex", SessionMode::Auto, roomy_limits()).await;
    assert!(run.background_task().is_some());
    // 24 ends it (the child idle); 25, a notice already there, is read before it detaches.
    assert_arrived_in_order(
        &run.outlet_updates(&recorded.root),
        &recorded.updates_after_the_answer(..=25),
    );
    let answers = run.permission_answers();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["result"]["outcome"]["optionId"], "allow_once");
    assert!(run.ended_after < ROOT_QUIET, "{:?}", run.ended_after);
}

#[tokio::test(start_paused = true)]
async fn a_turn_whose_subagents_are_all_idle_at_its_answer_simply_ends() {
    let script = vec![
        Step::Update(Some(ROOT), announce("child", "idle")),
        Step::Answer,
    ];
    let run = Run::scripted(script, roomy_limits()).await;
    assert_eq!(run.background_task(), None);
    assert!(run.outlet.is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_idle_cap_ends_the_phase_without_stopping_its_subagent() {
    let limits = HarnessRunLimits {
        background_idle_secs: 30,
        ..roomy_limits()
    };
    let run = Run::scripted(working_child_then(Vec::new()), limits).await;
    assert!(run.background_task().is_some());
    let took = run.ended_after;
    assert!(
        took >= Duration::from_secs(30) && took < Duration::from_secs(60),
        "{took:?}"
    );
    assert!(run.cancelled().is_empty(), "the subagent goes on working");
}

#[tokio::test(start_paused = true)]
async fn the_phases_own_cap_ends_it_however_busy_its_subagent_is() {
    let limits = HarnessRunLimits {
        background_max_secs: 20,
        background_idle_secs: 20,
        ..roomy_limits()
    };
    let chatter = (0..60)
        .flat_map(|n| {
            [
                Step::Wait(Duration::from_secs(1)),
                Step::Update(Some("child"), chunk(&format!("step {n}"))),
            ]
        })
        .collect();
    let run = Run::scripted(working_child_then(chatter), limits).await;
    let took = run.ended_after;
    assert!(
        took >= Duration::from_secs(20) && took < Duration::from_secs(40),
        "{took:?}"
    );
    assert!(run.cancelled().is_empty(), "the subagent goes on working");
}

#[tokio::test(start_paused = true)]
async fn the_backlog_read_before_the_prompt_keeps_the_agents_own_text_out_of_the_reply() {
    let script = vec![Step::Update(Some(ROOT), chunk("NEW")), Step::Answer];
    let run = Run::after_a_detached_spell(script, ReadTheBacklog::First).await;
    assert_eq!(run.reply(), "NEW");
    assert!(!run.turn_says("LEFTOVER"));
    assert!(
        run.backlog_left_for_the_prompt == Some(false),
        "the read took all of it before the prompt"
    );
    assert_eq!(
        run.directory
            .asker(&SessionId::new("child"))
            .and_then(|a| a.title),
        Some("Scout".to_owned()),
        "a subagent the backlog names is named on its requests"
    );
}

#[tokio::test(start_paused = true)]
async fn what_the_turns_stream_holds_from_before_it_is_never_its_reply() {
    let script = vec![Step::Update(Some(ROOT), chunk("NEW")), Step::Answer];
    let run = Run::after_a_detached_spell(script, ReadTheBacklog::Never).await;
    assert_eq!(run.reply(), "NEW");
    assert!(!run.turn_says("LEFTOVER"));
    assert_eq!(
        run.directory
            .asker(&SessionId::new("child"))
            .and_then(|a| a.title),
        Some("Scout".to_owned()),
        "a held announcement still teaches the directory"
    );
}

/// Every one of `recorded` is in `got`, in order. Anything else in `got` is a call update the
/// client adds when a permission request names files its call did not (`nasiko_acp_client`).
fn assert_arrived_in_order(
    got: &[(Option<String>, String)],
    recorded: &[(Option<String>, String)],
) {
    let mut expected = recorded.iter().peekable();
    for update in got {
        if expected.peek() == Some(&update) {
            expected.next();
        } else {
            assert_eq!(
                update.1, "tool_call_update",
                "unexpected {update:?} in {got:?}"
            );
        }
    }
    let missing: Vec<_> = expected.collect();
    assert!(missing.is_empty(), "never arrived: {missing:?} in {got:?}");
}

#[tokio::test(start_paused = true)]
async fn with_two_subagents_the_phase_waits_for_the_cycle_the_last_ones_end_starts() {
    let script = vec![
        Step::Update(Some(ROOT), announce("a", "running")),
        Step::Update(Some(ROOT), announce("b", "running")),
        Step::Answer,
        // The first ends; Claude's cycle reporting it opens, and the second ends meanwhile.
        Step::Update(Some(ROOT), work_state("a", "idle")),
        Step::Update(Some(ROOT), chunk("FOLLOWUP: a has reported.")),
        Step::Update(Some(ROOT), work_state("b", "idle")),
        Step::Update(Some(ROOT), cycle_marker()),
        // The second's own cycle comes a while later.
        Step::Wait(Duration::from_secs(30)),
        Step::Update(Some(ROOT), chunk("FOLLOWUP: b has reported.")),
        Step::Update(Some(ROOT), cycle_marker()),
    ];
    let run = Run::scripted(script, roomy_limits()).await;
    assert!(
        run.outlet_says("FOLLOWUP: b has reported."),
        "the phase waited for it"
    );
    assert!(
        run.ended_after >= Duration::from_secs(30) && run.ended_after < CYCLE_SAFETY_NET,
        "{:?}",
        run.ended_after
    );
}

#[tokio::test(start_paused = true)]
async fn a_root_that_asks_a_person_during_its_cycle_is_not_taken_for_idle() {
    // A harness with no word for its idleness, so only silence could end the phase early.
    let script = vec![
        Step::Update(Some(ROOT), announce("child", "running")),
        Step::Answer,
        Step::Update(Some(ROOT), work_state("child", "idle")),
        Step::Update(Some(ROOT), chunk("Checking what the child changed.")),
        Step::Update(Some(ROOT), root_call("t1", "pending")),
        Step::Ask(permission_request(ROOT, "t1")),
        Step::Update(Some(ROOT), root_call_done("t1")),
        Step::Update(Some(ROOT), chunk("All good.")),
    ];
    let run = Turn {
        person_answers_after: Some(Duration::from_secs(60)),
        ..Turn::of("opencode")
    }
    .run(script)
    .await;
    assert!(run.outlet_says("All good."), "the phase outlasted the wait");
    assert!(
        run.ended_after >= Duration::from_secs(60),
        "{:?}",
        run.ended_after
    );
    let answers = run.permission_answers();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["result"]["outcome"]["optionId"], "allow-once");
}

#[tokio::test(start_paused = true)]
async fn the_idle_cap_does_not_count_while_a_person_is_asked() {
    let script = vec![
        Step::Update(Some(ROOT), announce("child", "running")),
        Step::Answer,
        Step::Update(Some("child"), root_call("c1", "pending")),
        Step::Update(Some(ROOT), work_state("child", "requires_action")),
        Step::Ask(permission_request("child", "c1")),
        Step::Update(Some(ROOT), work_state("child", "running")),
        Step::Update(Some("child"), root_call_done("c1")),
        Step::Update(Some(ROOT), work_state("child", "idle")),
    ];
    let run = Turn {
        limits: HarnessRunLimits {
            background_idle_secs: 30,
            ..roomy_limits()
        },
        person_answers_after: Some(Duration::from_secs(90)),
        ..Turn::of("opencode")
    }
    .run(script)
    .await;
    assert!(
        run.ended_after >= Duration::from_secs(90),
        "a 30 s idle cap would have ended it while the person read the card: {:?}",
        run.ended_after
    );
    assert_eq!(
        run.permission_answers().len(),
        1,
        "and the answer reached the child"
    );
}

#[tokio::test(start_paused = true)]
async fn a_subagent_an_earlier_turn_left_at_work_keeps_the_new_turn_in_the_background() {
    let script = vec![
        Step::Update(Some(ROOT), chunk("On it.")),
        Step::Answer,
        Step::Update(Some("old"), chunk("still going")),
        Step::Update(Some(ROOT), work_state("old", "idle")),
        Step::Update(Some(ROOT), chunk("FOLLOWUP: the old scout has reported.")),
        Step::Update(Some(ROOT), cycle_marker()),
    ];
    let run = Turn {
        carried: Some(vec![json!({
            "id": "old", "title": "Old scout", "state": "running",
            "started_at": "2026-12-09T20:00:00Z", "tool_call_count": 0, "tool_calls": []
        })]),
        ..Turn::of("claude-code")
    }
    .run(script)
    .await;
    assert!(
        run.background_task().is_some(),
        "the carried subagent counts as work"
    );
    assert_eq!(run.reply(), "On it.");
    assert!(
        run.outlet_says("still going"),
        "its traffic was adopted, not dropped"
    );
    assert!(run.ended_after < ROOT_QUIET, "{:?}", run.ended_after);
    assert_eq!(
        run.directory
            .asker(&SessionId::new("old"))
            .and_then(|asker| asker.title)
            .as_deref(),
        Some("Old scout"),
        "its requests name it"
    );
}

#[tokio::test(start_paused = true)]
async fn a_cancel_of_the_turn_that_lands_as_it_hands_over_stops_its_subagents() {
    let script = vec![
        Step::Update(Some(ROOT), announce("child", "running")),
        Step::Answer,
        // The agent winds the child down in answer to the cancel, a while after it.
        Step::Wait(Duration::from_secs(30)),
        Step::Update(Some(ROOT), work_state("child", "idle")),
        Step::Update(Some(ROOT), cycle_marker()),
    ];
    let run = Turn {
        turn_cancelled: true,
        ..Turn::of("claude-code")
    }
    .run(script)
    .await;
    assert!(run.background_task().is_some());
    assert_eq!(
        run.cancelled(),
        [&json!("child")],
        "the child was told to stop"
    );
}

/// A new message takes the session over: the phase leaves at once, its subagent left at work and
/// the permission request it waits on unanswered, for the next connection to be handed.
#[tokio::test(start_paused = true)]
async fn a_phase_asked_to_hand_over_leaves_at_once_answering_nothing_and_stopping_no_one() {
    let script = vec![
        Step::Update(Some(ROOT), announce("child", "running")),
        Step::Answer,
        Step::Update(Some("child"), root_call("c1", "pending")),
        Step::AskAndGo(permission_request("child", "c1")),
        Step::Wait(Duration::from_secs(3600)),
    ];
    let run = Turn {
        session: "ses_background_yield".to_owned(),
        person_answers_after: Some(Duration::from_secs(2 * 3600)),
        end_requests: vec![(Duration::from_secs(10), EndRequest::Yield)],
        ..Turn::of("claude-code")
    }
    .run(script)
    .await;
    assert!(run.background_task().is_some());
    assert!(
        run.ended_after >= Duration::from_secs(10) && run.ended_after < Duration::from_secs(11),
        "{:?}",
        run.ended_after
    );
    assert!(run.cancelled().is_empty(), "the subagent goes on working");
    assert!(
        run.permission_answers().is_empty(),
        "the waiting request is left for the next connection: {:?}",
        run.heard
    );
}

/// A suspend or a delete preempts the phase: its subagents are told to stop, and it leaves once
/// they are idle, without waiting for the root.
#[tokio::test(start_paused = true)]
async fn a_preempted_phase_stops_its_subagents_and_leaves_once_they_are_idle() {
    let script = vec![
        Step::Update(Some(ROOT), announce("child", "running")),
        Step::Answer,
        Step::Wait(Duration::from_secs(12)),
        Step::Update(Some(ROOT), work_state("child", "idle")),
        Step::Wait(Duration::from_secs(3600)),
    ];
    let run = Turn {
        session: "ses_background_preempt".to_owned(),
        end_requests: vec![(Duration::from_secs(10), EndRequest::Preempt)],
        ..Turn::of("claude-code")
    }
    .run(script)
    .await;
    assert_eq!(run.cancelled(), [&json!("child")]);
    assert!(
        run.ended_after >= Duration::from_secs(12) && run.ended_after < Duration::from_secs(13),
        "left once the child was idle, not after the root's cycle: {:?}",
        run.ended_after
    );
}

/// A preempted phase whose agent never winds its subagents down leaves after its grace anyway: the
/// suspend or the delete is waiting.
#[tokio::test(start_paused = true)]
async fn a_preempted_phase_leaves_after_its_grace_whatever_the_agent_does() {
    let run = Turn {
        session: "ses_background_preempt_grace".to_owned(),
        end_requests: vec![(Duration::from_secs(10), EndRequest::Preempt)],
        ..Turn::of("claude-code")
    }
    .run(working_child_then(vec![Step::Wait(Duration::from_secs(
        3600,
    ))]))
    .await;
    assert_eq!(run.cancelled(), [&json!("child")]);
    assert!(
        run.ended_after >= Duration::from_secs(15) && run.ended_after < Duration::from_secs(16),
        "{:?}",
        run.ended_after
    );
}

/// A message that arrives while the agent runs a cycle of its own lets the cycle close first, so
/// none of it lands in the new turn's reply.
#[tokio::test(start_paused = true)]
async fn a_phase_asked_to_hand_over_mid_cycle_lets_the_cycle_close_first() {
    let script = vec![
        Step::Update(Some(ROOT), announce("child", "running")),
        Step::Answer,
        Step::Wait(Duration::from_secs(8)),
        Step::Update(Some(ROOT), chunk("CYCLE: checking on the child.")),
        Step::Wait(Duration::from_secs(4)),
        Step::Update(Some(ROOT), cycle_marker()),
        Step::Wait(Duration::from_secs(3600)),
    ];
    let run = Turn {
        session: "ses_background_yield_cycle".to_owned(),
        end_requests: vec![(Duration::from_secs(10), EndRequest::Yield)],
        ..Turn::of("claude-code")
    }
    .run(script)
    .await;
    assert!(
        run.ended_after >= Duration::from_secs(12) && run.ended_after < Duration::from_secs(13),
        "left once the cycle closed: {:?}",
        run.ended_after
    );
    assert!(run.outlet_says("CYCLE: checking on the child."));
    assert!(run.cancelled().is_empty(), "the subagent goes on working");
}

/// A cycle that never closes does not hold the message up past the phase's grace.
#[tokio::test(start_paused = true)]
async fn a_cycle_that_never_closes_holds_a_hand_over_up_no_longer_than_its_grace() {
    let script = vec![
        Step::Update(Some(ROOT), announce("child", "running")),
        Step::Answer,
        Step::Wait(Duration::from_secs(8)),
        Step::Update(Some(ROOT), chunk("CYCLE: thinking for ever.")),
        Step::Wait(Duration::from_secs(3600)),
    ];
    let run = Turn {
        session: "ses_background_yield_grace".to_owned(),
        end_requests: vec![(Duration::from_secs(10), EndRequest::Yield)],
        ..Turn::of("claude-code")
    }
    .run(script)
    .await;
    assert!(
        run.ended_after >= Duration::from_secs(15) && run.ended_after < Duration::from_secs(16),
        "{:?}",
        run.ended_after
    );
}

/// A replica that stops lets its phase go at once, for another replica to take it up again: its
/// subagent left at work, the request it waits on unanswered (the shim hands it to the next
/// connection), no end recorded, and its stream ended with no terminal frame.
#[tokio::test(start_paused = true)]
async fn a_phase_whose_replica_stops_lets_go_at_once_and_ends_nothing() {
    let script = vec![
        Step::Update(Some(ROOT), announce("child", "running")),
        Step::Answer,
        Step::Update(Some("child"), root_call("c1", "pending")),
        Step::AskAndGo(permission_request("child", "c1")),
        Step::Wait(Duration::from_secs(3600)),
    ];
    let run = Turn {
        session: "ses_background_release".to_owned(),
        person_answers_after: Some(Duration::from_secs(2 * 3600)),
        stops_after: Some(Duration::from_secs(10)),
        ..Turn::of("claude-code")
    }
    .run(script)
    .await;
    assert!(run.background_task().is_some());
    assert!(
        run.ended_after >= Duration::from_secs(10) && run.ended_after < Duration::from_secs(11),
        "{:?}",
        run.ended_after
    );
    assert!(run.cancelled().is_empty(), "the subagent goes on working");
    assert!(
        run.permission_answers().is_empty(),
        "the waiting request is left for the next connection: {:?}",
        run.heard
    );
    assert!(
        matches!(run.outlet.last(), Some(CodingTurnEvent::BackgroundReleased)),
        "its stream ends with no terminal frame"
    );
    assert!(
        !run.outlet
            .iter()
            .any(|event| matches!(event, CodingTurnEvent::BackgroundEnded { .. })),
        "nothing ended"
    );
}

/// A replica already stopping when a turn hands over lets the phase go before it listens.
#[tokio::test(start_paused = true)]
async fn a_phase_that_begins_as_its_replica_stops_lets_go_at_once() {
    let run = Turn {
        session: "ses_background_release_early".to_owned(),
        stops_after: Some(Duration::ZERO),
        ..Turn::of("claude-code")
    }
    .run(working_child_then(vec![Step::Wait(Duration::from_secs(
        3600,
    ))]))
    .await;
    assert!(run.background_task().is_some());
    // Its first beat (on a database that never answers, given up after one heartbeat) is all it
    // does before it lets go.
    assert!(
        run.ended_after < Duration::from_secs(5),
        "{:?}",
        run.ended_after
    );
    assert!(matches!(
        run.outlet.last(),
        Some(CodingTurnEvent::BackgroundReleased)
    ));
}

/// A suspend and a message at once: the preempt is the stronger and is not lost behind the yield,
/// whichever was asked first.
#[tokio::test(start_paused = true)]
async fn a_preempt_and_a_yield_together_preempt() {
    let run = Turn {
        session: "ses_background_preempt_and_yield".to_owned(),
        end_requests: vec![
            (Duration::from_secs(10), EndRequest::Yield),
            (Duration::from_secs(10), EndRequest::Preempt),
        ],
        ..Turn::of("claude-code")
    }
    .run(working_child_then(vec![Step::Wait(Duration::from_secs(
        3600,
    ))]))
    .await;
    assert_eq!(run.cancelled(), [&json!("child")], "the child was stopped");
    assert!(
        run.ended_after >= Duration::from_secs(10) && run.ended_after < Duration::from_secs(16),
        "{:?}",
        run.ended_after
    );
}

/// Caps far beyond anything here, so only the harness's word ends a phase.
fn roomy_limits() -> HarnessRunLimits {
    HarnessRunLimits {
        turn_timeout_secs: 3600,
        background_max_secs: 3600,
        background_idle_secs: 3600,
    }
}

/// A turn that announces a working subagent, answers, and then does `then`.
fn working_child_then(then: Vec<Step>) -> Vec<Step> {
    let mut script = vec![
        Step::Update(Some(ROOT), announce("child", "running")),
        Step::Answer,
    ];
    script.extend(then);
    script
}

fn announce(child: &str, state: &str) -> Value {
    json!({
        "sessionUpdate": "subagent_update", "sessionId": child, "title": "Scout",
        "state": { "state": state }
    })
}

/// A subagent's work state, as its parent reports it.
fn work_state(child: &str, state: &str) -> Value {
    json!({ "sessionUpdate": "subagent_update", "sessionId": child, "state": { "state": state } })
}

/// The usage report that closes a Claude Code cycle of its own.
fn cycle_marker() -> Value {
    json!({
        "sessionUpdate": "usage_update", "used": 1, "size": 2,
        "_meta": { "_claude/origin": { "kind": "task-notification" } }
    })
}

fn root_call(id: &str, status: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call", "toolCallId": id, "title": "cargo test",
        "kind": "execute", "status": status
    })
}

fn root_call_done(id: &str) -> Value {
    json!({ "sessionUpdate": "tool_call_update", "toolCallId": id, "status": "completed" })
}

/// A permission request of `session` for its call `call`.
fn permission_request(session: &str, call: &str) -> Value {
    json!({
        "sessionId": session,
        "toolCall": { "toolCallId": call, "title": "cargo test", "kind": "execute" },
        "options": [
            { "optionId": "allow-once", "name": "Yes", "kind": "allow_once" },
            { "optionId": "reject", "name": "No", "kind": "reject_once" }
        ]
    })
}

fn chunk(text: &str) -> Value {
    json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } })
}

/// An adapter's recorded traffic.
struct Recording {
    root: String,
    frames: Vec<Value>,
}

impl Recording {
    fn of(fixture: &str) -> Self {
        let fixture: Value = serde_json::from_str(fixture).expect("the fixture is JSON");
        Self {
            root: fixture["root_session_id"].as_str().unwrap().to_owned(),
            frames: fixture["frames"].as_array().unwrap().clone(),
        }
    }

    /// The fake agent's script: the recording as it was sent.
    fn script(&self) -> Vec<Step> {
        self.frames
            .iter()
            .map(|frame| {
                if let Some(update) = frame.get("update") {
                    let session = frame["session_id"].as_str().map(str::to_owned);
                    Step::OwnedUpdate(session, update.clone())
                } else if let Some(request) = frame.get("permission_request") {
                    Step::Ask(request.clone())
                } else {
                    Step::Answer
                }
            })
            .collect()
    }

    /// `(session, sessionUpdate)` of each update recorded after the prompt's answer, up to the
    /// frame `upto` (inclusive); `None` for the root.
    fn updates_after_the_answer(
        &self,
        upto: std::ops::RangeToInclusive<usize>,
    ) -> Vec<(Option<String>, String)> {
        let answered = self
            .frames
            .iter()
            .position(|f| f.get("turn_end").is_some())
            .unwrap();
        self.frames
            .iter()
            .enumerate()
            .filter(|(at, _)| *at > answered && upto.contains(at))
            .filter_map(|(_, frame)| {
                let kind = frame["update"]["sessionUpdate"].as_str()?.to_owned();
                let session = frame["session_id"].as_str().unwrap();
                Some(((session != self.root).then(|| session.to_owned()), kind))
            })
            .collect()
    }
}

/// One thing the fake agent does.
enum Step {
    /// Send this update on this session (`None`: the root, when the script has no recording).
    Update(Option<&'static str>, Value),
    /// The same, owned, for a recording.
    OwnedUpdate(Option<String>, Value),
    /// Ask for a permission and wait for the answer.
    Ask(Value),
    /// Ask for a permission and go on without waiting for the answer.
    AskAndGo(Value),
    /// Answer the prompt (`end_turn`).
    Answer,
    Wait(Duration),
}

/// How a test's turn treats what waited for its connection.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadTheBacklog {
    /// Read it before the prompt (`drain_backlog`), as a harness turn does.
    First,
    /// Leave it to the turn's own stream.
    Never,
}

/// What one turn and the phase after it sent and heard.
struct Run {
    /// The events of the turn's own stream.
    turn: Vec<CodingTurnEvent>,
    /// What went to the background phase's outlet.
    outlet: Vec<CodingTurnEvent>,
    /// Everything the client sent the agent after the prompt.
    heard: Vec<Value>,
    directory: TurnSubagents,
    /// Whether anything was still waiting after the backlog read, before the prompt.
    backlog_left_for_the_prompt: Option<bool>,
    /// How long after the run began the turn and its phase had ended (the paused clock's time).
    ended_after: Duration,
}

impl Run {
    /// Replay `recording` as a turn of `harness`, held to `mode`.
    async fn of(
        recording: &Recording,
        harness: &str,
        mode: SessionMode,
        limits: HarnessRunLimits,
    ) -> Self {
        Turn {
            root: recording.root.clone(),
            mode,
            limits,
            ..Turn::of(harness)
        }
        .run(recording.script())
        .await
    }

    /// A Claude Code turn on [`ROOT`] that runs `script`.
    async fn scripted(script: Vec<Step>, limits: HarnessRunLimits) -> Self {
        Turn {
            limits,
            ..Turn::of("claude-code")
        }
        .run(script)
        .await
    }

    /// A turn on a connection the agent sent its own text and a subagent's news to before the
    /// prompt, as the shim hands a new connection what it kept while none was attached.
    async fn after_a_detached_spell(script: Vec<Step>, backlog: ReadTheBacklog) -> Self {
        Turn {
            before: vec![
                Step::Update(Some(ROOT), announce("child", "idle")),
                Step::Update(Some(ROOT), chunk("LEFTOVER")),
            ],
            backlog,
            ..Turn::of("claude-code")
        }
        .run(script)
        .await
    }

    fn background_task(&self) -> Option<String> {
        self.turn.iter().find_map(|event| match event {
            CodingTurnEvent::Background { task_id, .. } => Some(task_id.clone()),
            _ => None,
        })
    }

    /// The reply's text: the root's message chunks on the turn's stream.
    fn reply(&self) -> String {
        self.turn.iter().filter_map(root_text).collect()
    }

    fn turn_says(&self, text: &str) -> bool {
        self.turn.iter().any(|event| says(event, text))
    }

    fn outlet_says(&self, text: &str) -> bool {
        self.outlet.iter().any(|event| says(event, text))
    }

    /// `(session, sessionUpdate)` of each update the outlet got; `None` for the root.
    fn outlet_updates(&self, root: &str) -> Vec<(Option<String>, String)> {
        let kind = |update: &SessionUpdate| {
            serde_json::to_value(update).unwrap()["sessionUpdate"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        self.outlet
            .iter()
            .filter_map(|event| match event {
                CodingTurnEvent::Turn(TurnEvent::Update(update))
                | CodingTurnEvent::CycleOpened { update, .. } => Some((None, kind(update))),
                CodingTurnEvent::Subagent { session_id, update } => Some((
                    (session_id != root).then(|| session_id.clone()),
                    kind(update),
                )),
                _ => None,
            })
            .collect()
    }

    /// The client's answers to the agent's permission requests.
    fn permission_answers(&self) -> Vec<&Value> {
        self.heard
            .iter()
            .filter(|message| message.get("result").is_some() || message.get("error").is_some())
            .collect()
    }

    /// The sessions the client sent `session/cancel` for.
    fn cancelled(&self) -> Vec<&Value> {
        self.heard
            .iter()
            .filter(|message| message["method"] == "session/cancel")
            .map(|message| &message["params"]["sessionId"])
            .collect()
    }
}

fn root_text(event: &CodingTurnEvent) -> Option<String> {
    match event {
        CodingTurnEvent::Turn(TurnEvent::Update(update)) => crate::coding::sse::agent_text(update),
        _ => None,
    }
}

fn says(event: &CodingTurnEvent, text: &str) -> bool {
    let update = match event {
        CodingTurnEvent::Turn(TurnEvent::Update(update))
        | CodingTurnEvent::CycleOpened { update, .. } => update,
        CodingTurnEvent::Subagent { update, .. } => update,
        _ => return false,
    };
    serde_json::to_string(update.as_ref())
        .unwrap()
        .contains(text)
}

/// One turn to run.
struct Turn {
    root: String,
    /// The session the turn's lease and its phase's registration name.
    session: String,
    harness: String,
    mode: SessionMode,
    limits: HarnessRunLimits,
    /// What the agent sends before the prompt.
    before: Vec<Step>,
    backlog: ReadTheBacklog,
    /// When set, every permission request is put to a person, who says yes this long after it
    /// is asked (instead of the session's mode answering it).
    person_answers_after: Option<Duration>,
    /// Subagents an earlier turn launched, as its reply stored them, adopted before the prompt.
    carried: Option<Vec<Value>>,
    /// Whether `tasks/cancel` fired the turn's token as the turn handed over.
    turn_cancelled: bool,
    /// Requests the phase is sent, each this long after the run began.
    end_requests: Vec<(Duration, EndRequest)>,
    /// When the replica stops (`ShutdownSignal`), this long after the run began.
    stops_after: Option<Duration>,
    /// Whether the connection asks for background tasks: the server's choice for the harness,
    /// unless a recording made with them asked for is replayed as it was made.
    async_tasks: Option<bool>,
}

impl Turn {
    /// A turn of `harness` on [`ROOT`] in `auto`, with roomy caps.
    fn of(harness: &str) -> Self {
        Self {
            root: ROOT.to_owned(),
            session: "ses_background".to_owned(),
            harness: harness.to_owned(),
            mode: SessionMode::Auto,
            limits: roomy_limits(),
            before: Vec::new(),
            backlog: ReadTheBacklog::Never,
            person_answers_after: None,
            carried: None,
            turn_cancelled: false,
            end_requests: Vec::new(),
            stops_after: None,
            async_tasks: None,
        }
    }

    /// The permission policy of the turn's connection, and the questions it records.
    fn policy(
        &self,
        out_tx: &mpsc::UnboundedSender<CodingTurnEvent>,
        directory: &TurnSubagents,
        questions: &TurnQuestions,
    ) -> PermissionPolicy {
        let Some(after) = self.person_answers_after else {
            let gate = ModeGate::new(self.mode, WorkspaceRoots::default())
                .with_notices(out_tx.clone())
                .with_subagents(directory.clone());
            return PermissionPolicy::Delegate(Arc::new(gate));
        };
        let store = Arc::new(MemoryHitlStore::default());
        let person = HitlPermissionDelegate::new(
            store.clone(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            "ses_background".to_owned(),
            Some(out_tx.clone()),
        )
        .with_questions(questions.clone())
        .with_subagents(directory.clone());
        tokio::spawn(async move {
            // Answer whatever is asked, each time a question has waited `after`.
            loop {
                tokio::time::sleep(after).await;
                store.approve_all_pending();
            }
        });
        PermissionPolicy::Delegate(Arc::new(person))
    }
}

impl Turn {
    async fn run(mut self, script: Vec<Step>) -> Run {
        let began = Instant::now();
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (sink, mut outlet_rx) = mpsc::unbounded_channel();
        let mut turn_rx = split_at_terminal(out_rx, BackgroundOutlet::to(sink));
        let directory = TurnSubagents::default();
        let questions = TurnQuestions::default();
        let permission_policy = self.policy(&out_tx, &directory, &questions);
        let (transport, peer) = Channel::duplex();
        let asks_for_tasks = self
            .async_tasks
            .unwrap_or_else(|| crate::coding::client_methods::reports_async_tasks(&self.harness));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let agent = tokio::spawn(fake_agent(
            peer,
            self.root.clone(),
            Steps {
                before: std::mem::take(&mut self.before),
                after_prompt: script,
            },
            heard.clone(),
        ));
        let conn = AcpConnection::connect(
            transport,
            AcpConnectConfig {
                permission_policy,
                subagents: true,
                async_tasks: asks_for_tasks,
                ..Default::default()
            },
        )
        .await
        .expect("connect");
        let root = conn
            .new_session(nasiko_acp_client::NewSessionParams::new("/workspace"))
            .await
            .expect("session/new")
            .id;
        directory.set_root(&root);
        let carried = self
            .carried
            .and_then(super::CarriedSubagents::of_stored)
            .inspect(|carried| {
                conn.adopt_subagents(&root, carried.may_still_run());
                carried.introduce(&directory);
            });
        let lease = TurnLease {
            session_id: self.session.clone(),
            owner: "test-replica".to_owned(),
            fence: 1,
        };
        for (after, request) in std::mem::take(&mut self.end_requests) {
            let session = self.session.clone();
            tokio::spawn(async move {
                tokio::time::sleep_until(began + after).await;
                assert!(
                    super::request_end(&session, request),
                    "the phase runs when it is asked"
                );
            });
        }
        let shutdown = crate::shutdown::ShutdownSignal::new();
        if let Some(after) = self.stops_after {
            let stopping = shutdown.clone();
            tokio::spawn(async move {
                tokio::time::sleep_until(began + after).await;
                stopping.stop();
            });
        }
        let db = unreachable_db();
        let mut backlog_left_for_the_prompt = None;
        if self.backlog == ReadTheBacklog::First {
            drain_backlog(Backlog {
                db: &db,
                conn: &conn,
                root: &root,
                lease: &lease,
                rule: RootRule::for_harness(&self.harness),
                carried: None,
                directory: &directory,
                out_tx: None,
            })
            .await;
            let mut look = conn.listen(root.clone()).expect("listen");
            backlog_left_for_the_prompt = Some(look.recv().now_or_never().is_some());
        }
        let turn = conn.prompt(root.clone(), "go").expect("prompt");
        let driver = DriveTurn {
            conn,
            turn,
            out_tx,
            db,
            lease,
            lease_secs: 60,
            heartbeat_secs: 1,
            telemetry: None,
            session_token_id: None,
            cancel_session: root,
            turn_timeout: Duration::from_secs(self.limits.turn_timeout_secs),
            turn_id: "turn-background".to_owned(),
            cancel: None,
            keep_alive: None,
            shim_restart: None,
            questions,
            terminals: None,
            rejections: Vec::new(),
            subagents: directory.clone(),
            background: Some(BackgroundEntry {
                carried,
                turn_cancel: self.turn_cancelled.then(|| {
                    let fired = tokio_util::sync::CancellationToken::new();
                    fired.cancel();
                    fired
                }),
                shutdown: Some(shutdown),
                ..BackgroundEntry::for_harness(&self.limits, &self.harness)
                    .asked_for_tasks(asks_for_tasks)
            }),
            requests: None,
        };
        tokio::time::timeout(TEST_TIMEOUT, driver.run())
            .await
            .expect("the turn and its phase ended");
        let ended_after = began.elapsed();
        tokio::time::timeout(TEST_TIMEOUT, agent)
            .await
            .expect("the agent saw the connection close")
            .expect("the agent task panicked");
        let heard = heard.lock().unwrap_or_else(PoisonError::into_inner).clone();
        // What was sent last is still on its way through the split (`split_at_terminal`): a sleep
        // on the paused clock returns once every task is idle.
        tokio::time::sleep(Duration::from_millis(1)).await;
        Run {
            turn: drain(&mut turn_rx),
            outlet: drain(&mut outlet_rx),
            heard,
            directory,
            backlog_left_for_the_prompt,
            ended_after,
        }
    }
}

fn drain(events: &mut mpsc::UnboundedReceiver<CodingTurnEvent>) -> Vec<CodingTurnEvent> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

/// The fake agent's script: before the prompt, and from it on.
struct Steps {
    before: Vec<Step>,
    after_prompt: Vec<Step>,
}

/// The fake agent: open a session on `root`, do `before`, take the prompt, do the rest, then
/// note what the client sends until it closes the connection.
async fn fake_agent(mut peer: Channel, root: String, steps: Steps, heard: Arc<Mutex<Vec<Value>>>) {
    let initialize = expect_request(&mut peer, "initialize").await;
    respond(
        &peer,
        initialize,
        serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
    );
    let new_session = expect_request(&mut peer, "session/new").await;
    for step in steps.before {
        play(&mut peer, &root, step, &heard).await;
    }
    respond(
        &peer,
        new_session,
        serde_json::to_value(NewSessionResponse::new(SessionId::new(root.as_str()))).unwrap(),
    );
    let prompt = expect_request(&mut peer, "session/prompt").await;
    for step in steps.after_prompt {
        match step {
            Step::Answer => respond(&peer, prompt.clone(), json!({ "stopReason": "end_turn" })),
            other => play(&mut peer, &root, other, &heard).await,
        }
    }
    while let Some(message) = next_message(&mut peer).await {
        note(&heard, message);
    }
}

/// Do one step of the script.
async fn play(peer: &mut Channel, root: &str, step: Step, heard: &Arc<Mutex<Vec<Value>>>) {
    static NEXT_REQUEST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1000);
    match step {
        Step::Update(session, update) => notify(peer, session.unwrap_or(root), update),
        Step::OwnedUpdate(session, update) => {
            notify(peer, session.as_deref().unwrap_or(root), update);
        }
        Step::Ask(request) => {
            let id = NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            ask(peer, request, id);
            loop {
                let message = next_message(peer).await.expect("the request is answered");
                let answered = message.get("id") == Some(&json!(id));
                note(heard, message);
                if answered {
                    break;
                }
            }
        }
        Step::AskAndGo(request) => {
            let id = NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            ask(peer, request, id);
        }
        Step::Wait(pause) => tokio::time::sleep(pause).await,
        Step::Answer => {}
    }
}

/// Send the permission request `request` as request `id`.
fn ask(peer: &Channel, request: Value, id: i64) {
    let request = RawJsonRpcMessage::request(
        "session/request_permission".to_owned(),
        request,
        RawJsonRpcId::Number(id),
    )
    .expect("a valid request");
    peer.tx
        .unbounded_send(TransportFrame::Single(request))
        .expect("the client takes the request");
}

fn notify(peer: &Channel, session: &str, update: Value) {
    let notification = RawJsonRpcMessage::notification(
        "session/update".to_owned(),
        json!({ "sessionId": session, "update": update }),
    )
    .expect("a valid notification");
    // A script may go on after the client closed the connection: what it sends then is lost.
    let _ = peer.tx.unbounded_send(TransportFrame::Single(notification));
}

fn note(heard: &Arc<Mutex<Vec<Value>>>, message: Value) {
    heard
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(message);
}

/// The client's next message as JSON; `None` once the connection is closed.
async fn next_message(peer: &mut Channel) -> Option<Value> {
    loop {
        match peer.rx.next().await? {
            TransportFrame::Single(message) => {
                return Some(serde_json::to_value(&message).unwrap());
            }
            _ => continue,
        }
    }
}

/// Expect the client's next message to be a request for `method`; return its id.
async fn expect_request(peer: &mut Channel, method: &str) -> RawJsonRpcId {
    match peer.rx.next().await {
        Some(TransportFrame::Single(RawJsonRpcMessage::Request(request))) => {
            assert_eq!(request.method.to_string(), method);
            request.id.clone()
        }
        _ => panic!("expected a {method} request"),
    }
}

fn respond(peer: &Channel, id: RawJsonRpcId, result: Value) {
    peer.tx
        .unbounded_send(TransportFrame::Single(RawJsonRpcMessage::response(
            id,
            Ok(result),
        )))
        .expect("the client takes the response");
}

/// A pool that is never connected: the driver's bookkeeping writes fail fast and are logged.
fn unreachable_db() -> sqlx::PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(100))
        .connect_lazy("postgres://127.0.0.1:1/does-not-exist")
        .expect("a lazy pool is built without connecting")
}

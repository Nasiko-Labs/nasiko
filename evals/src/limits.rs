//! What a run report cannot tell its reader, said from the facts of the run.
//!
//! A report that ends on its numbers invites more trust than a small run has earned. This
//! module turns what is known about a run (how many tasks, where they come from, how much of
//! it could be read) into a short list of plain limits. A limit is listed only when it is true
//! for this run, and the list is kept to [`MOST_LIMITS`] lines so that it is read.

use crate::report::{SMALL_SAMPLE_TASKS, counted};

/// Most lines in the list. The lines come in a fixed order, the facts of this run first.
pub const MOST_LIMITS: usize = 8;

/// What is known about a run when its report is written.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunFacts {
    /// Tasks with at least one attempt, and attempts in all.
    pub tasks: u32,
    pub attempts: u32,
    /// Attempts per task the run was asked for.
    pub attempts_per_task: u32,
    /// The repositories the attempted tasks come from, each once. Empty when the dataset
    /// could not be read.
    pub repositories: Vec<String>,
    /// How many of the attempted tasks were built from commit history.
    pub commit_history_tasks: u32,
    /// Attempts whose session could not be read, so nothing is known of how they worked.
    pub attempts_without_session: u32,
}

/// The limits that hold for this run, at most [`MOST_LIMITS`], each one or two short
/// sentences.
pub fn of_run(facts: &RunFacts) -> Vec<String> {
    [
        Some(sample_size(facts)),
        Some(where_the_tasks_come_from(facts)),
        commit_history(facts),
        seen_in_training(facts),
        unread_attempts(facts),
        single_attempts(facts),
        Some(
            "The how-it-worked figures are signals read from the agent's own record. They have not yet been checked against a real run's export."
                .to_string(),
        ),
        Some(
            "It says nothing about work that never became a task: work without tests, or spread over many commits."
                .to_string(),
        ),
        Some(
            "A pass means the hidden tests passed. It does not mean a reviewer would accept the change."
                .to_string(),
        ),
    ]
    .into_iter()
    .flatten()
    .take(MOST_LIMITS)
    .collect()
}

fn sample_size(facts: &RunFacts) -> String {
    let rests_on = format!(
        "It rests on {} and {}.",
        counted(facts.tasks, "task"),
        counted(facts.attempts, "attempt")
    );
    if facts.tasks < SMALL_SAMPLE_TASKS {
        format!("{rests_on} That is few, so every range in it is wide.")
    } else {
        rests_on
    }
}

fn where_the_tasks_come_from(facts: &RunFacts) -> String {
    match facts.repositories.as_slice() {
        [] => "The dataset could not be read, so it does not know where the tasks come from."
            .to_string(),
        [one] => format!(
            "Every task comes from one repository ({one}). Another code base can give other results."
        ),
        several => format!(
            "The tasks come from {} repositories. Other code bases can still give other results.",
            several.len()
        ),
    }
}

fn commit_history(facts: &RunFacts) -> Option<String> {
    let from_history = facts.commit_history_tasks;
    (from_history > 0).then(|| {
        let which = if from_history >= facts.tasks {
            "Every task comes".to_string()
        } else {
            format!("{from_history} of {} tasks come", facts.tasks)
        };
        format!(
            "{which} from commit history. Such a task has no original request and no original cost."
        )
    })
}

fn seen_in_training(facts: &RunFacts) -> Option<String> {
    (facts.commit_history_tasks > 0).then(|| {
        "If the repository is public, a model may have seen the real fix in training. Compare the models with each other."
            .to_string()
    })
}

fn unread_attempts(facts: &RunFacts) -> Option<String> {
    let unread = facts.attempts_without_session;
    (unread > 0).then(|| {
        format!(
            "{unread} of {} left no session this report could read. How they worked is not known.",
            counted(facts.attempts, "attempt")
        )
    })
}

fn single_attempts(facts: &RunFacts) -> Option<String> {
    (facts.attempts_per_task <= 1)
        .then(|| "Each task was tried once. So it cannot say whether a pass was luck.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_small_run() -> RunFacts {
        RunFacts {
            tasks: 10,
            attempts: 20,
            attempts_per_task: 1,
            repositories: vec!["hyperium/http".into()],
            commit_history_tasks: 10,
            attempts_without_session: 3,
        }
    }

    #[test]
    fn a_small_commit_history_run_lists_its_own_facts_first_and_stops_at_eight() {
        let limits = of_run(&a_small_run());
        assert_eq!(
            limits,
            vec![
                "It rests on 10 tasks and 20 attempts. That is few, so every range in it is wide.",
                "Every task comes from one repository (hyperium/http). Another code base can give other results.",
                "Every task comes from commit history. Such a task has no original request and no original cost.",
                "If the repository is public, a model may have seen the real fix in training. Compare the models with each other.",
                "3 of 20 attempts left no session this report could read. How they worked is not known.",
                "Each task was tried once. So it cannot say whether a pass was luck.",
                "The how-it-worked figures are signals read from the agent's own record. They have not yet been checked against a real run's export.",
                "It says nothing about work that never became a task: work without tests, or spread over many commits.",
            ]
        );
        assert_eq!(limits.len(), MOST_LIMITS);
    }

    #[test]
    fn only_what_is_true_for_the_run_is_listed() {
        let limits = of_run(&RunFacts {
            tasks: 60,
            attempts: 360,
            attempts_per_task: 3,
            repositories: vec!["a/one".into(), "b/two".into()],
            commit_history_tasks: 0,
            attempts_without_session: 0,
        });
        assert_eq!(
            limits,
            vec![
                "It rests on 60 tasks and 360 attempts.",
                "The tasks come from 2 repositories. Other code bases can still give other results.",
                "The how-it-worked figures are signals read from the agent's own record. They have not yet been checked against a real run's export.",
                "It says nothing about work that never became a task: work without tests, or spread over many commits.",
                "A pass means the hidden tests passed. It does not mean a reviewer would accept the change.",
            ]
        );
    }

    #[test]
    fn a_mixed_dataset_and_an_unread_one_are_said_as_they_are() {
        let mixed = RunFacts {
            commit_history_tasks: 4,
            ..a_small_run()
        };
        assert!(
            of_run(&mixed).contains(
                &"4 of 10 tasks come from commit history. Such a task has no original request and no original cost."
                    .to_string()
            )
        );
        let unread = RunFacts {
            repositories: Vec::new(),
            commit_history_tasks: 0,
            ..a_small_run()
        };
        assert_eq!(
            of_run(&unread)[1],
            "The dataset could not be read, so it does not know where the tasks come from."
        );
        for line in of_run(&a_small_run()) {
            for sentence in line.split(". ") {
                assert!(sentence.split_whitespace().count() <= 25, "{sentence}");
            }
        }
    }
}

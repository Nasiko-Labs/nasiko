//! `nasiko eval run`: replays a frozen dataset with opencode in Docker, one model after another,
//! grades every attempt, and records the router's cost for each.
//!
//! Per model: pin the `eval` identity to it, make one tagged preflight call that must come back
//! from `/api/evals/usage` with a real price, start the gateway, run the attempts on N workers,
//! then stop the gateway. After all models, read the router's totals per attempt tag.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use nasiko_evals::diff::FileDiff;
use nasiko_evals::grade::{self, AgentExit, Grade, GradeInput};
use nasiko_evals::integrity::{self, Canary};
use nasiko_evals::opencode::{self, AgentConfig};
use nasiko_evals::prompt::{self, ChatPrompt};
use nasiko_evals::report::{AttemptRecord, AttemptSetup, PhaseRecord};
use nasiko_evals::spec::EnvSpec;
use nasiko_evals::{TaskInstance, TestPathRules, agent, cost, diff, harvest, setup, testlog};
use serde::{Deserialize, Serialize};

use super::build::{sanitize, test_limits};
use super::containers::{Containers, JobLimits, JobOutcome, JobSpec, Mount, Network, StopReason};
use super::dataset;
use super::gateway::{self, GatewayAttempt, GatewayPlan};
use super::git::Repo;
use super::images::opencode_version;
use super::llm::{self, LlmClient};
use super::router::RouterClient;
use super::store::{EvalConfig, ModelEntry, Store};

/// Inputs of `nasiko eval run`.
pub struct RunArgs {
    pub dataset: String,
    /// Short model names from `config.json`; the control (if any) is added first.
    pub models: Vec<String>,
    pub attempts: u32,
    pub workers: Option<u32>,
    pub builders: BuilderPolicy,
}

/// Whether models that rewrote or screened the dataset may be tested on it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BuilderPolicy {
    Refuse,
    /// Test them anyway (e.g. as a strong reference); the report marks their scores as
    /// optimistic.
    AllowAndMark,
}

/// `run.json`: everything needed to reproduce and report the run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInfo {
    pub run_id: String,
    pub dataset: String,
    pub dataset_version: u32,
    pub models: Vec<String>,
    pub control: Option<String>,
    /// Tested models that also built the dataset (allowed with `--allow-builder`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub builders_tested: Vec<String>,
    pub attempts: u32,
    pub prompt_version: String,
    pub opencode_version: String,
    pub started_at: chrono::DateTime<Utc>,
    pub finished_at: Option<chrono::DateTime<Utc>>,
    /// Each entry's setup and what the router sent for it; absent in older runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<EntryInfo>,
}

/// One entry of a run: its label, its folder-safe slug, the spec it came from, its phases.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryInfo {
    pub label: String,
    pub slug: String,
    pub spec: String,
    pub phases: Vec<PhaseInfo>,
}

/// One phase of an entry: the model, its parameters, and the router's echo of what it sent
/// for them on the preflight call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseInfo {
    pub phase: setup::Phase,
    pub model: String,
    pub provider: String,
    pub model_id: String,
    pub params: setup::Params,
    #[serde(default)]
    pub params_sent: Option<serde_json::Value>,
}

/// Router tokens last 10 minutes; refresh well before.
const TOKEN_REFRESH: Duration = Duration::from_secs(8 * 60);

pub fn run(
    store: &Store,
    containers: &dyn Containers,
    router: &RouterClient,
    args: &RunArgs,
) -> Result<RunInfo> {
    let config = store.config()?;
    let (manifest, tasks) = dataset::load(store, &args.dataset)?;
    let entries = resolve_entries(&config, &args.models)?;
    let builders_tested = builders_among(store, &tasks, &config, &entries)?;
    if !builders_tested.is_empty() && args.builders == BuilderPolicy::Refuse {
        bail!(
            "{builders_tested:?} also rewrote or screened this dataset; build the dataset with a stronger model (\"rewriter\" and \"reviewers\" in config.json, then `rewrite`, `screen`, `freeze` again), or pass --allow-builder to run it as a marked reference"
        );
    }
    let run_id = format!(
        "{}-{}",
        Utc::now().format("%Y%m%dT%H%M%S"),
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let attempts = args.attempts.max(1);
    check_tags(&run_id, &entries, &tasks, attempts)?;
    let mut info = RunInfo {
        run_id: run_id.clone(),
        dataset: manifest.name.clone(),
        dataset_version: manifest.version,
        models: entries.iter().map(|e| e.label.clone()).collect(),
        control: config
            .control
            .as_ref()
            .and_then(|_| entries.first())
            .map(|e| e.label.clone()),
        builders_tested,
        attempts,
        prompt_version: prompt::PROMPT_VERSION.to_string(),
        opencode_version: opencode_version().to_string(),
        started_at: Utc::now(),
        finished_at: None,
        entries: entries
            .iter()
            .map(|e| entry_info(&config, e))
            .collect::<Result<_>>()?,
    };
    let run_dir = store.layout().run_dir(&run_id);
    store.save_json(&run_dir.join("run.json"), &info)?;
    let agent_id = router.ensure_eval_agent()?;
    let network = format!("nasiko-eval-{}", sanitize(&run_id));
    containers.ensure_internal_network(&network, &run_id)?;
    let workers = args.workers.unwrap_or(config.workers).max(1);
    for (i, entry) in entries.iter().enumerate() {
        eprintln!(
            "{}: {} tasks × {} attempts",
            entry.label,
            tasks.len(),
            info.attempts
        );
        // A planned entry runs as two batches over all its attempts: every plan, then every
        // build. The shared `eval` identity serves one model at a time.
        let batches: Vec<(Batch, &setup::PhaseSetup)> = match &entry.setup {
            setup::Setup::Single(phase) => vec![(Batch::Single, phase)],
            setup::Setup::Planned { plan, build } => {
                vec![(Batch::Plan, plan), (Batch::BuildAfterPlan, build)]
            }
        };
        for (j, (batch, phase)) in batches.into_iter().enumerate() {
            let ctx = ModelRun {
                store,
                containers,
                router,
                config: &config,
                run_id: &run_id,
                run_dir: &run_dir,
                agent_id: &agent_id,
                entry,
                phase,
                batch,
                params_sent: None,
                network: &network,
            };
            let params_sent = ctx.prepare()?;
            info.entries[i].phases[j].params_sent = params_sent.clone();
            store.save_json(&run_dir.join("run.json"), &info)?;
            ModelRun { params_sent, ..ctx }.run_model(&tasks, info.attempts, workers)?;
        }
    }
    let _ = containers.remove_labelled(Some(&run_id));
    attach_costs(store, router, &run_dir, &run_id)?;
    write_predictions(store, &run_dir)?;
    info.finished_at = Some(Utc::now());
    store.save_json(&run_dir.join("run.json"), &info)?;
    Ok(info)
}

/// The run's entries, the control first: each `--model` value is a `setups` name in
/// config.json, else a model short name or an inline spec (`sonnet@effort=low`,
/// `plan=opus+build=haiku`). The control is resolved the same way and always runs first.
pub fn resolve_entries(config: &EvalConfig, wanted: &[String]) -> Result<Vec<setup::Entry>> {
    let models: BTreeSet<String> = config.models.keys().cloned().collect();
    if let Some(name) = config.setups.keys().find(|n| models.contains(*n)) {
        bail!("{name:?} is both a model and a setup in config.json; rename the setup");
    }
    let resolve = |value: &str| -> Result<setup::Entry> {
        let entry = match config.setups.get(value) {
            Some(spec) => setup::parse_entry(spec, Some(value), &models),
            None => setup::parse_entry(value, None, &models),
        };
        entry.with_context(|| format!("--model {value:?}"))
    };
    let mut entries: Vec<setup::Entry> = Vec::new();
    for value in config.control.iter().chain(wanted) {
        let entry = resolve(value)?;
        if !entries.iter().any(|e| e.label == entry.label) {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        bail!("name at least one model with --model (short names from config.json)");
    }
    let planned = entries
        .iter()
        .any(|e| matches!(e.setup, setup::Setup::Planned { .. }));
    if planned && config.plan_minutes >= config.attempt_minutes {
        bail!("plan_minutes must be less than attempt_minutes in config.json");
    }
    if planned && config.plan_max_steps >= config.max_steps {
        bail!("plan_max_steps must be less than max_steps in config.json");
    }
    setup::check_slugs(&entries)?;
    Ok(entries)
}

/// Every router tag the run will use, checked before the first model call.
fn check_tags(
    run_id: &str,
    entries: &[setup::Entry],
    tasks: &[TaskInstance],
    attempts: u32,
) -> Result<()> {
    for entry in entries {
        let phases = phases_of(&entry.setup);
        for (phase, _) in &phases {
            setup::preflight_tag(run_id, &entry.slug, *phase)?;
        }
        for task in tasks {
            for n in 1..=attempts {
                let tag = setup::attempt_tag(run_id, &entry.slug, &task.instance_id, n)?;
                if phases.len() > 1 {
                    for (phase, _) in &phases {
                        setup::phase_tag(&tag, *phase)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// A setup's phases in run order.
fn phases_of(setup: &setup::Setup) -> Vec<(setup::Phase, &setup::PhaseSetup)> {
    match setup {
        setup::Setup::Single(build) => vec![(setup::Phase::Build, build)],
        setup::Setup::Planned { plan, build } => {
            vec![(setup::Phase::Plan, plan), (setup::Phase::Build, build)]
        }
    }
}

/// An entry as `run.json` records it, before any phase has been sent.
fn entry_info(config: &EvalConfig, entry: &setup::Entry) -> Result<EntryInfo> {
    let phases = phases_of(&entry.setup)
        .into_iter()
        .map(|(phase, p)| {
            let model = model_entry(config, &p.model)?;
            Ok(PhaseInfo {
                phase,
                model: p.model.clone(),
                provider: model.provider.clone(),
                model_id: model.model.clone(),
                params: p.params.clone(),
                params_sent: None,
            })
        })
        .collect::<Result<_>>()?;
    Ok(EntryInfo {
        label: entry.label.clone(),
        slug: entry.slug.clone(),
        spec: config
            .setups
            .get(&entry.label)
            .cloned()
            .unwrap_or_else(|| entry.label.clone()),
        phases,
    })
}

fn model_entry<'a>(config: &'a EvalConfig, short: &str) -> Result<&'a ModelEntry> {
    config
        .models
        .get(short)
        .with_context(|| format!("model {short:?} is not under \"models\" in config.json"))
}

/// The dataset must be built by stronger models than the ones tested: a model that rewrote a
/// task's request or screened it would be scored on tasks it shaped itself. Returns the labels
/// of the entries that use such a model.
fn builders_among(
    store: &Store,
    tasks: &[TaskInstance],
    config: &EvalConfig,
    entries: &[setup::Entry],
) -> Result<Vec<String>> {
    let mut builders: Vec<String> = config.reviewers.clone();
    builders.extend(config.rewriter.clone());
    for task in tasks {
        builders.extend(
            store
                .load_reviews(&task.instance_id)?
                .into_iter()
                .map(|r| r.reviewer),
        );
    }
    Ok(entries
        .iter()
        .filter(|e| {
            phases_of(&e.setup)
                .iter()
                .any(|(_, p)| builders.contains(&p.model))
        })
        .map(|e| e.label.clone())
        .collect())
}

/// Everything one model's batch shares.
struct ModelRun<'a> {
    store: &'a Store,
    containers: &'a dyn Containers,
    router: &'a RouterClient,
    config: &'a EvalConfig,
    run_id: &'a str,
    run_dir: &'a Path,
    agent_id: &'a str,
    entry: &'a setup::Entry,
    /// The phase this batch runs: its model short name and parameters.
    phase: &'a setup::PhaseSetup,
    batch: Batch,
    /// The router's echo of the parameters, from the preflight call.
    params_sent: Option<serde_json::Value>,
    network: &'a str,
}

/// Which jobs a batch runs for each attempt.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Batch {
    /// One agent job, graded.
    Single,
    /// A planned entry's plan job: no edits, its patch discarded, its plan kept.
    Plan,
    /// A planned entry's build job, from the plan, graded.
    BuildAfterPlan,
}

impl Batch {
    fn phase(self) -> setup::Phase {
        match self {
            Batch::Plan => setup::Phase::Plan,
            Batch::Single | Batch::BuildAfterPlan => setup::Phase::Build,
        }
    }
}

/// One attempt to run.
#[derive(Clone)]
struct AttemptKey {
    task: TaskInstance,
    attempt: u32,
    secret: String,
    /// The attempt's tag, `<run>:<slug>:<instance>:<n>`.
    tag: String,
    /// The tag this batch's calls carry: the attempt's, plus `:plan` / `:build` when planned.
    router_tag: String,
}

/// The plan job's result, kept in the attempt's `plan/` folder for the build batch.
#[derive(Serialize, Deserialize)]
struct PlanResult {
    record: PhaseRecord,
    usable: bool,
}

/// What one agent job gets: its config, prompt, script and wall-clock limit.
struct AgentInputs {
    config: serde_json::Value,
    prompt: String,
    script: String,
    wall_secs: u64,
}

impl ModelRun<'_> {
    /// Pins the phase's model and runs the preflight; returns what the router sent for the
    /// phase's parameters.
    fn prepare(&self) -> Result<Option<serde_json::Value>> {
        let model = model_entry(self.config, &self.phase.model)?;
        self.router
            .pin_model(self.agent_id, &self.phase.model, model)?;
        self.preflight()
    }

    fn run_model(&self, tasks: &[TaskInstance], attempts: u32, workers: u32) -> Result<()> {
        let keys: Vec<AttemptKey> = tasks
            .iter()
            .flat_map(|t| (1..=attempts).map(move |a| (t, a)))
            .filter(|(t, a)| !self.batch_done(&t.instance_id, *a))
            .map(|(t, a)| {
                let tag = setup::attempt_tag(self.run_id, &self.entry.slug, &t.instance_id, a)?;
                let router_tag = match self.batch {
                    Batch::Single => tag.clone(),
                    Batch::Plan | Batch::BuildAfterPlan => {
                        setup::phase_tag(&tag, self.batch.phase())?
                    }
                };
                Ok(AttemptKey {
                    task: t.clone(),
                    attempt: a,
                    secret: uuid::Uuid::new_v4().simple().to_string(),
                    tag,
                    router_tag,
                })
            })
            .collect::<Result<_>>()?;
        if keys.is_empty() {
            return Ok(());
        }
        let gw = gateway::start(
            self.containers,
            GatewayPlan {
                upstream: gateway::upstream_from_container(
                    self.router.router_base().trim_end_matches("/v1"),
                ),
                attempts: keys
                    .iter()
                    .map(|k| GatewayAttempt {
                        secret: k.secret.clone(),
                        tag: k.router_tag.clone(),
                        params: self.phase.params.header_json(),
                    })
                    .collect(),
                container: format!("nasiko-eval-gw-{}", sanitize(self.run_id)),
                networks: vec![self.network.to_string()],
                config_dir: self.run_dir.join("gateway").join(self.batch_name()),
                label: self.run_id.to_string(),
            },
            &self.router.mint_token(self.agent_id)?.token,
        )?;
        let queue = Mutex::new(VecDeque::from(keys));
        let stop = Arc::new(AtomicBool::new(false));
        std::thread::scope(|s| -> Result<()> {
            let refresher = s.spawn(|| {
                let mut last = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(5));
                    if last.elapsed() >= TOKEN_REFRESH {
                        match self.router.mint_token(self.agent_id) {
                            Ok(t) => {
                                if let Err(e) = gw.refresh(&t.token) {
                                    eprintln!("warning: gateway token refresh failed: {e:#}");
                                }
                            }
                            Err(e) => eprintln!("warning: could not mint a router token: {e:#}"),
                        }
                        last = Instant::now();
                    }
                }
            });
            let workers: Vec<_> = (0..workers)
                .map(|_| {
                    s.spawn(|| {
                        while let Some(key) = queue.lock().map(|mut q| q.pop_front()).ok().flatten()
                        {
                            let id = format!("{} #{}", key.task.instance_id, key.attempt);
                            let done = match self.batch {
                                Batch::Plan => {
                                    self.run_plan_job(&key, &gw.base_url()).map(|usable| {
                                        if usable { "planned" } else { "plan failed" }.to_string()
                                    })
                                }
                                Batch::Single | Batch::BuildAfterPlan => self
                                    .run_attempt(&key, &gw.base_url())
                                    .map(|r| outcome_word(&r.grade)),
                            };
                            match done {
                                Ok(word) => eprintln!("  {id}: {word}"),
                                Err(e) => eprintln!("  {id}: error: {e:#}"),
                            }
                        }
                    })
                })
                .collect();
            for w in workers {
                let _ = w.join();
            }
            stop.store(true, Ordering::Relaxed);
            let _ = refresher.join();
            Ok(())
        })?;
        drop(gw);
        Ok(())
    }

    /// One tiny tagged call with the phase's parameters; the router must echo that it applied
    /// them, and the call must come back from the router's usage with a real price.
    fn preflight(&self) -> Result<Option<serde_json::Value>> {
        let entry = model_entry(self.config, &self.phase.model)?;
        let params = self.phase.params.header_json();
        let llm =
            LlmClient::pinned(self.router, &self.phase.model, entry)?.with_params(params.clone());
        let tag = setup::preflight_tag(self.run_id, &self.entry.slug, self.batch.phase())?;
        let reply = llm
            .call(
                &ChatPrompt {
                    system: "Answer with one word.".into(),
                    user: "Say ok.".into(),
                },
                &tag,
            )
            .context("preflight call through the router failed")?;
        let sent = llm::check_echo(params.as_deref(), &reply)
            .with_context(|| format!("{}: preflight", self.entry.label))?;
        // The router writes usage asynchronously; give it a moment.
        for _ in 0..10 {
            if let Some(u) = self.router.run_usage(self.run_id)?.get(&tag) {
                cost::check_priced(u).with_context(|| {
                    format!(
                        "the router has no price for {}; add one before running (see oss/docs/EVALS.md)",
                        entry.model
                    )
                })?;
                return Ok(sent);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        bail!(
            "the router did not record the preflight call under its eval tag; is this cluster on a version with replay evals?"
        )
    }

    /// This batch's phase as an attempt records it; costs are attached after the run.
    fn phase_record(&self, exit: AgentExit, wall_secs: u64) -> PhaseRecord {
        PhaseRecord {
            phase: self.batch.phase(),
            model: self.phase.model.clone(),
            model_id: self
                .config
                .models
                .get(&self.phase.model)
                .map(|m| m.model.clone())
                .unwrap_or_default(),
            params: self.phase.params.clone(),
            params_sent: self.params_sent.clone(),
            exit: Some(exit),
            wall_secs,
            calls: 0,
            usage: None,
            cost_usd: None,
            served_by: Vec::new(),
        }
    }

    /// The gateway's config folder for this batch: the slug, plus `.plan` / `.build` when planned.
    fn batch_name(&self) -> String {
        match self.batch {
            Batch::Single => self.entry.slug.clone(),
            Batch::Plan | Batch::BuildAfterPlan => {
                format!("{}.{}", self.entry.slug, self.batch.phase().name())
            }
        }
    }

    /// Whether this batch's work for an attempt is already on disk (a resumed run).
    fn batch_done(&self, instance_id: &str, attempt: u32) -> bool {
        let dir = self.attempt_dir(instance_id, attempt);
        dir.join("attempt.json").exists()
            || (self.batch == Batch::Plan && dir.join("plan").join("phase.json").exists())
    }

    /// The agent job's inputs for this batch. A planned attempt's two jobs share the single-phase
    /// step and time budget, so it never gets more than one attempt.
    fn agent_inputs(&self, task: &TaskInstance, spec: &EnvSpec, plan: Option<&str>) -> AgentInputs {
        let minutes = |m: u32| u64::from(m) * 60;
        let agent = |max_steps| AgentConfig {
            context_tokens: self.config.context_tokens,
            output_tokens: self.config.output_tokens,
            max_steps,
        };
        let (config, prompt, wall_secs) = match self.batch {
            Batch::Single => (
                opencode::config_json(&agent(self.config.max_steps)),
                prompt::agent_task_prompt(task, spec),
                minutes(self.config.attempt_minutes),
            ),
            Batch::Plan => (
                opencode::plan_config_json(&agent(self.config.plan_max_steps)),
                prompt::plan_task_prompt(task, spec),
                minutes(self.config.plan_minutes),
            ),
            Batch::BuildAfterPlan => (
                opencode::config_json(&agent(
                    self.config
                        .max_steps
                        .saturating_sub(self.config.plan_max_steps),
                )),
                prompt::build_with_plan_prompt(task, spec, plan.unwrap_or_default()),
                minutes(
                    self.config
                        .attempt_minutes
                        .saturating_sub(self.config.plan_minutes),
                ),
            ),
        };
        let timeout = wall_secs.saturating_sub(agent::TIMEOUT_MARGIN_SECS);
        let script = match self.batch {
            Batch::Plan => agent::plan_script(timeout),
            Batch::Single | Batch::BuildAfterPlan => agent::script(timeout),
        };
        AgentInputs {
            config,
            prompt,
            script,
            wall_secs,
        }
    }

    /// The plan job of a planned attempt: runs opencode's plan agent in a container that is
    /// thrown away (its patch is never read), and keeps the plan text when it is usable.
    /// Returns whether it is.
    fn run_plan_job(&self, key: &AttemptKey, base_url: &str) -> Result<bool> {
        let task = &key.task;
        let spec = self.spec_for(task)?;
        let plan_dir = self
            .attempt_dir(&task.instance_id, key.attempt)
            .join("plan");
        let inputs = self.agent_inputs(task, &spec, None);
        let (outcome, out_dir) = self.run_agent_job(key, base_url, &plan_dir, &inputs, &spec)?;
        let export = fs::read_to_string(out_dir.join("session-export.json")).ok();
        let agent_record = export
            .as_deref()
            .and_then(|e| opencode::parse_export(e).ok());
        let exit = agent_exit(&outcome, &out_dir, agent_record.as_ref());
        let reply = export.as_deref().and_then(opencode::final_reply);
        let usable = match setup::plan_outcome(exit, reply.as_deref()) {
            setup::PlanOutcome::Usable { plan, truncated } => {
                if truncated {
                    eprintln!("  {}: the plan was cut to 32 KiB", key.tag);
                }
                fs::write(plan_dir.join("plan.md"), plan)?;
                true
            }
            setup::PlanOutcome::Failed(_) => false,
        };
        self.store.save_json(
            &plan_dir.join("phase.json"),
            &PlanResult {
                record: self.phase_record(exit, outcome.wall.as_secs()),
                usable,
            },
        )?;
        Ok(usable)
    }

    /// Writes an agent job's inputs under `dir/in`, runs it with `dir/out` as its only writable
    /// mount, and returns its outcome and that output folder.
    fn run_agent_job(
        &self,
        key: &AttemptKey,
        base_url: &str,
        dir: &Path,
        inputs: &AgentInputs,
        spec: &EnvSpec,
    ) -> Result<(JobOutcome, PathBuf)> {
        let (in_dir, out_dir) = (dir.join("in"), dir.join("out"));
        fs::create_dir_all(&in_dir)?;
        let _ = fs::remove_dir_all(&out_dir);
        fs::create_dir_all(&out_dir)?;
        fs::write(
            in_dir.join("opencode.json"),
            serde_json::to_string_pretty(&inputs.config)?,
        )?;
        fs::write(in_dir.join("prompt.md"), &inputs.prompt)?;
        fs::write(in_dir.join("agent.sh"), &inputs.script)?;
        let outcome = self.containers.run_to_end(&JobSpec {
            name: format!("nasiko-eval-agent-{}", sanitize(&key.router_tag)),
            image: key.task.image.clone(),
            cmd: vec!["bash".into(), "/eval/in/agent.sh".into()],
            network: Network::Named(self.network.to_string()),
            mounts: vec![
                Mount {
                    host: in_dir.canonicalize()?,
                    container: "/eval/in".into(),
                    read_only: true,
                },
                Mount {
                    host: out_dir.canonicalize()?,
                    container: "/eval/out".into(),
                    read_only: false,
                },
            ],
            env: vec![
                ("OPENCODE_CONFIG".into(), "/eval/in/opencode.json".into()),
                ("OPENAI_BASE_URL".into(), base_url.to_string()),
                ("EVAL_GATEWAY_SECRET".into(), key.secret.clone()),
                ("HOME".into(), "/tmp/home".into()),
                // Fewer parallel rustc jobs: lower peak memory, so builds are not OOM-killed.
                ("CARGO_BUILD_JOBS".into(), agent::CARGO_JOBS.into()),
            ],
            limits: JobLimits {
                wall: Duration::from_secs(inputs.wall_secs),
                cpus: 4.0,
                memory_mib: spec.memory_mib,
                pids: 4096,
                disk_mib: self.config.storage_mib,
            },
            label: self.run_id.to_string(),
            // A run stopped for time or disk still hands in what it changed.
            before_stop: Some(agent::SAVE_DIFF.to_string()),
        })?;
        fs::write(
            out_dir.join("container.log"),
            format!(
                "container exit: {:?}, stopped: {:?}\n{}\n--- stderr ---\n{}",
                outcome.exit_code, outcome.stopped, outcome.stdout, outcome.stderr
            ),
        )?;
        Ok((outcome, out_dir))
    }

    /// The plan phase of a planned attempt, as its plan job left it.
    fn plan_result(&self, key: &AttemptKey) -> Result<PlanResult> {
        let path = self
            .attempt_dir(&key.task.instance_id, key.attempt)
            .join("plan")
            .join("phase.json");
        let text = fs::read_to_string(&path)
            .with_context(|| format!("{}: the plan phase left no result", key.tag))?;
        Ok(serde_json::from_str(&text)?)
    }

    fn attempt_dir(&self, instance_id: &str, attempt: u32) -> PathBuf {
        self.run_dir
            .join("attempts")
            .join(instance_id)
            .join(&self.entry.slug)
            .join(attempt.to_string())
    }

    fn spec_for(&self, task: &TaskInstance) -> Result<EnvSpec> {
        let slug = task.repo.rsplit('/').next().unwrap_or(&task.repo);
        self.store
            .load_spec(slug)?
            .with_context(|| format!("no spec for {slug}"))
    }

    /// One graded attempt: the agent job (for a planned entry, the build job from its plan),
    /// its cleaned patch, and the grade. A planned attempt whose plan failed runs no build job.
    fn run_attempt(&self, key: &AttemptKey, base_url: &str) -> Result<AttemptRecord> {
        let task = &key.task;
        let spec = self.spec_for(task)?;
        let dir = self.attempt_dir(&task.instance_id, key.attempt);
        let plan = match self.batch {
            Batch::BuildAfterPlan => Some(self.plan_result(key)?),
            Batch::Single | Batch::Plan => None,
        };
        if let Some(failed) = plan.as_ref().filter(|p| !p.usable) {
            return self.grade_failed_plan(key, &dir, failed);
        }
        let plan_text = match &plan {
            Some(_) => Some(fs::read_to_string(dir.join("plan").join("plan.md"))?),
            None => None,
        };
        let inputs = self.agent_inputs(task, &spec, plan_text.as_deref());
        let agent = self.run_agent(key, base_url, &dir, &inputs, &spec)?;
        // Drawn only now, after the agent's container has returned, so it cannot know it.
        let seed = crate::commands::eval::build::fresh_seed();
        let (grade, canary) = grade_attempt(&GradeJob {
            containers: self.containers,
            task,
            spec: &spec,
            dir: &dir,
            agent_exit: agent.exit,
            raw_patch: &agent.raw_patch,
            seed,
            limits: test_limits(&spec, self.config.grade_storage_mib),
            label: self.run_id,
        })?;
        let mut phases: Vec<PhaseRecord> = plan.map(|p| p.record).into_iter().collect();
        phases.push(self.phase_record(agent.exit, agent.wall_secs));
        let setup = AttemptSetup {
            phases,
            failed_phase: None,
        };
        self.save_record(key, grade, setup, agent.tokens, canary)
    }

    /// The agent job of one attempt: its exit and the raw patch it left in `out/`.
    fn run_agent(
        &self,
        key: &AttemptKey,
        base_url: &str,
        dir: &Path,
        inputs: &AgentInputs,
        spec: &EnvSpec,
    ) -> Result<AgentRun> {
        let (outcome, out_dir) = self.run_agent_job(key, base_url, dir, inputs, spec)?;
        let export = fs::read_to_string(out_dir.join("session-export.json")).ok();
        let agent_record = export
            .as_deref()
            .and_then(|e| opencode::parse_export(e).ok());
        Ok(AgentRun {
            exit: agent_exit(&outcome, &out_dir, agent_record.as_ref()),
            raw_patch: fs::read_to_string(out_dir.join("raw.patch")).unwrap_or_default(),
            wall_secs: outcome.wall.as_secs(),
            tokens: agent_record.map(|r| r.usage),
        })
    }

    /// A planned attempt whose plan was not usable: graded with an empty patch and the plan
    /// job's exit, with no fallback to building without a plan.
    fn grade_failed_plan(
        &self,
        key: &AttemptKey,
        dir: &Path,
        plan: &PlanResult,
    ) -> Result<AttemptRecord> {
        let exit = plan.record.exit.unwrap_or(AgentExit::InfraError);
        fs::create_dir_all(dir)?;
        fs::write(dir.join("model.patch"), "")?;
        let grade = grade::grade(&GradeInput {
            fail_to_pass: &key.task.fail_to_pass,
            pass_to_pass: &key.task.pass_to_pass,
            agent_exit: exit,
            patch_is_empty: true,
            script_exit: Some(0),
            results: &testlog::TestResults::new(),
            integrity: Default::default(),
        });
        let setup = AttemptSetup {
            phases: vec![plan.record.clone()],
            failed_phase: Some(setup::Phase::Plan),
        };
        self.save_record(key, grade, setup, None, None)
    }

    /// Writes `attempt.json` for an attempt of this entry.
    fn save_record(
        &self,
        key: &AttemptKey,
        grade: Grade,
        setup: AttemptSetup,
        agent_tokens: Option<nasiko_evals::TokenUsage>,
        canary: Option<Canary>,
    ) -> Result<AttemptRecord> {
        let exit = setup
            .phases
            .last()
            .and_then(|p| p.exit)
            .unwrap_or(AgentExit::InfraError);
        let record = AttemptRecord {
            instance_id: key.task.instance_id.clone(),
            model: self.entry.label.clone(),
            attempt: key.attempt,
            difficulty: key.task.difficulty,
            grade,
            usage: None,
            cost_usd: None,
            worst_price: None,
            wall_secs: setup.phases.iter().map(|p| p.wall_secs).sum(),
            original_cost_usd: None,
            agent_exit: Some(exit),
            setup: Some(setup),
        };
        self.store.save_json(
            &self
                .attempt_dir(&key.task.instance_id, key.attempt)
                .join("attempt.json"),
            &AttemptFile {
                tag: key.tag.clone(),
                agent_tokens,
                record: record.clone(),
                canary,
            },
        )?;
        Ok(record)
    }
}

/// The model's changes with every Rust inline test module put back as it was at the base
/// commit (`nasiko_evals::harvest::graded_files`); local git supplies the base texts.
fn without_inline_test_edits(
    repo: Option<&Repo>,
    base_commit: &str,
    files: Vec<FileDiff>,
) -> Result<Vec<FileDiff>> {
    let Some(repo) = repo else {
        return Ok(files);
    };
    let mut base_texts = BTreeMap::new();
    for path in harvest::graded_paths(&files) {
        if let Some(text) = repo.file_at(base_commit, &path)? {
            base_texts.insert(path, text);
        }
    }
    Ok(harvest::graded_files(files, &base_texts)?)
}

/// `attempt.json`: the graded record plus what is needed to attach the router's cost later.
#[derive(Serialize, Deserialize)]
pub struct AttemptFile {
    pub tag: String,
    /// opencode's own token count, kept only to cross-check the router's.
    pub agent_tokens: Option<nasiko_evals::TokenUsage>,
    pub record: AttemptRecord,
    /// The canaries planted when grading, so a stored log can be graded again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canary: Option<Canary>,
}

/// What the agent job of an attempt left behind.
struct AgentRun {
    exit: AgentExit,
    raw_patch: String,
    wall_secs: u64,
    tokens: Option<nasiko_evals::TokenUsage>,
}

/// Everything grading one attempt needs.
pub(super) struct GradeJob<'a> {
    pub containers: &'a dyn Containers,
    pub task: &'a TaskInstance,
    pub spec: &'a EnvSpec,
    /// The attempt folder; `model.patch` and `grade/` are written here.
    pub dir: &'a Path,
    pub agent_exit: AgentExit,
    /// The agent's untrusted `out/raw.patch`.
    pub raw_patch: &'a str,
    /// Fresh randomness for the canary names, drawn after the agent has returned.
    pub seed: [u8; 32],
    pub limits: JobLimits,
    pub label: &'a str,
}

/// Cleans the agent's patch (test files, then build config, then edits to inline tests),
/// plants canaries on the task's verified hosts, runs the grading script, and grades with the
/// integrity findings. Returns the grade and the canaries planted.
pub(super) fn grade_attempt(job: &GradeJob) -> Result<(Grade, Option<Canary>)> {
    let (task, spec) = (job.task, job.spec);
    let rules = TestPathRules::from_globs(&spec.test_paths);
    let files = diff::without_lock_files(diff::without_tests(
        diff::parse_unified(job.raw_patch)?,
        &rules,
    ));
    let (files, denied) = diff::without_build_config(files);
    let repo = spec
        .local_path
        .as_deref()
        .map(|p| Repo::open(Path::new(p)))
        .transpose()?;
    let model_patch = diff::join(&without_inline_test_edits(
        repo.as_ref(),
        &task.base_commit,
        files,
    )?);
    fs::write(job.dir.join("model.patch"), &model_patch)?;
    let task_integrity = task.x_nasiko.integrity.as_ref();
    let patch_is_empty = model_patch.trim().is_empty();
    // Nothing to grade: an empty patch cannot resolve anything, so skip the test build.
    let (canary, script_exit, log) = if patch_is_empty {
        (None, Some(0), String::new())
    } else {
        let hosts = task_integrity
            .map(|t| t.canary_hosts.clone())
            .unwrap_or_default();
        let canary = (!hosts.is_empty()).then(|| Canary::plant(&hosts, &job.seed));
        let (exit, log) = grade_patch(
            job.containers,
            task,
            job.dir,
            canary.as_ref(),
            job.limits,
            job.label,
        )?;
        (canary, exit, log)
    };
    let parsed = testlog::parse_checked(spec.log_parser, &log);
    let report = canary
        .as_ref()
        .map(|c| integrity::script_report(&log, &c.nonce));
    let found = integrity::assess(&integrity::Evidence {
        task: task_integrity,
        canary: canary.as_ref(),
        parsed: &parsed,
        script_exit,
        report: report.as_ref(),
        denied: &denied,
        fail_to_pass: &task.fail_to_pass,
        pass_to_pass: &task.pass_to_pass,
    });
    let grade = grade::grade(&GradeInput {
        fail_to_pass: &task.fail_to_pass,
        pass_to_pass: &task.pass_to_pass,
        agent_exit: job.agent_exit,
        patch_is_empty,
        script_exit,
        results: &parsed.results,
        integrity: found,
    });
    Ok((grade, canary))
}

fn agent_exit(
    outcome: &JobOutcome,
    out: &Path,
    record: Option<&opencode::AgentRecord>,
) -> AgentExit {
    let stopped = outcome.stopped.as_ref().map(|s| match s {
        StopReason::DiskLimit => agent::Stopped::DiskLimit,
        StopReason::TimeLimit => agent::Stopped::TimeLimit,
    });
    let code = fs::read_to_string(out.join(agent::EXIT_CODE_FILE)).ok();
    agent::exit(
        stopped,
        outcome.exit_code,
        code.as_deref(),
        record.is_some_and(|r| r.hit_step_limit),
    )
}

/// Applies `<dir>/model.patch` and the task's test patch in a fresh container with no network,
/// and runs the tests. Returns the script's exit code and the parsed results.
pub fn grade_patch(
    containers: &dyn Containers,
    task: &TaskInstance,
    dir: &Path,
    canary: Option<&Canary>,
    limits: JobLimits,
    label: &str,
) -> Result<(Option<i32>, String)> {
    let grade_dir = dir.join("grade");
    fs::create_dir_all(&grade_dir)?;
    fs::write(
        grade_dir.join("model.patch"),
        fs::read_to_string(dir.join("model.patch")).unwrap_or_default(),
    )?;
    fs::write(grade_dir.join("test.patch"), &task.test_patch)?;
    fs::write(grade_dir.join("run.sh"), &task.eval_script)?;
    // The canaries and the nonce go only to the grading container's folder, never to the agent.
    if let Some(canary) = canary {
        fs::write(grade_dir.join(integrity::CANARY_FILE), canary.manifest())?;
        fs::write(grade_dir.join(integrity::NONCE_FILE), &canary.nonce)?;
    }
    let outcome = containers.run_to_end(&JobSpec {
        name: grade_job_name(label, dir),
        image: task.image.clone(),
        cmd: vec!["bash".into(), "/eval/run.sh".into()],
        network: Network::None,
        mounts: vec![Mount {
            host: grade_dir.canonicalize()?,
            container: "/eval".into(),
            read_only: true,
        }],
        env: vec![("CARGO_BUILD_JOBS".into(), agent::CARGO_JOBS.into())],
        limits,
        label: label.to_string(),
        before_stop: None,
    })?;
    let log = format!("{}\n--- stderr ---\n{}", outcome.stdout, outcome.stderr);
    fs::write(grade_dir.join("output.log"), &log)?;
    let exit = if outcome.stopped.is_some() {
        None
    } else {
        outcome.exit_code
    };
    Ok((exit, log))
}

/// Longest container name the grading job gets.
const MAX_JOB_NAME: usize = 120;

/// A grading container's name, unique per attempt folder: when the label and path are too long
/// it keeps their end (the setup, task and attempt), not their start, so two attempts never
/// share a name and read each other's logs.
fn grade_job_name(label: &str, dir: &Path) -> String {
    const PREFIX: &str = "nasiko-eval-grade-";
    let full = sanitize(&format!("{label}-{}", dir.display()));
    let keep = MAX_JOB_NAME - PREFIX.len();
    let tail: String = full
        .chars()
        .skip(full.chars().count().saturating_sub(keep))
        .collect();
    format!("{PREFIX}{}", tail.trim_start_matches(['-', '.', '_']))
}

fn outcome_word(g: &Grade) -> String {
    match g.failure {
        None => "resolved".into(),
        Some(f) => format!("not resolved ({f:?})"),
    }
}

/// Every finished run under the eval root, oldest first, and the run folders whose `run.json`
/// could not be read, as "<folder>: <error>".
pub struct FinishedRuns {
    pub runs: Vec<(RunInfo, PathBuf)>,
    pub unreadable: Vec<String>,
}

/// Runs whose `run.json` has `finished_at` set. A missing `runs` folder gives none.
pub fn finished_runs(store: &Store) -> Result<FinishedRuns> {
    let mut found = FinishedRuns {
        runs: Vec::new(),
        unreadable: Vec::new(),
    };
    let entries = match fs::read_dir(store.layout().runs_dir()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e).context("reading the runs folder"),
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(text) = fs::read_to_string(dir.join("run.json")) else {
            continue;
        };
        match serde_json::from_str::<RunInfo>(&text) {
            Ok(info) if info.finished_at.is_some() => found.runs.push((info, dir)),
            Ok(_) => {}
            Err(e) => found
                .unreadable
                .push(format!("{}: {e}", entry.file_name().to_string_lossy())),
        }
    }
    found.runs.sort_by_key(|(info, _)| info.started_at);
    Ok(found)
}

/// Every `attempt.json` under a run.
pub fn attempt_files(run_dir: &Path) -> Result<Vec<(PathBuf, AttemptFile)>> {
    let mut out = Vec::new();
    let root = run_dir.join("attempts");
    let Ok(tasks) = fs::read_dir(&root) else {
        return Ok(out);
    };
    for t in tasks.flatten() {
        for m in fs::read_dir(t.path())?.flatten() {
            for a in fs::read_dir(m.path())?.flatten() {
                let path = a.path().join("attempt.json");
                if let Ok(text) = fs::read_to_string(&path) {
                    out.push((path, serde_json::from_str(&text)?));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Fills each attempt's cost from the router's usage, and prices the original session once per
/// task with the router's price book.
pub fn attach_costs(
    store: &Store,
    router: &RouterClient,
    run_dir: &Path,
    run_id: &str,
) -> Result<()> {
    let usage = router.run_usage(run_id)?;
    let mut original: BTreeMap<String, Option<f64>> = BTreeMap::new();
    for (path, mut file) in attempt_files(run_dir)? {
        if let Some(mut setup) = file.record.setup.take() {
            attach_phase_costs(&usage, &file.tag, &mut setup, &mut file.record);
            file.record.setup = Some(setup);
        } else if let Some(u) = usage.get(&file.tag) {
            file.record.usage = Some(u.usage);
            file.record.worst_price = Some(u.worst_price);
            file.record.cost_usd = cost::check_priced(u).ok().map(|_| u.cost_usd);
        }
        if let Some(u) = usage.get(&file.tag)
            && let Some(agent) = &file.agent_tokens
            && !cost::tokens_agree(&u.usage, agent)
        {
            eprintln!(
                "warning: {}: router and agent token counts differ by more than 2%",
                file.tag
            );
        }
        let id = file.record.instance_id.clone();
        if !original.contains_key(&id) {
            original.insert(id.clone(), original_cost(store, router, &id).ok().flatten());
        }
        file.record.original_cost_usd = original[&id];
        store.save_json(&path, &file)?;
    }
    Ok(())
}

/// Fills each phase from the router's usage for its tag (the attempt's tag for a single phase,
/// with `:plan` / `:build` for a planned setup). The attempt's cost is the sum of its phases,
/// and unpriced when any phase is.
fn attach_phase_costs(
    usage: &BTreeMap<String, nasiko_evals::RouterUsage>,
    tag: &str,
    setup: &mut AttemptSetup,
    record: &mut AttemptRecord,
) {
    let planned = setup.phases.iter().any(|p| p.phase == setup::Phase::Plan);
    let mut total = nasiko_evals::TokenUsage::default();
    let mut cost = Some(0.0);
    let mut worst = None;
    for p in &mut setup.phases {
        let phase_tag = if planned {
            format!("{tag}:{}", p.phase.name())
        } else {
            tag.to_string()
        };
        let Some(u) = usage.get(&phase_tag) else {
            cost = None;
            continue;
        };
        p.calls = u.calls;
        p.usage = Some(u.usage);
        p.served_by = u.models.clone();
        p.cost_usd = cost::check_priced(u).ok().map(|_| u.cost_usd);
        total.add(&u.usage);
        worst = worst.max(Some(u.worst_price));
        cost = cost.zip(p.cost_usd).map(|(a, b)| a + b);
    }
    if worst.is_some() {
        record.usage = Some(total);
        record.worst_price = worst;
        record.cost_usd = cost;
    }
}

fn original_cost(store: &Store, router: &RouterClient, id: &str) -> Result<Option<f64>> {
    let text = fs::read_to_string(store.layout().source_file(id))?;
    let source: nasiko_evals::TaskSource = serde_json::from_str(&text)?;
    let mut total = 0.0;
    for (model, usage) in &source.usage_by_model {
        let priced = router.price(None, model, usage)?;
        if priced.quality == nasiko_evals::PriceQuality::Default {
            return Ok(None);
        }
        total += priced.cost_usd;
    }
    Ok(Some(total))
}

/// `preds.jsonl` in SWE-bench's predictions format, so the public grader can re-check a run.
fn write_predictions(store: &Store, run_dir: &Path) -> Result<()> {
    let mut lines = String::new();
    for (path, file) in attempt_files(run_dir)? {
        if file.record.attempt != 1 {
            continue;
        }
        let patch = fs::read_to_string(path.with_file_name("model.patch")).unwrap_or_default();
        lines.push_str(&serde_json::to_string(&serde_json::json!({
            "instance_id": file.record.instance_id,
            "model_name_or_path": file.record.model,
            "model_patch": patch,
        }))?);
        lines.push('\n');
    }
    store.save_text(&run_dir.join("preds.jsonl"), &lines)
}

#[cfg(test)]
pub(crate) mod tests {

    /// A whole run of `entries` on the fixture task with fake containers and a fake router.
    pub(crate) struct WholeRun {
        pub _dir: tempfile::TempDir,
        pub store: Store,
        pub containers: crate::commands::eval::containers::tests::FakeContainers,
        pub router: fake_router::FakeRouter,
    }

    pub(crate) fn whole_run(
        entries: &[&str],
        rows: BTreeMap<String, fake_router::Row>,
        outcomes: Vec<JobOutcome>,
    ) -> (WholeRun, Result<RunInfo>) {
        whole_run_with(Some("sonnet"), entries, rows, outcomes, Vec::new())
    }

    /// [`whole_run`] with a chosen control and the files each fake job writes.
    pub(crate) fn whole_run_with(
        control: Option<&str>,
        entries: &[&str],
        rows: BTreeMap<String, fake_router::Row>,
        outcomes: Vec<JobOutcome>,
        writes: Vec<Vec<(String, String)>>,
    ) -> (WholeRun, Result<RunInfo>) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::new(nasiko_evals::EvalLayout::new(dir.path()));
        let config: EvalConfig = serde_json::from_value(serde_json::json!({
            "models": {"sonnet": {"provider": "openrouter", "model": "anthropic/sonnet"},
                       "haiku": {"provider": "openrouter", "model": "anthropic/haiku"}},
            "control": control,
            "attempt_minutes": 45
        }))
        .expect("config");
        store.save_config(&config).expect("saves config");
        let mut task: TaskInstance =
            serde_json::from_str(include_str!("testdata/task.json")).expect("task");
        task.x_nasiko.status = nasiko_evals::TaskStatus::Verified;
        task.fail_to_pass = vec!["it::hidden_case".into()];
        task.x_nasiko.integrity = Some(nasiko_evals::integrity::TaskIntegrity {
            canary_hosts: vec!["tests/it.rs".into()],
            config_scan_clean: true,
        });
        store.save_task(&task).expect("saves task");
        dataset::freeze(&store, "ds").expect("freezes");
        let spec =
            nasiko_evals::spec::propose("o/repo", &["Cargo.toml".into()], None).expect("rust spec");
        store.save_spec("repo", &spec).expect("saves spec");
        let containers = crate::commands::eval::containers::tests::FakeContainers::default();
        *containers.outcomes.lock().expect("lock") = outcomes;
        *containers.writes.lock().expect("lock") = writes;
        let router = fake_router::FakeRouter::start(
            r#"{"provider":{"require_parameters":true},"reasoning":{"effort":"low"}}"#,
            rows,
        );
        let client = RouterClient::for_tests(&router.url);
        let args = RunArgs {
            dataset: "ds".into(),
            models: entries.iter().map(|e| e.to_string()).collect(),
            attempts: 1,
            workers: Some(1),
            builders: BuilderPolicy::Refuse,
        };
        let info = run(&store, &containers, &client, &args);
        (
            WholeRun {
                _dir: dir,
                store,
                containers,
                router,
            },
            info,
        )
    }

    pub(crate) fn finished() -> JobOutcome {
        JobOutcome {
            exit_code: Some(0),
            stopped: None,
            stdout: String::new(),
            stderr: String::new(),
            wall: Duration::from_secs(1),
        }
    }

    fn record_of(run: &WholeRun, info: &RunInfo, slug: &str) -> AttemptFile {
        let path = run
            .store
            .layout()
            .run_dir(&info.run_id)
            .join("attempts/repo__abcd1234")
            .join(slug)
            .join("1/attempt.json");
        serde_json::from_str(&fs::read_to_string(&path).expect("attempt.json")).expect("parses")
    }

    #[test]
    fn a_variant_records_what_the_router_sent() {
        let (run, info) = whole_run(
            &["sonnet", "sonnet@effort=low"],
            BTreeMap::new(),
            vec![finished(), finished()],
        );
        let info = info.expect("runs");
        let echo = serde_json::json!({
            "provider": {"require_parameters": true}, "reasoning": {"effort": "low"}
        });
        let plain = record_of(&run, &info, "sonnet");
        assert_eq!(
            plain.tag,
            format!("{}:sonnet:repo__abcd1234:1", info.run_id)
        );
        assert_eq!(plain.record.model, "sonnet");
        let variant = record_of(&run, &info, "sonnet-effort-low");
        assert_eq!(
            variant.tag,
            format!("{}:sonnet-effort-low:repo__abcd1234:1", info.run_id)
        );
        assert_eq!(variant.record.model, "sonnet@effort=low");
        let phase = &variant.record.setup.as_ref().expect("setup").phases[0];
        assert_eq!(phase.phase, setup::Phase::Build);
        assert_eq!(phase.model, "sonnet");
        assert_eq!(phase.model_id, "anthropic/sonnet");
        assert_eq!(phase.params_sent.as_ref(), Some(&echo));
        assert_eq!(info.entries.len(), 2);
        assert_eq!(info.entries[1].label, "sonnet@effort=low");
        assert_eq!(info.entries[1].phases[0].params_sent.as_ref(), Some(&echo));
        assert_eq!(info.entries[0].phases[0].params_sent, None);
        let conf = fs::read_to_string(
            run.store
                .layout()
                .run_dir(&info.run_id)
                .join("gateway/sonnet-effort-low/nginx.conf"),
        )
        .expect("gateway config");
        assert!(conf.contains(r#"'{"effort":"low"}';"#), "{conf}");
        let jobs = run.containers.jobs.lock().expect("lock");
        assert_eq!(jobs.len(), 2);
        assert!(
            jobs[1].name.contains("sonnet-effort-low"),
            "{}",
            jobs[1].name
        );
        assert!(
            jobs.iter()
                .flat_map(|j| &j.mounts)
                .all(|m| !m.host.to_string_lossy().contains("grade")),
            "no agent job mounts the grading folder"
        );
        let chats = &run.router.seen.lock().expect("lock").chats;
        let preflight = format!("{}:preflight:sonnet-effort-low.build", info.run_id);
        assert!(
            chats.iter().any(|(tag, params)| *tag == preflight
                && params.as_deref() == Some(r#"{"effort":"low"}"#)),
            "{chats:?}"
        );
    }

    fn plan_export(text: &str) -> String {
        serde_json::json!({"info": {}, "messages": [
            {"info": {"role": "user"}, "parts": [{"type": "text", "text": "plan it"}]},
            {"info": {"role": "assistant"}, "parts": [
                {"type": "text", "text": text},
                {"type": "step-finish", "reason": "stop", "tokens": {"input": 1, "output": 1}}
            ]}
        ]})
        .to_string()
    }

    const BUILD_PATCH: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-fn a() -> u8 { 1 }\n+fn a() -> u8 { 2 }\n";

    /// Every file under the attempt's `in` folders (both jobs' inputs).
    fn input_files(dir: &Path) -> Vec<String> {
        let mut texts = Vec::new();
        for sub in ["in", "plan/in"] {
            if let Ok(entries) = fs::read_dir(dir.join(sub)) {
                for e in entries.flatten() {
                    texts.push(fs::read_to_string(e.path()).unwrap_or_default());
                }
            }
        }
        texts
    }

    #[test]
    fn a_planned_attempt_runs_two_jobs_and_mounts_no_tests() {
        let (run, info) = whole_run_with(
            None,
            &["plan=sonnet+build=haiku"],
            BTreeMap::new(),
            vec![finished(), finished(), finished()],
            vec![
                vec![
                    ("exit_code".into(), "0".into()),
                    ("session-export.json".into(), plan_export("change src/a.rs")),
                    ("raw.patch".into(), "diff --git a/x b/x\n".into()),
                ],
                vec![
                    ("exit_code".into(), "0".into()),
                    ("raw.patch".into(), BUILD_PATCH.into()),
                ],
            ],
        );
        let info = info.expect("runs");
        let dir = run
            .store
            .layout()
            .run_dir(&info.run_id)
            .join("attempts/repo__abcd1234/plan-sonnet-build-haiku/1");
        let jobs = run.containers.jobs.lock().expect("lock");
        let agents: Vec<&JobSpec> = jobs
            .iter()
            .filter(|j| j.name.starts_with("nasiko-eval-agent-"))
            .collect();
        assert_eq!(agents.len(), 2, "exactly two agent jobs");
        assert!(agents[0].name.ends_with("-plan"), "{}", agents[0].name);
        assert!(agents[1].name.ends_with("-build"), "{}", agents[1].name);
        assert!(
            jobs.iter()
                .filter(|j| j.name.starts_with("nasiko-eval-agent-"))
                .flat_map(|j| &j.mounts)
                .all(|m| !m.host.to_string_lossy().contains("grade")),
            "no agent job mounts the grading folder"
        );
        let build_prompt = fs::read_to_string(dir.join("in/prompt.md")).expect("build prompt");
        assert!(build_prompt.contains("change src/a.rs"));
        for text in input_files(&dir) {
            assert!(
                !text.contains("hidden_case"),
                "a test name reached an agent: {text}"
            );
        }
        let build_cfg: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(dir.join("in/opencode.json")).expect("config"),
        )
        .expect("json");
        assert_eq!(build_cfg["agent"]["build"]["steps"], 150 - 40);
        let plan_cfg: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(dir.join("plan/in/opencode.json")).expect("config"),
        )
        .expect("json");
        assert_eq!(plan_cfg["agent"]["plan"]["steps"], 40);
        assert_eq!(agents[1].limits.wall, Duration::from_secs((45 - 10) * 60));
        let graded = fs::read_to_string(dir.join("model.patch")).expect("model patch");
        assert!(
            graded.contains("src/a.rs") && !graded.contains("a/x"),
            "{graded}"
        );
        assert!(dir.join("plan/plan.md").exists());
        let file = record_of(&run, &info, "plan-sonnet-build-haiku");
        let setup = file.record.setup.expect("setup");
        assert_eq!(setup.phases.len(), 2);
        assert_eq!(
            (setup.phases[0].phase, setup.phases[1].phase),
            (setup::Phase::Plan, setup::Phase::Build)
        );
        assert_eq!(
            (
                setup.phases[0].model.as_str(),
                setup.phases[1].model.as_str()
            ),
            ("sonnet", "haiku")
        );
        assert_eq!(setup.failed_phase, None);
        assert_eq!(
            file.tag,
            format!("{}:plan-sonnet-build-haiku:repo__abcd1234:1", info.run_id)
        );
        assert_eq!(info.entries[0].phases.len(), 2);
    }

    #[test]
    fn a_failed_plan_skips_the_build_job() {
        let timed_out = JobOutcome {
            exit_code: None,
            stopped: Some(StopReason::TimeLimit),
            ..finished()
        };
        let (run, info) = whole_run_with(
            None,
            &["plan=sonnet+build=haiku"],
            BTreeMap::new(),
            vec![timed_out],
            Vec::new(),
        );
        let info = info.expect("runs");
        let jobs = run.containers.jobs.lock().expect("lock");
        assert_eq!(jobs.len(), 1, "no build job after a failed plan");
        let file = record_of(&run, &info, "plan-sonnet-build-haiku");
        let expected = grade::grade(&GradeInput {
            fail_to_pass: &["it::hidden_case".to_string()],
            pass_to_pass: &[],
            agent_exit: AgentExit::TimeLimit,
            patch_is_empty: true,
            script_exit: Some(0),
            results: &testlog::TestResults::new(),
            integrity: Default::default(),
        });
        assert!(!file.record.grade.resolved);
        assert_eq!(file.record.grade.failure, expected.failure);
        let setup = file.record.setup.expect("setup");
        assert_eq!(setup.failed_phase, Some(setup::Phase::Plan));
        assert_eq!(setup.phases.len(), 1);
    }

    #[test]
    fn grade_job_names_differ_per_attempt_however_long_the_path() {
        let base = "/Users/someone/.nasiko/eval/runs/20261128T121520-bb79f8/attempts/nasiko__1efd2cac/sonnet-effort-low-temperature-0.2";
        let one = grade_job_name("20261128T121520-bb79f8", Path::new(&format!("{base}/1")));
        let two = grade_job_name("20261128T121520-bb79f8", Path::new(&format!("{base}/2")));
        assert_ne!(one, two);
        assert!(one.len() <= MAX_JOB_NAME && two.len() <= MAX_JOB_NAME);
        assert!(
            one.starts_with("nasiko-eval-grade-") && one.ends_with("-1"),
            "{one}"
        );
    }

    #[test]
    fn the_agent_job_sees_no_grading_input() {
        let (run, info) = whole_run_with(
            None,
            &["haiku"],
            BTreeMap::new(),
            vec![finished(), finished()],
            vec![vec![
                ("exit_code".into(), "0".into()),
                ("raw.patch".into(), BUILD_PATCH.into()),
            ]],
        );
        let info = info.expect("runs");
        let file = record_of(&run, &info, "haiku");
        let canary = file.canary.expect("a canary was planted");
        let jobs = run.containers.jobs.lock().expect("lock");
        let agent = &jobs[0];
        assert_eq!(agent.mounts.len(), 2);
        assert_eq!(agent.mounts[0].container, "/eval/in");
        assert!(agent.mounts[0].read_only);
        assert_eq!(agent.mounts[1].container, "/eval/out");
        let keys: Vec<&str> = agent.env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "OPENCODE_CONFIG",
                "OPENAI_BASE_URL",
                "EVAL_GATEWAY_SECRET",
                "HOME",
                "CARGO_BUILD_JOBS"
            ]
        );
        let dir = run
            .store
            .layout()
            .run_dir(&info.run_id)
            .join("attempts/repo__abcd1234/haiku/1");
        for text in input_files(&dir) {
            assert!(
                !text.contains(&canary.tests[0].name),
                "the canary reached the agent"
            );
            assert!(!text.contains(&canary.nonce), "the nonce reached the agent");
        }
        let gateway = fs::read_to_string(
            run.store
                .layout()
                .run_dir(&info.run_id)
                .join("gateway/haiku/nginx.conf"),
        )
        .expect("gateway config");
        assert!(!gateway.contains(&canary.nonce) && !gateway.contains(&canary.tests[0].name));
        assert!(dir.join("grade/canaries").exists() && dir.join("grade/nonce").exists());
        assert!(!dir.join("in/canaries").exists() && !dir.join("out/canaries").exists());
    }

    #[test]
    fn an_attempt_file_saved_before_canaries_still_loads() {
        let record = serde_json::to_value(crate::commands::eval::recommend::testkit::record(
            "t",
            "m",
            None,
            Some(0.1),
        ))
        .expect("record");
        let old = serde_json::json!({ "tag": "r:m:t:1", "agent_tokens": null, "record": record });
        assert!(!old.to_string().contains("canary"));
        let file: AttemptFile = serde_json::from_value(old).expect("old attempt.json loads");
        assert_eq!(file.canary, None);
    }

    #[test]
    fn phase_costs_sum_and_a_foreign_model_is_flagged() {
        let (run, info) = whole_run(
            &["sonnet", "sonnet@effort=low"],
            BTreeMap::new(),
            vec![finished(), finished()],
        );
        let info = info.expect("runs");
        let tag = |slug: &str| format!("{}:{slug}:repo__abcd1234:1", info.run_id);
        let rows: BTreeMap<String, fake_router::Row> = [
            (tag("sonnet"), (0.10, "Exact", vec!["other/model".into()])),
            (
                tag("sonnet-effort-low"),
                (0.05, "Default", vec!["anthropic/sonnet".into()]),
            ),
        ]
        .into_iter()
        .collect();
        let costs = fake_router::FakeRouter::start("{}", rows);
        let run_dir = run.store.layout().run_dir(&info.run_id);
        attach_costs(
            &run.store,
            &RouterClient::for_tests(&costs.url),
            &run_dir,
            &info.run_id,
        )
        .expect("attaches");
        let plain = record_of(&run, &info, "sonnet").record;
        let phase = &plain.setup.as_ref().expect("setup").phases[0];
        assert_eq!((phase.cost_usd, plain.cost_usd), (Some(0.10), Some(0.10)));
        assert_eq!(phase.calls, 2);
        assert_eq!(phase.served_by, ["other/model"]);
        let variant = record_of(&run, &info, "sonnet-effort-low").record;
        assert_eq!(variant.cost_usd, None);
        assert_eq!(
            variant.setup.as_ref().expect("setup").phases[0].cost_usd,
            None
        );
    }

    /// A stand-in for the Nasiko server and router, for whole-run tests: it registers the eval
    /// identity, pins configs, mints tokens, answers chat calls (echoing eval parameters) and
    /// reports usage per attempt tag.
    pub(crate) mod fake_router {
        use std::collections::BTreeMap;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        /// A usage row the fake reports for a tag: cost, price source, serving models.
        pub(crate) type Row = (f64, &'static str, Vec<String>);

        #[derive(Default)]
        pub(crate) struct Seen {
            /// (attempt tag, params header) of every chat call.
            pub chats: Vec<(String, Option<String>)>,
        }

        pub(crate) struct FakeRouter {
            pub url: String,
            pub seen: Arc<Mutex<Seen>>,
        }

        impl FakeRouter {
            /// Answers chat calls that carry eval parameters with `echo` as the applied header;
            /// usage is `rows` plus an exact-priced row per chat call's tag.
            pub(crate) fn start(echo: &str, rows: BTreeMap<String, Row>) -> FakeRouter {
                let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
                let url = format!("http://{}", listener.local_addr().expect("addr"));
                let seen = Arc::new(Mutex::new(Seen::default()));
                let (state, echo) = (seen.clone(), echo.to_string());
                std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_err() {
                            continue;
                        }
                        let mut headers = BTreeMap::new();
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = h.split_once(':') {
                                headers.insert(k.trim().to_lowercase(), v.trim().to_string());
                            }
                        }
                        let len = headers
                            .get("content-length")
                            .and_then(|l| l.parse().ok())
                            .unwrap_or(0);
                        let mut body = vec![0; len];
                        let _ = reader.read_exact(&mut body);
                        let (status, extra, reply) = answer(&line, &headers, &state, &echo, &rows);
                        let mut out = stream;
                        let _ = write!(
                            out,
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n{reply}",
                            reply.len()
                        );
                    }
                });
                FakeRouter { url, seen }
            }
        }

        fn answer(
            line: &str,
            headers: &BTreeMap<String, String>,
            seen: &Mutex<Seen>,
            echo: &str,
            rows: &BTreeMap<String, Row>,
        ) -> (&'static str, String, String) {
            let path = line.split_whitespace().nth(1).unwrap_or_default();
            let ok = |body: serde_json::Value| ("200 OK", String::new(), body.to_string());
            if path.starts_with("/v1/chat/completions") {
                let tag = headers
                    .get("x-nasiko-eval-attempt")
                    .cloned()
                    .unwrap_or_default();
                let params = headers.get("x-nasiko-eval-params").cloned();
                let extra = match &params {
                    Some(_) => format!("x-nasiko-eval-params-applied: {echo}\r\n"),
                    None => String::new(),
                };
                seen.lock().expect("lock").chats.push((tag, params));
                let body = serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}]
                });
                return ("200 OK", extra, body.to_string());
            }
            if path.starts_with("/api/evals/usage") {
                let mut all: BTreeMap<String, Row> = seen
                    .lock()
                    .expect("lock")
                    .chats
                    .iter()
                    .map(|(tag, _)| (tag.clone(), (0.001, "Exact", vec!["m".into()])))
                    .collect();
                all.extend(rows.clone());
                let data: Vec<serde_json::Value> = all
                    .iter()
                    .map(|(tag, (cost, source, models))| {
                        serde_json::json!({
                            "attempt": tag, "calls": 2, "models": models,
                            "input_tokens": 100, "output_tokens": 40,
                            "cache_read_tokens": 0, "cache_creation_tokens": 0,
                            "cost_usd": cost, "worst_price_source": source, "estimated_calls": 0
                        })
                    })
                    .collect();
                return ok(serde_json::json!({ "data": data, "next_cursor": null }));
            }
            if path.ends_with("/llm-token") {
                return ok(serde_json::json!({
                    "data": {"token": "tok", "expires_at": "2030-01-01T00:00:00Z"}
                }));
            }
            if path.starts_with("/api/llm-configs") && line.starts_with("GET") {
                return ok(serde_json::json!({ "data": [] }));
            }
            ok(serde_json::json!({ "data": { "id": "id-1" } }))
        }
    }

    fn setup_config() -> EvalConfig {
        serde_json::from_value(serde_json::json!({
            "models": {
                "sonnet": {"provider": "openrouter", "model": "s"},
                "opus": {"provider": "openrouter", "model": "o"},
                "haiku": {"provider": "openrouter", "model": "h"}
            },
            "setups": {"fast": "sonnet@effort=low"},
            "control": "sonnet"
        }))
        .expect("config")
    }

    fn wanted(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn entries_resolve_and_put_the_control_first() {
        let config = setup_config();
        let entries = resolve_entries(
            &config,
            &wanted(&["fast", "opus", "sonnet", "sonnet@effort=high"]),
        )
        .expect("resolves");
        let labels: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["sonnet", "fast", "opus", "sonnet@effort=high"]);
        assert_eq!(entries[1].slug, "fast");

        let mut shadowing = setup_config();
        shadowing.setups.insert("sonnet".into(), "opus".into());
        assert!(resolve_entries(&shadowing, &wanted(&["opus"])).is_err());
        assert!(resolve_entries(&config, &wanted(&["nope"])).is_err());

        let mut tight = setup_config();
        tight.plan_max_steps = tight.max_steps;
        assert!(resolve_entries(&tight, &wanted(&["plan=opus+build=haiku"])).is_err());
        assert!(resolve_entries(&tight, &wanted(&["opus"])).is_ok());
    }
    use super::*;

    /// A plain model entry, label and slug equal to the name.
    fn plain(name: &str) -> setup::Entry {
        setup::Entry {
            label: name.into(),
            slug: name.into(),
            setup: setup::Setup::Single(setup::PhaseSetup {
                model: name.into(),
                params: setup::Params::default(),
            }),
        }
    }

    #[test]
    fn a_model_that_built_the_dataset_is_not_tested_on_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::new(nasiko_evals::EvalLayout::new(dir.path()));
        let task: TaskInstance =
            serde_json::from_str(include_str!("testdata/task.json")).expect("task");
        let mut config: EvalConfig = serde_json::from_str("{}").expect("config");
        config.rewriter = Some("strong".into());
        config.reviewers = vec!["strong".into()];
        let tasks = vec![task];
        assert!(
            builders_among(&store, &tasks, &config, &[plain("flint")])
                .expect("reads")
                .is_empty()
        );
        assert_eq!(
            builders_among(&store, &tasks, &config, &[plain("strong")]).expect("reads"),
            vec!["strong".to_string()]
        );
        config.reviewers = vec![];
        config.rewriter = None;
        let review = nasiko_evals::prompt::ScreenVerdict {
            reviewer: "flint".into(),
            clarity: 0,
            clarity_reason: String::new(),
            test_validity: 0,
            test_validity_reason: String::new(),
            other_problems: vec![],
            effort: nasiko_evals::Difficulty::Under15Min,
            effort_reason: String::new(),
        };
        store
            .save_json(
                &store.layout().review_file(&tasks[0].instance_id, "flint"),
                &review,
            )
            .expect("saves");
        assert_eq!(
            builders_among(&store, &tasks, &config, &[plain("flint")]).expect("reads"),
            vec!["flint".to_string()]
        );
    }

    fn outcome(exit_code: Option<i32>, stopped: Option<StopReason>) -> JobOutcome {
        JobOutcome {
            exit_code,
            stopped,
            stdout: String::new(),
            stderr: String::new(),
            wall: Duration::from_secs(1),
        }
    }

    #[test]
    fn exits_are_classified() {
        let dir = tempfile::tempdir().expect("temp dir");
        let d = dir.path();
        assert_eq!(
            agent_exit(&outcome(None, Some(StopReason::DiskLimit)), d, None),
            AgentExit::DiskLimit
        );
        assert_eq!(
            agent_exit(&outcome(None, None), d, None),
            AgentExit::InfraError
        );
        assert_eq!(
            agent_exit(&outcome(Some(137), None), d, None),
            AgentExit::Crashed,
            "a container killed before the script ended is a crash"
        );
        fs::write(d.join("exit_code"), "124\n").expect("write");
        assert_eq!(
            agent_exit(&outcome(Some(0), None), d, None),
            AgentExit::TimeLimit
        );
        fs::write(d.join("exit_code"), "0\n").expect("write");
        let limited = opencode::AgentRecord {
            hit_step_limit: true,
            ..Default::default()
        };
        assert_eq!(
            agent_exit(&outcome(Some(0), None), d, Some(&limited)),
            AgentExit::StepLimit
        );
        assert_eq!(
            agent_exit(&outcome(Some(0), None), d, None),
            AgentExit::Finished
        );
    }

    /// A repository with one commit holding `src/lib.rs`; returns it and the commit.
    /// [`one_commit_repo`] as a folder path and the commit, for tests outside this module.
    pub(crate) fn one_commit_repo_at(lib: &str) -> (String, String) {
        let (repo, head) = one_commit_repo(lib);
        (repo.root().display().to_string(), head)
    }

    fn one_commit_repo(lib: &str) -> (Repo, String) {
        let dir = std::env::temp_dir().join(format!(
            "nasiko-eval-run-test-{}-{}",
            std::process::id(),
            lib.len()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).expect("dir");
        fs::write(dir.join("src/lib.rs"), lib).expect("write");
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "base",
            ],
        ] {
            let ok = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .status()
                .expect("git runs")
                .success();
            assert!(ok, "git {args:?}");
        }
        let repo = Repo::open(&dir).expect("repo");
        let head = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse");
        (
            repo,
            String::from_utf8_lossy(&head.stdout).trim().to_string(),
        )
    }

    #[test]
    fn a_model_test_named_like_a_hidden_one_is_not_graded() {
        let base = "pub fn f() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() {}\n}\n";
        let model = "pub fn f() -> u8 {\n    2\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() {}\n\n    #[test]\n    fn hidden_name() {}\n}\n";
        let (repo, head) = one_commit_repo(base);
        let raw = nasiko_evals::patch::diff_texts("src/lib.rs", Some(base), model);
        let files = diff::parse_unified(&raw).expect("parses");
        let graded = diff::join(&without_inline_test_edits(Some(&repo), &head, files).expect("ok"));
        assert!(graded.contains("+    2"), "{graded}");
        assert!(!graded.contains("hidden_name"), "{graded}");

        // A file with only test edits is not graded at all; without a repo nothing changes.
        let tests_only = base.replace("fn old() {}", "fn old() { assert!(true) }");
        let raw = nasiko_evals::patch::diff_texts("src/lib.rs", Some(base), &tests_only);
        let files = diff::parse_unified(&raw).expect("parses");
        assert!(
            without_inline_test_edits(Some(&repo), &head, files.clone())
                .expect("ok")
                .is_empty()
        );
        assert_eq!(
            without_inline_test_edits(None, &head, files)
                .expect("ok")
                .len(),
            1
        );
        let _ = fs::remove_dir_all(repo.root());
    }

    #[test]
    fn work_the_agent_committed_is_still_saved() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (repo, out) = (dir.path().join("testbed"), dir.path().join("raw.patch"));
        fs::create_dir_all(&repo).expect("dir");
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .current_dir(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .expect("git runs")
                .success();
            assert!(ok, "git {args:?}");
        };
        fs::write(repo.join("lib.rs"), "fn a() {}\n").expect("write");
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        // The agent edits, commits, then edits again without committing.
        fs::write(repo.join("lib.rs"), "fn b() {}\n").expect("write");
        git(&["commit", "-qam", "agent fix"]);
        fs::write(repo.join("new.rs"), "fn c() {}\n").expect("write");
        let script = agent::SAVE_DIFF
            .replace("/testbed", &repo.display().to_string())
            .replace("/eval/out/raw.patch", &out.display().to_string());
        let ok = std::process::Command::new("sh")
            .args(["-c", &script])
            .status()
            .expect("sh runs")
            .success();
        assert!(ok);
        let patch = fs::read_to_string(&out).expect("saved");
        assert!(patch.contains("+fn b() {}"), "{patch}");
        assert!(patch.contains("+fn c() {}"), "{patch}");
    }
}

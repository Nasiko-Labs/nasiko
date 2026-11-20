//! The platform's default wake (`agent_wake::parked::ParkedAgentWake`) against a real database: a
//! parked agent's own workload is scaled back to one replica and waited for until it answers, once
//! however many callers arrive together, and the park is undone (status, address, deployment row);
//! a row parked without a workload gets one deployed from its catalog row, the spec a redeploy
//! gets; a wake dropped mid-way releases the agent's lock; and every request a workload serves
//! stamps the agent's idle clock, at most once a minute.
//!
//! Requires infra (Postgres, Redis, S3) like the rest of the suite:
//!   cargo test -p nasiko-server --test parked_agent_wake -- --test-threads=1

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::{Json, Router, routing::post};
use nasiko_runtime::{
    ContainerId, ContainerRuntime, DeploymentSpec, DeploymentStatus, Result as RuntimeResult,
    RuntimeError, RuntimeState,
};
use nasiko_server::agent_resolver::{Caller, ResolveError, resolve_target};
use nasiko_server::agent_wake::parked::{ParkedAgentWake, WakeDeps, WorkloadDeployer};
use nasiko_server::agent_wake::{AgentWake, WakeRefusal};
use nasiko_server::agents::catalog_deploy;
use serde_json::json;
use serial_test::serial;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::Notify;
use uuid::Uuid;

/// A runtime whose agents' workloads scale to and from zero, as Docker and Kubernetes do: an agent
/// with no entry has no workload at all.
#[derive(Default)]
struct WakeableRuntime {
    /// The address a running workload answers at.
    address: String,
    replicas: Mutex<HashMap<ContainerId, u32>>,
    /// A started workload that never reaches Running.
    never_runs: AtomicBool,
    /// Every scale-up is declined, as a layer in front of the runtime does when a limit does
    /// not allow it.
    declines: AtomicBool,
    /// How long `scale` takes, so concurrent wakes overlap.
    scale_delay: Duration,
    /// How long a workload takes from its scale-up to answering, as a pod's startup does.
    startup: Duration,
    /// When each workload was last scaled up from zero.
    started_at: Mutex<HashMap<ContainerId, std::time::Instant>>,
    /// While set, every `scale` waits on it until `release_scales`.
    scale_hold: Mutex<Option<Arc<Notify>>>,
    /// Scales that reached the hold.
    scales_held: AtomicUsize,
    scale_ups: AtomicUsize,
    /// Every `scale`, `status` and `endpoint` call.
    runtime_calls: AtomicUsize,
    /// Every spec `deploy` was given.
    deployed: Mutex<Vec<DeploymentSpec>>,
}

impl WakeableRuntime {
    fn answering_at(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            ..Self::default()
        }
    }

    /// The agent's workload exists, scaled to zero.
    fn with_parked_workload(self, agent_id: Uuid) -> Self {
        self.replicas
            .lock()
            .unwrap()
            .insert(ContainerId::from_uuid(agent_id), 0);
        self
    }

    fn scaling_slowly(mut self) -> Self {
        self.scale_delay = Duration::from_millis(300);
        self
    }

    fn starting_in(mut self, startup: Duration) -> Self {
        self.startup = startup;
        self
    }

    fn never_running(self) -> Self {
        self.never_runs.store(true, Ordering::SeqCst);
        self
    }

    fn hold_scales(&self) {
        *self.scale_hold.lock().unwrap() = Some(Arc::new(Notify::new()));
    }

    fn release_scales(&self) {
        if let Some(hold) = self.scale_hold.lock().unwrap().take() {
            hold.notify_waiters();
        }
    }

    fn scales_held(&self) -> usize {
        self.scales_held.load(Ordering::SeqCst)
    }

    fn replicas_of(&self, agent_id: Uuid) -> Option<u32> {
        self.replicas
            .lock()
            .unwrap()
            .get(&ContainerId::from_uuid(agent_id))
            .copied()
    }

    fn scale_ups(&self) -> usize {
        self.scale_ups.load(Ordering::SeqCst)
    }

    fn runtime_calls(&self) -> usize {
        self.runtime_calls.load(Ordering::SeqCst)
    }

    fn deployed(&self) -> Vec<DeploymentSpec> {
        self.deployed.lock().unwrap().clone()
    }

    fn serving(&self, id: &ContainerId) -> bool {
        let replicas = self.replicas.lock().unwrap().get(id).copied();
        let started = self.started_at.lock().unwrap().get(id).copied();
        replicas.is_some_and(|n| n > 0)
            && !self.never_runs.load(Ordering::SeqCst)
            && started.is_none_or(|at| at.elapsed() >= self.startup)
    }

    fn status_of(&self, id: &ContainerId) -> DeploymentStatus {
        let replicas = self.replicas.lock().unwrap().get(id).copied();
        let state = match replicas {
            None => RuntimeState::Unknown,
            Some(0) => RuntimeState::Stopped,
            Some(_) if self.never_runs.load(Ordering::SeqCst) => RuntimeState::Pending,
            Some(_) => RuntimeState::Running,
        };
        DeploymentStatus {
            container_id: id.clone(),
            state,
            replicas_live: u32::from(self.serving(id)),
            endpoint: None,
            message: None,
            restart_count: 0,
        }
    }
}

#[async_trait]
impl ContainerRuntime for WakeableRuntime {
    async fn deploy(&self, spec: &DeploymentSpec) -> RuntimeResult<DeploymentStatus> {
        self.deployed.lock().unwrap().push(spec.clone());
        self.replicas
            .lock()
            .unwrap()
            .insert(spec.container_id.clone(), 1);
        Ok(self.status_of(&spec.container_id))
    }

    async fn destroy(&self, id: &ContainerId) -> RuntimeResult<()> {
        self.replicas.lock().unwrap().remove(id);
        Ok(())
    }

    async fn scale(&self, id: &ContainerId, replicas: u32) -> RuntimeResult<()> {
        self.runtime_calls.fetch_add(1, Ordering::SeqCst);
        if replicas > 0 && self.declines.load(Ordering::SeqCst) {
            return Err(declined());
        }
        if replicas > 0 {
            self.scale_ups.fetch_add(1, Ordering::SeqCst);
        }
        tokio::time::sleep(self.scale_delay).await;
        let hold = self.scale_hold.lock().unwrap().clone();
        if let Some(hold) = hold {
            self.scales_held.fetch_add(1, Ordering::SeqCst);
            hold.notified().await;
        }
        match self.replicas.lock().unwrap().get_mut(id) {
            Some(current) => {
                let mut started_at = self.started_at.lock().unwrap();
                if replicas == 0 {
                    started_at.remove(id);
                } else if *current == 0 {
                    started_at.insert(id.clone(), std::time::Instant::now());
                }
                *current = replicas;
                Ok(())
            }
            None => Err(RuntimeError::ContainerNotFound(id.clone())),
        }
    }

    async fn restart(&self, _id: &ContainerId) -> RuntimeResult<()> {
        Ok(())
    }

    async fn status(&self, id: &ContainerId) -> RuntimeResult<DeploymentStatus> {
        self.runtime_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.status_of(id))
    }

    async fn list(&self) -> RuntimeResult<Vec<DeploymentStatus>> {
        Ok(Vec::new())
    }

    async fn endpoint(&self, id: &ContainerId) -> RuntimeResult<String> {
        self.runtime_calls.fetch_add(1, Ordering::SeqCst);
        if self.serving(id) {
            Ok(self.address.clone())
        } else {
            Err(RuntimeError::ContainerNotFound(id.clone()))
        }
    }

    /// Asks often, so a test's timing is the workload's startup, not the default's 3 s poll.
    async fn wait_routable(&self, id: &ContainerId, timeout: Duration) -> RuntimeResult<String> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.serving(id) {
                return Ok(self.address.clone());
            }
            if std::time::Instant::now() >= deadline {
                return Err(RuntimeError::Timeout(format!("{id} to become routable")));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn logs(&self, _id: &ContainerId, _tail: u32) -> RuntimeResult<Vec<String>> {
        Ok(Vec::new())
    }

    async fn build(
        &self,
        _tar_context: &[u8],
        image_tag: &str,
    ) -> RuntimeResult<nasiko_runtime::BuildReport> {
        Ok(nasiko_runtime::BuildReport::image_only(image_tag))
    }
}

const BUDGET: Duration = Duration::from_secs(5);

const DECLINED_CODE: &str = "limit_reached";
const DECLINED_REASON: &str =
    "This workspace cannot start more agents right now. Ask an admin to raise its limit.";

fn declined() -> RuntimeError {
    RuntimeError::Declined {
        code: DECLINED_CODE.to_owned(),
        message: DECLINED_REASON.to_owned(),
    }
}

fn declined_refusal() -> WakeRefusal {
    WakeRefusal::Declined {
        code: DECLINED_CODE.to_owned(),
        message: DECLINED_REASON.to_owned(),
    }
}

/// A deployer whose deploy a layer in front of the runtime declines.
struct DecliningDeploy;

#[async_trait]
impl WorkloadDeployer for DecliningDeploy {
    async fn deploy(&self, _agent_id: Uuid) -> Result<(), WakeRefusal> {
        Err(declined_refusal())
    }
}

/// A deployer that cannot deploy: the tests that use it have a workload to scale, or show what a
/// failed deploy leaves.
struct NoDeploy;

#[async_trait]
impl WorkloadDeployer for NoDeploy {
    async fn deploy(&self, _agent_id: Uuid) -> Result<(), WakeRefusal> {
        Err(WakeRefusal::Unavailable(
            "the agent's workload could not be deployed".to_owned(),
        ))
    }
}

/// A wake over `runtime`, on a pool of its own wide enough for a wake to hold its transaction
/// while the test reads the database.
async fn wake_over(server: &common::TestServer, runtime: Arc<WakeableRuntime>) -> ParkedAgentWake {
    wake_with(server, runtime, Arc::new(NoDeploy)).await
}

async fn wake_with(
    server: &common::TestServer,
    runtime: Arc<WakeableRuntime>,
    deployer: Arc<dyn WorkloadDeployer>,
) -> ParkedAgentWake {
    wake_within(server, runtime, deployer, BUDGET).await
}

/// A wake with its own budget: one server replica's, beside another's with a different one.
async fn wake_within(
    server: &common::TestServer,
    runtime: Arc<WakeableRuntime>,
    deployer: Arc<dyn WorkloadDeployer>,
    budget: Duration,
) -> ParkedAgentWake {
    let db = PgPoolOptions::new()
        .max_connections(4)
        .connect_with((*server.db.connect_options()).clone())
        .await
        .expect("connect a wider pool to the test database");
    let deps = WakeDeps {
        db,
        runtime,
        http: reqwest::Client::new(),
        flow_events: server.flow_events.clone(),
        deployer,
    };
    ParkedAgentWake::new(deps, budget)
}

/// The platform's deployer over `server`'s state, as the composition root wires it.
fn catalog_deployer(server: &common::TestServer) -> Arc<dyn WorkloadDeployer> {
    let (deployer, requests) = catalog_deploy::deployer();
    tokio::spawn(catalog_deploy::run(server.state.clone(), requests));
    Arc::new(deployer)
}

async fn seed_owner(server: &common::TestServer) -> Uuid {
    sqlx::query_scalar("INSERT INTO users (username, email) VALUES ($1, $2) RETURNING id")
        .bind(format!("owner_{}", Uuid::new_v4().simple()))
        .bind(format!("{}@test.example", Uuid::new_v4().simple()))
        .fetch_one(&server.db)
        .await
        .expect("seed owner")
}

async fn seed_agent(server: &common::TestServer, status: &str, url: Option<&str>) -> Uuid {
    let owner = seed_owner(server).await;
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status, url) \
         VALUES ($1, $2, 'x:1.0.0', $3, $4) RETURNING id",
    )
    .bind(format!("parked-wake-{}", Uuid::new_v4().simple()))
    .bind(owner)
    .bind(status)
    .bind(url)
    .fetch_one(&server.db)
    .await
    .expect("seed agent")
}

/// The row's status, and whether its last request was stamped within the last few seconds.
async fn status_and_fresh_stamp(server: &common::TestServer, agent: Uuid) -> (String, bool) {
    sqlx::query_as(
        "SELECT status, COALESCE(last_request_at > now() - interval '5 seconds', false) \
         FROM agents WHERE id = $1",
    )
    .bind(agent)
    .fetch_one(&server.db)
    .await
    .expect("read the agent row")
}

async fn stored_url(server: &common::TestServer, agent: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT url FROM agents WHERE id = $1")
        .bind(agent)
        .fetch_one(&server.db)
        .await
        .expect("read the agent's url")
}

/// Two deployment rows, an old one and the newest, both stopped as a park leaves them.
async fn seed_parked_deployments(server: &common::TestServer, agent: Uuid) {
    let build: Uuid = sqlx::query_scalar(
        "INSERT INTO agent_builds (agent_id, version_tag, image_reference) \
         VALUES ($1, '1.0.0', 'x:1.0.0') RETURNING id",
    )
    .bind(agent)
    .fetch_one(&server.db)
    .await
    .expect("seed build");
    sqlx::query(
        "INSERT INTO agent_deployments (agent_id, build_id, status, created_at) VALUES \
         ($1, $2, 'stopped', now() - interval '1 hour'), ($1, $2, 'stopped', now())",
    )
    .bind(agent)
    .bind(build)
    .execute(&server.db)
    .await
    .expect("seed deployments");
}

/// The agent's deployment rows' statuses, newest first.
async fn deployment_statuses(server: &common::TestServer, agent: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT status::text FROM agent_deployments WHERE agent_id = $1 ORDER BY created_at DESC",
    )
    .bind(agent)
    .fetch_all(&server.db)
    .await
    .expect("read deployments")
}

/// Advisory locks held in the test database: a wake's lock must not outlive its transaction.
async fn advisory_locks_held(db: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks \
         WHERE locktype = 'advisory' AND granted \
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .fetch_one(db)
    .await
    .expect("read pg_locks")
}

/// How many wakes claim `agent` (`agent_wake_claims`).
async fn wake_claims(server: &common::TestServer, agent: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM agent_wake_claims WHERE agent_id = $1")
        .bind(agent)
        .fetch_one(&server.db)
        .await
        .expect("count wake claims")
}

async fn eventually<F, Fut>(what: &str, check: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..100 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn set_last_request_ago(server: &common::TestServer, agent: Uuid, secs: i64) {
    sqlx::query(
        "UPDATE agents SET last_request_at = now() - ($2::bigint * interval '1 second') \
         WHERE id = $1",
    )
    .bind(agent)
    .bind(secs)
    .execute(&server.db)
    .await
    .expect("set last_request_at");
}

#[tokio::test]
#[serial]
async fn a_call_to_an_agent_that_is_not_parked_touches_no_runtime() {
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "running", Some("http://127.0.0.1:1")).await;
    let runtime = Arc::new(WakeableRuntime::default().with_parked_workload(agent));
    let wake = wake_over(&server, runtime.clone()).await;

    assert_eq!(wake.before_forward(agent, None).await, Ok(()));
    assert_eq!(
        wake.before_forward(Uuid::new_v4(), None).await,
        Ok(()),
        "an unknown agent is the resolver's to refuse"
    );

    assert_eq!(runtime.runtime_calls(), 0);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_parked_agent_is_scaled_up_waited_for_and_its_park_undone() {
    let (address, _hits) = start_counting_agent().await;
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    seed_parked_deployments(&server, agent).await;
    let runtime =
        Arc::new(WakeableRuntime::answering_at(address.clone()).with_parked_workload(agent));
    let wake = wake_over(&server, runtime.clone()).await;
    let mut events = server.flow_events.subscribe("parked-wake-flow").await;

    let woke = wake.before_forward(agent, Some("parked-wake-flow")).await;

    assert_eq!(woke, Ok(()));
    assert_eq!(runtime.replicas_of(agent), Some(1));
    assert_eq!(runtime.scale_ups(), 1);
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true)
    );
    assert_eq!(
        stored_url(&server, agent).await,
        Some(address),
        "the park cleared it"
    );
    assert_eq!(
        deployment_statuses(&server, agent).await,
        vec!["running".to_owned(), "stopped".to_owned()],
        "the newest deployment is live again; history stays as it was"
    );
    assert_eq!(
        wake_claims(&server, agent).await,
        0,
        "a finished wake claims the agent no longer"
    );
    let event = events
        .try_recv()
        .expect("the wake was announced on the flow");
    assert!(
        matches!(&event, nasiko_flow::FlowEvent::AgentWaking { agent_id, wake_ms: None } if *agent_id == agent.to_string()),
        "{event:?}"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn concurrent_calls_to_a_parked_agent_wake_it_once() {
    let (address, _hits) = start_counting_agent().await;
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(
        WakeableRuntime::answering_at(address)
            .with_parked_workload(agent)
            .scaling_slowly(),
    );
    let wake = Arc::new(wake_over(&server, runtime.clone()).await);

    let calls = (0..3).map(|_| {
        let wake = wake.clone();
        tokio::spawn(async move { wake.before_forward(agent, None).await })
    });
    let outcomes = futures::future::join_all(calls).await;

    for outcome in outcomes {
        assert_eq!(outcome.expect("the call task"), Ok(()));
    }
    assert_eq!(runtime.scale_ups(), 1, "the later callers found it woken");
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true)
    );
    server.cleanup().await;
}

/// A row parked before parking scaled workloads to zero has no workload (that parking destroyed
/// it): the wake deploys one from the agent's catalog row, with the port its last deployment
/// recorded and as a parkable workload, waits for it as for any other, and undoes the park.
#[tokio::test]
#[serial]
async fn an_agent_parked_without_a_workload_gets_one_deployed_and_is_woken() {
    let (address, _hits) = start_counting_agent().await;
    let runtime = Arc::new(WakeableRuntime::answering_at(address.clone()));
    let server = common::TestServer::start_with_runtime(|_| {}, runtime.clone()).await;
    let agent = seed_agent(&server, "parked", None).await;
    seed_parked_deployments(&server, agent).await;
    sqlx::query("UPDATE agent_deployments SET spec_ports = '{9100}' WHERE agent_id = $1")
        .bind(agent)
        .execute(&server.db)
        .await
        .unwrap();
    let wake = wake_with(&server, runtime.clone(), catalog_deployer(&server)).await;

    assert_eq!(wake.before_forward(agent, None).await, Ok(()));

    let deployed = runtime.deployed();
    assert_eq!(deployed.len(), 1, "one deploy of the missing workload");
    let spec = &deployed[0];
    assert_eq!(spec.container_id, ContainerId::from_uuid(agent));
    assert_eq!(
        spec.ports,
        vec![9100],
        "the port its last deployment recorded"
    );
    assert_eq!(spec.env_vars.get("PORT").map(String::as_str), Some("9100"));
    assert!(
        spec.parkable,
        "an `auto` agent deploys a workload that can be parked"
    );
    assert_eq!(runtime.replicas_of(agent), Some(1));
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true)
    );
    assert_eq!(stored_url(&server, agent).await, Some(address));
    assert_eq!(
        deployment_statuses(&server, agent).await,
        vec![
            "running".to_owned(),
            "stopped".to_owned(),
            "stopped".to_owned()
        ],
        "the new workload is recorded for the crash guardian; history stays as it was"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_parked_agent_whose_missing_workload_cannot_be_deployed_is_refused_and_stays_parked() {
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(WakeableRuntime::default());
    let wake = wake_over(&server, runtime.clone()).await;

    let refused = wake.before_forward(agent, None).await;

    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("parked".to_owned(), false)
    );
    // The failed wake's cleanup (`ParkAgainUnlessWoken`) takes the agent's lock on a task of its
    // own as the call returns; it must let go of it.
    eventually(
        "the failed wake's cleanup to release the agent's lock",
        || async { advisory_locks_held(&server.db).await == 0 },
    )
    .await;
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_agent_that_does_not_come_up_in_time_is_refused_and_stays_parked() {
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(
        WakeableRuntime::default()
            .with_parked_workload(agent)
            .never_running(),
    );
    let wake = wake_over(&server, runtime.clone()).await;
    let started = std::time::Instant::now();

    let refused = wake.before_forward(agent, None).await;

    assert_eq!(
        refused,
        Err(WakeRefusal::Unavailable(
            "the agent did not start in time, try again shortly".to_owned()
        ))
    );
    assert!(
        started.elapsed() < BUDGET + Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("parked".to_owned(), false),
        "the next call tries again"
    );
    server.cleanup().await;
}

/// A caller that goes away mid-wake (a client disconnect drops the handler's future) must not
/// leave the agent's lock held or its row changed: the next call wakes it.
#[tokio::test]
#[serial]
async fn a_wake_dropped_mid_flight_releases_the_lock_and_keeps_the_row() {
    let (address, _hits) = start_counting_agent().await;
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(WakeableRuntime::answering_at(address).with_parked_workload(agent));
    let wake = Arc::new(wake_over(&server, runtime.clone()).await);
    runtime.hold_scales();
    let waking = tokio::spawn({
        let wake = wake.clone();
        async move { wake.before_forward(agent, None).await }
    });
    eventually("the wake to be inside scale(1)", || async {
        runtime.scales_held() == 1
    })
    .await;
    assert_eq!(
        advisory_locks_held(&server.db).await,
        1,
        "precondition: the wake holds the agent's lock"
    );

    waking.abort();
    assert!(waking.await.unwrap_err().is_cancelled());

    eventually("the dropped wake to release the agent's lock", || async {
        advisory_locks_held(&server.db).await == 0
    })
    .await;
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("parked".to_owned(), false),
        "the row stays for the next call"
    );
    runtime.release_scales();
    assert_eq!(wake.before_forward(agent, None).await, Ok(()));
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true)
    );
    server.cleanup().await;
}

/// A stub agent that counts the requests that reach it.
async fn start_counting_agent() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let a2a = post(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Json(json!({
                "jsonrpc": "2.0", "id": "1",
                "result": {"kind": "message", "parts": [{"kind": "text", "text": "ok"}]}
            }))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/", a2a))
            .await
            .unwrap();
    });
    (format!("http://127.0.0.1:{port}"), hits)
}

/// The whole path: the proxy wakes the parked agent before it resolves, re-reads the row the wake
/// changed, and forwards to the agent's own workload.
#[tokio::test]
#[serial]
async fn the_proxy_serves_a_woken_agent_from_its_own_workload() {
    let (address, hits) = start_counting_agent().await;
    let runtime = Arc::new(WakeableRuntime::answering_at(address));
    let server = common::TestServer::start_with_runtime(|_| {}, runtime.clone()).await;
    let agent = seed_agent(&server, "parked", None).await;
    runtime
        .replicas
        .lock()
        .unwrap()
        .insert(ContainerId::from_uuid(agent), 0);
    let owner: Uuid = sqlx::query_scalar("SELECT owner_id FROM agents WHERE id = $1")
        .bind(agent)
        .fetch_one(&server.db)
        .await
        .unwrap();
    let wake = ParkedAgentWake::new(
        WakeDeps {
            db: server.db.clone(),
            runtime: runtime.clone(),
            http: server.state.http_client.clone(),
            flow_events: server.flow_events.clone(),
            deployer: Arc::new(NoDeploy),
        },
        BUDGET,
    );
    server.state.agent_wake.install(Arc::new(wake));
    let body = json!({
        "jsonrpc": "2.0", "id": "1", "method": "message/send",
        "params": {"message": {
            "messageId": Uuid::new_v4().to_string(),
            "role": "ROLE_USER",
            "parts": [{"text": "hello"}]
        }}
    });

    let res = common::as_superuser(
        server
            .client
            .post(server.url(&format!("/api/agents/{agent}")))
            .json(&body),
        &owner.to_string(),
        "parked-wake",
    )
    .send()
    .await
    .expect("request");

    assert!(res.status().is_success(), "{}", res.status());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.scale_ups(), 1);
    assert!(
        runtime.deployed().is_empty(),
        "its own workload, not a new one"
    );
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true)
    );
    server.cleanup().await;
}

/// The reaper measures a running agent's idleness from `last_request_at`, so the resident path
/// stamps it too, at most once a minute, and never revives a row whose status moved on.
#[tokio::test]
#[serial]
async fn serving_from_a_workload_stamps_the_idle_clock_at_most_once_a_minute() {
    let (address, _hits) = start_counting_agent().await;
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "running", Some(&address)).await;
    let caller = Caller::default();
    let resolve = || resolve_target(&server.state, agent, &caller);

    resolve().await.expect("resolved");
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true),
        "a first request stamps the clock"
    );

    set_last_request_ago(&server, agent, 30).await;
    resolve().await.expect("resolved");
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), false),
        "a stamp under a minute old is kept"
    );

    set_last_request_ago(&server, agent, 120).await;
    resolve().await.expect("resolved");
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true),
        "a stamp over a minute old is renewed"
    );

    sqlx::query("UPDATE agents SET status = 'stopped', last_request_at = NULL WHERE id = $1")
        .bind(agent)
        .execute(&server.db)
        .await
        .unwrap();
    assert!(matches!(resolve().await, Err(ResolveError::NotRunning(_))));
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("stopped".to_owned(), false)
    );
    server.cleanup().await;
}

/// A burst of calls to many parked agents at once, as a morning start or a broadcast makes. A wake
/// holds a wake slot only to start the workload and to mark the row, not while the agent starts,
/// so the agents start together and every call is served within the budget. Holding the slot for
/// the whole startup ran the wakes a few at a time: on GKE, 400 calls in two minutes woke 77.
#[tokio::test]
#[serial]
async fn a_burst_of_calls_to_many_parked_agents_wakes_them_together() {
    const AGENTS: usize = 12;
    const STARTUP: Duration = Duration::from_secs(1);
    let (address, _hits) = start_counting_agent().await;
    let server = common::TestServer::start().await;
    let mut runtime = WakeableRuntime::answering_at(address).starting_in(STARTUP);
    let mut agents = Vec::with_capacity(AGENTS);
    for _ in 0..AGENTS {
        let agent = seed_agent(&server, "parked", None).await;
        runtime = runtime.with_parked_workload(agent);
        agents.push(agent);
    }
    let runtime = Arc::new(runtime);
    // A pool of 4: one wake slot, the fewest any server runs with.
    let wake = Arc::new(wake_over(&server, runtime.clone()).await);
    let started = std::time::Instant::now();

    let calls = agents.iter().map(|&agent| {
        let wake = wake.clone();
        tokio::spawn(async move { wake.before_forward(agent, None).await })
    });
    let outcomes = futures::future::join_all(calls).await;

    let refused: Vec<_> = outcomes
        .into_iter()
        .map(|outcome| outcome.expect("the call task"))
        .filter(Result::is_err)
        .collect();
    assert!(
        refused.is_empty(),
        "{} of {AGENTS} calls refused: {refused:?}",
        refused.len()
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < STARTUP * 3,
        "the agents started one after another: {elapsed:?}"
    );
    for agent in agents {
        assert_eq!(
            status_and_fresh_stamp(&server, agent).await,
            ("running".to_owned(), true)
        );
    }
    server.cleanup().await;
}

/// While its agent starts, a wake holds neither the agent's lock nor a pooled connection: those
/// are what bounded how many agents could wake at once.
#[tokio::test]
#[serial]
async fn a_wake_waiting_for_its_agent_holds_no_lock() {
    let (address, _hits) = start_counting_agent().await;
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(
        WakeableRuntime::answering_at(address)
            .with_parked_workload(agent)
            .starting_in(Duration::from_secs(2)),
    );
    let wake = Arc::new(wake_over(&server, runtime.clone()).await);
    let waking = tokio::spawn({
        let wake = wake.clone();
        async move { wake.before_forward(agent, None).await }
    });
    eventually("the wake to scale the workload up", || async {
        runtime.scale_ups() == 1
    })
    .await;

    eventually("the started wake to release the agent's lock", || async {
        advisory_locks_held(&server.db).await == 0
    })
    .await;
    assert!(
        !waking.is_finished(),
        "precondition: the agent is still starting"
    );
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await.0,
        "parked",
        "the row is marked only once the agent answers"
    );

    assert_eq!(waking.await.expect("the call task"), Ok(()));
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true)
    );
    assert_eq!(advisory_locks_held(&server.db).await, 0);
    server.cleanup().await;
}

/// Two server replicas wake the same agent: the first gives up at the end of its shorter budget
/// while the second still waits. The first's cleanup must not scale the workload down under the
/// second, which then answers its call; had it, the second would be refused too.
#[tokio::test]
#[serial]
async fn a_failed_wake_leaves_the_workload_up_for_a_later_wake_of_the_agent() {
    let (address, _hits) = start_counting_agent().await;
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(
        WakeableRuntime::answering_at(address)
            .with_parked_workload(agent)
            .starting_in(Duration::from_secs(2)),
    );
    let impatient = Arc::new(
        wake_within(
            &server,
            runtime.clone(),
            Arc::new(NoDeploy),
            Duration::from_millis(800),
        )
        .await,
    );
    let patient = wake_over(&server, runtime.clone()).await;
    let first = tokio::spawn({
        let impatient = impatient.clone();
        async move { impatient.before_forward(agent, None).await }
    });
    eventually("the first wake to scale the workload up", || async {
        runtime.scale_ups() == 1
    })
    .await;

    let second = patient.before_forward(agent, None).await;

    assert_eq!(
        first.await.expect("the first call task"),
        Err(WakeRefusal::Unavailable(
            "the agent did not start in time, try again shortly".to_owned()
        ))
    );
    assert_eq!(second, Ok(()));
    // The first's cleanup runs on its own task: give it time to have scaled down, had it.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(runtime.replicas_of(agent), Some(1));
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true)
    );
    server.cleanup().await;
}

/// The other half of the claim: a wake that fails with no later wake behind it still scales the
/// workload back down, so nothing runs, and bills, under a parked row.
#[tokio::test]
#[serial]
async fn a_failed_wake_with_no_later_wake_scales_the_workload_back_down() {
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(
        WakeableRuntime::answering_at("http://127.0.0.1:1")
            .with_parked_workload(agent)
            .never_running(),
    );
    let wake = wake_within(
        &server,
        runtime.clone(),
        Arc::new(NoDeploy),
        Duration::from_millis(500),
    )
    .await;

    assert!(wake.before_forward(agent, None).await.is_err());

    eventually(
        "the failed wake to scale its workload back down",
        || async { runtime.replicas_of(agent) == Some(0) },
    )
    .await;
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("parked".to_owned(), false)
    );
    server.cleanup().await;
}

/// Two replicas wake the same agent, and the one that started later (so its deadline is the later
/// one) goes away mid-wait: its client disconnected. Its cleanup must leave the workload to the
/// wake that is still waiting, which then serves its call; a single "latest deadline" on the row
/// could not tell that wake from a finished one.
#[tokio::test]
#[serial]
async fn a_dropped_wake_leaves_the_workload_to_an_earlier_wake_still_waiting() {
    let (address, _hits) = start_counting_agent().await;
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(
        WakeableRuntime::answering_at(address)
            .with_parked_workload(agent)
            .starting_in(Duration::from_secs(2)),
    );
    let earlier = Arc::new(wake_over(&server, runtime.clone()).await);
    let later = Arc::new(wake_over(&server, runtime.clone()).await);
    let first = tokio::spawn({
        let earlier = earlier.clone();
        async move { earlier.before_forward(agent, None).await }
    });
    eventually("the first wake to claim the agent", || async {
        wake_claims(&server, agent).await == 1
    })
    .await;
    let dropped = tokio::spawn({
        let later = later.clone();
        async move { later.before_forward(agent, None).await }
    });
    eventually("the second wake to claim the agent", || async {
        wake_claims(&server, agent).await == 2
    })
    .await;

    dropped.abort();
    eventually("the dropped wake's cleanup to drop its claim", || async {
        wake_claims(&server, agent).await == 1
    })
    .await;

    assert_eq!(
        runtime.replicas_of(agent),
        Some(1),
        "left up for the first wake"
    );
    assert_eq!(first.await.expect("the first call task"), Ok(()));
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("running".to_owned(), true)
    );
    assert_eq!(wake_claims(&server, agent).await, 0);
    server.cleanup().await;
}

/// A limit that does not allow the agent declines its scale-up: the caller is told the reason,
/// not that the agent "could not be started", and the row stays parked.
#[tokio::test]
#[serial]
async fn a_declined_scale_up_refuses_the_call_with_the_plans_reason() {
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(WakeableRuntime::default().with_parked_workload(agent));
    runtime.declines.store(true, Ordering::SeqCst);
    let wake = wake_over(&server, runtime.clone()).await;

    let refused = wake.before_forward(agent, None).await;

    assert_eq!(refused, Err(declined_refusal()));
    assert_eq!(runtime.replicas_of(agent), Some(0), "nothing was started");
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("parked".to_owned(), false)
    );
    server.cleanup().await;
}

/// The same for a row parked before parking scaled workloads, whose wake deploys a workload: a
/// declined deploy reaches the caller with its reason.
#[tokio::test]
#[serial]
async fn a_declined_deploy_of_a_missing_workload_refuses_the_call_with_the_plans_reason() {
    let server = common::TestServer::start().await;
    let agent = seed_agent(&server, "parked", None).await;
    let runtime = Arc::new(WakeableRuntime::default());
    let wake = wake_with(&server, runtime.clone(), Arc::new(DecliningDeploy)).await;

    let refused = wake.before_forward(agent, None).await;

    assert_eq!(refused, Err(declined_refusal()));
    assert_eq!(
        status_and_fresh_stamp(&server, agent).await,
        ("parked".to_owned(), false)
    );
    server.cleanup().await;
}

/// Through the proxy: the call answers with the reason in the error body, and no
/// `Retry-After`, since retrying does not help until the user acts.
#[tokio::test]
#[serial]
async fn the_proxy_answers_a_declined_wake_with_the_plans_reason() {
    let runtime = Arc::new(WakeableRuntime::default());
    runtime.declines.store(true, Ordering::SeqCst);
    let server = common::TestServer::start_with_runtime(|_| {}, runtime.clone()).await;
    let agent = seed_agent(&server, "parked", None).await;
    runtime
        .replicas
        .lock()
        .unwrap()
        .insert(ContainerId::from_uuid(agent), 0);
    let owner: Uuid = sqlx::query_scalar("SELECT owner_id FROM agents WHERE id = $1")
        .bind(agent)
        .fetch_one(&server.db)
        .await
        .unwrap();
    server
        .state
        .agent_wake
        .install(Arc::new(wake_over(&server, runtime.clone()).await));

    let res = common::as_superuser(
        server
            .client
            .get(server.url(&format!("/api/agents/{agent}/.well-known/agent-card.json"))),
        &owner.to_string(),
        "parked-wake",
    )
    .send()
    .await
    .expect("request");

    assert_eq!(res.status(), 503);
    assert!(res.headers().get("retry-after").is_none());
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(
        body,
        json!({"error": DECLINED_REASON, "code": DECLINED_CODE})
    );
    server.cleanup().await;
}

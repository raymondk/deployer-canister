//! A canister that deploys an `icp-cli` project bundle.
//!
//! `deploy` takes the bytes of a bundle made by `icp project bundle`, answers
//! with an id, and then does what `icp deploy --untrusted` does with one, in
//! the background; `status` tells how far it has come. The work is to run
//! `icp_project::operations::deploy::deploy`, the function behind that
//! command, with every seam that function reaches the outside world through
//! implemented for a canister:
//!
//! | `icp-project` seam        | on a developer's machine        | in here                          |
//! |---------------------------|---------------------------------|----------------------------------|
//! | project files             | a directory, confined           | the bundle, in memory ([`memfs`]) |
//! | canister calls            | an agent, signing as the user   | inter-canister calls ([`calls`])  |
//! | sync plugins              | wasmtime                        | wasmi (`plugin-runner`)           |
//! | canister ids, build cache | files under `.icp/`             | maps, for one deploy ([`seams`])  |
//! | timers                    | tokio's runtime                 | tokio, driven by hand ([`drive`]) |
//!
//! See `docs/NOTES.md` for how this came to be and what it cannot do.

pub mod calls;
pub mod drive;
pub mod memfs;
pub mod progress;
pub mod seams;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::Arc;

use candid::{Encode, Principal};
use camino::Utf8PathBuf;
use ic_cdk::call::Call as IcCall;
use ic_management_canister_types::{CanisterSettings, UpdateSettingsArgs};
use icp_project::calls::CanisterCalls;
use icp_project::canister::sync::Syncer;
use icp_project::defer::Deferred;
use icp_project::error::flatten;
use icp_project::files::FileSystem;
use icp_project::host::{EnvironmentSelection, Host, Ignore};
use icp_project::operations::deploy::{DeployParams, DeployReport, deploy as deploy_project, resolve_targets};
use icp_project::operations::task::Task;
use icp_project::{Lazy, ProjectLoadImpl, untrusted};
use plugin_runner::{Limits, Wasmi};

use calls::{IcCalls, IcPlatform, YIELD_METHOD};
use drive::{Driven, InFlight, Solo};
use memfs::MemFs;
use progress::{Completion, DeployId, Deployments, EventKind, State, Status, Translator};

/// The environment a bundle is deployed to.
///
/// Every project has an `ic` environment whether or not its manifest declares
/// one, and it is the one that describes where a canister runs: on a network
/// that is reached, not one that is started and owned.
const ENVIRONMENT: &str = "ic";

/// Cycles each new canister is created with: `icp deploy`'s default.
const CYCLES_PER_CANISTER: u128 = 2_000_000_000_000;

/// How long a deploy may sit waiting on nothing but a timer.
const PATIENCE_SECONDS: u64 = 300;

type Deployed = Vec<(String, Principal)>;

thread_local! {
    static DEPLOYMENTS: RefCell<Deployments> = RefCell::default();
}

/// A call that does nothing but come back in a later round.
async fn tick() {
    let _ = IcCall::unbounded_wait(Principal::management_canister(), "raw_rand").await;
}

/// What a deploy leaves behind besides its result.
#[derive(Default)]
struct Trail {
    /// Canisters created so far, whether or not the deploy went on to succeed.
    report: DeployReport,
    /// What the deploy's tasks said about failing.
    failures: Vec<String>,
}

async fn run(
    id: DeployId,
    bundle: &[u8],
    me: Principal,
    in_flight: InFlight,
    trail: &mut Trail,
) -> Result<Deployed, String> {
    let files: Arc<dyn FileSystem> =
        Arc::new(MemFs::unpack(bundle).map_err(|e| e.to_string())?);
    let root = Arc::new(seams::Root(Utf8PathBuf::from(memfs::ROOT)));
    let wasm = Arc::new(seams::BundledWasm(files.clone()));
    let plugins = Arc::new(Wasmi::new(
        files.clone(),
        Arc::new(IcPlatform::new(me, in_flight.clone(), id)),
        Limits::default(),
    ));

    // What `icp deploy --untrusted` assembles, seam for seam: a project that
    // may use no recipe, is vetted before anything in it is acted on, builds
    // only from modules it already holds and syncs only through plugins.
    let project = ProjectLoadImpl {
        project_root_locate: root,
        recipe: Arc::new(untrusted::NoRecipes),
        files: files.clone(),
    };
    let host = Host {
        project: Arc::new(Lazy::new(untrusted::Vetted::new(project, files.clone()))),
        files: files.clone(),
        ids: Arc::new(seams::Ids::default()),
        artifacts: Arc::new(seams::Artifacts::default()),
        builder: Arc::new(seams::Prebuilt { wasm: wasm.clone(), files: files.clone() }),
        syncer: Arc::new(Syncer::new(Arc::new(seams::NoScripts), wasm, plugins)),
        wasm: Arc::new(seams::BundledWasm(files.clone())),
        network: Arc::new(seams::Networks),
        random: Arc::new(seams::ByTheClock(ic_cdk::api::time)),
        observer: Arc::new(Ignore),
    };

    let environment = EnvironmentSelection::Named(ENVIRONMENT.to_owned());
    let canisters = resolve_targets(&host, &environment, &[])
        .await
        .map_err(|e| flatten(&e))?;
    if canisters.is_empty() {
        return Ok(Vec::new());
    }

    let calls: Arc<dyn CanisterCalls> = Arc::new(IcCalls::new(me, in_flight));
    let deferred = Deferred::new({
        let calls = calls.clone();
        move || {
            let calls = calls.clone();
            async move { Ok::<_, Infallible>(calls) }
        }
    });
    let params = DeployParams {
        environment: environment.clone(),
        canisters: canisters.clone(),
        mode: "auto".to_owned(),
        subnet: None,
        // The deployer is the canister every call is made by, which is what a
        // proxy is to the CLI. Naming it here makes `deploy` create canisters
        // with a plain management-canister call, paid for with cycles attached.
        proxy: Some(me),
        cycles: CYCLES_PER_CANISTER,
        engine_registry: icp_canister_interfaces::engine_canister::engine_canister_id()?,
        no_create: false,
        yes: false,
        args: None,
    };

    let (reporter, mut events) = icp_events::channel::<Task>();
    let mut translator = Translator::default();
    let result = {
        let mut deploying =
            pin!(deploy_project(&host, &deferred, &params, &reporter, &mut trail.report));
        // The deploy reports as it goes and is polled once per message at
        // least, so recording after every poll keeps the record current.
        poll_fn(|cx| {
            let polled = deploying.as_mut().poll(cx);
            while let Ok(event) = events.try_recv() {
                let Some(event) = translator.translate(ic_cdk::api::time(), event) else {
                    continue;
                };
                ic_cdk::println!("deploy {id} {event}");
                if let EventKind::TaskCompleted(Completion::Failed(failure)) = &event.kind {
                    trail.failures.push(failure.clone());
                }
                DEPLOYMENTS.with_borrow_mut(|deployments| deployments.record(id, event));
            }
            polled
        })
        .await
    };
    result.map_err(|e| flatten(&e))?;

    let ids = host.ids_by_environment(&environment).await.map_err(|e| flatten(&e))?;
    Ok(ids.into_iter().filter(|(name, _)| canisters.contains(name)).collect())
}

/// Makes `caller` a controller of `canister`, next to whoever already is one.
///
/// Every canister here is created by the deployer and so controlled by it.
/// Whoever asked for the deployment gets control too, as they would have had
/// they run `icp deploy` themselves.
async fn hand_over(calls: &IcCalls, canister: Principal, caller: Principal) -> Result<(), String> {
    let mut controllers: BTreeSet<Principal> = calls
        .controllers(canister)
        .await
        .map_err(|e| flatten(&e))?
        .unwrap_or_default()
        .into_iter()
        .collect();
    if !controllers.insert(caller) {
        return Ok(());
    }
    let arg = Encode!(&UpdateSettingsArgs {
        canister_id: canister,
        settings: CanisterSettings {
            controllers: Some(controllers.into_iter().collect()),
            ..Default::default()
        },
        sender_canister_version: None,
    })
    .map_err(|e| e.to_string())?;
    calls
        .raw(Principal::management_canister(), "update_settings", &arg, 0)
        .await
        .map(|_| ())
        .map_err(|e| flatten(&e))
}

/// Marks a deployment as failed if it is dropped before it was finished.
///
/// That happens when one of the deployment's messages traps: the task running
/// it is cancelled there and then, and nothing after the trap runs but this.
struct Unfinished(DeployId);

impl Drop for Unfinished {
    fn drop(&mut self) {
        DEPLOYMENTS.with_borrow_mut(|deployments| {
            if deployments.is_running(self.0) {
                deployments.finish(
                    self.0,
                    State::Failed(
                        "the deployment was cut short by a trap; any canister it had created \
                         is controlled by the deployer alone"
                            .to_owned(),
                    ),
                );
            }
        });
    }
}

/// Does the work of deployment `id` and records how it ended.
async fn carry_out(id: DeployId, bundle: Vec<u8>, caller: Principal) {
    let unfinished = Unfinished(id);
    let state = match deploy_and_hand_over(id, &bundle, caller).await {
        Ok(deployed) => State::Succeeded(deployed),
        Err(error) => {
            ic_cdk::println!("deploy {id} failed: {error}");
            State::Failed(error)
        }
    };
    DEPLOYMENTS.with_borrow_mut(|deployments| deployments.finish(unfinished.0, state));
}

async fn deploy_and_hand_over(
    id: DeployId,
    bundle: &[u8],
    caller: Principal,
) -> Result<Deployed, String> {
    let me = ic_cdk::api::canister_self();

    // Start in a message of our own: the one this task was spawned in is the
    // one that answers `deploy`, and a trap in it would take the answer, and
    // the record of this deployment, with it.
    IcCall::unbounded_wait(me, YIELD_METHOD)
        .await
        .map_err(|e| format!("failed to start in a new message: {e}"))?;

    let in_flight = InFlight::default();
    let mut trail = Trail::default();

    let driven = Driven::new(
        run(id, bundle, me, in_flight.clone(), &mut trail),
        in_flight.clone(),
        || Box::pin(tick()),
        ic_cdk::api::time,
        PATIENCE_SECONDS,
    );
    let outcome = match Solo(driven).await {
        Ok(outcome) => outcome,
        Err(stalled) => Err(format!(
            "the deploy made no progress for {}s and was given up on",
            stalled.seconds
        )),
    };

    // Whatever happened, do not leave canisters only the deployer controls.
    let calls = IcCalls::new(me, in_flight);
    let mut stranded = Vec::new();
    for (name, canister) in &trail.report.created {
        if let Err(error) = hand_over(&calls, *canister, caller).await {
            stranded.push(format!("{name} ({canister}): {error}"));
        }
    }

    match outcome {
        Ok(_) if !stranded.is_empty() => Err(format!(
            "deployed, but failed to make the caller a controller of: {}",
            stranded.join("; ")
        )),
        Ok(deployed) => Ok(deployed),
        Err(mut error) => {
            for failure in &trail.failures {
                if !error.contains(failure.as_str()) {
                    error.push_str("\n  ");
                    error.push_str(failure);
                }
            }
            if !trail.report.created.is_empty() {
                error.push_str("\ncanisters created before the failure:");
                for (name, canister) in &trail.report.created {
                    error.push_str(&format!(" {name}={canister}"));
                }
            }
            Err(error)
        }
    }
}

const CONTROLLERS_ONLY: &str = "only a controller of the deployer may deploy with it";

/// Starts deploying a bundle made by `icp project bundle`, as
/// `icp deploy --untrusted` would, and returns an id to ask `status` about.
///
/// The deployment itself runs after this has answered. Every call is a fresh
/// one: new canisters, each created with 2T cycles out of this canister's
/// balance, controlled by this canister and by the caller. Only a controller
/// of this canister may call it.
#[ic_cdk::update]
fn deploy(bundle: serde_bytes::ByteBuf) -> Result<DeployId, String> {
    let caller = ic_cdk::api::msg_caller();
    if !ic_cdk::api::is_controller(&caller) {
        return Err(CONTROLLERS_ONLY.to_owned());
    }
    let id = DEPLOYMENTS.with_borrow_mut(Deployments::begin);
    ic_cdk::futures::spawn(carry_out(id, bundle.into_vec(), caller));
    Ok(id)
}

/// How deployment `id` is doing: whether it is running, has succeeded (with
/// the id of each of the project's canisters by name) or has failed, and what
/// it has reported from event number `from` onwards.
///
/// Only a controller of this canister may call it.
#[ic_cdk::query]
fn status(id: DeployId, from: u64) -> Result<Status, String> {
    if !ic_cdk::api::is_controller(&ic_cdk::api::msg_caller()) {
        return Err(CONTROLLERS_ONLY.to_owned());
    }
    DEPLOYMENTS
        .with_borrow(|deployments| deployments.status(id, from))
        .ok_or_else(|| format!("no deployment {id} is remembered"))
}

/// Called by the deployer on itself to split a long computation over several
/// messages. Does nothing, for anyone.
#[ic_cdk::update(name = "__deployer_yield", hidden = true)]
fn yield_now() {
    debug_assert_eq!(YIELD_METHOD, "__deployer_yield");
}

fn start_wasi() {
    // The canister is built for WASI so that the standard library has a clock
    // (tokio's timers read it). The polyfill backs that clock with the IC's
    // time; its file system is unused and kept out of stable memory.
    ic_wasi_polyfill::init(&[0u8; 32], &[]);
}

#[ic_cdk::init]
fn init() {
    start_wasi();
}

#[ic_cdk::post_upgrade]
fn post_upgrade() {
    start_wasi();
}

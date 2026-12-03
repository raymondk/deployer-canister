//! Canister calls, made by this canister.
//!
//! Where `icp-cli` signs requests with the user's identity and sends them to a
//! replica, the deployer makes inter-canister calls. It stands where the CLI's
//! `--proxy` canister stands — it *is* the canister every call comes from — so
//! [`Authority`] makes no difference here, and neither does a route to a
//! canister: the management canister works out where a call belongs from its
//! argument when a canister is the one calling.

use async_trait::async_trait;
use candid::{Encode, Principal};
use ic_cdk::call::{Call as IcCall, CallFailed};
use ic_management_canister_types::{
    CanisterInfoArgs, CanisterInfoResult, CanisterMetadataArgs, CanisterMetadataResult,
};
use icp_project::calls::{Authority, Call, CallError, CanisterCalls, RouteTo};
use plugin_runner::Platform;

use crate::drive::{InFlight, Solo};

/// The method this canister calls on itself to end a message early.
pub const YIELD_METHOD: &str = "__deployer_yield";

/// Instructions one message may use before the next checkpoint yields.
///
/// A message is stopped at 40 billion. A checkpoint is reached at least every
/// slice of plugin execution, which is far less than the difference.
const YIELD_AFTER_INSTRUCTIONS: u64 = 10_000_000_000;

#[derive(Debug)]
struct Unsupported(&'static str);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is not available to a canister", self.0)
    }
}

impl std::error::Error for Unsupported {}

pub struct IcCalls {
    me: Principal,
    in_flight: InFlight,
}

impl IcCalls {
    pub fn new(me: Principal, in_flight: InFlight) -> Self {
        Self { me, in_flight }
    }

    pub async fn raw(
        &self,
        canister: Principal,
        method: &str,
        arg: &[u8],
        cycles: u128,
    ) -> Result<Vec<u8>, CallError> {
        let _in_flight = self.in_flight.enter();
        let outcome = Solo(async {
            IcCall::unbounded_wait(canister, method)
                .with_raw_args(arg)
                .with_cycles(cycles)
                .await
        })
        .await;
        match outcome {
            Ok(response) => Ok(response.into_bytes()),
            // A canister is told how a call was rejected with a reject code
            // and a message, not with the `IC0xxx` error code a replica gives
            // an agent. `icp-project` falls back on the message without one.
            Err(CallFailed::CallRejected(rejected)) => Err(CallError::Rejected {
                canister,
                method: method.to_owned(),
                code: None,
                message: rejected.reject_message().to_owned(),
            }),
            Err(other) => Err(CallError::failed(canister, method, other)),
        }
    }

    async fn dispatch(&self, call: Call) -> Result<Vec<u8>, CallError> {
        let callee = match call.route {
            // A subnet's own id answers management calls meant for that subnet.
            RouteTo::Subnet(subnet) if call.canister == Principal::management_canister() => subnet,
            _ => call.canister,
        };
        self.raw(callee, &call.method, &call.arg, call.cycles).await
    }

    async fn info(&self, canister: Principal) -> Result<Option<CanisterInfoResult>, CallError> {
        let method = "canister_info";
        let arg = Encode!(&CanisterInfoArgs {
            canister_id: canister,
            num_requested_changes: None,
        })
        .map_err(|e| CallError::failed(canister, method, e))?;
        match self.raw(Principal::management_canister(), method, &arg, 0).await {
            Ok(reply) => {
                let (info,): (CanisterInfoResult,) = candid::decode_args(&reply)
                    .map_err(|e| CallError::failed(canister, method, e))?;
                Ok(Some(info))
            }
            Err(err) if err.is_canister_not_found() => Ok(None),
            Err(err) => Err(err),
        }
    }
}

#[async_trait]
impl CanisterCalls for IcCalls {
    fn caller(&self) -> Principal {
        self.me
    }

    async fn update(&self, call: Call) -> Result<Vec<u8>, CallError> {
        self.dispatch(call).await
    }

    /// A canister cannot make a query, only a call that runs the query method
    /// as an update. The reply is the same, and goes through consensus.
    async fn query(&self, call: Call) -> Result<Vec<u8>, CallError> {
        self.dispatch(call).await
    }

    async fn metadata_section(
        &self,
        canister: Principal,
        path: &str,
        _authority: Authority,
    ) -> Result<Option<Vec<u8>>, CallError> {
        let method = "canister_metadata";
        let arg = Encode!(&CanisterMetadataArgs {
            canister_id: canister,
            name: path.to_owned(),
        })
        .map_err(|e| CallError::failed(canister, method, e))?;
        match self.raw(Principal::management_canister(), method, &arg, 0).await {
            Ok(reply) => {
                let (metadata,): (CanisterMetadataResult,) = candid::decode_args(&reply)
                    .map_err(|e| CallError::failed(canister, method, e))?;
                Ok(Some(metadata.value))
            }
            Err(err) => {
                let absent = err.message().is_some_and(|message| {
                    message.contains("has no Wasm module and hence no metadata is available")
                        || message.contains("has no metadata section with the name")
                });
                if absent { Ok(None) } else { Err(err) }
            }
        }
    }

    async fn controllers(&self, canister: Principal) -> Result<Option<Vec<Principal>>, CallError> {
        Ok(self.info(canister).await?.map(|info| info.controllers))
    }

    async fn module_hash(&self, canister: Principal) -> Result<Option<Vec<u8>>, CallError> {
        Ok(self.info(canister).await?.and_then(|info| info.module_hash))
    }

    async fn subnet_of(&self, canister: Principal) -> Result<Principal, CallError> {
        Err(CallError::failed(
            canister,
            "subnet_of",
            Unsupported("looking up the subnet of a canister"),
        ))
    }

    async fn subnet_uses_engine_operator(&self, _subnet: Principal) -> Result<bool, CallError> {
        Ok(false)
    }
}

/// How a sync plugin's execution is fitted into canister messages.
pub struct IcPlatform {
    me: Principal,
    in_flight: InFlight,
    /// The deployment the plugin runs for, to say so in the log.
    deployment: u64,
    /// Messages the plugin's execution has been split over so far.
    yields: std::sync::atomic::AtomicU64,
}

impl IcPlatform {
    pub fn new(me: Principal, in_flight: InFlight, deployment: u64) -> Self {
        Self { me, in_flight, deployment, yields: Default::default() }
    }
}

#[async_trait]
impl Platform for IcPlatform {
    async fn checkpoint(&self) -> Result<(), String> {
        if ic_cdk::api::instruction_counter() < YIELD_AFTER_INSTRUCTIONS {
            return Ok(());
        }
        // Calling ourselves ends this message; the rest of the plugin's run
        // continues in the callback, with a fresh instruction limit.
        let _in_flight = self.in_flight.enter();
        let yields = self.yields.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if yields.is_power_of_two() {
            ic_cdk::println!(
                "deploy {} sync plugin: continuing in a new message ({yields} so far)",
                self.deployment
            );
        }
        Solo(async { IcCall::unbounded_wait(self.me, YIELD_METHOD).await })
            .await
            .map(|_| ())
            .map_err(|e| format!("failed to continue in a new message: {e}"))
    }

    fn now(&self) -> u64 {
        ic_cdk::api::time()
    }
}

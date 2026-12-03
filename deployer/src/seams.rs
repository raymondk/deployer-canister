//! The rest of what `icp_project::host::Host` asks for, as a canister has it.
//!
//! Each of these stands in for something the CLI keeps on disk or reaches over
//! the network, and lives only as long as one `deploy` call.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use candid::Principal;
use icp_events::StepReporter;
use icp_project::canister::build::{Build, BuildError, Params as BuildParams};
use icp_project::canister::sync::script::{ScriptInvocation, ScriptRunError, ScriptRunner};
use icp_project::canister::wasm::{Fetch, FetchError};
use icp_project::files::FileSystem;
use icp_project::manifest::prebuilt::SourceField;
use icp_project::manifest::BuildStep;
use icp_project::manifest::{ProjectRootLocate, ProjectRootLocateError};
use icp_project::network::{
    Access as NetworkAccessor, AccessError, CollectFriendlyDomains, Configuration, NetworkAccess,
    NetworkUrls,
};
use icp_project::random::{Random, RandomError};
use icp_project::store_artifact::{self, LookupArtifactError, SaveError};
use icp_project::store_id::{self, CleanupError, IdMapping, LookupIdError, RegisterError, UnregisterError};
use icp_project::Network;
use sha2::{Digest, Sha256};

#[derive(Debug)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// The project is wherever the bundle was unpacked.
pub struct Root(pub Utf8PathBuf);

impl ProjectRootLocate for Root {
    fn locate(&self) -> Result<Utf8PathBuf, ProjectRootLocateError> {
        Ok(self.0.clone())
    }

    fn locate_member(&self) -> Result<Utf8PathBuf, ProjectRootLocateError> {
        Ok(self.0.clone())
    }
}

/// Canister ids, kept in memory. The CLI keeps them under `.icp/`.
///
/// Starting empty on every call is what makes each call a fresh deployment.
#[derive(Default)]
pub struct Ids(Mutex<BTreeMap<String, IdMapping>>);

impl store_id::Access for Ids {
    fn register(
        &self,
        _is_cache: bool,
        env: &str,
        canister_name: &str,
        canister_id: Principal,
    ) -> Result<(), RegisterError> {
        let mut ids = self.0.lock().unwrap();
        let mapping = ids.entry(env.to_owned()).or_default();
        if let Some(id) = mapping.get(canister_name) {
            return Err(RegisterError::AlreadyRegistered {
                env: env.to_owned(),
                canister_name: canister_name.to_owned(),
                id: *id,
            });
        }
        mapping.insert(canister_name.to_owned(), canister_id);
        Ok(())
    }

    fn unregister(
        &self,
        _is_cache: bool,
        env: &str,
        canister_name: &str,
    ) -> Result<(), UnregisterError> {
        if let Some(mapping) = self.0.lock().unwrap().get_mut(env) {
            mapping.remove(canister_name);
        }
        Ok(())
    }

    fn lookup(
        &self,
        _is_cache: bool,
        env: &str,
        canister_name: &str,
    ) -> Result<Principal, LookupIdError> {
        self.0
            .lock()
            .unwrap()
            .get(env)
            .and_then(|mapping| mapping.get(canister_name).copied())
            .ok_or_else(|| LookupIdError::IdNotFound {
                env: env.to_owned(),
                canister_name: canister_name.to_owned(),
            })
    }

    fn lookup_by_environment(&self, _is_cache: bool, env: &str) -> Result<IdMapping, LookupIdError> {
        Ok(self.0.lock().unwrap().get(env).cloned().unwrap_or_default())
    }

    fn cleanup(&self, _is_cache: bool, env: &str) -> Result<(), CleanupError> {
        self.0.lock().unwrap().remove(env);
        Ok(())
    }
}

/// Build output, kept in memory. The CLI keeps it under `.icp/cache/artifacts`.
#[derive(Default)]
pub struct Artifacts(Mutex<HashMap<String, Arc<Vec<u8>>>>);

#[async_trait]
impl store_artifact::Access for Artifacts {
    async fn save(&self, name: &str, wasm: &[u8]) -> Result<(), SaveError> {
        self.0.lock().unwrap().insert(name.to_owned(), Arc::new(wasm.to_vec()));
        Ok(())
    }

    async fn lookup(&self, name: &str) -> Result<Vec<u8>, LookupArtifactError> {
        match self.0.lock().unwrap().get(name) {
            Some(wasm) => Ok(wasm.as_ref().clone()),
            None => Err(LookupArtifactError::LookupArtifactNotFound { name: name.to_owned() }),
        }
    }
}

/// Finds a wasm module in the bundle and checks it against its digest.
///
/// A bundle carries every module it needs, so a module to download is refused
/// (and an untrusted project is refused one before it gets this far).
pub struct BundledWasm(pub Arc<dyn FileSystem>);

#[async_trait]
impl Fetch for BundledWasm {
    async fn wasm(
        &self,
        source: &SourceField,
        base_dir: &Utf8Path,
        sha256: Option<&str>,
        reporter: &StepReporter,
    ) -> Result<Utf8PathBuf, FetchError> {
        let local = match source {
            SourceField::Local(local) => local,
            SourceField::Remote(remote) => {
                return Err(FetchError::new(Refused(format!(
                    "'{}' would have to be downloaded, and a bundle holds every module it needs",
                    remote.url
                ))));
            }
        };
        let path = base_dir.join(&local.path);
        if let Some(expected) = sha256 {
            reporter.info(format!("Reading wasm: {}", local.path));
            let bytes = self.0.read(&path).await.map_err(FetchError::new)?;
            reporter.info("Verifying checksum");
            let actual = hex::encode(Sha256::digest(&bytes));
            if actual != expected {
                return Err(FetchError::new(Refused(format!(
                    "checksum mismatch for '{}': expected {expected}, got {actual}",
                    local.path
                ))));
            }
        }
        Ok(path)
    }
}

/// "Builds" a canister whose module the bundle already holds.
///
/// The same steps as `icp-project`'s own pre-built build, which is compiled
/// only for a host because it sits next to the one that runs scripts.
pub struct Prebuilt {
    pub wasm: Arc<dyn Fetch>,
    pub files: Arc<dyn FileSystem>,
}

#[async_trait]
impl Build for Prebuilt {
    async fn build(
        &self,
        step: &BuildStep,
        params: &BuildParams,
        reporter: &StepReporter,
    ) -> Result<(), BuildError> {
        let adapter = match step {
            BuildStep::Prebuilt(adapter) => adapter,
            BuildStep::Script(_) => {
                return Err(BuildError::new(Refused(
                    "a canister cannot run a build script; bundle the project first".to_owned(),
                )));
            }
        };
        let source = self
            .wasm
            .wasm(&adapter.source, &params.path, adapter.sha256.as_deref(), reporter)
            .await
            .map_err(BuildError::new)?;
        reporter.info(format!("Writing WASM file: {}", params.output));
        self.files.copy(&source, &params.output).await.map_err(BuildError::new)
    }
}

/// Refuses script sync steps, which need a shell.
pub struct NoScripts;

#[async_trait]
impl ScriptRunner for NoScripts {
    async fn run_script(
        &self,
        _invocation: ScriptInvocation,
        _reporter: &StepReporter,
    ) -> Result<Vec<String>, ScriptRunError> {
        Err(ScriptRunError {
            source: Box::new(Refused(
                "a canister cannot run a sync script; only sync plugins are run".to_owned(),
            )),
        })
    }
}

/// The network's addresses, taken from the project's own description of it.
///
/// Only a connected network has any to give: a managed network is one the CLI
/// starts on the user's machine, and there is no such thing in here.
pub struct Networks;

#[async_trait]
impl NetworkAccessor for Networks {
    async fn access(&self, network: &Network) -> Result<NetworkAccess, AccessError> {
        Err(AccessError::new(Refused(format!(
            "a canister holds no root key for network '{}', and needs none: it verifies nothing \
             it is told by the subnet it runs on",
            network.name
        ))))
    }

    async fn urls(&self, network: &Network) -> Result<NetworkUrls, AccessError> {
        match &network.configuration {
            Configuration::Connected { connected } => Ok(NetworkUrls {
                api_url: connected.api_url.clone(),
                http_gateway_url: connected.http_gateway_url.clone(),
            }),
            Configuration::Managed { .. } => Err(AccessError::new(Refused(format!(
                "network '{}' is a managed network, which only exists on the machine that runs it",
                network.name
            )))),
        }
    }

    async fn publish_friendly_domains(
        &self,
        _network: &Network,
        _collect: &CollectFriendlyDomains<'_>,
    ) {
    }
}

/// Picks by the clock. Only used to choose among subnets, which the deployer
/// never does: it creates canisters on its own.
pub struct ByTheClock(pub fn() -> u64);

#[async_trait]
impl Random for ByTheClock {
    async fn index_below(&self, count: usize) -> Result<Option<usize>, RandomError> {
        Ok((count > 0).then(|| ((self.0)() % count as u64) as usize))
    }
}

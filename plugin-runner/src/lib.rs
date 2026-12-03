//! Runs icp-cli sync plugins on the wasmi interpreter.
//!
//! icp-cli runs a sync plugin — a WebAssembly component — on wasmtime
//! (`icp-sync-plugin`). wasmtime compiles to machine code, runs the guest on a
//! fiber and serves WASI from the operating system, none of which exists
//! inside a canister. This crate is another implementation of the same seam,
//! [`icp_project::canister::sync::plugin::Run`], that needs only what a
//! canister has: it interprets the plugin, serves WASI from memory, and parks
//! the guest whenever it has to wait for the world outside.
//!
//! What a plugin is given, and what it is refused, follows `icp-sync-plugin`:
//! the same interface versions, the same inputs, the same checks on declared
//! paths, the same capture of its output.

pub mod abi;
pub mod component;
pub mod wasi;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use candid::Principal;
use icp_project::calls::{Authority, Call, CanisterCalls};
use icp_project::canister::sync::declared::covering_dirs;
use icp_project::canister::sync::plugin::{CallableCanisters, Invocation, KeyedPath, Run, RunError};
use icp_project::error::flatten;
use icp_project::files::FileSystem;

use abi::Val;
use component::{Error, Host, Instance};
use wasi::{Node, Wasi};

/// What the runner needs from where it runs, beyond files and canister calls.
#[async_trait]
pub trait Platform: Send + Sync {
    /// Called between slices of a plugin's execution, and around each of its
    /// imports. Somewhere that bounds how long code may run without yielding —
    /// a canister message — yields here; an error stops the plugin.
    async fn checkpoint(&self) -> Result<(), String>;

    /// Nanoseconds since the Unix epoch.
    fn now(&self) -> u64;
}

/// What one plugin run may consume.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Linear memory, across every memory the plugin's component has.
    pub memory_bytes: usize,
    /// Slices of execution (see [`Platform::checkpoint`]) before the plugin
    /// is stopped as a runaway. One slice is a few tens of millions of wasm
    /// instructions.
    pub slices: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { memory_bytes: 1 << 30, slices: 100_000 }
    }
}

/// The plugin runner. One implementation of icp-project's plugin seam.
pub struct Wasmi {
    files: Arc<dyn FileSystem>,
    platform: Arc<dyn Platform>,
    limits: Limits,
}

impl Wasmi {
    pub fn new(files: Arc<dyn FileSystem>, platform: Arc<dyn Platform>, limits: Limits) -> Self {
        Self { files, platform, limits }
    }
}

/// Why a plugin run failed. The messages are icp-cli's, so a failure reads
/// the same whichever runtime met it.
#[derive(Debug)]
pub struct RunPluginError(String);

impl fmt::Display for RunPluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RunPluginError {}

macro_rules! fail {
    ($($arg:tt)*) => { return Err(RunPluginError(format!($($arg)*))) };
}

/// Which version of the sync-plugin interface a component was built against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PluginAbi {
    /// `icp:sync-plugin@0.2.x`: calls choose a target, entries are named.
    V2,
    /// `icp:sync-plugin@0.1.x`: calls reach the synced canister only.
    V1,
}

const TYPES_INTERFACE_PREFIX: &str = "icp:sync-plugin/types@";

/// Read the interface version off the component's own imports.
fn detect_plugin_abi(wasm: &[u8], path: &Utf8Path) -> Result<PluginAbi, RunPluginError> {
    let unsupported = |detail: String| {
        RunPluginError(format!(
            "wasm component at {path} does not implement a supported sync-plugin interface ({detail}). \
             Supported: icp:sync-plugin@0.1 and icp:sync-plugin@0.2."
        ))
    };
    let imports = component::import_names(wasm)
        .map_err(|e| RunPluginError(format!("failed to load wasm component from {path}: {e}")))?;
    let Some(raw) = imports.iter().find_map(|name| name.strip_prefix(TYPES_INTERFACE_PREFIX)) else {
        return Err(unsupported(format!("no {TYPES_INTERFACE_PREFIX}<version> import found")));
    };
    let version = semver::Version::parse(raw)
        .map_err(|e| unsupported(format!("interface version '{raw}' is not valid semver: {e}")))?;
    let matches = |req: &str| semver::VersionReq::parse(req).expect("valid req").matches(&version);
    if matches("^0.2") {
        Ok(PluginAbi::V2)
    } else if matches("^0.1") {
        Ok(PluginAbi::V1)
    } else {
        Err(unsupported(format!("unsupported interface version {version}")))
    }
}

/// Reject a manifest that declared its paths in a form the plugin's interface
/// cannot carry.
fn check_declared_forms(
    abi: PluginAbi,
    path: &Utf8Path,
    dirs: &[KeyedPath],
    files: &[KeyedPath],
) -> Result<(), RunPluginError> {
    match abi {
        PluginAbi::V1 => {
            for entry in dirs.iter().chain(files) {
                if let Some(key) = &entry.key {
                    fail!(
                        "the plugin at {path} implements icp:sync-plugin@0.1, whose entries carry no name, \
                         but '{}' was declared under the name '{key}'. Write `dirs:`/`files:` as a \
                         plain list of paths, or rebuild the plugin against icp:sync-plugin@0.2.",
                        entry.path
                    );
                }
            }
        }
        PluginAbi::V2 => {
            if let Some(entry) = dirs.first() {
                fail!(
                    "the plugin at {path} implements icp:sync-plugin@0.2, which has no separate `dirs:` \
                     setting. List the directory '{}' under `files:` instead — the host tells a \
                     directory from a file by what is on disk.",
                    entry.path
                );
            }
            for entry in files {
                if entry.key.is_none() {
                    fail!(
                        "the plugin at {path} implements icp:sync-plugin@0.2, which names every entry, but \
                         '{}' was declared in a plain list. Write `files:` as a map of name → path, \
                         or rebuild the plugin against icp:sync-plugin@0.1.",
                        entry.path
                    );
                }
            }
        }
    }
    Ok(())
}

/// A declared entry, resolved to where it is and what was found there.
struct ResolvedEntry {
    key: Option<String>,
    /// The path as the manifest wrote it: what the guest sees.
    path: String,
    host_path: Utf8PathBuf,
    /// The file's contents, or `None` for a directory.
    content: Option<String>,
}

/// Where `declared` lands when read from `base`, a `..`-free position below
/// the sandbox root. The entry may rise out of the base directory into the
/// rest of the project; it may not rise above the root, or be absolute.
fn resolve(root: &Utf8Path, base: &[&str], declared: &str) -> Result<Utf8PathBuf, RunPluginError> {
    let mut parts: Vec<&str> = base.to_vec();
    for component in Utf8Path::new(declared).components() {
        match component {
            Utf8Component::Normal(name) => parts.push(name),
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                if parts.pop().is_none() {
                    fail!(
                        "plugin path '{declared}' resolves outside '{root}'; \
                         a plugin may only read paths inside the project directory"
                    );
                }
            }
            Utf8Component::RootDir | Utf8Component::Prefix(_) => {
                fail!("plugin path '{declared}' is not a relative path (absolute paths are not allowed)")
            }
        }
    }
    Ok(parts.iter().fold(root.to_owned(), |path, part| path.join(part)))
}

/// `base`'s position below `root`, or `None` when it lies outside it.
fn base_within_root<'a>(root: &Utf8Path, base: &'a Utf8Path) -> Option<Vec<&'a str>> {
    let rel = base.strip_prefix(root).ok()?;
    rel.components()
        .map(|component| match component {
            Utf8Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// Read a directory and everything below it into memory.
async fn snapshot(files: &dyn FileSystem, path: &Utf8Path) -> Result<Node, RunPluginError> {
    let mut children = BTreeMap::new();
    let entries = files
        .read_dir(path)
        .await
        .map_err(|e| RunPluginError(format!("failed to preopen directory '{path}' for the plugin: {}", flatten(&e))))?;
    for entry in entries {
        let Some(name) = entry.file_name() else { continue };
        let node = if files.is_dir(&entry).await {
            Box::pin(snapshot(files, &entry)).await?
        } else {
            Node::File(files.read(&entry).await.map_err(|e| {
                RunPluginError(format!("failed to read '{entry}' for the plugin: {}", flatten(&e)))
            })?)
        };
        children.insert(name.to_owned(), Arc::new(node));
    }
    Ok(Node::Dir(children))
}

/// Serves a plugin's imports: WASI from memory, canister calls through the
/// invocation's [`CanisterCalls`].
struct PluginHost {
    abi: PluginAbi,
    wasi: Wasi,
    platform: Arc<dyn Platform>,
    calls: Arc<dyn CanisterCalls>,
    host_canister_id: Principal,
    callable: CallableCanisters,
    slices_left: u64,
}

impl PluginHost {
    /// Which canister a request addresses: the one being synced, or one the
    /// step listed as callable.
    fn target(&self, request: &Val) -> Result<Result<Principal, String>, Error> {
        if self.abi == PluginAbi::V1 {
            // The legacy interface has no target field.
            return Ok(Ok(self.host_canister_id));
        }
        Ok(match request.field("target")?.case()? {
            ("host", _) => Ok(self.host_canister_id),
            ("name", Some(name)) => {
                let name = name.as_str()?;
                self.callable.by_name.get(name).copied().ok_or_else(|| {
                    format!(
                        "plugin is not permitted to call canister '{name}': declare it in the sync step's \
                         `canisters` list to allow it"
                    )
                })
            }
            (other, _) => return Err(Error::Trap(format!("unknown call target '{other}'"))),
        })
    }

    async fn canister_call(&mut self, request: &Val) -> Result<Val, Error> {
        let target = match self.target(request)? {
            Ok(target) => target,
            Err(message) => return Ok(Val::err(Val::String(message))),
        };
        let method = request.field("method")?.as_str()?.to_owned();
        let arg = request.field("arg")?.as_bytes()?.to_vec();
        let query = request.field("call-type")?.case()?.0 == "query";
        let direct = request.field("direct")?.as_bool()?;
        let cycles = request.field("cycles")?.as_u64()?;

        let mut call = Call::new(target, method, arg).with_cycles(cycles.into());
        // A query goes to the target itself whichever way the plugin asked.
        if direct || query {
            call = call.direct();
        }
        let result = match query {
            false => self.calls.update(call).await,
            true => self.calls.query(call).await,
        };
        Ok(match result {
            Ok(reply) => Val::ok(Val::Bytes(reply)),
            Err(err) => Val::err(Val::String(flatten(&err))),
        })
    }

    async fn metadata_section(&mut self, request: &Val) -> Result<Val, Error> {
        let target = match self.target(request)? {
            Ok(target) => target,
            Err(message) => return Ok(Val::err(Val::String(message))),
        };
        let name = request.field("name")?.as_str()?.to_owned();
        let authority = match request.field("direct")?.as_bool()? {
            true => Authority::Direct,
            false => Authority::Mediated,
        };
        Ok(match self.calls.metadata_section(target, &name, authority).await {
            Ok(Some(section)) => Val::ok(Val::some(Val::Bytes(section))),
            Ok(None) => Val::ok(Val::none()),
            Err(err) => Val::err(Val::String(flatten(&err))),
        })
    }
}

#[async_trait]
impl Host for PluginHost {
    async fn call(&mut self, interface: &str, name: &str, args: Vec<Val>) -> Result<Option<Val>, Error> {
        let request = || args.first().ok_or_else(|| Error::Trap("missing request".to_owned()));
        match (interface, name) {
            ("", "canister-call") => self.canister_call(request()?).await.map(Some),
            ("", "canister-metadata-section") => self.metadata_section(request()?).await.map(Some),
            _ => {
                // Any 0.2.x of a WASI interface is served by the same function.
                let interface = interface.split('@').next().unwrap_or(interface);
                self.wasi.set_now(self.platform.now());
                self.wasi.call(interface, name, &args)
            }
        }
    }

    fn drop_resource(&mut self, handle: u32) {
        self.wasi.drop_resource(handle);
    }

    async fn checkpoint(&mut self) -> Result<(), Error> {
        if self.slices_left == 0 {
            return Err(Error::Host(
                "plugin exceeded the compute limit for one plugin run".to_owned(),
            ));
        }
        self.slices_left -= 1;
        self.platform.checkpoint().await.map_err(Error::Host)
    }
}

fn strings(values: impl IntoIterator<Item = String>) -> Val {
    Val::List(values.into_iter().map(Val::String).collect())
}

fn optional(value: Option<String>) -> Val {
    match value {
        Some(value) => Val::some(Val::String(value)),
        None => Val::none(),
    }
}

impl Wasmi {
    async fn resolve_entries(
        &self,
        abi: PluginAbi,
        root: &Utf8Path,
        base: &[&str],
        declared: &[KeyedPath],
        dirs_only: bool,
    ) -> Result<Vec<ResolvedEntry>, RunPluginError> {
        let mut entries = Vec::with_capacity(declared.len());
        for KeyedPath { key, path } in declared {
            // Symlinks are not looked for: the filesystem a bundle is unpacked
            // into has none.
            let host_path = resolve(root, base, path)?;
            let is_dir = self.files.is_dir(&host_path).await;
            let content = if dirs_only {
                if !is_dir {
                    fail!("plugin dir '{path}' is not an existing directory");
                }
                None
            } else if abi == PluginAbi::V2 && is_dir {
                None
            } else {
                Some(self.files.read_to_string(&host_path).await.map_err(|e| {
                    RunPluginError(format!("failed to read plugin input file at {host_path}: {}", flatten(&e)))
                })?)
            };
            entries.push(ResolvedEntry { key: key.clone(), path: path.clone(), host_path, content });
        }
        Ok(entries)
    }

    async fn run_plugin(&self, invocation: Invocation) -> Result<Vec<String>, RunPluginError> {
        let Invocation {
            wasm_path,
            base_dir,
            project_dir,
            dirs,
            files,
            fields,
            host_canister_id,
            calls,
            proxy,
            environment,
            api_url,
            gateway_url,
            canister_ids,
            callable,
            reporter,
        } = invocation;

        let wasm = self
            .files
            .read(&wasm_path)
            .await
            .map_err(|e| RunPluginError(format!("failed to load wasm component from {wasm_path}: {}", flatten(&e))))?;
        let abi = detect_plugin_abi(&wasm, &wasm_path)?;
        check_declared_forms(abi, &wasm_path, &dirs, &files)?;

        // Declared paths are written relative to the canister directory but
        // confined to the project directory. A canister directory outside the
        // project is its own root.
        let (root, base) = match base_within_root(&project_dir, &base_dir) {
            Some(base) => (&project_dir, base),
            None => (&base_dir, Vec::new()),
        };
        let dir_entries = self.resolve_entries(abi, root, &base, &dirs, true).await?;
        let file_entries = self.resolve_entries(abi, root, &base, &files, false).await?;

        // One preopen per distinct tree, each seen by the guest at the path
        // the manifest wrote.
        let declared_dirs: Vec<&ResolvedEntry> =
            dir_entries.iter().chain(&file_entries).filter(|entry| entry.content.is_none()).collect();
        let host_paths: BTreeMap<&str, &Utf8PathBuf> =
            declared_dirs.iter().map(|entry| (entry.path.as_str(), &entry.host_path)).collect();
        let mut preopens = Vec::new();
        for dir in covering_dirs(declared_dirs.iter().map(|entry| entry.path.as_str())) {
            let tree = snapshot(self.files.as_ref(), host_paths[dir]).await?;
            preopens.push((dir.to_owned(), Arc::new(tree)));
        }

        let mut host = PluginHost {
            abi,
            wasi: Wasi::new(preopens, reporter, self.platform.now()),
            platform: self.platform.clone(),
            calls: calls.clone(),
            host_canister_id,
            callable,
            slices_left: self.limits.slices,
        };

        let input = match abi {
            PluginAbi::V2 => {
                let (dir_inputs, file_inputs): (Vec<_>, Vec<_>) =
                    file_entries.into_iter().partition(|entry| entry.content.is_none());
                let key = |entry: &ResolvedEntry| Val::String(entry.key.clone().expect("v0.2.0 entries all carry a key"));
                Val::record([
                    ("canister-id", Val::String(host_canister_id.to_text())),
                    ("environment", Val::String(environment)),
                    ("api-url", Val::String(api_url.to_string())),
                    ("gateway-url", optional(gateway_url.map(|url| url.to_string()))),
                    (
                        "dirs",
                        Val::List(
                            dir_inputs
                                .iter()
                                .map(|entry| Val::record([("key", key(entry)), ("path", Val::String(entry.path.clone()))]))
                                .collect(),
                        ),
                    ),
                    (
                        "files",
                        Val::List(
                            file_inputs
                                .iter()
                                .map(|entry| {
                                    Val::record([
                                        ("key", key(entry)),
                                        ("name", Val::String(entry.path.clone())),
                                        ("content", Val::String(entry.content.clone().unwrap_or_default())),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                    (
                        "fields",
                        Val::List(
                            fields
                                .into_iter()
                                .map(|(name, value)| Val::record([("name", Val::String(name)), ("value", Val::String(value))]))
                                .collect(),
                        ),
                    ),
                    ("identity-principal", Val::String(calls.caller().to_text())),
                    ("proxy-canister-id", optional(proxy.map(|p| p.to_text()))),
                    (
                        "canister-ids",
                        Val::List(
                            canister_ids
                                .into_iter()
                                .map(|(name, id)| Val::record([("name", Val::String(name)), ("id", Val::String(id.to_text()))]))
                                .collect(),
                        ),
                    ),
                ])
            }
            PluginAbi::V1 => Val::record([
                ("canister-id", Val::String(host_canister_id.to_text())),
                ("environment", Val::String(environment)),
                ("dirs", strings(dir_entries.into_iter().map(|entry| entry.path))),
                (
                    "files",
                    Val::List(
                        file_entries
                            .into_iter()
                            .map(|entry| {
                                Val::record([
                                    ("name", Val::String(entry.path)),
                                    ("content", Val::String(entry.content.unwrap_or_default())),
                                ])
                            })
                            .collect(),
                    ),
                ),
                ("identity-principal", Val::String(calls.caller().to_text())),
                ("proxy-canister-id", optional(proxy.map(|p| p.to_text()))),
            ]),
        };

        // Loading a component is the one long stretch that cannot be parked.
        host.checkpoint().await.map_err(|e| RunPluginError(e.to_string()))?;
        let mut instance = Instance::new(&wasm, self.limits.memory_bytes)
            .map_err(|e| RunPluginError(format!("failed to instantiate wasm component at {wasm_path}: {e}")))?;
        drop(wasm);

        let outcome = instance.call("exec", &[input], &mut host).await;
        host.wasi.finish();
        match outcome {
            Ok(Some(Val::Result(Ok(_)))) => Ok(std::mem::take(&mut host.wasi.retained)),
            Ok(Some(Val::Result(Err(Some(message))))) => match *message {
                Val::String(message) => fail!("plugin returned error: {message}"),
                other => fail!("plugin returned error: {other:?}"),
            },
            Ok(other) => fail!("failed to call exec() on plugin at {wasm_path}: unexpected result {other:?}"),
            Err(Error::Host(message)) => fail!("{message}"),
            Err(e) => fail!("failed to call exec() on plugin at {wasm_path}: {e}"),
        }
    }
}

#[async_trait]
impl Run for Wasmi {
    async fn run(&self, invocation: Invocation) -> Result<Vec<String>, RunError> {
        self.run_plugin(invocation).await.map_err(RunError::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_paths_stay_inside_the_root() {
        let root = Utf8Path::new("/project");
        let at = |base: &[&str], rel: &str| resolve(root, base, rel).map(|p| p.to_string()).map_err(|e| e.0);
        assert_eq!(at(&["backend"], "a/b").unwrap(), "/project/backend/a/b");
        assert_eq!(at(&["backend"], "./a").unwrap(), "/project/backend/a");
        assert_eq!(at(&["backend"], "../shared").unwrap(), "/project/shared");
        assert_eq!(at(&["backend"], "..").unwrap(), "/project");
        assert!(at(&["backend"], "../..").unwrap_err().contains("resolves outside"));
        assert!(at(&[], "../a").unwrap_err().contains("resolves outside"));
        assert!(at(&["backend"], "/abs").unwrap_err().contains("not a relative path"));
    }

    #[test]
    fn a_base_outside_the_root_is_its_own_root() {
        let within = |root: &str, base: &str| {
            base_within_root(Utf8Path::new(root), Utf8Path::new(base)).map(|parts| parts.join("/"))
        };
        assert_eq!(within("/project", "/project/a/b").as_deref(), Some("a/b"));
        assert_eq!(within("/project", "/project").as_deref(), Some(""));
        assert_eq!(within("/project", "/elsewhere"), None);
    }
}

//! Runs the sync plugin out of `assets/hello.icp` natively, against canister
//! calls that are recorded and refused. That is as far as a plugin gets with
//! no canister behind it, and it is enough to show the component loads, its
//! WASI imports are served and its first call comes out as written.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use candid::Principal;
use icp_project::calls::{Authority, Call, CallError, CanisterCalls};
use icp_project::canister::sync::plugin::{CallableCanisters, Invocation, KeyedPath, Run};
use icp_project::files::{FileSystem, FsError, Scratch};
use plugin_runner::{Limits, Platform, Wasmi};

struct StdFs;

fn io<T>(result: std::io::Result<T>) -> Result<T, FsError> {
    result.map_err(FsError::new)
}

#[async_trait]
impl FileSystem for StdFs {
    async fn read(&self, path: &Utf8Path) -> Result<Vec<u8>, FsError> {
        io(std::fs::read(path))
    }
    async fn read_to_string(&self, path: &Utf8Path) -> Result<String, FsError> {
        io(std::fs::read_to_string(path))
    }
    async fn write(&self, path: &Utf8Path, contents: &[u8]) -> Result<(), FsError> {
        io(std::fs::write(path, contents))
    }
    async fn create_dir_all(&self, path: &Utf8Path) -> Result<(), FsError> {
        io(std::fs::create_dir_all(path))
    }
    async fn copy(&self, from: &Utf8Path, to: &Utf8Path) -> Result<(), FsError> {
        io(std::fs::copy(from, to).map(|_| ()))
    }
    async fn exists(&self, path: &Utf8Path) -> bool {
        path.exists()
    }
    async fn is_file(&self, path: &Utf8Path) -> bool {
        path.is_file()
    }
    async fn is_dir(&self, path: &Utf8Path) -> bool {
        path.is_dir()
    }
    async fn read_dir(&self, path: &Utf8Path) -> Result<Vec<Utf8PathBuf>, FsError> {
        let mut entries = Vec::new();
        for entry in io(path.read_dir_utf8())? {
            entries.push(io(entry)?.path().to_owned());
        }
        Ok(entries)
    }
    async fn canonicalize(&self, path: &Utf8Path) -> Option<Utf8PathBuf> {
        path.canonicalize_utf8().ok()
    }
    async fn scratch_dir(&self) -> Result<Box<dyn Scratch>, FsError> {
        unimplemented!("the runner writes nothing")
    }
}

struct NoLimits;

#[async_trait]
impl Platform for NoLimits {
    async fn checkpoint(&self) -> Result<(), String> {
        Ok(())
    }
    fn now(&self) -> u64 {
        1_700_000_000_000_000_000
    }
}

#[derive(Default)]
struct Refusing {
    seen: Mutex<Vec<(String, Principal, usize)>>,
}

impl Refusing {
    fn refuse(&self, kind: &str, call: Call) -> Result<Vec<u8>, CallError> {
        self.seen.lock().unwrap().push((format!("{kind} {}", call.method), call.canister, call.arg.len()));
        Err(CallError::Rejected {
            canister: call.canister,
            method: call.method,
            code: Some("IC0000".to_owned()),
            message: "no canister here".to_owned(),
        })
    }
}

#[async_trait]
impl CanisterCalls for Refusing {
    fn caller(&self) -> Principal {
        Principal::anonymous()
    }
    async fn update(&self, call: Call) -> Result<Vec<u8>, CallError> {
        self.refuse("update", call)
    }
    async fn query(&self, call: Call) -> Result<Vec<u8>, CallError> {
        self.refuse("query", call)
    }
    async fn metadata_section(&self, _: Principal, _: &str, _: Authority) -> Result<Option<Vec<u8>>, CallError> {
        Ok(None)
    }
    async fn controllers(&self, _: Principal) -> Result<Option<Vec<Principal>>, CallError> {
        Ok(None)
    }
    async fn module_hash(&self, _: Principal) -> Result<Option<Vec<u8>>, CallError> {
        Ok(None)
    }
    async fn subnet_of(&self, canister: Principal) -> Result<Principal, CallError> {
        Ok(canister)
    }
    async fn subnet_uses_engine_operator(&self, _: Principal) -> Result<bool, CallError> {
        Ok(false)
    }
}

#[tokio::test]
async fn the_hello_plugin_runs_up_to_its_first_canister_call() {
    let bundle = concat!(env!("CARGO_MANIFEST_DIR"), "/../assets/hello.icp");
    let dir = std::env::temp_dir().join(format!("plugin-runner-hello-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let archive = flate2::read::GzDecoder::new(std::fs::File::open(bundle).unwrap());
    tar::Archive::new(archive).unpack(&dir).unwrap();
    let project = Utf8PathBuf::try_from(dir.clone()).unwrap();

    let plugin = std::fs::read_dir(dir.join("plugins"))
        .unwrap()
        .filter_map(|entry| Utf8PathBuf::try_from(entry.unwrap().path()).ok())
        .find(|path| path.extension() == Some("wasm"))
        .expect("the bundle carries a plugin");

    let (reporter, mut events) = icp_events::step_channel::<()>();
    let calls = Arc::new(Refusing::default());
    let canister = Principal::from_text("4fbx2-kt777-77775-aaabq-cai").unwrap();
    let runner = Wasmi::new(Arc::new(StdFs), Arc::new(NoLimits), Limits::default());
    let result = runner
        .run(Invocation {
            wasm_path: plugin,
            base_dir: project.clone(),
            project_dir: project,
            dirs: vec![KeyedPath { key: None, path: "plugins/frontend/0/dirs/dist".to_owned() }],
            files: Vec::new(),
            fields: BTreeMap::new(),
            host_canister_id: canister,
            calls: calls.clone(),
            proxy: None,
            environment: "local".to_owned(),
            api_url: "http://localhost:8000/".parse().unwrap(),
            gateway_url: None,
            canister_ids: BTreeMap::new(),
            callable: CallableCanisters::default(),
            reporter: reporter.clone(),
        })
        .await;
    drop(reporter);
    let _ = std::fs::remove_dir_all(&dir);

    let mut output = Vec::new();
    while let Ok(event) = events.try_recv() {
        output.push(format!("{:?}", event.kind));
    }
    let seen = calls.seen.lock().unwrap().clone();
    println!("result: {result:?}\noutput: {output:#?}\ncalls: {seen:?}");

    // What it printed first came out through WASI, a line at a time.
    assert!(output.iter().any(|line| line.contains("sync plugin: starting for canister")), "{output:#?}");
    // Its first call reached the canister being synced.
    assert_eq!(seen.first().map(|(_, canister, _)| *canister), Some(canister));
    // The refusal came back to it as an error, which it reported as its own.
    let error = result.expect_err("no canister answered").to_string();
    assert!(error.starts_with("plugin returned error:"), "{error}");
    assert!(error.contains("no canister here"), "{error}");
}

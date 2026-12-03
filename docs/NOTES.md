# Notes: how the deployer came to be

What was tried, what got in the way, and what the result can and cannot do.
Written against icp-cli v1.9.0 (`icp-project` 0.2.0 on crates.io).

## The result in one paragraph

The deployer canister calls `icp_project::operations::deploy::deploy`, the same
function `icp deploy` calls, unmodified and from crates.io. `icp-project`
reaches the outside world only through a set of traits (`Host` and
`CanisterCalls`), so the canister supplies its own implementation of each:
the bundle unpacked into memory for files, inter-canister calls for canister
calls, in-memory maps for the id store and build cache. Sync plugins, which
are WebAssembly components, run in the [wasmi](https://github.com/wasmi-labs/wasmi)
interpreter behind a small hand-written component-model linker
(`plugin-runner`). Deploying `assets/hello.icp` this way gives the same
canisters as the CLI does: the same module hashes, the same environment
variables, and the same asset-canister state hash
(`73e5a360f4eb…`) reported by the sync plugin. A deployment takes minutes, so
`deploy` only starts one and answers with its id; `status` returns how far it
has come, event by event, and how it ended.

## Step 1: can `icp-project` run in a canister at all?

Yes, with its default `host` feature off. That feature gates everything that
needs an operating system (subprocesses, `cap-std`, file locks, `reqwest`).
Without it the crate still has the manifest loader, the untrusted-project
vetting, and every deploy phase.

Three things the `host` feature takes away had to be put back:

| Missing without `host` | What the deployer does |
|---|---|
| `canister::build::Builder` (the pre-built build step sits next to the script one) | `seams::Prebuilt`: the same three lines — fetch, verify sha256, copy |
| `Syncer::host` | A sync step is either a script or a plugin, and a `Syncer` is built from one runner for each. `Syncer::host` is the constructor that fills in the subprocess-based script runner; the plain `Syncer::new`, which takes both runners as arguments, remains. The deployer passes it `seams::NoScripts`, whose only behaviour is to fail a script step with "a canister cannot run a sync script", and the wasmi plugin runner of step 2 |
| file system, id store, artifact store, wasm fetcher, network access | in-memory implementations in `deployer/src/memfs.rs` and `seams.rs` |

`--untrusted` in the CLI is not a flag passed to `deploy()`. It is how the
`Host` is assembled: a `NoRecipes` resolver, the project loader wrapped in
`untrusted::Vetted`, and a confined file system. The deployer assembles its
`Host` the same way, so a bundle is held to the same rules (pre-built modules
only, plugin sync steps only, no recipes, nothing outside the project root).

## Step 2: running sync plugins

This was the hard part. A sync plugin is a WebAssembly *component* that
imports WASI 0.2 and a `canister-call` function, and exports `exec`.

### Tried and dropped

1. **`icp-sync-plugin` as published.** It is the CLI's runner, so it would have
   been the most faithful. It is built on wasmtime, wasmtime-wasi and a
   multi-threaded tokio runtime, and does not compile for a canister (`errno`
   and `mio` fail first). Past compiling, wasmtime needs to generate machine
   code, and its async support needs fibers; a canister offers neither.

2. **wasmtime with the Pulley interpreter.** Removes the code-generation
   problem, not the others. The real blocker is that `canister-call` is
   asynchronous: the plugin calls it and expects an answer, while a canister
   only gets the answer in a later message. wasmtime suspends the guest with
   fibers (a second native stack), which do not exist on wasm32.

3. **`wasm_component_layer`** (a component-model layer over other engines,
   including wasmi). Unmaintained since 2024 and predates current component
   encodings. It also has no way to suspend a guest in the middle of a host
   call, so it would have needed approach 4.

4. **Replay.** Run the plugin until it makes a canister call, abort, make the
   call, then rerun the plugin from the start feeding it recorded answers.
   Works with any engine but costs O(n²) execution, and depends on the plugin
   being deterministic. Kept in reserve, never needed.

5. **Asyncify** (rewrite the plugin so its stack can be unwound and rewound).
   Needs Binaryen at runtime, in the canister, on a component rather than a
   core module. Not attempted.

### What works: wasmi with resumable calls

wasmi can stop a guest when a host function "traps" and hand back a handle
that resumes it later with the host function's result
(`Func::call_resumable` → `ResumableCall::HostTrap` → `resume`). That is
exactly the missing suspension point: every import of the plugin raises such a
trap, the runner serves it outside the interpreter — awaiting a canister call
if that is what it takes — and resumes. No fibers, no replay.

wasmi runs core modules, not components, so `plugin-runner` does the
component part itself:

- `component.rs` walks the component's sections with `wasmparser`, instantiates
  its core modules in wasmi and wires up aliases, `canon lift` / `canon lower`
  and `resource.drop`. It refuses what plugin components do not use (nested
  components, component instances, start functions, async built-ins) with a
  clear "unsupported" error instead of guessing.
- `abi.rs` is a dynamic implementation of the canonical ABI (lifting and
  lowering values to and from linear memory), with unit tests.
- `wasi.rs` is an in-memory WASI 0.2: stdout/stderr captured as lines for the
  reporter, a read-only file tree holding only the directories the manifest
  gives the plugin, a clock, and randomness.
- `lib.rs` implements `icp_project::canister::sync::plugin::Run`, mirroring
  `icp-sync-plugin`: both plugin ABI versions (`icp:sync-plugin@0.1` and
  `@0.2`), the same checks on declared inputs, the same error texts. Only
  the 0.1 ABI has been run against a real plugin (the one in `hello.icp`).

`plugin-runner` has no canister dependency. `plugin-runner/tests/hello.rs`
runs the real plugin from `assets/hello.icp` natively.

### Roadblocks along the way

- **Stack overflow in wasmi.** Without its `auto-dispatch` feature wasmi
  dispatches instructions with tail calls, which debug builds do not
  eliminate, and which wasm32 does not have. With `auto-dispatch` it picks a
  loop where tail calls are unavailable. Required for the canister.
- **A message may run 40 billion instructions; the plugin needs far more.** An
  interpreter compiled to wasm, interpreting a plugin that hashes and
  compresses assets, is slow. The runner gives the guest fuel in slices and
  calls `Platform::checkpoint` between them; in the canister that checks the
  instruction counter and, past 10 billion, makes a call to the deployer's own
  `__deployer_yield` method. The plugin continues in the callback with a fresh
  limit. The hello bundle's sync takes about 30 such messages.

## Step 3: tokio timers in a canister

After installing, `deploy()` waits for each canister with sync steps to serve
queries, using `tokio::time::timeout` and `tokio::time::sleep`. There is no
flag to skip this. Two problems:

1. **tokio's timers need `std::time::Instant`, which panics on
   `wasm32-unknown-unknown`.** So the canister is built for `wasm32-wasip1`,
   where the standard library has a clock, with
   [`ic-wasi-polyfill`](https://github.com/wasm-forge/ic-wasi-polyfill) linked
   in and [`wasi2ic`](https://github.com/wasm-forge/wasi2ic) rewriting the WASI
   imports to it. The polyfill's clock is the IC's time. Its file system is
   unused (feature `transient`, so it does not touch stable memory).

2. **Nothing drives a tokio runtime in a canister, and the IC's clock only
   moves between messages.** `deployer/src/drive.rs` wraps the whole deploy in
   a future that, on every poll, enters a current-thread tokio runtime, gives
   its time driver one turn, then polls the deploy. If the deploy is pending
   and no canister call is in flight — meaning only a timer could wake it — it
   makes a `raw_rand` call purely to be polled again a round later. If that
   goes on for five minutes of IC time the deploy is given up on.

The alternative was to not call `deploy()` and instead call its phases
(`build_many`, `create`, `sync_settings_many`, `install_many`, `sync_many`, all
public) in the same order without the wait. That would have stayed on
`wasm32-unknown-unknown`, but it copies the body of `deploy()` and silently
drifts when the CLI changes it. Calling `deploy()` itself was the requirement,
so the WASI route was taken; it worked on the first run.

## Step 4: canister calls from a canister

`CanisterCalls` is implemented with `ic-cdk` inter-canister calls
(`deployer/src/calls.rs`). Differences from an agent that were worked around:

- **Creating canisters.** `DeployParams::proxy` is set to the deployer itself.
  The CLI uses that field for its `--proxy` canister; inside `deploy()` it
  selects `CreateTarget::Proxy`, which is a plain management-canister
  `create_canister` with cycles attached — precisely what a canister can do.
  The other creation paths (cycles ledger, CMC, engine operator) are not used.
- **No queries.** A canister cannot issue a query. `query` makes a normal call,
  which runs the query method as a replicated call and returns the same reply.
- **No `IC0xxx` error codes.** A canister sees a reject code and a message.
  `CallError::Rejected` is built with `code: None`, and `icp-project` already
  falls back to matching the message ("Canister … not found", "is stopped"),
  because the CLI's proxy path has the same gap.
- **No state tree.** Metadata sections, controllers and module hashes are read
  with the management canister's `canister_metadata` and `canister_info`.
- **Routing.** A call to the management canister is routed by its argument when
  a canister makes it, so `RouteTo::Canister` is ignored; `RouteTo::Subnet`
  calls the subnet id directly.

## Step 5: answering before the work is done

A deployment takes minutes, and a caller that has to hold one call open for
that long sees nothing until the end. So `deploy` records a new deployment,
spawns the work as a task and returns the deployment's id; `status` (a query)
returns the deployment's state and the events it has reported.

- **The work stays in `deploy`'s call context.** `ic_cdk::futures::spawn`
  ties a task to the method that spawned it, and that method lasts for as
  long as the task has calls outstanding, which a deployment always has (its
  timers are driven by calls, see step 3). No timer crate is needed. The task
  first calls `__deployer_yield`, so that the message which answers `deploy`
  does nothing else and cannot be undone by a trap in the work.
- **Events are recorded as they happen.** `deploy()` reports through an
  `icp-events` channel. The future is wrapped so that the channel is emptied
  after every poll, which is at least once per message. Each event goes to
  the deployment's record (`deployer/src/progress.rs`) and, as a line, to the
  canister log.
- **Events are translated, not passed through.** The record holds a Candid
  rendering of `icp_events::Event<Task>`: the task payload becomes a name
  and a canister, and tasks are renumbered in order of appearance because
  `TaskId` does not expose its number.
- **A trap is noticed.** When a message of the deployment traps, ic-cdk
  cancels the task and drops its future. A guard held by the task marks the
  deployment `Failed` when dropped unfinished, so a poller is not left
  watching a deployment that will never end. This path has not been
  exercised; nothing in the hello bundle traps.
- **Records are on the heap and bounded**: the last 16 deployments, the last
  10 000 events of each, 500 events per `status` answer. They are gone after
  an upgrade.

## Decisions worth knowing about

- **Environment `ic`.** `deploy()` needs an environment name. Every project
  has an implicit `ic` environment on a *connected* network, which is the one
  that matches where a canister runs; `local` is a network the CLI starts on a
  laptop. The plugin is told `environment: ic`. Network URLs handed to plugins
  come from the manifest's own description of that network.
- **Controllers.** Canisters are created by the deployer, so the deployer
  controls them. After the deploy (successful or not) the caller is added as a
  controller of every canister that was created. This is the one step that is
  not from `icp-project`: with the CLI's `--proxy` the user would have to list
  themselves in the manifest. Without it nobody but the deployer could manage
  the result.
- **Only controllers of the deployer may call `deploy`.** Each call spends
  2T cycles per canister from the deployer's balance. `status` is held to the
  same rule, since a deployment's events include what its plugins print.
- **Every call is a fresh deployment.** The id store lives for one deployment. The
  deployer cannot upgrade something it deployed earlier.

## Measurements (hello.icp, local PocketIC network)

| | |
|---|---|
| Bundle size | 1.66 MB (two canisters, one sync plugin, 7 assets) |
| Wall time for a deployment | about 1 min 50 s, nearly all of it the plugin |
| Messages the plugin run is split over | about 30 |
| Cycles spent besides the 4T given to the canisters | about 0.29T |
| Deployer module | 7.1 MB (1.8 MB gzipped) |

## Known limits

- **Bundle size.** The bundle is one call argument, so it must fit in an
  ingress message (2 MB). `hello.icp` fits. Larger bundles need a chunked
  upload method, which is not built.
- **Only the plugin run is split over messages.** Unpacking the bundle,
  loading the plugin component and hashing modules each happen within one
  message. A much larger bundle could hit the instruction limit there.
- **A trap strands canisters.** If a message traps mid-deploy (say, by running
  out of instructions), the deployment is marked failed without reaching the
  code that hands control to the caller, and the canisters created so far
  stay controlled by the deployer alone. A recovery method would fix this;
  none is built.
- **Deployment records do not survive an upgrade.** They are kept on the
  heap. After an upgrade `status` knows none of the earlier deployments, and
  ids start again from 0 while the canister log keeps its old lines.
- **No way to list deployments.** `status` needs the id `deploy` answered
  with. Ids count up from 0 and only the last 16 are kept, so a lost one can
  be found by trying, but no method lists them.
- **Plugin speed.** See measurements. Asset-heavy bundles will be slow and
  cost cycles in proportion.
- **The component linker is not general.** It supports what sync plugins built
  with today's toolchains contain, and says so when it meets something else.
- **Plugin randomness is not secure.** WASI random is a PRNG seeded from the
  clock.
- **No deploy options.** Mode is `auto`, no init-argument override, no subnet
  choice, 2T cycles per canister.
- **Candid compatibility check** runs as in the CLI without `--yes`, which for
  fresh canisters has nothing to compare against.
- **Not tested on mainnet.** Everything here was run against a local network.

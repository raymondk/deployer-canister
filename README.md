# deployer-canister

A canister that deploys [icp-cli](https://github.com/dfinity/icp-cli) project
bundles.

Hand it the bytes of a bundle made with `icp project bundle` and it does what
`icp deploy --untrusted` does: creates the canisters, applies settings and
environment variables, installs the pre-built modules, and runs the sync
plugins.

`deploy` only starts the work and answers at once with an id. `status` then
tells how the deployment is doing: the events it has reported so far (the ones
`icp deploy` draws its progress display from) and, once it is over, the id of
each canister or what went wrong.

```candid
service : {
  deploy : (bundle : blob) -> (variant { Ok : nat64; Err : text });
  status : (id : nat64, from : nat64) -> (variant { Ok : Status; Err : text }) query;
}
```

`from` is the number of the first event wanted; every answer carries the
number to ask from next (`next`), so a poller is given only what is new. See
[deployer/deployer.did](deployer/deployer.did) for `Status` and the events.

It runs the deploy code of icp-cli itself — the `icp-project` crate from
crates.io — rather than a reimplementation. [docs/NOTES.md](docs/NOTES.md)
explains how, what was tried on the way, and what the limits are.

## Try it

Needs `icp` 1.9, a Rust toolchain, and:

```sh
rustup target add wasm32-wasip1
cargo install wasi2ic ic-wasm
```

Then:

```sh
icp network start -d
icp deploy                                  # builds and installs the deployer
icp canister top-up deployer --amount 10t   # it pays 2T per canister it creates
scripts/deploy-bundle.sh assets/hello.icp
```

The script starts the deployment, prints its progress while polling `status`,
and ends with the final status:

```
deployment 0 started
[0. …]: deploy 0 #0 started: Building canisters:
[1. …]: deploy 0 #1 started: build backend
…
[70. …]: deploy 0 #19 succeeded
(
  variant {
    Ok = record {
      next = 66 : nat64;
      state = variant {
        Succeeded = vec {
          record { "backend"; principal "4xhad-gd777-77775-aaacq-cai" };
          record { "frontend"; principal "46el7-ql777-77775-aaada-cai" };
        }
      };
      events = vec {};
    }
  },
)
```

A deployment of `hello.icp` takes a couple of minutes; nearly all of that is
the asset sync plugin running in an interpreter. The progress lines are the
deployer's canister log (`icp canister logs deployer`), which gets a line per
event. The same events, structured, come from `status`:

```sh
icp canister call deployer status '(0, 0)' --query
```

The deployer remembers its last 16 deployments until it is upgraded.

The new canisters are controlled by the deployer and by whoever called
`deploy`. Only a controller of the deployer may call `deploy` or `status`.

## Layout

| | |
|---|---|
| `deployer/` | The canister: `deploy` and `status`, and a canister's implementation of each thing `icp-project` needs from its surroundings |
| `plugin-runner/` | Runs sync plugins (WebAssembly components) in the wasmi interpreter. No canister dependency; tested natively |
| `scripts/build.sh` | Builds the canister module (`wasm32-wasip1` → `wasi2ic`) |
| `scripts/deploy-bundle.sh` | Encodes a bundle as the call argument, calls `deploy`, and follows the deployment to its end |
| `assets/hello.icp` | An example bundle: a backend, an asset canister, and its sync plugin |
| `docs/NOTES.md` | Approaches tried, roadblocks, design decisions, measurements, limits |

## Tests

```sh
cargo test --workspace
```

covers the canonical ABI, the in-memory WASI, the bundle unpacker, the timer
driver, the record of a deployment's events, and a run of the real sync plugin from `assets/hello.icp` up to its
first canister call. The full deploy is exercised by the steps under
"Try it".

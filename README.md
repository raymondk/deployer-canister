# deployer-canister

A canister that deploys [icp-cli](https://github.com/dfinity/icp-cli) project
bundles.

Hand it the bytes of a bundle made with `icp project bundle` and it does what
`icp deploy --untrusted` does: creates the canisters, applies settings and
environment variables, installs the pre-built modules, and runs the sync
plugins. It answers with the id of each canister.

```candid
service : {
  deploy : (bundle : blob) -> (variant { Ok : vec record { text; principal }; Err : text });
}
```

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

```
(
  variant {
    Ok = vec {
      record { "backend"; principal "4xhad-gd777-77775-aaacq-cai" };
      record { "frontend"; principal "46el7-ql777-77775-aaada-cai" };
    }
  },
)
```

The call takes a couple of minutes for `hello.icp`; nearly all of that is the
asset sync plugin running in an interpreter. `icp canister logs deployer`
shows the plugin's output.

The new canisters are controlled by the deployer and by whoever called
`deploy`. Only a controller of the deployer may call it.

## Layout

| | |
|---|---|
| `deployer/` | The canister: `deploy`, and a canister's implementation of each thing `icp-project` needs from its surroundings |
| `plugin-runner/` | Runs sync plugins (WebAssembly components) in the wasmi interpreter. No canister dependency; tested natively |
| `scripts/build.sh` | Builds the canister module (`wasm32-wasip1` → `wasi2ic`) |
| `scripts/deploy-bundle.sh` | Encodes a bundle as the call argument and calls `deploy` |
| `assets/hello.icp` | An example bundle: a backend, an asset canister, and its sync plugin |
| `docs/NOTES.md` | Approaches tried, roadblocks, design decisions, measurements, limits |

## Tests

```sh
cargo test --workspace
```

covers the canonical ABI, the in-memory WASI, the bundle unpacker, the timer
driver, and a run of the real sync plugin from `assets/hello.icp` up to its
first canister call. The full deploy is exercised by the steps under
"Try it".

#!/usr/bin/env bash
# Builds the deployer canister and writes its module to $1
# (default: target/canister/deployer.wasm).
#
# Needs: rustup target add wasm32-wasip1; cargo install wasi2ic ic-wasm
set -euo pipefail
cd "$(dirname "$0")/.."

out="${1:-target/canister/deployer.wasm}"
mkdir -p "$(dirname "$out")" target/canister

# Built for WASI, not wasm32-unknown-unknown: the deploy flow of icp-project
# uses tokio timers, which need a clock from the standard library. See
# docs/NOTES.md.
cargo build --locked -p deployer --release --target wasm32-wasip1

# Reroute the WASI imports to the polyfill linked into the canister, leaving a
# module that imports only the IC's system API.
wasi2ic target/wasm32-wasip1/release/deployer.wasm target/canister/deployer.raw.wasm

ic-wasm target/canister/deployer.raw.wasm -o "$out" \
  metadata candid:service -f deployer/deployer.did -v public

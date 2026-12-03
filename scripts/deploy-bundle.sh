#!/usr/bin/env bash
# Hands a bundle to a deployed deployer canister.
#
#   scripts/deploy-bundle.sh assets/hello.icp [options for `icp canister call`]
#
# The canister defaults to the one named `deployer` in the project this is run
# from; set DEPLOYER to a name or a principal to use another.
set -euo pipefail

bundle="${1:?usage: $0 <bundle.icp> [icp canister call options]}"
shift

# `deploy` takes one Candid `blob`: the header for a `vec nat8` argument, the
# length as LEB128, then the bytes themselves.
arg="$(mktemp)"
trap 'rm -f "$arg"' EXIT
{
  printf 'DIDL\x01\x6d\x7b\x01\x00'
  n=$(wc -c < "$bundle")
  while :; do
    byte=$((n & 0x7f))
    n=$((n >> 7))
    if [ "$n" -gt 0 ]; then
      printf "\\x$(printf '%02x' $((byte | 0x80)))"
    else
      printf "\\x$(printf '%02x' "$byte")"
      break
    fi
  done
  cat "$bundle"
} > "$arg"

icp canister call "${DEPLOYER:-deployer}" deploy --args-file "$arg" --args-format bin "$@"

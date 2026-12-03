#!/usr/bin/env bash
# Hands a bundle to a deployed deployer canister and follows the deployment
# to its end: `deploy` only starts it, so this prints what the deployer logs
# about it while asking `status` whether it is done.
#
#   scripts/deploy-bundle.sh assets/hello.icp [options for `icp canister`, such as -e]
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

deployer="${DEPLOYER:-deployer}"
options=("$@")

# The deployer logs every event it records, as `deploy <id> #<task> ...`.
# Prints the lines about this deployment that were logged since the last look.
seen=0
show_progress() {
  local lines last
  lines="$(icp canister logs "$deployer" --since-index "$seen" ${options[@]+"${options[@]}"})" || return 0
  last="$(grep -o '^\[[0-9]*\.' <<< "$lines" | tail -n 1 | tr -d '[.' || true)"
  [ -n "$last" ] || return 0
  seen=$((last + 1))
  [ -z "${id:-}" ] || grep "deploy $id " <<< "$lines" >&2 || true
}
# Ids start over when the deployer is upgraded and its log does not, so skip
# what is in the log already.
show_progress

started="$(icp canister call "$deployer" deploy --args-file "$arg" --args-format bin "$@")"
id="$(sed -n 's/.*Ok = \([0-9_]*\) *: *nat64.*/\1/p' <<< "$started" | tr -d _)"
if [ -z "$id" ]; then
  echo "$started" >&2
  exit 1
fi
echo "deployment $id started" >&2

# Asking from past the last event gets the state alone.
while :; do
  show_progress
  status="$(icp canister call "$deployer" status "($id, 18446744073709551615)" --query "$@")"
  grep -q 'state = variant { Running }' <<< "$status" || break
  sleep 2
done
show_progress

echo "$status"
grep -q 'Succeeded' <<< "$status"

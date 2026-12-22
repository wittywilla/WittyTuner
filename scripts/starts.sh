#!/bin/sh
# Builds the module and starts it once on the SDK's test host: it comes up, answers one call and
# stops. With user namespaces the run has no network but its own loopback.
set -eu
cd "$(dirname "$0")/.."
cargo test --workspace --test starts --locked --no-run
data=$(mktemp -d)
trap 'rm -rf "$data"' EXIT
run='cargo test --workspace --test starts --locked --offline -- --nocapture'
if command -v unshare >/dev/null && unshare -rn true 2>/dev/null; then
  # A compiler cache's server is outside, and nothing is compiled here.
  RUSTC_WRAPPER= TMPDIR="$data" unshare -rn sh -c "ip link set lo up && $run"
else
  TMPDIR="$data" $run
fi

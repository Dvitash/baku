#!/bin/bash
# tear/check.sh: the CI-style tear gate. Runs every tear-pbt property (cargo test in tear/, 100
# cases each; PBT_PROFILE=nightly for 1000) and a short model-based budget of every GPU-free test
# (tear/run.sh --runs 20 --time 4m). Exit 0 only when both pass. Fits a 10-minute tool call.
#   tear/check.sh
#   MBT_RUNS=50 MBT_TIME=8m tear/check.sh
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH=$HOME/.cargo/bin:$PATH
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$PWD/target}
export CARGO_NET_GIT_FETCH_WITH_CLI=true
# Failures found here are not saved for the next run: fix them, keep their regression test.
PBT_FAILURE_DIR=${PBT_FAILURE_DIR:-none} cargo test --manifest-path tear/Cargo.toml -- --test-threads=4
exec tear/run.sh --runs "${MBT_RUNS:-20}" --time "${MBT_TIME:-4m}"

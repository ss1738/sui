#!/usr/bin/env bash
# Builds sui, sui-node and a lifecycle client. Run on the machine that will run the experiment.
# Usage: build.sh <source tree> <client source> <binary output dir>
#   <source tree>   a checkout of the package source (or of unmodified upstream for the upstream arm)
#   <client source> client/lifecycle.baseline.rs (figures 1 and 2) or client/lifecycle.mixed.rs (figure 3)
# The client is copied to crates/sui-benchmark/src/bin/lifecycle.rs of the tree, which upstream does not contain.
set -euo pipefail
tree=$(realpath "${1:?source tree}") client=$(realpath "${2:?client source}") out=$(realpath -m "${3:?output dir}")
mkdir -p "$out"
cp "$client" "$tree/crates/sui-benchmark/src/bin/lifecycle.rs"
cd "$tree"
# The binaries embed the revision string, so it is fixed to the upstream revision that every arm of the study used.
export GIT_REVISION=a303423c9359
cargo build --release -p sui-node --bin sui-node -p sui --bin sui
cargo build --release -p sui-benchmark --bin lifecycle
for b in sui sui-node lifecycle; do cp "target/release/$b" "$out/$b"; done
sha256sum "$out/sui" "$out/sui-node" "$out/lifecycle" | tee "$out/SHA256SUMS"

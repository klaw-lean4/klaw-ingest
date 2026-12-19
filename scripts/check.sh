#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$repo_root"

for sh_file in scripts/fetch/*.sh tests/*.sh; do
  bash -n "$sh_file"
done

bash tests/test_fetch_wrappers.sh

cargo build --locked --workspace
cargo test --locked --workspace

echo "CHECK OK"

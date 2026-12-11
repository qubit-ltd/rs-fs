#!/usr/bin/env bash
set -euo pipefail

project_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
cd "$project_root"
python3 -B scripts/test-check-documentation.py
cargo test --locked --doc
cargo test --locked --doc --features async
python3 scripts/check-documentation.py

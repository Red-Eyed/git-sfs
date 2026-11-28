#!/usr/bin/env bash
# Merge Rust unit tests, installed workflows, and reliability harnesses.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if ! command -v cargo-llvm-cov >/dev/null 2>&1; then
  cargo install cargo-llvm-cov --version 0.9.2 --locked
fi
rustup component add llvm-tools-preview

export PATH="$HOME/.local/bin:$PATH"
if ! command -v rclone >/dev/null 2>&1; then
  __RCLONE_VERSION=v1.68.2 sh scripts/install-rclone.sh
fi

# Keep coverage cleanup and instrumented builds separate from ordinary builds.
export CARGO_TARGET_DIR="$ROOT/target/coverage"
coverage_env="$(cargo llvm-cov show-env --sh)"
eval "$coverage_env"
cargo llvm-cov clean --workspace

cargo test --workspace --locked
cargo build --workspace --locked
coverage_binary="$CARGO_TARGET_DIR/debug/git-sfs"
GIT_SFS_BIN="$coverage_binary" bash test/workflows/run.sh
# Installed project wheels must not shadow rclone in the harness subprocesses.
uv run --no-project --isolated python test/differential/run.py --binary "a=$coverage_binary" --binary "b=$coverage_binary"
uv run --no-project --isolated python test/differential/lock_contention.py --binary "current=$coverage_binary"
uv run --no-project --isolated python test/differential/mode_preservation.py --binary "current=$coverage_binary"
uv run --no-project --isolated python test/differential/downgrade.py --binary "current=$coverage_binary"
uv run --no-project --isolated python test/differential/cancellation.py --binary "current=$coverage_binary"
uv run --no-project --isolated python test/differential/coverage.py

cargo llvm-cov report --lcov --output-path "$CARGO_TARGET_DIR/lcov.info"
cargo llvm-cov report --html --output-dir "$CARGO_TARGET_DIR"
cargo llvm-cov report --json --summary-only --output-path "$CARGO_TARGET_DIR/summary.json"
cargo llvm-cov report

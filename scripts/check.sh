#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "==> [1/6] Rust formatting (cargo fmt)"
cargo fmt --all -- --check

echo "==> [2/6] Rust static analysis (cargo clippy -D warnings)"
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings

echo "==> [3/6] Rust unit, integration & doc tests"
cargo test --locked --workspace --all-targets
cargo test --locked --workspace --doc

echo "==> [4/6] Frontend formatting & lint (Biome)"
pnpm lint

echo "==> [5/6] Frontend strict TypeScript check"
pnpm typecheck

echo "==> [6/6] Frontend unit tests (Vitest)"
pnpm test

echo "All quality gates passed."

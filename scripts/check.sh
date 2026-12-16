#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "==> [1/7] Rust formatting (cargo fmt)"
cargo fmt --all -- --check

echo "==> [2/7] Rust static analysis (cargo clippy -D warnings)"
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings

echo "==> [3/7] Rust unit, integration & doc tests"
# `--lib --tests` covers every unit test (lib and bins) and every integration test; it only
# leaves out example and bench targets, which nothing here uses.
cargo test --locked --workspace --lib --tests
cargo test --locked --workspace --doc

echo "==> [4/7] Frontend formatting & lint (Biome)"
pnpm lint

echo "==> [5/7] Frontend strict TypeScript check"
pnpm typecheck

echo "==> [6/7] Frontend unit tests (Vitest)"
pnpm test

echo "==> [7/7] Desktop app frontend build (Vite)"
pnpm --filter @scrip/app build

echo "All quality gates passed."

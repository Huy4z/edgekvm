#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

echo "==> cargo fmt --all -- --check"
cargo fmt --all -- --check

echo "==> cargo clippy --workspace --all-targets -- -D warnings"
cargo clippy --workspace --all-targets -- -D warnings

echo "==> cargo test --workspace"
cargo test --workspace

echo "==> cargo check --workspace --all-targets --target x86_64-pc-windows-gnu"
cargo check --workspace --all-targets --target x86_64-pc-windows-gnu

echo "==> cargo clippy --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings"
cargo clippy --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings

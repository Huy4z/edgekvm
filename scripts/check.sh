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

echo "==> cargo deny check"
cargo deny check

echo "==> node --input-type=module --check (ui/*.js)"
for js in ui/*.js; do
  node --input-type=module --check < "$js"
done

echo "==> node scripts/test_canvas_geom.mjs (ui/canvas_geom.js 黄金夹具双端一致性)"
node scripts/test_canvas_geom.mjs

#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BLOOD_BIN="${BLOOD_BIN:-$HOME/.blood/bin/blood}"

cd "$ROOT"
cargo build --profile quick -p microdroid-ffi

mkdir -p "$ROOT/host-blood/vendor/lib"
cp "$ROOT/target/quick/libmicrodroid_ffi.a" "$ROOT/host-blood/vendor/lib/libmicrodroid_ffi.a"

cd "$ROOT/host-blood"
"$BLOOD_BIN" build --release main -o "$ROOT/target/quick/microdroid"
echo "Built: $ROOT/target/quick/microdroid"

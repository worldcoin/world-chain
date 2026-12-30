#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 || ! $2 =~ ^[1-9][0-9]{0,2}$ ]]; then
    printf 'Usage: %s NEW_OUTPUT_DIRECTORY SECONDS (1–999)\n' "$0" >&2
    exit 2
fi

mkdir -- "$1"
output=$(cd -- "$1" && pwd)
cd "$(dirname "$0")/.."
mkdir -- "$output/artifacts"
cp -R fuzz/seeds/flashblock_ingress "$output/corpus"

lock_hash=$(git hash-object Cargo.lock)
cargo metadata --locked --format-version 1 --no-deps > /dev/null
cargo fuzz run --target-dir "${CARGO_TARGET_DIR:-target}/fuzz-instrumented" \
    --sanitizer address --features libfuzzer flashblock_ingress "$output/corpus" -- \
    -max_total_time="$2" -max_len=65536 -timeout=10 -rss_limit_mb=3072 \
    -print_final_stats=1 -artifact_prefix="$output/artifacts/"
test "$(git hash-object Cargo.lock)" = "$lock_hash"

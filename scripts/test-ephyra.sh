#!/bin/sh
# Run from the repository root. Keep Rust outside normal Go test/build paths.
set -eu

mkdir -p .cache/ephyra .cache/go-build .cache/go-mod
export GOCACHE="${GOCACHE:-$PWD/.cache/go-build}"
export GOMODCACHE="${GOMODCACHE:-$PWD/.cache/go-mod}"
export CARGO_TARGET_DIR="$PWD/.cache/ephyra/target"
export CSY_PBT_BRIDGE="$PWD/.cache/ephyra/bot.test"
export EPHYRA_REPORT_JSON="${EPHYRA_REPORT_JSON:-$PWD/tests/ephyra/.ephyra/reports.jsonl}"
mkdir -p "$(dirname "$EPHYRA_REPORT_JSON")"

go test -c -tags=ephyra -o "$CSY_PBT_BRIDGE" ./internal/bot
cargo test --locked --manifest-path tests/ephyra/Cargo.toml "$@" -- --include-ignored --nocapture

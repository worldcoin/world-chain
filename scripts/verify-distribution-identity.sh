#!/bin/sh
set -eu

inputs=$1
binary=$2
expected_version=$(jq -er '.bundle_version | strings | select(startswith("v")) | ltrimstr("v")' "$inputs")
expected_commit=$(jq -er '.sources.world_chain | strings | select(test("^[a-f0-9]{40}$"))' "$inputs")
identity=$("$binary" --version)
printf '%s\n' "$identity"
actual_version=$(printf '%s\n' "$identity" | sed -n 's/^World Chain Version: //p')
if [ "$actual_version" != "$expected_version" ]; then
    printf 'World Chain binary must be built with WORLD_CHAIN_RELEASE_VERSION=v%s\n' "$expected_version" >&2
    exit 1
fi
actual_commit=$(printf '%s\n' "$identity" | sed -n 's/^Commit SHA: //p')
if [ "$actual_commit" != "$expected_commit" ]; then
    printf 'World Chain binary must be built at source commit %s\n' "$expected_commit" >&2
    exit 1
fi

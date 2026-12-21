#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
patch="$root/scripts/embedded-kona/upstream.patch"
work="$root/.embedded-kona"
checkout="$work/optimism"
revision=1f6ece6047a088756618670394508505591cfcc6
upstream=${1:-https://github.com/ethereum-optimism/optimism}

verify() {
    local tree=$1
    local registry="$tree/superchain-registry"
    local registry_revision
    registry_revision=$(git -C "$tree" ls-tree HEAD -- superchain-registry | awk '{print $3}')
    [[ -d "$tree/.git" ]] &&
        [[ $(git -C "$tree" rev-parse HEAD) == "$revision" ]] &&
        git -C "$tree" diff --no-ext-diff --no-color --full-index --binary --ignore-submodules=all HEAD -- rust/ |
            sed 's/^ $//' | cmp -s "$patch" - &&
        git -C "$tree" diff --quiet --ignore-submodules=all HEAD -- . ':!rust/' &&
        [[ -z $(git -C "$tree" ls-files --others --exclude-standard) ]] &&
        [[ -n $(git -C "$registry" rev-parse --show-superproject-working-tree) ]] &&
        [[ $(git -C "$registry" rev-parse HEAD) == "$registry_revision" ]] &&
        git -C "$registry" diff --quiet HEAD &&
        [[ -z $(git -C "$registry" ls-files --others --exclude-standard) ]]
}

mkdir -p "$work"
if ! mkdir "$work/prepare.lock"; then
    printf '%s\n' 'Another Kona checkout preparation is in progress.' >&2
    exit 1
fi
staging=
cleanup() {
    if [[ -n "$staging" ]]; then rm -rf -- "$staging"; fi
    rmdir "$work/prepare.lock"
}
trap cleanup EXIT

if [[ -e "$checkout" ]]; then
    if ! verify "$checkout"; then
        printf 'The existing Kona checkout differs from the pinned source. Move it aside before preparing again.\n' >&2
        exit 1
    fi
    printf 'Verified embedded Kona source at %s\n' "$revision"
    exit 0
fi

staging=$(mktemp -d "$work/optimism.XXXXXXXX")
git -C "$staging" init --quiet
git -C "$staging" fetch --no-tags --depth=1 "$upstream" "$revision"
git -C "$staging" -c advice.detachedHead=false checkout --detach "$revision"
git -C "$staging" submodule update --init --depth=1 -- superchain-registry
git -C "$staging" apply "$patch"
if ! verify "$staging"; then
    printf '%s\n' 'The prepared Kona checkout did not match the pinned source and patch.' >&2
    exit 1
fi
mv "$staging" "$checkout"
staging=
printf 'Prepared embedded Kona source at %s\n' "$revision"

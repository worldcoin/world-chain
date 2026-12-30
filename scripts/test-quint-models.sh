#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
quint="${QUINT_BIN:-quint}"
seeds=(0x5eed 0xcafe 0xb10c)
if [[ -n ${QUINT_EXTRA_SEED:-} ]]; then
    seeds+=("$QUINT_EXTRA_SEED")
fi

check_model() {
    local model="specs/models/$1.qnt"
    shift
    "$quint" test --backend=rust --seed=0x5eed "$model"
    local seed
    for seed in "${seeds[@]}"; do
        printf 'Simulating %s with seed %s\n' "$model" "$seed"
        "$quint" run --backend=rust --n-threads=1 "$model" \
            --seed="$seed" --max-steps="${QUINT_MAX_STEPS:-40}" \
            --max-samples="${QUINT_MAX_SAMPLES:-20000}" --verbosity=1 \
            --invariants "$@"
    done
}

check_model flashblock_publication fenced uniqueIndices keptWorkBounded
check_model derived_payload_retry fenced singleBuildPerJob workBounded
check_model fleet_admission authorizedAtValidBoundary finalRequiresJointQuorum expansionRequiresAuthorization
check_model recovery_fencing pendingRetained orderedSettlement authorizedSubmissions
check_model fleet_reset barrierFencesLease rewindNeedsBarrier firstSealUsesSafeHead localResetFencesItsWriter
check_model batch_chain_views completionUsesCanonicalReceipt submissionUsesCurrentL2
check_model log_replay snapshotIsOrdered liveFollowsSnapshot paginationWorkIsLinear

trace_dir=$(mktemp -d)
trap 'rm -rf -- "$trace_dir"' EXIT
"$quint" test --backend=rust --seed=0x5eed --match '^replay' \
    --out-itf "$trace_dir/{test}_{seq}.itf.json" specs/models/derived_payload_replay.qnt
node --input-type=module - "$trace_dir" <<'JS'
import assert from 'node:assert/strict';
import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const directory = process.argv[2];
const output = 'crates/payload/src/derived_retry/tests/replays.json';
const files = readdirSync(directory).sort();
assert.equal(files.length, 2, 'expected a trace for each directed model replay');
const traces = Object.fromEntries(files.map((file) => {
    const trace = JSON.parse(readFileSync(join(directory, file), 'utf8'));
    const steps = trace.states.map(({ replayStep, s }) => [replayStep, s.deliveries['#set'].length]);
    return [file.replace(/_0\.itf\.json$/, ''), steps];
}));
const result = JSON.stringify(traces, null, 2) + '\n';
if (process.env.QUINT_UPDATE_REPLAYS === '1') {
    writeFileSync(output, result);
} else {
    assert.equal(readFileSync(output, 'utf8'), result, 'run QUINT_UPDATE_REPLAYS=1 just test-quint-models');
}
JS

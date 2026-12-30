# World Chain models

Run `just test-quint-models` with Node.js 24, Quint 0.35.1 and its Rust evaluator 0.8.0. The existing Rust CI workflow runs the same script on a Linux AMD64 runner. CI installs the locked CLI dependencies and verifies the evaluator archive's SHA-256 before running it. The review policy requires the model job for Rust and model changes.

| Model | What it exercises |
| --- | --- |
| Flashblock publication | Competing payloads, received versus executed predecessors, concurrent signing requests, clearance, handover, revocation and deadline expiry. Publication must match the exact payload, predecessor index and hash, and current grant. |
| Derived payload retry | Two callers sharing a deterministic build, caller timeouts, retry after a failed attempt, reorg, discard, expiry and delayed completion. Replies from both a job and the service cache must respect the current job's identity and lifetime. |
| Fleet admission | Admission of two learners from one bootstrap voter. Covers matching roster, connectivity, canonical checkpoint and leadership, the settled work boundary, and finalization with both the old and new majorities. OpenRaft's election and replication internals are abstracted. |
| Recovery fencing | Two consecutive obsolete batch channels across an outage, a restart and an L1-derived head change. Known nonces settle in order. A resumed submission needs the current epoch and safe parent. |
| Fleet reset | A committed reset barrier revokes the writer's lease across leader loss. A former leader can finish its local reset as a standby. A successor checks its own Engine before completing fleet recovery. Its first seal extends the safe head. |
| Batch chain views | An L1 receipt arrives after the batcher samples a head that survives a reorg. An L2 frame is signed before a competing branch appears. Completion and submission require evidence from the chain view used for the operation. |
| Log replay | A reader walks a sparse frozen snapshot while replacement and reset events arrive. Replay waits for the snapshot, and raw cursor progress bounds cumulative scan work. |

The PR suite runs 40 directed schedules and 60,000 sampled traces per model across three fixed seeds, with up to 40 steps per trace. Scheduled CI adds a seed from the run ID and uses 60,000 samples per seed with up to 60 steps. Some directed schedules deliberately bypass a guard and assert that the expected counterexample appears. For a simulation failure, keep the reported seed and rerun the model with the same evaluator, invariants and step limit.

The model job also regenerates two directed payload lookup traces and compares the events and expected reply counts with the checked-in replay fixture. The workspace Rust suite feeds those transitions to the real payload service. To update the fixture after an intentional model change, run `QUINT_UPDATE_REPLAYS=1 just test-quint-models` and review the resulting test expectations.

The models specify expected behavior within those bounds. They abstract signature verification, execution, time and network delivery. The Rust publication regression also checks the final wire predecessor against the actual P2P guard.

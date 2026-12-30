---
name: world-chain-boundary-review
description: Review World Chain changes across Flashblock execution, publication and handover, PBH admission and settlement, or RPC and transport boundaries. Classify findings by invariant and design checks that exercise the production path through adjacent components.
---

# World Chain boundary review

Use this for security triage, a cross-component change, or a request to find similar defects. Trace from real ingress through the last externally visible effect. Record the exact source pin and whether the route, feature, and privileges are present in the environment being assessed.

| Failure class | What to check | Smallest useful check |
| --- | --- | --- |
| Budget and units | Separate totals from remaining amounts, estimates from actual use, and pre-refund gas, receipt gas, DA, bytes, and per-attempt reservations. Trace each amount through prefix reuse, new work, and final settlement. | Compare whole-block and split execution with the same ordered inputs and fixed policy. Test immediately below, at, and above each independent limit. |
| Partial commit and replay | Identify effects that must succeed together. Check receipt status in addition to the result envelope. Recheck what remains after errors, retries, replacement, reorg, and fallback. | Fail each mandatory effect in turn, including the last effect after earlier success. Verify the canonical result and unchanged side effects after rollback. |
| Identity and async ordering | Distinguish received, executed, signed, and published state. Bind late work to the exact payload, timestamp, predecessor index and hash, generation, and deadline as applicable. Inspect the final side-effect guard. | Hold a result with a test barrier. Advance the prefix, hand over, cancel, or expire the job before releasing it. Check both rejection and progress on a fresh result. Use Quint when several independently ordered actors make the useful cases hard to enumerate. |
| Work amplification | Trace byte, element, and concurrency bounds before decode, allocation, cryptographic verification, copying, expensive storage reads, or logging. Check duplicates and queues across requests. | Assert bounded work or allocations for malformed and maximum-size inputs. Use representative load tests to measure timing and liveness. |
| Semantic parity and fallback | Trace success, failure, and both observed and canonical state across Engine, RPC, WebSocket, signer, and execution modes. Compare identity, availability, error fields, and externally visible effects. | Differential tests using actual entry points and independent expectations. Exercise disabled features, invalid upstream results, reorgs, and recovery. |
| Configuration and authorization | Check actual route, peer, role, and feature gates at the sink. Follow settings across local and remote deployments. Keep application permissions and chain authorization distinct. | Exercise allowed and denied input on each enabled mode. Verify the effective configuration separately from the deployed or reachable path. |

A report can have several mechanisms. Give it one primary class based on the violated invariant and add the other mechanisms as secondary coverage. Keep the report disposition, source status, deployment evidence, and severity separate.

For each applicable class:

1. State the invariant and the observable failure. Ground it in the spec or actual contract, then trace which paths own or cache the relevant state.
2. Run a failing case against an affected version or temporarily remove just the guard in a disposable worktree. Confirm failure for the expected reason. Include a legitimate control and an alternate path. Prefer deterministic ordering over sleeps.
3. Put repeatable regressions through the existing Rust or contract test entry points. Use a model to explore schedules or test a design. Carry a useful counterexample into a test that calls the real implementation.
4. Record the command, source revision, assumptions, and unchecked paths. For model checks record the bounds, which transitions were reachable, and the connection to the production tests. A passing model covers only its encoded behavior and explored bounds.

Use synthetic fixtures and generic names in the public repo. Keep reporter identities, unpublished reports, and deployment details in private tracking. Follow the repository's signing, review, and workflow requirements.

# Embedded World Chain fleet on devnet

Start with one voter and add two learners live, or bootstrap directly with three voters. Each member runs its own World Chain binary with independent execution, batcher, and quorum data directories and derives the same L2 chain. One elected member builds blocks, publishes signed Flashblocks and unsafe blocks, and submits batches. The option is available in the devnet configuration. It requires the [embedded sequencer](embedded-kona-devnet.md) and [batcher](embedded-kona-batcher.md).

Each member uses the same invocation with its own rollup file and execution directory.

```sh
world-chain node --chain /fixtures/l2-genesis.json \
  --rollup.config /fixtures/embedded-member.json \
  --datadir /data/execution --http --http.addr 127.0.0.1
```

Add an `ha` object to the existing sequencer and batcher configuration. In this example, member 1 binds its private consensus listener on port 7750.

```json
{
  "ha": {
    "id": 1,
    "listen": "0.0.0.0:7750",
    "voters": [1, 2, 3],
    "state_directory": "/data/quorum",
    "ca": "raft/ca.pem",
    "private_key": "raft/member-1.key",
    "peers": {
      "1": {"address": "192.0.2.11:7750", "server_name": "member-1.example", "certificate": "raft/member-1.pem"},
      "2": {"address": "192.0.2.12:7750", "server_name": "member-2.example", "certificate": "raft/member-2.pem"},
      "3": {"address": "192.0.2.13:7750", "server_name": "member-3.example", "certificate": "raft/member-3.pem"}
    }
  }
}
```

Provision one mutually authenticated TLS identity per member with client and server usage and the configured server name in its certificate. Store the private keys outside source. Put the exact leaf certificates on every member and restrict access to the private consensus listener. Point all batcher configurations at the authorized signer for the same L1 sender and inbox. Give the nodes distinct P2P identities. Where Flashblocks are enabled, give each node its own builder key and use the same verified publisher authorizer for the fleet. Configure static rollup and execution peers for the fleet and downstream observers.

Set a distinct rollup `rpc_port` for each process sharing a host. From the member's network namespace, query `admin_haStatus` and `admin_sequencerActive` on that loopback port. Gate writes on the member's current lease and execution readiness.

## Authority and recovery

Raft persists the voting state, committed unsafe payload suffix, and L1 batch journal in separate member databases. The leader waits for the previous publication lease to expire before admitting work. A quorum round grants authority for up to 900 ms measured from its start. The next leader waits at least one second after its fence commits before taking authority. These bounds use monotonic clocks and were designed for a crash-fault model. Candidates randomize election retries after a split vote while remaining available to vote. A member or signer whose credentials are compromised requires a separate control. Separate hosts need clock and network fault qualification.

Sealed unsafe payloads are committed before canonicalization and gossip. Standbys import the committed payloads as they become available. A member can vote while its execution head catches up. During ordinary failover, the fence requires the candidate's verified execution head to match the latest sealed payload in the Raft log. If its local head is older than the retained suffix, it needs L1 derivation or a peer to supply the missing blocks. Flashblock jobs keep the same signed wire format and can only publish using their local issuing epoch. An observer can still receive bytes already sent by a prior leader. It reconciles the provisional view against the next canonical block.

A fleet can reconcile a retained suffix when the local Engine proves that it conflicts with the derived safe chain or that safe has advanced past its tip. For an Engine reset by a fenced writer, the writer first revokes its local sequencing lease and commits a reset barrier through Raft. Seals ordered before the barrier remain in the journal until recovery. Seals and fences ordered after the barrier are rejected while it is pending. The writer waits for the barrier acknowledgement before changing its Engine forkchoice.

The Engine checks L1 forkchoice and aligns its unsafe head to the resulting safe head. The Raft leader completes the barrier with that safe head, clears the superseded suffix, and preserves the batch journal. If the Engine reset fails, another voter can take over and finish the committed barrier with its own Engine reset. The first replacement fence uses the Engine's verified safe head as its exact parent. The leader rechecks the parent after the lease drain. The `worldchain.ha.reset_holds_leadership` gauge identifies a pause while the leader completes recovery.

A standby pauses its own election readiness during a local Engine reset. Its observation can still inform local recovery when it later leads. The quorum barrier governs rewinds made by a fenced writer.

When the safe chain advances past the last published channel, batching can resume from the verified safe head while earlier receipts remain available for L1 reorg recovery. If that parent becomes unsafe, its dependent channels stop counting toward L2 publication. The batcher settles outstanding signed nonces and retains unfinalized inclusion records, including frames from an incomplete channel. Submission rechecks that safe still covers the gap.

Use a coordinated fleet upgrade before enabling recovery. The reset barrier and its completion add Raft log commands, and older binaries cannot replay those commands. Rollback requires a compatible checkpoint and reconciliation of any L1 nonces used after that checkpoint.

Before the signer is called, the batcher's nonce and frame are recorded by a majority. The signed wire is committed before the send is attempted. A leader with an unresolved nonce reuses the known transaction or submits a fee replacement with the same batch data. A signed transaction already handed to L1 can still be mined after a leadership change. Both leaders reconcile its actual receipt. An unknown nonce or irreconcilable history holds submission for operator investigation.

The rollup admin listener binds to loopback. `admin_haStatus` reports the fleet ID, local member and leader IDs, term, lease epoch, execution readiness, last applied log index, and current voters. During expansion, use `admission` to see the revision and the latest readiness checks. Use `joint` and `membershipApplied` to tell when the new voting set has taken effect. Check `admin_sequencerActive` to confirm that the eligible leader is building. Observe `worldchain.ha.lease`, `worldchain.batcher.pending_nonce`, `worldchain.batcher.unpublished_blocks`, and `worldchain.batcher.step_failures` together during failover. A pending nonce gauge of -1 indicates no locally active nonce.

## Expand a running one-voter fleet

1. Start member 1 with `ha.voters` set to `[1]`, its own identity in `ha.peers`, and `ha.admission_file` set to a path relative to the embedded configuration. Leave the roster file absent until the new members are ready to start. Verify that `admin_haStatus` shows member 1 with an active lease and one voter.
2. Provision members 2 and 3 with independent data directories, the same rollup configuration and bootstrap voter set, and initial peer entries for themselves and member 1. Configure each member's `ha.admission_file`. Prepare a roster file containing a positive integer `revision`, `"voters": [1, 2, 3]`, and a `peers` map in the format shown above. Install the certificates before atomically renaming the complete roster file into place on each machine. Use the same revision and identities on all three.
3. Keep the original process running. The leader registers each reachable peer as a learner and checks both have applied the Raft checkpoint and reached the exact canonical block. It authorizes promotion at a sequencing boundary when signing and batch submission calls are settled. A transaction already in L1's mempool remains part of the journal. Both members become voters together.
4. Confirm the same `fleetId` on all nodes, `admission.phase` equal to `expanded`, `joint` equal to `false`, and `membershipApplied` equal to `true`. Check the writer, signed Flashblocks, and the L1 journal. Leave `ha.voters` and the bootstrap voter's certificate pin in the configuration across restarts. Together with the chain configuration, they identify this one-voter fleet even after membership expands.

Before authorization, fix a missing or mismatched file by publishing the same higher revision on all three machines. A revision cannot change an identity already pinned locally. If promotion is interrupted during joint consensus, restore the original voter and at least one of the proposed voters so Raft can complete the authorized change. Keep the authorized roster and the Raft directories available. Deleting the roster file cannot undo a committed promotion.

To enter one-voter mode from a standalone process, use the same execution directory only after draining standalone sequencing and batching. Confirm the last sealed block against an independent follower's safe head and reconcile the L1 sender's latest and pending nonces. Stop the standalone process before starting the one-voter configuration with a fresh Raft and batcher journal. Live expansion starts after that one-time handoff.

## Operate the fleet

- **Restart a member.** Restart the same command with its existing quorum and execution directories and authenticated identity. Verify it returns to the current voter set and catches up.
- **Replace a lost member.** Retire the old process and preserve available state for investigation. Provision a distinct ID and TLS leaf and include that identity in every member's peer list. Keep the original `voters` bootstrap field. Start the new member with empty directories. On the active leader's loopback RPC, call `admin_haReplaceMember(oldId, newId)`. The leader catches up the new learner before proposing the new voter set through joint consensus. Read back `admin_haStatus` on all survivors. If interruption leaves a joint configuration, retry the same pair on the current leader. Keep the same bootstrap set and avoid reusing a lost member's ID.
- **Recover quorum.** Restore connectivity or restart members from their persistent directories. Verify the majority's agreed term, the new lease, and exact unsafe head before trusting write traffic. When a majority of quorum databases is lost, stop the remaining publishers and reconcile the independent follower and L1 sender before bootstrapping a replacement fleet.
- **Return to a single node.** Pause the active sequencer with `admin_stopSequencer`, let the batcher finish its outstanding submissions, and wait for an independent follower to derive through the last sealed block as safe. Confirm matching latest and pending L1 sender nonces and reconcile any journal attempts against canonical receipts. Stop every fleet process and verify the fleet has no active sender before starting the qualified single-node binary. Start its embedded batcher from the confirmed safe head with a fresh journal and preserve the fleet journals for recovery. Use the same one-sender rule if handing the sender back to the standalone Go batcher.

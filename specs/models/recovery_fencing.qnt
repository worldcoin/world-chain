module recovery_fencing {
  // Two consecutive abandoned channels, each holding one L1 nonce, and one replacement slot.
  type Submission = { epoch: int, parent: int, lease: bool, settled: bool, currentEpoch: int, safe: int }
  type State = {
    epoch: int, safe: int, cursor: int, lease: bool, quorum: bool, provider: bool,
    retained: bool, resolved: Set[int], submissions: Set[Submission],
  }
  var s: State

  action init = s' = {
    epoch: 1, safe: 1, cursor: 0, lease: true, quorum: true, provider: true,
    retained: true, resolved: Set(), submissions: Set(),
  }

  action setQuorum(available: bool): bool = s' = s.with("quorum", available)
    .with("lease", s.lease and available)
  action setProvider(available: bool): bool = s' = s.with("provider", available)
  action restart = all {
    s.epoch < 4,
    s' = s.with("epoch", s.epoch + 1).with("lease", false),
  }
  action derive = all {
    s.safe < 3 and s.epoch < 4,
    s' = s.with("safe", s.safe + 1).with("epoch", s.epoch + 1).with("lease", false),
  }
  action admit = all { s.quorum, s' = s.with("lease", true) }
  val allSettled = s.resolved == Set(0, 1)

  action settle(nonce: int): bool = all {
    s.lease and s.provider and s.retained and not(s.resolved.contains(nonce)),
    nonce == 0 or nonce == 1 and s.resolved.contains(0),
    s' = s.with("resolved", s.resolved.union(Set(nonce))),
  }
  action rebase(dropPending: bool): bool = all {
    s.lease and (allSettled or dropPending),
    s' = s.with("retained", false).with("cursor", s.safe),
  }
  action submit(epoch: int, parent: int, allowStale: bool): bool = all {
    s.lease and s.provider and s.cursor == s.safe and not(s.retained),
    allowStale or (epoch == s.epoch and parent == s.safe),
    val sent = { epoch: epoch, parent: parent, currentEpoch: s.epoch, safe: s.safe,
      lease: s.lease, settled: allSettled }
    s' = s.with("submissions", s.submissions.union(Set(sent))),
  }

  val pendingRetained = allSettled or s.retained
  val orderedSettlement = not(s.resolved.contains(1)) or s.resolved.contains(0)
  val authorizedSubmissions = s.submissions.forall(sent => sent.lease and sent.settled and
    sent.epoch == sent.currentEpoch and sent.parent == sent.safe)

  action step = any {
    setQuorum(false), setQuorum(true), setProvider(false), setProvider(true),
    restart, derive, admit, settle(0), settle(1), rebase(false),
    submit(s.epoch, s.safe, false),
  }

  run restartAfterPartialSettlementTest = init.then(settle(0)).then(setProvider(false))
    .then(restart).then(derive).then(setQuorum(false)).then(setProvider(true))
    .then(setQuorum(true)).then(admit).then(settle(1)).then(rebase(false))
    .then(submit(s.epoch, s.safe, false))
    .expect(authorizedSubmissions and orderedSettlement and s.submissions.size() == 1)

  run lostNonceIsDetectedTest = init.then(settle(0)).then(rebase(true)).expect(not(pendingRetained))

  run staleWriterIsDetectedTest = init.then(settle(0)).then(settle(1)).then(derive)
    .then(admit).then(rebase(false)).then(submit(1, 1, true)).expect(not(authorizedSubmissions))
}

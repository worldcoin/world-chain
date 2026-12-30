module fleet_reset {
  // One recovery, with independently ordered lease, quorum, Engine and leader transitions.
  // Parent 0 is the checked safe head. Parent 1 is the old unsafe branch.
  type State = {
    term: int, lease: bool, quorum: bool, engine: bool, phase: str,
    rewoundIn: int, parent: int, firstSeal: int, localResetTerm: int,
  }
  var s: State

  action init = s' = {
    term: 1, lease: true, quorum: true, engine: true, phase: "active",
    rewoundIn: 0, parent: 1, firstSeal: -1, localResetTerm: 0,
  }

  action setQuorum(available: bool): bool = s' = s.with("quorum", available)
    .with("lease", s.lease and available)
  action setEngine(available: bool): bool = s' = s.with("engine", available)
  action handover = all {
    s.term < 4,
    s' = s.with("term", s.term + 1).with("lease", false),
  }
  action observeLocalReset = all {
    s.phase == "active" and s.localResetTerm == 0,
    s' = s.with("localResetTerm", s.term).with("lease", false),
  }
  action finishLocalReset = all {
    s.localResetTerm != 0,
    s' = s.with("localResetTerm", 0),
  }
  action begin = all {
    s.phase == "active" and s.lease and s.quorum,
    s' = s.with("phase", "resetPending").with("lease", false),
  }
  action rewind = all {
    s.phase == "resetPending" and s.engine,
    s' = s.with("rewoundIn", s.term),
  }
  action complete = all {
    s.phase == "resetPending" and s.quorum and s.rewoundIn == s.term,
    s' = s.with("phase", "awaitingFence"),
  }
  action fence(parent: int, trustUnsafeHead: bool): bool = all {
    s.quorum and s.localResetTerm != s.term and (s.phase == "active" and parent == 1 or
      s.phase == "awaitingFence" and (parent == 0 or trustUnsafeHead)),
    s' = s.with("lease", true).with("parent", parent),
  }
  action seal = all {
    s.lease and s.phase == "awaitingFence",
    s' = s.with("phase", "recovered").with("firstSeal", s.parent),
  }

  val barrierFencesLease = s.phase != "resetPending" or not(s.lease)
  val rewindNeedsBarrier = s.rewoundIn == 0 or s.phase != "active"
  val firstSealUsesSafeHead = s.firstSeal == -1 or s.firstSeal == 0
  val localResetFencesItsWriter = s.localResetTerm != s.term or not(s.lease)

  action step = any {
    setQuorum(false), setQuorum(true), setEngine(false), setEngine(true), handover,
    observeLocalReset, finishLocalReset, begin, rewind, complete,
    fence(1, false), fence(0, false), seal,
  }

  run successorCanRecoverAfterLeaderLossTest = init.then(begin).then(rewind)
    .then(handover).then(setEngine(false)).then(setEngine(true)).then(rewind)
    .then(complete).then(fence(0, false)).then(seal)
    .expect(firstSealUsesSafeHead and s.firstSeal == 0)

  run staleSuccessorIsDetectedTest = init.then(begin).then(handover).then(rewind)
    .then(complete).then(fence(1, true)).then(seal).expect(not(firstSealUsesSafeHead))

  run formerLeaderCanFinishLocalResetTest = init.then(observeLocalReset).then(handover)
    .expect(s.localResetTerm == 1 and s.term == 2 and not(s.lease))
    .then(fence(1, false)).then(finishLocalReset)
    .expect(s.localResetTerm == 0 and s.term == 2 and s.lease)
}

module fleet_admission {
  // One bootstrapping voter (0), two prospective voters, and OpenRaft's joint quorum boundary.
  type Probe = { peer: int, revision: int, epoch: int, applied: int, canonical: int, connected: bool }
  type Authorization = { revision: int, epoch: int, checkpoint: int, probes: Set[Probe], quiet: bool }
  type State = {
    phase: int, revision: int, epoch: int, checkpoint: int, leased: bool,
    online: Set[int], working: bool, boundary: bool, probes: Set[Probe],
    authorizations: Set[Authorization], finalVotes: Set[int],
  }

  pure val learners = Set(1, 2)
  pure val voters = Set(0, 1, 2)
  var s: State

  action init = s' = {
    phase: 0, revision: 1, epoch: 1, checkpoint: 1, leased: true,
    online: voters, working: false, boundary: false, probes: Set(),
    authorizations: Set(), finalVotes: Set(),
  }

  action observe(peer: int, revision: int, applied: int, canonical: int, connected: bool): bool = all {
    s.phase == 0 and learners.contains(peer) and s.online.contains(peer),
    val report = { peer: peer, revision: revision, epoch: s.epoch, applied: applied,
      canonical: canonical, connected: connected }
    s' = s.with("probes", s.probes.filter(p => p.peer != peer).union(Set(report))),
  }

  action ready(peer: int): bool = observe(peer, s.revision, s.checkpoint, s.checkpoint, true)

  action restartLeader = all {
    s.epoch < 4,
    s' = s.with("epoch", s.epoch + 1).with("leased", false).with("boundary", false),
  }

  action acquire = all {
    not(s.leased) and s.online.contains(0),
    s' = s.with("leased", true),
  }

  action reach(online: Set[int]): bool = s' = s.with("online", online)
  action resume = s' = s.with("working", true)
  action settle = s' = s.with("working", false).with("boundary", true)

  action advance = all {
    s.checkpoint < 3,
    s' = s.with("checkpoint", s.checkpoint + 1).with("boundary", false),
  }

  action reloadRoster = all {
    s.phase == 0 and s.authorizations.size() == 0 and s.revision < 2,
    s' = s.with("revision", s.revision + 1).with("boundary", false),
  }

  pure def eligible(probe: Probe, evidence: Authorization): bool =
    probe.revision == evidence.revision and probe.epoch == evidence.epoch and
      probe.applied >= evidence.checkpoint and probe.canonical == evidence.checkpoint and probe.connected

  val current = { revision: s.revision, epoch: s.epoch, checkpoint: s.checkpoint,
    probes: s.probes, quiet: s.boundary and not(s.working) }

  action authorize(allowBusy: bool): bool = all {
    s.phase == 0 and s.leased and s.online.contains(0) and s.authorizations.size() == 0,
    learners.forall(peer => s.probes.exists(p => p.peer == peer and eligible(p, current))),
    s.boundary and (allowBusy or not(s.working)),
    s' = s.with("authorizations", Set(current)),
  }

  action enterJoint = all {
    s.phase == 0 and s.leased and s.online.contains(0) and s.authorizations.size() == 1,
    s' = s.with("phase", 1),
  }

  pure def jointQuorum(online: Set[int]): bool =
    online.contains(0) and online.intersect(voters).size() >= 2

  action finishJoint(newOnly: bool): bool = all {
    s.phase == 1 and s.leased,
    newOnly and s.online.intersect(voters).size() >= 2 or jointQuorum(s.online),
    s' = s.with("phase", 2).with("finalVotes", s.online),
  }

  val authorizedAtValidBoundary = s.authorizations.forall(a =>
    a.quiet and s.revision == a.revision and learners.forall(peer =>
      a.probes.exists(p => p.peer == peer and eligible(p, a))))
  val finalRequiresJointQuorum = s.phase != 2 or jointQuorum(s.finalVotes)
  val expansionRequiresAuthorization = s.phase == 0 or s.authorizations.size() == 1

  action step = any {
    { nondet peer = learners.oneOf() ready(peer) },
    { nondet peer = learners.oneOf() observe(peer, 0, s.checkpoint, s.checkpoint, true) },
    { nondet peer = learners.oneOf() observe(peer, s.revision, s.checkpoint - 1, 0, false) },
    { nondet online = voters.powerset().oneOf() reach(online) },
    restartLeader, acquire, resume, settle, advance, reloadRoster,
    authorize(false), enterJoint, finishJoint(false),
  }

  run validAdmissionWithLeaseRenewalTest = init.then(ready(1)).then(ready(2)).then(settle)
    .then(authorize(false)).then(enterJoint).then(restartLeader).then(acquire)
    .then(finishJoint(false)).expect(s.phase == 2 and finalRequiresJointQuorum)

  run mismatchedRosterTest = init.then(ready(1)).then(ready(2)).then(reloadRoster)
    .expect(s.probes.forall(p => not(eligible(p, current))))

  run incompleteConnectivityTest = init.then(ready(1)).then(observe(2, 1, 1, 1, false))
    .expect(not(eligible(s.probes.filter(p => p.peer == 2).getOnlyElement(), current)))

  run matchingHeightWrongCanonicalHeadTest = init.then(ready(1)).then(observe(2, 1, 1, 2, true))
    .expect(not(eligible(s.probes.filter(p => p.peer == 2).getOnlyElement(), current)))

  run staleCheckpointTest = init.then(ready(1)).then(ready(2)).then(advance)
    .expect(s.probes.forall(p => not(eligible(p, current))))

  run previousEpochReportsTest = init.then(ready(1)).then(ready(2)).then(restartLeader)
    .then(acquire).expect(s.probes.forall(p => not(eligible(p, current))))

  run signingWorkResumesTest = init.then(ready(1)).then(ready(2)).then(settle).then(resume)
    .then(authorize(true)).expect(not(authorizedAtValidBoundary))

  run newMajorityAloneTest = init.then(ready(1)).then(ready(2)).then(settle).then(authorize(false))
    .then(enterJoint).then(reach(learners)).then(finishJoint(true)).expect(not(finalRequiresJointQuorum))
}

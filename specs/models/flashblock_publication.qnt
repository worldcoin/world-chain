module flashblock_publication {
  type Payload = { slot: int, id: int, parent: int }
  type Prefix = { payload: Payload, index: int, hash: int }
  type Signature = { serial: int, epoch: int, from: Prefix, head: Prefix }
  type Publication = {
    signed: Signature, current: Payload, epoch: int, cleared: bool,
    received: Prefix, executed: Prefix, now: int, deadline: int,
  }
  type State = {
    payload: Payload, epoch: int, cleared: bool, now: int, deadline: int,
    received: Prefix, executed: Prefix, execution: Prefix, applying: bool,
    signatures: Set[Signature], serial: int, publications: Set[Publication],
  }

  pure val initial = { slot: 1, id: 1, parent: 10 }
  pure val alternate = { slot: 1, id: 2, parent: 11 }
  pure val following = { slot: 2, id: 3, parent: 20 }
  pure val payloads = Set(initial, alternate, following)
  pure def empty(p: Payload): Prefix = { payload: p, index: -1, hash: 0 }

  var s: State

  action init = s' = {
    payload: initial, epoch: 0, cleared: false, now: 0, deadline: 0,
    received: empty({ slot: 0, id: 0, parent: 0 }), executed: empty(initial),
    execution: empty(initial), applying: false, signatures: Set(), serial: 0,
    publications: Set(),
  }

  action acquire(p: Payload): bool = all {
    s.epoch < 4 and p.slot >= s.payload.slot,
    s' = s.with("payload", p).with("epoch", s.epoch + 1)
      .with("cleared", true).with("deadline", s.now + 3)
      .with("executed", if (p == s.payload) s.executed else empty(p)),
  }

  action revoke = all {
    s.cleared,
    s' = s.with("cleared", false),
  }

  action tick = all { s.now < 9, s' = s.with("now", s.now + 1) }

  action receive(p: Payload, hash: int): bool = all {
    p.slot > s.received.payload.slot or (p == s.received.payload and s.received.index < 2),
    s' = s.with("received", {
      payload: p, index: if (p == s.received.payload) s.received.index + 1 else 0,
      hash: hash,
    }),
  }

  action startExecution = all {
    not(s.applying) and s.received.payload == s.payload and s.received.index > s.executed.index,
    s' = s.with("applying", true).with("execution", s.received),
  }

  action finishExecution = all {
    s.applying,
    val current = s.execution == s.received and s.execution.payload == s.payload
    s' = s.with("applying", false).with("executed", if (current) s.execution else s.executed),
  }

  action startSign = all {
    s.cleared and s.now < s.deadline and s.signatures.size() < 2 and s.serial < 8,
    s.executed.index < 2,
    val successor = { payload: s.payload, index: s.executed.index + 1, hash: s.serial + 100 }
    val request = { serial: s.serial, epoch: s.epoch, from: s.executed, head: successor }
    s' = s.with("serial", s.serial + 1).with("signatures", s.signatures.union(Set(request))),
  }

  pure def followsWire(p: Publication): bool =
    if (p.received.payload.slot < p.current.slot) p.signed.from == empty(p.current)
    else p.received == p.signed.from

  pure def authorized(p: Publication): bool =
    p.cleared and p.signed.head.payload == p.current and p.signed.epoch == p.epoch

  pure def validPublication(p: Publication): bool =
    authorized(p) and p.now < p.deadline and followsWire(p) and
    p.signed.from == p.executed and p.signed.head.index == p.signed.from.index + 1

  val fenced = s.publications.forall(validPublication)

  val uniqueIndices = s.publications.forall(a => s.publications.forall(b =>
    (a.signed.head.payload == b.signed.head.payload and a.signed.head.index == b.signed.head.index)
      implies a.signed.head.hash == b.signed.head.hash
  ))

  val keptWorkBounded = s.signatures.size() <= 2

  action finishSign(request: Signature, skip: str): bool = all {
    s.signatures.contains(request),
    val publication = {
      signed: request, current: s.payload, epoch: s.epoch, cleared: s.cleared,
      received: s.received, executed: s.executed, now: s.now, deadline: s.deadline,
    }
    val remaining = s.signatures.exclude(Set(request))
    val cleared = s.cleared and request.head.payload == s.payload and
      (skip == "generation" or request.epoch == s.epoch)
    val fits = request.from == s.executed and (skip == "wire" or followsWire(publication))
    val live = skip == "deadline" or s.now < s.deadline
    s' = if (cleared and fits and live)
      s.with("signatures", remaining).with("publications", s.publications.union(Set(publication)))
        .with("received", request.head).with("executed", request.head)
    else s.with("signatures", remaining),
  }

  action finishFirst(skip: str): bool = {
    nondet request = s.signatures.filter(t => t.serial == 0).oneOf()
    finishSign(request, skip)
  }

  action schedule(skip: str): bool = any {
    { nondet p = payloads.oneOf() acquire(p) },
    { nondet p = payloads.oneOf() nondet hash = Set(1, 2).oneOf() receive(p, hash) },
    revoke, tick, startExecution, finishExecution, startSign,
    { nondet request = s.signatures.oneOf() finishSign(request, skip) },
  }

  action step = schedule("")
  action withoutReceivedFence = schedule("wire")
  action withoutGenerationFence = schedule("generation")
  action withoutDeadlineFence = schedule("deadline")

  run receivedWhileSigningTest = init.then(acquire(initial)).then(startSign).then(receive(initial, 1))
    .then(finishFirst("")).expect(s.publications.size() == 0)

  run completionAfterHandoverTest = init.then(acquire(initial)).then(startSign).then(revoke)
    .then(acquire(initial)).then(finishFirst("")).expect(s.publications.size() == 0)

  run completionAfterRevocationTest = init.then(acquire(initial)).then(startSign).then(revoke)
    .then(finishFirst("")).expect(s.publications.size() == 0)

  run expiryAtDeadlineTest = init.then(acquire(initial)).then(startSign).then(tick).then(tick).then(tick)
    .then(finishFirst("")).expect(s.publications.size() == 0)

  run conflictingPayloadAtSameSlotTest = init.then(acquire(initial)).then(startSign)
    .then(receive(alternate, 1)).then(finishFirst("")).expect(s.publications.size() == 0)

  run olderWireAllowsNewBaseTest = init.then(receive(initial, 1)).then(acquire(following)).then(startSign)
    .then(finishFirst("")).expect(fenced and s.publications.size() == 1 and s.received.index == 0)

  run staleExecutionThenCatchUpTest = init.then(acquire(initial)).then(receive(initial, 1))
    .then(startExecution).then(receive(initial, 2)).then(finishExecution)
    .expect(s.executed == empty(initial)).then(startExecution).then(finishExecution)
    .then(startSign).then(finishFirst("")).expect(fenced and s.received.index == 2)

  run twoSignaturesOnSamePrefixTest = init.then(acquire(initial)).then(startSign).then(startSign)
    .then(finishFirst("")).then({
      nondet request = s.signatures.oneOf()
      finishSign(request, "")
    }).expect(fenced and uniqueIndices and s.publications.size() == 1)

  run missingPrefixFenceTest = init.then(acquire(initial)).then(startSign).then(receive(initial, 1))
    .then(finishFirst("wire")).expect(not(fenced) and s.publications.size() == 1)

  run missingGenerationFenceTest = init.then(acquire(initial)).then(startSign).then(acquire(initial))
    .then(finishFirst("generation")).expect(not(fenced) and s.publications.size() == 1)

  run missingDeadlineFenceTest = init.then(acquire(initial)).then(startSign).then(tick).then(tick).then(tick)
    .then(finishFirst("deadline")).expect(not(fenced) and s.publications.size() == 1)
}

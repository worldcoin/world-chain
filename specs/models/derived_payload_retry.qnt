module derived_payload_retry {
  // A deterministic job with two RPC callers and up to two completions in flight.
  type Task = { serial: int, epoch: int, parent: int }
  type Caller = { id: int, epoch: int }
  type Delivery = { caller: Caller, built: Task, epoch: int, parent: int, active: bool, now: int, deadline: int }
  type State = {
    epoch: int, parent: int, active: bool, now: int, deadline: int, retryAt: int,
    serial: int, running: Set[Task], waiters: Set[Caller],
    hasResult: bool, result: Task, cache: Set[Task], deliveries: Set[Delivery],
  }

  var s: State

  action init = s' = {
    epoch: 0, parent: 0, active: false, now: 0, deadline: 0, retryAt: 0,
    serial: 0, running: Set(), waiters: Set(), hasResult: false,
    result: { serial: -1, epoch: 0, parent: 0 }, cache: Set(), deliveries: Set(),
  }

  action open = all {
    not(s.active) and s.epoch < 4,
    s' = s.with("epoch", s.epoch + 1).with("active", true)
      .with("deadline", s.now + 4).with("retryAt", s.now).with("hasResult", false),
  }

  action tick = all { s.now < 12, s' = s.with("now", s.now + 1) }

  action discard = all {
    s.active,
    s' = s.with("active", false),
  }

  action reorg = all {
    s.parent < 2,
    s' = s.with("parent", s.parent + 1).with("active", false),
  }

  action join(id: int): bool = all {
    s.active and s.now < s.deadline and not(s.waiters.exists(w => w.id == id)),
    s' = s.with("waiters", s.waiters.union(Set({ id: id, epoch: s.epoch }))),
  }

  action callerTimeout(caller: Caller, cancelBuild: bool): bool = all {
    s.waiters.contains(caller),
    val remaining = s.waiters.exclude(Set(caller))
    s' = s.with("waiters", remaining)
      .with("active", s.active and (not(cancelBuild) or caller.epoch != s.epoch)),
  }

  val activeTasks = s.running.filter(t => t.epoch == s.epoch)

  action build = all {
    s.active and s.now < s.deadline and s.now >= s.retryAt and not(s.hasResult),
    activeTasks.size() == 0 and s.serial < 8 and s.running.size() < 2,
    val task = { serial: s.serial, epoch: s.epoch, parent: s.parent }
    s' = s.with("serial", s.serial + 1).with("running", s.running.union(Set(task))),
  }

  action finish(task: Task, ok: bool): bool = all {
    s.running.contains(task),
    val complete = s.with("running", s.running.exclude(Set(task)))
    val valid = s.active and s.now < s.deadline and task.epoch == s.epoch and task.parent == s.parent
    s' = if (not(valid)) complete
      else if (ok) complete.with("hasResult", true).with("result", task)
      else if (s.now + 1 < s.deadline) complete.with("retryAt", s.now + 1)
      else complete.with("active", false),
  }

  pure def validDelivery(d: Delivery): bool =
    d.active and d.now < d.deadline and d.caller.epoch == d.epoch and
    d.built.epoch == d.epoch and d.built.parent == d.parent

  val fenced = s.deliveries.forall(validDelivery)
  val singleBuildPerJob = activeTasks.size() <= 1
  val workBounded = s.running.size() <= 2 and s.waiters.size() <= 2 and s.cache.size() <= 1

  action deliver(caller: Caller, useStale: bool): bool = all {
    s.hasResult and s.waiters.contains(caller),
    val response = { caller: caller, built: s.result, epoch: s.epoch, parent: s.parent,
      active: s.active, now: s.now, deadline: s.deadline }
    val remaining = s.waiters.exclude(Set(caller))
    s' = if (useStale or validDelivery(response))
      s.with("waiters", remaining).with("deliveries", s.deliveries.union(Set(response)))
        .with("cache", Set(s.result))
    else s.with("waiters", remaining),
  }

  // A fresh lookup can hit the service cache without subscribing to the job.
  action readServiceCache(useStale: bool): bool = {
    nondet cached = s.cache.oneOf()
    val response = { caller: { id: 2, epoch: cached.epoch }, built: cached,
      epoch: s.epoch, parent: s.parent, active: s.active, now: s.now, deadline: s.deadline }
    s' = if (useStale or validDelivery(response))
      s.with("deliveries", s.deliveries.union(Set(response)))
    else s
  }

  action finishFirst(ok: bool): bool = {
    nondet t = s.running.filter(t => t.serial == 0).oneOf()
    finish(t, ok)
  }

  action readFirst(stale: bool): bool = {
    nondet w = s.waiters.filter(w => w.id == 1).oneOf()
    deliver(w, stale)
  }

  action schedule(cancelBuild: bool, useStale: bool): bool = any {
    open, tick, discard, reorg, build,
    { nondet id = Set(1, 2).oneOf() join(id) },
    { nondet w = s.waiters.oneOf() callerTimeout(w, cancelBuild) },
    { nondet t = s.running.oneOf() nondet ok = Set(true, false).oneOf() finish(t, ok) },
    { nondet w = s.waiters.oneOf() deliver(w, useStale) },
    readServiceCache(false),
  }

  action step = schedule(false, false)
  action withoutReplyFence = schedule(false, true)

  run timeoutDoesNotCancelSharedWorkTest = init.then(open).then(join(1)).then(join(2)).then(build)
    .then(callerTimeout({ id: 2, epoch: 1 }, false)).then(finishFirst(true))
    .then(readFirst(false)).expect(fenced and s.deliveries.size() == 1)

  run callerOwnedBuildCounterexampleTest = init.then(open).then(join(1)).then(join(2)).then(build)
    .then(callerTimeout({ id: 2, epoch: 1 }, true)).then(finishFirst(true))
    .expect(not(s.hasResult) and s.waiters.size() == 1)

  run missingBuildRetriesAfterBackoffTest = init.then(open).then(join(1)).then(build)
    .then(finishFirst(false)).expect(s.retryAt > s.now).then(tick).then(build)
    .then({ nondet t = s.running.oneOf() finish(t, true) })
    .then(readFirst(false)).expect(fenced and s.deliveries.size() == 1 and s.serial == 2)

  run reorgFencesSubscribedReplyTest = init.then(open).then(join(1)).then(build)
    .then(finishFirst(true)).then(reorg).then(readFirst(false)).expect(s.deliveries.size() == 0)

  run reorgFencesPendingWorkTest = init.then(open).then(build).then(reorg).then(open)
    .then(join(1)).then(build).then(finishFirst(true)).expect(not(s.hasResult))
    .then({ nondet t = s.running.oneOf() finish(t, true) })
    .then(readFirst(false)).expect(fenced and s.deliveries.size() == 1)

  run deadlineFencesCachedResultTest = init.then(open).then(join(1)).then(build).then(finishFirst(true))
    .then(tick).then(tick).then(tick).then(tick).then(readFirst(false)).expect(s.deliveries.size() == 0)

  run missingReplyFenceTest = init.then(open).then(join(1)).then(build).then(finishFirst(true))
    .then(reorg).then(readFirst(true)).expect(not(fenced) and s.deliveries.size() == 1)

  run serviceCacheServesCurrentPayloadTest = init.then(open).then(join(1)).then(build)
    .then(finishFirst(true)).then(readFirst(false)).then(readServiceCache(false))
    .expect(fenced and s.deliveries.size() == 2)

  run unfencedServiceCacheAfterDiscardTest = init.then(open).then(join(1)).then(build)
    .then(finishFirst(true)).then(readFirst(false)).then(discard).then(readServiceCache(true))
    .expect(not(fenced) and s.deliveries.size() == 2)
}

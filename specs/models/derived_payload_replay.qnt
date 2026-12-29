module derived_payload_replay {
  import derived_payload_retry.* from "./derived_payload_retry"
  var replayStep: str

  action ready = all { init, replayStep' = "init" }
    .then(all { open, replayStep' = "open" })
    .then(all { build, replayStep' = "build" })
    .then(all { join(1), replayStep' = "subscribe" })
    .then(all { finishFirst(true), replayStep' = "complete" })
    .then(all { readFirst(false), replayStep' = "readPending" })

  action lookup = all { readServiceCache(false), replayStep' = "lookup" }

  run replayCurrentReplyTest = ready.then(lookup)
    .expect(fenced and s.deliveries.size() == 2)

  run replayDiscardedReplyTest = ready.then(all { discard, replayStep' = "discard" })
    .then(lookup).expect(fenced and s.deliveries.size() == 1)
}

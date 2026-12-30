module log_replay {
  // A frozen view has four matching logs in a twelve-log raw array. Live updates can arrive
  // while one-log pages are being read. Response byte limits are tested in the Rust store.
  pure val matches = List(1, 5, 8, 11)
  pure val rawLength = 12
  type State = {
    page: int, rawOffset: int, scanned: int, snapshot: List[int],
    history: List[str], replay: List[str], skippedSnapshot: bool,
  }
  var s: State

  action init = s' = {
    page: 0, rawOffset: 0, scanned: 0, snapshot: List(),
    history: List(), replay: List(), skippedSnapshot: false,
  }

  action readSnapshot(rescanPrefix: bool): bool = all {
    s.page < matches.length(),
    {
      val position = matches[s.page]
      val nextOffset = if (s.page + 1 == matches.length()) rawLength else matches[s.page + 1]
      val startOffset = if (rescanPrefix) 0 else s.rawOffset
      // At most the next matching entry is revisited as a page-boundary lookahead.
      val scanned = nextOffset - startOffset + (if (nextOffset < rawLength) 1 else 0)
      s' = s.with("page", s.page + 1).with("rawOffset", nextOffset)
        .with("scanned", s.scanned + scanned).with("snapshot", s.snapshot.append(position))
    },
  }

  action publish(kind: str): bool = all {
    s.history.length() < 3,
    s' = s.with("history", s.history.append(kind)),
  }
  action replayLive(skipSnapshot: bool): bool = all {
    s.replay.length() < s.history.length(),
    skipSnapshot or s.page == matches.length(),
    s' = s.with("replay", s.replay.append(s.history[s.replay.length()]))
      .with("skippedSnapshot", s.skippedSnapshot or s.page < matches.length()),
  }

  val snapshotIsOrdered = s.snapshot.indices().forall(i => s.snapshot[i] == matches[i])
  val liveFollowsSnapshot = not(s.skippedSnapshot)
    and s.replay.indices().forall(i => s.replay[i] == s.history[i])
  val paginationWorkIsLinear = s.scanned <= s.rawOffset + s.page

  action step = any {
    readSnapshot(false), publish("replace"), publish("reset"), replayLive(false),
  }

  run snapshotThenRetractionsAndResetTest = init.then(readSnapshot(false))
    .then(publish("replace")).then(readSnapshot(false)).then(publish("reset"))
    .then(readSnapshot(false)).then(readSnapshot(false)).then(replayLive(false))
    .then(replayLive(false)).expect(snapshotIsOrdered and liveFollowsSnapshot and s.replay.length() == 2)

  run replayDuringSnapshotIsDetectedTest = init.then(publish("replace")).then(replayLive(true))
    .expect(not(liveFollowsSnapshot))

  run repeatedPrefixWorkIsDetectedTest = init.then(readSnapshot(true)).then(readSnapshot(true))
    .expect(not(paginationWorkIsLinear))
}

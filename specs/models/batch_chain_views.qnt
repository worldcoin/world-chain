module batch_chain_views {
  // Block 1 survives either branch at height 2. A receipt belongs to one of those branches.
  type State = {
    l1Height: int, l1Branch: int, sampledHeight: int, sampledBranch: int,
    receiptBranch: int, l2Branch: int, signedBranch: int, published: bool,
    completedWithOrphan: bool, sentStaleFrame: bool,
  }
  var s: State

  action init = s' = {
    l1Height: 1, l1Branch: 0, sampledHeight: 1, sampledBranch: 0,
    receiptBranch: 0, l2Branch: 1, signedBranch: 0, published: false,
    completedWithOrphan: false, sentStaleFrame: false,
  }

  action advanceL1 = all {
    s.l1Height == 1,
    s' = s.with("l1Height", 2).with("l1Branch", 1),
  }
  action reorgL1 = all {
    s.l1Height == 2 and s.l1Branch < 3,
    s' = s.with("l1Branch", s.l1Branch + 1),
  }
  action sampleL1 = {
    val replaced = s.sampledHeight == 2 and s.sampledBranch != s.l1Branch
    val sampled = s.with("sampledHeight", s.l1Height).with("sampledBranch", s.l1Branch)
    s' = if (replaced) sampled.with("receiptBranch", 0).with("published", false) else sampled
  }
  action observeReceipt(allowOutsideView: bool): bool = all {
    s.l1Height == 2 and s.receiptBranch == 0,
    allowOutsideView or (s.sampledHeight == 2 and s.sampledBranch == s.l1Branch),
    s' = s.with("receiptBranch", s.l1Branch),
  }
  action completeChannel = all {
    s.receiptBranch != 0 and not(s.published),
    s.sampledHeight == s.l1Height and s.sampledBranch == s.l1Branch,
    s' = s.with("published", true)
      .with("completedWithOrphan", s.completedWithOrphan or s.receiptBranch != s.l1Branch),
  }

  action reorgL2 = all {
    s.l2Branch < 3,
    s' = s.with("l2Branch", s.l2Branch + 1),
  }
  action signFrame = s' = s.with("signedBranch", s.l2Branch)
  action sendFrame(skipFinalCheck: bool): bool = all {
    s.signedBranch != 0 and (skipFinalCheck or s.signedBranch == s.l2Branch),
    s' = s.with("sentStaleFrame", s.sentStaleFrame or s.signedBranch != s.l2Branch),
  }

  val completionUsesCanonicalReceipt = not(s.completedWithOrphan)
  val submissionUsesCurrentL2 = not(s.sentStaleFrame)

  action step = any {
    advanceL1, reorgL1, sampleL1, observeReceipt(false), completeChannel,
    reorgL2, signFrame, sendFrame(false),
  }

  run lateReceiptFromReplacedBlockIsDetectedTest = init.then(advanceL1)
    .then(observeReceipt(true)).then(reorgL1).then(sampleL1).then(completeChannel)
    .expect(not(completionUsesCanonicalReceipt))

  run freshSampleSupportsReceiptRecoveryTest = init.then(advanceL1).then(sampleL1)
    .then(observeReceipt(false)).then(reorgL1).then(sampleL1).then(observeReceipt(false))
    .then(completeChannel).expect(completionUsesCanonicalReceipt and s.published)

  run staleResendIsDetectedTest = init.then(signFrame).then(reorgL2).then(sendFrame(true))
    .expect(not(submissionUsesCurrentL2))
}

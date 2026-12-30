use super::*;
use std::collections::BTreeMap;

#[tokio::test]
async fn replays_quint_payload_lookup_traces() {
    let traces: BTreeMap<String, Vec<(String, usize)>> =
        serde_json::from_str(include_str!("replays.json")).unwrap();
    assert_eq!(traces.len(), 2);
    for (name, steps) in traces {
        let parent = fixture_block(B256::ZERO, 1, 1);
        let mut fixture = Fixture::new(std::slice::from_ref(&parent));
        let (setup, steps) = steps.split_at(4);
        assert!(
            setup
                .iter()
                .map(|(step, count)| (step.as_str(), *count))
                .eq([("init", 0), ("open", 0), ("build", 0), ("subscribe", 0),])
        );
        let (id, attempt) = fixture.build(&parent).await;
        let mut attempt = Some(attempt);
        let mut pending = Some(fixture.handle.resolve_kind(id, PayloadKind::Earliest));
        fixture.handle.subscribe().await.unwrap();

        let mut successful_reads = 0;
        for (step, expected_reads) in steps {
            let reply = match step.as_str() {
                "complete" => {
                    let attempt = attempt.take().expect("build already completed");
                    attempt.resume.send(true).unwrap();
                    assert!(!attempt.cancelled.await.unwrap());
                    None
                }
                "readPending" => Some(pending.take().expect("pending reply already read")),
                "lookup" => Some(fixture.handle.resolve_kind(id, PayloadKind::Earliest)),
                "discard" => {
                    assert!(fixture.controls.discard(id));
                    fixture.handle.subscribe().await.unwrap();
                    None
                }
                _ => panic!("{name}: unexpected model step {step}"),
            };
            if let Some(reply) = reply {
                match timeout(Duration::from_secs(1), reply).await.unwrap() {
                    Some(Ok(payload)) => {
                        assert_eq!(
                            payload.block().hash(),
                            fixture_block(parent.hash(), 2, 2).hash()
                        );
                        successful_reads += 1;
                    }
                    None | Some(Err(PayloadBuilderError::MissingPayload)) => {}
                    Some(Err(error)) => panic!("{name} at {step}: {error}"),
                }
            }
            assert_eq!(successful_reads, *expected_reads, "{name} at {step}");
        }
    }
}

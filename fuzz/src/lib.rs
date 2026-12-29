//! Shared ingress checks for the PR corpus replay and the coverage-guided fuzzer.

use std::sync::LazyLock;

use alloy_eip7928::AccountChanges;
use alloy_primitives::{Address, Bytes};
use alloy_rlp::{Encodable, Header};
use world_chain_primitives::{
    access_list::{FlashblockAccessList, FlashblockAccessListData, access_list_hash},
    ed25519_dalek::{Signer, SigningKey},
    p2p::{Authorization, Authorized, AuthorizedMsg, FlashblocksP2PMsg, FlashblocksP2PMsgParts},
    primitives::{ExecutionPayloadBaseV1, ExecutionPayloadFlashblockDeltaV1, FlashblocksPayloadV1},
};

/// Caps each fuzz case. The network's frame budget is tested separately by the P2P suite.
pub const MAX_FUZZ_INPUT: usize = 64 * 1024;
const AUTHENTICATED_BODY: u8 = 0xff;

// Public fixture identities used only inside this harness.
static AUTHORIZER: LazyLock<SigningKey> = LazyLock::new(|| SigningKey::from_bytes(&[1; 32]));
static BUILDER: LazyLock<SigningKey> = LazyLock::new(|| SigningKey::from_bytes(&[2; 32]));
static GRANT: LazyLock<Authorization> = LazyLock::new(|| {
    Authorization::new(Default::default(), 1, &AUTHORIZER, BUILDER.verifying_key())
});

pub fn check_flashblock_ingress(input: &[u8]) {
    if input.len() > MAX_FUZZ_INPUT {
        return;
    }

    check_frame(input);
    if let Some((&AUTHENTICATED_BODY, message)) = input.split_first() {
        let mut rest = message;
        if matches!(Header::decode(&mut rest), Ok(header) if header.list && header.payload_length == rest.len())
        {
            check_frame(&frame_signed_by_fixture(message));
        }
    }
}

fn check_frame(frame: &[u8]) {
    let Ok(FlashblocksP2PMsgParts::Authorized(parts)) = FlashblocksP2PMsg::parse(frame) else {
        return;
    };
    if parts.verify(AUTHORIZER.verifying_key()).is_err() {
        return;
    }

    // At this point both decoders are operating on an authenticated envelope.
    let parsed = parts.into_authorized();
    let mut remaining = frame;
    let eager = FlashblocksP2PMsg::decode(&mut remaining);
    match (parsed, eager) {
        (Ok(parsed), Ok(FlashblocksP2PMsg::Authorized(eager))) => {
            assert!(remaining.is_empty());
            assert_eq!(parsed, eager);
        }
        (Err(_), Err(_)) => {}
        _ => panic!("authenticated frame decoders disagree"),
    }
}

fn frame_signed_by_fixture(message: &[u8]) -> Vec<u8> {
    let mut body = message.to_vec();
    GRANT.encode(&mut body);
    let signature = BUILDER.sign(blake3::hash(&body).as_bytes()).to_bytes();
    signature.as_slice().encode(&mut body);

    let mut frame = vec![0x00];
    Header {
        list: true,
        payload_length: body.len(),
    }
    .encode(&mut frame);
    frame.extend_from_slice(&body);
    frame
}

pub fn flashblock_seeds() -> Vec<(&'static str, Vec<u8>)> {
    let access_list = FlashblockAccessList {
        max_tx_index: 2,
        changes: vec![AccountChanges {
            address: Address::with_last_byte(1),
            ..Default::default()
        }],
        ..Default::default()
    };
    let flashblock = FlashblocksPayloadV1 {
        base: Some(ExecutionPayloadBaseV1::default()),
        diff: ExecutionPayloadFlashblockDeltaV1 {
            transactions: vec![Bytes::from_static(&[0x01])],
            access_list_data: Some(FlashblockAccessListData {
                access_list_hash: access_list_hash(&access_list),
                access_list,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let message = AuthorizedMsg::from(flashblock);
    let signed = FlashblocksP2PMsg::Authorized(Authorized::new(&BUILDER, *GRANT, message.clone()))
        .encode()
        .to_vec();
    let mut body = vec![AUTHENTICATED_BODY];
    message.encode(&mut body);

    vec![
        ("request", vec![0x01]),
        ("signed-flashblock", signed),
        ("authenticated-body", body),
        ("truncated-envelope", vec![0x00, 0xf8, 0xff]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use world_chain_primitives::ed25519_dalek::VerifyingKey;

    #[test]
    fn checked_in_corpus_matches_the_fixture_generator() {
        let expected: [&[u8]; 4] = [
            include_bytes!("../seeds/flashblock_ingress/request"),
            include_bytes!("../seeds/flashblock_ingress/signed-flashblock"),
            include_bytes!("../seeds/flashblock_ingress/authenticated-body"),
            include_bytes!("../seeds/flashblock_ingress/truncated-envelope"),
        ];
        let generated = flashblock_seeds();
        assert!(
            generated
                .iter()
                .map(|(_, frame)| frame.as_slice())
                .eq(expected)
        );
    }

    fn authenticated_message(frame: &[u8], authorizer: VerifyingKey) -> Authorized {
        let FlashblocksP2PMsgParts::Authorized(parts) = FlashblocksP2PMsg::parse(frame).unwrap()
        else {
            panic!("expected an authorized Flashblock");
        };
        parts.verify(authorizer).unwrap();
        parts.into_authorized().unwrap()
    }

    #[test]
    fn both_corpus_paths_reach_the_same_bal_body() {
        let seeds = flashblock_seeds();
        let signed = authenticated_message(&seeds[1].1, AUTHORIZER.verifying_key());
        let deep = frame_signed_by_fixture(&seeds[2].1[1..]);
        assert_eq!(
            deep, seeds[1].1,
            "the synthetic transport must preserve the signed bytes"
        );
        assert_eq!(
            authenticated_message(&deep, AUTHORIZER.verifying_key()),
            signed
        );
        let AuthorizedMsg::FlashblocksPayloadV1(payload) = signed.msg else {
            panic!("expected a Flashblock payload");
        };
        assert!(payload.diff.access_list_data.is_some());
    }

    #[test]
    fn authenticated_control_with_extra_list_data_is_rejected() {
        let frame = frame_signed_by_fixture(&[0xc2, 0x01, 0x80]);
        let FlashblocksP2PMsgParts::Authorized(parts) = FlashblocksP2PMsg::parse(&frame).unwrap()
        else {
            panic!("expected an authenticated envelope");
        };
        parts.verify(AUTHORIZER.verifying_key()).unwrap();

        let lazy_rejected = parts.into_authorized().is_err();
        let eager_rejected = FlashblocksP2PMsg::decode(&mut frame.as_slice()).is_err();
        assert!(
            lazy_rejected && eager_rejected,
            "lazy rejected: {lazy_rejected}, eager rejected: {eager_rejected}"
        );
    }

    #[test]
    fn corpus_and_truncations_replay_without_panicking() {
        for (name, bytes) in flashblock_seeds() {
            check_flashblock_ingress(&bytes);
            for end in 0..bytes.len() {
                check_flashblock_ingress(&bytes[..end]);
                if name == "signed-flashblock" {
                    assert!(FlashblocksP2PMsg::parse(&bytes[..end]).is_err());
                }
            }
        }
    }
}

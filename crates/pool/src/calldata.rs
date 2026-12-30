//! Bound PBH allocations before Alloy builds owned arrays and byte strings.

use crate::bindings::IPBHEntryPoint::{PBHPayload, handleAggregatedOpsCall};
use alloy_sol_types::{Error, Result, SolCall, SolType, SolValue, abi::Decoder};

const WORD: usize = 32;

// Dynamic fields must start exactly where the preceding field ended (strict ABI offsets).
struct Head<'a> {
    base: usize,
    fields: Decoder<'a>,
}

impl<'a> Head<'a> {
    fn take(input: &mut Decoder<'a>, words: usize) -> Result<Self> {
        let base = input.offset();
        let fields =
            Decoder::new(input.take_slice(words.checked_mul(WORD).ok_or(Error::Overrun)?)?);
        Ok(Self { base, fields })
    }

    fn check_offset(&self, index: usize, input: &Decoder<'_>) -> Result<()> {
        if self.fields.peek_offset_at(index * WORD)? != input.offset() - self.base {
            return Err(Error::ReserMismatch);
        }
        Ok(())
    }
}

fn check_array(input: &mut Decoder<'_>, element: fn(&mut Decoder<'_>) -> Result<()>) -> Result<()> {
    let count = input.take_offset()?;
    // Array element offsets are relative to the first word after the length.
    let head = Head::take(input, count)?;
    for index in 0..count {
        head.check_offset(index, input)?;
        element(input)?;
    }
    Ok(())
}

fn skip_bytes(input: &mut Decoder<'_>) -> Result<()> {
    let len = input.take_offset()?;
    input.take_slice(len.checked_next_multiple_of(WORD).ok_or(Error::Overrun)?)?;
    Ok(())
}

fn check_user_op(input: &mut Decoder<'_>) -> Result<()> {
    let head = Head::take(input, 9)?;
    // PackedUserOperation: initCode, callData, paymasterAndData, signature.
    for index in [2, 3, 7, 8] {
        head.check_offset(index, input)?;
        skip_bytes(input)?;
    }
    Ok(())
}

fn check_group(input: &mut Decoder<'_>) -> Result<()> {
    let head = Head::take(input, 3)?;
    head.check_offset(0, input)?;
    check_array(input, check_user_op)?;
    head.check_offset(2, input)?;
    skip_bytes(input)
}

pub(crate) fn decode_bundle(data: &[u8]) -> Result<handleAggregatedOpsCall> {
    let args = data
        .strip_prefix(&handleAggregatedOpsCall::SELECTOR)
        .ok_or(Error::Overrun)?;
    let mut input = Decoder::new(args);
    Head::take(&mut input, 2)?.check_offset(0, &input)?;
    check_array(&mut input, check_group)?;
    handleAggregatedOpsCall::abi_decode_raw(args)
}

pub(crate) fn decode_payloads(data: &[u8]) -> Result<Vec<PBHPayload>> {
    let mut input = Decoder::new(data).take_indirection()?;
    let count = input.take_offset()?;
    let size = PBHPayload::ENCODED_SIZE.ok_or(Error::Overrun)?;
    input.peek_len(count.checked_mul(size).ok_or(Error::Overrun)?)?;
    Vec::<PBHPayload>::abi_decode(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bindings::IEntryPoint::{PackedUserOperation, UserOpsPerAggregator};

    #[test]
    fn checks_offsets_before_decoding() {
        let op = PackedUserOperation {
            callData: vec![1; 33].into(),
            signature: vec![2; 64].into(),
            ..Default::default()
        };
        let group = UserOpsPerAggregator {
            userOps: vec![op.clone(), op],
            signature: vec![PBHPayload::default(); 2].abi_encode().into(),
            ..Default::default()
        };
        let call = handleAggregatedOpsCall {
            _0: vec![group.clone(), group],
            _1: Default::default(),
        };
        let encoded = call.abi_encode();
        let decoded = decode_bundle(&encoded).expect("canonical bundle");
        assert_eq!(decoded.abi_encode(), encoded);
        assert_eq!(
            decode_payloads(&decoded._0[0].signature)
                .expect("payloads")
                .len(),
            2
        );

        // First group, first user op, and its initCode respectively.
        for first in [3, 9, 13] {
            let mut data = encoded.clone();
            let start = 4 + first * WORD;
            data.copy_within(start..start + WORD, start + WORD);
            assert!(matches!(decode_bundle(&data), Err(Error::ReserMismatch)));
        }
        assert!(decode_bundle(&encoded[..encoded.len() - 1]).is_err());
    }

    #[test]
    fn rejects_lengths_that_overflow_word_arithmetic() {
        let mut word = [0; WORD];
        word[WORD - size_of::<usize>()..].copy_from_slice(&usize::MAX.to_be_bytes());
        assert!(check_array(&mut Decoder::new(&word), check_group).is_err());
        assert!(skip_bytes(&mut Decoder::new(&word)).is_err());
    }

    #[test]
    fn rejects_payload_count_larger_than_signature() {
        let mut signature = vec![PBHPayload::default()].abi_encode();
        signature[2 * WORD - 1] = 2;
        assert!(matches!(decode_payloads(&signature), Err(Error::Overrun)));
    }
}

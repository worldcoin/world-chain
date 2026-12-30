use std::io::Write;

use alloy_consensus::{Transaction, Typed2718};
use alloy_eips::{
    BlockNumHash,
    eip2718::Encodable2718,
    eip4844::{BYTES_PER_BLOB, Blob},
};
use alloy_network::Network;
use alloy_primitives::{B256, Bytes};
use alloy_rlp::Encodable;
use eyre::eyre::{Result, ensure, eyre};
use flate2::{Compression, write::ZlibEncoder};
use kona_genesis::RollupConfig;
use kona_protocol::{
    BASE_FRAME_LEN, Batch, ChannelId, DERIVATION_VERSION_0, Frame, L1BlockInfoTx, MAX_FRAME_LEN,
    SingleBatch,
};
use op_alloy_network::Optimism;

type L2Block = <Optimism as Network>::BlockResponse;

pub(super) const MAX_CHANNEL_BYTES: usize = 10_000_000;
pub(super) const CALLDATA_FRAME_BYTES: usize = 120_000;
pub(super) const OP_BLOB_DATA_BYTES: usize = (31 * 4 + 3) * (BYTES_PER_BLOB / 128) - 4;
const DEPOSIT_TYPE: u8 = 0x7e;

#[derive(Debug)]
pub(super) struct BatchBlock {
    pub block: BlockNumHash,
    pub batch: SingleBatch,
}

impl BatchBlock {
    pub fn from_canonical_block(block: L2Block, rollup: &RollupConfig) -> Result<Self> {
        let header = block.header;
        let txs = block.transactions.into_transactions().collect::<Vec<_>>();
        let info = txs
            .first()
            .ok_or_else(|| eyre!("L2 block has no L1 info deposit"))?;
        ensure!(
            info.ty() == DEPOSIT_TYPE,
            "first L2 transaction is not an L1 info deposit"
        );
        let timestamp = header.inner.timestamp;
        let info = L1BlockInfoTx::decode_calldata(info.input())?;
        let expected = if rollup.is_jovian_active(timestamp)
            && !rollup.is_first_jovian_block(timestamp)
        {
            matches!(info, L1BlockInfoTx::Jovian(_))
        } else if rollup.is_isthmus_active(timestamp) && !rollup.is_first_isthmus_block(timestamp) {
            matches!(info, L1BlockInfoTx::Isthmus(_))
        } else if rollup.is_ecotone_active(timestamp) && !rollup.is_first_ecotone_block(timestamp) {
            matches!(info, L1BlockInfoTx::Ecotone(_))
        } else {
            matches!(info, L1BlockInfoTx::Bedrock(_))
        };
        ensure!(
            expected,
            "L1 info deposit format disagrees with the L2 fork schedule"
        );
        let origin = info.id();
        let transactions = txs
            .into_iter()
            .filter(|tx| tx.ty() != DEPOSIT_TYPE)
            .map(|tx| Bytes::from(tx.inner.inner.inner().encoded_2718()))
            .collect();
        Ok(Self {
            block: BlockNumHash::new(header.inner.number, header.hash),
            batch: SingleBatch {
                parent_hash: header.inner.parent_hash,
                epoch_num: origin.number,
                epoch_hash: origin.hash,
                timestamp,
                transactions,
            },
        })
    }
}

/// Encode consecutively applied blocks as one zlib channel of singular batches.
pub(super) fn encode_channel(blocks: &[BatchBlock], l2_block_time: u64) -> Result<Vec<u8>> {
    ensure!(!blocks.is_empty(), "cannot publish an empty batch channel");
    for pair in blocks.windows(2) {
        let previous = &pair[0];
        let next = &pair[1];
        ensure!(
            previous.block.number.checked_add(1) == Some(next.block.number)
                && previous.block.hash == next.batch.parent_hash
                && previous.batch.timestamp.checked_add(l2_block_time)
                    == Some(next.batch.timestamp),
            "L2 blocks are not consecutive on one branch"
        );
    }

    let mut compressor = ZlibEncoder::new(Vec::new(), Compression::default());
    let mut batch = Vec::new();
    let mut prefix = Vec::new();
    let mut size = 0;
    for block in blocks {
        // Count before allocating the serialized batch to keep channel memory bounded.
        let batch_size = block
            .batch
            .length()
            .checked_add(1)
            .ok_or_else(|| eyre!("L2 batch size overflow"))?;
        ensure!(
            batch_size <= MAX_CHANNEL_BYTES - size,
            "batch channel exceeds its RLP budget"
        );
        prefix.clear();
        alloy_rlp::Header {
            list: false,
            payload_length: batch_size,
        }
        .encode(&mut prefix);
        size += prefix.len() + batch_size;
        ensure!(
            size <= MAX_CHANNEL_BYTES,
            "batch channel exceeds its RLP budget"
        );

        batch.clear();
        Batch::Single(block.batch.clone()).encode(&mut batch)?;
        compressor.write_all(&prefix)?;
        compressor.write_all(&batch)?;
    }
    Ok(compressor.finish()?)
}

/// Each transaction carries a complete versioned frame. Blob data uses the same frame prefix.
pub(super) fn frame_channel(channel: &[u8], id: ChannelId, limit: usize) -> Result<Vec<Bytes>> {
    let capacity = limit
        .checked_sub(1 + BASE_FRAME_LEN)
        .filter(|capacity| *capacity > 0 && *capacity <= MAX_FRAME_LEN)
        .ok_or_else(|| eyre!("invalid batch frame byte limit"))?;
    ensure!(
        !channel.is_empty(),
        "cannot frame an empty compressed channel"
    );
    let count = channel.len().div_ceil(capacity);
    ensure!(
        count <= usize::from(u16::MAX) + 1,
        "too many frames in a batch channel"
    );

    channel
        .chunks(capacity)
        .enumerate()
        .map(|(index, data)| {
            let frame = Frame::new(id, u16::try_from(index)?, data.to_vec(), index + 1 == count);
            let mut wire = Vec::with_capacity(1 + BASE_FRAME_LEN + data.len());
            wire.push(DERIVATION_VERSION_0);
            wire.extend_from_slice(&frame.encode());
            Ok(wire.into())
        })
        .collect()
}

/// OP's version-zero blob format packs 127 stream bytes into four field elements.
pub(super) fn encode_blob(frame: &[u8]) -> Result<Blob> {
    ensure!(
        frame.len() <= OP_BLOB_DATA_BYTES,
        "frame exceeds OP blob capacity"
    );
    let size = u32::try_from(frame.len())?.to_be_bytes();
    let mut stream = [0, size[1], size[2], size[3]]
        .into_iter()
        .chain(frame.iter().copied());
    let mut result = Blob::ZERO;
    let (groups, _) = result.as_mut_slice().as_chunks_mut::<128>();
    for group in groups.iter_mut().take((frame.len() + 4).div_ceil(127)) {
        let mut first_bytes = [0; 4];
        let (fields, _) = group.as_chunks_mut::<32>();
        for (index, field) in fields.iter_mut().enumerate() {
            for byte in &mut field[1..] {
                *byte = stream.next().unwrap_or_default();
            }
            if index < 3 {
                first_bytes[index] = stream.next().unwrap_or_default();
            }
        }
        let [x, y, z, _] = first_bytes;
        group[0] = x & 0x3f;
        group[32] = ((x & 0xc0) >> 2) | (y & 0x0f);
        group[64] = z & 0x3f;
        group[96] = ((z & 0xc0) >> 2) | (y >> 4);
    }
    Ok(result)
}

/// Derives a stable ID from exact L2 hashes and the first L1 submission nonce of a channel.
pub(super) fn channel_id(first: B256, last: B256, nonce: u64) -> ChannelId {
    let mut key = [0; 72];
    key[..32].copy_from_slice(first.as_slice());
    key[32..64].copy_from_slice(last.as_slice());
    key[64..].copy_from_slice(&nonce.to_be_bytes());
    let mut id = ChannelId::default();
    id.copy_from_slice(&alloy_primitives::keccak256(key)[..16]);
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use kona_protocol::BatchReader;

    #[test]
    fn versioned_frames_roundtrip_through_kona() -> Result<()> {
        let block = BatchBlock {
            block: BlockNumHash::new(1, B256::repeat_byte(1)),
            batch: SingleBatch {
                epoch_num: 10,
                epoch_hash: B256::repeat_byte(2),
                timestamp: 100,
                transactions: vec![Bytes::from_static(&[2, 0x90, 0x44])],
                ..Default::default()
            },
        };
        let compressed = encode_channel(std::slice::from_ref(&block), 2)?;
        let id = channel_id(block.block.hash, block.block.hash, 7);
        let frames = frame_channel(&compressed, id, 1 + BASE_FRAME_LEN + 10)?;
        assert!(frames.len() > 1);
        let mut joined = Vec::new();
        for (num, wire) in frames.iter().enumerate() {
            let frame = Frame::parse_frames(wire)?
                .pop()
                .ok_or_else(|| eyre!("no frame"))?;
            assert_eq!(frame.id, id);
            assert_eq!(usize::from(frame.number), num);
            assert_eq!(frame.is_last, num + 1 == frames.len());
            joined.extend_from_slice(&frame.data);
        }
        let mut reader = BatchReader::new(joined, MAX_CHANNEL_BYTES, 0);
        assert_eq!(
            reader.next_batch(&RollupConfig::default()),
            Some(Batch::Single(block.batch))
        );
        assert_eq!(reader.next_batch(&RollupConfig::default()), None);
        Ok(())
    }

    #[test]
    fn op_blob_encoding_straddles_field_and_round_boundaries() -> Result<()> {
        let payload = vec![0xdb; OP_BLOB_DATA_BYTES];
        let blob = encode_blob(&payload)?;
        assert_eq!(&blob[1..5], &[0, 1, 0xfb, 0xfc]);
        assert_eq!(blob[0], 0x1b);
        assert_eq!(blob[32], 0x3b);
        assert_eq!(blob[64], 0x1b);
        assert_eq!(blob[96], 0x3d);
        assert_eq!(blob[128], 0x1b);
        assert_eq!(blob[BYTES_PER_BLOB - 1], 0xdb);
        assert!(encode_blob(&vec![0; OP_BLOB_DATA_BYTES + 1]).is_err());
        assert_eq!(encode_blob(&[9])?[5], 9);
        Ok(())
    }
}

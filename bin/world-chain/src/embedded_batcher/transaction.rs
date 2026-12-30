use alloy_consensus::{
    SignableTransaction, Transaction, TxEip1559, TxEip4844, TxEip4844Variant, TxEnvelope,
    TypedTransaction, transaction::SignerRecoverable,
};
use alloy_eips::{
    Decodable2718, Encodable2718,
    eip4844::{BlobTransactionSidecar, env_settings::EnvKzgSettings},
};
use alloy_primitives::{Bytes, TxKind};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::TransactionRequest;
use eyre::eyre::{Result, ensure, eyre};
use tokio::time::Instant;
use world_chain_signer::BatcherSigner;

use super::{
    RPC_TIMEOUT,
    channel::encode_blob,
    journal::{Attempt, DataAvailability, Identity},
    rpc,
};

pub(super) fn check_attempt(
    identity: &Identity,
    nonce: u64,
    frame: &Bytes,
    attempt: &Attempt,
) -> Result<TxEnvelope> {
    let cancellation = Bytes::new();
    let frame = if attempt.cancellation {
        &cancellation
    } else {
        frame
    };
    let mut raw = attempt.wire.as_ref();
    let tx = TxEnvelope::decode_2718(&mut raw)?;
    ensure!(
        raw.is_empty()
            && tx.encoded_2718().as_slice() == attempt.wire.as_ref()
            && *tx.tx_hash() == attempt.hash
            && tx.nonce() == nonce
            && tx.chain_id() == Some(identity.l1_chain_id)
            && tx.to() == Some(identity.inbox)
            && tx.value().is_zero()
            && tx.recover_signer().ok() == Some(identity.sender),
        "persisted batch transaction does not match the signer, chain, nonce, inbox or digest"
    );
    match (identity.da, &tx) {
        (DataAvailability::Calldata, TxEnvelope::Eip1559(signed)) => {
            ensure!(
                signed.tx().input == *frame,
                "persisted batch calldata differs from the frame"
            );
        }
        (DataAvailability::Blob, TxEnvelope::Eip4844(signed)) => {
            let tx = signed.tx();
            let sidecar = tx
                .sidecar()
                .ok_or_else(|| eyre!("persisted blob transaction has no sidecar"))?;
            ensure!(
                tx.input().is_empty() && sidecar.blobs() == [encode_blob(frame)?],
                "persisted blob batch data differs from the frame"
            );
            ensure!(
                sidecar
                    .versioned_hashes()
                    .eq(tx.tx().blob_versioned_hashes.iter().copied()),
                "persisted blob commitments differ from the signed references"
            );
        }
        _ => {
            return Err(eyre!(
                "persisted batch transaction type differs from DA mode"
            ));
        }
    }
    Ok(tx)
}

struct Fees {
    max_fee: u128,
    tip: u128,
    blob_fee: u128,
}

impl Fees {
    async fn estimate(
        l1: &RootProvider,
        da: DataAvailability,
        previous: Option<&TxEnvelope>,
        cap: u128,
    ) -> Result<Self> {
        let fees = rpc("estimate L1 transaction fees", l1.estimate_eip1559_fees()).await?;
        let mut next = Self {
            max_fee: fees.max_fee_per_gas.max(1),
            tip: fees.max_priority_fee_per_gas.max(1),
            blob_fee: 0,
        };
        if da == DataAvailability::Blob {
            next.blob_fee = rpc("read L1 blob base fee", l1.get_blob_base_fee())
                .await?
                .saturating_mul(2)
                .max(1);
        }
        if let Some(previous) = previous {
            // Type 3 replacement policy also raises execution fees by 100%.
            let bump = |value: u128| match da {
                DataAvailability::Blob => value.saturating_mul(2).saturating_add(1),
                DataAvailability::Calldata => {
                    value.saturating_add(value.div_ceil(8)).saturating_add(1)
                }
            };
            next.max_fee = next.max_fee.max(bump(previous.max_fee_per_gas()));
            next.tip = next.tip.max(bump(
                previous.max_priority_fee_per_gas().unwrap_or_default(),
            ));
            if let Some(fee) = previous.max_fee_per_blob_gas() {
                next.blob_fee = next.blob_fee.max(bump(fee));
            }
        }
        next.max_fee = next.max_fee.max(next.tip);
        ensure!(
            next.max_fee <= cap && next.blob_fee <= cap,
            "L1 batch fee exceeds configured ceiling"
        );
        Ok(next)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn sign_attempt(
    l1: &RootProvider,
    signer: &BatcherSigner,
    identity: &Identity,
    nonce: u64,
    frame: &Bytes,
    previous: Option<&Attempt>,
    cap: u128,
    now: u64,
    cancellation: bool,
    check_authority: impl FnOnce() -> Result<()>,
) -> Result<Attempt> {
    let previous = previous
        .map(|attempt| check_attempt(identity, nonce, frame, attempt))
        .transpose()?;
    let fees = Fees::estimate(l1, identity.da, previous.as_ref(), cap).await?;
    let empty = Bytes::new();
    let frame = if cancellation { &empty } else { frame };
    let sidecar = match identity.da {
        DataAvailability::Calldata => None,
        DataAvailability::Blob => Some(BlobTransactionSidecar::try_from_blobs_with_settings(
            vec![encode_blob(frame)?],
            EnvKzgSettings::Default.get(),
        )?),
    };
    let calldata = match identity.da {
        DataAvailability::Calldata => frame.clone(),
        DataAvailability::Blob => Bytes::new(),
    };
    let base = TxEip1559 {
        chain_id: identity.l1_chain_id,
        nonce,
        max_fee_per_gas: fees.max_fee,
        max_priority_fee_per_gas: fees.tip,
        to: TxKind::Call(identity.inbox),
        input: calldata,
        ..Default::default()
    };
    let mut gas_request: TransactionRequest = base.clone().into();
    gas_request.gas = None;
    let gas_limit = if let Some(previous) = &previous {
        previous.gas_limit()
    } else {
        rpc(
            "estimate batch inbox gas",
            l1.estimate_gas(gas_request.from(identity.sender)),
        )
        .await?
    };
    let draft = if let Some(sidecar) = &sidecar {
        TypedTransaction::Eip4844(TxEip4844Variant::TxEip4844(TxEip4844 {
            chain_id: base.chain_id,
            nonce: base.nonce,
            gas_limit,
            max_fee_per_gas: base.max_fee_per_gas,
            max_priority_fee_per_gas: base.max_priority_fee_per_gas,
            to: identity.inbox,
            max_fee_per_blob_gas: fees.blob_fee,
            blob_versioned_hashes: sidecar.versioned_hashes().collect(),
            ..Default::default()
        }))
    } else {
        TypedTransaction::Eip1559(TxEip1559 { gas_limit, ..base })
    };
    check_authority()?;
    let signature = signer.sign(&draft, Instant::now() + RPC_TIMEOUT).await?;
    let signed = match (draft, sidecar) {
        (TypedTransaction::Eip4844(TxEip4844Variant::TxEip4844(tx)), Some(sidecar)) => {
            TxEnvelope::Eip4844(
                TxEip4844Variant::from(tx.with_sidecar(sidecar)).into_signed(signature),
            )
        }
        (TypedTransaction::Eip1559(tx), None) => TxEnvelope::Eip1559(tx.into_signed(signature)),
        _ => return Err(eyre!("batch signing type and sidecar disagree")),
    };
    Ok(Attempt {
        hash: *signed.tx_hash(),
        wire: signed.encoded_2718().into(),
        signed_at: now,
        cancellation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_network::TxSignerSync;
    use alloy_primitives::{Address, B256};
    use alloy_signer_local::PrivateKeySigner;

    #[test]
    fn neutral_replacement_cannot_be_replayed_as_batch_data() -> Result<()> {
        let signer = PrivateKeySigner::from_bytes(&B256::repeat_byte(7))?;
        let identity = Identity {
            l1_chain_id: 14,
            l2_chain_id: 15,
            l2_genesis: B256::repeat_byte(8),
            inbox: Address::repeat_byte(9),
            sender: signer.address(),
            da: DataAvailability::Calldata,
        };
        let mut tx = TxEip1559 {
            chain_id: identity.l1_chain_id,
            nonce: 16,
            to: TxKind::Call(identity.inbox),
            ..Default::default()
        };
        let signature = signer.sign_transaction_sync(&mut tx)?;
        let signed: TxEnvelope = tx.into_signed(signature).into();
        let mut attempt = Attempt {
            hash: *signed.tx_hash(),
            wire: signed.encoded_2718().into(),
            signed_at: 20,
            cancellation: true,
        };
        let frame = Bytes::from_static(&[0, 1, 2]);
        check_attempt(&identity, 16, &frame, &attempt)?;
        attempt.cancellation = false;
        assert!(check_attempt(&identity, 16, &frame, &attempt).is_err());
        Ok(())
    }
}

use crate::{
    Error, Result, SigningAdmission,
    config::{BatcherSignerConfig, SigningTransport},
    ed25519::HexBytes,
    transport::{Method, TRANSACTION_BODY, Transport, encode_binary_request, encode_request},
};
use alloy_consensus::{
    SignableTransaction, Transaction, TxEip4844Variant, TxEnvelope, TypedTransaction,
    transaction::SignerRecoverable,
};
use alloy_eips::{Decodable2718, Encodable2718, eip2930::AccessList};
use alloy_primitives::{Address, B256, Signature};
use serde::Serialize;
use std::sync::Arc;
use tokio::time::Instant;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TransactionRequest<'a> {
    from: Address,
    to: Address,
    gas: String,
    nonce: String,
    chain_id: String,
    value: String,
    max_fee_per_gas: String,
    max_priority_fee_per_gas: String,
    input: HexBytes<'a>,
    access_list: Option<&'a AccessList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blob_versioned_hashes: Option<&'a [B256]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_fee_per_blob_gas: Option<String>,
}

/// The batcher's separate signer identity accepts only unsided type 2 and type 3 transactions.
#[derive(Clone, Debug)]
pub struct BatcherSigner {
    transport: Arc<Transport>,
    expected: Address,
}

impl BatcherSigner {
    pub fn new(config: BatcherSignerConfig) -> Result<Self> {
        if config.expected_address == Address::ZERO {
            return Err(Error::Config("batch signer address must be nonzero"));
        }
        Ok(Self {
            transport: Arc::new(Transport::new(config.connection, "batcher")?),
            expected: config.expected_address,
        })
    }

    pub const fn address(&self) -> Address {
        self.expected
    }

    pub async fn health(&self, deadline: Instant) -> Result<()> {
        self.transport.health(deadline).await
    }

    pub async fn sign(
        &self,
        transaction: &TypedTransaction,
        deadline: Instant,
    ) -> Result<Signature> {
        if !matches!(
            transaction,
            TypedTransaction::Eip1559(_)
                | TypedTransaction::Eip4844(TxEip4844Variant::TxEip4844(_))
        ) {
            return Err(Error::Config(
                "batch signing requires type 2 or type 3 without a sidecar",
            ));
        }
        let to = transaction
            .to()
            .ok_or(Error::Config("batch transaction requires an inbox"))?;
        let chain = transaction
            .chain_id()
            .ok_or(Error::Config("batch transaction requires a chain ID"))?;
        let method = Method::Transaction;

        self.transport
            .sign(
                method,
                SigningAdmission::Immediate,
                deadline,
                |wire, id| match wire {
                    SigningTransport::JsonRpc => {
                        if transaction.input().len() > TRANSACTION_BODY / 2 {
                            return Err(Error::TooLarge("batch transaction calldata"));
                        }
                        encode_request(
                            method,
                            id,
                            Some(&TransactionRequest {
                                from: self.expected,
                                to,
                                gas: format!("0x{:x}", transaction.gas_limit()),
                                nonce: format!("0x{:x}", transaction.nonce()),
                                chain_id: format!("0x{chain:x}"),
                                value: format!("0x{:x}", transaction.value()),
                                max_fee_per_gas: format!("0x{:x}", transaction.max_fee_per_gas()),
                                max_priority_fee_per_gas: format!(
                                    "0x{:x}",
                                    transaction.priority_fee_or_price()
                                ),
                                input: HexBytes(transaction.input()),
                                access_list: transaction.access_list(),
                                blob_versioned_hashes: transaction.blob_versioned_hashes(),
                                max_fee_per_blob_gas: transaction
                                    .max_fee_per_blob_gas()
                                    .map(|fee| format!("0x{fee:x}")),
                            }),
                        )
                    }
                    SigningTransport::Binary => {
                        let len = Address::len_bytes() + transaction.payload_len_for_signature();
                        encode_binary_request(method, id, len, |body| {
                            body.extend_from_slice(self.expected.as_slice());
                            transaction.encode_for_signing(body);
                        })
                    }
                },
                |raw| verify_result(raw, transaction, self.expected),
            )
            .await
    }
}

fn verify_result(raw: &[u8], expected: &TypedTransaction, address: Address) -> Result<Signature> {
    let mut bytes = raw;
    let envelope = TxEnvelope::decode_2718(&mut bytes)
        .map_err(|_| Error::InvalidResponse("invalid signed batch transaction"))?;
    if !bytes.is_empty() || envelope.encoded_2718() != raw {
        return Err(Error::InvalidResponse(
            "noncanonical or trailing batch transaction data",
        ));
    }
    let signed = envelope.into_signed();
    if signed.tx() != expected {
        return Err(Error::InvalidResponse(
            "signed batch transaction fields changed",
        ));
    }
    if signed.signature().normalize_s().is_some()
        || SignerRecoverable::recover_signer(&signed).ok() != Some(address)
    {
        return Err(Error::InvalidSignature);
    }
    Ok(*signed.signature())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{TxEip1559, TxEip4844};
    use alloy_primitives::TxKind;
    use k256::ecdsa::SigningKey;

    #[test]
    fn rejects_changed_batch_fields_and_wrong_signer() {
        let key = SigningKey::from_bytes((&[17; 32]).into()).expect("fixture key");
        let point = key.verifying_key().to_sec1_point(false);
        let address = Address::from_raw_public_key(&point.as_bytes()[1..]);
        for tx in [
            TypedTransaction::Eip1559(TxEip1559 {
                to: TxKind::Call(Address::repeat_byte(4)),
                ..Default::default()
            }),
            TypedTransaction::Eip4844(TxEip4844Variant::TxEip4844(TxEip4844 {
                to: Address::repeat_byte(4),
                blob_versioned_hashes: vec![B256::repeat_byte(2)],
                ..Default::default()
            })),
        ] {
            let hash = tx.signature_hash();
            let (sig, recid) = key.sign_prehash_recoverable(hash.as_slice());
            let signature = Signature::from_bytes_and_parity(&sig.to_bytes(), recid.is_y_odd());
            let signed: TxEnvelope = tx.clone().into_signed(signature).into();
            let mut raw = signed.encoded_2718();
            assert_eq!(verify_result(&raw, &tx, address), Ok(signature));
            assert_eq!(
                verify_result(&raw, &tx, Address::ZERO),
                Err(Error::InvalidSignature)
            );
            let mut different = tx.clone();
            match &mut different {
                TypedTransaction::Eip1559(tx) => tx.input = vec![1].into(),
                TypedTransaction::Eip4844(TxEip4844Variant::TxEip4844(tx)) => {
                    tx.blob_versioned_hashes[0] = B256::repeat_byte(3)
                }
                _ => panic!("fixture requires a batch type"),
            }
            assert!(matches!(
                verify_result(&raw, &different, address),
                Err(Error::InvalidResponse(_))
            ));
            raw.push(0);
            assert!(matches!(
                verify_result(&raw, &tx, address),
                Err(Error::InvalidResponse(_))
            ));
        }
    }
}

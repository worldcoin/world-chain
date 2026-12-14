use crate::{
    Error, Result, SigningAdmission,
    config::{Ed25519Config, SigningTransport},
    transport::{
        AUTHORIZATION_RLP, Method, PUBLICATION_RLP, Transport, encode_binary_request,
        encode_request,
    },
};
use alloy_primitives::{B256, FixedBytes};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Serialize, Serializer};
use std::sync::Arc;
use tokio::time::Instant;

pub(crate) struct HexBytes<'a>(pub &'a [u8]);
impl Serialize for HexBytes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&alloy_primitives::hex::encode_prefixed(self.0))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GrantRequest {
    key_id: B256,
    payload_id: FixedBytes<8>,
    timestamp: String,
    publisher_public_key: B256,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PublicationRequest<'a> {
    key_id: B256,
    message_rlp: HexBytes<'a>,
    authorization_rlp: HexBytes<'a>,
}

fn verifying_key(config: &Ed25519Config) -> Result<VerifyingKey> {
    let key = VerifyingKey::from_bytes(&config.expected_public_key.0)
        .map_err(|_| Error::Config("invalid expected Ed25519 key"))?;
    if key.is_weak() {
        return Err(Error::Config("weak expected Ed25519 key"));
    }
    Ok(key)
}

fn verify(key: &VerifyingKey, digest: &blake3::Hash, bytes: &[u8]) -> Result<Signature> {
    let signature = Signature::from_slice(bytes).map_err(|_| Error::InvalidSignature)?;
    key.verify_strict(digest.as_bytes(), &signature)
        .map_err(|_| Error::InvalidSignature)?;
    Ok(signature)
}

/// Only the enrolled grant operation; this client cannot publish or sign arbitrary digests.
#[derive(Clone, Debug)]
pub struct GrantSigner {
    transport: Arc<Transport>,
    key_id: B256,
    expected: VerifyingKey,
}

impl GrantSigner {
    pub fn new(config: Ed25519Config) -> Result<Self> {
        let expected = verifying_key(&config)?;
        Ok(Self {
            transport: Arc::new(Transport::new(config.connection, "flashblock_authorizer")?),
            key_id: config.key_id,
            expected,
        })
    }
    pub fn public_key(&self) -> VerifyingKey {
        self.expected
    }
    pub async fn health(&self, deadline: Instant) -> Result<()> {
        self.transport.health(deadline).await
    }
    pub async fn sign(
        &self,
        payload_id: FixedBytes<8>,
        timestamp: u64,
        publisher: B256,
        deadline: Instant,
    ) -> Result<Signature> {
        self.sign_with_admission(
            payload_id,
            timestamp,
            publisher,
            SigningAdmission::Immediate,
            deadline,
        )
        .await
    }

    /// The caller must bound and cancel superseded handovers.
    pub async fn sign_with_admission(
        &self,
        payload_id: FixedBytes<8>,
        timestamp: u64,
        publisher: B256,
        admission: SigningAdmission,
        deadline: Instant,
    ) -> Result<Signature> {
        let method = Method::Grant;
        self.transport
            .sign(
                method,
                admission,
                deadline,
                |wire, id| match wire {
                    SigningTransport::JsonRpc => encode_request(
                        method,
                        id,
                        Some(&GrantRequest {
                            key_id: self.key_id,
                            payload_id,
                            timestamp: format!("0x{timestamp:x}"),
                            publisher_public_key: publisher,
                        }),
                    ),
                    SigningTransport::Binary => encode_binary_request(method, id, 80, |body| {
                        body.extend_from_slice(self.key_id.as_slice());
                        body.extend_from_slice(payload_id.as_slice());
                        body.extend_from_slice(&timestamp.to_be_bytes());
                        body.extend_from_slice(publisher.as_slice());
                    }),
                },
                |value| {
                    let mut preimage = [0u8; 48];
                    preimage[..8].copy_from_slice(payload_id.as_slice());
                    preimage[8..16].copy_from_slice(&timestamp.to_le_bytes());
                    preimage[16..].copy_from_slice(publisher.as_slice());
                    verify(&self.expected, &blake3::hash(&preimage), value)
                },
            )
            .await
    }
}

/// Signs exact, caller-owned RLP without decoding or normalizing metadata.
#[derive(Clone, Debug)]
pub struct PublicationSigner {
    transport: Arc<Transport>,
    key_id: B256,
    expected: VerifyingKey,
}

/// Reject oversized encoded objects before hashing, JSON allocation or remote I/O.
pub fn validate_publication(message_len: usize, authorization_len: usize) -> Result<()> {
    if message_len > PUBLICATION_RLP {
        return Err(Error::TooLarge("publication RLP"));
    }
    if authorization_len > AUTHORIZATION_RLP {
        return Err(Error::TooLarge("authorization RLP"));
    }
    Ok(())
}

impl PublicationSigner {
    pub fn new(config: Ed25519Config) -> Result<Self> {
        let expected = verifying_key(&config)?;
        Ok(Self {
            transport: Arc::new(Transport::new(config.connection, "flashblock_publisher")?),
            key_id: config.key_id,
            expected,
        })
    }
    pub fn public_key(&self) -> VerifyingKey {
        self.expected
    }
    pub async fn health(&self, deadline: Instant) -> Result<()> {
        self.transport.health(deadline).await
    }
    pub async fn sign(
        &self,
        message: &[u8],
        authorization: &[u8],
        deadline: Instant,
    ) -> Result<Signature> {
        self.sign_with_admission(
            message,
            authorization,
            SigningAdmission::Immediate,
            deadline,
        )
        .await
    }

    /// The caller must bound and cancel superseded handovers.
    pub async fn sign_with_admission(
        &self,
        message: &[u8],
        authorization: &[u8],
        admission: SigningAdmission,
        deadline: Instant,
    ) -> Result<Signature> {
        validate_publication(message.len(), authorization.len())?;
        let method = Method::Publication;
        self.transport
            .sign(
                method,
                admission,
                deadline,
                |wire, id| match wire {
                    SigningTransport::JsonRpc => encode_request(
                        method,
                        id,
                        Some(&PublicationRequest {
                            key_id: self.key_id,
                            message_rlp: HexBytes(message),
                            authorization_rlp: HexBytes(authorization),
                        }),
                    ),
                    SigningTransport::Binary => {
                        let payload_len = 32 + 4 + message.len() + authorization.len();
                        encode_binary_request(method, id, payload_len, |body| {
                            body.extend_from_slice(self.key_id.as_slice());
                            body.extend_from_slice(&(message.len() as u32).to_be_bytes());
                            body.extend_from_slice(message);
                            body.extend_from_slice(authorization);
                        })
                    }
                },
                |value| {
                    let mut hash = blake3::Hasher::new();
                    hash.update(message);
                    hash.update(authorization);
                    verify(&self.expected, &hash.finalize(), value)
                },
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publication_preflight_covers_the_approved_decoded_bound() {
        for len in [8 * 1024 * 1024 + 1, 16 * 1024 * 1024 - 1, 16 * 1024 * 1024] {
            assert_eq!(validate_publication(len, 256), Ok(()));
        }
        assert_eq!(
            validate_publication(16 * 1024 * 1024 + 1, 256),
            Err(Error::TooLarge("publication RLP"))
        );
        assert_eq!(
            validate_publication(1, 257),
            Err(Error::TooLarge("authorization RLP"))
        );
        assert_eq!(
            validate_publication(usize::MAX, 1),
            Err(Error::TooLarge("publication RLP"))
        );
    }
}

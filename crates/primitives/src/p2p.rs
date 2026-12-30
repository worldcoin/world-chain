use std::marker::PhantomData;

use alloy_primitives::{B64, Bytes};
use alloy_rlp::{Decodable, Encodable, Header};
use alloy_rpc_types_engine::PayloadId;
use bytes::{Buf as _, BufMut as _, BytesMut};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{error::FlashblocksError, primitives::FlashblocksPayloadV1};

/// An authorization token that grants a builder permission to publish flashblocks for a specific payload.
///
/// The `authorizer_sig` is made over the `payload_id`, `timestamp`, and `builder_vk`. This is
/// useful because it allows the authorizer to control which builders can publish flashblocks in
/// real time, without relying on consumers to verify the builder's public key against a
/// pre-defined list.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorization {
    /// The unique identifier of the payload this authorization applies to
    pub payload_id: PayloadId,
    /// Unix timestamp in seconds corresponding to the PayloadAttributes timestamp
    pub timestamp: u64,
    /// The public key of the builder who is authorized to sign messages
    pub builder_vk: VerifyingKey,
    /// The authorizer's signature over the payload_id, timestamp, and builder_vk
    pub authorizer_sig: Signature,
}

/// A message requesting to start publishing flashblock payloads
#[derive(Copy, Clone, Debug, PartialEq, Deserialize, Serialize, Eq)]
pub struct StartPublish;
/// A message requesting to stop publishing flashblock payloads.
///
/// This is a simple marker message with no fields that indicates the sender
/// wants to stop publishing flashblock payloads.
#[derive(Copy, Clone, Debug, PartialEq, Deserialize, Serialize, Eq)]
pub struct StopPublish;

/// A message that can be sent over the Flashblocks P2P network.
///
/// This enum represents the top-level message types that can be transmitted
/// over the P2P network. Currently all messages are wrapped in authorization to ensure
/// only authorized builders can create new messages.
#[allow(clippy::large_enum_variant)]
#[repr(u8)]
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Eq)]
pub enum FlashblocksP2PMsg {
    /// An authorized message containing a signed and authorized payload
    Authorized(Authorized) = 0x00,
    /// Requests that the remote peer begin forwarding flashblocks to us.
    RequestFlashblocks = 0x01,
    /// Accepts a previously sent [`Self::RequestFlashblocks`] request.
    AcceptFlashblocks = 0x02,
    /// Rejects a previously sent [`Self::RequestFlashblocks`] request.
    RejectFlashblocks = 0x03,
    /// Sent by a receiver to terminate an active flashblocks feed from a sender.
    CancelFlashblocks = 0x04,
}

/// The different types of authorized messages that can be sent over the Flashblocks P2P network.
///
/// This enum represents the actual payload types that can be wrapped in authorization.
/// Each variant corresponds to a specific type of operation or data transmission.
#[allow(clippy::large_enum_variant)]
#[repr(u8)]
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Eq)]
pub enum AuthorizedMsg {
    /// A flashblock payload containing a list of transactions and associated metadata
    FlashblocksPayloadV1(FlashblocksPayloadV1) = 0x00,
    /// A declaration to start publishing flashblock payloads from a specific block number
    StartPublish(StartPublish) = 0x01,
    /// A declaration to stop publishing flashblock payloads
    StopPublish(StopPublish) = 0x02,
}

impl From<FlashblocksPayloadV1> for AuthorizedMsg {
    fn from(payload: FlashblocksPayloadV1) -> Self {
        Self::FlashblocksPayloadV1(payload)
    }
}

impl From<StartPublish> for AuthorizedMsg {
    fn from(req: StartPublish) -> Self {
        Self::StartPublish(req)
    }
}

impl From<StopPublish> for AuthorizedMsg {
    fn from(res: StopPublish) -> Self {
        Self::StopPublish(res)
    }
}

impl Authorization {
    /// Creates a new authorization token for a builder to publish messages for a specific payload.
    ///
    /// This function creates a cryptographic authorization by signing a message containing the
    /// payload ID, timestamp, and builder's public key using the authorizer's signing key.
    ///
    /// # Arguments
    ///
    /// * `payload_id` - The unique identifier of the payload this authorization applies to
    /// * `timestamp` - Unix timestamp associated with this `payload_id`
    /// * `authorizer_sk` - The authorizer's signing key used to create the signature
    /// * `actor_vk` - The verifying key of the actor being authorized
    ///
    /// # Returns
    ///
    /// A new `Authorization` instance with the generated signature
    pub fn new(
        payload_id: PayloadId,
        timestamp: u64,
        authorizer_sk: &SigningKey,
        actor_vk: VerifyingKey,
    ) -> Self {
        let mut msg = payload_id.0.to_vec();
        msg.extend_from_slice(&timestamp.to_le_bytes());
        msg.extend_from_slice(actor_vk.as_bytes());
        let hash = blake3::hash(&msg);
        let sig = authorizer_sk.sign(hash.as_bytes());

        Self {
            payload_id,
            timestamp,
            builder_vk: actor_vk,
            authorizer_sig: sig,
        }
    }

    /// Verifies the authorization signature against the provided authorizer's verifying key.
    ///
    /// This function reconstructs the signed message from the authorization data and verifies
    /// that the signature was created by the holder of the authorizer's private key.
    ///
    /// # Arguments
    ///
    /// * `authorizer_sk` - The verifying key of the authorizer to verify against
    ///
    /// # Returns
    ///
    /// * `Ok(())` if the signature is valid
    /// * `Err(FlashblocksP2PError::InvalidAuthorizerSig)` if the signature is invalid
    pub fn verify(&self, authorizer_sk: VerifyingKey) -> Result<(), FlashblocksError> {
        let mut msg = self.payload_id.0.to_vec();
        msg.extend_from_slice(&self.timestamp.to_le_bytes());
        msg.extend_from_slice(self.builder_vk.as_bytes());
        let hash = blake3::hash(&msg);
        authorizer_sk
            .verify(hash.as_bytes(), &self.authorizer_sig)
            .map_err(|_| FlashblocksError::InvalidAuthorizerSig)
    }
}

impl Encodable for Authorization {
    fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
        // pre-serialize the key & sig once so we can reuse the bytes & lengths
        let pub_bytes = Bytes::copy_from_slice(self.builder_vk.as_bytes()); // 33 bytes
        let sig_bytes = Bytes::copy_from_slice(&self.authorizer_sig.to_bytes()); // 64 bytes

        let payload_len = self.payload_id.0.length()
            + self.timestamp.length()
            + pub_bytes.length()
            + sig_bytes.length();

        Header {
            list: true,
            payload_length: payload_len,
        }
        .encode(out);

        // 1. payload_id (inner B64 already Encodable)
        self.payload_id.0.encode(out);
        // 2. timestamp
        self.timestamp.encode(out);
        // 3. builder_pub
        pub_bytes.encode(out);
        // 4. authorizer_sig
        sig_bytes.encode(out);
    }

    fn length(&self) -> usize {
        let pub_bytes = Bytes::copy_from_slice(self.builder_vk.as_bytes());
        let sig_bytes = Bytes::copy_from_slice(&self.authorizer_sig.to_bytes());

        let payload_len = self.payload_id.0.length()
            + self.timestamp.length()
            + pub_bytes.length()
            + sig_bytes.length();

        Header {
            list: true,
            payload_length: payload_len,
        }
        .length()
            + payload_len
    }
}

impl Decodable for Authorization {
    fn decode(buf: &mut &[u8]) -> Result<Self, alloy_rlp::Error> {
        let header = Header::decode(buf)?;
        if !header.list {
            return Err(alloy_rlp::Error::UnexpectedString);
        }
        let mut body = &buf[..header.payload_length];

        // 1. payload_id
        let payload_id = alloy_rpc_types_engine::PayloadId(B64::decode(&mut body)?);

        // 2. timestamp
        let timestamp = u64::decode(&mut body)?;

        // 3. builder_pub
        let pub_bytes = Bytes::decode(&mut body)?;
        let builder_pub = VerifyingKey::try_from(pub_bytes.as_ref())
            .map_err(|_| alloy_rlp::Error::Custom("bad builder_pub"))?;

        // 4. authorizer_sig
        let sig_bytes = Bytes::decode(&mut body)?;
        let authorizer_sig = Signature::try_from(sig_bytes.as_ref())
            .map_err(|_| alloy_rlp::Error::Custom("bad signature"))?;

        // advance caller’s slice cursor
        *buf = &buf[header.payload_length..];

        Ok(Self {
            payload_id,
            timestamp,
            builder_vk: builder_pub,
            authorizer_sig,
        })
    }
}

/// A type-safe wrapper around an authorized message for the Flashblocks P2P network.
///
/// This struct provides type safety by encoding the specific message type `T`
/// at the type level while wrapping the underlying `Authorized` message. It uses a
/// phantom type marker to maintain type information without runtime overhead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizedPayload<T> {
    /// The underlying authorized message containing the actual payload and signatures
    pub authorized: Authorized,
    /// Phantom type marker to maintain type safety for the specific message type
    pub _marker: PhantomData<T>,
}

impl<T> AuthorizedPayload<T>
where
    T: Into<AuthorizedMsg>,
{
    /// Creates a new type-safe authorized payload.
    ///
    /// This constructor creates an authorized message by wrapping the provided message
    /// with authorization and signing it with the actor's signing key.
    ///
    /// # Arguments
    ///
    /// * `actor_sk` - The signing key of the actor (builder) creating the message
    /// * `authorization` - The authorization token granting permission to send this message
    /// * `msg` - The message payload to be authorized and signed
    ///
    /// # Returns
    ///
    /// A new `AuthorizedPayload<T>` instance with type safety for the message type
    pub fn new(actor_sk: &SigningKey, authorization: Authorization, msg: T) -> Self {
        let msg = msg.into();
        let authorized = Authorized::new(actor_sk, authorization, msg);

        Self {
            authorized,
            _marker: PhantomData,
        }
    }
}

/// A signed and authorized message that can be sent over the Flashblocks P2P network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorized {
    /// The msg that is being authorized and signed over.
    pub msg: AuthorizedMsg,
    /// The authorization that grants permission to send this message.
    pub authorization: Authorization,
    /// The signature of the actor, made over the hash of the message and authorization.
    pub actor_sig: Signature,
}

impl Authorized {
    /// Creates a new authorized message by combining a message with authorization and signing it.
    ///
    /// This function takes a message and authorization token, encodes them together, creates
    /// a hash of the combined data, and signs it with the actor's signing key.
    ///
    /// # Arguments
    ///
    /// * `actor_sk` - The signing key of the actor (builder) creating the message
    /// * `authorization` - The authorization token granting permission to send this message
    /// * `msg` - The message to be authorized and signed
    ///
    /// # Returns
    ///
    /// A new `Authorized` instance containing the message, authorization, and signature
    pub fn new(actor_sk: &SigningKey, authorization: Authorization, msg: AuthorizedMsg) -> Self {
        let mut encoded = Vec::new();
        msg.encode(&mut encoded);
        authorization.encode(&mut encoded);

        let hash = blake3::hash(&encoded);
        let actor_sig = actor_sk.sign(hash.as_bytes());

        Self {
            msg,
            authorization,
            actor_sig,
        }
    }

    /// Verifies both the authorization and actor signatures.
    ///
    /// This function performs a two-step verification process:
    /// 1. Verifies that the authorization signature is valid for the given authorizer
    /// 2. Verifies that the actor signature is valid for the message and authorization
    ///
    /// # Arguments
    ///
    /// * `authorizer_sk` - The public key of the authorizer to verify against
    ///
    /// # Returns
    ///
    /// * `Ok(())` if both signatures are valid
    /// * `Err(FlashblocksP2PError::InvalidAuthorizerSig)` if the authorization signature is invalid
    /// * `Err(FlashblocksP2PError::InvalidBuilderSig)` if the actor signature is invalid
    pub fn verify(&self, authorizer_sk: VerifyingKey) -> Result<(), FlashblocksError> {
        self.authorization.verify(authorizer_sk)?;

        let mut encoded = Vec::new();
        self.msg.encode(&mut encoded);
        self.authorization.encode(&mut encoded);

        let hash = blake3::hash(&encoded);
        self.authorization
            .builder_vk
            .verify(hash.as_bytes(), &self.actor_sig)
            .map_err(|_| FlashblocksError::InvalidBuilderSig)
    }

    /// Parses a frame without decoding the message body.
    ///
    /// Only the fixed-size authorization and signature are decoded, so an unauthenticated peer
    /// cannot force an unbounded allocation before [`AuthorizedParts::verify`] runs. The network
    /// path must use this rather than [`Decodable::decode`].
    pub fn parse<'a>(buf: &mut &'a [u8]) -> Result<AuthorizedParts<'a>, FlashblocksError> {
        let header = Header::decode(buf)?;
        if !header.list {
            return Err(alloy_rlp::Error::UnexpectedString.into());
        }
        let body = &buf[..header.payload_length];

        // 1. payload — sized from its header alone, decoded only once the signatures check out
        let mut cursor = body;
        let msg_header = Header::decode(&mut cursor)?;
        if !msg_header.list {
            return Err(alloy_rlp::Error::Custom("AuthorizedMsg must be an RLP list").into());
        }
        let msg_len = body.len() - cursor.len() + msg_header.payload_length;

        // 2. authorization
        let after_msg = &body[msg_len..];
        let mut rest = after_msg;
        let authorization = Authorization::decode(&mut rest)?;
        let signed_len = msg_len + (after_msg.len() - rest.len());

        // 3. builder signature
        let sig_bytes = Bytes::decode(&mut rest)?;
        let actor_sig = Signature::try_from(sig_bytes.as_ref())
            .map_err(|_| alloy_rlp::Error::Custom("bad signature"))?;
        if !rest.is_empty() {
            return Err(alloy_rlp::Error::Custom("trailing authorized list data").into());
        }

        // advance caller's cursor
        *buf = &buf[header.payload_length..];

        Ok(AuthorizedParts {
            authorization,
            actor_sig,
            msg: &body[..msg_len],
            signed: &body[..signed_len],
        })
    }

    /// Converts this `Authorized` message into a type-safe `AuthorizedPayload<T>` without verification.
    ///
    /// This is an unchecked conversion that bypasses type checking. The caller must ensure
    /// that the contained message is actually of type `T`.
    ///
    /// # Type Parameters
    ///
    /// * `T` - The expected type of the contained message
    ///
    /// # Returns
    ///
    /// An `AuthorizedPayload<T>` wrapper around this authorized message
    pub fn into_unchecked<T>(self) -> AuthorizedPayload<T> {
        AuthorizedPayload::<T> {
            authorized: self,
            _marker: PhantomData,
        }
    }
}

impl<T> AuthorizedPayload<T>
where
    AuthorizedMsg: AsRef<T>,
{
    /// Returns a reference to the underlying message of type `T`.
    ///
    /// This method provides type-safe access to the contained message by leveraging
    /// the `AsRef` trait implementation to extract the specific message type.
    ///
    /// # Returns
    ///
    /// A reference to the message of type `T`
    pub fn msg(&self) -> &T {
        self.authorized.msg.as_ref()
    }
}

impl Encodable for Authorized {
    fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
        // encode once so we know the length beforehand
        let sig_bytes = Bytes::copy_from_slice(&self.actor_sig.to_bytes());
        let payload_len = self.msg.length() + self.authorization.length() + sig_bytes.length();

        Header {
            list: true,
            payload_length: payload_len,
        }
        .encode(out);

        // 1. payload
        self.msg.encode(out);
        // 2. authorization
        self.authorization.encode(out);
        // 3. builder signature
        sig_bytes.encode(out);
    }

    fn length(&self) -> usize {
        let sig_bytes = Bytes::copy_from_slice(&self.actor_sig.to_bytes());
        let payload_len = self.msg.length() + self.authorization.length() + sig_bytes.length();

        Header {
            list: true,
            payload_length: payload_len,
        }
        .length()
            + payload_len
    }
}

impl Decodable for Authorized {
    fn decode(buf: &mut &[u8]) -> Result<Self, alloy_rlp::Error> {
        let header = Header::decode(buf)?;
        if !header.list {
            return Err(alloy_rlp::Error::UnexpectedString);
        }

        let mut body = &buf[..header.payload_length];

        // 1. payload
        let payload = AuthorizedMsg::decode(&mut body)?;
        // 2. authorization
        let authorization = Authorization::decode(&mut body)?;
        // 3. builder signature
        let sig_bytes = Bytes::decode(&mut body)?;
        let builder_sig = Signature::try_from(sig_bytes.as_ref())
            .map_err(|_| alloy_rlp::Error::Custom("bad signature"))?;
        if !body.is_empty() {
            return Err(alloy_rlp::Error::Custom("trailing authorized list data"));
        }

        // advance caller’s cursor
        *buf = &buf[header.payload_length..];

        Ok(Self {
            msg: payload,
            authorization,
            actor_sig: builder_sig,
        })
    }
}

/// An [`Authorized`] frame whose fixed-size fields are decoded but whose message body is not.
#[derive(Clone, Debug)]
pub struct AuthorizedParts<'a> {
    /// The authorization that grants permission to send this message.
    pub authorization: Authorization,
    /// The signature of the actor, made over the hash of the message and authorization.
    pub actor_sig: Signature,
    /// RLP-encoded [`AuthorizedMsg`], left undecoded until the signatures verify.
    msg: &'a [u8],
    /// `rlp(msg) || rlp(authorization)` — the actor signature preimage, contiguous on the wire.
    signed: &'a [u8],
}

impl AuthorizedParts<'_> {
    /// Verifies the authorizer and actor signatures.
    pub fn verify(&self, authorizer_vk: VerifyingKey) -> Result<(), FlashblocksError> {
        self.authorization.verify(authorizer_vk)?;

        let hash = blake3::hash(self.signed);
        self.authorization
            .builder_vk
            .verify(hash.as_bytes(), &self.actor_sig)
            .map_err(|_| FlashblocksError::InvalidBuilderSig)
    }

    /// Decodes the message body. Only call once [`Self::verify`] has succeeded.
    pub fn into_authorized(self) -> Result<Authorized, FlashblocksError> {
        Ok(Authorized {
            msg: AuthorizedMsg::decode(&mut &self.msg[..])?,
            authorization: self.authorization,
            actor_sig: self.actor_sig,
        })
    }
}

/// A parsed [`FlashblocksP2PMsg`] whose [`Authorized`] body is still undecoded.
#[derive(Clone, Debug)]
pub enum FlashblocksP2PMsgParts<'a> {
    /// An authorized message, pending signature verification.
    Authorized(Box<AuthorizedParts<'a>>),
    /// Requests that the remote peer begin forwarding flashblocks to us.
    RequestFlashblocks,
    /// Accepts a previously sent [`Self::RequestFlashblocks`] request.
    AcceptFlashblocks,
    /// Rejects a previously sent [`Self::RequestFlashblocks`] request.
    RejectFlashblocks,
    /// Sent by a receiver to terminate an active flashblocks feed from a sender.
    CancelFlashblocks,
}

impl FlashblocksP2PMsg {
    pub fn encode(&self) -> BytesMut {
        let mut buf = BytesMut::new();
        match self {
            FlashblocksP2PMsg::Authorized(payload) => {
                buf.put_u8(0x00);
                payload.encode(&mut buf);
            }
            FlashblocksP2PMsg::RequestFlashblocks => buf.put_u8(0x01),
            FlashblocksP2PMsg::AcceptFlashblocks => buf.put_u8(0x02),
            FlashblocksP2PMsg::RejectFlashblocks => buf.put_u8(0x03),
            FlashblocksP2PMsg::CancelFlashblocks => buf.put_u8(0x04),
        }
        buf
    }

    /// Parses a wire frame, deferring the unbounded `Authorized` body decode until
    /// [`AuthorizedParts::verify`] has authenticated the sender. Use this for peer input.
    pub fn parse(buf: &[u8]) -> Result<FlashblocksP2PMsgParts<'_>, FlashblocksError> {
        if buf.is_empty() {
            return Err(FlashblocksError::InputTooShort);
        }
        let id = buf[0];
        let mut rest = &buf[1..];
        match id {
            0x00 => {
                let authorized = Authorized::parse(&mut rest)?;
                if !rest.is_empty() {
                    return Err(alloy_rlp::Error::Custom("trailing authorized frame data").into());
                }
                Ok(FlashblocksP2PMsgParts::Authorized(Box::new(authorized)))
            }
            0x01 => Ok(FlashblocksP2PMsgParts::RequestFlashblocks),
            0x02 => Ok(FlashblocksP2PMsgParts::AcceptFlashblocks),
            0x03 => Ok(FlashblocksP2PMsgParts::RejectFlashblocks),
            0x04 => Ok(FlashblocksP2PMsgParts::CancelFlashblocks),
            _ => Err(FlashblocksError::UnknownMessageType),
        }
    }

    /// Decodes a frame in full. Not for peer input — use [`Self::parse`], which authenticates
    /// before decoding the attacker-sized message body.
    pub fn decode(buf: &mut &[u8]) -> Result<Self, FlashblocksError> {
        if buf.is_empty() {
            return Err(FlashblocksError::InputTooShort);
        }
        let id = buf[0];
        buf.advance(1);
        match id {
            0x00 => {
                let payload = Authorized::decode(buf)?;
                Ok(FlashblocksP2PMsg::Authorized(payload))
            }
            0x01 => Ok(FlashblocksP2PMsg::RequestFlashblocks),
            0x02 => Ok(FlashblocksP2PMsg::AcceptFlashblocks),
            0x03 => Ok(FlashblocksP2PMsg::RejectFlashblocks),
            0x04 => Ok(FlashblocksP2PMsg::CancelFlashblocks),
            _ => Err(FlashblocksError::UnknownMessageType),
        }
    }
}

impl AsRef<FlashblocksPayloadV1> for AuthorizedMsg {
    fn as_ref(&self) -> &FlashblocksPayloadV1 {
        match self {
            Self::FlashblocksPayloadV1(p) => p,
            _ => panic!("not a FlashblocksPayloadV1 message"),
        }
    }
}

impl AsRef<StartPublish> for AuthorizedMsg {
    fn as_ref(&self) -> &StartPublish {
        match self {
            Self::StartPublish(req) => req,
            _ => panic!("not a StartPublish message"),
        }
    }
}

impl AsRef<StopPublish> for AuthorizedMsg {
    fn as_ref(&self) -> &StopPublish {
        match self {
            Self::StopPublish(res) => res,
            _ => panic!("not a StopPublish message"),
        }
    }
}

impl Encodable for StartPublish {
    fn encode(&self, _out: &mut dyn alloy_rlp::BufMut) {}

    fn length(&self) -> usize {
        0
    }
}

impl Decodable for StartPublish {
    fn decode(_buf: &mut &[u8]) -> Result<Self, alloy_rlp::Error> {
        Ok(StartPublish)
    }
}

impl Encodable for StopPublish {
    fn encode(&self, _out: &mut dyn alloy_rlp::BufMut) {}

    fn length(&self) -> usize {
        0
    }
}

impl Decodable for StopPublish {
    fn decode(_buf: &mut &[u8]) -> Result<Self, alloy_rlp::Error> {
        Ok(StopPublish)
    }
}

impl Encodable for AuthorizedMsg {
    fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
        match self {
            Self::FlashblocksPayloadV1(payload) => {
                Header {
                    list: true,
                    payload_length: 1 + payload.length(),
                }
                .encode(out);
                0u32.encode(out);
                payload.encode(out);
            }
            Self::StartPublish(start) => {
                Header {
                    list: true,
                    payload_length: 1 + start.length(),
                }
                .encode(out);
                1u32.encode(out);
                start.encode(out);
            }
            Self::StopPublish(stop) => {
                Header {
                    list: true,
                    payload_length: 1 + stop.length(),
                }
                .encode(out);
                2u32.encode(out);
                stop.encode(out);
            }
        };
    }

    fn length(&self) -> usize {
        let body_len = match self {
            Self::FlashblocksPayloadV1(payload) => 1 + payload.length(),
            Self::StartPublish(start) => 1 + start.length(),
            Self::StopPublish(stop) => 1 + stop.length(),
        };

        Header {
            list: true,
            payload_length: body_len,
        }
        .length()
            + body_len
    }
}

impl Decodable for AuthorizedMsg {
    fn decode(buf: &mut &[u8]) -> Result<Self, alloy_rlp::Error> {
        let hdr = Header::decode(buf)?;
        if !hdr.list {
            return Err(alloy_rlp::Error::Custom(
                "AuthorizedMsg must be an RLP list",
            ));
        }

        let mut body = &buf[..hdr.payload_length];
        let tag = u8::decode(&mut body)?;
        let value = match tag {
            0 => Self::FlashblocksPayloadV1(FlashblocksPayloadV1::decode(&mut body)?),
            1 => Self::StartPublish(StartPublish::decode(&mut body)?),
            2 => Self::StopPublish(StopPublish::decode(&mut body)?),
            _ => return Err(alloy_rlp::Error::Custom("unknown tag")),
        };
        if !body.is_empty() {
            return Err(alloy_rlp::Error::Custom("trailing authorized message data"));
        }

        *buf = &buf[hdr.payload_length..];
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        flashblocks::FlashblockMetadata,
        primitives::{
            ExecutionPayloadBaseV1, ExecutionPayloadFlashblockDeltaV1, FlashblocksPayloadV1,
        },
        test_fixtures::{decode_hex, sample_access_list_data},
    };

    use super::*;

    use alloy_primitives::{Address, B256, Bloom, U256};
    use alloy_rlp::{Decodable, Encodable, encode};
    use alloy_rpc_types_eth::Withdrawal;
    use bytes::{BufMut, BytesMut};

    fn key_pair(seed: u8) -> (SigningKey, VerifyingKey) {
        let bytes = [seed; 32];
        let sk = SigningKey::from_bytes(&bytes);
        let vk = sk.verifying_key();
        (sk, vk)
    }

    fn sample_authorization() -> (Authorization, VerifyingKey) {
        let (authorizer_sk, authorizer_vk) = key_pair(1);
        let (_, builder_vk) = key_pair(2);

        (
            Authorization::new(
                PayloadId::default(),
                1_700_000_001,
                &authorizer_sk,
                builder_vk,
            ),
            authorizer_vk,
        )
    }

    fn sample_diff() -> ExecutionPayloadFlashblockDeltaV1 {
        ExecutionPayloadFlashblockDeltaV1 {
            state_root: B256::from([0x11; 32]),
            receipts_root: B256::from([0x22; 32]),
            logs_bloom: Bloom::default(),
            gas_used: 21_000,
            block_hash: B256::from([0x33; 32]),
            transactions: vec![Bytes::from_static(b"\xDE\xAD\xBE\xEF")],
            withdrawals: vec![Withdrawal::default()],
            withdrawals_root: B256::from([0x44; 32]),
            access_list_data: Some(sample_access_list_data()),
        }
    }

    fn sample_base() -> ExecutionPayloadBaseV1 {
        ExecutionPayloadBaseV1 {
            parent_beacon_block_root: B256::from([0x55; 32]),
            parent_hash: B256::from([0x66; 32]),
            fee_recipient: Address::default(),
            prev_randao: B256::from([0x77; 32]),
            block_number: 1_234,
            gas_limit: 30_000_000,
            timestamp: 1_700_000_999,
            extra_data: Bytes::from_static(b"hi"),
            base_fee_per_gas: U256::from(1_000_000_000u64),
        }
    }

    fn sample_flashblocks_payload() -> FlashblocksPayloadV1 {
        FlashblocksPayloadV1 {
            payload_id: PayloadId::default(),
            index: 42,
            diff: sample_diff(),
            metadata: FlashblockMetadata::default(),
            base: Some(sample_base()),
        }
    }

    fn assert_p2p_msg_encoding_hex(msg: FlashblocksP2PMsg, expected_hex: &str) {
        let expected = decode_hex(expected_hex);
        let encoded = msg.encode();
        let encoded: &[u8] = encoded.as_ref();
        assert_eq!(encoded, expected.as_slice());

        let mut slice = expected.as_slice();
        let decoded = FlashblocksP2PMsg::decode(&mut slice).expect("decode pinned p2p message");
        assert!(slice.is_empty());
        assert_eq!(decoded, msg);
    }

    #[test]
    fn authorization_rlp_roundtrip_and_verify() {
        let (authorizer_sk, authorizer_vk) = key_pair(1);
        let (_, builder_vk) = key_pair(2);

        let auth = Authorization::new(
            PayloadId::default(),
            1_700_000_123,
            &authorizer_sk,
            builder_vk,
        );

        let encoded = encode(auth);
        assert_eq!(encoded.len(), auth.length(), "length impl correct");

        let mut slice = encoded.as_ref();
        let decoded = Authorization::decode(&mut slice).expect("decoding succeeds");
        assert!(slice.is_empty(), "decoder consumed all bytes");
        assert_eq!(decoded, auth, "round-trip preserves value");

        // Signature is valid
        decoded.verify(authorizer_vk).expect("signature verifies");
    }

    #[test]
    fn authorization_signature_tamper_is_detected() {
        let (authorizer_sk, authorizer_vk) = key_pair(1);
        let (_, builder_vk) = key_pair(2);

        let mut auth = Authorization::new(PayloadId::default(), 42, &authorizer_sk, builder_vk);

        let mut sig_bytes = auth.authorizer_sig.to_bytes();
        sig_bytes[0] ^= 1;
        auth.authorizer_sig = Signature::try_from(sig_bytes.as_ref()).unwrap();

        assert!(auth.verify(authorizer_vk).is_err());
    }

    #[test]
    fn authorized_rlp_roundtrip_and_verify() {
        let (builder_sk, _builder_vk) = key_pair(2);
        let (authorization, authorizer_vk) = sample_authorization();

        let payload = sample_flashblocks_payload();
        let msg = AuthorizedMsg::FlashblocksPayloadV1(payload);

        let authorized = Authorized::new(&builder_sk, authorization, msg);

        // Encode → decode
        let encoded = encode(&authorized);
        assert_eq!(encoded.len(), authorized.length());

        let mut slice = encoded.as_ref();
        let decoded = Authorized::decode(&mut slice).expect("decoding succeeds");
        assert!(slice.is_empty());
        assert_eq!(decoded, authorized);

        decoded
            .verify(authorizer_vk)
            .expect("composite verification succeeds");
    }

    #[test]
    fn authorized_builder_signature_tamper_is_detected() {
        let (builder_sk, _) = key_pair(2);
        let (authorization, authorizer_vk) = sample_authorization();
        let payload = sample_flashblocks_payload();
        let msg = AuthorizedMsg::FlashblocksPayloadV1(payload);

        let mut authorized = Authorized::new(&builder_sk, authorization, msg);

        let mut sig_bytes = authorized.actor_sig.to_bytes();
        sig_bytes[0] ^= 1;
        authorized.actor_sig = Signature::try_from(sig_bytes.as_ref()).unwrap();

        assert!(authorized.verify(authorizer_vk).is_err());
    }

    #[test]
    fn authorized_msg_variants_rlp_roundtrip() {
        let variants = [
            AuthorizedMsg::FlashblocksPayloadV1(sample_flashblocks_payload()),
            AuthorizedMsg::StartPublish(StartPublish),
            AuthorizedMsg::StopPublish(StopPublish),
        ];

        for msg in variants {
            let encoded = encode(&msg);
            assert_eq!(encoded.len(), msg.length());

            let mut slice = encoded.as_ref();
            let decoded = AuthorizedMsg::decode(&mut slice).expect("decodes");
            assert!(slice.is_empty());
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn p2p_msg_roundtrip() {
        let (builder_sk, _) = key_pair(2);
        let (authorization, _authorizer_vk) = sample_authorization();
        let payload = sample_flashblocks_payload();
        let msg = AuthorizedMsg::FlashblocksPayloadV1(payload);

        let authorized = Authorized::new(&builder_sk, authorization, msg);
        let p2p = FlashblocksP2PMsg::Authorized(authorized.clone());

        let encoded = p2p.encode();

        let mut view: &[u8] = &encoded;
        let decoded = FlashblocksP2PMsg::decode(&mut view).expect("decoding succeeds");
        assert!(view.is_empty(), "all bytes consumed");

        match decoded {
            FlashblocksP2PMsg::Authorized(inner) => assert_eq!(inner, authorized),
            _ => panic!("decoded wrong message variant"),
        }
    }

    #[test]
    fn p2p_control_msg_roundtrip() {
        let variants = [
            FlashblocksP2PMsg::RequestFlashblocks,
            FlashblocksP2PMsg::AcceptFlashblocks,
            FlashblocksP2PMsg::RejectFlashblocks,
            FlashblocksP2PMsg::CancelFlashblocks,
        ];

        for msg in variants {
            let encoded = msg.encode();
            let mut view: &[u8] = &encoded;
            let decoded = FlashblocksP2PMsg::decode(&mut view).expect("decoding succeeds");
            assert!(view.is_empty(), "all bytes consumed");
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn p2p_msg_encoding_regression() {
        let (builder_sk, _) = key_pair(2);
        let (authorization, _) = sample_authorization();

        let variants = vec![
            (
                FlashblocksP2PMsg::Authorized(Authorized::new(
                    &builder_sk,
                    authorization,
                    AuthorizedMsg::FlashblocksPayloadV1(sample_flashblocks_payload()),
                )),
                format!(
                    "{}{}{}",
                    "00f90368f902b080f902ac8800000000000000002af90201a01111111111111111111111111111111111111111111111111111111111111111a02222222222222222222222222222222222222222222222222222222222222222b90100",
                    "00".repeat(256),
                    "825208a03333333333333333333333333333333333333333333333333333333333333333c584deadbeefd9d8808094000000000000000000000000000000000000000080a04444444444444444444444444444444444444444444444444444444444444444f855f3f0ef940000000000000000000000000000000000000042c6c502c3c20103c104c6c503830f4240c3c2042ac5c40282cafe8005a036056e5d8e724530c6aa1548d2d40a02e385a6f874f7c94946d0899c32ab6b788e7b2266656573223a22307830227df88da05555555555555555555555555555555555555555555555555555555555555555a06666666666666666666666666666666666666666666666666666666666666666940000000000000000000000000000000000000000a077777777777777777777777777777777777777777777777777777777777777778204d28401c9c380846553f4e7826869843b9aca00f871880000000000000000846553f101a08139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394b840c9fb8b6311ebc286ef1976fe3149a1086a4349b531843241653cbd5cfefd0c3bd629a987b20d422cd4a58159cce1570b9b85209b9b8b43ec517109dfae27470db840d4a3306d8f030309df67af5a5bcf9128f8c8c0fd2fedf72b19d5f1ff067b878c5f7c432c92fa234d58aef6441508450738f2f0e1497abee89e7002722404c500",
                ),
            ),
            (
                FlashblocksP2PMsg::Authorized(Authorized::new(
                    &builder_sk,
                    authorization,
                    AuthorizedMsg::StartPublish(StartPublish),
                )),
                "00f8b7c101f871880000000000000000846553f101a08139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394b840c9fb8b6311ebc286ef1976fe3149a1086a4349b531843241653cbd5cfefd0c3bd629a987b20d422cd4a58159cce1570b9b85209b9b8b43ec517109dfae27470db8400c121d65aa6696f6e6d2cd9a05e148f5e01b5d1d93f896357a209998d815b302dcf74ac52263f9760616d2ad5386d950189be9663cf6709accff6d23622f630f".to_string(),
            ),
            (
                FlashblocksP2PMsg::Authorized(Authorized::new(
                    &builder_sk,
                    authorization,
                    AuthorizedMsg::StopPublish(StopPublish),
                )),
                "00f8b7c102f871880000000000000000846553f101a08139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394b840c9fb8b6311ebc286ef1976fe3149a1086a4349b531843241653cbd5cfefd0c3bd629a987b20d422cd4a58159cce1570b9b85209b9b8b43ec517109dfae27470db840bf08c0a53bffe047ca4449c97bef1cf9dfc8f284cac35aeee1cd9ca9d4e80a755a5f95f59b7873c5ccea48392e439185cbee748fd765625c5d6a47216f30af03".to_string(),
            ),
            (FlashblocksP2PMsg::RequestFlashblocks, "01".to_string()),
            (FlashblocksP2PMsg::AcceptFlashblocks, "02".to_string()),
            (FlashblocksP2PMsg::RejectFlashblocks, "03".to_string()),
            (FlashblocksP2PMsg::CancelFlashblocks, "04".to_string()),
        ];

        for (msg, expected_hex) in variants {
            assert_p2p_msg_encoding_hex(msg, &expected_hex);
        }
    }

    #[test]
    fn p2p_msg_unknown_type_errors() {
        let mut buf = BytesMut::new();
        buf.put_u8(0xFF); // unknown discriminator

        let mut slice: &[u8] = &buf;
        let err =
            FlashblocksP2PMsg::decode(&mut slice).expect_err("should fail on unknown message type");
        assert_eq!(err, FlashblocksError::UnknownMessageType);
    }

    fn authorized_frame(builder_sk: &SigningKey, msg: AuthorizedMsg) -> (BytesMut, VerifyingKey) {
        let (authorizer_sk, authorizer_vk) = key_pair(1);
        let authorization = Authorization::new(
            PayloadId::default(),
            1_700_000_001,
            &authorizer_sk,
            builder_sk.verifying_key(),
        );

        let authorized = Authorized::new(builder_sk, authorization, msg);
        (
            FlashblocksP2PMsg::Authorized(authorized).encode(),
            authorizer_vk,
        )
    }

    fn parse_authorized(buf: &[u8]) -> AuthorizedParts<'_> {
        match FlashblocksP2PMsg::parse(buf).expect("parse succeeds") {
            FlashblocksP2PMsgParts::Authorized(parts) => *parts,
            other => panic!("expected Authorized, got {other:?}"),
        }
    }

    #[test]
    fn parse_then_decode_matches_eager_decode() {
        let (builder_sk, _) = key_pair(2);
        let (frame, authorizer_vk) =
            authorized_frame(&builder_sk, sample_flashblocks_payload().into());

        let parts = parse_authorized(&frame);
        parts.verify(authorizer_vk).expect("signatures verify");
        let authorized = parts.into_authorized().expect("body decodes");

        let mut slice: &[u8] = &frame;
        let expected = match FlashblocksP2PMsg::decode(&mut slice).expect("decoding succeeds") {
            FlashblocksP2PMsg::Authorized(authorized) => authorized,
            other => panic!("expected Authorized, got {other:?}"),
        };
        assert_eq!(authorized, expected);
    }

    #[test]
    fn parse_rejects_tampered_msg_body() {
        let (builder_sk, _) = key_pair(2);
        let (frame, authorizer_vk) =
            authorized_frame(&builder_sk, sample_flashblocks_payload().into());

        // Flip a bit inside the sole sample transaction, leaving the frame structurally valid.
        let mut tampered = frame.to_vec();
        let tx = tampered
            .windows(4)
            .position(|w| w == [0xDE, 0xAD, 0xBE, 0xEF])
            .expect("sample transaction present");
        tampered[tx] ^= 0x01;

        let parts = parse_authorized(&tampered);
        assert_eq!(
            parts.verify(authorizer_vk),
            Err(FlashblocksError::InvalidBuilderSig),
        );
    }

    #[test]
    fn parse_rejects_unauthorized_builder_before_decoding_body() {
        // A well-formed frame whose transaction list is far larger than any real flashblock.
        let mut payload = sample_flashblocks_payload();
        payload.diff.transactions = vec![Bytes::new(); 100_000];

        let (unauthorized_sk, _) = key_pair(9);
        let (frame, _) = authorized_frame(&unauthorized_sk, payload.into());
        let (_, authorizer_vk) = key_pair(3);

        let parts = parse_authorized(&frame);
        assert_eq!(
            parts.verify(authorizer_vk),
            Err(FlashblocksError::InvalidAuthorizerSig),
        );

        // The frame itself is valid, so only the failed verification stopped the body decode.
        parts.into_authorized().expect("body would have decoded");
    }
}

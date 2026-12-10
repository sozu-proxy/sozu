//! # Message module
//!
//! This module provides the structure and implemetation to serialize and
//! deserialize messages coming from pulsar.

use prost::Message;
use serde::{Deserialize, Serialize};
use sozu_command_lib::proto::command::Request;

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to decode message from pulsar, {0}")]
    Decode(prost::DecodeError),
}

// -----------------------------------------------------------------------------
// RequestMessage

/// RequestMessage is a wrapper around a [`Request`].
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct RequestMessage {
    pub inner: Request,
}

impl From<Request> for RequestMessage {
    #[tracing::instrument]
    fn from(inner: Request) -> Self {
        Self { inner }
    }
}

impl RequestMessage {
    /// Decode a message payload as it arrives off the topic.
    ///
    /// This used to be an implementation of `pulsar::DeserializeMessage`, which
    /// the client called through `Message::deserialize`. `magnetar` has no such
    /// trait: it hands the application `IncomingMessage::payload` already
    /// decompressed and decrypted, so the decode is called directly from the
    /// consume loop instead. The wire format is unchanged — a bare protobuf
    /// `Request`.
    #[tracing::instrument(skip_all)]
    pub fn decode_payload(payload: &[u8]) -> Result<Self, Error> {
        Request::decode(payload)
            .map_err(Error::Decode)
            .map(RequestMessage::from)
    }
}

#[cfg(test)]
mod tests {
    use sozu_command_lib::proto::command::{request::RequestType, Request};

    use super::*;

    #[test]
    fn a_protobuf_request_round_trips_through_decode_payload() {
        let request = Request {
            request_type: Some(RequestType::SaveState("/tmp/state.json".to_string())),
        };

        let payload = request.encode_to_vec();

        assert_eq!(
            RequestMessage::decode_payload(&payload).expect("a protobuf Request to decode"),
            RequestMessage::from(request),
        );
    }

    #[test]
    fn a_payload_that_is_not_a_request_is_an_error() {
        // A protobuf field header for field 1 declaring a length longer than
        // the bytes that follow: not decodable as a `Request`.
        let not_a_request: &[u8] = &[0x0a, 0x7f, 0x00];

        assert!(matches!(
            RequestMessage::decode_payload(not_a_request),
            Err(Error::Decode(_))
        ));
    }
}

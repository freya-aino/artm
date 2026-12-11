//! Serialization.
//!
//! postcard is the default because the hot payload is small-integer-heavy cell
//! deltas at up to 60 Hz: varint encoding and no field names make it the smallest
//! of the candidates on exactly that shape. See ADR-0004.
//!
//! The price is that postcard is not self-describing, which has two consequences
//! the rest of the protocol is built around: unknown enum variants cannot be
//! skipped (so every addition is feature-gated, see [`crate::msg::Features`]), and
//! a hex dump is unreadable (so the JSON codec exists, negotiated per frame).

use artm_core::{Error, Result};
use serde::{Serialize, de::DeserializeOwned};

pub use crate::frame::Codec;

/// Encode and decode message payloads.
pub trait MessageCodec: std::fmt::Debug {
    fn id(&self) -> Codec;
    fn encode<T: Serialize>(&self, value: &T, out: &mut Vec<u8>) -> Result<()>;
    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PostcardCodec;

impl MessageCodec for PostcardCodec {
    fn id(&self) -> Codec {
        Codec::Postcard
    }

    fn encode<T: Serialize>(&self, value: &T, out: &mut Vec<u8>) -> Result<()> {
        let bytes = postcard::to_allocvec(value)
            .map_err(|e| Error::protocol(format!("postcard encode: {e}")))?;
        out.extend_from_slice(&bytes);
        Ok(())
    }

    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T> {
        postcard::from_bytes(bytes).map_err(|e| Error::protocol(format!("postcard decode: {e}")))
    }
}

/// A readable codec for debugging, selected with `ARTM_WIRE=json`.
#[cfg(feature = "json")]
#[derive(Debug, Clone, Copy, Default)]
pub struct JsonCodec;

#[cfg(feature = "json")]
impl MessageCodec for JsonCodec {
    fn id(&self) -> Codec {
        Codec::Json
    }

    fn encode<T: Serialize>(&self, value: &T, out: &mut Vec<u8>) -> Result<()> {
        serde_json::to_writer(out, value).map_err(|e| Error::protocol(format!("json encode: {e}")))
    }

    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T> {
        serde_json::from_slice(bytes).map_err(|e| Error::protocol(format!("json decode: {e}")))
    }
}

/// A codec chosen at runtime.
#[derive(Debug, Clone, Copy)]
pub enum AnyCodec {
    Postcard(PostcardCodec),
    #[cfg(feature = "json")]
    Json(JsonCodec),
}

impl Default for AnyCodec {
    fn default() -> Self {
        Self::Postcard(PostcardCodec)
    }
}

impl AnyCodec {
    /// Pick a codec by wire id, or `None` if this build does not support it.
    #[must_use]
    pub fn for_id(id: Codec) -> Option<Self> {
        match id {
            Codec::Postcard => Some(Self::Postcard(PostcardCodec)),
            #[cfg(feature = "json")]
            Codec::Json => Some(Self::Json(JsonCodec)),
            #[cfg(not(feature = "json"))]
            Codec::Json => None,
        }
    }

    /// Read `ARTM_WIRE`, falling back to postcard.
    ///
    /// An unrecognised value is ignored rather than fatal: a typo in a debugging
    /// environment variable should not stop you attaching.
    #[must_use]
    pub fn from_env() -> Self {
        match std::env::var("ARTM_WIRE").ok().as_deref() {
            #[cfg(feature = "json")]
            Some("json") => Self::Json(JsonCodec),
            _ => Self::Postcard(PostcardCodec),
        }
    }
}

impl MessageCodec for AnyCodec {
    fn id(&self) -> Codec {
        match self {
            Self::Postcard(c) => c.id(),
            #[cfg(feature = "json")]
            Self::Json(c) => c.id(),
        }
    }

    fn encode<T: Serialize>(&self, value: &T, out: &mut Vec<u8>) -> Result<()> {
        match self {
            Self::Postcard(c) => c.encode(value, out),
            #[cfg(feature = "json")]
            Self::Json(c) => c.encode(value, out),
        }
    }

    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T> {
        match self {
            Self::Postcard(c) => c.decode(bytes),
            #[cfg(feature = "json")]
            Self::Json(c) => c.decode(bytes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
    struct Sample {
        a: u64,
        b: String,
        c: Vec<u16>,
    }

    fn sample() -> Sample {
        Sample { a: 7, b: "hi".into(), c: vec![1, 2, 300] }
    }

    #[test]
    fn postcard_roundtrips() {
        let c = PostcardCodec;
        let mut buf = Vec::new();
        c.encode(&sample(), &mut buf).unwrap();
        assert_eq!(c.decode::<Sample>(&buf).unwrap(), sample());
    }

    #[cfg(feature = "json")]
    #[test]
    fn json_roundtrips_and_is_human_readable() {
        let c = JsonCodec;
        let mut buf = Vec::new();
        c.encode(&sample(), &mut buf).unwrap();
        let text = String::from_utf8(buf.clone()).unwrap();
        assert!(text.contains("\"b\":\"hi\""), "json should be readable: {text}");
        assert_eq!(c.decode::<Sample>(&buf).unwrap(), sample());
    }

    /// The reason postcard is the default rather than a self-describing format.
    #[cfg(feature = "json")]
    #[test]
    fn postcard_is_substantially_smaller_than_json() {
        let v = sample();
        let mut p = Vec::new();
        PostcardCodec.encode(&v, &mut p).unwrap();
        let mut j = Vec::new();
        JsonCodec.encode(&v, &mut j).unwrap();
        assert!(p.len() * 2 < j.len(), "postcard {} vs json {}", p.len(), j.len());
    }

    #[test]
    fn garbage_decodes_to_an_error_not_a_panic() {
        assert!(PostcardCodec.decode::<Sample>(&[0xff, 0xff, 0xff]).is_err());
        assert!(PostcardCodec.decode::<Sample>(&[]).is_err());
    }

    #[test]
    fn any_codec_dispatches_by_id() {
        let c = AnyCodec::for_id(Codec::Postcard).unwrap();
        assert_eq!(c.id(), Codec::Postcard);
        let mut buf = Vec::new();
        c.encode(&sample(), &mut buf).unwrap();
        assert_eq!(c.decode::<Sample>(&buf).unwrap(), sample());
    }

    #[cfg(feature = "json")]
    #[test]
    fn a_frame_encoded_with_one_codec_reads_back_with_the_same_one() {
        for id in [Codec::Postcard, Codec::Json] {
            let c = AnyCodec::for_id(id).unwrap();
            let mut buf = Vec::new();
            c.encode(&sample(), &mut buf).unwrap();
            assert_eq!(c.decode::<Sample>(&buf).unwrap(), sample(), "{id:?}");
        }
    }
}

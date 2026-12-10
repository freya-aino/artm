//! Wire-format stability.
//!
//! These tests exist because postcard is not self-describing. Reordering a struct
//! field or inserting an enum variant changes the bytes while the code still
//! compiles and every unit test still passes — and an older peer would then
//! silently mis-decode rather than fail. Pinning the exact bytes makes that a CI
//! failure instead of a field report.
//!
//! When one of these fails, the question is never "update the hex?" but "is this
//! change additive?". If it is not, bump `PROTO_MAJOR`. If it is, gate the new
//! message behind a `Features` bit and add a case here rather than editing one.

use artm_core::{Key, PaneId, Size};
use artm_proto::{ClientCaps, ClientMsg, Codec, DaemonMsg, Features, MessageCodec, PostcardCodec};
use artm_proto::msg::{MAGIC, PROTO_MAJOR, PROTO_MINOR};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn encode<T: serde::Serialize>(v: &T) -> Vec<u8> {
    let mut out = Vec::new();
    PostcardCodec.encode(v, &mut out).expect("encode");
    out
}

/// Assert the exact bytes, and that they decode back to the same value.
fn pin<T>(value: &T, expected: &str)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let bytes = encode(value);
    assert_eq!(
        hex(&bytes),
        expected,
        "\nwire format changed for {value:?}\n\
         If this change is additive, gate it behind a Features bit and add a new \
         case instead of editing this one. If it is not additive, bump PROTO_MAJOR."
    );
    let back: T = PostcardCodec.decode(&bytes).expect("decode");
    assert_eq!(&back, value, "value did not survive a roundtrip");
}

#[test]
fn hello_is_pinned() {
    pin(
        &ClientMsg::Hello {
            magic: MAGIC,
            proto_major: PROTO_MAJOR,
            proto_minor: PROTO_MINOR,
            codec: Codec::Postcard,
            client_version: "0.0.1".to_owned(),
            features: Features::TRUECOLOR,
        },
        "004152544d00010005302e302e3101",
    );
}

#[test]
fn list_sessions_is_a_single_tag_byte() {
    // A bare variant must stay one byte: this is the cheapest possible message and
    // the clearest signal that variant ordering has shifted.
    pin(&ClientMsg::ListSessions, "02");
}

#[test]
fn input_is_pinned() {
    pin(
        &ClientMsg::Input { pane: PaneId::from_parts(3, 1), bytes: b"hi".to_vec() },
        "088480808010026869",
    );
}

#[test]
fn attach_is_pinned() {
    pin(
        &ClientMsg::Attach {
            session: None,
            caps: ClientCaps {
                size: Size::new(80, 24),
                truecolor: true,
                sync_output: true,
                kitty_kbd: false,
                mouse: true,
            },
            passthrough: false,
        },
        "040050180101000100",
    );
}

#[test]
fn pong_is_pinned() {
    pin(&DaemonMsg::Pong { token: 7 }, "0207");
}

#[test]
fn pane_exit_is_pinned() {
    pin(
        &DaemonMsg::PaneExit { pane: PaneId::from_parts(0, 1), code: Some(3), signal: None },
        "0b8180808010010600",
    );
}

/// The two low-numbered variants both peers must agree on before anything else
/// can be interpreted.
#[test]
fn handshake_variants_keep_their_tags() {
    assert_eq!(encode(&ClientMsg::Ping { token: 0 })[0], 1, "Ping must stay tag 1");
    assert_eq!(
        encode(&DaemonMsg::HelloErr { reason: artm_proto::HelloError::BadMagic })[0],
        1,
        "HelloErr must stay tag 1"
    );
}

/// Documents the limitation the feature-gating rule exists to work around.
#[test]
fn an_unknown_variant_tag_is_an_error_rather_than_being_skipped() {
    // Tag 250 is not a ClientMsg variant.
    let result: Result<ClientMsg, _> = PostcardCodec.decode(&[250, 0, 0, 0]);
    assert!(
        result.is_err(),
        "postcard cannot skip unknown variants, which is exactly why every \
         additive message must be gated behind a negotiated Features bit"
    );
}

#[test]
fn feature_bits_keep_their_values() {
    // Feature bits are the compatibility mechanism, so their numeric values are
    // part of the wire contract and may never be renumbered.
    assert_eq!(Features::TRUECOLOR.bits(), 1);
    assert_eq!(Features::MOUSE_SGR.bits(), 2);
    assert_eq!(Features::KITTY_KBD.bits(), 4);
    assert_eq!(Features::SYNC_OUTPUT.bits(), 8);
    assert_eq!(Features::EVENTS.bits(), 16);
    assert_eq!(Features::PASSTHROUGH.bits(), 32);
    assert_eq!(Features::SCROLLBACK.bits(), 64);
    assert_eq!(Features::JSON_CODEC.bits(), 128);
}

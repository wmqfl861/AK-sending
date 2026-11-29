//! Legacy v1 wire compatibility samples (RUSTSEC-2026-0620) through the
//! PRODUCTION verification branch of `ak_signal::codec`.
//!
//! The unit tests in `src/codec.rs` run in a test build, where
//! `codec::verify_hello` uses a plain dalek check instead of
//! `DeviceKeyPair::verify`. An integration test links the library without
//! `cfg(test)`, so `verify_hello` here is exactly what a legacy server
//! runs. The sample is the one frozen on 2026-11-30 from the OLD dependency
//! set (ed25519-dalek 2.2.0): a Hello signed by the public RFC 8032 §7.1
//! TEST 1 key for a fixed name and timestamp.
#![cfg(feature = "legacy-plaintext-signal")]

use std::io::Write;

use ak_identity::DeviceKeyPair;
use ak_signal::codec::{self, CtrlFrame, CtrlMessage, DecodeError, VERSION};

/// RFC 8032 §7.1 TEST 1 secret key.
const RFC8032_TEST_1_SEED: &str =
    "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const TIMESTAMP_MS: u64 = 1_700_000_000_000;
const NAME: &str = "alpha";

const TEST_1_PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const TEST_1_FINGERPRINT: &str = "6c31041268f471609c79f5f2dbcc38e4a4ab2f4d416109a4e09fcf50fd0f0062";
const HELLO_SIGNING_BYTES: &str =
    "414b48454c4c4f310001d75a980182b10ab7d54bfed3c964073a0ee172f3daa6\
                                  2325af021a68f707511a616c7068610000018bcfe56800";
const HELLO_SIGNATURE: &str = "58db190594950592a17d1636a5fb6b56ba78c5d8494d54aba91aea7ee7cf3613\
                              a404f322def6b9d8c2ce935b7104651da9718dd772fee9603a9569b3f5d3bf0d";
const HELLO_FRAME: &str = "010100710001d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af02\
                          1a68f707511a0005616c7068610000018bcfe5680058db190594950592a17d16\
                          36a5fb6b56ba78c5d8494d54aba91aea7ee7cf3613a404f322def6b9d8c2ce93\
                          5b7104651da9718dd772fee9603a9569b3f5d3bf0d";

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).expect("hex digit"))
        .collect()
}

fn bytes<const N: usize>(text: &str) -> [u8; N] {
    unhex(text).try_into().expect("hex length")
}

/// The TEST 1 key, loaded the way a device loads its key: from a 32-byte
/// seed file.
fn device() -> DeviceKeyPair {
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file()
        .write_all(&bytes::<32>(RFC8032_TEST_1_SEED))
        .unwrap();
    DeviceKeyPair::load_existing(file.path()).unwrap()
}

/// The frozen Hello, field by field.
fn frozen_hello() -> CtrlMessage {
    CtrlMessage::Hello {
        version: 1,
        device_id: bytes::<32>(TEST_1_PUBLIC),
        name: NAME.to_string(),
        timestamp_unix_ms: TIMESTAMP_MS,
        signature: bytes::<64>(HELLO_SIGNATURE),
    }
}

#[test]
fn production_verify_hello_accepts_the_frozen_hello() {
    // The key and the signed bytes are the frozen ones.
    let device = device();
    assert_eq!(device.public_key(), bytes::<32>(TEST_1_PUBLIC));
    let signing_bytes = codec::hello_signing_bytes(1, &device.public_key(), NAME, TIMESTAMP_MS);
    assert_eq!(signing_bytes, unhex(HELLO_SIGNING_BYTES));

    // The production constructor and encoder reproduce the frozen frame.
    let hello = codec::signed_hello(&device, NAME, TIMESTAMP_MS);
    assert_eq!(hello, frozen_hello());
    let mut frame_bytes = Vec::new();
    CtrlFrame {
        version: VERSION,
        message: hello,
    }
    .encode(&mut frame_bytes);
    assert_eq!(frame_bytes, unhex(HELLO_FRAME));

    // The frozen frame, read and verified by the production branch.
    let frozen = unhex(HELLO_FRAME);
    let decoded = CtrlFrame::decode(&frozen).unwrap();
    assert_eq!(
        decoded,
        CtrlFrame {
            version: VERSION,
            message: frozen_hello()
        }
    );
    let fingerprint = codec::verify_hello(&decoded.message, TIMESTAMP_MS).unwrap();
    assert_eq!(fingerprint.to_hex(), TEST_1_FINGERPRINT);
    assert_eq!(
        fingerprint,
        ak_identity::Fingerprint::from_public_key(&bytes::<32>(TEST_1_PUBLIC))
    );
}

#[test]
fn production_verify_hello_rejects_every_changed_field() {
    let public = bytes::<32>(TEST_1_PUBLIC);
    let signature = bytes::<64>(HELLO_SIGNATURE);
    let base = frozen_hello();

    let mut other_device = public;
    other_device[0] ^= 0x01;
    let mut signature_r = signature;
    signature_r[0] ^= 0x01;
    let mut signature_s = signature;
    signature_s[63] ^= 0x01;
    let hello = |version: u16,
                 device_id: [u8; 32],
                 name: &str,
                 timestamp_unix_ms: u64,
                 signature: [u8; 64]| {
        CtrlMessage::Hello {
            version,
            device_id,
            name: name.to_string(),
            timestamp_unix_ms,
            signature,
        }
    };
    let changed = [
        ("version", hello(2, public, NAME, TIMESTAMP_MS, signature)),
        (
            "device id",
            hello(1, other_device, NAME, TIMESTAMP_MS, signature),
        ),
        ("name", hello(1, public, "alphb", TIMESTAMP_MS, signature)),
        (
            "timestamp",
            hello(1, public, NAME, TIMESTAMP_MS ^ 1, signature),
        ),
        (
            "signature (R)",
            hello(1, public, NAME, TIMESTAMP_MS, signature_r),
        ),
        (
            "signature (S)",
            hello(1, public, NAME, TIMESTAMP_MS, signature_s),
        ),
    ];
    for (field, message) in changed {
        // Still a well-formed frame ...
        let mut frame_bytes = Vec::new();
        CtrlFrame {
            version: VERSION,
            message: message.clone(),
        }
        .encode(&mut frame_bytes);
        assert_eq!(CtrlFrame::decode(&frame_bytes).unwrap().message, message);
        // ... that the production branch refuses, with the existing error.
        let reason = if field == "version" {
            "hello version"
        } else {
            "hello signature"
        };
        assert!(
            matches!(
                codec::verify_hello(&message, TIMESTAMP_MS),
                Err(DecodeError::Malformed(found)) if found == reason
            ),
            "{field}"
        );
    }

    // A stale but correctly signed frame: the freshness window, unchanged.
    assert!(matches!(
        codec::verify_hello(&base, TIMESTAMP_MS + codec::HELLO_MAX_AGE_MS + 1),
        Err(DecodeError::Freshness { .. })
    ));
}

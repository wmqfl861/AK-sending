//! Frozen compatibility samples for the Ed25519 dependency boundary
//! (RUSTSEC-2026-0620: ed25519-dalek 2.2.0 -> 3.0.0 and
//! curve25519-dalek 4.1.3 -> 5.1.0).
//!
//! Test-only. Nothing here is a real key: the keys are the public RFC 8032
//! §7.1 test vectors, the invite code is a synthetic `00 01 .. 13`, and the
//! other ids are fixed byte patterns.
//!
//! Two kinds of value live here:
//!
//! * **RFC 8032 §7.1 TEST 1/2/3** (seed, public key, signature): the
//!   external reference. An implementation that reproduces these is right,
//!   whatever its version.
//! * **Frozen bytes**: what the OLD dependency set (ed25519-dalek 2.2.0)
//!   produced for the same public inputs on 2026-11-30, on the commit
//!   before the upgrade. Signatures are deterministic and key derivation,
//!   the BLAKE3 formulas and the DER layout are fixed, so every later
//!   dependency set has to (1) produce the same bytes and (2) accept the
//!   frozen bytes unchanged. (1) and (2) together are "old signs, new
//!   verifies" and "new signs, old verifies".
//!
//! The tests that use these samples live next to the code they check:
//! `tests` and `tls::tests` in `lib.rs`, `pairing_txn::tests`, and in
//! ak-signal next to each signature domain and frame.

use crate::invite::InviteCode;
use crate::pairing_txn::PairTranscript;

/// Decode lowercase hex into bytes (panics on a malformed literal, which
/// can only be a mistake in this file).
pub(crate) fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "odd hex length");
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).expect("hex digit"))
        .collect()
}

/// Decode lowercase hex into a fixed-size array.
pub(crate) fn unhex_array<const N: usize>(text: &str) -> [u8; N] {
    unhex(text).try_into().expect("hex length")
}

/// One RFC 8032 §7.1 Ed25519 test vector.
pub(crate) struct RfcVector {
    pub(crate) name: &'static str,
    pub(crate) seed: [u8; 32],
    pub(crate) message: &'static [u8],
    pub(crate) public: [u8; 32],
    pub(crate) signature: [u8; 64],
}

// RFC 8032 §7.1, "SECRET KEY" of TEST 1/2/3.
const RFC8032_TEST_1_SEED: &str =
    "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const RFC8032_TEST_2_SEED: &str =
    "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb";
const RFC8032_TEST_3_SEED: &str =
    "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7";

// RFC 8032 §7.1 TEST 1/2/3: public key ("PUBLIC KEY") and full signature
// ("SIGNATURE") of the empty message, of `72`, and of `af82`.
pub(crate) const RFC8032_TEST_1_PUBLIC: &str =
    "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
pub(crate) const RFC8032_TEST_1_SIGNATURE: &str = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
                                                  5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";
pub(crate) const RFC8032_TEST_2_PUBLIC: &str =
    "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
pub(crate) const RFC8032_TEST_2_SIGNATURE: &str = "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
                                                  085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00";
pub(crate) const RFC8032_TEST_3_PUBLIC: &str =
    "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025";
pub(crate) const RFC8032_TEST_3_SIGNATURE: &str = "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac\
                                                  18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a";

/// The three RFC 8032 §7.1 vectors, in the RFC's order.
pub(crate) fn rfc_vectors() -> [RfcVector; 3] {
    [
        RfcVector {
            name: "RFC 8032 §7.1 TEST 1",
            seed: unhex_array(RFC8032_TEST_1_SEED),
            message: b"",
            public: unhex_array(RFC8032_TEST_1_PUBLIC),
            signature: unhex_array(RFC8032_TEST_1_SIGNATURE),
        },
        RfcVector {
            name: "RFC 8032 §7.1 TEST 2",
            seed: unhex_array(RFC8032_TEST_2_SEED),
            message: &[0x72],
            public: unhex_array(RFC8032_TEST_2_PUBLIC),
            signature: unhex_array(RFC8032_TEST_2_SIGNATURE),
        },
        RfcVector {
            name: "RFC 8032 §7.1 TEST 3",
            seed: unhex_array(RFC8032_TEST_3_SEED),
            message: &[0xaf, 0x82],
            public: unhex_array(RFC8032_TEST_3_PUBLIC),
            signature: unhex_array(RFC8032_TEST_3_SIGNATURE),
        },
    ]
}

// Frozen: BLAKE3 fingerprints (64 hex characters) of the three RFC public
// keys, as `Fingerprint::from_public_key` computes them. TEST 1's is also
// the value the upgrade plan computed independently.
pub(crate) const T1_FINGERPRINT: &str =
    "6c31041268f471609c79f5f2dbcc38e4a4ab2f4d416109a4e09fcf50fd0f0062";
pub(crate) const T2_FINGERPRINT: &str =
    "1027e035b26b605dc6d4b78d07dc29660fcc3498b598a2e57c4e6b1b673a1e95";
pub(crate) const T3_FINGERPRINT: &str =
    "84606c25c8a5a750079bda4a657cac3bef933197bcd2808879d0dab988621406";

/// First eight hex characters of the TEST 1 fingerprint (`short_id`), and
/// its display pairing code (`crate::pairing_code`).
pub(crate) const T1_SHORT_ID: &str = "6c310412";
pub(crate) const T1_PAIRING_CODE: &str = "255-421";

// Strict verification: fixed negative vectors for the two refusal categories
// that a flipped bit of a regular signature does not reach (the end review
// of 2026-11-30, item 2). Public inputs: RFC 8032 §7.1 TEST 1, the empty
// message.
//
// A small-order signature point R - the identity, and one point of order 2,
// 4 and 8 each - paired with S = h*a (mod L), where a is TEST 1's secret
// scalar (RFC 8032 §5.1.5) and h is SHA-512(R || A || M) reduced modulo L.
// With the identity as R the ordinary verification equation
// [S]B = R + [h]A holds: a verifier that does not look at the order of R
// accepts that signature. The points of order 2, 4 and 8 were not picked by
// the y of R: the generator tried candidate points P whose encoding has y
// in the first byte, from 2 to 255, and zero in the other 31 bytes (0 and 1
// decode too; it did not start there), skipped the ones that do not decode,
// and took [L]P of the first P whose image has exactly that order ([L]
// kills the prime-order part). The S values were computed once by that
// temporary generator, which ran with the old dalek versions, and are
// frozen here; with the old and the new dalek versions dalek's ordinary
// `verify` accepts the identity one, which shows the arithmetic is right.
// Each row: the order, R, S.
pub(crate) const SMALL_ORDER_R: [(&str, &str, &str); 4] = [
    (
        "the identity",
        "0100000000000000000000000000000000000000000000000000000000000000",
        "756cf9b1d6f0d7a979b9d2af3dc2bc1294ec7cb6daa20eaff534c024fc57920f",
    ),
    (
        "order 2",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "64073e4cf0b8e3145d567bd39bf5353929d142dae5caa79e632d41fa2a61eb07",
    ),
    (
        "order 4",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "512501f3678fc6f0991904defc5c53868a7f122ef5525834ba9553618ee0bc04",
    ),
    (
        "order 8",
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a",
        "ffc26f32fcc9a23110f393c5676396a58e5f1fd817f4f4c179a523e7b466ed07",
    ),
];

/// The group order L of edwards25519, little-endian
/// (2^252 + 27742317777372353535851937790883648493): a scalar S is
/// canonical only when it is below it.
pub(crate) const GROUP_ORDER_L: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10,
];

/// A synthetic invite-code secret, `00 01 .. 13`: public test material.
pub(crate) fn invite_secret() -> [u8; 20] {
    core::array::from_fn(|i| i as u8)
}

// Frozen: the invite code's two domain-separated derivations, and the
// canonical transcript bytes and digest of `pairing_transcript`.
pub(crate) const INVITE_LOOKUP_DIGEST: &str =
    "5142becaa11c519dba72259378ff25f09836a6e1c312ce91ce9d6e0b92eb8af3";
pub(crate) const INVITE_AUTH_KEY: &str =
    "9e693aea432f8a2416978b2830ddcad722fd1a96465d09354b72af80b52b6faa";
pub(crate) const PAIRING_TRANSCRIPT: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c\
                                            0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a00000000000000070b0b0b0b0b0b0b0b\
                                            0b0b0b0b0b0b0b0b0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c5142becaa11c519d\
                                            ba72259378ff25f09836a6e1c312ce91ce9d6e0b92eb8af3d75a980182b10ab7\
                                            d54bfed3c964073a0ee172f3daa62325af021a68f707511afc51cd8e6218a1a3\
                                            8da47ed00230f0580816ed13ba3303ac5deb9115489080250d0d0d0d0d0d0d0d\
                                            0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0e0e0e0e0e0e0e0e\
                                            0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e000003bb2cc3d800";
pub(crate) const PAIRING_TRANSCRIPT_DIGEST: &str =
    "8b076882846c0f0d3a740a1622187b8290c5f038a42545800d2eec9f99c46be0";

// Frozen: both endpoint proofs of `pairing_transcript` under that invite
// code, signed by the TEST 1 key (owner) and the TEST 3 key (redeemer).
pub(crate) const OWNER_PROOF_MAC: &str =
    "7868cb45f149caf27516e9a2d5d2d6237ba20a329e32e5af526aa0ba5e6560fa";
pub(crate) const OWNER_PROOF_SIGNATURE: &str = "90ed8a031f2367ea5f429c947be67a9de8b82abbb67ebb8d8be810362008db21\
                                               9ef9785adde521aed5447199ce8d2647ff30afed69ae8c99ec452ff388a13807";
pub(crate) const REDEEMER_PROOF_MAC: &str =
    "a188ee6f5c56b611fd00d1c54007c6953231a9ab298f956899f5b1b90eb60d60";
pub(crate) const REDEEMER_PROOF_SIGNATURE: &str = "f1c30b3265497aa346150e2599fc2c2f1d6d06026048ec3a57871128abbea435\
                                                  02b54293d9142462f36956976935b3768a58d09963d763c3e54d6c3631ba3406";

/// A pairing transcript built only from public material: the TEST 2 key is
/// the registry, TEST 1 the owner, TEST 3 the redeemer.
pub(crate) fn pairing_transcript() -> PairTranscript {
    let vectors = rfc_vectors();
    PairTranscript {
        registry_id: vectors[1].public,
        code_id: [0x0A; 16],
        code_revision: 7,
        pairing_id: [0x0B; 16],
        request_id: [0x0C; 16],
        lookup_digest: InviteCode::from_secret(invite_secret()).lookup_digest(),
        owner_device_id: vectors[0].public,
        redeemer_device_id: vectors[2].public,
        owner_nonce: [0x0D; 32],
        redeemer_nonce: [0x0E; 32],
        deadline_ms: 4_102_444_800_000, // 2100-01-01T00:00:00Z
    }
}

// Frozen certificates, all produced on 2026-11-30 by the OLD dependency set
// (ed25519-dalek 2.2.0, rcgen 0.13.2):
//
// * `OLD_REGISTRY_CERT_TEST_1` / `OLD_REGISTRY_CERT_TEST_2`: what
//   `tls::make_self_signed` returned for the TEST 1 / TEST 2 seeds
//   (validity 2026-11-28 .. 2036-11-29; the serial is rcgen's random one,
//   so a certificate built on another day is never byte-identical, and
//   `verify_pinned_certificate` never looks at dates).
// * `FIXED_TBS_CERTIFICATE`: a minimal certificate whose to-be-signed
//   part is `SEQUENCE { INTEGER 0, SPKI(TEST 1 public key) }`, signed by
//   the TEST 1 key. It is byte-reproducible, so the test also rebuilds it.
pub(crate) const OLD_REGISTRY_CERT_TEST_1: &str = "308201013081b4a003020102021421fe31dfa154a261626bf854046fd2271b7b\
                                                  ed4b300506032b65703021311f301d06035504030c16726367656e2073656c66\
                                                  207369676e65642063657274301e170d3236313132383030303030305a170d33\
                                                  36313132393030303030305a3021311f301d06035504030c16726367656e2073\
                                                  656c66207369676e65642063657274302a300506032b6570032100d75a980182\
                                                  b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a300506032b\
                                                  657003410013c4f4dafc861d05e800573a0043cf9fa0db3f7021a10c484c0470\
                                                  64d3119961ab7c6dec85f6f2cd0ba851a1cd98acb2a93c836ffe9e9239e010cc\
                                                  c9458e2807";
pub(crate) const OLD_REGISTRY_CERT_TEST_2: &str = "308201013081b4a003020102021439f713d0a644253f04529421b9f51b9b0897\
                                                  9d08300506032b65703021311f301d06035504030c16726367656e2073656c66\
                                                  207369676e65642063657274301e170d3236313132383030303030305a170d33\
                                                  36313132393030303030305a3021311f301d06035504030c16726367656e2073\
                                                  656c66207369676e65642063657274302a300506032b65700321003d4017c3e8\
                                                  43895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c300506032b\
                                                  65700341005a366627103dc3db5c95b7443185885e09f092be09bb43fdb13a67\
                                                  42ead93b2260fa0fdf93736263963deb9706ea8007e7d3d83356d3f71b87f00b\
                                                  a6d5d6ae00";
pub(crate) const FIXED_TBS_SIGNATURE: &str = "c96edd74ec2e0a276c4bdecb019c89b75a213e2b4cb5ee9a17208649a2eb3f61\
                                             b5405d87f2bd3858ce84d677463d2997a4b64a2ece897f4af70396fd64843e03";
pub(crate) const FIXED_TBS_CERTIFICATE: &str = "307b302f020100302a300506032b6570032100d75a980182b10ab7d54bfed3c9\
                                               64073a0ee172f3daa62325af021a68f707511a300506032b6570034100c96edd\
                                               74ec2e0a276c4bdecb019c89b75a213e2b4cb5ee9a17208649a2eb3f61b5405d\
                                               87f2bd3858ce84d677463d2997a4b64a2ece897f4af70396fd64843e03";

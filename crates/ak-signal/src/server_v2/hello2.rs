//! The frozen signature domains of the v2 control plane — the exact byte
//! layouts the server verifies and the client (A3's dispatcher) must sign.
//!
//! # Hello v2 (contract `pairing-flow.md` §3)
//!
//! ```text
//! signature = Ed25519.Sign(device_key,
//!     "AKHELLO2" || registry_id[32] || exporter[32] ||
//!     version:u16 || device_id[32] || name(u16 len + bytes) ||
//!     timestamp_ms:u64 || challenge[32])
//! ```
//!
//! `exporter` is the RFC 5705/RFC 8446 exporter value of the TLS
//! connection, 32 bytes, label [`EXPORTER_LABEL`], no context. rustls
//! 0.23 exposes `ConnectionCommon::export_keying_material`, so plan A.5's
//! exporter binding is implemented as specified (no fallback to
//! certificate-pinning-only). A Hello signature valid on one TLS
//! connection therefore never verifies on another — replay across
//! connections is impossible even before the replay cache.
//!
//! # Redeem request (contract §6: request MAC covers issuer, lookup, B
//! key, request id, B nonce, deadline)
//!
//! The `request_mac` is keyed by the invite `auth_key` and is verifiable
//! only by the endpoints. The server verifies the *signature* over the
//! same field set plus the MAC:
//!
//! ```text
//! "AK redeem request v1" || registry_id[32] || lookup_digest[32] ||
//! redeemer_device_id[32] || request_id[16] || redeemer_nonce[32] ||
//! deadline_ms:u64 || request_mac[32]
//! ```
//!
//! # Prepared / Applied confirmations
//!
//! ```text
//! PairPrepared.signature: "AK prepared v1" || pairing_id[16] || transcript_digest[32]
//! PairApplied.signature:  "AK applied v1"  || pairing_id[16] ||
//!                        transcript_digest[32] || commit_revision:u64
//! ```
//!
//! The owner/redeemer transcript proofs use ak-identity's frozen domains
//! (`ak_identity::pairing_txn::OWNER_PROOF_DOMAIN` /
//! `REDEEMER_PROOF_DOMAIN`) — see [`proof_signed_message`].
//!
//! All integers are big-endian; fixed arrays carry no length prefix;
//! strings use the wire convention (u16 byte length + UTF-8). None of
//! these messages carry secrets: lookup digests and MACs are already
//! server-visible material, and `auth_key` never appears.

use std::io;

use ak_identity::pairing_txn::{
    DeviceId, Digest32, Nonce32, PairingId, RegistryId, RequestId, Signature64,
};
use ak_identity::DeviceKeyPair;

use crate::protocol_v2::MAX_NAME_BYTES;

/// Hello v2 prefix (contract §3, verbatim).
pub const HELLO2_PREFIX: &[u8; 8] = b"AKHELLO2";
/// TLS exporter label for the Hello-v2 binding (A2/A3 shared constant).
pub const EXPORTER_LABEL: &[u8; 25] = b"AK control hello exporter";
/// Exporter output length.
pub const EXPORTER_BYTES: usize = 32;
/// Redeem-request signature domain.
pub const REDEEM_DOMAIN: &[u8; 20] = b"AK redeem request v1";
/// `PairPrepared.signature` domain.
pub const PREPARED_DOMAIN: &[u8; 14] = b"AK prepared v1";
/// `PairApplied.signature` domain.
pub const APPLIED_DOMAIN: &[u8; 13] = b"AK applied v1";

/// TLS exporter secret for one connection: 32 bytes, label
/// [`EXPORTER_LABEL`], no context. Both endpoints of the same TLS
/// connection derive the same value; no other party can (rustls 0.23
/// exposes `export_keying_material` on `ConnectionCommon` — plan A.5 as
/// specified, no certificate-only fallback).
pub fn exporter_secret_server(conn: &rustls::ServerConnection) -> io::Result<[u8; EXPORTER_BYTES]> {
    let mut out = [0u8; EXPORTER_BYTES];
    conn.export_keying_material(&mut out, EXPORTER_LABEL, None)
        .map_err(|e| io::Error::other(format!("exporter: {e}")))?;
    Ok(out)
}

/// Client-side twin of [`exporter_secret_server`] (same label, same
/// length): the client signs its Hello v2 over exactly this value.
pub fn exporter_secret_client(conn: &rustls::ClientConnection) -> io::Result<[u8; EXPORTER_BYTES]> {
    let mut out = [0u8; EXPORTER_BYTES];
    conn.export_keying_material(&mut out, EXPORTER_LABEL, None)
        .map_err(|e| io::Error::other(format!("exporter: {e}")))?;
    Ok(out)
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    // Mirrors the wire encoding; callers pass codec-validated names, and
    // the cap is re-checked so a buggy caller cannot build an unbounded
    // message silently.
    debug_assert!(s.len() <= MAX_NAME_BYTES);
    let len = s.len().min(u16::MAX as usize);
    put_u16(out, len as u16);
    out.extend_from_slice(&s.as_bytes()[..len]);
}

/// The signed message behind Hello v2 (see the module docs for the frozen
/// layout). `name` is the wire-validated device name.
#[allow(clippy::too_many_arguments)]
pub fn hello2_message(
    registry_id: &RegistryId,
    exporter: &[u8; EXPORTER_BYTES],
    version: u16,
    device_id: &DeviceId,
    name: &str,
    timestamp_ms: u64,
    challenge: &Nonce32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 32 + 32 + 2 + 32 + 2 + MAX_NAME_BYTES + 8 + 32);
    out.extend_from_slice(HELLO2_PREFIX);
    out.extend_from_slice(registry_id);
    out.extend_from_slice(exporter);
    put_u16(&mut out, version);
    out.extend_from_slice(device_id);
    put_str(&mut out, name);
    put_u64(&mut out, timestamp_ms);
    out.extend_from_slice(challenge);
    out
}

/// The signed message behind `InviteRedeem.signature` (module docs).
pub fn redeem_message(
    registry_id: &RegistryId,
    lookup_digest: &Digest32,
    redeemer_device_id: &DeviceId,
    request_id: &RequestId,
    redeemer_nonce: &Nonce32,
    deadline_ms: u64,
    request_mac: &[u8; 32],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + 32 + 32 + 32 + 16 + 32 + 8 + 32);
    out.extend_from_slice(REDEEM_DOMAIN);
    out.extend_from_slice(registry_id);
    out.extend_from_slice(lookup_digest);
    out.extend_from_slice(redeemer_device_id);
    out.extend_from_slice(request_id);
    out.extend_from_slice(redeemer_nonce);
    put_u64(&mut out, deadline_ms);
    out.extend_from_slice(request_mac);
    out
}

/// The signed message behind `PairPrepared.signature`.
pub fn prepared_message(pairing_id: &PairingId, transcript_digest: &Digest32) -> Vec<u8> {
    let mut out = Vec::with_capacity(15 + 16 + 32);
    out.extend_from_slice(PREPARED_DOMAIN);
    out.extend_from_slice(pairing_id);
    out.extend_from_slice(transcript_digest);
    out
}

/// The signed message behind `PairApplied.signature`.
pub fn applied_message(
    pairing_id: &PairingId,
    transcript_digest: &Digest32,
    commit_revision: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(14 + 16 + 32 + 8);
    out.extend_from_slice(APPLIED_DOMAIN);
    out.extend_from_slice(pairing_id);
    out.extend_from_slice(transcript_digest);
    put_u64(&mut out, commit_revision);
    out
}

/// The signed message behind an endpoint transcript proof
/// (`ak-identity` frozen role domains):
/// `domain || canonical transcript[256] || mac[32]`.
pub fn proof_signed_message(domain: &str, transcript: &[u8; 256], mac: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(domain.len() + 256 + 32);
    out.extend_from_slice(domain.as_bytes());
    out.extend_from_slice(transcript);
    out.extend_from_slice(mac);
    out
}

/// `BLAKE3(canonical transcript bytes)` — the `transcript_digest` carried
/// by `PairProof`/`PairPrepared`/`PairCommit`/`PairApplied`/`PairReady`.
/// Computed via ak-identity's frozen implementation so the server and
/// the endpoints can never disagree.
pub fn transcript_digest(transcript: &[u8; 256]) -> Digest32 {
    ak_identity::pairing_txn::PairTranscript::from_bytes(transcript).transcript_digest()
}

/// Verify one Ed25519 signature over a server-constructed message. All
/// verification on this plane goes through here so there is exactly one
/// place that decides what "verified" means.
pub fn verify(device_id: &DeviceId, message: &[u8], signature: &Signature64) -> bool {
    DeviceKeyPair::verify(device_id, message, signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ak_identity::pairing_txn::OWNER_PROOF_DOMAIN;

    fn key() -> DeviceKeyPair {
        DeviceKeyPair::generate()
    }

    #[test]
    fn hello2_message_layout_is_frozen() {
        let registry = [0x11u8; 32];
        let exporter = [0x22u8; 32];
        let device = [0x33u8; 32];
        let challenge = [0x44u8; 32];
        let message = hello2_message(
            &registry, &exporter, 2, &device, "laptop", 7_000, &challenge,
        );

        // "AKHELLO2" || registry || exporter || version || device ||
        // name(u16+bytes) || timestamp || challenge — exact offsets.
        assert_eq!(&message[0..8], b"AKHELLO2");
        assert_eq!(&message[8..40], &registry);
        assert_eq!(&message[40..72], &exporter);
        assert_eq!(&message[72..74], &2u16.to_be_bytes());
        assert_eq!(&message[74..106], &device);
        assert_eq!(&message[106..108], &6u16.to_be_bytes());
        assert_eq!(&message[108..114], b"laptop");
        assert_eq!(&message[114..122], &7_000u64.to_be_bytes());
        assert_eq!(&message[122..154], &challenge);
        assert_eq!(message.len(), 154);
    }

    #[test]
    fn hello2_signature_verifies_and_tampering_fails() {
        let device = key();
        let registry = [0x11u8; 32];
        let exporter = [0x22u8; 32];
        let challenge = [0x44u8; 32];
        let id = device.public_key();
        let message = hello2_message(&registry, &exporter, 2, &id, "a", 5, &challenge);
        let signature = device.sign(&message);

        assert!(verify(&id, &message, &signature));
        // Different exporter (another TLS connection) invalidates it.
        let other_exporter = [0x99u8; 32];
        let other = hello2_message(&registry, &other_exporter, 2, &id, "a", 5, &challenge);
        assert!(!verify(&id, &other, &signature));
        // Any field flip invalidates it.
        let tampered = hello2_message(&registry, &exporter, 3, &id, "a", 5, &challenge);
        assert!(!verify(&id, &tampered, &signature));
        let tampered = hello2_message(&registry, &exporter, 2, &id, "a", 6, &challenge);
        assert!(!verify(&id, &tampered, &signature));
        // A different registry id invalidates it (wrong server).
        let wrong_registry = [0x00u8; 32];
        let tampered = hello2_message(&wrong_registry, &exporter, 2, &id, "a", 5, &challenge);
        assert!(!verify(&id, &tampered, &signature));
        // A different challenge nonce invalidates it (stale AuthChallenge).
        let tampered = hello2_message(&registry, &exporter, 2, &id, "a", 5, &[0u8; 32]);
        assert!(!verify(&id, &tampered, &signature));
    }

    #[test]
    fn redeem_message_covers_every_anti_replay_field() {
        let registry = [0x11u8; 32];
        let lookup = [0x22u8; 32];
        let redeemer = [0x33u8; 32];
        let request = [0x44u8; 16];
        let nonce = [0x55u8; 32];
        let mac = [0x66u8; 32];
        let message = redeem_message(&registry, &lookup, &redeemer, &request, &nonce, 9, &mac);

        assert_eq!(&message[0..20], b"AK redeem request v1");
        assert_eq!(&message[20..52], &registry);
        assert_eq!(&message[52..84], &lookup);
        assert_eq!(&message[84..116], &redeemer);
        assert_eq!(&message[116..132], &request);
        assert_eq!(&message[132..164], &nonce);
        assert_eq!(&message[164..172], &9u64.to_be_bytes());
        assert_eq!(&message[172..204], &mac);
        assert_eq!(message.len(), 204);

        // Flipping the deadline or lookup must change the bytes signed.
        let other = redeem_message(&registry, &lookup, &redeemer, &request, &nonce, 10, &mac);
        assert_ne!(message, other);
        let other = redeem_message(&registry, &[0u8; 32], &redeemer, &request, &nonce, 9, &mac);
        assert_ne!(message, other);
    }

    #[test]
    fn prepared_and_applied_messages_bind_ids_and_revision() {
        let pairing = [0x77u8; 16];
        let digest = [0x88u8; 32];
        let prepared = prepared_message(&pairing, &digest);
        assert_eq!(&prepared[0..14], b"AK prepared v1");
        assert_eq!(&prepared[14..30], &pairing);
        assert_eq!(&prepared[30..62], &digest);

        let applied = applied_message(&pairing, &digest, 4);
        assert_eq!(&applied[0..13], b"AK applied v1");
        assert_eq!(&applied[13..29], &pairing);
        assert_eq!(&applied[29..61], &digest);
        assert_eq!(&applied[61..69], &4u64.to_be_bytes());
        assert_ne!(applied_message(&pairing, &digest, 5), applied);
    }

    #[test]
    fn proof_message_matches_ak_identity_domain_usage() {
        let transcript = [0xABu8; 256];
        let mac = [0xCDu8; 32];
        let message = proof_signed_message(OWNER_PROOF_DOMAIN, &transcript, &mac);
        assert_eq!(message.len(), OWNER_PROOF_DOMAIN.len() + 256 + 32);
        assert_eq!(
            &message[..OWNER_PROOF_DOMAIN.len()],
            OWNER_PROOF_DOMAIN.as_bytes()
        );
        assert_eq!(&message[OWNER_PROOF_DOMAIN.len()..][..256], &transcript);
        // ak-identity's verifier accepts a signature over exactly these
        // bytes for the same role domain.
        let owner = key();
        let signature = owner.sign(&message);
        assert!(verify(&owner.public_key(), &message, &signature));
    }

    // ---- frozen compatibility samples (RUSTSEC-2026-0620) --------------
    //
    // Every signature domain of this module with the bytes the OLD
    // dependency set (ed25519-dalek 2.2.0) produced on 2026-11-30 for
    // public inputs: RFC 8032 §7.1 TEST 1 as the owner device, TEST 3 as
    // the redeemer, TEST 2 as the registry, a synthetic invite code
    // (`00 01 .. 13`) and fixed byte patterns for everything else.
    // `tests/protocol_v2_codec.rs` carries the same samples in frames.

    use ak_identity::pairing_txn::REDEEMER_PROOF_DOMAIN;
    use ed25519_dalek::{Signer, SigningKey};

    /// RFC 8032 §7.1 TEST 1 and TEST 3 secret keys.
    const COMPAT_OWNER_SEED: &str =
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
    const COMPAT_REDEEMER_SEED: &str =
        "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7";
    const COMPAT_TIMESTAMP_MS: u64 = 1_700_000_000_000;
    const COMPAT_DEADLINE_MS: u64 = 1_700_000_600_000;
    /// The TLS exporter and the server challenge of the sample connection.
    const COMPAT_EXPORTER: [u8; EXPORTER_BYTES] = [0xA1; EXPORTER_BYTES];
    const COMPAT_CHALLENGE: Nonce32 = [0xC3; 32];
    const COMPAT_REDEEMER_NONCE: Nonce32 = [0x0E; 32];
    const COMPAT_REQUEST_MAC: [u8; 32] = [0x1D; 32];

    const COMPAT_REGISTRY_ID: &str =
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
    const COMPAT_OWNER_ID: &str =
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const COMPAT_REDEEMER_ID: &str =
        "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025";
    const COMPAT_INVITE_SECRET: &str = "000102030405060708090a0b0c0d0e0f10111213";
    const COMPAT_LOOKUP_DIGEST: &str =
        "5142becaa11c519dba72259378ff25f09836a6e1c312ce91ce9d6e0b92eb8af3";
    const COMPAT_HELLO2_MESSAGE: &str = "414b48454c4c4f323d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968c\
                                        c0cd55f12af4660ca1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1\
                                        a1a1a1a1a1a1a1a10002d75a980182b10ab7d54bfed3c964073a0ee172f3daa6\
                                        2325af021a68f707511a0005616c7068610000018bcfe56800c3c3c3c3c3c3c3\
                                        c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3";
    const COMPAT_HELLO2_SIGNATURE: &str = "a9e37a03a3cf76ee73e5ace632d562e01ccbb9f41453ce5315758cf89c794e94\
                                          d5b6817ad9ce23c1de1dbce3ea4c41388091aa5efa68b603f0e4a50b75f42200";
    const COMPAT_REDEEM_MESSAGE: &str = "414b2072656465656d20726571756573742076313d4017c3e843895a92b70aa7\
                                        4d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c5142becaa11c519dba722593\
                                        78ff25f09836a6e1c312ce91ce9d6e0b92eb8af3fc51cd8e6218a1a38da47ed0\
                                        0230f0580816ed13ba3303ac5deb9115489080250c0c0c0c0c0c0c0c0c0c0c0c\
                                        0c0c0c0c0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e\
                                        0e0e0e0e0000018bcfee8fc01d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d\
                                        1d1d1d1d1d1d1d1d1d1d1d1d";
    const COMPAT_REDEEM_SIGNATURE: &str = "cb5757187ace5422c9b6092e7fd7e937fb8252383e7253ca4581066d5768ebd2\
                                          4e146f19a51539b96bcb350ef11c90ac53dcdc85bb2d18d6671950c5e6ffb908";
    const COMPAT_PREPARED_MESSAGE: &str = "414b2070726570617265642076310b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b8b07\
                                          6882846c0f0d3a740a1622187b8290c5f038a42545800d2eec9f99c46be0";
    const COMPAT_OWNER_PREPARED_SIGNATURE: &str = "1cfacfd0feba6c2e71ffefb762eb226990e222cd53ce282c8db5507f656ca9e7\
                                                  23863750d32f275eb66abc14d370d56c4f409df47b226e8b39b3c8daf5f27e06";
    const COMPAT_REDEEMER_PREPARED_SIGNATURE: &str = "0de3720fa2a983094fc1deaa1535d2bbdaf7d5a068555e89fa7a792706e0da90\
                                                     4094ba96120ec21030a8c44ed58e3ccc5f79255d8135e84e9298ddbf84cc0001";
    const COMPAT_APPLIED_MESSAGE: &str = "414b206170706c6965642076310b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b8b0768\
                                         82846c0f0d3a740a1622187b8290c5f038a42545800d2eec9f99c46be0000000\
                                         0000000003";
    const COMPAT_OWNER_APPLIED_SIGNATURE: &str = "282c3b5d60e06f090ddd48a6d8ceaa14ce0a55186d438774287f12827c78cc65\
                                                 167cae8a7794e50908418973ee2e3c1c8b446ee38fd144e6256762109c53b304";
    const COMPAT_REDEEMER_APPLIED_SIGNATURE: &str = "abe1dc9c01741c56dcaa05ddc35641420985e0bf21335cea8691527ca8c3c525\
                                                    8cf36649bd097b03621740ac98d3e9f8494f49e95b5a84dfe6f5600ffb41cb09";
    const COMPAT_TRANSCRIPT: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c\
                                    0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a00000000000000070b0b0b0b0b0b0b0b\
                                    0b0b0b0b0b0b0b0b0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c5142becaa11c519d\
                                    ba72259378ff25f09836a6e1c312ce91ce9d6e0b92eb8af3d75a980182b10ab7\
                                    d54bfed3c964073a0ee172f3daa62325af021a68f707511afc51cd8e6218a1a3\
                                    8da47ed00230f0580816ed13ba3303ac5deb9115489080250d0d0d0d0d0d0d0d\
                                    0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0e0e0e0e0e0e0e0e\
                                    0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e000003bb2cc3d800";
    const COMPAT_TRANSCRIPT_DIGEST: &str =
        "8b076882846c0f0d3a740a1622187b8290c5f038a42545800d2eec9f99c46be0";
    const COMPAT_OWNER_PROOF_MAC: &str =
        "7868cb45f149caf27516e9a2d5d2d6237ba20a329e32e5af526aa0ba5e6560fa";
    const COMPAT_OWNER_PROOF_SIGNATURE: &str = "90ed8a031f2367ea5f429c947be67a9de8b82abbb67ebb8d8be810362008db21\
                                               9ef9785adde521aed5447199ce8d2647ff30afed69ae8c99ec452ff388a13807";
    const COMPAT_OWNER_PROOF_MESSAGE: &str = "414b206f776e65722070726f6f662076313d4017c3e843895a92b70aa74d1b7e\
                                             bc9c982ccf2ec4968cc0cd55f12af4660c0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\
                                             0a00000000000000070b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0c0c0c0c0c0c0c\
                                             0c0c0c0c0c0c0c0c0c5142becaa11c519dba72259378ff25f09836a6e1c312ce\
                                             91ce9d6e0b92eb8af3d75a980182b10ab7d54bfed3c964073a0ee172f3daa623\
                                             25af021a68f707511afc51cd8e6218a1a38da47ed00230f0580816ed13ba3303\
                                             ac5deb9115489080250d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d\
                                             0d0d0d0d0d0d0d0d0d0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e\
                                             0e0e0e0e0e0e0e0e0e000003bb2cc3d8007868cb45f149caf27516e9a2d5d2d6\
                                             237ba20a329e32e5af526aa0ba5e6560fa";
    const COMPAT_REDEEMER_PROOF_MAC: &str =
        "a188ee6f5c56b611fd00d1c54007c6953231a9ab298f956899f5b1b90eb60d60";
    const COMPAT_REDEEMER_PROOF_SIGNATURE: &str = "f1c30b3265497aa346150e2599fc2c2f1d6d06026048ec3a57871128abbea435\
                                                  02b54293d9142462f36956976935b3768a58d09963d763c3e54d6c3631ba3406";
    const COMPAT_REDEEMER_PROOF_MESSAGE: &str = "414b2072656465656d65722070726f6f662076313d4017c3e843895a92b70aa7\
                                                4d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c0a0a0a0a0a0a0a0a0a0a0a0a\
                                                0a0a0a0a00000000000000070b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0c0c0c0c\
                                                0c0c0c0c0c0c0c0c0c0c0c0c5142becaa11c519dba72259378ff25f09836a6e1\
                                                c312ce91ce9d6e0b92eb8af3d75a980182b10ab7d54bfed3c964073a0ee172f3\
                                                daa62325af021a68f707511afc51cd8e6218a1a38da47ed00230f0580816ed13\
                                                ba3303ac5deb9115489080250d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d\
                                                0d0d0d0d0d0d0d0d0d0d0d0d0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e\
                                                0e0e0e0e0e0e0e0e0e0e0e0e000003bb2cc3d800a188ee6f5c56b611fd00d1c5\
                                                4007c6953231a9ab298f956899f5b1b90eb60d60";

    fn compat_unhex(text: &str) -> Vec<u8> {
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).expect("hex digit"))
            .collect()
    }

    fn compat_bytes<const N: usize>(text: &str) -> [u8; N] {
        compat_unhex(text).try_into().expect("hex length")
    }

    fn compat_pairing_id() -> PairingId {
        [0x0B; 16]
    }

    fn compat_request_id() -> RequestId {
        [0x0C; 16]
    }

    /// The pairing transcript of the samples, as the endpoints canonicalise it.
    fn compat_transcript() -> [u8; 256] {
        let secret: [u8; 20] = compat_bytes(COMPAT_INVITE_SECRET);
        let lookup_digest = ak_identity::invite::InviteCode::from_secret(secret).lookup_digest();
        assert_eq!(lookup_digest.to_vec(), compat_unhex(COMPAT_LOOKUP_DIGEST));
        ak_identity::pairing_txn::PairTranscript {
            registry_id: compat_bytes(COMPAT_REGISTRY_ID),
            code_id: [0x0A; 16],
            code_revision: 7,
            pairing_id: compat_pairing_id(),
            request_id: compat_request_id(),
            lookup_digest,
            owner_device_id: compat_bytes(COMPAT_OWNER_ID),
            redeemer_device_id: compat_bytes(COMPAT_REDEEMER_ID),
            owner_nonce: [0x0D; 32],
            redeemer_nonce: COMPAT_REDEEMER_NONCE,
            deadline_ms: 4_102_444_800_000, // 2100-01-01T00:00:00Z
        }
        .to_bytes()
    }

    /// A device key loaded the way a device loads it: from a 32-byte seed file.
    fn compat_device(seed_hex: &str) -> DeviceKeyPair {
        use std::io::Write;
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file()
            .write_all(&compat_bytes::<32>(seed_hex))
            .unwrap();
        DeviceKeyPair::load_existing(file.path()).unwrap()
    }

    #[test]
    fn compat_signature_domains_reproduce_the_old_bytes() {
        let registry = compat_bytes::<32>(COMPAT_REGISTRY_ID);
        let owner_id = compat_bytes::<32>(COMPAT_OWNER_ID);
        let redeemer_id = compat_bytes::<32>(COMPAT_REDEEMER_ID);
        let lookup = compat_bytes::<32>(COMPAT_LOOKUP_DIGEST);

        // Hello v2: the server's construction and the client's twin.
        let hello = hello2_message(
            &registry,
            &COMPAT_EXPORTER,
            2,
            &owner_id,
            "alpha",
            COMPAT_TIMESTAMP_MS,
            &COMPAT_CHALLENGE,
        );
        assert_eq!(hello, compat_unhex(COMPAT_HELLO2_MESSAGE));
        assert_eq!(
            hello,
            crate::client_v2::hello_v2_signing_bytes(
                &registry,
                &COMPAT_EXPORTER,
                2,
                &owner_id,
                "alpha",
                COMPAT_TIMESTAMP_MS,
                &COMPAT_CHALLENGE,
            )
        );

        // Redeem request, prepared and applied confirmations.
        let redeem = redeem_message(
            &registry,
            &lookup,
            &redeemer_id,
            &compat_request_id(),
            &COMPAT_REDEEMER_NONCE,
            COMPAT_DEADLINE_MS,
            &COMPAT_REQUEST_MAC,
        );
        assert_eq!(redeem, compat_unhex(COMPAT_REDEEM_MESSAGE));
        let transcript = compat_transcript();
        assert_eq!(transcript.to_vec(), compat_unhex(COMPAT_TRANSCRIPT));
        let digest = transcript_digest(&transcript);
        assert_eq!(digest, compat_bytes::<32>(COMPAT_TRANSCRIPT_DIGEST));
        let prepared = prepared_message(&compat_pairing_id(), &digest);
        assert_eq!(prepared, compat_unhex(COMPAT_PREPARED_MESSAGE));
        let applied = applied_message(&compat_pairing_id(), &digest, 3);
        assert_eq!(applied, compat_unhex(COMPAT_APPLIED_MESSAGE));

        // Both endpoint proofs' signed messages.
        let owner_mac = compat_bytes::<32>(COMPAT_OWNER_PROOF_MAC);
        let redeemer_mac = compat_bytes::<32>(COMPAT_REDEEMER_PROOF_MAC);
        assert_eq!(
            proof_signed_message(OWNER_PROOF_DOMAIN, &transcript, &owner_mac),
            compat_unhex(COMPAT_OWNER_PROOF_MESSAGE)
        );
        assert_eq!(
            proof_signed_message(REDEEMER_PROOF_DOMAIN, &transcript, &redeemer_mac),
            compat_unhex(COMPAT_REDEEMER_PROOF_MESSAGE)
        );
    }

    /// One changed message with the signature it is (wrongly) presented with:
    /// what changed, the key it must verify under, the message, the signature.
    type CompatChange = (&'static str, [u8; 32], Vec<u8>, [u8; 64]);

    fn compat_note(
        changed: &mut Vec<CompatChange>,
        what: &'static str,
        signer: [u8; 32],
        message: Vec<u8>,
        frozen_hex: &str,
    ) {
        changed.push((what, signer, message, compat_bytes::<64>(frozen_hex)));
    }

    #[test]
    fn compat_frozen_signatures_verify_and_every_change_is_rejected() {
        let owner = SigningKey::from_bytes(&compat_bytes(COMPAT_OWNER_SEED));
        let redeemer = SigningKey::from_bytes(&compat_bytes(COMPAT_REDEEMER_SEED));
        let registry = compat_bytes::<32>(COMPAT_REGISTRY_ID);
        let owner_id = compat_bytes::<32>(COMPAT_OWNER_ID);
        let redeemer_id = compat_bytes::<32>(COMPAT_REDEEMER_ID);
        let lookup = compat_bytes::<32>(COMPAT_LOOKUP_DIGEST);
        let transcript = compat_transcript();
        let digest = compat_bytes::<32>(COMPAT_TRANSCRIPT_DIGEST);
        let owner_mac = compat_bytes::<32>(COMPAT_OWNER_PROOF_MAC);
        let redeemer_mac = compat_bytes::<32>(COMPAT_REDEEMER_PROOF_MAC);

        let hello = hello2_message(
            &registry,
            &COMPAT_EXPORTER,
            2,
            &owner_id,
            "alpha",
            COMPAT_TIMESTAMP_MS,
            &COMPAT_CHALLENGE,
        );
        let redeem = redeem_message(
            &registry,
            &lookup,
            &redeemer_id,
            &compat_request_id(),
            &COMPAT_REDEEMER_NONCE,
            COMPAT_DEADLINE_MS,
            &COMPAT_REQUEST_MAC,
        );
        let prepared = prepared_message(&compat_pairing_id(), &digest);
        let applied = applied_message(&compat_pairing_id(), &digest, 3);
        let owner_proof = proof_signed_message(OWNER_PROOF_DOMAIN, &transcript, &owner_mac);
        let redeemer_proof =
            proof_signed_message(REDEEMER_PROOF_DOMAIN, &transcript, &redeemer_mac);

        // What the device-key signing path produces: the same bytes.
        assert_eq!(
            compat_device(COMPAT_OWNER_SEED).sign(&hello),
            compat_bytes::<64>(COMPAT_HELLO2_SIGNATURE)
        );

        // (what is signed, the key it must verify under, the message, the
        // signing key, the frozen signature)
        let samples = [
            (
                "Hello v2",
                owner_id,
                hello.clone(),
                &owner,
                COMPAT_HELLO2_SIGNATURE,
            ),
            (
                "redeem request",
                redeemer_id,
                redeem.clone(),
                &redeemer,
                COMPAT_REDEEM_SIGNATURE,
            ),
            (
                "owner prepared",
                owner_id,
                prepared.clone(),
                &owner,
                COMPAT_OWNER_PREPARED_SIGNATURE,
            ),
            (
                "redeemer prepared",
                redeemer_id,
                prepared.clone(),
                &redeemer,
                COMPAT_REDEEMER_PREPARED_SIGNATURE,
            ),
            (
                "owner applied",
                owner_id,
                applied.clone(),
                &owner,
                COMPAT_OWNER_APPLIED_SIGNATURE,
            ),
            (
                "redeemer applied",
                redeemer_id,
                applied.clone(),
                &redeemer,
                COMPAT_REDEEMER_APPLIED_SIGNATURE,
            ),
            (
                "owner proof",
                owner_id,
                owner_proof.clone(),
                &owner,
                COMPAT_OWNER_PROOF_SIGNATURE,
            ),
            (
                "redeemer proof",
                redeemer_id,
                redeemer_proof.clone(),
                &redeemer,
                COMPAT_REDEEMER_PROOF_SIGNATURE,
            ),
        ];
        for (what, signer, message, signing_key, frozen_hex) in samples {
            let frozen = compat_bytes::<64>(frozen_hex);

            // Signed now: the frozen bytes.
            assert_eq!(signing_key.sign(&message).to_bytes(), frozen, "{what}");

            // The frozen signature verifies under the production verifier.
            assert!(
                verify(&signer, &message, &frozen),
                "{what}: frozen signature"
            );

            // One bit of the signature flipped: in R and in S.
            for byte in [0usize, 31, 32, 63] {
                let mut flipped = frozen;
                flipped[byte] ^= 0x01;
                assert!(
                    !verify(&signer, &message, &flipped),
                    "{what}: signature byte {byte}"
                );
            }

            // The registry's key presented as the signer.
            assert!(!verify(&registry, &message, &frozen), "{what}: another key");
        }

        // Every field of every message, one change at a time: the frozen
        // signature no longer covers what is presented.
        let mut changed: Vec<CompatChange> = Vec::new();
        let hello_with = |registry: &[u8; 32],
                          exporter: &[u8; 32],
                          version: u16,
                          device: &[u8; 32],
                          name: &str,
                          timestamp: u64,
                          challenge: &Nonce32| {
            hello2_message(
                registry, exporter, version, device, name, timestamp, challenge,
            )
        };
        compat_note(
            &mut changed,
            "Hello v2: registry",
            owner_id,
            hello_with(
                &owner_id,
                &COMPAT_EXPORTER,
                2,
                &owner_id,
                "alpha",
                COMPAT_TIMESTAMP_MS,
                &COMPAT_CHALLENGE,
            ),
            COMPAT_HELLO2_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "Hello v2: TLS exporter",
            owner_id,
            hello_with(
                &registry,
                &[0xA2; 32],
                2,
                &owner_id,
                "alpha",
                COMPAT_TIMESTAMP_MS,
                &COMPAT_CHALLENGE,
            ),
            COMPAT_HELLO2_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "Hello v2: version",
            owner_id,
            hello_with(
                &registry,
                &COMPAT_EXPORTER,
                3,
                &owner_id,
                "alpha",
                COMPAT_TIMESTAMP_MS,
                &COMPAT_CHALLENGE,
            ),
            COMPAT_HELLO2_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "Hello v2: device id",
            owner_id,
            hello_with(
                &registry,
                &COMPAT_EXPORTER,
                2,
                &redeemer_id,
                "alpha",
                COMPAT_TIMESTAMP_MS,
                &COMPAT_CHALLENGE,
            ),
            COMPAT_HELLO2_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "Hello v2: name",
            owner_id,
            hello_with(
                &registry,
                &COMPAT_EXPORTER,
                2,
                &owner_id,
                "alphb",
                COMPAT_TIMESTAMP_MS,
                &COMPAT_CHALLENGE,
            ),
            COMPAT_HELLO2_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "Hello v2: timestamp",
            owner_id,
            hello_with(
                &registry,
                &COMPAT_EXPORTER,
                2,
                &owner_id,
                "alpha",
                COMPAT_TIMESTAMP_MS ^ 1,
                &COMPAT_CHALLENGE,
            ),
            COMPAT_HELLO2_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "Hello v2: challenge",
            owner_id,
            hello_with(
                &registry,
                &COMPAT_EXPORTER,
                2,
                &owner_id,
                "alpha",
                COMPAT_TIMESTAMP_MS,
                &[0xC2; 32],
            ),
            COMPAT_HELLO2_SIGNATURE,
        );

        let redeem_with = |registry: &[u8; 32],
                           lookup: &[u8; 32],
                           device: &[u8; 32],
                           request: &RequestId,
                           nonce: &Nonce32,
                           deadline: u64,
                           mac: &[u8; 32]| {
            redeem_message(registry, lookup, device, request, nonce, deadline, mac)
        };
        compat_note(
            &mut changed,
            "redeem request: registry",
            redeemer_id,
            redeem_with(
                &owner_id,
                &lookup,
                &redeemer_id,
                &compat_request_id(),
                &COMPAT_REDEEMER_NONCE,
                COMPAT_DEADLINE_MS,
                &COMPAT_REQUEST_MAC,
            ),
            COMPAT_REDEEM_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "redeem request: lookup digest",
            redeemer_id,
            redeem_with(
                &registry,
                &[0u8; 32],
                &redeemer_id,
                &compat_request_id(),
                &COMPAT_REDEEMER_NONCE,
                COMPAT_DEADLINE_MS,
                &COMPAT_REQUEST_MAC,
            ),
            COMPAT_REDEEM_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "redeem request: redeemer device",
            redeemer_id,
            redeem_with(
                &registry,
                &lookup,
                &owner_id,
                &compat_request_id(),
                &COMPAT_REDEEMER_NONCE,
                COMPAT_DEADLINE_MS,
                &COMPAT_REQUEST_MAC,
            ),
            COMPAT_REDEEM_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "redeem request: request id",
            redeemer_id,
            redeem_with(
                &registry,
                &lookup,
                &redeemer_id,
                &[0x0D; 16],
                &COMPAT_REDEEMER_NONCE,
                COMPAT_DEADLINE_MS,
                &COMPAT_REQUEST_MAC,
            ),
            COMPAT_REDEEM_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "redeem request: nonce",
            redeemer_id,
            redeem_with(
                &registry,
                &lookup,
                &redeemer_id,
                &compat_request_id(),
                &[0x0F; 32],
                COMPAT_DEADLINE_MS,
                &COMPAT_REQUEST_MAC,
            ),
            COMPAT_REDEEM_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "redeem request: deadline",
            redeemer_id,
            redeem_with(
                &registry,
                &lookup,
                &redeemer_id,
                &compat_request_id(),
                &COMPAT_REDEEMER_NONCE,
                COMPAT_DEADLINE_MS + 1,
                &COMPAT_REQUEST_MAC,
            ),
            COMPAT_REDEEM_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "redeem request: request MAC",
            redeemer_id,
            redeem_with(
                &registry,
                &lookup,
                &redeemer_id,
                &compat_request_id(),
                &COMPAT_REDEEMER_NONCE,
                COMPAT_DEADLINE_MS,
                &[0x1E; 32],
            ),
            COMPAT_REDEEM_SIGNATURE,
        );

        compat_note(
            &mut changed,
            "prepared: pairing id",
            owner_id,
            prepared_message(&[0x0C; 16], &digest),
            COMPAT_OWNER_PREPARED_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "prepared: transcript digest",
            owner_id,
            prepared_message(&compat_pairing_id(), &[0u8; 32]),
            COMPAT_OWNER_PREPARED_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "applied: pairing id",
            owner_id,
            applied_message(&[0x0C; 16], &digest, 3),
            COMPAT_OWNER_APPLIED_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "applied: transcript digest",
            owner_id,
            applied_message(&compat_pairing_id(), &[0u8; 32], 3),
            COMPAT_OWNER_APPLIED_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "applied: commit revision",
            owner_id,
            applied_message(&compat_pairing_id(), &digest, 4),
            COMPAT_OWNER_APPLIED_SIGNATURE,
        );

        let mut other_transcript = transcript;
        other_transcript[7] ^= 0x01;
        compat_note(
            &mut changed,
            "owner proof: transcript",
            owner_id,
            proof_signed_message(OWNER_PROOF_DOMAIN, &other_transcript, &owner_mac),
            COMPAT_OWNER_PROOF_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "owner proof: MAC",
            owner_id,
            proof_signed_message(OWNER_PROOF_DOMAIN, &transcript, &[0u8; 32]),
            COMPAT_OWNER_PROOF_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "owner proof: role domain",
            owner_id,
            proof_signed_message(REDEEMER_PROOF_DOMAIN, &transcript, &owner_mac),
            COMPAT_OWNER_PROOF_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "redeemer proof: transcript",
            redeemer_id,
            proof_signed_message(REDEEMER_PROOF_DOMAIN, &other_transcript, &redeemer_mac),
            COMPAT_REDEEMER_PROOF_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "redeemer proof: MAC",
            redeemer_id,
            proof_signed_message(REDEEMER_PROOF_DOMAIN, &transcript, &[0u8; 32]),
            COMPAT_REDEEMER_PROOF_SIGNATURE,
        );
        compat_note(
            &mut changed,
            "redeemer proof: role domain",
            redeemer_id,
            proof_signed_message(OWNER_PROOF_DOMAIN, &transcript, &redeemer_mac),
            COMPAT_REDEEMER_PROOF_SIGNATURE,
        );
        for (what, signer, message, frozen) in changed {
            assert!(!verify(&signer, &message, &frozen), "{what}");
        }
    }

    // The registry certificate and the PKCS#8 key that
    // `ak_identity::tls::make_self_signed` produced on 2026-11-30 for the
    // public RFC 8032 §7.1 TEST 2 seed with the OLD dependency set
    // (ed25519-dalek 2.2.0). `verify_pinned_certificate` never looks at
    // validity dates, and neither does the pin verifier.

    const COMPAT_OLD_REGISTRY_CERTIFICATE: &str = "308201013081b4a003020102021439f713d0a644253f04529421b9f51b9b0897\
                                                  9d08300506032b65703021311f301d06035504030c16726367656e2073656c66\
                                                  207369676e65642063657274301e170d3236313132383030303030305a170d33\
                                                  36313132393030303030305a3021311f301d06035504030c16726367656e2073\
                                                  656c66207369676e65642063657274302a300506032b65700321003d4017c3e8\
                                                  43895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c300506032b\
                                                  65700341005a366627103dc3db5c95b7443185885e09f092be09bb43fdb13a67\
                                                  42ead93b2260fa0fdf93736263963deb9706ea8007e7d3d83356d3f71b87f00b\
                                                  a6d5d6ae00";
    const COMPAT_REGISTRY_PKCS8: &str =
        "302e020100300506032b6570042204204ccd089b28ff96da9db6c346ec114e0f\
                                        5b8a319f35aba624da8cf6ed4fb8a6fb";

    #[tokio::test]
    async fn compat_handshake_pins_the_old_registry_certificate_by_its_raw_public_key() {
        use crate::server_v2::tls::{check_alpn, client_config, server_config, ALPN_V2};
        use ak_identity::tls::TlsBundle;
        use ak_identity::Fingerprint;
        use rustls::pki_types::ServerName;

        let registry_id = compat_bytes::<32>(COMPAT_REGISTRY_ID);
        let bundle = TlsBundle {
            cert_der: compat_unhex(COMPAT_OLD_REGISTRY_CERTIFICATE),
            key_pkcs8_der: compat_unhex(COMPAT_REGISTRY_PKCS8),
            fingerprint: Fingerprint::from_public_key(&registry_id),
        };
        let acceptor = server_config(&bundle)
            .expect("the old certificate and the public seed's PKCS#8 are one key pair");

        // The right pin (the raw 32-byte public key): TLS 1.3 completes,
        // ALPN negotiates and both ends derive the same exporter.
        let connector = client_config(&registry_id).unwrap();
        let (client_tcp, server_tcp) = tokio::io::duplex(4096);
        let server_acceptor = acceptor.clone();
        let server = tokio::spawn(async move { server_acceptor.accept(server_tcp).await });
        let client = connector.connect(ServerName::try_from("localhost").unwrap(), client_tcp);
        let (client_stream, server_stream) =
            tokio::try_join!(client, async { server.await.unwrap() })
                .expect("handshake with the old certificate under the right pin");
        assert_eq!(client_stream.get_ref().1.alpn_protocol(), Some(ALPN_V2));
        check_alpn(server_stream.get_ref().1.alpn_protocol()).unwrap();
        let client_exporter = exporter_secret_client(client_stream.get_ref().1).unwrap();
        let server_exporter = exporter_secret_server(server_stream.get_ref().1).unwrap();
        assert_eq!(client_exporter, server_exporter);

        // The wrong pin (another RFC key): the handshake fails.
        let wrong_pin = compat_bytes::<32>(COMPAT_OWNER_ID);
        let connector = client_config(&wrong_pin).unwrap();
        let (client_tcp, server_tcp) = tokio::io::duplex(4096);
        let server_acceptor = acceptor.clone();
        let server = tokio::spawn(async move { server_acceptor.accept(server_tcp).await });
        let client = connector.connect(ServerName::try_from("localhost").unwrap(), client_tcp);
        let outcome = tokio::try_join!(client, async { server.await.unwrap() });
        assert!(outcome.is_err(), "the wrong pin must fail the handshake");
    }
}

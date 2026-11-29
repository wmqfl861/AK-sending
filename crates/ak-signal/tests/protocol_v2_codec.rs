//! Control protocol v2 codec tests (A1).
//!
//! Contract under test: `docs/contracts/protocol-v2.md` (byte-identical to
//! `docs/plans/pairing-code-plan-part2.md` A.4). Locks, per the A1 gate:
//!
//! - every variant round-trips through both the plain and the
//!   direction-aware encode/decode paths;
//! - every per-tag payload budget equals the frozen table (payload bytes,
//!   header excluded), with exact-full and one-over boundaries;
//! - the type-byte set is closed — all 256 values enumerated, same for
//!   `PeerSignal` sub-tags;
//! - every variant rejects truncation (every strict prefix) and trailing
//!   bytes, undefined closed-enum values, port-0 candidates, bad state
//!   filters and out-of-range limits;
//! - direction legality (contract section 8) is refused by the codec, not
//!   just documented — including the server-only origin of `SameEgress`;
//! - the all-zero paging sentinels round-trip as first-class values.

use std::net::SocketAddr;

use ak_signal::protocol_v2::{
    self as v2, AbortReason, CtrlFrame, CtrlMessage, DecodeError, Direction, EncodeError,
    EndpointBlob, ErrorScope, InviteState, InviteSummary, PairProof, PairingState, PeerSignal,
    RedeemRequest, Role, StateFilter, CURSOR_END, CURSOR_START, ENDPOINT_BLOB_MAX_BYTES,
    EXT_ENDPOINT_FLAG, EXT_MAX_REDEEMS_FLAG, HEADER_LEN, MAX_FRAME_BYTES, MAX_PAYLOAD_BYTES,
    VERSION,
};

// ---- helpers -------------------------------------------------------------

fn addr(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

/// IPv6 candidate `i`: the largest per-item encoding (19 bytes).
fn v6(i: u16) -> SocketAddr {
    addr(&format!("[2001:db8::{i:x}]:{}", 1024 + i))
}

fn summary(i: u8) -> InviteSummary {
    InviteSummary {
        code_id: [i; 16],
        state: InviteState::Active,
        created_ms: 1_000 + u64::from(i),
        expires_ms: 0,
        revision: u64::from(i),
    }
}

fn proof(seed: u8) -> PairProof {
    PairProof {
        mac: [seed; 32],
        signature: [seed + 1; 64],
    }
}

fn redeem(seed: u8) -> RedeemRequest {
    RedeemRequest {
        request_id: [seed; 16],
        lookup_digest: [seed + 1; 32],
        redeemer_nonce: [seed + 2; 32],
        deadline_ms: u64::MAX,
        request_mac: [seed + 3; 32],
        signature: [seed + 4; 64],
    }
}

/// One maximal sample per variant (32 total — G6 added the ServerInfo pair): longest strings, fullest
/// arrays, extreme integers, so the closed-set sweep also stresses budgets.
fn all_variants() -> Vec<CtrlMessage> {
    let max_candidates: Vec<SocketAddr> = (0..v2::MAX_CANDIDATES as u16).map(v6).collect();
    let max_entries: Vec<InviteSummary> = (0..v2::MAX_INVITE_ENTRIES as u8).map(summary).collect();
    vec![
        CtrlMessage::Hello {
            version: 2,
            device_id: [0x01; 32],
            name: "n".repeat(v2::MAX_NAME_BYTES),
            timestamp_ms: u64::MAX,
            challenge: [0x07; 32],
            signature: [0x09; 64],
        },
        CtrlMessage::Welcome {
            session_ttl_secs: u32::MAX,
            capabilities: u32::MAX,
        },
        CtrlMessage::Register {
            candidates: max_candidates.clone(),
        },
        CtrlMessage::ConnectRequest {
            request_id: [0x02; 16],
            target: [0x03; 32],
            pairing_id: [0x04; 16],
            code_id: [0x05; 16],
            connection_id: [0x06; 16],
        },
        CtrlMessage::SessionOpened {
            session: [0x01; 16],
            peer: [0x02; 32],
            pairing_id: [0x03; 16],
            code_id: [0x04; 16],
            connection_id: [0x05; 16],
            expires_ms: u64::MAX,
        },
        CtrlMessage::Signal {
            session: [0x01; 16],
            signal: PeerSignal::Candidates(max_candidates.clone()),
        },
        CtrlMessage::Cancel {
            session: [0x08; 16],
        },
        CtrlMessage::ServerError {
            code: u16::MAX,
            message: "e".repeat(v2::MAX_ERROR_BYTES),
        },
        CtrlMessage::AuthChallenge {
            registry_id: [0x01; 32],
            nonce: [0x02; 32],
            expires_ms: u64::MAX,
        },
        CtrlMessage::InviteClaim {
            request_id: [0x0A; 16],
            lookup_digest: [0x0B; 32],
            ttl_secs: u32::MAX,
        },
        CtrlMessage::InviteClaimed {
            request_id: [0x0A; 16],
            code_id: [0x0C; 16],
            created_ms: 42,
            expires_ms: 0,
            revision: u64::MAX,
        },
        CtrlMessage::InviteList {
            request_id: [0x0D; 16],
            cursor: CURSOR_START,
            limit: v2::MAX_INVITE_LIMIT,
            state_filter: StateFilter::ALL,
        },
        CtrlMessage::InviteListPage {
            request_id: [0x0D; 16],
            next_cursor: CURSOR_END,
            entries: max_entries,
        },
        CtrlMessage::InviteRevoke {
            request_id: [0x0E; 16],
            code_id: [0x0F; 16],
            expected_revision: u64::MAX,
        },
        CtrlMessage::InviteRevoked {
            request_id: [0x0E; 16],
            code_id: [0x0F; 16],
            revision: 7,
            revoked_ms: 99,
        },
        CtrlMessage::InviteRedeem(redeem(0x10)),
        CtrlMessage::InviteRedeemPending {
            request_id: [0x10; 16],
            pairing_id: [0x11; 16],
            deadline_ms: u64::MAX,
        },
        CtrlMessage::InviteRedeemOffered {
            code_id: [0x12; 16],
            code_revision: u64::MAX,
            pairing_id: [0x13; 16],
            redeemer_device_id: [0x14; 32],
            redeem: redeem(0x15),
        },
        CtrlMessage::PairChallenge {
            transcript: [0xAA; v2::message::TRANSCRIPT_BYTES],
            owner_proof: proof(1),
        },
        CtrlMessage::PairProof {
            pairing_id: [0x14; 16],
            transcript_digest: [0xCC; 32],
            redeemer_proof: proof(3),
        },
        CtrlMessage::PairPrepared {
            pairing_id: [0x15; 16],
            transcript_digest: [0xDD; 32],
            signature: [0x0D; 64],
        },
        CtrlMessage::PairCommit {
            transcript: [0xBB; v2::message::TRANSCRIPT_BYTES],
            owner_proof: proof(5),
            redeemer_proof: proof(7),
            owner_prepared_signature: [0x0E; 64],
            redeemer_prepared_signature: [0x0F; 64],
            commit_revision: u64::MAX,
        },
        CtrlMessage::PairApplied {
            pairing_id: [0x17; 16],
            transcript_digest: [0xEE; 32],
            commit_revision: u64::MAX,
            signature: [0x1E; 64],
        },
        CtrlMessage::PairReady {
            pairing_id: [0x18; 16],
            transcript_digest: [0x99; 32],
            commit_revision: u64::MAX,
            owner_applied_signature: [0x2A; 64],
            redeemer_applied_signature: [0x2B; 64],
        },
        CtrlMessage::PairStatusQuery {
            request_id: [0x19; 16],
            pairing_id: [0x1A; 16],
        },
        CtrlMessage::PairStatusReply {
            request_id: [0x19; 16],
            pairing_id: [0x1A; 16],
            state: PairingState::Ready,
            commit_revision: u64::MAX,
            deadline_ms: u64::MAX,
        },
        CtrlMessage::PairAbort {
            request_id: [0x1B; 16],
            pairing_id: [0x1C; 16],
            reason: AbortReason::OwnerOffline,
        },
        CtrlMessage::PairError {
            request_id: [0x1C; 16],
            scope: ErrorScope::Pairing,
            object_id: [0x2C; 16],
            code: v2::PAIR_UNAVAILABLE,
            retry_after_ms: 5_000,
        },
        CtrlMessage::Ping { nonce: [0x1D; 16] },
        CtrlMessage::Pong { nonce: [0x1E; 16] },
        CtrlMessage::ServerInfoRequest,
        CtrlMessage::ServerInfo {
            revision: "r".repeat(v2::message::MAX_REVISION_BYTES),
        },
    ]
}

fn encode(message: &CtrlMessage) -> Vec<u8> {
    let mut out = Vec::new();
    CtrlFrame::new(message.clone())
        .try_encode(&mut out)
        .unwrap();
    out
}

/// Round-trip through all four paths: plain encode/decode and the
/// direction-aware pair with the one legal sender.
fn roundtrip(message: CtrlMessage) {
    let original = CtrlFrame::new(message);
    let mut bytes = Vec::new();
    original.try_encode(&mut bytes).unwrap();
    assert!(bytes.len() <= MAX_FRAME_BYTES, "frame over hard cap");
    assert_eq!(bytes[0], VERSION);
    let payload_len = (bytes.len() - HEADER_LEN) as u16;
    assert_eq!(&bytes[2..4], &payload_len.to_be_bytes());
    assert_eq!(CtrlFrame::decode(&bytes).unwrap(), original);

    let sender = if original.message.allows_sender(Role::Client) {
        Role::Client
    } else {
        Role::Server
    };
    let mut directed = Vec::new();
    original.try_encode_as(sender, &mut directed).unwrap();
    assert_eq!(directed, bytes);
    assert_eq!(
        CtrlFrame::decode_as(&bytes, sender.opposite()).unwrap(),
        original
    );
}

/// Raw v2 frame with an arbitrary payload, bypassing encode.
fn wrap(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![VERSION, ty];
    v.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

/// The contract's frozen direction table (section 8), by type byte.
fn expected_direction(ty: u8) -> Direction {
    match ty {
        0x01 | 0x03 | 0x04 | 0x07 | 0x0A | 0x0C | 0x0E | 0x10 | 0x15 | 0x17 | 0x19 | 0x1B
        | 0x1D | 0x1F => Direction::ClientToServer,
        0x02 | 0x05 | 0x08 | 0x09 | 0x0B | 0x0D | 0x0F | 0x11 | 0x12 | 0x16 | 0x18 | 0x1A
        | 0x1C | 0x1E | 0x20 => Direction::ServerToClient,
        0x06 | 0x13 | 0x14 => Direction::Both,
        other => panic!("type byte {other:#04x} not in the closed set"),
    }
}

// ---- roundtrips ----------------------------------------------------------

#[test]
fn roundtrip_hello() {
    roundtrip(CtrlMessage::Hello {
        version: 2,
        device_id: [1; 32],
        name: String::new(),
        timestamp_ms: 42,
        challenge: [5; 32],
        signature: [2; 64],
    });
    roundtrip(CtrlMessage::Hello {
        version: 2,
        device_id: [9; 32],
        name: "n".repeat(v2::MAX_NAME_BYTES),
        timestamp_ms: u64::MAX,
        challenge: [0xA5; 32],
        signature: [7; 64],
    });
}

#[test]
fn roundtrip_welcome() {
    roundtrip(CtrlMessage::Welcome {
        session_ttl_secs: 120,
        capabilities: 0,
    });
    roundtrip(CtrlMessage::Welcome {
        session_ttl_secs: u32::MAX,
        capabilities: u32::MAX,
    });
}

#[test]
fn roundtrip_register() {
    roundtrip(CtrlMessage::Register { candidates: vec![] });
    roundtrip(CtrlMessage::Register {
        candidates: vec![
            addr("192.168.1.2:5000"),
            addr("[2001:db8::1]:5001"),
            addr("127.0.0.1:65535"),
            addr("[::1]:1"),
        ],
    });
    roundtrip(CtrlMessage::Register {
        candidates: (0..v2::MAX_CANDIDATES as u16).map(v6).collect(),
    });
}

#[test]
fn roundtrip_connect_request() {
    roundtrip(CtrlMessage::ConnectRequest {
        request_id: [1; 16],
        target: [2; 32],
        pairing_id: [3; 16],
        code_id: [4; 16],
        connection_id: [5; 16],
    });
}

#[test]
fn roundtrip_session_opened() {
    roundtrip(CtrlMessage::SessionOpened {
        session: [3; 16],
        peer: [6; 32],
        pairing_id: [7; 16],
        code_id: [8; 16],
        connection_id: [9; 16],
        expires_ms: u64::MAX,
    });
}

#[test]
fn roundtrip_signal_all_kinds() {
    roundtrip(CtrlMessage::Signal {
        session: [3; 16],
        signal: PeerSignal::Candidates(vec![addr("10.1.2.3:9000"), addr("[fe80::1]:9001")]),
    });
    roundtrip(CtrlMessage::Signal {
        session: [3; 16],
        signal: PeerSignal::PunchAt {
            epoch_unix_ms: u64::MAX,
            nonce: [9; 8],
        },
    });
    roundtrip(CtrlMessage::Signal {
        session: [3; 16],
        signal: PeerSignal::Bye,
    });
    roundtrip(CtrlMessage::Signal {
        session: [3; 16],
        signal: PeerSignal::SameEgress,
    });
}

#[test]
fn roundtrip_cancel() {
    roundtrip(CtrlMessage::Cancel { session: [8; 16] });
}

#[test]
fn roundtrip_server_error() {
    roundtrip(CtrlMessage::ServerError {
        code: 3,
        message: "rate limited".to_string(),
    });
    roundtrip(CtrlMessage::ServerError {
        code: u16::MAX,
        message: "e".repeat(v2::MAX_ERROR_BYTES),
    });
}

#[test]
fn roundtrip_auth_challenge() {
    roundtrip(CtrlMessage::AuthChallenge {
        registry_id: [0x51; 32],
        nonce: [0x52; 32],
        expires_ms: u64::MAX,
    });
}

#[test]
fn roundtrip_invite_claim_and_claimed() {
    roundtrip(CtrlMessage::InviteClaim {
        request_id: [1; 16],
        lookup_digest: [2; 32],
        ttl_secs: 0, // long-lived
    });
    roundtrip(CtrlMessage::InviteClaim {
        request_id: [1; 16],
        lookup_digest: [2; 32],
        ttl_secs: 86_400,
    });
    roundtrip(CtrlMessage::InviteClaimed {
        request_id: [1; 16],
        code_id: [3; 16],
        created_ms: 1_000,
        expires_ms: 0, // 0 = long-lived
        revision: 1,
    });
}

#[test]
fn roundtrip_invite_list() {
    for (cursor, limit, filter) in [
        (CURSOR_START, 1, StateFilter::ACTIVE),
        ([0x77u8; 16], v2::MAX_INVITE_LIMIT, StateFilter::ALL),
        ([0x77u8; 16], 16, StateFilter::REVOKED),
        ([0x77u8; 16], 32, StateFilter::EXPIRED),
        ([0x77u8; 16], 32, StateFilter::from_bits(0).unwrap()),
        ([0x77u8; 16], 32, StateFilter::from_bits(0x03).unwrap()),
    ] {
        roundtrip(CtrlMessage::InviteList {
            request_id: [0x0C; 16],
            cursor,
            limit,
            state_filter: filter,
        });
    }
}

#[test]
fn roundtrip_invite_list_page() {
    roundtrip(CtrlMessage::InviteListPage {
        request_id: [1; 16],
        next_cursor: CURSOR_END,
        entries: vec![],
    });
    roundtrip(CtrlMessage::InviteListPage {
        request_id: [1; 16],
        next_cursor: [0x31; 16],
        entries: vec![summary(1), summary(2)],
    });
    let mut all_states = Vec::new();
    for (i, state) in [
        InviteState::Active,
        InviteState::Revoked,
        InviteState::Expired,
    ]
    .into_iter()
    .enumerate()
    {
        all_states.push(InviteSummary {
            code_id: [i as u8; 16],
            state,
            created_ms: u64::MAX,
            expires_ms: u64::MAX,
            revision: u64::MAX,
        });
    }
    roundtrip(CtrlMessage::InviteListPage {
        request_id: [1; 16],
        next_cursor: CURSOR_END,
        entries: all_states,
    });
    roundtrip(CtrlMessage::InviteListPage {
        request_id: [1; 16],
        next_cursor: CURSOR_END,
        entries: (0..v2::MAX_INVITE_ENTRIES as u8).map(summary).collect(),
    });
}

#[test]
fn roundtrip_invite_revoke_and_revoked() {
    roundtrip(CtrlMessage::InviteRevoke {
        request_id: [1; 16],
        code_id: [2; 16],
        expected_revision: u64::MAX,
    });
    roundtrip(CtrlMessage::InviteRevoked {
        request_id: [1; 16],
        code_id: [2; 16],
        revision: 8,
        revoked_ms: 123_456,
    });
}

#[test]
fn roundtrip_invite_redeem_family() {
    let request = redeem(0x10);
    roundtrip(CtrlMessage::InviteRedeem(request.clone()));
    roundtrip(CtrlMessage::InviteRedeemPending {
        request_id: request.request_id,
        pairing_id: [0x21; 16],
        deadline_ms: u64::MAX,
    });
    let offered = CtrlMessage::InviteRedeemOffered {
        code_id: [0x22; 16],
        code_revision: 4,
        pairing_id: [0x23; 16],
        redeemer_device_id: [0x24; 32],
        redeem: request,
    };
    roundtrip(offered);
}

#[test]
fn roundtrip_pair_challenge_and_proof() {
    roundtrip(CtrlMessage::PairChallenge {
        transcript: [0xAB; v2::message::TRANSCRIPT_BYTES],
        owner_proof: proof(0x31),
    });
    roundtrip(CtrlMessage::PairProof {
        pairing_id: [0x32; 16],
        transcript_digest: [0x33; 32],
        redeemer_proof: proof(0x34),
    });
}

#[test]
fn roundtrip_pair_prepared_applied_ready() {
    roundtrip(CtrlMessage::PairPrepared {
        pairing_id: [1; 16],
        transcript_digest: [2; 32],
        signature: [3; 64],
    });
    roundtrip(CtrlMessage::PairApplied {
        pairing_id: [1; 16],
        transcript_digest: [2; 32],
        commit_revision: 9,
        signature: [3; 64],
    });
    roundtrip(CtrlMessage::PairReady {
        pairing_id: [1; 16],
        transcript_digest: [2; 32],
        commit_revision: u64::MAX,
        owner_applied_signature: [4; 64],
        redeemer_applied_signature: [5; 64],
    });
}

#[test]
fn roundtrip_pair_commit() {
    roundtrip(CtrlMessage::PairCommit {
        transcript: [0xCD; v2::message::TRANSCRIPT_BYTES],
        owner_proof: proof(1),
        redeemer_proof: proof(2),
        owner_prepared_signature: [3; 64],
        redeemer_prepared_signature: [4; 64],
        commit_revision: u64::MAX,
    });
}

/// Z-N7 pins the frame its endpoint rule reasons about: a `PairCommit`
/// without an extension is exactly the frozen 588-byte frame — the 4-byte
/// header, then the 584-byte payload field by field — so a codec change
/// cannot hide behind a round-trip that still agrees with itself. Every
/// field carries its own byte pattern: equal neighbours or an all-`FF`
/// integer would let a swapped field or a reversed byte order pass.
#[test]
fn pair_commit_wire_layout_byte_exact() {
    // One byte value per field, none shared with a neighbour.
    let transcript = [0xA1u8; v2::message::TRANSCRIPT_BYTES];
    let owner_proof = PairProof {
        mac: [0xB2; 32],
        signature: [0xC3; 64],
    };
    let redeemer_proof = PairProof {
        mac: [0xD4; 32],
        signature: [0xE5; 64],
    };
    let owner_prepared_signature = [0xF6; 64];
    let redeemer_prepared_signature = [0x17; 64];
    let commit_revision = 0x0102_0304_0506_0708u64;
    let original = CtrlFrame::new(CtrlMessage::PairCommit {
        transcript,
        owner_proof: owner_proof.clone(),
        redeemer_proof: redeemer_proof.clone(),
        owner_prepared_signature,
        redeemer_prepared_signature,
        commit_revision,
    });

    let mut bytes = Vec::new();
    original.try_encode_as(Role::Server, &mut bytes).unwrap();

    let mut expected = vec![
        // version 2, type 0x16 (`PairCommit`), payload length 584,
        // big-endian.
        0x02, 0x16, 0x02, 0x48,
    ];
    expected.extend_from_slice(&transcript);
    expected.extend_from_slice(&owner_proof.mac);
    expected.extend_from_slice(&owner_proof.signature);
    expected.extend_from_slice(&redeemer_proof.mac);
    expected.extend_from_slice(&redeemer_proof.signature);
    expected.extend_from_slice(&owner_prepared_signature);
    expected.extend_from_slice(&redeemer_prepared_signature);
    // `commit_revision`, 0x0102030405060708, most significant byte first.
    expected.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);

    assert_eq!(bytes, expected);
    assert_eq!(bytes.len() - HEADER_LEN, 584);
    assert!(bytes.len() - HEADER_LEN <= v2::message::PAIR_COMMIT_PAYLOAD);
    assert_eq!(CtrlFrame::decode(&expected).unwrap(), original);

    // The sample really tells those apart: the revision with its byte
    // order reversed, and the two Prepared signatures swapped, each decode
    // to something other than the original frame.
    let tail = expected.len() - 8;
    let mut reversed = expected.clone();
    reversed[tail..].reverse();
    assert_ne!(CtrlFrame::decode(&reversed).unwrap(), original);
    let mut swapped = expected.clone();
    let first = tail - 128;
    swapped[first..tail].rotate_left(64);
    assert_ne!(CtrlFrame::decode(&swapped).unwrap(), original);
}

#[test]
fn roundtrip_pair_status_and_abort_all_enum_values() {
    for state in [
        PairingState::Pending,
        PairingState::Prepared,
        PairingState::Committed,
        PairingState::Applied,
        PairingState::Ready,
        PairingState::Aborted,
    ] {
        roundtrip(CtrlMessage::PairStatusReply {
            request_id: [1; 16],
            pairing_id: [2; 16],
            state,
            commit_revision: 5,
            deadline_ms: 6,
        });
    }
    roundtrip(CtrlMessage::PairStatusQuery {
        request_id: [1; 16],
        pairing_id: [2; 16],
    });
    for reason in [
        AbortReason::Unspecified,
        AbortReason::User,
        AbortReason::Expired,
        AbortReason::Protocol,
        AbortReason::OwnerOffline,
        AbortReason::Revoked,
    ] {
        roundtrip(CtrlMessage::PairAbort {
            request_id: [1; 16],
            pairing_id: [2; 16],
            reason,
        });
    }
}

#[test]
fn roundtrip_pair_error_all_scopes() {
    for scope in [
        ErrorScope::None,
        ErrorScope::Request,
        ErrorScope::Code,
        ErrorScope::Pairing,
        ErrorScope::Connection,
        ErrorScope::Session,
    ] {
        roundtrip(CtrlMessage::PairError {
            request_id: [1; 16],
            scope,
            object_id: [2; 16],
            code: v2::RATE_LIMITED,
            retry_after_ms: 250,
        });
    }
}

#[test]
fn roundtrip_ping_pong() {
    roundtrip(CtrlMessage::Ping { nonce: [0x11; 16] });
    roundtrip(CtrlMessage::Pong { nonce: [0x22; 16] });
}

// ---- closed set + budget table -------------------------------------------

#[test]
fn all_variants_roundtrip_closed_set() {
    let samples = all_variants();
    let mut seen: Vec<u8> = samples.iter().map(|m| m.type_byte()).collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 32, "one sample per variant expected");
    assert_eq!(seen.first(), Some(&0x01));
    assert_eq!(seen.last(), Some(&0x20));
    for message in samples {
        let ty = message.type_byte();
        assert!((0x01..=0x20).contains(&ty), "type byte outside legal set");
        roundtrip(message);
    }
}

/// Every per-tag payload budget from the contract tables, byte-locked
/// (payload only, 4-byte header excluded; variable messages at max fields).
#[test]
fn budget_table_locked() {
    use v2::message as m;
    let expected: &[(u8, usize)] = &[
        (0x01, m::HELLO_MAX_PAYLOAD),
        (0x02, m::WELCOME_PAYLOAD),
        (0x03, m::REGISTER_MAX_PAYLOAD),
        (0x04, m::CONNECT_REQUEST_PAYLOAD),
        (0x05, m::SESSION_OPENED_PAYLOAD),
        (0x06, m::SIGNAL_MAX_PAYLOAD),
        (0x07, m::CANCEL_PAYLOAD),
        (0x08, m::SERVER_ERROR_MAX_PAYLOAD),
        (0x09, m::AUTH_CHALLENGE_PAYLOAD),
        (0x0A, m::INVITE_CLAIM_PAYLOAD),
        (0x0B, m::INVITE_CLAIMED_PAYLOAD),
        (0x0C, m::INVITE_LIST_PAYLOAD),
        (0x0D, m::INVITE_LIST_PAGE_MAX_PAYLOAD),
        (0x0E, m::INVITE_REVOKE_PAYLOAD),
        (0x0F, m::INVITE_REVOKED_PAYLOAD),
        (0x10, m::INVITE_REDEEM_PAYLOAD),
        (0x11, m::INVITE_REDEEM_PENDING_PAYLOAD),
        (0x12, m::INVITE_REDEEM_OFFERED_PAYLOAD),
        (0x13, m::PAIR_CHALLENGE_PAYLOAD),
        (0x14, m::PAIR_PROOF_PAYLOAD),
        (0x15, m::PAIR_PREPARED_PAYLOAD),
        (0x16, m::PAIR_COMMIT_PAYLOAD),
        (0x17, m::PAIR_APPLIED_PAYLOAD),
        (0x18, m::PAIR_READY_PAYLOAD),
        (0x19, m::PAIR_STATUS_QUERY_PAYLOAD),
        (0x1A, m::PAIR_STATUS_REPLY_PAYLOAD),
        (0x1B, m::PAIR_ABORT_PAYLOAD),
        (0x1C, m::PAIR_ERROR_PAYLOAD),
        (0x1D, m::PING_PAYLOAD),
        (0x1E, m::PONG_PAYLOAD),
        (0x1F, m::SERVER_INFO_REQUEST_PAYLOAD),
        (0x20, m::SERVER_INFO_MAX_PAYLOAD),
    ];
    // The frozen numbers themselves, independent of the module constants.
    // Wave-28: the four extended tags (0x0A/0x10/0x12/0x16) grew by the
    // optional trailing extension section (flags+u16 len+512-byte blob,
    // claim additionally u32 max_redeems); every other tag is unchanged.
    // G6 §6a added 0x1F (empty request) / 0x20 (2+32 revision answer).
    let frozen: &[(u8, usize)] = &[
        (0x01, 204),
        (0x02, 8),
        (0x03, 305),
        (0x04, 96),
        (0x05, 104),
        (0x06, 322),
        (0x07, 16),
        (0x08, 132),
        (0x09, 72),
        (0x0A, 571),
        (0x0B, 56),
        (0x0C, 34),
        (0x0D, 1345),
        (0x0E, 40),
        (0x0F, 48),
        (0x10, 699),
        (0x11, 40),
        (0x12, 771),
        (0x13, 352),
        (0x14, 144),
        (0x15, 112),
        (0x16, 1099),
        (0x17, 120),
        (0x18, 184),
        (0x19, 32),
        (0x1A, 49),
        (0x1B, 34),
        (0x1C, 39),
        (0x1D, 16),
        (0x1E, 16),
        (0x1F, 0),
        (0x20, 34),
    ];
    for ((ty, constant), (_, number)) in expected.iter().zip(frozen) {
        assert_eq!(constant, number, "budget constant drift for tag {ty:#04x}");
    }
    // The four extended tags hit their budgets with a full extension
    // section (512-byte blob, claim with max_redeems); the frozen 26
    // legacy shapes are exact as before.
    let blob = EndpointBlob(vec![0xE5; v2::ENDPOINT_BLOB_MAX_BYTES]);
    let extended: Vec<(u8, CtrlFrame)> = vec![
        (
            0x0A,
            CtrlFrame::new(CtrlMessage::InviteClaim {
                request_id: [0x0A; 16],
                lookup_digest: [0x0B; 32],
                ttl_secs: u32::MAX,
            })
            .with_endpoint(blob.clone())
            .with_max_redeems(u32::MAX),
        ),
        (
            0x10,
            CtrlFrame::new(CtrlMessage::InviteRedeem(redeem(0x10))).with_endpoint(blob.clone()),
        ),
        (
            0x12,
            CtrlFrame::new(CtrlMessage::InviteRedeemOffered {
                code_id: [0x12; 16],
                code_revision: u64::MAX,
                pairing_id: [0x13; 16],
                redeemer_device_id: [0x14; 32],
                redeem: redeem(0x15),
            })
            .with_endpoint(blob.clone()),
        ),
        (
            0x16,
            CtrlFrame::new(CtrlMessage::PairCommit {
                transcript: [0xBB; v2::message::TRANSCRIPT_BYTES],
                owner_proof: proof(5),
                redeemer_proof: proof(7),
                owner_prepared_signature: [0x0E; 64],
                redeemer_prepared_signature: [0x0F; 64],
                commit_revision: u64::MAX,
            })
            .with_endpoint(blob.clone()),
        ),
    ];
    for (ty, frame) in extended {
        let mut bytes = Vec::new();
        frame.try_encode(&mut bytes).unwrap();
        let budget = frozen
            .iter()
            .find(|(t, _)| *t == ty)
            .map(|(_, b)| *b)
            .unwrap();
        assert_eq!(
            bytes.len() - HEADER_LEN,
            budget,
            "tag {ty:#04x}: maximal extended sample must hit its budget exactly"
        );
        assert!(bytes.len() <= MAX_FRAME_BYTES);
    }
    for message in all_variants() {
        let ty = message.type_byte();
        let bytes = encode(&message);
        let budget = frozen
            .iter()
            .find(|(t, _)| *t == ty)
            .map(|(_, b)| *b)
            .unwrap();
        if matches!(ty, 0x0A | 0x10 | 0x12 | 0x16) {
            // Legacy shape of an extended tag: exactly the pre-wave-28 size.
            let legacy = match ty {
                0x0A => 52,
                0x10 => 184,
                0x12 => 256,
                _ => 584,
            };
            assert_eq!(bytes.len() - HEADER_LEN, legacy);
            continue;
        }
        assert_eq!(
            bytes.len() - HEADER_LEN,
            budget,
            "tag {ty:#04x}: maximal sample must hit its budget exactly"
        );
        assert!(bytes.len() <= MAX_FRAME_BYTES);
    }
}

#[test]
fn frame_constants_and_header_layout() {
    assert_eq!(VERSION, 2);
    assert_eq!(HEADER_LEN, 4);
    assert_eq!(MAX_FRAME_BYTES, 4096);
    assert_eq!(MAX_PAYLOAD_BYTES, 4092);
    let bytes = encode(&CtrlMessage::Welcome {
        session_ttl_secs: 7,
        capabilities: 9,
    });
    assert_eq!(
        &bytes,
        &[VERSION, 0x02, 0, 8]
            .iter()
            .chain(7u32.to_be_bytes().iter())
            .chain(9u32.to_be_bytes().iter())
            .copied()
            .collect::<Vec<u8>>()
    );
}

/// Byte-exact Hello layout including the v2-only `challenge` field, with a
/// multi-byte-UTF-8 name to prove the length prefix counts bytes.
#[test]
fn hello_wire_layout_byte_exact() {
    let name = "手机-📱";
    let message = CtrlMessage::Hello {
        version: 2,
        device_id: [0x11; 32],
        name: name.to_string(),
        timestamp_ms: 0x1122_3344_5566_7788,
        challenge: [0x77; 32],
        signature: [0x88; 64],
    };
    let bytes = encode(&message);
    let mut expected = Vec::new();
    expected.extend_from_slice(&2u16.to_be_bytes());
    expected.extend_from_slice(&[0x11; 32]);
    expected.extend_from_slice(&(name.len() as u16).to_be_bytes());
    expected.extend_from_slice(name.as_bytes());
    expected.extend_from_slice(&0x1122_3344_5566_7788u64.to_be_bytes());
    expected.extend_from_slice(&[0x77; 32]);
    expected.extend_from_slice(&[0x88; 64]);
    assert_eq!(bytes[1], 0x01);
    assert_eq!(&bytes[HEADER_LEN..], &expected);
    // The challenge sits exactly where the contract says: after timestamp.
    let challenge_at = 2 + 32 + 2 + name.len() + 8;
    assert_eq!(&expected[challenge_at..challenge_at + 32], &[0x77; 32]);
}

// ---- frozen compatibility samples (RUSTSEC-2026-0620) --------------------
//
// Every frame that carries an Ed25519 signature, with the bytes the OLD
// dependency set (ed25519-dalek 2.2.0) produced on 2026-11-30 for public
// inputs: RFC 8032 §7.1 TEST 1 as the owner device, TEST 3 as the
// redeemer, TEST 2 as the registry, a synthetic invite code (`00 01 ..
// 13`) and fixed byte patterns for everything else. The signed messages
// themselves are checked in `server_v2::hello2`'s unit tests; here they
// travel in frames and go through the production verifiers
// (`hello2::verify`, `PairingRecord::verify_transcript`).

use ak_identity::invite::InviteCode;
use ak_identity::pairing_txn::{
    PairProofData, PairTranscript, PairingRecord, PairingVerifyError, VerifyExpectations,
    OWNER_PROOF_DOMAIN, REDEEMER_PROOF_DOMAIN,
};
use ak_identity::DeviceKeyPair;
use ak_signal::protocol_v2::{
    DeviceId, Mac32, Nonce32, PairingId, RequestId, Signature64, Transcript256,
};
use ak_signal::server_v2::hello2;

/// RFC 8032 §7.1 TEST 1 and TEST 3 secret keys: owner device, redeemer device.
const COMPAT_OWNER_SEED: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const COMPAT_REDEEMER_SEED: &str =
    "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7";
const COMPAT_TIMESTAMP_MS: u64 = 1_700_000_000_000;
const COMPAT_DEADLINE_MS: u64 = 1_700_000_600_000;
const COMPAT_COMMIT_REVISION: u64 = 3;
/// Context of the sample connection that the frames do not carry themselves.
const COMPAT_EXPORTER: [u8; hello2::EXPORTER_BYTES] = [0xA1; hello2::EXPORTER_BYTES];
const COMPAT_CHALLENGE: Nonce32 = [0xC3; 32];
const COMPAT_PAIRING_ID: PairingId = [0x0B; 16];
const COMPAT_REQUEST_ID: RequestId = [0x0C; 16];
const COMPAT_REDEEMER_NONCE: Nonce32 = [0x0E; 32];
const COMPAT_REQUEST_MAC: Mac32 = [0x1D; 32];

const COMPAT_REGISTRY_ID: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
const COMPAT_OWNER_ID: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const COMPAT_REDEEMER_ID: &str = "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025";
const COMPAT_LOOKUP_DIGEST: &str =
    "5142becaa11c519dba72259378ff25f09836a6e1c312ce91ce9d6e0b92eb8af3";
const COMPAT_AUTH_KEY: &str = "9e693aea432f8a2416978b2830ddcad722fd1a96465d09354b72af80b52b6faa";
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
const COMPAT_HELLO_FRAME: &str = "020100910002d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af02\
                                 1a68f707511a0005616c7068610000018bcfe56800c3c3c3c3c3c3c3c3c3c3c3\
                                 c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3a9e37a03a3cf76ee73e5ac\
                                 e632d562e01ccbb9f41453ce5315758cf89c794e94d5b6817ad9ce23c1de1dbc\
                                 e3ea4c41388091aa5efa68b603f0e4a50b75f42200";
const COMPAT_REDEEM_FRAME: &str =
    "021000b80c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c5142becaa11c519dba722593\
                                  78ff25f09836a6e1c312ce91ce9d6e0b92eb8af30e0e0e0e0e0e0e0e0e0e0e0e\
                                  0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0000018bcfee8fc01d1d1d1d\
                                  1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1dcb575718\
                                  7ace5422c9b6092e7fd7e937fb8252383e7253ca4581066d5768ebd24e146f19\
                                  a51539b96bcb350ef11c90ac53dcdc85bb2d18d6671950c5e6ffb908";
const COMPAT_PAIR_CHALLENGE_FRAME: &str = "021301603d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f1\
                                          2af4660c0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a00000000000000070b0b0b0b\
                                          0b0b0b0b0b0b0b0b0b0b0b0b0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c5142beca\
                                          a11c519dba72259378ff25f09836a6e1c312ce91ce9d6e0b92eb8af3d75a9801\
                                          82b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511afc51cd8e\
                                          6218a1a38da47ed00230f0580816ed13ba3303ac5deb9115489080250d0d0d0d\
                                          0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0e0e0e0e\
                                          0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e000003bb\
                                          2cc3d8007868cb45f149caf27516e9a2d5d2d6237ba20a329e32e5af526aa0ba\
                                          5e6560fa90ed8a031f2367ea5f429c947be67a9de8b82abbb67ebb8d8be81036\
                                          2008db219ef9785adde521aed5447199ce8d2647ff30afed69ae8c99ec452ff3\
                                          88a13807";
const COMPAT_PAIR_PROOF_FRAME: &str = "021400900b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b8b076882846c0f0d3a740a16\
                                      22187b8290c5f038a42545800d2eec9f99c46be0a188ee6f5c56b611fd00d1c5\
                                      4007c6953231a9ab298f956899f5b1b90eb60d60f1c30b3265497aa346150e25\
                                      99fc2c2f1d6d06026048ec3a57871128abbea43502b54293d9142462f3695697\
                                      6935b3768a58d09963d763c3e54d6c3631ba3406";
const COMPAT_OWNER_PREPARED_FRAME: &str = "021500700b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b8b076882846c0f0d3a740a16\
                                          22187b8290c5f038a42545800d2eec9f99c46be01cfacfd0feba6c2e71ffefb7\
                                          62eb226990e222cd53ce282c8db5507f656ca9e723863750d32f275eb66abc14\
                                          d370d56c4f409df47b226e8b39b3c8daf5f27e06";
const COMPAT_REDEEMER_PREPARED_FRAME: &str = "021500700b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b8b076882846c0f0d3a740a16\
                                             22187b8290c5f038a42545800d2eec9f99c46be00de3720fa2a983094fc1deaa\
                                             1535d2bbdaf7d5a068555e89fa7a792706e0da904094ba96120ec21030a8c44e\
                                             d58e3ccc5f79255d8135e84e9298ddbf84cc0001";
const COMPAT_PAIR_COMMIT_FRAME: &str = "021602483d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f1\
                                       2af4660c0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a00000000000000070b0b0b0b\
                                       0b0b0b0b0b0b0b0b0b0b0b0b0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c5142beca\
                                       a11c519dba72259378ff25f09836a6e1c312ce91ce9d6e0b92eb8af3d75a9801\
                                       82b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511afc51cd8e\
                                       6218a1a38da47ed00230f0580816ed13ba3303ac5deb9115489080250d0d0d0d\
                                       0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0e0e0e0e\
                                       0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e000003bb\
                                       2cc3d8007868cb45f149caf27516e9a2d5d2d6237ba20a329e32e5af526aa0ba\
                                       5e6560fa90ed8a031f2367ea5f429c947be67a9de8b82abbb67ebb8d8be81036\
                                       2008db219ef9785adde521aed5447199ce8d2647ff30afed69ae8c99ec452ff3\
                                       88a13807a188ee6f5c56b611fd00d1c54007c6953231a9ab298f956899f5b1b9\
                                       0eb60d60f1c30b3265497aa346150e2599fc2c2f1d6d06026048ec3a57871128\
                                       abbea43502b54293d9142462f36956976935b3768a58d09963d763c3e54d6c36\
                                       31ba34061cfacfd0feba6c2e71ffefb762eb226990e222cd53ce282c8db5507f\
                                       656ca9e723863750d32f275eb66abc14d370d56c4f409df47b226e8b39b3c8da\
                                       f5f27e060de3720fa2a983094fc1deaa1535d2bbdaf7d5a068555e89fa7a7927\
                                       06e0da904094ba96120ec21030a8c44ed58e3ccc5f79255d8135e84e9298ddbf\
                                       84cc00010000000000000003";
const COMPAT_OWNER_APPLIED_FRAME: &str = "021700780b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b8b076882846c0f0d3a740a16\
                                         22187b8290c5f038a42545800d2eec9f99c46be00000000000000003282c3b5d\
                                         60e06f090ddd48a6d8ceaa14ce0a55186d438774287f12827c78cc65167cae8a\
                                         7794e50908418973ee2e3c1c8b446ee38fd144e6256762109c53b304";
const COMPAT_REDEEMER_APPLIED_FRAME: &str = "021700780b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b8b076882846c0f0d3a740a16\
                                            22187b8290c5f038a42545800d2eec9f99c46be00000000000000003abe1dc9c\
                                            01741c56dcaa05ddc35641420985e0bf21335cea8691527ca8c3c5258cf36649\
                                            bd097b03621740ac98d3e9f8494f49e95b5a84dfe6f5600ffb41cb09";
const COMPAT_PAIR_READY_FRAME: &str = "021800b80b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b8b076882846c0f0d3a740a16\
                                      22187b8290c5f038a42545800d2eec9f99c46be00000000000000003282c3b5d\
                                      60e06f090ddd48a6d8ceaa14ce0a55186d438774287f12827c78cc65167cae8a\
                                      7794e50908418973ee2e3c1c8b446ee38fd144e6256762109c53b304abe1dc9c\
                                      01741c56dcaa05ddc35641420985e0bf21335cea8691527ca8c3c5258cf36649\
                                      bd097b03621740ac98d3e9f8494f49e95b5a84dfe6f5600ffb41cb09";

/// One frozen frame, the connection context a receiver verifies it in,
/// and the payload bytes a signature or MAC covers.
struct CompatFrame {
    what: &'static str,
    /// The role that authored the frame.
    sender: Role,
    /// The device whose key the signature must verify under. The frame's
    /// own fields do not carry it (it comes from the connection's signed
    /// Hello); `None` where the frame carries every key it needs.
    signer: Option<DeviceId>,
    frozen: &'static str,
    message: CtrlMessage,
    /// Payload byte range, relative to the payload, that a signature or a
    /// MAC covers. A flipped bit anywhere in it must not verify.
    covered: (usize, usize),
}

fn compat_unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).expect("hex digit"))
        .collect()
}

fn compat_bytes<const N: usize>(text: &str) -> [u8; N] {
    compat_unhex(text).try_into().expect("hex length")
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

/// The whole payload of a frozen frame, relative to the payload.
fn compat_whole_payload(frozen: &str) -> (usize, usize) {
    (0, compat_unhex(frozen).len() - HEADER_LEN)
}

/// The pairing transcript of the samples, as this endpoint knows it.
fn compat_attempt() -> PairTranscript {
    PairTranscript::from_bytes(&compat_bytes::<256>(COMPAT_TRANSCRIPT))
}

/// `PairingRecord::verify_transcript` on a frame's transcript and proofs,
/// against what this endpoint knows about its own attempt.
fn compat_verify_transcript(
    transcript: &Transcript256,
    owner_proof: &PairProof,
    redeemer_proof: &PairProof,
) -> Result<(), PairingVerifyError> {
    let secret: [u8; 20] = core::array::from_fn(|i| i as u8);
    let auth_key = InviteCode::from_secret(secret).auth_key();
    let attempt = compat_attempt();
    let record = PairingRecord::from_pieces(
        PairTranscript::from_bytes(transcript),
        hello2::transcript_digest(transcript),
        PairProofData {
            mac: owner_proof.mac,
            signature: owner_proof.signature,
        },
        PairProofData {
            mac: redeemer_proof.mac,
            signature: redeemer_proof.signature,
        },
    );
    record
        .verify_transcript(&VerifyExpectations {
            auth_key: &auth_key,
            expected_owner_nonce: &attempt.owner_nonce,
            expected_redeemer_nonce: &attempt.redeemer_nonce,
            now_unix_ms: COMPAT_TIMESTAMP_MS,
        })
        .map(|_verified| ())
}

/// What a receiver checks for `frame.message`, with the connection context.
fn compat_verifies(frame: &CompatFrame) -> bool {
    let registry = compat_bytes::<32>(COMPAT_REGISTRY_ID);
    let attempt = compat_attempt();
    let attempt_bytes = attempt.to_bytes();
    match &frame.message {
        CtrlMessage::Hello {
            version,
            device_id,
            name,
            timestamp_ms,
            challenge,
            signature,
        } => hello2::verify(
            device_id,
            &hello2::hello2_message(
                &registry,
                &COMPAT_EXPORTER,
                *version,
                device_id,
                name,
                *timestamp_ms,
                challenge,
            ),
            signature,
        ),
        CtrlMessage::InviteRedeem(redeem) => frame.signer.is_some_and(|redeemer| {
            hello2::verify(
                &redeemer,
                &hello2::redeem_message(
                    &registry,
                    &redeem.lookup_digest,
                    &redeemer,
                    &redeem.request_id,
                    &redeem.redeemer_nonce,
                    redeem.deadline_ms,
                    &redeem.request_mac,
                ),
                &redeem.signature,
            )
        }),
        CtrlMessage::PairPrepared {
            pairing_id,
            transcript_digest,
            signature,
        } => frame.signer.is_some_and(|signer| {
            hello2::verify(
                &signer,
                &hello2::prepared_message(pairing_id, transcript_digest),
                signature,
            )
        }),
        CtrlMessage::PairApplied {
            pairing_id,
            transcript_digest,
            commit_revision,
            signature,
        } => frame.signer.is_some_and(|signer| {
            hello2::verify(
                &signer,
                &hello2::applied_message(pairing_id, transcript_digest, *commit_revision),
                signature,
            )
        }),
        CtrlMessage::PairChallenge {
            transcript,
            owner_proof,
        } => hello2::verify(
            &attempt.owner_device_id,
            &hello2::proof_signed_message(OWNER_PROOF_DOMAIN, transcript, &owner_proof.mac),
            &owner_proof.signature,
        ),
        CtrlMessage::PairProof {
            transcript_digest,
            redeemer_proof,
            ..
        } => {
            transcript_digest == &hello2::transcript_digest(&attempt_bytes)
                && hello2::verify(
                    &attempt.redeemer_device_id,
                    &hello2::proof_signed_message(
                        REDEEMER_PROOF_DOMAIN,
                        &attempt_bytes,
                        &redeemer_proof.mac,
                    ),
                    &redeemer_proof.signature,
                )
        }
        CtrlMessage::PairCommit {
            transcript,
            owner_proof,
            redeemer_proof,
            owner_prepared_signature,
            redeemer_prepared_signature,
            ..
        } => {
            let prepared = hello2::prepared_message(
                &attempt.pairing_id,
                &hello2::transcript_digest(transcript),
            );
            compat_verify_transcript(transcript, owner_proof, redeemer_proof).is_ok()
                && hello2::verify(
                    &attempt.owner_device_id,
                    &prepared,
                    owner_prepared_signature,
                )
                && hello2::verify(
                    &attempt.redeemer_device_id,
                    &prepared,
                    redeemer_prepared_signature,
                )
        }
        CtrlMessage::PairReady {
            pairing_id,
            transcript_digest,
            commit_revision,
            owner_applied_signature,
            redeemer_applied_signature,
        } => {
            let applied = hello2::applied_message(pairing_id, transcript_digest, *commit_revision);
            pairing_id == &attempt.pairing_id
                && transcript_digest == &hello2::transcript_digest(&attempt_bytes)
                && hello2::verify(&attempt.owner_device_id, &applied, owner_applied_signature)
                && hello2::verify(
                    &attempt.redeemer_device_id,
                    &applied,
                    redeemer_applied_signature,
                )
        }
        _ => false,
    }
}

/// The frozen frames, each with its message signed now through the
/// device-key path from the public seeds.
fn compat_cases() -> Vec<CompatFrame> {
    let registry = compat_bytes::<32>(COMPAT_REGISTRY_ID);
    let lookup = compat_bytes::<32>(COMPAT_LOOKUP_DIGEST);
    let transcript: Transcript256 = compat_bytes(COMPAT_TRANSCRIPT);
    let digest = hello2::transcript_digest(&transcript);
    assert_eq!(digest, compat_bytes::<32>(COMPAT_TRANSCRIPT_DIGEST));

    let owner = compat_device(COMPAT_OWNER_SEED);
    let redeemer = compat_device(COMPAT_REDEEMER_SEED);
    let owner_id = owner.public_key();
    let redeemer_id = redeemer.public_key();
    assert_eq!(owner_id, compat_bytes::<32>(COMPAT_OWNER_ID));
    assert_eq!(redeemer_id, compat_bytes::<32>(COMPAT_REDEEMER_ID));

    // Both endpoint proofs, built now.
    let secret: [u8; 20] = core::array::from_fn(|i| i as u8);
    let auth_key = InviteCode::from_secret(secret).auth_key();
    assert_eq!(auth_key, compat_bytes::<32>(COMPAT_AUTH_KEY));
    let record = PairingRecord::build(
        PairTranscript::from_bytes(&transcript),
        &auth_key,
        &owner,
        &redeemer,
    );
    let owner_proof = PairProof {
        mac: record.owner_proof.mac,
        signature: record.owner_proof.signature,
    };
    let redeemer_proof = PairProof {
        mac: record.redeemer_proof.mac,
        signature: record.redeemer_proof.signature,
    };

    let hello = CtrlMessage::Hello {
        version: 2,
        device_id: owner_id,
        name: "alpha".to_string(),
        timestamp_ms: COMPAT_TIMESTAMP_MS,
        challenge: COMPAT_CHALLENGE,
        signature: owner.sign(&hello2::hello2_message(
            &registry,
            &COMPAT_EXPORTER,
            2,
            &owner_id,
            "alpha",
            COMPAT_TIMESTAMP_MS,
            &COMPAT_CHALLENGE,
        )),
    };
    let redeem = CtrlMessage::InviteRedeem(RedeemRequest {
        request_id: COMPAT_REQUEST_ID,
        lookup_digest: lookup,
        redeemer_nonce: COMPAT_REDEEMER_NONCE,
        deadline_ms: COMPAT_DEADLINE_MS,
        request_mac: COMPAT_REQUEST_MAC,
        signature: redeemer.sign(&hello2::redeem_message(
            &registry,
            &lookup,
            &redeemer_id,
            &COMPAT_REQUEST_ID,
            &COMPAT_REDEEMER_NONCE,
            COMPAT_DEADLINE_MS,
            &COMPAT_REQUEST_MAC,
        )),
    });
    let prepared_message = hello2::prepared_message(&COMPAT_PAIRING_ID, &digest);
    let applied_message =
        hello2::applied_message(&COMPAT_PAIRING_ID, &digest, COMPAT_COMMIT_REVISION);
    let owner_prepared: Signature64 = owner.sign(&prepared_message);
    let redeemer_prepared: Signature64 = redeemer.sign(&prepared_message);
    let owner_applied: Signature64 = owner.sign(&applied_message);
    let redeemer_applied: Signature64 = redeemer.sign(&applied_message);

    // PairProof: `pairing_id[16] | transcript_digest[32]` are correlation
    // keys, then the 96-byte proof. PairCommit: everything except the
    // trailing `commit_revision:u64`.
    let proof_payload = compat_unhex(COMPAT_PAIR_PROOF_FRAME).len() - HEADER_LEN;
    let commit_payload = compat_unhex(COMPAT_PAIR_COMMIT_FRAME).len() - HEADER_LEN;

    vec![
        CompatFrame {
            what: "Hello v2, client to server",
            sender: Role::Client,
            signer: None,
            frozen: COMPAT_HELLO_FRAME,
            message: hello,
            covered: compat_whole_payload(COMPAT_HELLO_FRAME),
        },
        CompatFrame {
            what: "InviteRedeem, client to server",
            sender: Role::Client,
            signer: Some(redeemer_id),
            frozen: COMPAT_REDEEM_FRAME,
            message: redeem,
            covered: compat_whole_payload(COMPAT_REDEEM_FRAME),
        },
        CompatFrame {
            what: "PairChallenge, owner to redeemer",
            sender: Role::Client,
            signer: None,
            frozen: COMPAT_PAIR_CHALLENGE_FRAME,
            message: CtrlMessage::PairChallenge {
                transcript,
                owner_proof: owner_proof.clone(),
            },
            covered: compat_whole_payload(COMPAT_PAIR_CHALLENGE_FRAME),
        },
        CompatFrame {
            what: "PairProof, redeemer to owner",
            sender: Role::Client,
            signer: None,
            frozen: COMPAT_PAIR_PROOF_FRAME,
            message: CtrlMessage::PairProof {
                pairing_id: COMPAT_PAIRING_ID,
                transcript_digest: digest,
                redeemer_proof: redeemer_proof.clone(),
            },
            covered: (16 + 32, proof_payload),
        },
        CompatFrame {
            what: "PairPrepared, owner to server",
            sender: Role::Client,
            signer: Some(owner_id),
            frozen: COMPAT_OWNER_PREPARED_FRAME,
            message: CtrlMessage::PairPrepared {
                pairing_id: COMPAT_PAIRING_ID,
                transcript_digest: digest,
                signature: owner_prepared,
            },
            covered: compat_whole_payload(COMPAT_OWNER_PREPARED_FRAME),
        },
        CompatFrame {
            what: "PairPrepared, redeemer to server",
            sender: Role::Client,
            signer: Some(redeemer_id),
            frozen: COMPAT_REDEEMER_PREPARED_FRAME,
            message: CtrlMessage::PairPrepared {
                pairing_id: COMPAT_PAIRING_ID,
                transcript_digest: digest,
                signature: redeemer_prepared,
            },
            covered: compat_whole_payload(COMPAT_REDEEMER_PREPARED_FRAME),
        },
        CompatFrame {
            what: "PairCommit, server to both",
            sender: Role::Server,
            signer: None,
            frozen: COMPAT_PAIR_COMMIT_FRAME,
            message: CtrlMessage::PairCommit {
                transcript,
                owner_proof: owner_proof.clone(),
                redeemer_proof: redeemer_proof.clone(),
                owner_prepared_signature: owner_prepared,
                redeemer_prepared_signature: redeemer_prepared,
                commit_revision: COMPAT_COMMIT_REVISION,
            },
            covered: (0, commit_payload - 8),
        },
        CompatFrame {
            what: "PairApplied, owner to server",
            sender: Role::Client,
            signer: Some(owner_id),
            frozen: COMPAT_OWNER_APPLIED_FRAME,
            message: CtrlMessage::PairApplied {
                pairing_id: COMPAT_PAIRING_ID,
                transcript_digest: digest,
                commit_revision: COMPAT_COMMIT_REVISION,
                signature: owner_applied,
            },
            covered: compat_whole_payload(COMPAT_OWNER_APPLIED_FRAME),
        },
        CompatFrame {
            what: "PairApplied, redeemer to server",
            sender: Role::Client,
            signer: Some(redeemer_id),
            frozen: COMPAT_REDEEMER_APPLIED_FRAME,
            message: CtrlMessage::PairApplied {
                pairing_id: COMPAT_PAIRING_ID,
                transcript_digest: digest,
                commit_revision: COMPAT_COMMIT_REVISION,
                signature: redeemer_applied,
            },
            covered: compat_whole_payload(COMPAT_REDEEMER_APPLIED_FRAME),
        },
        CompatFrame {
            what: "PairReady, server to both",
            sender: Role::Server,
            signer: None,
            frozen: COMPAT_PAIR_READY_FRAME,
            message: CtrlMessage::PairReady {
                pairing_id: COMPAT_PAIRING_ID,
                transcript_digest: digest,
                commit_revision: COMPAT_COMMIT_REVISION,
                owner_applied_signature: owner_applied,
                redeemer_applied_signature: redeemer_applied,
            },
            covered: compat_whole_payload(COMPAT_PAIR_READY_FRAME),
        },
    ]
}

#[test]
fn compat_frozen_frames_are_reproduced_and_read_back() {
    let cases = compat_cases();
    assert_eq!(cases.len(), 10);
    for case in &cases {
        let frozen = compat_unhex(case.frozen);

        // Encoded now, in the sender's direction: the frozen bytes.
        let mut bytes = Vec::new();
        CtrlFrame::new(case.message.clone())
            .try_encode_as(case.sender, &mut bytes)
            .unwrap();
        assert_eq!(bytes, frozen, "{}", case.what);

        // The frozen frame reads back as the same message for its receiver.
        assert_eq!(
            CtrlFrame::decode_as(&frozen, case.sender.opposite()).unwrap(),
            CtrlFrame::new(case.message.clone()),
            "{}",
            case.what
        );

        // Direction is enforced on the frozen bytes too: only the two
        // types that travel both ways also read back for the sender.
        let travels_both_ways = matches!(
            case.message,
            CtrlMessage::PairChallenge { .. } | CtrlMessage::PairProof { .. }
        );
        assert_eq!(
            CtrlFrame::decode_as(&frozen, case.sender).is_ok(),
            travels_both_ways,
            "{}",
            case.what
        );
    }
}

#[test]
fn compat_frozen_frames_verify_and_a_flipped_bit_never_verifies() {
    for case in compat_cases() {
        assert!(
            compat_verifies(&case),
            "{}: the frozen frame verifies",
            case.what
        );
        let frozen = compat_unhex(case.frozen);
        let (start, end) = case.covered;
        assert!(HEADER_LEN + end <= frozen.len(), "{}", case.what);

        // One bit flipped at a time, in every covered payload byte: the
        // codec refuses the frame, or the production verifiers do.
        for offset in start..end {
            let mut flipped = frozen.clone();
            flipped[HEADER_LEN + offset] ^= 0x01;
            if let Ok(decoded) = CtrlFrame::decode_as(&flipped, case.sender.opposite()) {
                let tampered = CompatFrame {
                    what: case.what,
                    sender: case.sender,
                    signer: case.signer,
                    frozen: case.frozen,
                    message: decoded.message,
                    covered: case.covered,
                };
                assert!(
                    !compat_verifies(&tampered),
                    "{}: payload byte {offset} flipped",
                    case.what
                );
            }
        }
    }
}

#[test]
fn compat_frozen_pair_commit_keeps_the_existing_verify_errors() {
    let decoded = CtrlFrame::decode_as(&compat_unhex(COMPAT_PAIR_COMMIT_FRAME), Role::Client)
        .unwrap()
        .message;
    let CtrlMessage::PairCommit {
        transcript,
        owner_proof,
        redeemer_proof,
        ..
    } = decoded
    else {
        panic!("the frozen frame is a PairCommit");
    };
    assert!(compat_verify_transcript(&transcript, &owner_proof, &redeemer_proof).is_ok());

    // One bit of a signature: that proof no longer verifies under its key.
    let mut flipped = owner_proof.clone();
    flipped.signature[0] ^= 0x01;
    assert_eq!(
        compat_verify_transcript(&transcript, &flipped, &redeemer_proof),
        Err(PairingVerifyError::PublicKeyMismatch)
    );
    let mut flipped = redeemer_proof.clone();
    flipped.signature[63] ^= 0x01;
    assert_eq!(
        compat_verify_transcript(&transcript, &owner_proof, &flipped),
        Err(PairingVerifyError::PublicKeyMismatch)
    );

    // One bit of a MAC: not this invite code.
    let mut flipped = owner_proof.clone();
    flipped.mac[31] ^= 0x01;
    assert_eq!(
        compat_verify_transcript(&transcript, &flipped, &redeemer_proof),
        Err(PairingVerifyError::InviteCodeMismatch)
    );

    // The transcript edited, with both MACs recomputed over the edited
    // bytes (someone holding the invite secret can do that) and the
    // original signatures kept. A changed nonce is not this endpoint's
    // attempt; any other edit reaches the signature check and fails there.
    let secret: [u8; 20] = core::array::from_fn(|i| i as u8);
    let auth_key = InviteCode::from_secret(secret).auth_key();
    let owner = compat_device(COMPAT_OWNER_SEED);
    let redeemer = compat_device(COMPAT_REDEEMER_SEED);
    for (nonce_edit, expected) in [
        (true, PairingVerifyError::NonceMismatch),
        (false, PairingVerifyError::PublicKeyMismatch),
    ] {
        let mut edited = PairTranscript::from_bytes(&transcript);
        if nonce_edit {
            edited.owner_nonce[31] ^= 0x01;
        } else {
            edited.code_revision += 1;
        }
        let edited_bytes = edited.to_bytes();
        let rebuilt = PairingRecord::build(edited, &auth_key, &owner, &redeemer);
        assert_eq!(
            compat_verify_transcript(
                &edited_bytes,
                &PairProof {
                    mac: rebuilt.owner_proof.mac,
                    signature: owner_proof.signature,
                },
                &PairProof {
                    mac: rebuilt.redeemer_proof.mac,
                    signature: redeemer_proof.signature,
                },
            ),
            Err(expected)
        );
    }
}

// ---- frame-level errors ----------------------------------------------------

#[test]
fn err_truncated_header() {
    assert!(matches!(
        CtrlFrame::decode(&[]),
        Err(DecodeError::TruncatedHeader)
    ));
    assert!(matches!(
        CtrlFrame::decode(&[VERSION, 1, 0]),
        Err(DecodeError::TruncatedHeader)
    ));
}

#[test]
fn err_bad_version() {
    for version in [1u8, 3, 255] {
        assert!(matches!(
            CtrlFrame::decode(&[version, 0x02, 0, 0]),
            Err(DecodeError::BadVersion(v)) if v == version
        ));
    }
}

/// The type set is closed: all 256 bytes enumerated (contract section 10),
/// not just a sample of "known + a few".
#[test]
fn err_unknown_type_all_256_enumerated() {
    let known: Vec<u8> = all_variants().iter().map(|m| m.type_byte()).collect();
    for ty in 0u8..=255 {
        let result = CtrlFrame::decode(&wrap(ty, &[]));
        if known.contains(&ty) {
            assert!(
                !matches!(result, Err(DecodeError::UnknownType(_))),
                "type {ty:#04x} is defined; empty payload must fail for another reason"
            );
        } else {
            assert!(
                matches!(result, Err(DecodeError::UnknownType(t)) if t == ty),
                "type {ty:#04x} must be rejected as unknown"
            );
        }
    }
}

#[test]
fn err_oversized_and_at_cap() {
    // One over the 4092 payload cap.
    assert!(matches!(
        CtrlFrame::decode(&[VERSION, 0x01, 0x0F, 0xFD]),
        Err(DecodeError::Oversized {
            declared: 4093,
            cap: 4092
        })
    ));
    assert!(matches!(
        CtrlFrame::decode(&[VERSION, 0x01, 0xFF, 0xFF]),
        Err(DecodeError::Oversized { .. })
    ));
    // Exactly 4092 payload bytes passes the size checks and only fails
    // later payload parsing (never as Oversized).
    let mut bytes = vec![VERSION, 0x01, 0x0F, 0xFC];
    bytes.resize(HEADER_LEN + 4092, 0);
    match CtrlFrame::decode(&bytes) {
        Err(DecodeError::Oversized { .. }) => panic!("at-cap payload rejected as Oversized"),
        Err(_) => {}
        Ok(_) => panic!("zero-padded Hello payload must not decode"),
    }
}

/// Every strict prefix of every variant's frame is refused (truncation is
/// never tolerated, header or payload).
#[test]
fn every_variant_rejects_every_strict_prefix() {
    for message in all_variants() {
        let bytes = encode(&message);
        for cut in 0..bytes.len() {
            assert!(
                CtrlFrame::decode(&bytes[..cut]).is_err(),
                "type {:#04x}: prefix of {} bytes must not decode",
                message.type_byte(),
                cut
            );
        }
    }
}

#[test]
fn every_variant_rejects_trailing_byte() {
    for message in all_variants() {
        let mut bytes = encode(&message);
        bytes.push(0);
        // The appended byte sits outside the declared length, so the
        // frame layer refuses it for every tag — extended or not — before
        // payload parsing; the wave-28 section lives INSIDE the declared
        // payload and is exercised by the crafted-payload tests below.
        assert!(matches!(
            CtrlFrame::decode(&bytes),
            Err(DecodeError::Trailing(1))
        ));
    }
}

// ---- string-field rules ----------------------------------------------------

#[test]
fn err_hello_name_budget_and_control_chars() {
    // Exactly-full and one-over on the 64-byte name budget.
    let mut max_bytes = Vec::new();
    CtrlFrame::new(CtrlMessage::Hello {
        version: 2,
        device_id: [1; 32],
        name: "n".repeat(v2::MAX_NAME_BYTES),
        timestamp_ms: 1,
        challenge: [2; 32],
        signature: [3; 64],
    })
    .try_encode(&mut max_bytes)
    .unwrap();
    assert_eq!(max_bytes.len() - HEADER_LEN, v2::message::HELLO_MAX_PAYLOAD);

    let over = CtrlMessage::Hello {
        version: 2,
        device_id: [1; 32],
        name: "n".repeat(v2::MAX_NAME_BYTES + 1),
        timestamp_ms: 1,
        challenge: [2; 32],
        signature: [3; 64],
    };
    assert!(matches!(
        CtrlFrame::new(over.clone()).try_encode(&mut Vec::new()),
        Err(EncodeError::StringTooLong {
            limit: v2::MAX_NAME_BYTES
        })
    ));
    // Decode of a crafted 65-byte name refuses identically.
    let mut payload = Vec::new();
    payload.extend_from_slice(&2u16.to_be_bytes());
    payload.extend_from_slice(&[0x01; 32]);
    payload.extend_from_slice(&65u16.to_be_bytes());
    payload.extend_from_slice(&[b'n'; 65]);
    payload.extend_from_slice(&[0u8; 8 + 32 + 64]);
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x01, &payload)),
        Err(DecodeError::StringTooLong {
            limit: v2::MAX_NAME_BYTES
        })
    ));

    // C0/DEL/C1 injection refused on both encode and decode.
    for name in ["a\u{0}b", "\u{1b}[2J wiped", "x\u{7f}y", "\u{9f}"] {
        assert!(matches!(
            CtrlFrame::new(CtrlMessage::Hello {
                version: 2,
                device_id: [1; 32],
                name: name.to_string(),
                timestamp_ms: 1,
                challenge: [2; 32],
                signature: [3; 64],
            })
            .try_encode(&mut Vec::new()),
            Err(EncodeError::ControlChars)
        ));
    }
    let mut payload = vec![0, 2, 0, 3, 0xff, 0xfe, 0xfd];
    payload.extend_from_slice(&[0u8; 8 + 32 + 64]);
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x01, &payload)),
        Err(DecodeError::Malformed(_)) // invalid utf-8
    ));
}

#[test]
fn err_server_error_message_budget_and_control_chars() {
    let mut max = Vec::new();
    CtrlFrame::new(CtrlMessage::ServerError {
        code: 1,
        message: "e".repeat(v2::MAX_ERROR_BYTES),
    })
    .try_encode(&mut max)
    .unwrap();
    assert_eq!(
        max.len() - HEADER_LEN,
        v2::message::SERVER_ERROR_MAX_PAYLOAD
    );
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::ServerError {
            code: 1,
            message: "e".repeat(v2::MAX_ERROR_BYTES + 1),
        })
        .try_encode(&mut Vec::new()),
        Err(EncodeError::StringTooLong {
            limit: v2::MAX_ERROR_BYTES
        })
    ));
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::ServerError {
            code: 1,
            message: "err\u{0}or".to_string(),
        })
        .try_encode(&mut Vec::new()),
        Err(EncodeError::ControlChars)
    ));
}

/// G6 §6a: the revision-query pair. The request is a true zero-payload
/// frame (any byte after the header is trailing garbage → refused); the
/// answer is one u16-length-prefixed ≤32-byte UTF-8 string, budget
/// locked at 2+32, over-budget and control-character revisions refused
/// on both encode and decode.
#[test]
fn roundtrip_and_budget_server_info_pair() {
    // Request: exactly the header, empty payload.
    let mut req = Vec::new();
    CtrlFrame::new(CtrlMessage::ServerInfoRequest)
        .try_encode(&mut req)
        .unwrap();
    assert_eq!(req.len() - HEADER_LEN, 0);
    // A non-empty request payload is trailing bytes → refused.
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x1F, &[0x00])),
        Err(DecodeError::Trailing(1))
    ));

    // Answer: at budget with a 32-byte revision.
    let mut at_cap = Vec::new();
    CtrlFrame::new(CtrlMessage::ServerInfo {
        revision: "r".repeat(v2::message::MAX_REVISION_BYTES),
    })
    .try_encode(&mut at_cap)
    .unwrap();
    assert_eq!(
        at_cap.len() - HEADER_LEN,
        v2::message::SERVER_INFO_MAX_PAYLOAD
    );
    // Over budget on encode …
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::ServerInfo {
            revision: "r".repeat(v2::message::MAX_REVISION_BYTES + 1),
        })
        .try_encode(&mut Vec::new()),
        Err(EncodeError::StringTooLong {
            limit: v2::message::MAX_REVISION_BYTES
        })
    ));
    // … and on decode (crafted 33-byte revision).
    let mut over = Vec::new();
    over.extend_from_slice(&((v2::message::MAX_REVISION_BYTES + 1) as u16).to_be_bytes());
    over.extend_from_slice(&[b'r'; v2::message::MAX_REVISION_BYTES + 1]);
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x20, &over)),
        Err(DecodeError::StringTooLong {
            limit: v2::message::MAX_REVISION_BYTES
        })
    ));
    // Control characters refused (a revision is a build fingerprint).
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::ServerInfo {
            revision: "0.1.0\u{0}+evil".to_string(),
        })
        .try_encode(&mut Vec::new()),
        Err(EncodeError::ControlChars)
    ));
    // The wrong direction is refused by the direction-aware paths.
    assert!(CtrlFrame::new(CtrlMessage::ServerInfoRequest)
        .try_encode_as(Role::Server, &mut Vec::new())
        .is_err());
    assert!(CtrlFrame::new(CtrlMessage::ServerInfo {
        revision: "0.1.0+deadbee".to_string(),
    })
    .try_encode_as(Role::Client, &mut Vec::new())
    .is_err());
}

// ---- candidate / address rules ---------------------------------------------

#[test]
fn err_candidate_count_over_16_register_and_signal() {
    let seventeen: Vec<SocketAddr> = (0..=v2::MAX_CANDIDATES as u16).map(v6).collect();
    assert_eq!(seventeen.len(), 17);
    // Register: encode and decode.
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::Register {
            candidates: seventeen.clone(),
        })
        .try_encode(&mut Vec::new()),
        Err(EncodeError::TooManyCandidates {
            count: 17,
            limit: 16
        })
    ));
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x03, &[17])),
        Err(DecodeError::TooManyCandidates {
            count: 17,
            limit: v2::MAX_CANDIDATES
        })
    ));
    // Signal::Candidates: same cap.
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::Signal {
            session: [0; 16],
            signal: PeerSignal::Candidates(seventeen),
        })
        .try_encode(&mut Vec::new()),
        Err(EncodeError::TooManyCandidates {
            count: 17,
            limit: 16
        })
    ));
    let mut payload = vec![0u8; 16];
    payload.extend_from_slice(&[0x01, 17]);
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x06, &payload)),
        Err(DecodeError::TooManyCandidates { .. })
    ));
}

#[test]
fn err_address_family_and_port_zero() {
    // count=1, family=5 (only 4 and 6 are defined).
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x03, &[1, 5, 1, 0, 0, 1, 0x30, 0x39])),
        Err(DecodeError::Malformed(_))
    ));
    // v6 candidate with only 5 of 16 address bytes.
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x03, &[1, 6, 0x20, 0x01, 0x0d, 0xb8])),
        Err(DecodeError::Malformed(_))
    ));
    // Decode refuses port 0; production encode refuses it too (try_encode).
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x03, &[1, 4, 127, 0, 0, 1, 0, 0])),
        Err(DecodeError::Malformed(msg)) if msg.contains("port")
    ));
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::Register {
            candidates: vec![addr("127.0.0.1:0")],
        })
        .try_encode(&mut Vec::new()),
        Err(EncodeError::PortZero)
    ));
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::Signal {
            session: [0; 16],
            signal: PeerSignal::Candidates(vec![addr("[::1]:0")]),
        })
        .try_encode(&mut Vec::new()),
        Err(EncodeError::PortZero)
    ));
}

/// The PeerSignal sub-tag set is closed: all 256 bytes enumerated.
#[test]
fn err_signal_subtag_all_256_enumerated() {
    for tag in 0u8..=255 {
        let mut payload = vec![0u8; 16];
        payload.push(tag);
        let result = CtrlFrame::decode(&wrap(0x06, &payload));
        match tag {
            0x03 | 0x04 => assert!(result.is_ok(), "sub-tag {tag:#04x} carries no body"),
            0x01 | 0x02 => assert!(
                matches!(result, Err(DecodeError::Malformed(_))),
                "sub-tag {tag:#04x} with missing body must fail parsing"
            ),
            _ => assert!(
                matches!(result, Err(DecodeError::Malformed(msg)) if msg.contains("signal tag")),
                "sub-tag {tag:#04x} must be rejected as undefined"
            ),
        }
    }
}

#[test]
fn err_signal_body_edge_cases() {
    // SameEgress carries no data; extra payload is trailing.
    let mut payload = vec![0u8; 16];
    payload.extend_from_slice(&[0x04, 1, 2, 3]);
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x06, &payload)),
        Err(DecodeError::Trailing(3))
    ));
    // PunchAt tag with only 4 of the 8 nonce bytes.
    let mut payload = vec![0u8; 16];
    payload.push(0x02);
    payload.extend_from_slice(&9u64.to_be_bytes());
    payload.extend_from_slice(&[0, 0, 0, 0]);
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x06, &payload)),
        Err(DecodeError::Malformed(_))
    ));
}

// ---- invite list constraints -----------------------------------------------

#[test]
fn err_invite_entries_over_32() {
    let entries: Vec<InviteSummary> = (0..=v2::MAX_INVITE_ENTRIES as u8).map(summary).collect();
    assert_eq!(entries.len(), 33);
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::InviteListPage {
            request_id: [0; 16],
            next_cursor: CURSOR_END,
            entries,
        })
        .try_encode(&mut Vec::new()),
        Err(EncodeError::TooManyEntries {
            count: 33,
            limit: 32
        })
    ));
    // Decode: count byte 33 is refused before any entry is read.
    let mut payload = vec![0u8; 32];
    payload.push(33);
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x0D, &payload)),
        Err(DecodeError::TooManyEntries {
            count: 33,
            limit: v2::MAX_INVITE_ENTRIES
        })
    ));
}

#[test]
fn err_invite_limit_bounds() {
    for bad in [0u8, 33, 255] {
        assert!(matches!(
            CtrlFrame::new(CtrlMessage::InviteList {
                request_id: [0; 16],
                cursor: CURSOR_START,
                limit: bad,
                state_filter: StateFilter::ALL,
            })
            .try_encode(&mut Vec::new()),
            Err(EncodeError::BadInviteLimit(l)) if l == bad
        ));
        let mut payload = vec![0u8; 32];
        payload.push(bad);
        payload.push(StateFilter::ALL.bits());
        assert!(matches!(
            CtrlFrame::decode(&wrap(0x0C, &payload)),
            Err(DecodeError::BadInviteLimit(l)) if l == bad
        ));
    }
    for good in [v2::MIN_INVITE_LIMIT, v2::MAX_INVITE_LIMIT] {
        roundtrip(CtrlMessage::InviteList {
            request_id: [0; 16],
            cursor: CURSOR_START,
            limit: good,
            state_filter: StateFilter::ALL,
        });
    }
}

#[test]
fn state_filter_defined_bits_only() {
    assert_eq!(StateFilter::ACTIVE.bits(), 0x01);
    assert_eq!(StateFilter::REVOKED.bits(), 0x02);
    assert_eq!(StateFilter::EXPIRED.bits(), 0x04);
    assert_eq!(StateFilter::ALL.bits(), 0x07);
    assert!(StateFilter::ACTIVE.contains(InviteState::Active));
    assert!(!StateFilter::ACTIVE.contains(InviteState::Revoked));
    assert!(StateFilter::ALL.contains(InviteState::Expired));
    for bits in 0u8..=0x07 {
        assert_eq!(StateFilter::from_bits(bits).unwrap().bits(), bits);
    }
    for bits in [0x08u8, 0x10, 0x80, 0xFF] {
        assert!(StateFilter::from_bits(bits).is_none());
        let mut payload = vec![0u8; 32];
        payload.push(v2::MAX_INVITE_LIMIT);
        payload.push(bits);
        assert!(matches!(
            CtrlFrame::decode(&wrap(0x0C, &payload)),
            Err(DecodeError::BadStateFilter(b)) if b == bits
        ));
    }
}

#[test]
fn err_invite_state_closed() {
    for state in 0u8..=2 {
        let mut payload = vec![0u8; 32];
        payload.push(1); // count = 1
        payload.extend_from_slice(&[0x0F; 16]); // code_id
        payload.push(state);
        payload.extend_from_slice(&[0u8; 24]); // created/expires/revision
        let decoded = CtrlFrame::decode(&wrap(0x0D, &payload)).unwrap();
        let CtrlMessage::InviteListPage { entries, .. } = decoded.message else {
            panic!("expected InviteListPage");
        };
        assert_eq!(entries[0].state.as_u8(), state);
    }
    for state in [3u8, 4, 200, 255] {
        let mut payload = vec![0u8; 32];
        payload.push(1);
        payload.extend_from_slice(&[0x0F; 16]);
        payload.push(state);
        payload.extend_from_slice(&[0u8; 24]);
        assert!(matches!(
            CtrlFrame::decode(&wrap(0x0D, &payload)),
            Err(DecodeError::Malformed(msg)) if msg.contains("invite state")
        ));
    }
}

#[test]
fn err_pairing_state_scope_reason_closed() {
    // PairingState: 0..=5 decode, >=6 refuse.
    for state in 0u8..=5 {
        let mut payload = vec![0u8; 32];
        payload.push(state);
        payload.extend_from_slice(&[0u8; 16]);
        let decoded = CtrlFrame::decode(&wrap(0x1A, &payload)).unwrap();
        assert_eq!(
            match &decoded.message {
                CtrlMessage::PairStatusReply { state, .. } => state.as_u8(),
                _ => panic!("expected PairStatusReply"),
            },
            state
        );
    }
    for state in [6u8, 7, 255] {
        let mut payload = vec![0u8; 32];
        payload.push(state);
        payload.extend_from_slice(&[0u8; 16]);
        assert!(matches!(
            CtrlFrame::decode(&wrap(0x1A, &payload)),
            Err(DecodeError::Malformed(msg)) if msg.contains("pairing state")
        ));
    }
    // ErrorScope: >=6 refuse.
    let mut payload = vec![0u8; 16];
    payload.push(6);
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x1C, &payload)),
        Err(DecodeError::Malformed(msg)) if msg.contains("error scope")
    ));
    // AbortReason is u16 on the wire: 6 refuses, and 0x0100 (256) must be
    // refused outright, never truncated to Unspecified(0).
    for reason_bytes in [[0x00, 0x06], [0x01, 0x00], [0xFF, 0xFF]] {
        let mut payload = vec![0u8; 32];
        payload.extend_from_slice(&reason_bytes);
        assert!(matches!(
            CtrlFrame::decode(&wrap(0x1B, &payload)),
            Err(DecodeError::Malformed(msg)) if msg.contains("abort reason")
        ));
    }
}

// ---- paging sentinels -------------------------------------------------------

#[test]
fn list_paging_sentinels() {
    assert_eq!(CURSOR_START, [0u8; 16]);
    assert_eq!(CURSOR_END, [0u8; 16]);
    // Start sentinel in a request, end sentinel in a reply: both first-class
    // wire values, round-trip verbatim.
    roundtrip(CtrlMessage::InviteList {
        request_id: [9; 16],
        cursor: CURSOR_START,
        limit: 32,
        state_filter: StateFilter::ALL,
    });
    roundtrip(CtrlMessage::InviteListPage {
        request_id: [9; 16],
        next_cursor: CURSOR_END,
        entries: vec![summary(1)],
    });
    // A real (nonzero) cursor round-trips too.
    roundtrip(CtrlMessage::InviteList {
        request_id: [9; 16],
        cursor: [0x42; 16],
        limit: 16,
        state_filter: StateFilter::ACTIVE,
    });
}

// ---- direction legality ------------------------------------------------------

#[test]
fn direction_table_locked() {
    for message in all_variants() {
        let ty = message.type_byte();
        assert_eq!(
            message.direction(),
            expected_direction(ty),
            "direction drift for tag {ty:#04x}"
        );
        assert_eq!(
            message.direction().allows_sender(Role::Client),
            expected_direction(ty).allows_sender(Role::Client)
        );
        assert_eq!(
            message.direction().allows_sender(Role::Server),
            expected_direction(ty).allows_sender(Role::Server)
        );
    }
    assert_eq!(Role::Client.opposite(), Role::Server);
    assert_eq!(Role::Server.opposite(), Role::Client);
}

/// Every variant, both roles: encoding as the wrong sender refuses without
/// writing a single byte; encoding as the right sender succeeds.
#[test]
fn direction_encode_rejects_wrong_sender_for_all_variants() {
    for message in all_variants() {
        for sender in [Role::Client, Role::Server] {
            let mut out = Vec::new();
            let result = CtrlFrame::new(message.clone()).try_encode_as(sender, &mut out);
            if message.allows_sender(sender) {
                result.unwrap();
                assert!(!out.is_empty());
            } else {
                assert!(matches!(
                    result,
                    Err(EncodeError::WrongDirection {
                        ty,
                        sender: s
                    }) if ty == message.type_byte() && s == sender
                ));
                assert!(out.is_empty(), "refused encode must not write bytes");
            }
        }
    }
}

#[test]
fn direction_decode_rejects_wrong_receiver() {
    // A server must not accept another server's Welcome.
    let welcome = encode(&CtrlMessage::Welcome {
        session_ttl_secs: 1,
        capabilities: 0,
    });
    assert!(matches!(
        CtrlFrame::decode_as(&welcome, Role::Server),
        Err(DecodeError::WrongDirection { ty: 0x02, .. })
    ));
    assert!(CtrlFrame::decode_as(&welcome, Role::Client).is_ok());
    // A client must not accept a Register / Hello / Ping.
    for message in [
        CtrlMessage::Register { candidates: vec![] },
        CtrlMessage::Hello {
            version: 2,
            device_id: [1; 32],
            name: "x".to_string(),
            timestamp_ms: 1,
            challenge: [2; 32],
            signature: [3; 64],
        },
        CtrlMessage::Ping { nonce: [1; 16] },
    ] {
        let bytes = encode(&message);
        assert!(matches!(
            CtrlFrame::decode_as(&bytes, Role::Client),
            Err(DecodeError::WrongDirection { .. })
        ));
        assert!(CtrlFrame::decode_as(&bytes, Role::Server).is_ok());
    }
    // Genuinely bidirectional messages decode for both receivers.
    for signal in [
        PeerSignal::Candidates(vec![addr("10.0.0.1:1")]),
        PeerSignal::PunchAt {
            epoch_unix_ms: 1,
            nonce: [0; 8],
        },
        PeerSignal::Bye,
    ] {
        let bytes = encode(&CtrlMessage::Signal {
            session: [1; 16],
            signal,
        });
        assert!(CtrlFrame::decode_as(&bytes, Role::Client).is_ok());
        assert!(CtrlFrame::decode_as(&bytes, Role::Server).is_ok());
    }
}

/// `SameEgress` is server-generated only (contract section 7): a client
/// may neither encode nor be the author of one; the server may.
#[test]
fn same_egress_server_origin_only() {
    let message = CtrlMessage::Signal {
        session: [1; 16],
        signal: PeerSignal::SameEgress,
    };
    let mut out = Vec::new();
    assert!(matches!(
        CtrlFrame::new(message.clone()).try_encode_as(Role::Client, &mut out),
        Err(EncodeError::WrongDirection { ty: 0x06, .. })
    ));
    assert!(out.is_empty());
    CtrlFrame::new(message.clone())
        .try_encode_as(Role::Server, &mut out)
        .unwrap();
    // Server sent it -> client receives fine; client sent it -> server refuses.
    assert!(CtrlFrame::decode_as(&out, Role::Client).is_ok());
    assert!(matches!(
        CtrlFrame::decode_as(&out, Role::Server),
        Err(DecodeError::WrongDirection { ty: 0x06, .. })
    ));
    // The envelope direction stays "both"; only the SameEgress refinement
    // is server-origin.
    assert_eq!(message.direction(), Direction::Both);
    assert_eq!(
        PeerSignal::SameEgress.direction(),
        Direction::ServerToClient
    );
    assert_eq!(
        PeerSignal::Bye.direction(),
        Direction::Both,
        "plain peer signals stay bidirectional"
    );
}

// ---- frozen business error codes ----------------------------------------------

#[test]
fn business_error_code_constants_frozen() {
    assert_eq!(v2::PAIR_UNAVAILABLE, 0x2101);
    assert_eq!(v2::RATE_LIMITED, 0x2102);
    assert_eq!(v2::RESOURCE_LIMIT, 0x2103);
    assert_eq!(v2::REQUEST_CONFLICT, 0x2104);
    assert_eq!(v2::CODE_CONFLICT, 0x2105);
    assert_eq!(v2::REVISION_CONFLICT, 0x2106);
    assert_eq!(v2::PROTOCOL_UNSUPPORTED, 0x2107);
    assert_eq!(v2::STORAGE_UNAVAILABLE, 0x2108);
    // They ride PairError.code verbatim.
    roundtrip(CtrlMessage::PairError {
        request_id: [1; 16],
        scope: ErrorScope::Code,
        object_id: [0; 16],
        code: v2::CODE_CONFLICT,
        retry_after_ms: 0,
    });
}

// ---- wave-28 endpoint extension -------------------------------------------

/// Frame-level round-trip through the plain and direction-aware paths.
fn roundtrip_frame(frame: CtrlFrame) {
    let mut bytes = Vec::new();
    frame.try_encode(&mut bytes).unwrap();
    assert!(bytes.len() <= MAX_FRAME_BYTES);
    assert_eq!(bytes[0], VERSION);
    assert_eq!(CtrlFrame::decode(&bytes).unwrap(), frame);
    let sender = if frame.message.allows_sender(Role::Client) {
        Role::Client
    } else {
        Role::Server
    };
    let mut directed = Vec::new();
    frame.try_encode_as(sender, &mut directed).unwrap();
    assert_eq!(directed, bytes);
    assert_eq!(
        CtrlFrame::decode_as(&bytes, sender.opposite()).unwrap(),
        frame
    );
}

fn sample_blob(seed: u8, len: usize) -> EndpointBlob {
    EndpointBlob(vec![seed; len])
}

#[test]
fn endpoint_extension_roundtrips_on_all_four_tags() {
    let blob = sample_blob(0x5A, 300);
    // Claim: endpoint + cap (owner side, client to server).
    roundtrip_frame(
        CtrlFrame::new(CtrlMessage::InviteClaim {
            request_id: [1; 16],
            lookup_digest: [2; 32],
            ttl_secs: 0,
        })
        .with_endpoint(blob.clone())
        .with_max_redeems(1),
    );
    // Redeem: endpoint (redeemer side).
    roundtrip_frame(
        CtrlFrame::new(CtrlMessage::InviteRedeem(redeem(0x33))).with_endpoint(blob.clone()),
    );
    // Offered: endpoint relayed to the owner.
    roundtrip_frame(
        CtrlFrame::new(CtrlMessage::InviteRedeemOffered {
            code_id: [3; 16],
            code_revision: 7,
            pairing_id: [4; 16],
            redeemer_device_id: [5; 32],
            redeem: redeem(0x34),
        })
        .with_endpoint(blob.clone()),
    );
    // Commit: owner endpoint down to the redeemer.
    roundtrip_frame(
        CtrlFrame::new(CtrlMessage::PairCommit {
            transcript: [0xEE; v2::message::TRANSCRIPT_BYTES],
            owner_proof: proof(1),
            redeemer_proof: proof(2),
            owner_prepared_signature: [3; 64],
            redeemer_prepared_signature: [4; 64],
            commit_revision: 9,
        })
        .with_endpoint(blob.clone()),
    );
    // Cap without endpoint: flags = 0x02 only.
    roundtrip_frame(
        CtrlFrame::new(CtrlMessage::InviteClaim {
            request_id: [1; 16],
            lookup_digest: [2; 32],
            ttl_secs: 60,
        })
        .with_max_redeems(0), // 0 = explicitly unlimited
    );
}

/// No extension fields ⇒ bytes identical to the frozen legacy shape, and
/// legacy payloads decode with both extension slots empty (old peers and
/// old frames interoperate unchanged).
#[test]
fn extension_absent_is_byte_identical_legacy_shape() {
    for message in [
        CtrlMessage::InviteClaim {
            request_id: [1; 16],
            lookup_digest: [2; 32],
            ttl_secs: 0,
        },
        CtrlMessage::InviteRedeem(redeem(0x10)),
        CtrlMessage::InviteRedeemOffered {
            code_id: [3; 16],
            code_revision: 1,
            pairing_id: [4; 16],
            redeemer_device_id: [5; 32],
            redeem: redeem(0x11),
        },
        CtrlMessage::PairCommit {
            transcript: [0x00; v2::message::TRANSCRIPT_BYTES],
            owner_proof: proof(1),
            redeemer_proof: proof(2),
            owner_prepared_signature: [3; 64],
            redeemer_prepared_signature: [4; 64],
            commit_revision: 1,
        },
    ] {
        let legacy = encode(&message); // CtrlFrame::new: no extension
        let frame = CtrlFrame::decode(&legacy).unwrap();
        assert!(frame.endpoint.is_none());
        assert!(frame.max_redeems.is_none());
        // Re-encoding the decoded frame reproduces the same bytes.
        let mut again = Vec::new();
        frame.try_encode(&mut again).unwrap();
        assert_eq!(again, legacy);
    }
}

/// Byte-exact section layout: flags byte, u16 BE length, blob, u32 BE cap.
#[test]
fn extension_section_wire_layout_byte_exact() {
    let blob_bytes: Vec<u8> = (0..77u16).map(|i| (i % 251) as u8).collect();
    let frame = CtrlFrame::new(CtrlMessage::InviteClaim {
        request_id: [0x11; 16],
        lookup_digest: [0x22; 32],
        ttl_secs: 86_400,
    })
    .with_endpoint(EndpointBlob(blob_bytes.clone()))
    .with_max_redeems(0x0102_0304);
    let bytes = {
        let mut out = Vec::new();
        frame.try_encode(&mut out).unwrap();
        out
    };
    let payload = &bytes[HEADER_LEN..];
    // 52 frozen bytes, then flags 0x03, len 77 BE, blob, cap BE.
    assert_eq!(payload.len(), 52 + 1 + 2 + 77 + 4);
    assert_eq!(payload[52], EXT_ENDPOINT_FLAG | EXT_MAX_REDEEMS_FLAG);
    assert_eq!(&payload[53..55], &(77u16).to_be_bytes());
    assert_eq!(&payload[55..55 + 77], &blob_bytes[..]);
    assert_eq!(&payload[55 + 77..], &0x0102_0304u32.to_be_bytes());

    // Offered: 256 frozen bytes, flags 0x01, len, blob.
    let frame = CtrlFrame::new(CtrlMessage::InviteRedeemOffered {
        code_id: [3; 16],
        code_revision: 1,
        pairing_id: [4; 16],
        redeemer_device_id: [5; 32],
        redeem: redeem(0x12),
    })
    .with_endpoint(EndpointBlob(blob_bytes.clone()));
    let mut out = Vec::new();
    frame.try_encode(&mut out).unwrap();
    let payload = &out[HEADER_LEN..];
    assert_eq!(payload.len(), 256 + 1 + 2 + 77);
    assert_eq!(payload[256], EXT_ENDPOINT_FLAG);
    assert_eq!(&payload[257..259], &(77u16).to_be_bytes());
    assert_eq!(&payload[259..], &blob_bytes[..]);
}

#[test]
fn err_endpoint_blob_budget() {
    let over = sample_blob(0x61, ENDPOINT_BLOB_MAX_BYTES + 1);
    // Encode: mirrored budget validation.
    for message in [
        CtrlMessage::InviteClaim {
            request_id: [1; 16],
            lookup_digest: [2; 32],
            ttl_secs: 0,
        },
        CtrlMessage::InviteRedeem(redeem(0x40)),
    ] {
        assert!(matches!(
            CtrlFrame::new(message.clone())
                .with_endpoint(over.clone())
                .try_encode(&mut Vec::new()),
            Err(EncodeError::EndpointBlobSize {
                len: 513,
                limit: 512
            })
        ));
    }
    // Empty blob is not a legal field either.
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::InviteRedeem(redeem(0x41)))
            .with_endpoint(EndpointBlob(Vec::new()))
            .try_encode(&mut Vec::new()),
        Err(EncodeError::EndpointBlobSize { len: 0, .. })
    ));
    // Decode: declared over-budget and zero lengths are refused before
    // any allocation.
    for len in [0u16, (ENDPOINT_BLOB_MAX_BYTES + 1) as u16] {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0u8; 16]); // request_id
        payload.extend_from_slice(&[0u8; 32]); // lookup_digest
        payload.extend_from_slice(&4u32.to_be_bytes()); // ttl
        payload.push(EXT_ENDPOINT_FLAG);
        payload.extend_from_slice(&len.to_be_bytes());
        assert!(matches!(
            CtrlFrame::decode(&wrap(0x0A, &payload)),
            Err(DecodeError::EndpointBlobSize { .. })
        ));
    }
    // Exactly-full 512-byte blob passes.
    let full = sample_blob(0x62, ENDPOINT_BLOB_MAX_BYTES);
    roundtrip_frame(CtrlFrame::new(CtrlMessage::InviteRedeem(redeem(0x42))).with_endpoint(full));
}

#[test]
fn err_extension_flags_and_tag_rules() {
    // Encode: extension fields are refused on non-extended tags.
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::Ping { nonce: [1; 16] })
            .with_endpoint(sample_blob(1, 16))
            .try_encode(&mut Vec::new()),
        Err(EncodeError::BadExtension { ty: 0x1D })
    ));
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::InviteRedeemOffered {
            code_id: [3; 16],
            code_revision: 1,
            pairing_id: [4; 16],
            redeemer_device_id: [5; 32],
            redeem: redeem(0x50),
        })
        .with_max_redeems(1)
        .try_encode(&mut Vec::new()),
        Err(EncodeError::BadExtension { ty: 0x12 })
    ));
    assert!(matches!(
        CtrlFrame::new(CtrlMessage::InviteRedeem(redeem(0x51)))
            .with_max_redeems(1)
            .try_encode(&mut Vec::new()),
        Err(EncodeError::BadExtension { ty: 0x10 })
    ));
    // Decode: undefined flag bits and the empty section are refused.
    for flags in [0x00u8, 0x04, 0x03 | 0x08, 0xFF] {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0u8; 16]);
        payload.extend_from_slice(&[0u8; 32]);
        payload.extend_from_slice(&4u32.to_be_bytes());
        payload.push(flags);
        if flags & EXT_ENDPOINT_FLAG != 0 {
            payload.extend_from_slice(&2u16.to_be_bytes());
            payload.extend_from_slice(&[0xAA, 0xBB]);
        }
        if flags & EXT_MAX_REDEEMS_FLAG != 0 {
            payload.extend_from_slice(&1u32.to_be_bytes());
        }
        assert!(
            matches!(
                CtrlFrame::decode(&wrap(0x0A, &payload)),
                Err(DecodeError::BadExtensionFlags(f)) if f == flags
            ),
            "flags {flags:#04x} must be refused"
        );
    }
    // Decode: the cap flag is illegal off the claim frame.
    let request = redeem(0x52);
    let mut payload = Vec::new();
    payload.extend_from_slice(&request.request_id);
    payload.extend_from_slice(&request.lookup_digest);
    payload.extend_from_slice(&request.redeemer_nonce);
    payload.extend_from_slice(&request.deadline_ms.to_be_bytes());
    payload.extend_from_slice(&request.request_mac);
    payload.extend_from_slice(&request.signature);
    payload.push(EXT_MAX_REDEEMS_FLAG);
    payload.extend_from_slice(&1u32.to_be_bytes());
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x10, &payload)),
        Err(DecodeError::BadExtension { ty: 0x10 })
    ));
    // Leftover bytes inside the section are trailing garbage.
    let mut payload = Vec::new();
    payload.extend_from_slice(&[0u8; 16]);
    payload.extend_from_slice(&[0u8; 32]);
    payload.extend_from_slice(&4u32.to_be_bytes());
    payload.push(EXT_ENDPOINT_FLAG);
    payload.extend_from_slice(&2u16.to_be_bytes());
    payload.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
    assert!(matches!(
        CtrlFrame::decode(&wrap(0x0A, &payload)),
        Err(DecodeError::Trailing(1))
    ));
}

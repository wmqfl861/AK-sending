//! TEST_PLAN T03（IPv6 环回形态，L2）：外网 IPv4/IPv6 可直连 —— 双端认证
//! 通过，原件摘要一致。
//!
//! 如实边界：本文件验证的是**IPv6 环回（::1）**上的完整引擎传输与路径
//! 判定，属于 T03 的地址族补充形态。环回 ::1 **不等于**真实公网 IPv6
//! 直连——没有 NAT64/DSCP/防火墙/前缀授权等真实网络因素，本文件的成功
//! 不能被引用为"跨网络 IPv6 直连已验证"。真实双机/跨网段验证仍属 T03
//! 的未覆盖部分（见 TEST_PLAN 自动化覆盖映射）。
//!
//! 三个断言层：
//! 1. L1 决策：`classify(::1) == LocalDirect`（回环按定义本地直连）。
//! 2. L2 通道：双方各绑 `[::1]:0`，QUIC+TLS 握手成功，两侧
//!    `DirectChannel::path()` 均为 LocalDirect，指纹互钉。
//! 3. L2 引擎：`SendSpec.bind` 与 `ReceiveSpec.bind` 都设为
//!    `[::1]:0`，引擎传输完成、字节一致、接收端实际绑定地址确为 ::1
//!    （证明整条数据路径真的跑在 IPv6 环回上，而非回退到 127.0.0.1）。
#![forbid(unsafe_code)]

mod common;

use common::report::{
    argv_summary, freeze, redact, since_origin_ms, LineLog, Proc, RegistryProc, Stream, TimedLine,
    Watched,
};

use std::net::{IpAddr, Ipv6Addr, SocketAddr};

use ak_core::handle::ConflictPolicy;
use ak_core::policy::PathKind;
use ak_identity::DeviceKeyPair;
use ak_net::DirectEndpoint;

use common::{
    assert_no_part_files, assert_trees_identical, try_run_transfer_opts, write_file, TransferOpts,
};

fn v6_loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port))
}

/// Both L2 tests below bind QUIC endpoints on `[::1]:0`; hosts without an
/// IPv6 loopback (some CI containers) must skip with the reason printed,
/// not panic (CR-P3-01).
fn ipv6_loopback_or_skip() -> bool {
    match std::net::UdpSocket::bind(v6_loopback(0)) {
        Ok(_) => true,
        Err(e) => {
            eprintln!("skipping: [::1] UDP bind unavailable (no IPv6 loopback on this host?): {e}");
            false
        }
    }
}

/// L1 decision layer: loopback is local-direct by definition, with or without
/// any interface knowledge; fe80::/10 link-local is local-direct too.
#[test]
fn ipv6_loopback_and_link_local_classify_local_direct() {
    assert_eq!(
        ak_net::classify::classify(IpAddr::V6(Ipv6Addr::LOCALHOST), &[]),
        PathKind::LocalDirect
    );
    assert_eq!(
        ak_net::classify::classify(
            IpAddr::V6(Ipv6Addr::from([0xfe80, 0, 0, 0, 1, 1, 1, 1])),
            &[]
        ),
        PathKind::LocalDirect
    );
    assert!(ak_net::classify::is_ipv6_link_local(Ipv6Addr::from([
        0xfe80, 0, 0, 0, 0, 0, 0, 9
    ])));
}

/// L2 channel layer: both endpoints bind `[::1]:0`, the QUIC+TLS handshake
/// succeeds over IPv6 loopback, identity pins hold, and both sides classify
/// the path LocalDirect (loopback family, not a v4 fallback).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipv6_loopback_channel_handshake_pins_identity_and_reports_local_direct() {
    if !ipv6_loopback_or_skip() {
        return;
    }
    let server_key = DeviceKeyPair::generate();
    let client_key = DeviceKeyPair::generate();
    let server_bundle = ak_identity::tls::make_self_signed(&server_key);
    let client_bundle = ak_identity::tls::make_self_signed(&client_key);

    let server = DirectEndpoint::bind(v6_loopback(0), &server_bundle)
        .await
        .expect("[::1]:0 server bind (Windows IPv6 loopback must be available)");
    let client = DirectEndpoint::bind(v6_loopback(0), &client_bundle)
        .await
        .expect("[::1]:0 client bind");

    let server_addr = server.local_addr().expect("server local addr");
    assert_eq!(server_addr.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
    assert_ne!(server_addr.port(), 0);
    let client_addr = client.local_addr().expect("client local addr");
    assert_eq!(client_addr.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));

    let accept_task = tokio::spawn(async move { server.accept(&|_| true).await });
    let client_channel = client
        .connect(server_addr, &server_bundle.fingerprint)
        .await
        .expect("QUIC+TLS handshake over [::1]");
    let server_channel = accept_task
        .await
        .expect("accept task panicked")
        .expect("server accept over [::1]");

    // Identity pins in both directions over the v6 path.
    assert_eq!(
        client_channel.peer_fingerprint(),
        &server_bundle.fingerprint
    );
    assert_eq!(
        server_channel.peer_fingerprint(),
        &client_bundle.fingerprint
    );
    // Loopback (v6 family) classifies as a local direct path on both sides.
    assert_eq!(client_channel.path(), PathKind::LocalDirect);
    assert_eq!(server_channel.path(), PathKind::LocalDirect);
}

/// L2 engine layer: a full engine transfer with both binds on `[::1]:0`.
/// Completes, byte-identical, no residue, and the receiver's real bound
/// address is an IPv6 loopback one — the whole data path rode ::1.
#[tokio::test]
async fn ipv6_loopback_engine_transfer_is_byte_identical() {
    if !ipv6_loopback_or_skip() {
        return;
    }
    let base = tempfile::tempdir().unwrap();
    let src = base.path().join("t03-v6-src");
    write_file(
        &src.join("readme.txt"),
        b"t03 ipv6 loopback: both engine binds are [::1]:0",
    );
    write_file(
        &src.join("blob/512k.bin"),
        &common::Lcg::new(0x3003_0000_0000_0001).bytes(512 * 1024),
    );
    write_file(
        &src.join("blob/empty-dir-marker.txt"),
        &common::Lcg::new(0x3003_0000_0000_0002).bytes(3 * 1024),
    );
    let dst = tempfile::tempdir().unwrap();

    let opts = TransferOpts {
        send_bind: v6_loopback(0),
        recv_bind: v6_loopback(0),
        ..TransferOpts::default()
    };
    let raw = try_run_transfer_opts(&src, dst.path(), 16, ConflictPolicy::Fail, 120, opts).await;
    let send_report = raw.send.expect("send over [::1] must succeed");
    let recv_report = raw.recv.expect("receive over [::1] must succeed");

    // The data path really was IPv6 loopback end to end.
    assert_eq!(raw.recv_local_addr.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
    assert!(
        raw.recv_local_addr.port() != 0,
        "receiver must report a concrete ephemeral port"
    );

    assert_eq!(
        send_report.files,
        common::snapshot_tree(&src).entry_count(),
        "Report.files counts manifest entries (files + dirs)"
    );
    assert_eq!(send_report.bytes, recv_report.bytes);
    assert_eq!(send_report.job_id, recv_report.job_id);
    assert_eq!(send_report.resumed_chunks, 0);
    assert_trees_identical(&src, dst.path());
    assert_no_part_files(dst.path());
}

// ---------------------------------------------------------------------------
// CR-P1-02 改法第 1 条 (REVIEW §4.1): the v1 TASK-CODE path over a
// dual-stack receiver with IPv6 candidates. Everything above drives the
// engine layer directly; the addition below drives the real product path
// — `ak-cli registry-server` + `ak-cli task code-recv` + `ak-cli task
// join-send` subprocesses — and proves (1) the receiver binds dual-stack
// and its DERIVED advertisement carries the IPv6 loopback (fe80 never
// rides), (2) a full task transfer completes through that path, and
// (3) with [::1] leading the candidate list (`--advertise ::1`, the
// unchanged manual-advertise escape hatch) the QUIC transfer genuinely
// rides the IPv6 leg ("connected via [::1]"). Same-host IPv6 loopback is
// still ::1, not a cross-network IPv6 claim — that boundary is the file
// header's.
// ---------------------------------------------------------------------------

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

/// Q-N3 (reviews 19 and 20): what a report may show, on synthetic
/// lines — the secrets vanish and the cause of a fault stays.
#[test]
fn report_redaction_hides_codes_fingerprints_ids_paths_and_foreign_addresses() {
    // The task code: grouped, lowercase, ungrouped, inside `key=value`.
    assert_eq!(
        redact("join with 'AKI1-RXBM-2ZJG-GPSV-VAXH-NJ9P-CHGK-DSFZ-4V05' now"),
        "join with 'AKI1-<code>' now"
    );
    assert_eq!(
        redact("join with aki1-rxbm-2zjg-gpsv-vaxh-nj9p-chgk-dsfz-4v05 now"),
        "join with AKI1-<code> now"
    );
    assert_eq!(
        redact("code=AKI1RXBM2ZJGGPSVVAXHNJ9PCHGKDSFZ4V05;"),
        "code=AKI1-<code>;"
    );
    // A shorter run after the prefix is something else and stays.
    assert_eq!(redact("prefix AKI1-XXXX stays"), "prefix AKI1-XXXX stays");

    // The registry fingerprint, a pairing id, quotes and parentheses kept.
    assert_eq!(
        redact("fp \"3553befe995cc81c0557d05e1b99cc785810538eddd27d80b3a4be5f81768efc\""),
        "fp \"<hex>\""
    );
    assert_eq!(
        redact("owner pairing flow failed (9053fa41d556827c7bc97bc2cfe93505): x"),
        "owner pairing flow failed (<hex>): x"
    );
    // The receiver's paired line: the peer stays when it is loopback, the
    // pairing id after it does not.
    assert_eq!(
        redact("[task] paired; peer 127.0.0.1:53421 (task 9053fa41d556827c7bc97bc2cfe93505)"),
        "[task] paired; peer 127.0.0.1:53421 (task <hex>)"
    );
    assert_eq!(
        redact("pairing=9053fa41d556827c7bc97bc2cfe93505"),
        "pairing=<hex>"
    );
    // A short device prefix, times and small numbers stay.
    assert_eq!(
        redact("v2 device c805e392 online 14:40:23 0.29 s"),
        "v2 device c805e392 online 14:40:23 0.29 s"
    );
    assert_eq!(
        redact("version 0.1.0 (256.00 KiB) at 14:40:23.5"),
        "version 0.1.0 (256.00 KiB) at 14:40:23.5"
    );

    // A quoted path with spaces (a `Debug` argv): the closing quote may
    // carry the punctuation after it.
    assert_eq!(
        redact("\"--id-dir\" \"C:\\Users\\John Doe\\t03 x\\device.key\", \"task\" \"code-recv\""),
        "\"--id-dir\" \"<path>\", \"task\" \"code-recv\""
    );
    assert_eq!(
        redact("open \"C:\\lab\\a b\", cause=timeout"),
        "open \"<path>\", cause=timeout"
    );
    assert_eq!(
        redact("open \"C:\\lab\\a b\": cause=timeout"),
        "open \"<path>\": cause=timeout"
    );
    // An unquoted path with spaces, a longer one, and a relative one.
    assert_eq!(
        redact("created new device key in C:\\Users\\John Doe\\device.key"),
        "created new device key in <path>"
    );
    assert_eq!(
        redact("created new device key in C:\\Users\\A B C D E F G H\\device.key"),
        "created new device key in <path>"
    );
    assert_eq!(
        redact("created new device key in ..\\id dir two\\device.key"),
        "created new device key in <path>"
    );
    assert_eq!(
        redact("cannot read C:\\Program Files (x86)\\Common Files\\x\\device.key: missing"),
        "cannot read <path>: missing"
    );
    // The path may end inside its word or right before a flag.
    assert_eq!(
        redact("on tls 10.1.0.43:54091 (db C:\\Users\\RUNNER~1\\AppData\\registry.db); no file routes exist"),
        "on tls <addr>:54091 (db <path>); no file routes exist"
    );
    assert_eq!(
        redact("--id-dir=C:\\x y\\id --registry-fp=3553befe995cc81c0557d05e1b99cc785810538eddd27d80b3a4be5f81768efc --server 10.1.0.43:54091"),
        "--id-dir=<path> --registry-fp=<hex> --server <addr>:54091"
    );
    assert_eq!(
        redact("wrote the journal to src/main.rs and continued"),
        "wrote the journal to <path> and continued"
    );
    // A bare file name and a quoted name after a word that introduces one.
    assert_eq!(
        redact("cannot load device key in device.key: missing"),
        "cannot load device key in <path>: missing"
    );
    assert_eq!(
        redact("[task] the peer wants to send 1 file(s) (256.00 KiB under \"zz-diag-send-src\") into C:\\Users\\RUNNER~1\\AppData\\Local\\Temp"),
        "[task] the peer wants to send 1 file(s) (256.00 KiB under \"<name>\") into <path>"
    );
    assert_eq!(
        redact("(256.00 KiB under \"My Photos 2024\") into C:\\x"),
        "(256.00 KiB under \"<name>\") into <path>"
    );
    // Prose with a slash or a dot is not a path.
    assert_eq!(
        redact("accept? [Y/n] read/write and/or target/debug 0.29 s"),
        "accept? [Y/n] read/write and/or target/debug 0.29 s"
    );

    // The cause stays: a path never runs on into the next line.
    assert_eq!(
        redact("Error: cannot load device key in C:\\lab\\a b\\id\n\nCaused by:\n    No such file or directory (os error 2)"),
        "Error: cannot load device key in <path>\n\nCaused by:\nNo such file or directory (os error 2)"
    );
    assert_eq!(
        redact("in C:\\lab\\a b: The system cannot find the file specified. (os error 2)"),
        "in <path>: The system cannot find the file specified. (os error 2)"
    );
    assert_eq!(
        redact("in C:\\lab\\a b (os error 2)"),
        "in <path> (os error 2)"
    );

    // Addresses: loopback and unspecified stay with their port; others
    // keep only the port — v4, v6, bracketed with a port, with a zone id,
    // quoted, and inside `key=value`.
    assert_eq!(
        redact("bound [::1]:63049 via 127.0.0.9:51845"),
        "bound [::1]:63049 via 127.0.0.9:51845"
    );
    assert_eq!(
        redact("receiver bound [::]:53421 on 0.0.0.0:53421 via ::ffff:127.0.0.1"),
        "receiver bound [::]:53421 on 0.0.0.0:53421 via ::ffff:127.0.0.1"
    );
    assert_eq!(
        redact("stun reflexive 172.206.23.55:33858 (queried)"),
        "stun reflexive <addr>:33858 (queried)"
    );
    assert_eq!(
        redact("candidate fe80::1 and 10.1.0.62:62070"),
        "candidate <addr> and <addr>:62070"
    );
    assert_eq!(
        redact("via [2001:db8::7]:443 and [2001:db8::7]"),
        "via <addr>:443 and <addr>"
    );
    assert_eq!(
        redact("on fe80::1%12 (link-local) from '10.1.0.43:54091' peer=10.1.0.43:54091"),
        "on <addr> (link-local) from '<addr>:54091' peer=<addr>:54091"
    );

    // A spawn failure names flags and subcommands, never values: a flag
    // with a value shows the flag's name only.
    assert_eq!(
        argv_summary(&[
            "--id-dir".to_string(),
            "C:\\x y\\id".to_string(),
            "task".to_string(),
            "join-send".to_string(),
            "AKI1-RXBM-2ZJG-GPSV-VAXH-NJ9P-CHGK-DSFZ-4V05".to_string(),
            "C:\\p".to_string(),
            "--registry-fp=3553befe995cc81c0557d05e1b99cc785810538eddd27d80b3a4be5f81768efc"
                .to_string(),
            "-v".to_string(),
            "photos".to_string(),
        ]),
        "--id-dir <value> task join-send <value> <value> --registry-fp=<value> <value> <value>"
    );
}

/// A synthetic task code in both forms the parser takes (the symbols are
/// from the Crockford alphabet, as a real one's are).
fn synthetic_code() -> (&'static str, &'static str) {
    (
        "AKI1-0Z9Y-0Z9Y-0Z9Y-0Z9Y-0Z9Y-0Z9Y-0Z9Y-0Z9Y",
        "AKI10Z9Y0Z9Y0Z9Y0Z9Y0Z9Y0Z9Y0Z9Y0Z9Y",
    )
}

/// The text a closure panicked with.
fn panic_text(run: impl FnOnce()) -> String {
    let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        .expect_err("the assertion must fail");
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_string();
    }
    panic!("the panic carried neither a String nor a &str");
}

/// Plan of 2026-11-28 (after review 21), section A: the word shapes the
/// redaction missed. One table, and every input is redacted on its own, so
/// one run reports every leak, swallowed cause or second panic.
#[test]
fn redaction_covers_the_word_shapes_review_21_found() {
    let (code, ungrouped) = synthetic_code();
    let long_hex = "f".repeat(32);
    let cases: Vec<(&str, String, String)> = vec![
        (
            "a note in full-width brackets",
            "（说明）".into(),
            "（说明）".into(),
        ),
        (
            "an address in full-width brackets",
            "（192.0.2.7:41）".into(),
            "（<addr>:41）".into(),
        ),
        (
            "a name in curly quotes",
            "under “Alpha,Beta”".into(),
            "under “<name>”".into(),
        ),
        (
            "an address behind a parenthesis",
            "no candidate accepted the connection (192.0.2.7:41: permission denied)".into(),
            "no candidate accepted the connection (<addr>:41: permission denied)".into(),
        ),
        (
            "a code with a tail letter",
            format!("{code}q"),
            "AKI1-<code>q".into(),
        ),
        (
            "an ungrouped code with a suffix",
            format!("{ungrouped}-suffix"),
            "AKI1-<code>-suffix".into(),
        ),
        (
            "a lower-case code with a tail",
            format!("{}abc", code.to_ascii_lowercase()),
            "AKI1-<code>abc".into(),
        ),
        (
            "a code behind a word",
            format!("face{code}"),
            "faceAKI1-<code>".into(),
        ),
        (
            "a code behind a long hex run",
            format!("{long_hex}{code}"),
            "<hex>AKI1-<code>".into(),
        ),
        (
            "a name in straight quotes",
            "under \"Alpha,Beta\"".into(),
            "under \"<name>\"".into(),
        ),
        (
            "a name, then a word",
            "under \"Alpha, Beta\", failed".into(),
            "under \"<name>\", failed".into(),
        ),
        (
            "a quoted path",
            "open \"/lab/Alpha,Beta\"".into(),
            "open \"<path>\"".into(),
        ),
        ("a bare directory", "in /private".into(), "in <path>".into()),
        (
            "a path with spaces",
            "in /var/cache/x permission denied".into(),
            "in <path> permission denied".into(),
        ),
        (
            "a path with spaces, a cause and an OS code",
            "in /lab/a b Permission denied (os error 13)".into(),
            "in <path> Permission denied (os error 13)".into(),
        ),
        (
            "a path, a cause, and a path again",
            "in /lab/a permission denied/leaf".into(),
            "in <path>".into(),
        ),
        (
            "a path and unclassified words",
            "in /lab/a unclassified words".into(),
            "in <path>".into(),
        ),
    ];
    check_redaction_cases("the word shapes review 21 found", &cases, 4);
}

/// Whether a validator is made to fail on purpose: a child copy of this
/// program asks for it (`a_failing_validator_prints_the_case_and_not_its_texts`),
/// so that what a failing validator prints can be scanned.
fn validator_fault() -> bool {
    std::env::var_os("AK_T03_VALIDATOR_FAULT_CHILD").is_some()
}

/// Every case of a redaction table, redacted on its own. A failure is
/// collected per case and reported by the table, the case's number and name
/// and how it went wrong — it panicked, or what came out differs. The
/// input, the expected and the actual text are never printed: the cases are
/// built of secrets, and a failing validator must not be the leak (review
/// 23). With a fault asked for, case `fault` is made to differ on purpose.
fn check_redaction_cases(table: &str, cases: &[(&str, String, String)], fault: usize) {
    let mut wrong = Vec::new();
    for (index, (name, input, expected)) in cases.iter().enumerate() {
        let expected = if validator_fault() && index == fault {
            "made to differ on purpose"
        } else {
            expected.as_str()
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| redact(input))) {
            Ok(actual) if actual == expected => {}
            Ok(_) => wrong.push(format!("{table}, case {index} ({name}): differs")),
            Err(_) => wrong.push(format!("{table}, case {index} ({name}): panicked")),
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}
/// Plan of 2026-11-28 (after review 22), section A: the exits the redaction
/// still had — a code behind a path's comma or a closing quote, a name in
/// a Debug string, a daemon's event line, a path with a file name in a
/// middle part. One table; every input is redacted on its own.
#[test]
fn redaction_covers_the_exits_review_22_found() {
    let (code, ungrouped) = synthetic_code();
    let long_hex = "f".repeat(32);
    let fingerprint = "9f".repeat(32);
    let peer = "e9".repeat(16);
    let listening = "{\"type\":\"listening\",\"addr\":\"0.0.0.0:41661\",\"port\":41661,\
                     \"fingerprint\":\"PRIVATE-FP\",\"name\":\"Private Name\",\"mdns\":true,\
                     \"candidates\":[\"100.64.164.2:41661\",\"127.0.0.1:41661\",\
                     \"[2001:db8::7]:41661\",\"::ffff:127.0.0.1\",\"::ffff:100.64.164.2\",\
                     \"[::1]:41661\"]}"
        .replace("PRIVATE-FP", &fingerprint);
    let listening_shown = "{\"type\":\"listening\",\"addr\":\"0.0.0.0:41661\",\"port\":41661,\
                           \"fingerprint\":\"<hex>\",\"name\":\"<name>\",\"mdns\":true,\
                           \"candidates\":[\"<addr>:41661\",\"127.0.0.1:41661\",\"<addr>:41661\",\
                           \"::ffff:127.0.0.1\",\"<addr>\",\"[::1]:41661\"]}";
    let cases: Vec<(&str, String, String)> = vec![
        // A legal code right behind a path's comma.
        (
            "a code right behind a path's comma",
            format!("in /lab/x,{code}"),
            "in <path>,AKI1-<code>".into(),
        ),
        (
            "an ungrouped code behind a path's comma",
            format!("in /lab/x,{ungrouped}"),
            "in <path>,AKI1-<code>".into(),
        ),
        (
            "a lower-case code behind a path's comma",
            format!("in /lab/x,{}", code.to_ascii_lowercase()),
            "in <path>,AKI1-<code>".into(),
        ),
        (
            "a long hex run and a code behind a path's comma",
            format!("in /lab/x,{long_hex}{code}"),
            "in <path>,<hex>AKI1-<code>".into(),
        ),
        // A code and a path behind a closing quote and a comma (a quoted
        // word after `open` is a name, as before).
        (
            "a code behind a closing quote and a comma",
            format!("open \"a\",\"{code}\""),
            "open \"<name>\",\"AKI1-<code>\"".into(),
        ),
        (
            "a path behind a closing quote and a comma",
            "open \"a\",\"C:\\\\Private Dir\\\\leaf\"".to_string(),
            "open \"<name>\",\"<path>\"".to_string(),
        ),
        (
            "an unquoted path behind a comma",
            "open \"a\",C:\\x y\\id".to_string(),
            "open \"<name>\",<path>".to_string(),
        ),
        // A name in a Debug string (`under {root:?}`): starting like an
        // address, with an escaped quote, a path, never closed.
        (
            "a Debug name that starts like an address",
            "under \"192.0.2.7 Tailword\"".to_string(),
            "under \"<name>\"".to_string(),
        ),
        (
            "a Debug name with an escaped quote",
            "under \"a b\\\"c d\"".into(),
            "under \"<name>\"".into(),
        ),
        (
            "a Debug path",
            "under \"C:\\\\Private Dir\\\\leaf\"".to_string(),
            "under \"<path>\"".to_string(),
        ),
        (
            "a Debug string never closed",
            "under \"never closed".to_string(),
            "under \"<unterminated>".to_string(),
        ),
        // A daemon's event line: the type, ports, loopback and unspecified
        // addresses stay; other addresses, the fingerprint and the name go.
        ("a daemon's listening event", listening.clone(), listening_shown.to_string()),
        (
            "a daemon's event behind a stream tag",
            format!("out: {listening}"),
            format!("out: {listening_shown}"),
        ),
        (
            "a daemon's job_done event",
            format!(
                "{{\"type\":\"job_done\",\"id\":\"{peer}\",\"files\":1,\"bytes\":4194304,\
                 \"duration_ms\":182,\"resumed\":0,\"peer\":\"{peer}\"}}"
            ),
            "{\"type\":\"job_done\",\"id\":\"<hex>\",\"files\":1,\"bytes\":4194304,\
             \"duration_ms\":182,\"resumed\":0,\"peer\":\"<hex>\"}"
                .to_string(),
        ),
        (
            "a daemon's job_started event with nulls",
            "{\"type\":\"job_started\",\"peer\":null,\"id\":null}".to_string(),
            "{\"type\":\"job_started\",\"peer\":null,\"id\":null}".to_string(),
        ),
        // An address inside a message, and a path inside an escaped one
        // (the word before the colon goes with the path: a free word
        // behind a path with spaces cannot be told from a part of it).
        (
            "an address inside a message",
            "{\"type\":\"error\",\"message\":\"no candidate accepted the connection (10.1.0.43:41: permission denied)\"}".to_string(),
            "{\"type\":\"error\",\"message\":\"no candidate accepted the connection (<addr>:41: permission denied)\"}".to_string(),
        ),
        (
            "a path inside an escaped message",
            "{\"type\":\"error\",\"message\":\"invite redeem C:\\\\Private Dir\\\\a b failed: the peer went away\"}".to_string(),
            "{\"type\":\"error\",\"message\":\"invite redeem <path>: the peer went away\"}".to_string(),
        ),
        (
            "a name with an escaped quote",
            "{\"type\":\"listening\",\"name\":\"a\\\"b\"}".to_string(),
            "{\"type\":\"listening\",\"name\":\"<name>\"}".to_string(),
        ),
        // Cut off: what parsed is shown, the rest is one placeholder.
        (
            "an event cut off",
            "{\"type\":\"listening\",\"addr\":\"10.1.0.43:41661\",\"por".to_string(),
            "{\"type\":\"listening\",\"addr\":\"<addr>:41661\",<unparsed>".to_string(),
        ),
        // A path with spaces can have a file name in a middle part.
        (
            "a path with a file name in a middle part, a cause and an OS code",
            "in /lab/cache.zip Private Tail/leaf permission denied (os error 13)".to_string(),
            "in <path> permission denied (os error 13)".to_string(),
        ),
        (
            "the same path and unclassified words",
            "in /lab/cache.zip Private Tail/leaf something went wrong".to_string(),
            "in <path>".to_string(),
        ),
        // The control: a path that ends in a file name is complete.
        (
            "the control: a path that ends in a file name",
            "wrote the journal to src/main.rs and continued".to_string(),
            "wrote the journal to <path> and continued".to_string(),
        ),
    ];
    check_redaction_cases("the exits review 22 found", &cases, 1);
}

/// A synthetic display name and a synthetic fingerprint check code, as the
/// CLI prints them (round 26, review 24's R4-11). Neither is a sample of a
/// real run.
const DISPLAY_NAME: &str = "Synthetic Display Name";
const CHECK_CODE: &str = "246-135";

/// Round 26 (review 24's R4-11): what the CLI prints of a device's free
/// display name — `(name …)` behind `mDNS: advertised …` and behind `daemon
/// listening on …` — and of a peer's complete fingerprint check code leaves
/// a report. The short id in front of them and the loopback address with its
/// port stay: they are what a failure of a chain is located by. One table;
/// every input is redacted on its own.
#[test]
fn redaction_hides_the_display_name_and_the_check_code() {
    let cases: Vec<(&str, String, String)> = vec![
        (
            "a daemon's mDNS line",
            format!(
                "mDNS: advertised _ak._udp instance 5a5aa5a5 on port 41661 (name {DISPLAY_NAME})"
            ),
            "mDNS: advertised _ak._udp instance 5a5aa5a5 on port 41661 (name <name>)".to_string(),
        ),
        (
            "a daemon's listening line",
            format!("daemon listening on [::1]:41661 into C:\\lab (name {DISPLAY_NAME})"),
            "daemon listening on [::1]:41661 into <path> (name <name>)".to_string(),
        ),
        (
            "a display name with a closing parenthesis inside it",
            "(name Al)ice)".to_string(),
            "(name <name>)".to_string(),
        ),
        (
            "a display name cut off",
            "into C:\\lab (name Synthetic Disp".to_string(),
            "into <path> (name <name>".to_string(),
        ),
        (
            "an empty display name",
            "(name)".to_string(),
            "(name)".to_string(),
        ),
        (
            "a check code behind `must be`",
            format!("sending 1 path(s) to peer 5a5aa5a5 (its pairing code must be {CHECK_CODE})"),
            "sending 1 path(s) to peer 5a5aa5a5 (its pairing code must be <check code>)"
                .to_string(),
        ),
        (
            "a check code behind a colon",
            format!("pairing code: {CHECK_CODE}"),
            "pairing code: <check code>".to_string(),
        ),
        (
            "a check code at the end of a sentence",
            format!("its pairing code is {CHECK_CODE}."),
            "its pairing code is <check code>.".to_string(),
        ),
        (
            "a check code behind an equals sign",
            format!("code={CHECK_CODE};"),
            "code=<check code>;".to_string(),
        ),
        (
            "a check code in a JSON string",
            format!("{{\"pairing_code\":\"{CHECK_CODE}\"}}"),
            "{\"<key>\":\"<check code>\"}".to_string(),
        ),
        (
            "six bare digits behind the words that name a check code",
            "accept policy: only the peer presenting pairing code 246135".to_string(),
            "accept policy: only the peer presenting pairing code <check code>".to_string(),
        ),
        (
            "the control: six bare digits elsewhere stay",
            "accept policy: 246135 paired peer(s)".to_string(),
            "accept policy: 246135 paired peer(s)".to_string(),
        ),
        (
            "the control: a hyphenated number that is no check code stays",
            "ports 4166-41661 and 12-345".to_string(),
            "ports 4166-41661 and 12-345".to_string(),
        ),
        (
            "the control: a short id and a loopback port stay",
            "peer 5a5aa5a5 at [::1]:41661".to_string(),
            "peer 5a5aa5a5 at [::1]:41661".to_string(),
        ),
    ];
    check_redaction_cases("the display name and the check code", &cases, 0);
}

/// Round 26 (review 24's R4-11), in an actual report — a chain frozen once
/// and rendered — of lines that carry a device's free display name and a
/// peer's complete check code next to what locates a failure: the short
/// ids, the loopback address with its port and the event's type. The values
/// are synthetic.
#[test]
fn a_report_hides_the_display_name_and_the_check_code_and_keeps_what_locates_a_failure() {
    let fingerprint = "9f".repeat(32);
    let listening = format!(
        "{{\"type\":\"listening\",\"addr\":\"[::1]\",\"port\":41661,\"fingerprint\":\"{fingerprint}\",\
         \"name\":\"{DISPLAY_NAME}\",\"mdns\":true,\"candidates\":[\"[::1]:41661\"]}}"
    );
    let receiver = LineLog::synthetic(
        "receiver",
        &[
            listening,
            format!(
                "mDNS: advertised _ak._udp instance 5a5aa5a5 on port 41661 (name {DISPLAY_NAME})"
            ),
            format!("daemon listening on [::1]:41661 into C:\\lab (name {DISPLAY_NAME})"),
            format!("pairing code: {CHECK_CODE}"),
        ],
        &[],
        true,
        Watched::Exited(exit_status(0)),
    );
    let sender = LineLog::synthetic(
        "sender",
        &[
            format!(
                "sending 1 path(s) to peer 5a5aa5a5 (its pairing code must be {CHECK_CODE})"
            ),
            "[send] ready pairing relation 0badf00d (code 1a2b3c4d): requesting scheduler admission"
                .to_string(),
            "accept policy: only the peer presenting pairing code 246135".to_string(),
        ],
        &[],
        true,
        Watched::Exited(exit_status(0)),
    );
    let text = freeze(&[("receiver", &receiver), ("sender", &sender)]).render();
    for (category, value) in [
        ("the display name", DISPLAY_NAME),
        ("the check code", CHECK_CODE),
        ("the check code without its hyphen", "246135"),
        ("the fingerprint", fingerprint.as_str()),
    ] {
        assert!(!text.contains(value), "the report shows {category}");
    }
    for kept in [
        "\"type\":\"listening\"",
        "\"port\":41661",
        "\"name\":\"<name>\"",
        "\"fingerprint\":\"<hex>\"",
        "\"[::1]:41661\"",
        "instance 5a5aa5a5 on port 41661 (name <name>)",
        "listening on [::1]:41661 into <path> (name <name>)",
        "pairing code: <check code>",
        "to peer 5a5aa5a5 (its pairing code must be <check code>)",
        "ready pairing relation 0badf00d (code 1a2b3c4d)",
        "presenting pairing code <check code>",
    ] {
        assert!(text.contains(kept), "the report lost {kept:?}");
    }
}

/// Plan of 2026-11-30 (after review 23), section A: the validator itself
/// made to fail, in a child copy of this program, so that what is scanned
/// is the real stderr and stdout — the hook's panic and the harness's own
/// listing of the failure. It names the table, the case and how it went
/// wrong; none of the secrets the cases are built of reaches the output.
#[test]
fn a_failing_validator_prints_the_case_and_not_its_texts() {
    const CHILD: &str = "AK_T03_VALIDATOR_FAULT_CHILD";
    const TEST: &str = "a_failing_validator_prints_the_case_and_not_its_texts";
    if std::env::var_os(CHILD).is_some() {
        // The child: both tables with one case of each made to differ on
        // purpose (see `check_redaction_cases`); the hook writes each
        // panic out; then this test fails as the child's own failure.
        for table in [
            redaction_covers_the_word_shapes_review_21_found as fn(),
            redaction_covers_the_exits_review_22_found as fn(),
            redaction_hides_the_display_name_and_the_check_code as fn(),
        ] {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(table));
        }
        panic!("the child fails on purpose");
    }
    let mut command = std::process::Command::new(std::env::current_exe().expect("this program"));
    command.args(["--exact", TEST, "--nocapture", "--test-threads=1"]);
    command.env(CHILD, "1");
    let output = command.output().expect("start the child test process");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(!output.status.success(), "the child must fail");
    assert!(
        text.contains("test result: FAILED. 0 passed; 1 failed"),
        "the child must have run this one test"
    );
    // The two failures by name, and nothing else of the cases.
    for named in [
        "the word shapes review 21 found, case 4 (a code with a tail letter): differs",
        "the exits review 22 found, case 1 (an ungrouped code behind a path's comma): differs",
    ] {
        assert!(
            text.contains(named),
            "the child's output lacks a failure's name"
        );
    }
    let secrets: Vec<(&'static str, String)> = review_22_secrets()
        .into_iter()
        .chain([
            ("a long hex run", "f".repeat(32)),
            ("a peer's hex", "e9".repeat(16)),
        ])
        .collect();
    // The control: a text that holds every secret is found to hold them all.
    let all = secrets
        .iter()
        .map(|(_, secret)| secret.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        shown_categories(&all, &secrets).len(),
        secrets.len(),
        "the scan's control"
    );
    let shown = shown_categories(&text, &secrets);
    assert!(shown.is_empty(), "the child's output shows: {shown:?}");
}
/// Plan of 2026-11-28, section A: a failing assertion on an external
/// address shows the reason and nothing raw — neither the address nor the
/// `left` / `right` an `assert_eq!` adds by itself.
#[test]
fn a_failing_assertion_on_an_external_address_shows_nothing_raw() {
    let external_v4: SocketAddr = "192.0.2.7:41".parse().unwrap();
    let external_v6: SocketAddr = "[2001:db8::7]:41".parse().unwrap();
    let fake: SocketAddr = "127.0.0.9:53422".parse().unwrap();
    let advertised = "[task] advertising 2 candidate(s): 127.0.0.1:53421 [::1]:53421";
    let sender_log = "[send] trying 1/2: 192.0.2.7:41...\n[send] connected; peer 127.0.0.1:53421";
    let reflexive_line = "[task] stun reflexive 192.0.2.7:41 (queried on the sender socket)";
    let texts = [
        panic_text(|| assert_observed_head_is_advertised(advertised, external_v4)),
        panic_text(|| assert_observed_head_is_advertised(advertised, external_v6)),
        panic_text(|| assert_observed_head_is_fake_or_real(external_v4, fake, 53421, sender_log)),
        panic_text(|| {
            assert_reflexive_is_loopback(external_v4, reflexive_line, "the reflexive address")
        }),
        panic_text(|| {
            assert_reflexive_is_loopback(external_v6, reflexive_line, "the reflexive address")
        }),
    ];
    // A failure names what was found or lost, never the text: the text is
    // what was to be checked for raw values (review 23).
    for text in &texts {
        for raw in ["192.0.2.7", "2001:db8::7", "left:", "right:"] {
            assert!(!text.contains(raw), "the panic text shows {raw:?}");
        }
    }
    assert!(
        texts[0].contains("genuinely advertised"),
        "the assertion on an advertised external address lost its reason"
    );
    assert!(
        texts[2].contains("fake or the punch-revealed"),
        "the assertion on a fake or a punch-revealed address lost its reason"
    );
    assert!(
        texts[3].contains("the reflexive address"),
        "the assertion on a reflexive address lost its reason"
    );
}

/// Plan of 2026-11-28, section A: the whole panic text of test 1's UDP
/// failure on a synthetic report — the secrets are gone, the cause stays,
/// and the report itself survives the wide punctuation the CLI prints.
#[test]
fn the_udp_failure_report_hides_secrets_and_keeps_the_cause() {
    let (code, _) = synthetic_code();
    let fingerprint = "9f".repeat(32);
    let receiver = LineLog::synthetic(
        "receiver",
        &[
            format!("[task] paired; peer 192.0.2.7:53421 (task {fingerprint})"),
            format!("the peer joins with: ak-cli task join-send '{code}' <PATHS...>"),
        ],
        &[
            "created new device key in C:\\Users\\Public User\\t03 x\\device.key".to_string(),
            "无法加载/新建 device.key（C:\\Users\\Public User\\t03 x\\device.key）：系统找不到指定的文件。 (os error 2)".to_string(),
        ],
        false,
        Watched::Running,
    );
    let sender = LineLog::synthetic(
        "sender",
        &[],
        &["[task] joining the task code at the registry...".to_string()],
        false,
        Watched::Running,
    );
    let registry = LineLog::synthetic(
        "registry",
        &[],
        &[
            format!("v2 registry server listening on tls 192.0.2.7:54364 (registry {fingerprint})"),
            "（192.0.2.7:41）".to_string(),
        ],
        false,
        Watched::Running,
    );
    let chain = [
        ("receiver", &receiver),
        ("sender", &sender),
        ("registry", &registry),
    ];
    let joiner_exit = JoinerExit {
        at_ms: since_origin_ms(),
        status: "exit code: 1".to_string(),
    };
    // The start of the watching is given on the report's clock (review 23):
    // the chain's first line is the report's zero, 317 ms before the start.
    let origin = [&receiver, &sender, &registry]
        .into_iter()
        .filter_map(|log| log.earliest_ms())
        .min()
        .unwrap_or_default();
    let text = panic_text(|| {
        assert_punch_arrived(
            &PunchWatched {
                end: WatchEnd::Deadline,
                exit: Some(joiner_exit),
                deadline_ms: since_origin_ms() + 30_000,
            },
            &PunchWatch::default(),
            53421,
            origin + 317,
            since_origin_ms() + 30_000,
            64169,
            "receiver",
            &chain,
        )
    });
    // A failure names the category found or what was lost, never the raw
    // value and never the text (review 23).
    for (category, raw) in [
        ("the task code", code),
        ("a fingerprint", fingerprint.as_str()),
        ("a name", "Public User"),
        ("an external address", "192.0.2.7"),
        ("an unparsed phrase", "char boundary"),
    ] {
        assert!(!text.contains(raw), "the punch report shows {category}");
    }
    for kept in [
        "系统找不到指定的文件",
        "(os error 2)",
        "watching from +317 ms",
        "no end line yet",
    ] {
        assert!(text.contains(kept), "the punch report lost {kept:?}");
    }
    for placeholder in ["<addr>:53421", "<path>", "AKI1-<code>", "<hex>"] {
        assert!(
            text.contains(placeholder),
            "the punch report lacks {placeholder:?}"
        );
    }
    // Each process once.
    for heading in ["--- receiver (", "--- sender (", "--- registry ("] {
        assert_eq!(
            text.matches(heading).count(),
            1,
            "{heading} not exactly once in the punch report"
        );
    }
}

/// A synthetic pairing id, whole, as a log that printed one would carry it.
const SYNTHETIC_PAIRING: &str = "0badf00dc0ffee0badcacafebabebabe";

/// What must not reach a report through the exits below, by category: the
/// secrets review 22 found in the retained reports, and a whole pairing id
/// (the scan list of review 23).
fn review_22_secrets() -> Vec<(&'static str, String)> {
    let (code, ungrouped) = synthetic_code();
    vec![
        ("the task code", code.to_string()),
        ("the ungrouped task code", ungrouped.to_string()),
        ("the daemon's name", "Private Name".to_string()),
        ("an external address", "100.64.164.2".to_string()),
        ("a private path's middle part", "Private Tail".to_string()),
        ("a name's tail word", "Tailword".to_string()),
        ("an escaped name's tail", "ce dee".to_string()),
        ("a private directory", "Private Dir".to_string()),
        ("a fingerprint", "9f".repeat(32)),
        ("a pairing id", SYNTHETIC_PAIRING.to_string()),
        // Round 26 (review 24's R4-11): a device's free display name and a
        // peer's complete check code.
        ("the daemon's display name", DISPLAY_NAME.to_string()),
        ("a check code", CHECK_CODE.to_string()),
        ("a check code without its hyphen", "246135".to_string()),
    ]
}

/// The categories of `secrets` that `text` shows.
fn shown_categories(text: &str, secrets: &[(&'static str, String)]) -> Vec<&'static str> {
    let mut categories: Vec<&str> = Vec::new();
    for (category, secret) in secrets {
        if text.contains(secret.as_str()) && !categories.contains(category) {
            categories.push(category);
        }
    }
    categories
}

/// A chain whose logs carry the secrets review 22 found: a daemon's event
/// line, a Debug name with an escaped quote, a path with a file name in a
/// middle part, codes behind a path and a comma, and a whole pairing id.
fn review_22_chain() -> (LineLog, LineLog, LineLog) {
    let (code, ungrouped) = synthetic_code();
    let listening = format!(
        "{{\"type\":\"listening\",\"addr\":\"0.0.0.0:41661\",\"port\":41661,\
         \"fingerprint\":\"{}\",\"name\":\"Private Name\",\"mdns\":true,\
         \"candidates\":[\"100.64.164.2:41661\",\"127.0.0.1:41661\"]}}",
        "9f".repeat(32)
    );
    let receiver = LineLog::synthetic(
        "receiver",
        &[
            listening,
            format!(
                "mDNS: advertised _ak._udp instance 5a5aa5a5 on port 41661 (name {DISPLAY_NAME})"
            ),
            format!("sending 1 path(s) to peer 5a5aa5a5 (its pairing code must be {CHECK_CODE})"),
            "[task] the peer wants to send 1 file(s) (1 KiB under \"a b\\\"ce dee\") \
             into C:\\Private Dir\\leaf"
                .to_string(),
            "under \"192.0.2.7 Tailword\"".to_string(),
            "in /lab/cache.zip Private Tail/leaf permission denied (os error 13)".to_string(),
            format!("in /lab/x,{ungrouped}"),
            format!("[send] trying {code} at 192.0.2.7:41"),
            format!("[task] paired as {SYNTHETIC_PAIRING} with the peer"),
        ],
        &[
            format!("Error: invite redeem C:\\Private Dir\\{ungrouped}"),
            "under \"never closed".to_string(),
        ],
        true,
        Watched::Exited(exit_status(1)),
    );
    let sender = LineLog::synthetic(
        "sender",
        &["[task] joining the task code at the registry...".to_string()],
        &[],
        false,
        Watched::Running,
    );
    let registry = LineLog::synthetic(
        "registry",
        &[],
        &["v2 registry server listening on tls 0.0.0.0:41661".to_string()],
        false,
        Watched::Running,
    );
    (receiver, sender, registry)
}

/// Plan of 2026-11-28 (after review 22), section A: the secrets review 22
/// found, through the real exits — a wait that gives up because the
/// process ended with an error, and test 1's punch assertion — with the
/// whole panic read. What must not be there is looked for by category, and
/// a failure names the categories only, never the text.
#[test]
fn the_wait_and_punch_exits_show_none_of_the_review_22_secrets() {
    let (receiver, sender, registry) = review_22_chain();
    let chain = [
        ("receiver", &receiver),
        ("sender", &sender),
        ("registry", &registry),
    ];
    let waited = panic_text(|| {
        receiver.wait_for_stream(
            Stream::Stdout,
            "never on stdout",
            // Budget left when the receiver is seen to be over: the wait
            // stops early. A zero budget is the deadline, and then the wait
            // has run out in time (review 23).
            std::time::Duration::from_secs(30),
            &chain[1..],
        );
    });
    let punched = panic_text(|| {
        let deadline_ms = since_origin_ms() + 30_000;
        assert_punch_arrived(
            &PunchWatched {
                end: WatchEnd::Deadline,
                exit: None,
                deadline_ms,
            },
            &PunchWatch::default(),
            41,
            0,
            deadline_ms,
            41,
            "receiver",
            &chain,
        )
    });
    let secrets = review_22_secrets();
    for (exit, text) in [
        ("the wait's report", &waited),
        ("the punch report", &punched),
    ] {
        let shown = shown_categories(text, &secrets);
        assert!(shown.is_empty(), "{exit} shows: {shown:?}");
        for kept in [
            "(os error 13)",
            "127.0.0.1:41661",
            "<addr>:41661",
            "\"port\":41661",
            "Error: invite redeem <path>",
            "under \"<name>\"",
            "AKI1-<code>",
            // Round 26: what locates a failure stays.
            "instance 5a5aa5a5 on port 41661 (name <name>)",
            "to peer 5a5aa5a5 (its pairing code must be <check code>)",
        ] {
            assert!(text.contains(kept), "{exit} lost {kept:?}");
        }
        for heading in ["--- receiver (", "--- sender (", "--- registry ("] {
            assert_eq!(
                text.matches(heading).count(),
                1,
                "{heading} twice in {exit}"
            );
        }
    }
    assert!(
        waited.contains("stopped early: receiver had already ended without success"),
        "the wait's reason"
    );
}

/// Plan of 2026-11-28 (after review 22), section A: the same exits failing
/// in a child copy of this test program, so that what is scanned is the
/// real stderr and stdout — the default hook's panic and the harness's own
/// listing of the failure — not only the panic payload. Each pipe is
/// scanned on its own, and the wait fails the way test 1's does when a
/// process ended badly with budget left: it stops early (round 26, review
/// 24's R1-5 — it used to be given no budget, which is the deadline, and
/// so it ran out in time instead).
#[test]
fn a_failing_child_process_prints_none_of_the_review_22_secrets() {
    const CHILD: &str = "AK_T03_REPORT_LEAK_CHILD";
    const TEST: &str = "a_failing_child_process_prints_none_of_the_review_22_secrets";
    let (receiver, sender, registry) = review_22_chain();
    let chain = [
        ("receiver", &receiver),
        ("sender", &sender),
        ("registry", &registry),
    ];
    let others = &chain[1..];
    if std::env::var_os(CHILD).is_some() {
        // The child: the punch report is written out as a hook would, then
        // the wait fails for real.
        eprintln!(
            "{}",
            panic_text(|| {
                let deadline_ms = since_origin_ms() + 30_000;
                assert_punch_arrived(
                    &PunchWatched {
                        end: WatchEnd::Deadline,
                        exit: None,
                        deadline_ms,
                    },
                    &PunchWatch::default(),
                    41,
                    0,
                    deadline_ms,
                    41,
                    "receiver",
                    &chain,
                )
            })
        );
        // …and (round 26, review 24's cross-section hint) the report of a
        // start that fails — a marker inside a path in its tag and in a
        // value of its arguments — and of a wait that gives up while this
        // thread's registry has a database the snapshot cannot read: the
        // snapshot's own answer carries markers.
        let [error, .., tag, kind, stderr_marker] = MARKERS;
        let scratch = tempfile::tempdir().expect("a temporary directory");
        let missing = scratch.path().join("no-such-program");
        let tag_text = format!("receiver C:\\{tag} dir\\leaf");
        let args = [
            "--id-dir".to_string(),
            format!("C:\\{tag} dir\\id"),
            "task".to_string(),
        ];
        eprintln!(
            "{}",
            panic_text(|| {
                drop(Proc::spawn_program(&missing, &tag_text, &args, &[]));
            })
        );
        let registry = LineLog::synthetic(
            "registry",
            &["v2 pairing registry on tls 127.0.0.1:41661".to_string()],
            &[],
            true,
            Watched::Exited(exit_status(0)),
        );
        common::report::register_registry(&registry, scratch.path().join("registry.db"));
        let script = stand_in_script(
            scratch.path(),
            &format!(
                "import sys\nsys.stdout.buffer.write(b'{{\"ok\": false, \"error_kind\": \"{kind}\", \
                 \"error\": \"{error} [WinError 32] {stderr_marker}\"}}')\n"
            ),
        );
        let _held = common::report::hold_snapshot_script(script);
        let waiting = LineLog::synthetic("waiting", &[], &[], false, Watched::Running);
        eprintln!(
            "{}",
            panic_text(|| {
                waiting.wait_for_stream(
                    Stream::Stdout,
                    "never comes",
                    std::time::Duration::from_millis(50),
                    &[],
                );
            })
        );
        // The same exit as the parent's check of it: budget left when the
        // receiver is seen to be over, so the wait stops early (round 26).
        receiver.wait_for_stream(
            Stream::Stdout,
            "never on stdout",
            std::time::Duration::from_secs(30),
            others,
        );
        return;
    }
    let mut command = std::process::Command::new(std::env::current_exe().expect("this program"));
    command.args(["--exact", TEST, "--nocapture", "--test-threads=1"]);
    command.env(CHILD, "1");
    let output = command.output().expect("start the child test process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the child must fail");
    // The harness's own listing is on stdout; the hook's panic on stderr.
    assert!(
        stdout.contains("test result: FAILED. 0 passed; 1 failed"),
        "the child must have run this one test"
    );
    // The wait stops early, as it does when there is budget left.
    assert!(
        stderr.contains("stopped early: receiver had already ended without success"),
        "the child's wait did not stop early"
    );
    // Each pipe on its own.
    for (pipe, text) in [("stdout", stdout.as_ref()), ("stderr", stderr.as_ref())] {
        let shown = shown_categories(text, &review_22_secrets());
        assert!(shown.is_empty(), "the child's {pipe} shows: {shown:?}");
    }
    // The control (round 26): what these reports keep is there — the kind
    // and the OS code of the start that failed, the flag without its value,
    // and the snapshot's OS code and stages.
    for kept in [
        "spawn receiver <path> (--id-dir <value> task): NotFound (os error 2)",
        "the database could not be read: <value> (os error 32)",
        "the interpreter started +",
    ] {
        assert!(stderr.contains(kept), "the child's stderr lost {kept:?}");
    }
    // The markers, on both pipes.
    for (pipe, text) in [("stdout", stdout.as_ref()), ("stderr", stderr.as_ref())] {
        let markers = shown_markers(text);
        assert!(markers.is_empty(), "the child's {pipe} shows: {markers:?}");
    }
}

/// The synthetic markers the exits of a report are handed, each a different
/// one: the six of review 23, and (round 26) the three of a start that
/// failed and of a snapshot that could not be read.
const MARKERS: [&str; 9] = [
    "ZQMARKERERROR",
    "ZQMARKERNEEDLE",
    "ZQMARKERNAME",
    "ZQMARKERVALUE",
    "ZQMARKERKEY",
    "ZQMARKERLITERAL",
    "ZQMARKERTAG",
    "ZQMARKERKIND",
    "ZQMARKERSTDERR",
];

/// Which markers `text` shows.
fn shown_markers(text: &str) -> Vec<&'static str> {
    MARKERS
        .iter()
        .filter(|marker| text.contains(**marker))
        .copied()
        .collect()
}

/// Plan of 2026-11-30 (after review 23), section A: the exits of a report
/// that showed what they were handed — the text of a pipe's read error and
/// of the watcher's error, a process's name in a report's heading, the words
/// a wait looked for, the names of the processes it stopped for, a JSON key,
/// the value under `type`, `phase` and `reason`, and a bare literal that is
/// none — each handed a different synthetic marker, through the functions
/// that write a report. What comes out keeps the error's kind and OS code,
/// the known values and the ports; the marker is not in it. A lone `(`
/// does not panic the scanner. A failure names the exit and the check,
/// never the text.
#[test]
fn the_report_exits_review_23_found_show_a_category_not_the_text() {
    let [error, needle, name, value, key, literal, _tag, kind, stderr_marker] = MARKERS;
    let private = |tail: &str| format!("C:\\Private Dir\\{tail}\\leaf");
    let mut wrong: Vec<String> = Vec::new();
    let mut texts: Vec<(&'static str, String)> = Vec::new();
    let process = |out_end: Option<(u128, Option<String>)>,
                   err_end: Option<(u128, Option<String>)>,
                   exit: Watched| common::report::FrozenProcess {
        name: "owner".to_string(),
        out: Vec::new(),
        err: Vec::new(),
        out_end,
        err_end,
        exit,
    };

    // A pipe lost on a read error — each pipe on its own (round 26, review
    // 24's R1-9: only stdout's end was handed a marker) — and the watcher's
    // error: the kind and the OS code stay, the free words do not.
    for (index, (given, kept)) in [
        (
            format!("BrokenPipe {error} (os error 109)"),
            "BrokenPipe (os error 109)".to_string(),
        ),
        (
            format!("{error} (os error 232)"),
            "os error 232".to_string(),
        ),
        (error.to_string(), "an error".to_string()),
    ]
    .into_iter()
    .enumerate()
    {
        for (pipe, out_end, err_end) in [
            ("out", Some((5, Some(given.clone()))), None),
            ("err", None, Some((5, Some(given.clone())))),
        ] {
            let text = process(out_end, err_end, Watched::Running)
                .timeline(0)
                .join("\n");
            if !text.contains(&format!("{pipe}: <pipe lost on a read error: {kept}>")) {
                wrong.push(format!(
                    "a pipe's read error on {pipe}, case {index}: lost what it had to keep"
                ));
            }
            texts.push(("a pipe's read error", text));
        }
        let text = process(None, None, Watched::Unwatched(given))
            .timeline(0)
            .join("\n");
        if !text.contains(&format!("could not poll the child: {kept}")) {
            wrong.push(format!(
                "the watcher's error, case {index}: lost what it had to keep"
            ));
        }
        texts.push(("the watcher's error", text));
    }

    // A process's name in a report's heading: a path, a code, an address
    // and a fingerprint in it are hidden — looked for by category, as the
    // secrets are valid shapes; the heading is still there.
    let (code, _) = synthetic_code();
    for (index, label) in [
        "owner C:\\Private Dir\\leaf".to_string(),
        format!("owner {code}"),
        "owner 100.64.164.2:41".to_string(),
        format!("owner {}", "9f".repeat(32)),
    ]
    .into_iter()
    .enumerate()
    {
        let log = LineLog::synthetic(
            &label,
            &["listening".to_string()],
            &[],
            true,
            Watched::Exited(exit_status(0)),
        );
        let text = freeze(&[(&label, &log)]).render();
        if !text.lines().any(|line| {
            line.starts_with("--- ")
                && line.ends_with("(milliseconds since the first line of this report):")
        }) {
            wrong.push(format!(
                "a report's heading, case {index}: the heading is missing"
            ));
        }
        let shown = shown_categories(&text, &review_22_secrets());
        if !shown.is_empty() {
            wrong.push(format!(
                "a report's heading, case {index}: shows {} secret category(ies)",
                shown.len()
            ));
        }
    }

    // The words a wait looked for, and the names of the processes it
    // stopped for, in a wait that gives up.
    {
        let ended_label = format!("sender {}", private(name));
        let ended = LineLog::synthetic(
            &ended_label,
            &[],
            &[],
            true,
            Watched::Exited(exit_status(1)),
        );
        let waiting = LineLog::synthetic("receiver", &[], &[], false, Watched::Running);
        let text = panic_text(|| {
            waiting.wait_for_stream(
                Stream::Stdout,
                &format!("the peer wants to send under {}", private(needle)),
                // Budget left when the one that ended is seen: the wait
                // stops early (section B: a zero budget is the deadline).
                std::time::Duration::from_secs(30),
                &[(&ended_label, &ended)],
            );
        });
        for kept in [
            "no line of the stdout containing",
            "stopped early:",
            "had already ended without success",
        ] {
            if !text.contains(kept) {
                wrong.push(format!("a wait's report: lost {kept:?}"));
            }
        }
        texts.push(("a wait's report", text));
    }

    // JSON: a key, the value under `type`, `phase` and `reason`, and a bare
    // literal that is none.
    for (index, (given, expected)) in [
        (
            format!("{{\"type\":\"{value}\"}}"),
            "{\"type\":\"<value>\"}".to_string(),
        ),
        (
            format!("{{\"type\":\"starting\",\"phase\":\"{value}\"}}"),
            "{\"type\":\"starting\",\"phase\":\"<value>\"}".to_string(),
        ),
        (
            format!("{{\"type\":\"stopped\",\"reason\":\"{value}\"}}"),
            "{\"type\":\"stopped\",\"reason\":\"<value>\"}".to_string(),
        ),
        (
            format!("{{\"{key}\":\"x\"}}"),
            "{\"<key>\":\"x\"}".to_string(),
        ),
        (
            format!("{{\"type\":\"listening\",\"port\":{literal}}}"),
            "{\"type\":\"listening\",\"port\":<literal>}".to_string(),
        ),
        (
            format!("{{\"type\":\"listening\",\"port\":41{literal}}}"),
            "{\"type\":\"listening\",\"port\":<literal>}".to_string(),
        ),
        // Cut off with a marker behind the cut (round 26, review 24's
        // R1-9): inside a value, a key and a literal.
        (
            format!("{{\"type\":\"starting\",\"phase\":\"{value}"),
            "{\"type\":\"starting\",\"phase\":<unparsed>".to_string(),
        ),
        (
            format!("{{\"type\":\"stopped\",\"reason\":\"shutdown\",\"{key}"),
            "{\"type\":\"stopped\",\"reason\":\"shutdown\",<unparsed>".to_string(),
        ),
        (
            format!("{{\"type\":\"job_done\",\"files\":{literal}"),
            "{\"type\":\"job_done\",\"files\":<literal>".to_string(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let shown = redact(&given);
        if shown != expected {
            wrong.push(format!("a JSON exit, case {index}: differs"));
        }
        texts.push(("a JSON exit", shown));
    }
    // The control: a known type and phase stay as they are.
    let control = redact("{\"type\":\"starting\",\"phase\":\"paired\"}");
    if control != "{\"type\":\"starting\",\"phase\":\"paired\"}" {
        wrong.push("the control: a known value was changed".to_string());
    }

    // A lone `(` does not panic the scanner.
    for (index, given) in ["(", "((", "x ( y", "((192.0.2.7:41)"]
        .into_iter()
        .enumerate()
    {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| redact(given))) {
            Ok(shown) => {
                if shown.contains("192.0.2.7") {
                    wrong.push(format!("a lone opener, case {index}: shows an address"));
                }
                texts.push(("a lone opener", shown));
            }
            Err(_) => wrong.push(format!("a lone opener, case {index}: panicked")),
        }
    }

    // Round 26 (review 24's cross-section hint): why a snapshot was not
    // taken is shown by its category and its OS code, never by its text —
    // the snapshot's own answer, one object with `ok` false, and the
    // executor's sentence for an interpreter it could not wait for. A
    // category nobody knows, the free words and the stderr behind them are
    // not shown; a known category and the code stay, and the stages with
    // them. What a verdict reads stays inside the failure.
    for (index, (given, kept)) in [
        (
            format!(
                "{{\"ok\": false, \"error_kind\": \"{kind}\", \"error\": \"{error} [WinError 32] {stderr_marker}\"}}"
            ),
            "the database could not be read: <value> (os error 32)",
        ),
        (
            "{\"ok\": false, \"error_kind\": \"OperationalError\", \"error\": \"unable to open the database file\"}"
                .to_string(),
            "the database could not be read: OperationalError",
        ),
        (
            format!("the interpreter could not be waited for: {error} (os error 6); stderr: {stderr_marker}"),
            "the interpreter could not be waited for: os error 6",
        ),
        (
            "the interpreter could not be waited for: Uncategorized (os error 6)".to_string(),
            "the interpreter could not be waited for: Uncategorized (os error 6)",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let failure = common::report::SnapshotFailure::Unavailable(
            given,
            Box::new(common::report::SnapshotStages::nothing_at(Instant::now())),
        );
        let text = failure.report();
        if !text.contains(kept) {
            wrong.push(format!(
                "why the snapshot was not taken, case {index}: lost what it had to keep"
            ));
        }
        if !text.contains("the interpreter started not observed") {
            wrong.push(format!(
                "why the snapshot was not taken, case {index}: the stages are missing"
            ));
        }
        texts.push(("why the snapshot was not taken", text));
    }

    // Every text is scanned for every marker. The control first: a text
    // that holds all the markers is found to hold them all.
    let all = MARKERS.join(" ");
    if MARKERS
        .iter()
        .filter(|marker| all.contains(**marker))
        .count()
        != MARKERS.len()
    {
        wrong.push("the scan: its control did not find the markers".to_string());
    }
    for (exit, text) in &texts {
        let found = MARKERS
            .iter()
            .filter(|marker| text.contains(**marker))
            .count();
        if found > 0 {
            wrong.push(format!("{exit}: shows {found} marker(s)"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// One end-to-end task-code chain: a `task code-recv` process (optionally
/// with extra `--advertise` IPs) plus a `task join-send` run, through one
/// shared registry. `consent_delay` is a REAL wait between the offer
/// banner and the accept answer (E2/G4's delayed-consent scenario passes
/// ~90 s; the immediate chains pass `Duration::ZERO`). Returns the
/// receiver's `receiver bound` and `advertising` lines, both sides'
/// captured stdout, for the caller's assertions.
fn run_task_code_chain(
    tag: &str,
    registry: &RegistryProc,
    root: &std::path::Path,
    advertise: &[&str],
    consent_delay: std::time::Duration,
) -> (String, String, String, String) {
    let id_recv = root.join(format!("{tag}-id-recv"));
    let id_send = root.join(format!("{tag}-id-send"));
    let out = root.join(format!("{tag}-out"));
    let src = root.join(format!("{tag}-src"));
    for dir in [&id_recv, &id_send, &out, &src] {
        std::fs::create_dir_all(dir).expect("create chain dir");
    }
    common::write_file(
        &src.join("payload.bin"),
        &common::Lcg::new(0xC0DE_0000_0000_0001).bytes(256 * 1024),
    );

    let mut recv_args: Vec<String> = vec![
        "--id-dir".into(),
        id_recv.to_string_lossy().into_owned(),
        "task".into(),
        "code-recv".into(),
        "--out".into(),
        out.to_string_lossy().into_owned(),
        "--server".into(),
        registry.addr.to_string(),
        "--registry-fp".into(),
        registry.fp_hex.clone(),
    ];
    for ip in advertise {
        recv_args.push("--advertise".into());
        recv_args.push((*ip).into());
    }
    let mut recv = Proc::spawn(&format!("{tag}-recv"), &recv_args);
    let advertised = recv.stdout.wait_for_reporting(
        "advertising",
        std::time::Duration::from_secs(60),
        &[("registry", &registry.proc.stdout)],
    );
    let bound = recv.stdout.wait_for_reporting(
        "receiver bound",
        std::time::Duration::from_secs(10),
        &[("registry", &registry.proc.stdout)],
    );

    let code_line = recv.stdout.wait_for_reporting(
        "AKI1-",
        std::time::Duration::from_secs(60),
        &[("registry", &registry.proc.stdout)],
    );
    let code = code_line
        .trim()
        .strip_prefix("AKI1-")
        .map(|rest| format!("AKI1-{rest}"))
        .unwrap_or_else(|| panic!("not the display line: {}", redact(code_line.as_ref())));

    let send_args: Vec<String> = [
        "--id-dir".to_string(),
        id_send.to_string_lossy().into_owned(),
        "task".to_string(),
        "join-send".to_string(),
        code,
        src.to_string_lossy().into_owned(),
        "--server".to_string(),
        registry.addr.to_string(),
        "--registry-fp".to_string(),
        registry.fp_hex.clone(),
    ]
    .iter()
    .map(|text| text.to_string())
    .collect();
    let mut sender = Proc::spawn(&format!("{tag}-send"), &send_args);

    // The receiver announces the offer (a newline-terminated line), THEN
    // asks the consent question; wait out the requested delay (a real
    // user reading the banner for ~90 s in the E2/G4 scenario), then
    // keep feeding a fresh `y` until the transfer visibly moves on.
    recv.stdout.wait_for_reporting(
        "the peer wants to send",
        std::time::Duration::from_secs(120),
        &[
            ("sender", &sender.stdout),
            ("registry", &registry.proc.stdout),
        ],
    );
    if !consent_delay.is_zero() {
        std::thread::sleep(consent_delay);
    }
    recv.consent_yes(
        &["[recv]", "task complete", "declined"],
        std::time::Duration::from_secs(40),
    );

    sender.wait_exit_ok(std::time::Duration::from_secs(180));
    recv.wait_exit_ok(std::time::Duration::from_secs(60));
    let sender_lines = sender.stdout.snapshot().join("\n");
    let recv_lines = recv.stdout.snapshot().join("\n");

    // The payload landed byte-identical through the task-code path.
    let landed = std::fs::read(out.join("payload.bin")).expect("received payload");
    let expected = std::fs::read(src.join("payload.bin")).expect("source payload");
    assert_eq!(landed, expected, "payload bytes differ ({tag})");
    // For a single-case run of a test on this chain (`--exact --nocapture`).
    eprintln!(
        "t03 chain {tag}: both children exited 0; payload {} bytes identical",
        landed.len()
    );
    (bound, advertised, recv_lines, sender_lines)
}

/// The v1 task-code path over the dual-stack receiver (CR-P1-02 改法第 1
/// 条): derived candidates carry [::1] (never fe80::/10), the receiver
/// binds [::] dual-stack, a full registry-paired transfer completes — and
/// with [::1] leading the list the transfer names the IPv6 leg as the
/// path that carried it. Skips with a printed reason where IPv6 (or a
/// clearable V6ONLY) is unavailable.
#[test]
fn v1_task_code_path_transfers_over_dual_stack_receiver_with_ipv6_candidates() {
    if !ipv6_loopback_or_skip() {
        return;
    }
    // The receiver must be ABLE to bind dual-stack ([::] with V6ONLY
    // cleared); [::1] alone is not proof of that (some stacks accept the
    // loopback bind but refuse the flag).
    let probe = match ak_net::holepunch::bind_dual_stack_udp(0) {
        Ok(socket) => socket,
        Err(reason) => {
            eprintln!("skipping: dual-stack UDP bind unavailable ({reason})");
            return;
        }
    };
    drop(probe);

    let tmp = tempfile::tempdir().expect("tempdir");
    let registry = RegistryProc::spawn(
        "t03-task",
        &tmp.path().join("server"),
        &tmp.path().join("registry.db"),
    );

    // Chain 1 — derived advertisement: both loopback families present,
    // no link-local, dual-stack bind reported, full transfer completes.
    let (bound, advertised, _recv_log, sender_log) = run_task_code_chain(
        "t03-derived",
        &registry,
        tmp.path(),
        &[],
        std::time::Duration::ZERO,
    );
    assert!(
        bound.contains("[::]"),
        "the receiver must report the dual-stack wildcard bind: {}",
        redact(bound.as_ref())
    );
    assert!(
        bound.contains("dual-stack"),
        "the receiver must name the bind dual-stack: {}",
        redact(bound.as_ref())
    );
    assert!(
        advertised.contains("[::1]") && advertised.contains("127.0.0.1"),
        "the derived candidates must carry both loopback families: {}",
        redact(advertised.as_ref())
    );
    assert!(
        !advertised.contains("fe80"),
        "link-local IPv6 must never ride the candidate list: {}",
        redact(advertised.as_ref())
    );
    assert!(
        sender_log.contains("[task] done:"),
        "the task-code transfer must complete: {}",
        redact(&sender_log)
    );

    // Chain 2 — the IPv6 leg carries the payload: `--advertise ::1`
    // (the unchanged manual escape hatch) leads the list, so the winning
    // candidate is named and it is the v6 loopback.
    let (_bound2, _advertised2, _recv_log2, sender_log2) = run_task_code_chain(
        "t03-v6lead",
        &registry,
        tmp.path(),
        &["::1"],
        std::time::Duration::ZERO,
    );
    assert!(
        sender_log2.contains("[task] connected via [::1]:"),
        "the transfer must name the IPv6 loopback as the carrying path: {}",
        redact(&sender_log2)
    );
    assert!(
        sender_log2.contains("[task] done:"),
        "the v6-led task-code transfer must complete: {}",
        redact(&sender_log2)
    );
}

/// E2/G4 acceptance (review 2026-11-12 §6, batch-F F5/G4): the consent
/// window is 120 s, so a receiver who only answers ~90 s after the offer
/// still completes the transfer — the QUIC data plane must survive the
/// wait (CR-P2-04's keep-alive 10 s / idle 60 s) and the sender's
/// engine-level idle budget (`TASK_SEND_IDLE`, 150 s) must not cut the
/// parked send first.
///
/// This is a REAL-TIME test: it genuinely waits 90 s between the offer
/// banner and the `y` answer (the same "real wait" pattern as
/// ak-cli's keeper test; tokio time control cannot reach into the two
/// child processes). Wall time ≈ 95–105 s — CI timeouts must budget for
/// it. The window text assertion also pins the production 120 s value
/// through the product path (the prompt prints it).
#[test]
fn v1_task_code_path_accepts_90s_after_the_offer_and_still_completes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let registry = RegistryProc::spawn(
        "t03-late",
        &tmp.path().join("server"),
        &tmp.path().join("registry.db"),
    );

    let started = Instant::now();
    let (_bound, _advertised, recv_log, sender_log) = run_task_code_chain(
        "t03-late",
        &registry,
        tmp.path(),
        &[],
        // The acceptance scenario's "~90 s": comfortably past every
        // 30 s-era deadline (the old window would have declined at
        // 30 s), comfortably inside the new 120 s window.
        std::time::Duration::from_secs(90),
    );
    let elapsed = started.elapsed();

    // The wait really happened (a bug that answered instantly would
    // fail this) and stayed inside the window.
    assert!(
        elapsed >= std::time::Duration::from_secs(90),
        "the delayed consent must have actually waited: {elapsed:?}"
    );

    // The prompt (a `print!` fragment flushed into the first
    // newline-terminated line after acceptance) names the production
    // window — 120 s, not the frozen v1 model's 30 s.
    assert!(
        recv_log.contains("declines automatically after 120s"),
        "the consent prompt must carry the 120 s window: {}",
        redact(&recv_log)
    );

    // Both sides converged to success and the bytes are identical (the
    // chain asserts exit codes and byte equality itself; these pin the
    // visible completion lines).
    assert!(
        sender_log.contains("[task] done:"),
        "the sender must finish after the late accept: {}",
        redact(&sender_log)
    );
    assert!(
        recv_log.contains("received 1 file(s)"),
        "the receiver must complete the transfer: {}",
        redact(&recv_log)
    );
}

// ---------------------------------------------------------------------------
// CR-P1-02 改法第 2 条 (REVIEW §4.1): STUN server-reflexive candidates on
// the REAL product path. A minimal RFC5389 binding responder (the
// ak-signal STUN codec on a std thread) runs in the test process; the
// `task code-recv` subprocess is pointed at it with `--stun`. Three
// assertion layers:
//
// 1. Same-socket proof: a TRUTHFUL responder (echoes the observed source)
//    reflects the receiver's own socket address, so the `stun reflexive`
//    line's port MUST equal the `receiver bound` line's port — a query on
//    any throwaway socket would reflect a different ephemeral port.
// 2. Wire shape: the reflexive address rides the ADVERTISED candidate
//    list (the endpoint blob): the truthful loopback reflection dedups
//    against the derived 127.0.0.1 candidate (appears exactly once), and
//    a DISTINCT reflection (fixed 198.51.100.9:55555) is inserted after
//    the v4 interface block, before the 127.0.0.1 entry.
// 3. Fail-open: a silent server costs at most the bounded budget (2 s),
//    the receiver still binds, local candidates still advertise, and the
//    failure is logged.
// Same-host loopback STUN is not a real NAT traversal claim — no NAT sits
// on the path — that boundary stays the file header's.
// ---------------------------------------------------------------------------

/// One loopback STUN binding responder. `mapped = None` answers with the
/// OBSERVED source (truthful); `Some(addr)` answers with a fixed
/// reflection (the distinct-candidate case).
struct StunResponder {
    addr: SocketAddr,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl StunResponder {
    fn spawn(mapped: Option<SocketAddr>) -> StunResponder {
        let socket = match std::net::UdpSocket::bind("127.0.0.1:0") {
            Ok(socket) => socket,
            Err(error) => {
                panic!("cannot bind the test STUN responder on 127.0.0.1: {error}");
            }
        };
        let addr = socket.local_addr().expect("responder local addr");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("t03-stun-responder".to_string())
            .spawn(move || {
                socket
                    .set_read_timeout(Some(std::time::Duration::from_millis(100)))
                    .expect("responder read timeout");
                let mut buffer = [0u8; 128];
                loop {
                    if flag.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let (len, from) = match socket.recv_from(&mut buffer) {
                        Ok(received) => received,
                        Err(_) => continue, // timeout tick: re-check the flag
                    };
                    let Ok(transaction) = ak_signal::stun::parse_binding_request(&buffer[..len])
                    else {
                        continue;
                    };
                    let reply =
                        ak_signal::stun::binding_response(transaction, mapped.unwrap_or(from));
                    let _ = socket.send_to(&reply, from);
                }
            })
            .expect("spawn responder thread");
        StunResponder { addr, stop }
    }
}

impl Drop for StunResponder {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Spawn one `task code-recv` with an explicit `--stun` and return the
/// process (the caller asserts on the stdout lines and drives or kills
/// it). Skips with a printed reason when loopback UDP is unavailable.
fn spawn_recv_with_stun(
    tag: &str,
    registry: &RegistryProc,
    root: &std::path::Path,
    stun: &str,
) -> Proc {
    let id_recv = root.join(format!("{tag}-id-recv"));
    let out = root.join(format!("{tag}-out"));
    for dir in [&id_recv, &out] {
        std::fs::create_dir_all(dir).expect("create recv dir");
    }
    let args: Vec<String> = [
        "--id-dir".to_string(),
        id_recv.to_string_lossy().into_owned(),
        "task".to_string(),
        "code-recv".to_string(),
        "--out".to_string(),
        out.to_string_lossy().into_owned(),
        "--stun".to_string(),
        stun.to_string(),
        "--server".to_string(),
        registry.addr.to_string(),
        "--registry-fp".to_string(),
        registry.fp_hex.clone(),
    ]
    .to_vec();
    Proc::spawn(tag, &args)
}

/// The same-socket + wire-shape proof over the real CLI receiver: the
/// truthful responder's reflection carries the receiver socket's own
/// port, the advertisement dedups it against the derived loopback
/// candidate, and a full task-code transfer still completes through the
/// STUN-configured receiver.
#[test]
fn stun_reflexive_rides_the_cli_receiver_socket() {
    // Loopback UDP must be bindable for both the responder and the
    // receiver under test.
    match std::net::UdpSocket::bind("127.0.0.1:0") {
        Ok(probe) => drop(probe),
        Err(error) => {
            eprintln!("skipping: 127.0.0.1 UDP bind unavailable: {error}");
            return;
        }
    }
    let responder = StunResponder::spawn(None); // truthful echo of the source

    let tmp = tempfile::tempdir().expect("tempdir");
    let registry = RegistryProc::spawn(
        "t03-stun",
        &tmp.path().join("server"),
        &tmp.path().join("registry.db"),
    );
    let mut recv = spawn_recv_with_stun(
        "t03-stun-recv",
        &registry,
        tmp.path(),
        &responder.addr.to_string(),
    );
    let bound = recv.stdout.wait_for_reporting(
        "receiver bound",
        std::time::Duration::from_secs(10),
        &[("registry", &registry.proc.stdout)],
    );
    let reflexive_line = recv
        .stdout
        .wait_for("stun reflexive", std::time::Duration::from_secs(10));

    // (1) THE same-socket proof: the reflected port equals the bound
    // port — the query ran on the very socket QUIC then adopted (a
    // throwaway query socket would reflect its own ephemeral port).
    let reflexive_addr_text = reflexive_line
        .split("[task] stun reflexive ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| {
            panic!(
                "reflexive address in the line: {}",
                redact(reflexive_line.as_ref())
            )
        });
    let reflexive: SocketAddr = reflexive_addr_text
        .parse()
        .unwrap_or_else(|_| panic!("reflexive ip:port: {}", redact(reflexive_addr_text)));
    let bound_port = bound
        .split("receiver bound ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|token| token.parse::<SocketAddr>().ok())
        .map(|addr| addr.port())
        .unwrap_or_else(|| panic!("bound addr token in the line: {}", redact(bound.as_ref())));
    assert_eq!(
        reflexive.port(),
        bound_port,
        "the STUN query must run on the socket QUIC adopts: {} vs {}",
        redact(reflexive_line.as_ref()),
        redact(bound.as_ref())
    );
    assert_reflexive_is_loopback(
        reflexive,
        &reflexive_line,
        "the truthful loopback responder reflects the local source",
    );

    // (2) Wire shape: the reflexive address rides the advertisement, and
    // it DEDUPS against the derived 127.0.0.1 candidate (same address:
    // exactly one occurrence — the no-NAT skip rule). The needle carries
    // the "[task] " prefix: the CLI's STUN-FAILURE line also mentions
    // "advertising local candidates only".
    let advertised = recv
        .stdout
        .wait_for("[task] advertising", std::time::Duration::from_secs(10));
    let reflexive_text = format!("127.0.0.1:{}", reflexive.port());
    let occurrences = advertised
        .split_whitespace()
        .filter(|token| *token == reflexive_text)
        .count();
    assert_eq!(
        occurrences,
        1,
        "the loopback reflection is the derived loopback candidate — deduped to one entry: {}",
        redact(advertised.as_ref())
    );

    // (3) A full task-code transfer through the STUN-configured receiver.
    let code_line = recv.stdout.wait_for_reporting(
        "AKI1-",
        std::time::Duration::from_secs(60),
        &[("registry", &registry.proc.stdout)],
    );
    let code = code_line
        .trim()
        .strip_prefix("AKI1-")
        .map(|rest| format!("AKI1-{rest}"))
        .unwrap_or_else(|| panic!("not the display line: {}", redact(code_line.as_ref())));
    let src = tmp.path().join("t03-stun-src");
    std::fs::create_dir_all(&src).expect("src dir");
    write_file(
        &src.join("payload.bin"),
        &common::Lcg::new(0x57D0_0000_0000_0001).bytes(256 * 1024),
    );
    let send_args: Vec<String> = [
        "--id-dir".to_string(),
        tmp.path()
            .join("t03-stun-id-send")
            .to_string_lossy()
            .into_owned(),
        "task".to_string(),
        "join-send".to_string(),
        code,
        src.to_string_lossy().into_owned(),
        "--server".to_string(),
        registry.addr.to_string(),
        "--registry-fp".to_string(),
        registry.fp_hex.clone(),
    ]
    .to_vec();
    let mut sender = Proc::spawn("t03-stun-send", &send_args);
    recv.stdout.wait_for_reporting(
        "the peer wants to send",
        std::time::Duration::from_secs(120),
        &[
            ("sender", &sender.stdout),
            ("registry", &registry.proc.stdout),
        ],
    );
    recv.consent_yes(
        &["[recv]", "task complete", "declined"],
        std::time::Duration::from_secs(40),
    );
    sender.wait_exit_ok(std::time::Duration::from_secs(180));
    recv.wait_exit_ok(std::time::Duration::from_secs(60));
    let landed = std::fs::read(tmp.path().join("t03-stun-recv-out").join("payload.bin"))
        .expect("received payload through the STUN-configured receiver");
    assert_eq!(
        landed,
        std::fs::read(src.join("payload.bin")).expect("source payload"),
        "payload bytes differ through the STUN-configured receiver"
    );
}

/// A DISTINCT reflection (the responder answers with a fixed public
/// address) is inserted into the advertisement after the v4 interface
/// block, before the 127.0.0.1 entry — the documented blob position.
#[test]
fn distinct_stun_reflection_leads_the_non_lan_candidates() {
    let fixed: SocketAddr = "198.51.100.9:55555".parse().unwrap();
    let responder = StunResponder::spawn(Some(fixed));
    let tmp = tempfile::tempdir().expect("tempdir");
    let registry = RegistryProc::spawn(
        "t03-stun2",
        &tmp.path().join("server"),
        &tmp.path().join("registry.db"),
    );
    let recv = spawn_recv_with_stun(
        "t03-stun2-recv",
        &registry,
        tmp.path(),
        &responder.addr.to_string(),
    );
    let advertised = recv
        .stdout
        .wait_for("[task] advertising", std::time::Duration::from_secs(15));
    let reflexive_at = advertised.find("198.51.100.9:55555").unwrap_or_else(|| {
        panic!(
            "the distinct reflection must ride the blob: {}",
            redact(advertised.as_ref())
        )
    });
    let loopback_at = advertised.find("127.0.0.1:").unwrap_or_else(|| {
        panic!(
            "the derived loopback candidate must ride the blob: {}",
            redact(advertised.as_ref())
        )
    });
    assert!(
        reflexive_at < loopback_at,
        "the reflexive candidate inserts BEFORE the loopback tail: {}",
        redact(advertised.as_ref())
    );
}

/// Fail-open: a configured-but-silent STUN server costs at most the
/// bounded budget (2 s query + startup), the receiver still binds, local
/// candidates still advertise, and the bounded failure is logged.
#[test]
fn dead_stun_server_fails_open_within_the_budget() {
    // A bound-but-silent socket: packets land, nothing answers — the
    // deterministic timeout path on every OS (a dead port would fast-fail
    // via ICMP/ConnectionReset on Windows only).
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind the silent STUN socket");
    let silent_addr = silent.local_addr().expect("silent STUN addr");
    let tmp = tempfile::tempdir().expect("tempdir");
    let registry = RegistryProc::spawn(
        "t03-stun3",
        &tmp.path().join("server"),
        &tmp.path().join("registry.db"),
    );
    let started = Instant::now();
    let recv = spawn_recv_with_stun(
        "t03-stun3-recv",
        &registry,
        tmp.path(),
        &silent_addr.to_string(),
    );
    // The bound line arriving at all proves the bind wait (10 s in the
    // child) was never hit; the explicit time bound pins the 2 s budget.
    let bound = recv.stdout.wait_for_reporting(
        "receiver bound",
        std::time::Duration::from_secs(10),
        &[("registry", &registry.proc.stdout)],
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "fail-open must stay inside the budget (query budget 2 s): {elapsed:?}; {}",
        redact(bound.as_ref())
    );
    let advertised = recv
        .stdout
        .wait_for("[task] advertising", std::time::Duration::from_secs(10));
    assert!(
        advertised.contains("127.0.0.1:"),
        "local candidates still advertise on STUN failure: {}",
        redact(advertised.as_ref())
    );
    let failure = recv
        .stdout
        .wait_for("stun query failed", std::time::Duration::from_secs(5));
    assert!(
        !failure.contains("panicked"),
        "the failure line is bounded diagnostics, not a crash: {}",
        redact(&failure)
    );
}

// ---------------------------------------------------------------------------
// CR-P1-02 改法第 3 条 (REVIEW §4.1): the send-time simultaneous-probe leg
// on the REAL product path. The sender's connect phase now opens with one
// probe round (one dual-stack socket, 1 s window) fired at EVERY advertised
// candidate; an observed answering address leads the QUIC dial order under
// a bounded 2 s first-attempt budget, and the static LAN-first order is
// the always-available fallback. Two assertion layers over real
// `registry-server` + `task code-recv` + `task join-send` subprocesses:
//
// 1. Fallback: the candidate list carries an address that ANSWERS PROBES
//    but holds NO QUIC listener (a probe-echoing fake, injected through
//    the unchanged `--stun` reflexive slot by a test STUN responder that
//    reflects the fake's fixed address). The sender's probe round must
//    observe it and dial it FIRST; the bounded attempt must fail over to
//    the REAL receiver and the transfer must complete with "connected
//    via" naming the receiver's own bound port.
// 2. Honest observation: in the plain derived chain the probe round
//    observes one of the receiver's REAL advertised candidates (the echo
//    responder's port — the only advertised socket that speaks the probe
//    protocol; the QUIC socket does not, an honest boundary of today's
//    product path: no single advertised address both answers probes and
//    accepts QUIC, so "connected via <observed>" is structurally
//    unreachable on this path — see the C3 report's ak-net proposal).
//
// Same-host loopback is not a NAT traversal claim — no NAT sits on the
// path — that boundary stays the file header's.
// ---------------------------------------------------------------------------

/// One UDP socket that answers ak-net hole-punch probe packets (any
/// nonce, with the all-zero reply nonce) and swallows everything else:
/// an advertised candidate that answers probes but holds NO QUIC
/// listener.
struct ProbeEchoFake {
    addr: SocketAddr,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl ProbeEchoFake {
    fn spawn() -> ProbeEchoFake {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind the probe-echo fake");
        let addr = socket.local_addr().expect("fake local addr");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("t03-probe-echo-fake".to_string())
            .spawn(move || {
                socket
                    .set_read_timeout(Some(std::time::Duration::from_millis(100)))
                    .expect("fake read timeout");
                let mut buffer = [0u8; 1500];
                loop {
                    if flag.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let (len, from) = match socket.recv_from(&mut buffer) {
                        Ok(received) => received,
                        Err(_) => continue, // timeout tick: re-check the flag
                    };
                    if ak_net::holepunch::is_probe_packet(&buffer[..len]) {
                        // Echo with the all-zero nonce (the echo
                        // responder's reply shape — still a probe packet
                        // the sender's round counts as an observation).
                        let reply = ak_net::holepunch::probe_packet(&[0u8; 16]);
                        let _ = socket.send_to(&reply, from);
                    }
                    // Everything else (QUIC handshakes included) is
                    // dropped: this address never accepts QUIC.
                }
            })
            .expect("spawn the probe-echo fake thread");
        ProbeEchoFake { addr, stop }
    }
}

impl Drop for ProbeEchoFake {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The "[task] connected via <ip:port>" winner of one sender run.
fn connected_via_addr(sender_log: &str) -> SocketAddr {
    let line = sender_log
        .lines()
        .find(|line| line.contains("[task] connected via "))
        .unwrap_or_else(|| {
            panic!(
                "no connected-via line in the sender log:\n{}",
                redact(sender_log)
            )
        });
    line.split("[task] connected via ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|token| token.parse().ok())
        .unwrap_or_else(|| panic!("connected-via address in the line: {}", redact(line)))
}

/// The port the receiver's "receiver bound [::]:<port>" line reports.
fn receiver_bound_port(bound_line: &str) -> u16 {
    bound_line
        .split("receiver bound ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|token| token.parse::<SocketAddr>().ok())
        .map(|addr| addr.port())
        .unwrap_or_else(|| panic!("bound addr token in the line: {}", redact(bound_line)))
}

/// The address the sender's probe-round line observed (the observed head
/// that led the dial order).
fn probe_observed_addr(sender_log: &str) -> SocketAddr {
    let line = sender_log
        .lines()
        .find(|line| line.contains("[task] probe round observed ") && !line.contains("nothing"))
        .unwrap_or_else(|| {
            panic!(
                "no probe-round observation line in the sender log:\n{}",
                redact(sender_log)
            )
        });
    line.split("[task] probe round observed ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|token| token.parse().ok())
        .unwrap_or_else(|| panic!("observed address in the line: {}", redact(line)))
}

/// Fallback layer: the advertised list carries a probe-answering fake
/// (injected as the receiver's STUN-reflexive candidate by a responder
/// that reflects the fake's fixed address). The sender's probe round
/// observes the fake and dials it FIRST; the bounded attempt fails (no
/// QUIC listener there) and the dial falls through to the REAL receiver
/// — the transfer completes and names the receiver's own bound port.
#[test]
fn probe_answered_non_quic_candidate_falls_back_to_the_real_receiver() {
    // The fake probe-echo endpoint, plus the STUN responder that reflects
    // its fixed address into the receiver's candidate list.
    let fake = ProbeEchoFake::spawn();
    let stun = StunResponder::spawn(Some(fake.addr));

    let tmp = tempfile::tempdir().expect("tempdir");
    let registry = RegistryProc::spawn(
        "t03-punch",
        &tmp.path().join("server"),
        &tmp.path().join("registry.db"),
    );
    let mut recv = spawn_recv_with_stun(
        "t03-punch-recv",
        &registry,
        tmp.path(),
        &stun.addr.to_string(),
    );
    let bound = recv.stdout.wait_for_reporting(
        "receiver bound",
        std::time::Duration::from_secs(10),
        &[("registry", &registry.proc.stdout)],
    );
    let real_port = receiver_bound_port(&bound);
    // The fake genuinely rides the advertised blob (the reflexive slot):
    // the sender's probe round probed it because it was advertised.
    let advertised = recv
        .stdout
        .wait_for("[task] advertising", std::time::Duration::from_secs(10));
    let fake_text = fake.addr.to_string();
    assert!(
        advertised.contains(&fake_text),
        "the probe-echo fake must ride the advertised candidates: {}",
        redact(advertised.as_ref())
    );

    // The real transfer chain against that receiver.
    let code_line = recv.stdout.wait_for_reporting(
        "AKI1-",
        std::time::Duration::from_secs(60),
        &[("registry", &registry.proc.stdout)],
    );
    let code = code_line
        .trim()
        .strip_prefix("AKI1-")
        .map(|rest| format!("AKI1-{rest}"))
        .unwrap_or_else(|| panic!("not the display line: {}", redact(code_line.as_ref())));
    let src = tmp.path().join("t03-punch-src");
    std::fs::create_dir_all(&src).expect("src dir");
    write_file(
        &src.join("payload.bin"),
        &common::Lcg::new(0x9999_0000_0000_0001).bytes(256 * 1024),
    );
    let send_args: Vec<String> = [
        "--id-dir".to_string(),
        tmp.path()
            .join("t03-punch-id-send")
            .to_string_lossy()
            .into_owned(),
        "task".to_string(),
        "join-send".to_string(),
        code,
        src.to_string_lossy().into_owned(),
        "--server".to_string(),
        registry.addr.to_string(),
        "--registry-fp".to_string(),
        registry.fp_hex.clone(),
    ]
    .to_vec();
    let mut sender = Proc::spawn("t03-punch-send", &send_args);
    recv.stdout.wait_for_reporting(
        "the peer wants to send",
        std::time::Duration::from_secs(120),
        &[
            ("sender", &sender.stdout),
            ("registry", &registry.proc.stdout),
        ],
    );
    recv.consent_yes(
        &["[recv]", "task complete", "declined"],
        std::time::Duration::from_secs(40),
    );
    sender.wait_exit_ok(std::time::Duration::from_secs(180));
    recv.wait_exit_ok(std::time::Duration::from_secs(60));
    let sender_log = sender.stdout.snapshot().join("\n");

    // (1) The probe round ran and observed a dial-leading head. CR-P1-05
    // changed which candidate that is: the receiver's punch loop now
    // sends probe-shaped packets FROM the receiver's own QUIC socket, so
    // the receiver's QUIC-port candidate genuinely "answers" the round
    // and — preceding the fake in the static LAN-first order — leads the
    // dial (straight to the right socket). A head on the fake remains
    // legal (the pre-punch shape, or a punch that missed the window);
    // both must be ADVERTISED addresses.
    let observed = probe_observed_addr(&sender_log);
    assert_observed_head_is_advertised(&advertised, observed);
    assert_observed_head_is_fake_or_real(observed, fake.addr, real_port, &sender_log);

    // (2) The observed-first attempt cannot carry QUIC; the fallback
    // completes the transfer via the REAL receiver's bound port.
    let winner = connected_via_addr(&sender_log);
    assert_ne!(
        winner.port(),
        fake.addr.port(),
        "the fake holds no QUIC listener — it must not carry the task: {}",
        redact(&sender_log)
    );
    assert_eq!(
        winner.port(),
        real_port,
        "the fallback must land on the receiver's real bound port: {}",
        redact(&sender_log)
    );
    assert!(
        sender_log.contains("[task] done:"),
        "the task-code transfer must complete through the fallback: {}",
        redact(&sender_log)
    );

    // (3) The payload is byte-identical through the observed-first path.
    let landed = std::fs::read(tmp.path().join("t03-punch-recv-out").join("payload.bin"))
        .expect("received payload through the probe-fallback chain");
    assert_eq!(
        landed,
        std::fs::read(src.join("payload.bin")).expect("source payload"),
        "payload bytes differ through the probe-fallback chain"
    );
}

/// Honest-observation layer (the plain derived chain): the probe round
/// observes one of the receiver's REAL advertised candidates — the echo
/// responder's port, the only advertised socket that speaks the probe
/// protocol (the QUIC socket does not) — the observed-first attempt
/// fails over within its bounded budget, and the transfer names the
/// receiver's bound port. This pins that the send-time round genuinely
/// runs against the real product path's own candidates.
#[test]
fn probe_round_observes_the_real_advertised_candidates() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let registry = RegistryProc::spawn(
        "t03-obs",
        &tmp.path().join("server"),
        &tmp.path().join("registry.db"),
    );
    let (bound, advertised, _recv_log, sender_log) = run_task_code_chain(
        "t03-obs",
        &registry,
        tmp.path(),
        &[],
        std::time::Duration::ZERO,
    );
    let real_port = receiver_bound_port(&bound);

    // The observed head is one of the receiver's genuinely ADVERTISED
    // addresses (it appears in the advertising line). CR-P1-05 supersedes
    // the old boundary note ("the probe-answering candidate is the echo
    // responder's port, never the QUIC port"): the receiver's punch loop
    // now sends probe-shaped packets FROM the QUIC socket, so the QUIC
    // candidate answers too — and when it leads, the observed-first dial
    // connects straight to the right socket (the winner check below).
    let observed = probe_observed_addr(&sender_log);
    let observed_text = observed.to_string();
    assert!(
        advertised
            .split_whitespace()
            .any(|token| token == observed_text),
        "the probe round must observe a genuinely advertised candidate: {} not in {}",
        redact(observed_text.as_ref()),
        redact(advertised.as_ref())
    );

    // The observed-first attempt fails over to the real receiver.
    let winner = connected_via_addr(&sender_log);
    assert_eq!(
        winner.port(),
        real_port,
        "the transfer must ride the receiver's real bound port: {}",
        redact(&sender_log)
    );
    assert!(
        sender_log.contains("[task] done:"),
        "the plain chain still completes: {}",
        redact(&sender_log)
    );
    // What the run proved, for a single-case run of this test (`--exact
    // --nocapture`): loopback ports only.
    eprintln!(
        "t03 probe round: the observed head {} is one of the {} advertised candidates; the \
         transfer rode the receiver's bound port {real_port}; the sender printed its done line; \
         payload bytes are checked by the chain",
        redact(observed_text.as_ref()),
        advertised
            .split("[task] advertising ")
            .nth(1)
            .and_then(|rest| rest.split(" candidate").next())
            .unwrap_or("?")
    );
}

// ---------------------------------------------------------------------------
// CR-P1-05 (review 2026-11-11 §4.5): the SENDER's same-socket lifecycle and
// the RECEIVER's hole punch, over the REAL product path. Two proofs:
//
// 1. Same-socket (sender): a truthful responder reflects the join-sender's
//    reflexive address, and the receiver's "paired; peer" line names the
//    ADVERTISED blob's port — the two ports must be EQUAL: the STUN query
//    ran on the very socket whose port the blob advertises and the
//    engine's dial adopts (a throwaway query socket would reflect its own
//    ephemeral port, and the blob would carry a different one).
// 2. Punch (receiver): a DISTINCT responder reflects a fixed address whose
//    port is a PLAIN UdpSocket this test owns; that address rides the
//    join-sender's advertised blob, and the RECEIVER's punch loop — fired
//    from the QUIC socket's clone — puts probe-shaped packets into the
//    test socket FROM the receiver's bound QUIC port. Same-host loopback
//    is not a NAT traversal claim (no NAT sits on the path); these tests
//    pin the wiring, not the traversal.
// ---------------------------------------------------------------------------

/// An address for an assertion's text: loopback as it is, anything else
/// with only its port.
fn shown_address(address: SocketAddr) -> String {
    redact(&address.to_string())
}

/// The reflexive address a truthful (same-host) responder reports is
/// loopback. An assertion as a function, so that a synthetic failing input
/// can show its whole panic text (review 21): a boolean comparison, since
/// an `assert_eq!` on the address would print both sides by itself.
fn assert_reflexive_is_loopback(reflexive: SocketAddr, line: &str, what: &str) {
    assert!(
        reflexive.ip() == IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        "{what}: the reflexive address is not loopback: {}",
        redact(line)
    );
}

/// The probe round's observed head is one of the advertised candidates
/// (an assertion as a function, see [`assert_reflexive_is_loopback`]).
fn assert_observed_head_is_advertised(advertised: &str, observed: SocketAddr) {
    let observed_text = observed.to_string();
    assert!(
        advertised
            .split_whitespace()
            .any(|token| token == observed_text),
        "the observed head must be a genuinely advertised candidate: {} not in {}",
        shown_address(observed),
        redact(advertised)
    );
}

/// The observed head is the probe-answering fake or the receiver's real
/// QUIC port (an assertion as a function, see [`assert_reflexive_is_loopback`]).
fn assert_observed_head_is_fake_or_real(
    observed: SocketAddr,
    fake_addr: SocketAddr,
    real_port: u16,
    sender_log: &str,
) {
    assert!(
        observed == fake_addr || observed.port() == real_port,
        "the head is the probe-answering fake or the punch-revealed QUIC candidate: {} (fake {}, real port {real_port}): {}",
        shown_address(observed),
        shown_address(fake_addr),
        redact(sender_log)
    );
}

/// Test 1's assertion that the receiver's punch arrived inside its budget,
/// as a function: its failure text comes from [`punch_failure`]. `watched`
/// is what the watching ended with, `watch` what it saw; `watching_from_ms`
/// is when the watching began and `deadline_ms` the deadline it was given
/// (30 s after the sender's STUN line), both on the report's clock, as the
/// processes' lines are timed.
#[allow(clippy::too_many_arguments)] // what the failure text names
fn assert_punch_arrived(
    watched: &PunchWatched,
    watch: &PunchWatch,
    quic_port: u16,
    watching_from_ms: u128,
    deadline_ms: u128,
    watched_port: u16,
    receiver: &str,
    chain: &[(&str, &LineLog)],
) {
    assert!(
        watched.end == WatchEnd::Matched && watch.matched(),
        "{}",
        punch_failure(
            watched,
            watch,
            quic_port,
            watching_from_ms,
            deadline_ms,
            watched_port,
            receiver,
            chain,
        )
    );
}

/// How long `at_ms` is after the report's origin, as text.
fn since_origin(origin: u128, at_ms: Option<u128>) -> String {
    at_ms.map_or("?".to_string(), |at| at.saturating_sub(origin).to_string())
}

/// How the watching ended, where that is a reason: a socket that could
/// not be switched, a datagram that is not what the socket is for, a read
/// that failed.
fn how_it_ended(end: &WatchEnd) -> String {
    match end {
        WatchEnd::Matched | WatchEnd::Deadline => String::new(),
        WatchEnd::BadPacket => {
            "; the reading stopped on a datagram that is not what this socket is for".to_string()
        }
        WatchEnd::Source { kind, os } => format!(
            "; the watched socket could not be switched to non-blocking reads \
             (set phase; error kind {kind:?}{os}): no datagram was read",
            os = os.map_or(String::new(), |code| format!(", os error {code}"))
        ),
        WatchEnd::ReadError => "; a read of the watched socket failed".to_string(),
    }
}

#[allow(clippy::too_many_arguments)] // what the failure text names
fn punch_failure(
    watched: &PunchWatched,
    watch: &PunchWatch,
    quic_port: u16,
    watching_from_ms: u128,
    deadline_ms: u128,
    watched_port: u16,
    receiver: &str,
    chain: &[(&str, &LineLog)],
) -> String {
    // Frozen once: the summary and the details read the same copy (plan of
    // 2026-11-28, section B).
    let frozen = freeze(chain);
    let (receiver_out, receiver_err, receiver_exit) = frozen
        .process(receiver)
        .map(|process| (process.out_text(), process.err_text(), process.exit.clone()))
        .unwrap_or_default();
    let record = punch_loop_record(&receiver_err, watched_port);
    let receiver_exit = match receiver_exit {
        Watched::Exited(status) => format!("exited with {status}"),
        Watched::Running => "still running".to_string(),
        Watched::Unwatched(_) => "unknown".to_string(),
    };
    let joiner = watched
        .exit
        .as_ref()
        .map(|exit| {
            format!(
                "{} at +{} ms",
                exit.status,
                exit.at_ms.saturating_sub(frozen.origin)
            )
        })
        .unwrap_or_else(|| "not seen while watching".to_string());
    // The deadline the watching worked with, and where it came from: the
    // joiner's exit may have brought it nearer than the 30 s.
    let deadline = watched.deadline_ms.saturating_sub(frozen.origin);
    let deadline_from = if watched.deadline_ms < deadline_ms {
        let given = deadline_ms.saturating_sub(frozen.origin);
        format!(
            "the punch grace after the joiner's exit, nearer than the +{given} ms that is 30 s \
             after the sender's STUN line"
        )
    } else {
        "30 s after the sender's STUN line".to_string()
    };
    format!(
        "the receiver's punch must arrive from its bound QUIC port {quic_port} before +{deadline} ms \
         ({deadline_from}; watching from +{} ms){}: probe-shaped packets seen {} \
         ({} from other source ports), the first from any source at +{} ms, \
         the first from the QUIC port at +{} ms, the last at +{} ms{}; \
         {} read(s) found nothing queued, {} interrupted, \
         {} datagram(s) that were not a probe packet, read error {:?}; \
         joiner exit status {joiner}; receiver punch loop start line seen: {}, \
         receiver {receiver_exit}; receiver punch loop: {}{}",
        since_origin(frozen.origin, Some(watching_from_ms)),
        how_it_ended(&watched.end),
        watch.probes,
        watch.other_source_probes,
        since_origin(frozen.origin, watch.first_probe_ms),
        since_origin(frozen.origin, watch.first_match_ms),
        since_origin(frozen.origin, watch.last_probe_ms),
        watch
            .late_match_ms
            .map(|at| format!(
                ", a matching packet first read at +{} ms, after the deadline",
                at.saturating_sub(frozen.origin)
            ))
            .unwrap_or_default(),
        watch.empty_reads,
        watch.interrupted,
        watch.bad_packets.len(),
        watch.read_error,
        receiver_out.contains("[task] punching"),
        record.describe(),
        frozen.render()
    )
}

/// Extract the address of the sender's "stun reflexive …" line (the
/// join-sender's own reflection).
fn sender_stun_reflexive_addr(sender_log: &str) -> SocketAddr {
    let line = sender_log
        .lines()
        .find(|line| line.contains("[task] stun reflexive "))
        .unwrap_or_else(|| {
            panic!(
                "no stun reflexive line in the sender log:\n{}",
                redact(sender_log)
            )
        });
    line.split("[task] stun reflexive ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|token| token.parse().ok())
        .unwrap_or_else(|| panic!("reflexive address in the line: {}", redact(line)))
}

/// One `task code-recv` child with STUN disabled (the receiver side is a
/// bystander in the CR-P1-05 sender tests).
fn spawn_recv_quiet_stun(tag: &str, registry: &RegistryProc, root: &std::path::Path) -> Proc {
    let id_recv = root.join(format!("{tag}-id-recv"));
    let out = root.join(format!("{tag}-out"));
    for dir in [&id_recv, &out] {
        std::fs::create_dir_all(dir).expect("create recv dir");
    }
    let args: Vec<String> = [
        "--id-dir".to_string(),
        id_recv.to_string_lossy().into_owned(),
        "task".to_string(),
        "code-recv".to_string(),
        "--out".to_string(),
        out.to_string_lossy().into_owned(),
        "--stun".to_string(),
        String::new(),
        "--server".to_string(),
        registry.addr.to_string(),
        "--registry-fp".to_string(),
        registry.fp_hex.clone(),
    ]
    .to_vec();
    Proc::spawn(tag, &args)
}

/// The join-send child with an explicit `--stun` (CR-P1-05: the sender
/// verbs carry the flag now) plus a payload directory of `tag`'s own.
fn spawn_join_send_with_stun(
    tag: &str,
    registry: &RegistryProc,
    root: &std::path::Path,
    code: &str,
    stun: &str,
) -> (Proc, PathBuf) {
    let id_send = root.join(format!("{tag}-id-send"));
    let src = root.join(format!("{tag}-src"));
    std::fs::create_dir_all(&id_send).expect("sender id dir");
    std::fs::create_dir_all(&src).expect("sender src dir");
    write_file(
        &src.join("payload.bin"),
        &common::Lcg::new(0xC5C5_0000_0000_0005).bytes(256 * 1024),
    );
    let args: Vec<String> = [
        "--id-dir".to_string(),
        id_send.to_string_lossy().into_owned(),
        "task".to_string(),
        "join-send".to_string(),
        code.to_string(),
        src.to_string_lossy().into_owned(),
        "--stun".to_string(),
        stun.to_string(),
        "--server".to_string(),
        registry.addr.to_string(),
        "--registry-fp".to_string(),
        registry.fp_hex.clone(),
    ]
    .to_vec();
    (Proc::spawn(tag, &args), src)
}

/// Proof 1: the sender's STUN query runs on THE socket the engine dial
/// adopts — the truthful reflection's port equals the port the sender's
/// ADVERTISED blob carries (the receiver's "paired; peer" line).
#[test]
fn sender_stun_and_probe_round_share_the_adopted_dial_socket() {
    // Loopback UDP must be bindable for the responder and both children.
    match std::net::UdpSocket::bind("127.0.0.1:0") {
        Ok(probe) => drop(probe),
        Err(error) => {
            eprintln!("skipping: 127.0.0.1 UDP bind unavailable: {error}");
            return;
        }
    }
    let responder = StunResponder::spawn(None); // truthful echo of the source

    let tmp = tempfile::tempdir().expect("tempdir");
    let registry = RegistryProc::spawn(
        "t03-cr5a",
        &tmp.path().join("server"),
        &tmp.path().join("registry.db"),
    );
    let mut recv = spawn_recv_quiet_stun("t03-cr5a-recv", &registry, tmp.path());
    recv.stdout.wait_for_reporting(
        "receiver bound",
        std::time::Duration::from_secs(10),
        &[("registry", &registry.proc.stdout)],
    );
    let code_line = recv.stdout.wait_for_reporting(
        "AKI1-",
        std::time::Duration::from_secs(60),
        &[("registry", &registry.proc.stdout)],
    );
    let code = code_line
        .trim()
        .strip_prefix("AKI1-")
        .map(|rest| format!("AKI1-{rest}"))
        .unwrap_or_else(|| panic!("not the display line: {}", redact(code_line.as_ref())));

    let (mut sender, src) = spawn_join_send_with_stun(
        "t03-cr5a-send",
        &registry,
        tmp.path(),
        &code,
        &responder.addr.to_string(),
    );
    let reflexive_line = sender
        .stdout
        .wait_for("stun reflexive", std::time::Duration::from_secs(10));
    let reflexive = sender_stun_reflexive_addr(&reflexive_line);
    assert_reflexive_is_loopback(
        reflexive,
        &reflexive_line,
        "the truthful responder reflects the sender's own source",
    );

    // Drive the transfer to completion (offer + consent + done).
    recv.stdout.wait_for_reporting(
        "the peer wants to send",
        std::time::Duration::from_secs(120),
        &[
            ("sender", &sender.stdout),
            ("registry", &registry.proc.stdout),
        ],
    );
    recv.consent_yes(
        &["[recv]", "task complete", "declined"],
        std::time::Duration::from_secs(40),
    );
    sender.wait_exit_ok(std::time::Duration::from_secs(180));
    recv.wait_exit_ok(std::time::Duration::from_secs(60));

    // THE same-socket proof, wire shape: the sender's ADVERTISED blob
    // (what the receiver's "paired; peer …" line names) carries the very
    // port the truthful STUN reflection reported — the query ran on the
    // socket whose port the blob advertises and the engine dial adopts
    // (a throwaway query socket would reflect its own ephemeral port,
    // and the blob would carry a different one). The unit suite pins
    // the probe-round leg of the same rule
    // (`probe_round_on_leaves_from_the_caller_owned_port`).
    let recv_log = recv.stdout.snapshot().join("\n");
    let paired_line = recv_log
        .lines()
        .find(|line| line.contains("[task] paired; peer "))
        .unwrap_or_else(|| panic!("no paired line in the receiver log:\n{}", redact(&recv_log)));
    let advertised_port = paired_line
        .split("[task] paired; peer ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|token| token.parse::<SocketAddr>().ok())
        .map(|addr| addr.port())
        .unwrap_or_else(|| panic!("peer endpoint token in the line: {}", redact(paired_line)));
    assert_eq!(
        reflexive.port(),
        advertised_port,
        "the STUN query must run on the socket the blob advertises (and the dial adopts): {} vs {}",
        redact(reflexive_line.as_ref()),
        redact(paired_line)
    );
    let sender_log = sender.stdout.snapshot().join("\n");
    assert!(
        sender_log.contains("[task] done:"),
        "the transfer completes through the adopted dial socket: {}",
        redact(&sender_log)
    );
    let landed = std::fs::read(tmp.path().join("t03-cr5a-recv-out").join("payload.bin"))
        .expect("received payload");
    assert_eq!(
        landed,
        std::fs::read(src.join("payload.bin")).expect("source payload"),
        "payload bytes differ through the adopted dial socket"
    );
}

/// Proof 2: the receiver's punch loop sends from the QUIC socket's port to
/// the sender's ADVERTISED candidates — observable as probe-shaped packets
/// arriving at a test-owned socket bound at the sender's reflected
/// (distinct) address, sourced from the receiver's bound QUIC port.
#[test]
fn receiver_punch_reaches_the_sender_advertised_reflexive_port() {
    // The test-owned socket at a LOOPBACK address no interface enumerates
    // (127.0.0.9 is not 127.0.0.1, so the reflection never dedups away) —
    // the stand-in for the sender's NAT-mapped public endpoint.
    let mut punch_target = match std::net::UdpSocket::bind("127.0.0.9:0") {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("skipping: 127.0.0.9 UDP bind unavailable: {error}");
            return;
        }
    };
    let punch_addr = punch_target.local_addr().expect("punch target addr");
    let responder = StunResponder::spawn(Some(punch_addr)); // fixed distinct reflection

    let tmp = tempfile::tempdir().expect("tempdir");
    let registry = RegistryProc::spawn(
        "t03-cr5b",
        &tmp.path().join("server"),
        &tmp.path().join("registry.db"),
    );
    let mut recv = spawn_recv_quiet_stun("t03-cr5b-recv", &registry, tmp.path());
    let bound = recv.stdout.wait_for_reporting(
        "receiver bound",
        std::time::Duration::from_secs(10),
        &[("registry", &registry.proc.stdout)],
    );
    let quic_port = receiver_bound_port(&bound);
    let code_line = recv.stdout.wait_for_reporting(
        "AKI1-",
        std::time::Duration::from_secs(60),
        &[("registry", &registry.proc.stdout)],
    );
    let code = code_line
        .trim()
        .strip_prefix("AKI1-")
        .map(|rest| format!("AKI1-{rest}"))
        .unwrap_or_else(|| panic!("not the display line: {}", redact(code_line.as_ref())));

    let (mut sender, src) = spawn_join_send_with_stun(
        "t03-cr5b-send",
        &registry,
        tmp.path(),
        &code,
        &responder.addr.to_string(),
    );
    // The distinct reflection rides the sender's own reflexive line (and
    // with it, the advertised blob). The receiver and the registry go into
    // the report too: review 20 found a run that stopped here with only
    // the joiner's side.
    sender.stdout.wait_for_reporting(
        &format!("stun reflexive {punch_addr}"),
        std::time::Duration::from_secs(10),
        &[
            ("receiver", &recv.stdout),
            ("registry", &registry.proc.stdout),
        ],
    );

    // THE punch observable: a probe-shaped packet from the receiver's
    // bound QUIC port arrives at the advertised address within the punch
    // window (the loop fires at pairing completion, concurrently with the
    // sender's dial — read while the transfer runs). The 30 s start here,
    // right after the sender's STUN line was read (plan of 2026-11-28,
    // section C): what they saw, the receiver's own record and the three
    // processes come from one frozen copy.
    let watch = {
        let chain = [
            ("receiver", &recv.stdout),
            ("sender", &sender.stdout),
            ("registry", &registry.proc.stdout),
        ];
        // The start of the watching is taken once, on the report's clock;
        // the failure text counts it from the report's first line (review 23).
        let watching_from_ms = since_origin_ms();
        let deadline_ms = watching_from_ms + 30_000;
        let mut watch = PunchWatch::default();
        let joiner = &mut || sender.exit_status().map(|status| status.to_string());
        let watched = watch_punch(
            &mut punch_target,
            quic_port,
            deadline_ms,
            punch_grace().as_millis(),
            joiner,
            &mut watch,
        );
        if watched.end != WatchEnd::Matched {
            // Every other way it ended fails the test — a socket that could
            // not be switched included; the report says which.
            assert_punch_arrived(
                &watched,
                &watch,
                quic_port,
                watching_from_ms,
                deadline_ms,
                punch_addr.port(),
                "receiver",
                &chain,
            );
        }
        watch
    };

    // The receiver's punch loop ends with the first connection or with its
    // window, whichever comes first; its line is taken before the transfer
    // goes on. What CI run 46054926242 (head b0ea728) showed is that, at
    // the assertion back then, the parent had not read that line yet. Two
    // explanations fit — the receiver finished and exited before the
    // loop's next tick wrote it, or the line was written and the parent
    // had not drained the pipe yet — and the change covers both, so the
    // green runs since do not tell which it was.
    recv.wait_for_line(
        Stream::Stderr,
        "[pair-diag] receiver punch loop ended: ",
        std::time::Duration::from_secs(10),
        &[
            ("sender", &sender.stdout),
            ("registry", &registry.proc.stdout),
        ],
    );

    // The transfer still completes (the junk candidate costs the sender
    // nothing — it dials the RECEIVER's list, not its own).
    recv.stdout.wait_for_reporting(
        "the peer wants to send",
        std::time::Duration::from_secs(120),
        &[
            ("sender", &sender.stdout),
            ("registry", &registry.proc.stdout),
        ],
    );
    recv.consent_yes(
        &["[recv]", "task complete", "declined"],
        std::time::Duration::from_secs(40),
    );
    sender.wait_exit_ok(std::time::Duration::from_secs(180));
    recv.wait_exit_ok(std::time::Duration::from_secs(60));
    // The receiver's own record agrees with the socket: the watched port
    // was one of its selected targets, and it sent to that target.
    let chain = [
        ("receiver", &recv.stdout),
        ("sender", &sender.stdout),
        ("registry", &registry.proc.stdout),
    ];
    let frozen = freeze(&chain);
    let receiver = frozen
        .process("receiver")
        .expect("the receiver is one of the chain");
    let recv_log = receiver.out_text();
    assert!(
        recv_log.contains("[task] punching"),
        "the receiver must report its punch loop: {}",
        redact(&recv_log)
    );
    let record = punch_loop_record(&receiver.err_text(), punch_addr.port());
    assert!(
        matches!(
            record,
            PunchRecord::Sent {
                tick: 1..,
                packets: 1..,
                ..
            }
        ),
        "the receiver's punch loop must record a send to the watched port: {}",
        record.describe()
    );
    let landed = std::fs::read(tmp.path().join("t03-cr5b-recv-out").join("payload.bin"))
        .expect("received payload");
    let expected = std::fs::read(src.join("payload.bin")).expect("source payload");
    assert_eq!(
        landed, expected,
        "payload bytes differ through the punched path"
    );
    // What the run proved, for a single-case run of this test (`--exact
    // --nocapture`): a skipped run prints `skipping:` and none of this.
    // The time is that of the first packet from the QUIC port, not of the
    // first packet from anywhere.
    eprintln!(
        "t03 punch: a probe-shaped packet from the receiver's QUIC port {quic_port} reached the \
         watched target at +{} ms (the first probe-shaped packet from any source at +{} ms; \
         {} seen, {} from other source ports); receiver punch loop: {}; both children exited 0; \
         payload {} bytes identical",
        since_origin(frozen.origin, watch.first_match_ms),
        since_origin(frozen.origin, watch.first_probe_ms),
        watch.probes,
        watch.other_source_probes,
        record.describe(),
        landed.len()
    );
}

/// How long after the joiner is gone the watched socket is still read: the
/// receiver's punch window, plus the delayed start of a host with no
/// low-TTL send. All of it inside the test's own 30 s.
fn punch_grace() -> std::time::Duration {
    ak_session::pairing::task_net::PUNCH_WINDOW + ak_session::pairing::task_net::PUNCH_LOW_TTL_PHASE
}

/// How often the watched socket is asked again when nothing was queued.
const PUNCH_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// The largest datagram the punch test reads.
const PUNCH_BUFFER: usize = 1500;

/// What the punch test reads datagrams with: the real socket, or a
/// scripted one with a clock of its own in the unit tests below.
trait DatagramSource {
    fn set_nonblocking(&mut self, on: bool) -> std::io::Result<()>;
    fn recv_from(&mut self, buffer: &mut [u8]) -> std::io::Result<(usize, SocketAddr)>;
    /// The test's monotonic clock, in milliseconds.
    fn now_ms(&self) -> u128;
    /// How long the socket is left alone before it is asked again.
    fn wait_a_little(&mut self, at_most: std::time::Duration);
}

impl DatagramSource for std::net::UdpSocket {
    fn set_nonblocking(&mut self, on: bool) -> std::io::Result<()> {
        std::net::UdpSocket::set_nonblocking(self, on)
    }

    fn recv_from(&mut self, buffer: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
        std::net::UdpSocket::recv_from(self, buffer)
    }

    fn now_ms(&self) -> u128 {
        since_origin_ms()
    }

    fn wait_a_little(&mut self, at_most: std::time::Duration) {
        std::thread::sleep(at_most);
    }
}

/// What the watched socket saw of the receiver's punch. Times are the
/// moments the parent read the datagrams, on the report's clock.
#[derive(Default)]
struct PunchWatch {
    /// The first probe-shaped packet from any source.
    first_probe_ms: Option<u128>,
    /// The first probe-shaped packet from the receiver's bound QUIC port,
    /// read before the deadline.
    first_match_ms: Option<u128>,
    /// A matching packet first read at or after the deadline: seen, but no
    /// hit inside the budget.
    late_match_ms: Option<u128>,
    /// The last probe-shaped packet from any source.
    last_probe_ms: Option<u128>,
    /// Probe-shaped packets from any source.
    probes: usize,
    /// …of them from a source port other than the QUIC port.
    other_source_probes: usize,
    /// Datagrams that are not what this socket is for (not probe-shaped,
    /// or longer than 64 bytes): length and whether probe-shaped.
    bad_packets: Vec<(usize, bool)>,
    /// Reads that found nothing queued.
    empty_reads: usize,
    /// Reads interrupted and retried inside the same budget.
    interrupted: usize,
    /// The first read error that is neither of those, as text.
    read_error: Option<String>,
}

impl PunchWatch {
    fn matched(&self) -> bool {
        self.first_match_ms.is_some()
    }

    /// Account for one datagram read at `at_ms`. `true` when the reading
    /// stops: a match, or a datagram that is not what this socket is for.
    fn saw(&mut self, payload: &[u8], from: SocketAddr, quic_port: u16, at_ms: u128) -> bool {
        let probe = ak_net::holepunch::is_probe_packet(payload);
        if !probe || payload.len() > 64 {
            self.bad_packets.push((payload.len(), probe));
            return true;
        }
        self.probes += 1;
        self.first_probe_ms.get_or_insert(at_ms);
        self.last_probe_ms = Some(at_ms);
        if from.port() == quic_port {
            self.first_match_ms.get_or_insert(at_ms);
            true
        } else {
            self.other_source_probes += 1;
            false
        }
    }
}

/// How the watching ended.
#[derive(Debug, PartialEq, Eq)]
enum WatchEnd {
    /// A probe-shaped packet from the receiver's bound QUIC port, read
    /// before the deadline.
    Matched,
    /// A datagram that is not what this socket is for.
    BadPacket,
    /// The deadline passed: 30 s after the sender's STUN line, or the
    /// punch grace after the joiner's exit, whichever came first.
    Deadline,
    /// The socket could not be switched to non-blocking reads: the error's
    /// kind and OS code. Nothing was read then.
    Source {
        kind: std::io::ErrorKind,
        os: Option<i32>,
    },
    /// A read failed for a reason other than "nothing queued".
    ReadError,
}

/// The joiner's exit, as the loop first saw it.
struct JoinerExit {
    at_ms: u128,
    status: String,
}

/// How the watching of the socket ended, with what the report of a failure
/// needs.
struct PunchWatched {
    end: WatchEnd,
    exit: Option<JoinerExit>,
    /// The deadline the watching worked with: the one given, or the punch
    /// grace after the joiner's exit, whichever came first.
    deadline_ms: u128,
}

/// Read the watched socket until a probe-shaped packet from `quic_port`
/// arrives, a datagram is not what the socket is for, a read fails, or the
/// deadline passes — `deadline_ms`, shortened to `grace_ms` after the
/// joiner's exit (`joiner_exit`, asked before every read) is first seen.
/// The socket is switched to non-blocking reads once, and that is checked:
/// when it fails, nothing is read and the end says so with the error's
/// kind and OS code. Before every read the remaining budget is checked, so
/// a packet that is only read at or after the deadline is never a hit; a
/// match, a bad datagram or a hard read error ends the reading at once.
/// After a read that found nothing, what is left is taken after the read —
/// a read takes time too — and nothing is waited once nothing is left
/// (plan of 2026-11-28, section C; review 22).
fn watch_punch(
    source: &mut impl DatagramSource,
    quic_port: u16,
    deadline_ms: u128,
    grace_ms: u128,
    joiner_exit: &mut dyn FnMut() -> Option<String>,
    watch: &mut PunchWatch,
) -> PunchWatched {
    if let Err(error) = source.set_nonblocking(true) {
        return PunchWatched {
            end: WatchEnd::Source {
                kind: error.kind(),
                os: error.raw_os_error(),
            },
            exit: None,
            deadline_ms,
        };
    }
    let mut deadline_ms = deadline_ms;
    let mut exit: Option<JoinerExit> = None;
    let mut buffer = [0u8; PUNCH_BUFFER];
    loop {
        let now = source.now_ms();
        if now >= deadline_ms {
            return PunchWatched {
                end: WatchEnd::Deadline,
                exit,
                deadline_ms,
            };
        }
        if exit.is_none() {
            if let Some(status) = joiner_exit() {
                // The joiner ending (any status) means the transfer is
                // over. The receiver's punch loop, started at pairing, may
                // still be inside its window: the socket keeps being read
                // for that long, and no longer.
                deadline_ms = deadline_ms.min(now + grace_ms);
                exit = Some(JoinerExit { at_ms: now, status });
            }
        }
        let ended = match source.recv_from(&mut buffer) {
            Ok((len, from)) => {
                let at_ms = source.now_ms();
                if !watch.saw(&buffer[..len], from, quic_port, at_ms) {
                    None
                } else if watch.first_match_ms.is_some_and(|at| at >= deadline_ms) {
                    // Read only after the deadline: not a hit.
                    watch.late_match_ms = watch.first_match_ms.take();
                    Some(WatchEnd::Deadline)
                } else if watch.matched() {
                    Some(WatchEnd::Matched)
                } else {
                    Some(WatchEnd::BadPacket)
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                watch.interrupted += 1;
                None
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                watch.empty_reads += 1;
                // The read took time: what is left is taken after it, and
                // with nothing left nothing more is asked of the socket —
                // not even a wait of nothing (review 23).
                let left = deadline_ms.saturating_sub(source.now_ms());
                if left > 0 {
                    source.wait_a_little(
                        PUNCH_POLL.min(std::time::Duration::from_millis(left as u64)),
                    );
                }
                None
            }
            Err(error) => {
                watch.read_error = Some(redact(&error.to_string()));
                Some(WatchEnd::ReadError)
            }
        };
        if let Some(end) = ended {
            return PunchWatched {
                end,
                exit,
                deadline_ms,
            };
        }
    }
}

/// What the receiver's `[pair-diag] receiver punch loop ended:` line says
/// about the watched port. Only `Sent` proves that the loop sent to that
/// port; everything else names what is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PunchRecord {
    /// The loop has not ended yet, or never ran: no end line.
    NoEndLine,
    /// The line is there; the watched port is not among the selected
    /// targets (the list may be empty).
    NotSelected,
    /// Selected, and no send to it succeeded (`@0/0`).
    NeverSent,
    /// Selected, but the evidence does not decide: an item of the list is
    /// not a well-formed target or has one count zero and the other not —
    /// anywhere in the list —, or the watched port is that of several
    /// targets. What is said is the category, the position and the count.
    Undecided(String),
    /// Selected alone: target `index` of `of`, first sent on tick `tick`
    /// (1-based), `packets` sent in all.
    Sent {
        index: usize,
        of: usize,
        tick: u32,
        packets: u32,
    },
}

impl PunchRecord {
    fn describe(&self) -> String {
        match self {
            PunchRecord::NoEndLine => "no end line yet (the loop starts once pairing completes \
                 and ends with its window or the first connection)"
                .to_string(),
            PunchRecord::NotSelected => {
                "the watched port is not among the selected target(s)".to_string()
            }
            PunchRecord::NeverSent => {
                "the watched port is a selected target, but no send to it succeeded (@0/0)"
                    .to_string()
            }
            PunchRecord::Undecided(why) => {
                format!("the evidence does not decide: {why}")
            }
            PunchRecord::Sent {
                index,
                of,
                tick,
                packets,
            } => format!(
                "the watched port is target {index} of {of}, first sent on tick {tick}, \
                 {packets} packet(s)"
            ),
        }
    }
}

/// The part of the receiver's end line after `selected [` and before `];`,
/// read strictly: the whole list, every entry a well-formed target with a
/// pair of counts, the ports compared as numbers. Anything else decides
/// nothing, and nothing of the list is repeated then (plan of 2026-11-28,
/// round 23, section C; reviews 22 and 23).
fn punch_loop_record(receiver_err: &str, watched_port: u16) -> PunchRecord {
    const HEAD: &str = "[pair-diag] receiver punch loop ended: ";
    let Some(said) = receiver_err
        .lines()
        .filter_map(|line| line.split_once(HEAD).map(|(_, said)| said))
        .next_back()
    else {
        return PunchRecord::NoEndLine;
    };
    let undecided = |why: String| PunchRecord::Undecided(why);
    let Some(after) = said.split("selected [").nth(1) else {
        return undecided("the end line names no `selected [` list".to_string());
    };
    // The list must be whole: its end delimiter is there.
    let Some((selected, _)) = after.split_once("];") else {
        return undecided(
            "the end line is cut off inside the selected list, so its evidence is not whole"
                .to_string(),
        );
    };
    // The legal empty table.
    if selected.is_empty() {
        return PunchRecord::NotSelected;
    }
    // The whole list, cut on its one separator: nothing is dropped, so an
    // empty item anywhere is seen (review 23).
    let entries: Vec<&str> = selected.split(", ").collect();
    // Every entry is `port@tick/packets`: a decimal u16 and two decimal
    // u32, written with digits only. A bad one anywhere — beside the
    // watched target or not — makes the whole list undecidable; what is
    // said of it is its position and the count, never the list, whose items
    // may be made to carry anything.
    for (index, entry) in entries.iter().enumerate() {
        if parse_punch_entry(entry).is_none() {
            return undecided(format!(
                "selected target {} of {} is not a well-formed target",
                index + 1,
                entries.len()
            ));
        }
    }
    let parsed: Vec<(u16, u32, u32)> = entries
        .iter()
        .map(|entry| parse_punch_entry(entry).expect("well-formed"))
        .collect();
    // Every target's counts are a pair — both zero, or both positive: a
    // target with one count zero and the other not is not evidence.
    for (index, (_, tick, packets)) in parsed.iter().enumerate() {
        if (*tick == 0) != (*packets == 0) {
            return undecided(format!(
                "selected target {} of {} has one count zero and the other not",
                index + 1,
                entries.len()
            ));
        }
    }
    let watched: Vec<usize> = parsed
        .iter()
        .enumerate()
        .filter(|(_, (port, _, _))| *port == watched_port)
        .map(|(index, _)| index)
        .collect();
    if watched.is_empty() {
        return PunchRecord::NotSelected;
    }
    if watched.len() > 1 {
        return undecided(format!(
            "the watched port is the port of {} of the {} selected target(s), \
             so one target cannot be named",
            watched.len(),
            entries.len()
        ));
    }
    let index = watched[0];
    let (_, tick, packets) = parsed[index];
    match (tick, packets) {
        (0, 0) => PunchRecord::NeverSent,
        (_, _) => PunchRecord::Sent {
            index: index + 1,
            of: entries.len(),
            tick,
            packets,
        },
    }
}

/// One entry of a `selected […]` list: `port@tick/packets`.
fn parse_punch_entry(entry: &str) -> Option<(u16, u32, u32)> {
    let (port, counts) = entry.split_once('@')?;
    let (tick, packets) = counts.split_once('/')?;
    Some((decimal(port)?, decimal(tick)?, decimal(packets)?))
}

/// A decimal number as the CLI writes it: digits only — no sign, no
/// leading zero — and `None` beyond the type's range.
fn decimal<T: std::str::FromStr>(text: &str) -> Option<T> {
    let bytes = text.as_bytes();
    if bytes.is_empty()
        || !bytes.iter().all(u8::is_ascii_digit)
        || (bytes.len() > 1 && bytes[0] == b'0')
    {
        return None;
    }
    text.parse().ok()
}

/// Plan of 2026-11-28 (after review 22), section B: an error record is a
/// line's shape — the CLI's `Error:` at the start of a line, a Rust panic's
/// header — not the same words inside a file name or a message. A process
/// that ended well with such words does not stop a wait on another process.
#[test]
fn an_error_record_is_a_line_shape_not_a_word_inside_a_name() {
    let clean = LineLog::synthetic(
        "clean",
        &[
            "created Error: test\\device.key and went on".to_string(),
            "the hook never panicked at all; all good".to_string(),
        ],
        &["saved to C:\\lab\\Error: x\\out".to_string()],
        true,
        Watched::Exited(exit_status(0)),
    );
    assert!(
        !clean.has_error_line(),
        "words inside a name and a message are not error records"
    );
    assert!(!clean.ended_with_error());
    // The same shape on stdout, from a process that exited 0 with both
    // pipes ended, is text: the CLI's errors and a panic's header go to
    // stderr (review 23).
    let loud = LineLog::synthetic(
        "loud",
        &["Error: written to stdout by a process that ended well".to_string()],
        &[],
        true,
        Watched::Exited(exit_status(0)),
    );
    assert!(
        !loud.has_error_line(),
        "a line of stdout is not an error record"
    );
    assert!(
        !loud.ended_with_error(),
        "a process that ended well is not over badly"
    );
    let waited = LineLog::synthetic("waited", &[], &[], false, Watched::Running);
    let text = panic_text(|| {
        waited.wait_for_stream(
            Stream::Stdout,
            "never comes",
            std::time::Duration::from_millis(120),
            &[("loud", &loud)],
        );
    });
    assert!(
        text.contains("waited the full"),
        "a wait does not stop for text on stdout"
    );
    // …and the same process gives the line: both its pipes are closed, it
    // exited 0 and its stdout holds `Error:` — and the wait returns that
    // line, not a stop (round 26, review 24's R1-6: the control above only
    // says that the wait was not stopped).
    let found = loud.wait_for_stream(
        Stream::Stdout,
        "Error: written to stdout",
        std::time::Duration::from_secs(30),
        &[("waited", &waited)],
    );
    assert_eq!(
        found, "Error: written to stdout by a process that ended well",
        "the wait did not return the line the waited process gave"
    );
    for record in [
        "Error: invite redeem C:\\x",
        "thread 'main' panicked at src/main.rs:1:2:",
        "  Error: indented",
    ] {
        let failed = LineLog::synthetic(
            "failed",
            &[],
            &[record.to_string()],
            true,
            Watched::Exited(exit_status(0)),
        );
        assert!(failed.has_error_line(), "{record:?}");
        assert!(failed.ended_with_error(), "{record:?}");
    }
    // The wait on another process runs its full time: the clean one is no
    // reason to stop.
    let waited = LineLog::synthetic("waited", &[], &[], false, Watched::Running);
    let text = panic_text(|| {
        waited.wait_for_stream(
            Stream::Stdout,
            "never comes",
            std::time::Duration::from_millis(120),
            &[("clean", &clean)],
        );
    });
    assert!(text.contains("waited the full"), "{text}");
}

/// Plan of 2026-11-28 (after review 22), section B: a pairing's first four
/// bytes are read where the registry's decision lines print them — behind
/// the word `pairing`, in brackets or not — and only as exactly eight hex
/// digits. Seven or nine digits, a longer identifier or other bytes are
/// no prefix, and none of them makes the reader panic.
#[test]
fn prefixes_follow_the_registry_s_grammar_and_take_only_eight_hex_digits() {
    use common::report::pairing_prefixes_in;
    let hex =
        |bytes: [u8; 4]| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
    let real = [
        "prepared from 1a2b3c4d answered unavailable: no transaction to prepare (pairing a5a5a5a5)",
        "pairing a5a5a5a5 notice 1 to the requester 1a2b3c4d: prepared answered unavailable: no transaction on record; enqueued (connection 1)",
        "pairing 0badf00d aborted by an explicit request from 1a2b3c4d",
        "sweep: pairing 0badf00d is past its deadline and is aborted; notifying its owner and its redeemer",
        "pairing 0badf00d notice to the owner 1a2b3c4d: sweep: past its deadline; dropped: the device is offline",
        "redeem from 1a2b3c4d begun under code revision 1, 89999 ms before its deadline (pairing cafebabe)",
        "ghost redeem expired at its 90000 ms deadline (pairing A5A5A5A5)",
    ];
    let found: Vec<String> = pairing_prefixes_in(real)
        .iter()
        .map(|bytes| hex(*bytes))
        .collect();
    assert_eq!(
        found,
        [
            hex([0xa5; 4]),
            hex([0x0b, 0xad, 0xf0, 0x0d]),
            hex([0xca, 0xfe, 0xba, 0xbe])
        ]
    );
    for line in [
        "pairing 1234567 x",
        "pairing 123456789 x",
        "pairing 0badf00d0badf00d x",
        "pairing 甲乙ab x",
        "pairing cafebab x",
        "pairingdeadbeef x",
        "thepairing 0badf00d x",
        "pairing ",
        // The right side closes the shape: a bracket of its own, or a
        // space with a field behind it (review 23).
        "pairing 0badf00d_ x",
        "pairing 0badf00dzz x",
        "pairing 0badf00dT x",
        "pairing 0badf00d, x",
        "(pairing 0badf00d",
        "(pairing 0badf00d x",
        "sweep: pairing 0badf00d",
        "pairing 0badf00d ",
        "x(pairing 0badf00d)",
        "pairing 0badf00d甲 x",
    ] {
        let found = std::panic::catch_unwind(|| pairing_prefixes_in([line]));
        assert!(
            matches!(found, Ok(ref found) if found.is_empty()),
            "{line:?} is no prefix"
        );
    }
}

/// Plan of 2026-11-28 (after review 22), section B: a line counts for a
/// wait only when it was read strictly before its deadline. The report
/// prints whole milliseconds and cannot tell the positions apart; the
/// decision can.
#[test]
fn a_line_counts_only_when_it_was_read_strictly_before_the_deadline() {
    use std::time::Duration;
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let before = TimedLine::read_at(deadline - Duration::from_nanos(1), "x".to_string());
    let at = TimedLine::read_at(deadline, "x".to_string());
    let after = TimedLine::read_at(deadline + Duration::from_micros(1), "x".to_string());
    assert!(before.was_read_before(deadline));
    assert!(!at.was_read_before(deadline));
    assert!(!after.was_read_before(deadline));
    // Through the wait: a line read after its zero deadline, within the
    // same millisecond, does not count — it is in the report only.
    let log = LineLog::synthetic(
        "p",
        &["the target line".to_string()],
        &[],
        false,
        Watched::Running,
    );
    {
        let mut state = log.state.lock().unwrap();
        state.lines[0].at = std::time::Instant::now() + Duration::from_micros(500);
    }
    let text = panic_text(|| {
        log.wait_for_stream(Stream::Stdout, "the target line", Duration::ZERO, &[]);
    });
    assert!(text.contains("waited the full"), "{text}");
    assert!(text.contains("the target line"), "{text}");
    // One read before its deadline does.
    let log = LineLog::synthetic("p", &["in time".to_string()], &[], false, Watched::Running);
    let found = log.wait_for_stream(Stream::Stdout, "in time", Duration::ZERO, &[]);
    assert_eq!(found, "in time");
}

/// Plan of 2026-11-30 (after review 23), section B; round 26 (review 24's
/// R1-4, R1-6 and R1-8): why a wait stopped is decided once, and the deadline
/// decides first. A bad end first seen one nanosecond before the deadline
/// stops the wait early; first seen at the deadline, or one nanosecond after
/// it, the wait has run out in time, whatever else is true then — with a zero
/// budget too, which is a control only when the bad end is there before the
/// wait starts: a wait with no budget has run out at its first reading of the
/// clock and never looks again, so an end set behind it is one it never saw.
/// A line read strictly before the deadline is taken when the wait looks
/// after it — also when it comes in between a wait's look at the buffer and
/// its reading of the clock, behind which there is no next round: the wait
/// looks once more before it gives up. One nanosecond before the deadline
/// such a line is taken; at the deadline and one nanosecond after it the wait
/// has run out. The waits are the real ones, on a clock this test holds; the
/// line is put into the buffer at the very reading of the clock that lets the
/// wait run out, so where it comes in needs no sleep to be told. A failure
/// names the case and the reason that was taken.
#[test]
fn a_wait_stops_early_only_before_its_deadline() {
    use common::report::hold_clock;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use std::time::Duration;
    const SECOND: u128 = 1_000_000_000;
    // (the wait looks on a stream and at others, the budget, the bad end's
    // distance from the deadline in nanoseconds, whether the bad end is the
    // waited process's own, the reason that must be taken)
    let cases: [(bool, u128, i64, bool, &str); 8] = [
        (true, 10 * SECOND, -1, false, "early"),
        (true, 10 * SECOND, 0, false, "deadline"),
        (true, 10 * SECOND, 1, false, "deadline"),
        (false, 10 * SECOND, -1, true, "early"),
        (false, 10 * SECOND, 0, true, "deadline"),
        (false, 10 * SECOND, 1, true, "deadline"),
        // The control of a zero budget: its deadline is now.
        (true, 0, 1, false, "deadline"),
        (false, 0, 1, true, "deadline"),
    ];
    let bad_exit = exit_status(1);
    let mut wrong: Vec<String> = Vec::new();
    for (index, (stream, budget_ns, offset, own, reason)) in cases.into_iter().enumerate() {
        let budget = Duration::from_nanos(budget_ns as u64);
        let base = Instant::now();
        let held = Arc::new(AtomicI64::new(0));
        let reads = Arc::new(AtomicUsize::new(0));
        let waiting = LineLog::synthetic("waiting", &[], &[], false, Watched::Running);
        let other = LineLog::synthetic("other", &[], &[], false, Watched::Running);
        let (ended, ended_name) = if own {
            (waiting.clone(), "waiting")
        } else {
            (other.clone(), "other")
        };
        let ended_exit = Arc::clone(ended.exit.as_ref().expect("a watched log"));
        // A wait with no budget is over at its first reading of the clock:
        // its bad end has to be there before the wait starts.
        let zero = budget.is_zero();
        if zero {
            *ended_exit.lock().unwrap() = Watched::Exited(bad_exit);
        }
        let clock = Arc::clone(&held);
        let read = Arc::clone(&reads);
        let waiter = std::thread::spawn(move || {
            let _held = hold_clock(move || {
                let _ = read.fetch_add(1, Ordering::SeqCst);
                base + Duration::from_nanos(clock.load(Ordering::SeqCst).max(0) as u64)
            });
            panic_text(|| {
                if stream {
                    waiting.wait_for_stream(
                        Stream::Stdout,
                        "never comes",
                        budget,
                        &[("other", &other)],
                    );
                } else {
                    waiting.wait_count("never comes", 1, budget);
                }
            })
        });
        if !zero {
            // The bad end is first seen `offset` from the deadline. The
            // waiter has its deadline (the first reading of the clock) and
            // has looked once (the second) before the clock is put there and
            // the end is set — a wait that starts late has a later deadline,
            // and is not what these cases are about.
            let by = Instant::now() + Duration::from_secs(5);
            while reads.load(Ordering::SeqCst) < 2 && Instant::now() < by {
                std::thread::sleep(Duration::from_millis(1));
            }
            held.store(budget_ns as i64 + offset, Ordering::SeqCst);
            *ended_exit.lock().unwrap() = Watched::Exited(bad_exit);
        }
        let text = waiter.join().expect("the wait ends");
        let early = text.contains("stopped early:") && !text.contains("waited the full");
        let on_time = text.contains(&format!("waited the full {budget:?}"))
            && !text.contains("stopped early:");
        let taken = match (early, on_time) {
            (true, false) => "early",
            (false, true) => "deadline",
            _ => "neither",
        };
        if taken != reason {
            wrong.push(format!(
                "case {index}: the reason taken is {taken}, not {reason}"
            ));
        }
        if reason == "early"
            && !text.contains(&format!("stopped early: {ended_name} had already ended"))
        {
            wrong.push(format!(
                "case {index}: the early stop does not name {ended_name}"
            ));
        }
    }

    // A line that comes in between a wait's look at the buffer and its
    // reading of the clock. The clock this test holds is read twice before
    // the wait decides anything: the first reading gives the deadline, and
    // the second — after the first look, before the decision — is where the
    // line is put into the buffer, at `offset` from the deadline; that same
    // reading says the deadline is past. Both entries of this module, for a
    // line and for a count (the admission file has a wait of its own, checked
    // there).
    let budget = Duration::from_secs(10);
    let late_cases: [(&'static str, bool, i64, bool); 6] = [
        (
            "a wait for a line, the line one nanosecond before the deadline",
            false,
            -1,
            true,
        ),
        (
            "a wait for a line, the line at the deadline",
            false,
            0,
            false,
        ),
        (
            "a wait for a line, the line one nanosecond after the deadline",
            false,
            1,
            false,
        ),
        (
            "a wait for a count, the line one nanosecond before the deadline",
            true,
            -1,
            true,
        ),
        (
            "a wait for a count, the line at the deadline",
            true,
            0,
            false,
        ),
        (
            "a wait for a count, the line one nanosecond after the deadline",
            true,
            1,
            false,
        ),
    ];
    for (named, counted, offset, taken) in late_cases {
        let base = Instant::now();
        // The deadline, less or plus the offset's nanoseconds.
        let read_at = match offset {
            -1 => base + budget - Duration::from_nanos(1),
            0 => base + budget,
            _ => base + budget + Duration::from_nanos(1),
        };
        let past = budget + Duration::from_nanos(1);
        let reads = Arc::new(AtomicUsize::new(0));
        let log = LineLog::synthetic("p", &[], &[], false, Watched::Running);
        let lines = Arc::clone(&log.state);
        let read = Arc::clone(&reads);
        let waiter = std::thread::spawn(move || {
            let _held = hold_clock(move || {
                let reading = read.fetch_add(1, Ordering::SeqCst);
                if reading == 1 {
                    // After the first look at the buffer, before the decision.
                    lines
                        .lock()
                        .unwrap()
                        .lines
                        .push(TimedLine::read_at(read_at, "in time".to_string()));
                    return base + past;
                }
                base
            });
            let waited = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if counted {
                    log.wait_count("in time", 1, budget);
                    "counted".to_string()
                } else {
                    log.wait_for_stream(Stream::Stdout, "in time", budget, &[])
                }
            }));
            match waited {
                Ok(found) => Ok(found),
                Err(payload) => Err(said(payload.as_ref())),
            }
        });
        let how = |text: &str| {
            let early = text.contains("stopped early:") && !text.contains("waited the full");
            let on_time = text.contains(&format!("waited the full {budget:?}"))
                && !text.contains("stopped early:");
            match (early, on_time) {
                (true, false) => "stopped early",
                (false, true) => "ran out in time",
                _ => "neither stopped early nor ran out in time",
            }
        };
        let expected = if counted { "counted" } else { "in time" };
        match waiter.join().expect("the waiter ends") {
            Ok(found) if taken => {
                if found != expected {
                    wrong.push(format!("{named}: another line was taken"));
                }
            }
            Ok(_) => wrong.push(format!("{named}: the wait did not give up")),
            Err(text) if taken => wrong.push(format!(
                "{named}: the wait gave up although the line was read before the deadline ({})",
                how(&text)
            )),
            Err(text) => {
                if how(&text) != "ran out in time" {
                    wrong.push(format!("{named}: {}", how(&text)));
                }
                // The line is in the report, for it was read.
                if !text.contains("in time") {
                    wrong.push(format!("{named}: the line is missing from the report"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// What a thread that panicked said, when it said something.
fn said(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_string();
    }
    "something that is neither a String nor a &str".to_string()
}

/// A registry database with one transaction whose pairing id starts with
/// `prefix` (eight hex digits) and is in `state`; the other tables a
/// registry has are absent.
fn make_registry_db(dir: &std::path::Path, prefix: &str, state: &str) -> std::path::PathBuf {
    let db = dir.join(format!("registry-{prefix}.db"));
    const MAKE_DB: &str = "import sqlite3, sys\n\
c = sqlite3.connect(sys.argv[1])\n\
c.execute('CREATE TABLE pairing_transactions (pairing_id BLOB, state TEXT, created_unix_ms INTEGER, \
updated_unix_ms INTEGER, deadline_unix_ms INTEGER, code_revision INTEGER, owner_proof_mac BLOB, \
redeemer_proof_mac BLOB, owner_prepared_signature BLOB, redeemer_prepared_signature BLOB, \
commit_revision INTEGER, owner_applied_signature BLOB, redeemer_applied_signature BLOB, \
owner_endpoint BLOB, redeemer_endpoint BLOB)')\n\
c.execute('INSERT INTO pairing_transactions (pairing_id, state, created_unix_ms, updated_unix_ms, \
deadline_unix_ms, code_revision, redeemer_proof_mac) VALUES (?, ?, 1000, 2000, 90000, 1, ?)', \
(bytes.fromhex(sys.argv[2] + '11' * 12), sys.argv[3], b'\\x00'))\n\
c.commit()\n";
    let status = common::report::run_python(&["-c", MAKE_DB, &db.to_string_lossy(), prefix, state])
        .expect("the snapshot's interpreter");
    assert!(
        status.success(),
        "the interpreter could not make the database"
    );
    db
}

/// Plan of 2026-11-28 (after review 22), section B: a wait for a child's
/// exit that fails freezes the whole chain once — one settle, one freeze —
/// so the child's last line, read in during the settle, and the other
/// processes of the chain are in the report.
#[test]
fn a_failed_exit_wait_freezes_the_whole_chain_once() {
    use common::report::{counts, exit_failed, hold};
    let exited = LineLog::synthetic(
        "exited",
        &["the work was done".to_string()],
        &[],
        false,
        Watched::Exited(exit_status(1)),
    );
    // The last line is still in the pipe: it arrives 150 ms after the
    // exit, with the pipe's end.
    let stderr = Arc::clone(exited.stderr.as_ref().unwrap());
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        let mut state = stderr.lock().unwrap();
        state
            .lines
            .push(TimedLine::now("Error: the last word".to_string()));
        state.end = Some((since_origin_ms(), None));
    });
    let running = LineLog::synthetic(
        "running",
        &["still at work".to_string()],
        &[],
        false,
        Watched::Running,
    );
    hold(&exited);
    hold(&running);
    let before = counts();
    let text = panic_text(|| exit_failed("cli child exited with a status"));
    let after = counts();
    assert_eq!(
        (after.0 - before.0, after.1 - before.1),
        (1, 1),
        "one settle, one freeze"
    );
    assert!(
        text.starts_with("cli child exited with a status;"),
        "{text}"
    );
    for heading in ["--- exited (", "--- running ("] {
        assert_eq!(text.matches(heading).count(), 1, "{heading} in:\n{text}");
    }
    assert!(text.contains("Error: the last word"), "{text}");
    assert!(text.contains("still at work"), "{text}");
}

/// Plan of 2026-11-28 (after review 22), section B: a report reads the
/// registry once. Its decisions are cut from the frozen stderr; the
/// lookups and the global snapshot come out of the one run of the snapshot
/// script, whatever the number of pairings; rendering reads nothing, so a
/// line that arrives after the cut and a second rendering change nothing.
#[test]
fn a_report_reads_the_registry_once() {
    use common::report::{counts, register_registry, set_decision_cursor};
    // A registry database with one transaction, aborted, whose pairing id
    // starts with a5a5a5a5; the other tables a registry has are absent.
    let dir = tempfile::tempdir().expect("a temporary directory");
    let db = make_registry_db(dir.path(), "a5a5a5a5", "aborted");
    let registry = LineLog::synthetic(
        "registry",
        &["v2 pairing registry on tls 127.0.0.1:41661 (db <path>)".to_string()],
        &[
            "v2 registry server listening on tls 127.0.0.1:41661 (registry 9f9f9f9f)".to_string(),
            "redeem from 1a2b3c4d begun under code revision 1, 89999 ms before its deadline (pairing a5a5a5a5)".to_string(),
            "pairing a5a5a5a5 aborted by an explicit request from 1a2b3c4d".to_string(),
            "pairing 0badf00d notice 1 to the redeemer 1a2b3c4d: explicit abort by the other participant; enqueued (connection 4)".to_string(),
        ],
        false,
        Watched::Running,
    );
    let redeemer = LineLog::synthetic(
        "redeemer",
        &["starting".to_string()],
        &[],
        false,
        Watched::Running,
    );
    // The freeze runs on the thread that started the registry (its reports
    // are that thread's). A two-way barrier stands between the cut and what
    // is read off it: the freezing thread waits there, the registry writes a
    // decision into its live stderr on this side, then the freeze goes on
    // (review 23).
    let (at_cut_tx, at_cut_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let stderr = Arc::clone(registry.stderr.as_ref().expect("the registry's stderr"));
    let logs = (redeemer.clone(), registry.clone());
    let freezing = std::thread::spawn(move || {
        let (redeemer, registry) = logs;
        register_registry(&registry, db);
        set_decision_cursor(&registry, 1);
        let chain = [("redeemer", &redeemer), ("registry", &registry)];
        let before = counts();
        let frozen = {
            let _hook = common::report::on_after_the_cut(move || {
                at_cut_tx.send(()).expect("the test is waiting at the cut");
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .expect("the test releases the freeze");
            });
            freeze(&chain)
        };
        let middle = counts();
        let later = freeze(&chain);
        let after = counts();
        let shown = counts();
        for _ in 0..3 {
            frozen.render();
        }
        let shown_after = counts();
        (
            frozen,
            later,
            (
                middle.0 - before.0,
                middle.1 - before.1,
                middle.2 - before.2,
            ),
            (after.0 - middle.0, after.1 - middle.1, after.2 - middle.2),
            (
                shown_after.0 - shown.0,
                shown_after.1 - shown.1,
                shown_after.2 - shown.2,
            ),
        )
    });
    at_cut_rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the freeze reached the cut");
    // The registry writes a decision now: after the cut, before anything is
    // read off it.
    stderr.lock().unwrap().lines.push(TimedLine::now(
        "pairing cafebabe aborted by an explicit request from 1a2b3c4d".to_string(),
    ));
    release_tx
        .send(())
        .expect("the freeze is waiting at the cut");
    let (frozen, later, first_counts, second_counts, renders) =
        freezing.join().expect("the freezing thread");
    assert_eq!(
        first_counts,
        (1, 1, 1),
        "one settle, one freeze, one run of the script"
    );
    assert_eq!(
        second_counts,
        (1, 1, 1),
        "the next freeze reads the database once more"
    );
    assert_eq!(renders, (0, 0, 0), "rendering reads nothing");
    let first = frozen.render();
    assert_eq!(frozen.render(), first, "rendering reads nothing");
    // The decision written after the cut is in nothing of the first report:
    // not in its timeline, its decisions or its lookups.
    assert!(
        !first.contains("cafebabe"),
        "a decision written after the cut reached the first report"
    );
    assert!(
        !frozen
            .decisions
            .iter()
            .any(|line| line.contains("cafebabe")),
        "a decision written after the cut is among the first report's decisions"
    );
    assert_eq!(
        frozen
            .transactions
            .as_deref()
            .unwrap_or("")
            .matches("pairing-attempt-")
            .count(),
        2,
        "the first report's lookups name the two pairings decided before the cut"
    );
    // The next freeze has it.
    let second = later.render();
    assert!(
        second.contains("pairing cafebabe aborted"),
        "the next freeze lacks the decision written after the cut"
    );
    assert_eq!(
        later
            .transactions
            .as_deref()
            .unwrap_or("")
            .matches("pairing-attempt-")
            .count(),
        3,
        "the next freeze's lookups name the three pairings"
    );
    // The decisions since the cursor: the line before it is not among them.
    let section = first
        .split("registry decisions and notices from its stderr line 1 on")
        .nth(1)
        .expect("the decisions since the cursor");
    assert!(section.contains("pairing a5a5a5a5 aborted"), "{section}");
    assert!(
        !section.contains("v2 registry server listening"),
        "{section}"
    );
    // Two pairings are named since the cursor: both lookups come out of
    // the one read, under their aliases.
    let lookups = first
        .split("the database's only candidate")
        .nth(1)
        .expect("the lookups");
    assert!(
        lookups.contains("\"alias\": \"pairing-attempt-1\", \"matches\": 1, \"row\": {"),
        "{lookups}"
    );
    assert!(lookups.contains("\"state\": \"aborted\""), "{lookups}");
    assert!(
        lookups.contains("\"alias\": \"pairing-attempt-2\", \"matches\": 0, \"row\": null"),
        "{lookups}"
    );
    assert!(lookups.contains("read from +"), "{lookups}");
    // The global snapshot is the rest of the same output: the lookups are
    // not in it a second time, and the tables that are not there say so.
    let snapshot = first
        .split("read-only snapshot")
        .nth(1)
        .expect("the snapshot");
    assert!(!snapshot.contains("\"about\""), "{snapshot}");
    assert!(
        snapshot.contains("\"invite_codes\": {\"present\": false}"),
        "{snapshot}"
    );
    assert!(snapshot.contains("\"pairing_transactions\""), "{snapshot}");
    // What could be timed of that one read (plan of 2026-11-29, the second
    // supplementary plan): on a real run the script's two markers were read
    // and the report says so, after the JSON, from the frozen copy alone.
    let stages = frozen.stages.as_ref().expect("the database was read");
    assert!(
        stages.spawned.is_some()
            && stages.opening.is_some()
            && stages.closed.is_some()
            && stages.open_to_close.is_some()
            && stages.collected.is_some()
            && stages.checked.is_some()
            && stages.given_up.is_none(),
        "{}",
        stages.describe()
    );
    assert!(
        first.contains("stages of the snapshot, each from the start of the call"),
        "{first}"
    );
    assert!(
        !first.contains("AK_SNAPSHOT_STAGE"),
        "the markers themselves are not for the report:\n{first}"
    );
}

/// Plan of 2026-11-28 (after review 22), section B: with no cursor a
/// registry's decisions are marked where they stand and not listed twice;
/// with one they are listed from it; a cursor belongs to its registry, and
/// so do its decisions and its database's rows; a database that cannot be
/// read says so and is never a zero row.
#[test]
fn a_registry_s_decisions_are_marked_or_listed_and_a_cursor_belongs_to_its_registry() {
    use common::report::{
        register_registry, registry_snapshot_about_until, set_decision_cursor, SnapshotFailure,
        SNAPSHOT_BUDGET,
    };
    let dir = tempfile::tempdir().expect("a temporary directory");
    let missing = dir.path().join("missing.db");
    // Two registries of the same name, on different pipes, with two
    // databases that can be told apart by their one row (review 23).
    let db_a = make_registry_db(dir.path(), "a5a5a5a5", "aborted");
    let db_b = make_registry_db(dir.path(), "cafebabe", "ready");
    let registry = LineLog::synthetic(
        "registry",
        &[],
        &[
            "v2 registry server listening on tls 127.0.0.1:41661 (registry 9f9f9f9f)".to_string(),
            "pairing a5a5a5a5 aborted by an explicit request from 1a2b3c4d".to_string(),
        ],
        false,
        Watched::Running,
    );
    register_registry(&registry, db_a.clone());
    let lookups = |frozen: &common::report::Frozen| frozen.transactions.clone().unwrap_or_default();
    // No cursor: the decision is marked where it stands, not listed again,
    // and its lookup reads the first database.
    let frozen = freeze(&[("registry", &registry)]);
    let text = frozen.render();
    assert!(
        text.contains("err: [decision] pairing a5a5a5a5 aborted"),
        "with no cursor the decision is not marked"
    );
    assert!(
        !text.contains("[decision] v2 registry server"),
        "with no cursor a line that decides nothing is marked"
    );
    assert_eq!(
        text.matches("pairing a5a5a5a5 aborted").count(),
        1,
        "with no cursor the decision is listed a second time"
    );
    assert!(
        !text.contains("from its stderr line"),
        "with no cursor the decisions are listed from a cursor"
    );
    let first = lookups(&frozen);
    assert!(
        first.contains("\"alias\": \"pairing-attempt-1\", \"matches\": 1, \"row\": {")
            && first.contains("\"state\": \"aborted\"")
            && !first.contains("ready"),
        "the lookups did not read the first database"
    );
    // The cursor at line 0, said out loud: every line from it on is
    // listed, nothing is marked.
    set_decision_cursor(&registry, 0);
    let text = freeze(&[("registry", &registry)]).render();
    assert!(
        text.contains("from its stderr line 0 on"),
        "a cursor at line 0 is not honoured"
    );
    assert!(
        !text.contains("[decision]"),
        "with a cursor nothing is marked"
    );
    let listed = text
        .split("from its stderr line 0 on")
        .nth(1)
        .unwrap_or("")
        .split("the transactions those decisions name")
        .next()
        .unwrap_or("");
    assert!(
        listed.contains("v2 registry server listening")
            && listed.contains("pairing a5a5a5a5 aborted"),
        "the listing does not start at line 0"
    );
    // The cursor at line 1: the decision only.
    set_decision_cursor(&registry, 1);
    let text = freeze(&[("registry", &registry)]).render();
    assert!(
        !text.contains("[decision]"),
        "with a cursor nothing is marked"
    );
    assert!(
        text.contains("from its stderr line 1 on"),
        "a cursor at line 1 is not honoured"
    );
    let listed = text
        .split("from its stderr line 1 on")
        .nth(1)
        .unwrap_or("")
        .split("the transactions those decisions name")
        .next()
        .unwrap_or("");
    assert!(
        !listed.contains("v2 registry server listening")
            && listed.contains("pairing a5a5a5a5 aborted"),
        "the listing does not start at line 1"
    );
    // Another registry under the same name, on another pipe, with the other
    // database: no cursor of the one before, none of its decisions, and its
    // own row.
    let other = LineLog::synthetic(
        "registry",
        &[],
        &[
            "redeem from 1a2b3c4d begun under code revision 1, 89999 ms before its deadline (pairing cafebabe)".to_string(),
        ],
        false,
        Watched::Running,
    );
    register_registry(&other, db_b.clone());
    let frozen = freeze(&[("registry", &other)]);
    let text = frozen.render();
    assert!(
        !text.contains("a5a5a5a5"),
        "a decision of the registry before is in this report"
    );
    assert!(
        text.contains("err: [decision] redeem from 1a2b3c4d begun"),
        "the cursor of the registry before reached this one: its decision is not marked"
    );
    assert!(
        !text.contains("from its stderr line"),
        "the cursor of the registry before reached this one: its decisions are listed"
    );
    let second = lookups(&frozen);
    assert!(
        second.contains("\"alias\": \"pairing-attempt-1\", \"matches\": 1, \"row\": {")
            && second.contains("\"state\": \"ready\"")
            && !second.contains("aborted"),
        "the lookups did not read the second database"
    );
    // A cursor set on another registry's log does not reach this one.
    set_decision_cursor(&registry, 1);
    assert!(
        freeze(&[("registry", &other)])
            .render()
            .contains("[decision]"),
        "the cursor of another registry reached this one"
    );
    // A database that cannot be read says so and is never a zero row.
    register_registry(&other, missing.clone());
    let text = freeze(&[("registry", &other)]).render();
    assert!(
        text.contains("not taken: the database could not be read"),
        "a database that cannot be be read does not say so"
    );
    assert!(
        !text.contains("matches"),
        "a database that cannot be read is a zero row"
    );
    // The failures, each its own, each with what was timed of its run.
    let failure = registry_snapshot_about_until(
        &missing,
        &[("a", [0; 4])],
        std::time::Instant::now() + SNAPSHOT_BUDGET,
    );
    assert!(
        matches!(failure, Err(SnapshotFailure::Unavailable { .. })),
        "{failure:?}"
    );
    // A deadline already passed when the call is made: nothing is started.
    let failure = registry_snapshot_about_until(&missing, &[], std::time::Instant::now());
    assert!(
        matches!(
            &failure,
            Err(SnapshotFailure::TimedOut { cleanup, stages })
                if cleanup.is_zero() && stages.spawned.is_none()
        ),
        "{failure:?}"
    );
    let said = failure.unwrap_err().report();
    assert!(
        said.contains("the interpreter started not observed")
            && said.contains("the deadline passed at +"),
        "{said}"
    );
}

/// A stand-in for the snapshot script: `body` is Python, written to a file
/// of its own in `dir`; a snapshot runs it through the real interpreter
/// with the real arguments.
fn stand_in_script(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    let script = dir.join("stand-in-snapshot.py");
    std::fs::write(&script, body).expect("write the stand-in script");
    script
}

/// Whether a stage of one run of the snapshot was observed (round 26,
/// review 24's R2-05): at its offset in milliseconds from the start of the
/// call, or not at all. Every scenario settles every stage: observed, or
/// known not to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    At(u128),
    Not,
}

/// The stages a record of one scenario keeps, in order.
const STAGES: [&str; 7] = [
    "the interpreter started",
    "the marker before opening was read",
    "the marker after closing was read",
    "the script's own measure was taken",
    "both pipes were read in",
    "the output was checked",
    "the deadline was noticed",
];

/// What one scenario of the snapshot executor observed — a record the test
/// prints, for the log, and judges stage by stage: how the read ended, what
/// was timed of it, and whether the threads that read the interpreter's
/// pipes were all gone after it.
#[derive(Debug)]
struct Observed {
    scenario: &'static str,
    ended: &'static str,
    stages: [Seen; 7],
    readers_alive: usize,
}

impl Observed {
    /// The record of one scenario, from how its read ended.
    fn of(
        scenario: &'static str,
        outcome: &Result<common::report::TimedSnapshot, common::report::SnapshotFailure>,
    ) -> Observed {
        use common::report::SnapshotFailure;
        let (ended, stages) = match outcome {
            Ok(timed) => ("taken", Some(&timed.stages)),
            Err(SnapshotFailure::TimedOut { stages, .. }) => ("late", Some(&**stages)),
            Err(SnapshotFailure::Unavailable(_, stages)) => ("unavailable", Some(&**stages)),
            Err(SnapshotFailure::InvalidOutput(_, stages)) => ("invalid output", Some(&**stages)),
            Err(SnapshotFailure::Exited { stages, .. }) => {
                ("an exit that is not success", Some(&**stages))
            }
            Err(SnapshotFailure::Interpreter(_)) => ("no interpreter started", None),
            Err(SnapshotFailure::NoDatabase) => ("no database", None),
        };
        let stages = stages.map_or([Seen::Not; 7], |stages| {
            let seen = |at: Option<Instant>| {
                at.map_or(Seen::Not, |at| {
                    Seen::At(at.saturating_duration_since(stages.started).as_millis())
                })
            };
            [
                seen(stages.spawned),
                seen(stages.opening),
                seen(stages.closed),
                stages
                    .open_to_close
                    .map_or(Seen::Not, |taken| Seen::At(taken.as_millis())),
                seen(stages.collected),
                seen(stages.checked),
                seen(stages.given_up.map(|(at, _)| at)),
            ]
        });
        Observed {
            scenario,
            ended,
            stages,
            readers_alive: common::report::snapshot_readers_alive(),
        }
    }

    /// The record as one line, for the log.
    fn said(&self) -> String {
        let stages = self
            .stages
            .iter()
            .zip(STAGES)
            .map(|(seen, named)| match seen {
                Seen::At(ms) => format!("{named} (+{ms} ms)"),
                _ => format!("{named} (not observed)"),
            })
            .collect::<Vec<_>>()
            .join("; ");
        format!(
            "{}: {}; {}; {} reader thread(s) still running",
            self.scenario, self.ended, stages, self.readers_alive
        )
    }

    /// Whether the record is what its scenario settles: how it ended, each
    /// stage observed or known not to be, and no reader thread left. What
    /// is not names the scenario, the stage and what was observed of it.
    fn judged(&self, ended: &'static str, stages: [Seen; 7], wrong: &mut Vec<String>) {
        if self.ended != ended {
            wrong.push(format!(
                "{}: ended as {}, not {ended}",
                self.scenario, self.ended
            ));
        }
        for ((seen, expected), named) in self.stages.iter().zip(stages).zip(STAGES) {
            // Whether the stage was observed must be what the scenario
            // settles; the offset is the record's to print.
            let observed = |seen: Seen| matches!(seen, Seen::At(_));
            if observed(*seen) != observed(expected) {
                wrong.push(format!(
                    "{}: {named}: {}, not {}",
                    self.scenario,
                    match seen {
                        Seen::At(ms) => format!("at +{ms} ms"),
                        Seen::Not => "not observed".to_string(),
                    },
                    if observed(expected) {
                        "observed".to_string()
                    } else {
                        "not observed".to_string()
                    }
                ));
            }
        }
        if self.readers_alive != 0 {
            wrong.push(format!(
                "{}: {} reader thread(s) still running",
                self.scenario, self.readers_alive
            ));
        }
    }
}

/// Take a scenario's record — printed, so that it stays in the log — and
/// keep it with the others.
fn observe(
    records: &mut Vec<Observed>,
    scenario: &'static str,
    outcome: &Result<common::report::TimedSnapshot, common::report::SnapshotFailure>,
) {
    let record = Observed::of(scenario, outcome);
    eprintln!("t03 snapshot: {}", record.said());
    records.push(record);
}

/// Plan of 2026-11-30 (after review 23), the snapshot executor: the
/// deadline is looked at before every start and when a start fails. A
/// first interpreter that does not start, with no budget left by the time
/// it fails, ends the read as late: the second one is not started. With
/// budget left the next one is tried — by the snapshot and by the fixture
/// that runs Python. The real executor, a real program that leaves a mark
/// when it starts, and a clock this test holds for the first case.
#[test]
fn a_snapshot_starts_no_interpreter_once_its_deadline_has_passed() {
    use common::report::{
        hold_clock, hold_interpreters, registry_snapshot_about_until, run_python, SnapshotFailure,
    };
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;
    let dir = tempfile::tempdir().expect("a temporary directory");
    let none = dir.path().join("none.db");
    let marker = dir.path().join("none.db.started");
    let missing: Vec<std::ffi::OsString> = vec!["ak-no-such-interpreter-7f3a".into()];
    // The second interpreter: `AK_T03_PYTHON` when the gates set it, else
    // the first name a snapshot tries on this platform, so that an ordinary
    // run proves this name runs the stand-in. The stand-in leaves a mark
    // next to the database it is handed and says a good success object.
    let python: std::ffi::OsString = std::env::var_os("AK_T03_PYTHON").unwrap_or_else(|| {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    });
    let second = vec![python];
    let script = stand_in_script(
        dir.path(),
        "import sys\nopen(sys.argv[1] + '.started', 'w').close()\n\
         sys.stdout.buffer.write(b'{\"ok\":true}')\n",
    );
    let _script = common::report::hold_snapshot_script(script);
    let mut wrong: Vec<String> = Vec::new();
    // Each scenario leaves a record of what it observed (round 26, review
    // 24's R2-05): the five scenarios of the plan of 2026-11-30, section F,
    // are this one — both of its halves — and the four of the test below.
    let mut records: Vec<Observed> = Vec::new();
    // No budget left when the first start fails.
    {
        let base = Instant::now();
        let reads = Arc::new(AtomicI64::new(0));
        let count = Arc::clone(&reads);
        let _held = hold_clock(move || {
            // The first two readings are ten seconds before the deadline;
            // the rest ten after it.
            let read = count.fetch_add(1, Ordering::SeqCst);
            base + if read < 2 {
                Duration::ZERO
            } else {
                Duration::from_secs(20)
            }
        });
        let _interpreters = hold_interpreters(vec![missing.clone(), second.clone()]);
        let outcome = registry_snapshot_about_until(&none, &[], base + Duration::from_secs(10));
        observe(
            &mut records,
            "the first candidate does not start, with no budget left",
            &outcome,
        );
        match outcome {
            Err(SnapshotFailure::TimedOut { cleanup, stages }) => {
                if !cleanup.is_zero() {
                    wrong.push("late: something had to be cleaned up".to_string());
                }
                if stages.spawned.is_some() {
                    wrong.push("late: an interpreter was started".to_string());
                }
            }
            _ => wrong.push("no budget left: the read is not late".to_string()),
        }
        if marker.exists() {
            wrong.push("the second interpreter was started after the deadline".to_string());
        }
    }
    // Budget left: the next one is tried, and what it says is taken.
    {
        let _interpreters = hold_interpreters(vec![missing.clone(), second.clone()]);
        let outcome =
            registry_snapshot_about_until(&none, &[], Instant::now() + Duration::from_secs(30));
        observe(
            &mut records,
            "the first candidate does not start, with budget left",
            &outcome,
        );
        if !marker.exists() {
            wrong.push("with budget left the second interpreter is not started".to_string());
        }
        if let Err(failure) = &outcome {
            wrong.push(format!(
                "with budget left the read is not taken: {}",
                failure.report()
            ));
        }
    }
    // The fixture that runs Python tries the next one too.
    {
        let _interpreters = hold_interpreters(vec![missing, second]);
        match run_python(&["-c", "print('made')"]) {
            Ok(status) if status.success() => {}
            _ => wrong.push("the fixture does not try the second interpreter".to_string()),
        }
    }
    // The two halves, each with the stages that apply to it: nothing was
    // started when there was no budget; the stand-in writes no markers, and
    // the deadline was never noticed when there was budget left.
    let names: Vec<&str> = records.iter().map(|record| record.scenario).collect();
    if names
        != [
            "the first candidate does not start, with no budget left",
            "the first candidate does not start, with budget left",
        ]
    {
        wrong.push(format!("the scenarios that left a record: {names:?}"));
    }
    if let Some(record) = records.first() {
        record.judged(
            "late",
            [
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::At(0),
            ],
            &mut wrong,
        );
    }
    if let Some(record) = records.get(1) {
        record.judged(
            "taken",
            [
                Seen::At(0),
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::At(0),
                Seen::At(0),
                Seen::Not,
            ],
            &mut wrong,
        );
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Plan of 2026-11-30 (after review 23), the snapshot executor: a read is
/// a success only for exit 0, valid UTF-8, one JSON object written
/// strictly and nothing else, and exactly one `ok` at the top level that
/// is `true`. `ok:false` in time is the database being unavailable. No
/// `ok`, one that is not a boolean or is there twice, a literal that is
/// none, a bad escape, a number by no grammar, a raw control character, a
/// trailing comma or something behind the object: none of them is a
/// success. A real interpreter runs a stand-in for each case. A failure
/// names the case and what was made of it.
#[test]
fn a_snapshot_is_a_success_only_for_one_strict_object_saying_ok_true() {
    use common::report::{hold_snapshot_script, registry_snapshot_about_until, SnapshotFailure};
    // What the stand-in writes, as a Python bytes literal; then `taken`,
    // `unavailable` or `invalid`.
    let cases: [(&str, &str); 16] = [
        (r#"b'{"ok":true}'"#, "taken"),
        (
            r#"b' {"ok": true, "n": [1, -2.5e3, null, false], "s": "a\\"b\\u0041\\n"} '"#,
            "taken",
        ),
        (r#"b' {"ok": true, "s": "a"b"} '"#, "invalid"),
        (
            r#"b'{"ok":false,"error":"the database could not be read"}'"#,
            "unavailable",
        ),
        (r#"b'{"n":1}'"#, "invalid"),
        (r#"b'{"ok":1}'"#, "invalid"),
        (r#"b'{"ok":"true"}'"#, "invalid"),
        (r#"b'{"ok":true,"ok":false}'"#, "invalid"),
        (r#"b'{"ok":tru}'"#, "invalid"),
        (r#"b'{"ok":ZQMARKER}'"#, "invalid"),
        (r#"b'{"ok":"\\q"}'"#, "invalid"),
        (r#"b'{"ok":true} trailing'"#, "invalid"),
        (r#"b'{"ok":true,}'"#, "invalid"),
        (r#"b'{"ok":01}'"#, "invalid"),
        (r#"b'[{"ok":true}]'"#, "invalid"),
        (r#"b'\xff\xfe{"ok":true}'"#, "invalid"),
    ];
    let dir = tempfile::tempdir().expect("a temporary directory");
    let none = dir.path().join("none.db");
    let mut wrong: Vec<String> = Vec::new();
    for (index, (said, expected)) in cases.iter().enumerate() {
        let script = stand_in_script(
            dir.path(),
            &format!("import sys\nsys.stdout.buffer.write({said})\n"),
        );
        let _held = hold_snapshot_script(script);
        let outcome = registry_snapshot_about_until(
            &none,
            &[],
            Instant::now() + std::time::Duration::from_secs(30),
        );
        let made_of = match &outcome {
            Ok(_) => "taken",
            Err(SnapshotFailure::Unavailable(_, _)) => "unavailable",
            Err(_) => "invalid",
        };
        if made_of != *expected {
            wrong.push(format!("case {index}: {made_of}, not {expected}"));
        }
        if let Err(SnapshotFailure::Unavailable(text, _)) = &outcome {
            if !text.contains("\"ok\"") {
                wrong.push(format!("case {index}: the unavailable output is not kept"));
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Round 26 (review 24's R2-03 and R2-04), the snapshot executor: the
/// deadline is absolute for everything an interpreter that is over said.
/// Five ways a read can end — a success object, `ok:false`, output that is
/// not UTF-8, output that is not one strict object, an exit that is not
/// success over a good success object — each with the parent's clock put
/// one nanosecond before the deadline, at it and one nanosecond after it,
/// by the hook that runs once the interpreter's exit is confirmed and
/// before its pipes are read in. Inside the window each is exactly what it
/// is — the `Ok` text, the `Unavailable` output, the `InvalidOutput` reason
/// or the `Exited` status; from the deadline on every one is late:
/// `TimedOut`, with nothing to clean up — the interpreter was reaped
/// already — and the stages it did reach kept; and no reader thread is
/// left. Only JSON's four whitespace characters are taken around the
/// object: a no-break space before or behind it, a vertical tab or a form
/// feed behind it, is no success. An interpreter that is still running when
/// the deadline passes is really taken back: by the time the call returns
/// nothing of it holds what it took, and the time that took is the one
/// reported. The real executor and the real interpreter; the stands-in are
/// scripts of the test's own. A failure names the case and what was made
/// of it.
#[test]
fn a_snapshot_that_is_over_by_its_deadline_is_late_whatever_it_said() {
    use common::report::{
        hold_clock, hold_snapshot_script, on_before_snapshot_collect,
        registry_snapshot_about_until, run_python, snapshot_readers_alive, SnapshotFailure,
        TimedSnapshot,
    };
    type Outcome = Result<TimedSnapshot, SnapshotFailure>;
    let dir = tempfile::tempdir().expect("a temporary directory");
    let none = dir.path().join("none.db");
    let budget = std::time::Duration::from_secs(10);
    let mut wrong: Vec<String> = Vec::new();

    // How a read ended, for the checks: `taken`, `unavailable`, the
    // `InvalidOutput` reason, the exit's code, or `late`.
    let made_of = |outcome: &Outcome| match outcome {
        Ok(_) => "taken",
        Err(SnapshotFailure::Unavailable(_, _)) => "unavailable",
        Err(SnapshotFailure::InvalidOutput(why, _)) => match why.as_str() {
            "not UTF-8" => "not UTF-8",
            "not one JSON object, written strictly" => "not one strict object",
            _ => "another invalid output",
        },
        Err(SnapshotFailure::Exited { status, .. }) => match status.code() {
            Some(3) => "exit code 3",
            _ => "another exit",
        },
        Err(SnapshotFailure::TimedOut { .. }) => "late",
        Err(_) => "something else",
    };
    // (what the stand-in writes and how it ends, what the window makes of it)
    let ends: [(&str, &str, &str); 5] = [
        (
            "a success object",
            "sys.stdout.buffer.write(b'{\"ok\":true}')",
            "taken",
        ),
        (
            "ok is false",
            "sys.stdout.buffer.write(b'{\"ok\":false,\"error_kind\":\"missing\"}')",
            "unavailable",
        ),
        (
            "output that is not UTF-8",
            "sys.stdout.buffer.write(b'\\xff\\xfe{\"ok\":true}')",
            "not UTF-8",
        ),
        (
            "output that is not one strict object",
            "sys.stdout.buffer.write(b'{\"ok\":tru}')",
            "not one strict object",
        ),
        (
            "an exit that is not success over a success object",
            "sys.stdout.buffer.write(b'{\"ok\":true}')\nsys.exit(3)",
            "exit code 3",
        ),
    ];
    for (named, body, in_time) in ends {
        let script = stand_in_script(dir.path(), &format!("import sys\n{body}\n"));
        let _held = hold_snapshot_script(script);
        for (at, offset, late) in [
            ("one nanosecond before it", -1i64, false),
            ("at it", 0, true),
            ("one nanosecond after it", 1, true),
        ] {
            let base = Instant::now();
            let nanos = Arc::new(std::sync::atomic::AtomicI64::new(0));
            let read = Arc::clone(&nanos);
            let _clock = hold_clock(move || {
                base + std::time::Duration::from_nanos(
                    read.load(std::sync::atomic::Ordering::SeqCst).max(0) as u64,
                )
            });
            // The interpreter's exit is confirmed: from here the parent's
            // clock stands where the case says.
            let set = Arc::clone(&nanos);
            let _hook = on_before_snapshot_collect(move || {
                set.store(
                    (budget.as_nanos() as i64) + offset,
                    std::sync::atomic::Ordering::SeqCst,
                );
            });
            let outcome = registry_snapshot_about_until(&none, &[], base + budget);
            let made = made_of(&outcome);
            let expected = if late { "late" } else { in_time };
            if made != expected {
                wrong.push(format!("{named}, the clock {at}: {made}, not {expected}"));
            }
            if late {
                if let Err(SnapshotFailure::TimedOut { cleanup, stages }) = &outcome {
                    if !cleanup.is_zero() {
                        wrong.push(format!(
                            "{named}, the clock {at}: an interpreter that was over had to be cleaned up"
                        ));
                    }
                    if stages.collected.is_none() || stages.checked.is_none() {
                        wrong.push(format!(
                            "{named}, the clock {at}: the stages it did reach are not kept"
                        ));
                    }
                    if !matches!(
                        stages.given_up,
                        Some((_, taken_back)) if taken_back.is_zero()
                    ) {
                        wrong.push(format!(
                            "{named}, the clock {at}: the stage record says something was taken back"
                        ));
                    }
                }
            }
            // Inside the window, exactly what a verdict reads.
            match (&outcome, in_time) {
                (Ok(timed), "taken") => {
                    if timed.text != "{\"ok\":true}" {
                        wrong.push(format!("{named}, the clock {at}: not the object itself"));
                    }
                }
                (Err(SnapshotFailure::Unavailable(text, _)), "unavailable")
                    if !text.contains(r#""ok":false"#) =>
                {
                    wrong.push(format!(
                        "{named}, the clock {at}: the output is not kept whole inside the failure"
                    ));
                }
                _ => {}
            }
            if snapshot_readers_alive() != 0 {
                wrong.push(format!(
                    "{named}, the clock {at}: a reader thread is still running"
                ));
            }
        }
    }

    // Only JSON's whitespace around the object: space, tab, CR and LF.
    let spaces: [(&str, &str, bool); 8] = [
        ("a space on either side", "b' {\"ok\":true} '", true),
        (
            "a tab and a CR before, a LF behind",
            "b'\\t\\r{\"ok\":true}\\n'",
            true,
        ),
        (
            "all four on either side",
            "b' \\t\\r\\n{\"ok\":true}\\r\\n\\t '",
            true,
        ),
        (
            "a no-break space before",
            "b'\\xc2\\xa0{\"ok\":true}'",
            false,
        ),
        (
            "a no-break space behind",
            "b'{\"ok\":true}\\xc2\\xa0'",
            false,
        ),
        (
            "a no-break space on either side",
            "b'\\xc2\\xa0{\"ok\":true}\\xc2\\xa0'",
            false,
        ),
        ("a vertical tab behind", "b'{\"ok\":true}\\x0b'", false),
        ("a form feed behind", "b'{\"ok\":true}\\x0c'", false),
    ];
    for (named, said, taken) in spaces {
        let script = stand_in_script(
            dir.path(),
            &format!("import sys\nsys.stdout.buffer.write({said})\n"),
        );
        let _held = hold_snapshot_script(script);
        let outcome = registry_snapshot_about_until(
            &none,
            &[],
            Instant::now() + std::time::Duration::from_secs(30),
        );
        let made = made_of(&outcome);
        if taken {
            if made != "taken" {
                wrong.push(format!("{named}: {made}, not taken"));
            }
        } else if made == "taken" {
            wrong.push(format!("{named}: taken"));
        }
        if snapshot_readers_alive() != 0 {
            wrong.push(format!("{named}: a reader thread is still running"));
        }
    }

    // An interpreter that is still running when the deadline passes: it
    // holds a lock of its own and never ends. Taken back before the call
    // returns — the lock is free again when it does — and the time that
    // took is reported, once as the cleanup and once in the stage record.
    const LOCK: &str = "still-running.lock";
    let script = stand_in_script(
        dir.path(),
        &format!(
            "import os, sqlite3, sys, time\n\
             c = sqlite3.connect(os.path.join(os.path.dirname(__file__), '{LOCK}'), timeout=0, \
             isolation_level=None)\n\
             c.execute('BEGIN EXCLUSIVE')\n\
             sys.stderr.buffer.write(b'AK_SNAPSHOT_STAGE=opening\\n')\nsys.stderr.flush()\n\
             time.sleep(60)\n"
        ),
    );
    let lock = dir.path().join(LOCK);
    let outcome = {
        let _held = hold_snapshot_script(script);
        registry_snapshot_about_until(
            &none,
            &[],
            Instant::now() + std::time::Duration::from_millis(600),
        )
    };
    match &outcome {
        Err(SnapshotFailure::TimedOut { cleanup, stages }) => {
            if cleanup.is_zero() {
                wrong.push("still running: taking the interpreter back took no time".to_string());
            }
            if !matches!(
                stages.given_up,
                Some((_, taken_back)) if !taken_back.is_zero() && taken_back <= *cleanup
            ) {
                wrong.push(
                    "still running: the stage record does not carry the time it took".to_string(),
                );
            }
            if stages.spawned.is_none() || stages.opening.is_none() {
                wrong.push("still running: what was timed before is not kept".to_string());
            }
            if stages.collected.is_some() || stages.checked.is_some() {
                wrong.push(
                    "still running: the pipes were collected or the output checked".to_string(),
                );
            }
        }
        _ => wrong.push(format!("still running: {}", made_of(&outcome))),
    }
    if snapshot_readers_alive() != 0 {
        wrong.push("still running: a reader thread is still running".to_string());
    }
    // The lock is free: the probe takes it without waiting.
    const PROBE: &str = "import sqlite3, sys\nc = sqlite3.connect(sys.argv[1], timeout=0, \
                         isolation_level=None)\nc.execute('BEGIN EXCLUSIVE')\nc.close()\n";
    match run_python(&["-c", PROBE, &lock.to_string_lossy()]) {
        Ok(status) if status.success() => {}
        Ok(status) => wrong.push(format!(
            "still running: the interpreter still held its lock after the call returned ({status})"
        )),
        Err(error) => wrong.push(format!("the probe's interpreter did not start: {error}")),
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Plan of 2026-11-30 (after review 23), the snapshot executor: a read
/// that is not done by its deadline is late however far it got — started
/// and never near the database; a connection really opened and never
/// closed (the test's own write lock on the database fails while the
/// stand-in holds one); done, and read in by the parent only after the
/// deadline, although what it wrote is a good success object. A read that
/// is done in time is taken. Every reader thread has ended after each.
/// The real executor, the real interpreter, real pipes; the stands-in are
/// scripts of the test's own.
#[test]
fn a_snapshot_that_is_not_done_by_its_deadline_is_late_however_far_it_got() {
    use common::report::{
        hold_snapshot_script, on_before_snapshot_collect, registry_snapshot_about_until,
        run_python, snapshot_readers_alive, SnapshotFailure, TimedSnapshot,
    };
    type Outcome = Result<TimedSnapshot, SnapshotFailure>;
    let dir = tempfile::tempdir().expect("a temporary directory");
    let db = make_registry_db(dir.path(), "a5a5a5a5", "aborted");
    let mut wrong: Vec<String> = Vec::new();
    // Each scenario leaves a record of what it observed (round 26, review
    // 24's R2-05): these four, and the first candidate's two in the test
    // above are the five scenarios of the plan of 2026-11-30, section F.
    let mut records: Vec<Observed> = Vec::new();
    let late_stages = |outcome: &Outcome| match outcome {
        Err(SnapshotFailure::TimedOut { stages, .. }) => Some((**stages).clone()),
        _ => None,
    };
    let readers_alive = |what: &str| -> Option<String> {
        let alive = snapshot_readers_alive();
        (alive != 0).then(|| format!("{what}: {alive} reader thread(s) still running"))
    };

    // Started, and never near the database.
    let script = stand_in_script(dir.path(), "import time\ntime.sleep(60)\n");
    let outcome = {
        let _held = hold_snapshot_script(script);
        registry_snapshot_about_until(
            &db,
            &[],
            Instant::now() + std::time::Duration::from_millis(400),
        )
    };
    match late_stages(&outcome) {
        Some(stages) => {
            if stages.spawned.is_none() {
                wrong.push("never near the database: the start was not seen".to_string());
            }
            if stages.opening.is_some() || stages.closed.is_some() || stages.collected.is_some() {
                wrong.push("never near the database: a later stage was observed".to_string());
            }
        }
        None => wrong.push("never near the database: the read is not late".to_string()),
    }
    if let Some(found) = readers_alive("never near the database") {
        wrong.push(found);
    }
    observe(
        &mut records,
        "started, and never near the database",
        &outcome,
    );

    // A connection really opened, and never closed.
    // The stand-in takes the write lock before it says `opening`, and
    // leaves a ready mark in the test's directory once that is out. The
    // handshake thread may start first, but it probes the database only
    // once the mark is there, so the two never race for the lock. The mark
    // only orders them: that the lock is held is what the probe's own
    // `BEGIN EXCLUSIVE` says.
    const READY: &str = "lock-held.ready";
    // The probe's exit code when its `BEGIN EXCLUSIVE` met the lock. A
    // probe that ended any other way is reported as it ended, and is not
    // taken for a lock.
    const LOCKED: i32 = 76;
    let script = stand_in_script(
        dir.path(),
        &format!(
            "import os, sqlite3, sys, time\n\
             c = sqlite3.connect(sys.argv[1], timeout=2.0)\n\
             c.execute('BEGIN EXCLUSIVE')\n\
             sys.stderr.buffer.write(b'AK_SNAPSHOT_STAGE=opening\\n')\nsys.stderr.flush()\n\
             open(os.path.join(os.path.dirname(__file__), '{READY}'), 'w').close()\n\
             time.sleep(60)\n"
        ),
    );
    // The handshake: the test's own write lock on the database fails for
    // as long as the stand-in holds its connection. The thread looks for
    // the ready mark every fifty milliseconds, for five seconds.
    let handshake_db = db.to_string_lossy().to_string();
    let ready = dir.path().join(READY);
    let handshake = std::thread::spawn(move || -> Result<bool, String> {
        // The probe: a real `BEGIN EXCLUSIVE` that does not wait. The
        // statement's SQLITE_BUSY is `LOCKED` — by the code the interpreter
        // reports, cut to its primary code, or by its message where the
        // interpreter reports none; anything else is left to raise.
        let probe = format!(
            "import sqlite3, sys\n\
             c = sqlite3.connect(sys.argv[1], timeout=0)\n\
             try:\n    c.execute('BEGIN EXCLUSIVE')\n\
             except sqlite3.OperationalError as error:\n    \
             code = getattr(error, 'sqlite_errorcode', None) or (5 if str(error) == \
             'database is locked' else 0)\n    \
             if (code & 255) != 5: raise\n    \
             sys.exit({LOCKED})\n"
        );
        let by = Instant::now() + std::time::Duration::from_secs(5);
        while Instant::now() < by {
            if !ready.exists() {
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
            match run_python(&["-c", &probe, &handshake_db]) {
                Ok(status) if status.code() == Some(LOCKED) => return Ok(true),
                // The probe's own `BEGIN EXCLUSIVE` went through: no lock
                // at that moment.
                Ok(status) if status.success() => {}
                Ok(status) => {
                    return Err(format!("the probe ended with {status}, not on the lock"))
                }
                Err(error) => {
                    return Err(format!("the probe's interpreter did not start: {error}"))
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Ok(false)
    });
    let outcome = {
        let _held = hold_snapshot_script(script);
        registry_snapshot_about_until(&db, &[], Instant::now() + std::time::Duration::from_secs(3))
    };
    match late_stages(&outcome) {
        Some(stages) => {
            if stages.opening.is_none() {
                wrong.push("opened, never closed: the opening was not observed".to_string());
            }
            if stages.closed.is_some() || stages.open_to_close.is_some() {
                wrong.push("opened, never closed: a closing was made up".to_string());
            }
        }
        None => wrong.push("opened, never closed: the read is not late".to_string()),
    }
    if let Some(found) = readers_alive("opened, never closed") {
        wrong.push(found);
    }
    observe(
        &mut records,
        "a connection really opened, and never closed",
        &outcome,
    );
    match handshake.join() {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            wrong.push("opened, never closed: the handshake did not see the lock".to_string())
        }
        Ok(Err(found)) => wrong.push(format!("opened, never closed: {found}")),
        Err(_) => wrong.push("opened, never closed: the handshake panicked".to_string()),
    }

    // Done, and read in only after the deadline.
    let script = stand_in_script(
        dir.path(),
        "import sys\nsys.stdout.buffer.write(b'{\"ok\":true,\"pairing_transactions\":{\"present\":false}}')\n",
    );
    let outcome = {
        let _held = hold_snapshot_script(script);
        let _hook = on_before_snapshot_collect(|| {
            std::thread::sleep(std::time::Duration::from_millis(700));
        });
        registry_snapshot_about_until(
            &db,
            &[],
            Instant::now() + std::time::Duration::from_millis(300),
        )
    };
    match &outcome {
        Err(SnapshotFailure::TimedOut { cleanup, stages }) => {
            if !cleanup.is_zero() {
                wrong.push("collected late: something had to be cleaned up".to_string());
            }
            if stages.spawned.is_none() || stages.collected.is_none() || stages.checked.is_none() {
                wrong.push("collected late: the stages it did reach are not kept".to_string());
            }
        }
        _ => wrong.push("collected late: a good success object read in late is taken".to_string()),
    }
    if let Some(found) = readers_alive("collected late") {
        wrong.push(found);
    }
    observe(
        &mut records,
        "done, and read in only after the deadline",
        &outcome,
    );

    // Done in time: taken, with every stage observed — and the lookups by
    // structure (round 26, review 24's R2-05). The pairing `a5a5a5a5` is in
    // the database; an independent prefix that names nothing is asked for
    // in the same read. The transactions table is there; each alias is in
    // the output once; the one hits a single row, the other says `matches`
    // 0 with a JSON `null` row.
    let outcome = registry_snapshot_about_until(
        &db,
        &[
            ("pairing-attempt-1", [0xa5; 4]),
            ("pairing-attempt-2", [0x5a; 4]),
        ],
        Instant::now() + std::time::Duration::from_secs(30),
    );
    {
        let mut lookups = |why: String| wrong.push(format!("in time, the lookups: {why}"));
        if let Ok(timed) = &outcome {
            // `ok` by structure, not as a word somewhere in the output.
            let members = common::report::json_members(&timed.text);
            let member = |name: &str| {
                members
                    .as_ref()
                    .and_then(|members| {
                        members
                            .iter()
                            .find(|(key, _)| key == name)
                            .map(|(_, value)| value.as_str())
                    })
                    .map(str::to_string)
            };
            if member("ok").as_deref() != Some("true") {
                lookups("`ok` is not true, or the output is not one object".to_string());
            }
            match member("pairing_transactions")
                .as_deref()
                .and_then(common::report::json_members)
            {
                Some(transactions)
                    if transactions
                        .iter()
                        .any(|(key, value)| key == "present" && value == "false") =>
                {
                    lookups("the transactions table is not there to look in".to_string());
                }
                None => lookups("the snapshot says nothing of the transactions table".to_string()),
                Some(_) => {}
            }
            let found = member("about")
                .as_deref()
                .and_then(common::report::json_elements);
            let found = match found {
                Some(found) if !found.is_empty() => found,
                Some(_) => {
                    lookups("the snapshot has no lookups".to_string());
                    Vec::new()
                }
                None => {
                    lookups("the snapshot has no lookups".to_string());
                    Vec::new()
                }
            };
            if found.len() != 2 {
                lookups(format!("{} lookup(s), not one per alias", found.len()));
            }
            for (alias, matches, row) in [
                ("pairing-attempt-1", "1", "a row"),
                ("pairing-attempt-2", "0", "null"),
            ] {
                let wanted = format!("\"{alias}\"");
                let mine: Vec<&String> = found
                    .iter()
                    .filter(|raw| {
                        common::report::json_members(raw).is_some_and(|fields| {
                            fields
                                .iter()
                                .any(|(key, value)| key == "alias" && *value == wanted)
                        })
                    })
                    .collect();
                let [lookup] = mine.as_slice() else {
                    lookups(format!(
                        "the alias {alias} is in the output {} time(s), not once",
                        mine.len()
                    ));
                    continue;
                };
                let fields = common::report::json_members(lookup).expect("a lookup is an object");
                let field = |name: &str| {
                    fields
                        .iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.as_str())
                };
                if field("matches") != Some(matches) {
                    lookups(format!(
                        "the lookup {alias} says `matches` {:?}, not {matches}",
                        field("matches")
                    ));
                }
                let said = field("row");
                let is = match row {
                    "null" => said == Some("null"),
                    // A row: an object, with the transaction's state.
                    _ => said
                        .and_then(common::report::json_members)
                        .is_some_and(|row| {
                            row.iter()
                                .any(|(key, value)| key == "state" && value == "\"aborted\"")
                        }),
                };
                if !is {
                    lookups(format!(
                        "the lookup {alias} says `row` {}, not {row}",
                        said.map_or("nothing".to_string(), |said| {
                            if said == "null" {
                                "null".to_string()
                            } else {
                                "something else".to_string()
                            }
                        })
                    ));
                }
            }
        } else if let Err(failure) = &outcome {
            lookups(format!("the read is not taken: {}", failure.report()));
        }
    }
    if let Some(found) = readers_alive("in time") {
        wrong.push(found);
    }
    observe(&mut records, "done in time", &outcome);
    // The four, each with the stages that apply to it.
    let expected: [(&str, &'static str, [Seen; 7]); 4] = [
        (
            "started, and never near the database",
            "late",
            [
                Seen::At(0),
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::At(0),
            ],
        ),
        (
            "a connection really opened, and never closed",
            "late",
            [
                Seen::At(0),
                Seen::At(0),
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::At(0),
            ],
        ),
        (
            "done, and read in only after the deadline",
            "late",
            [
                Seen::At(0),
                Seen::Not,
                Seen::Not,
                Seen::Not,
                Seen::At(0),
                Seen::At(0),
                Seen::At(0),
            ],
        ),
        (
            "done in time",
            "taken",
            [
                Seen::At(0),
                Seen::At(0),
                Seen::At(0),
                Seen::At(0),
                Seen::At(0),
                Seen::At(0),
                Seen::Not,
            ],
        ),
    ];
    let names: Vec<&str> = records.iter().map(|record| record.scenario).collect();
    if names
        != expected
            .iter()
            .map(|(name, _, _)| *name)
            .collect::<Vec<_>>()
    {
        wrong.push(format!("the scenarios that left a record: {names:?}"));
    }
    for (record, (name, ended, stages)) in records.iter().zip(&expected) {
        if record.scenario == *name {
            record.judged(ended, *stages, &mut wrong);
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// An exit status as a real child produced it, for synthetic logs.
fn exit_status(code: i32) -> std::process::ExitStatus {
    let mut command = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" });
    if cfg!(windows) {
        command.args(["/C", "exit", &code.to_string()]);
    } else {
        command.args(["-c", &format!("exit {code}")]);
    }
    command
        .status()
        .expect("run a child that exits with the code")
}

/// Plan of 2026-11-28 (after review 21), section B: the same ending
/// decides the same way, whichever thread reports first.
#[test]
fn ending_with_error_does_not_depend_on_which_thread_reports_first() {
    const ERROR: &str = "Error: something failed";
    // The exit status 0 first, then the error line and the pipes' end.
    let a = LineLog::synthetic("p", &[], &[], false, Watched::Exited(exit_status(0)));
    assert!(!a.ended_with_error());
    a.state.lock().unwrap().end = Some((since_origin_ms(), None));
    a.stderr
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .lines
        .push(TimedLine::now(ERROR.to_string()));
    // One pipe still open while the status says 0: not enough.
    assert!(!a.ended_with_error());
    a.stderr.as_ref().unwrap().lock().unwrap().end = Some((since_origin_ms(), None));
    assert!(a.ended_with_error());
    // The error line and both pipes' end first, then the exit status 0.
    let b = LineLog::synthetic("p", &[], &[ERROR.to_string()], true, Watched::Running);
    assert!(b.ended_with_error());
    *b.exit.as_ref().unwrap().lock().unwrap() = Watched::Exited(exit_status(0));
    assert!(b.ended_with_error());
    // An unsuccessful exit needs no error line.
    let c = LineLog::synthetic("p", &[], &[], false, Watched::Exited(exit_status(3)));
    assert!(c.ended_with_error());
    // A clean exit is not an error.
    let d = LineLog::synthetic(
        "p",
        &["all good".to_string()],
        &[],
        true,
        Watched::Exited(exit_status(0)),
    );
    assert!(!d.ended_with_error());
    // An error line with one pipe still open, while the process runs, is
    // not enough.
    let e = LineLog::synthetic("p", &[], &[ERROR.to_string()], false, Watched::Running);
    assert!(!e.ended_with_error());
    // An unknown end goes by the pipes and the error line alone.
    let f = LineLog::synthetic(
        "p",
        &[],
        &[ERROR.to_string()],
        true,
        Watched::Unwatched("x".to_string()),
    );
    assert!(f.ended_with_error());
    let g = LineLog::synthetic("p", &[], &[], true, Watched::Unwatched("x".to_string()));
    assert!(!g.ended_with_error());
}

/// Plan of 2026-11-28, section B: a wait on one stream reports every
/// process once — both pipes, one exit status — and a line read after the
/// deadline explains the failure without ending it.
#[test]
fn a_wait_on_one_stream_reports_each_process_once() {
    let receiver = LineLog::synthetic(
        "receiver",
        &["the same needle on stdout".to_string()],
        &[],
        false,
        Watched::Running,
    );
    let sender = LineLog::synthetic("sender", &[], &[], false, Watched::Running);
    let registry = LineLog::synthetic("registry", &[], &[], false, Watched::Running);
    let others = [
        ("sender", &sender),
        ("registry", &registry),
        // The same process a second time, and its bare stderr log: neither
        // gets a second heading.
        ("receiver", &receiver),
        (
            "receiver again",
            &LineLog {
                state: Arc::clone(receiver.stderr.as_ref().unwrap()),
                stderr: None,
                name: None,
                exit: None,
            },
        ),
    ];
    let text = panic_text(|| {
        receiver.wait_for_stream(
            Stream::Stderr,
            "the same needle",
            std::time::Duration::from_millis(40),
            &others,
        );
    });
    for heading in ["--- receiver (", "--- sender (", "--- registry ("] {
        assert_eq!(text.matches(heading).count(), 1, "{heading} in:\n{text}");
    }
    assert_eq!(text.matches("exit status:").count(), 3, "{text}");
    assert!(text.contains("out: the same needle on stdout"), "{text}");
    assert!(!text.contains("err: the same needle"), "{text}");

    // Read after the deadline: shown in the report, not returned.
    let late = LineLog::synthetic(
        "p",
        &["came late".to_string()],
        &[],
        false,
        Watched::Running,
    );
    // Read a minute from now, in the report's milliseconds too.
    {
        let mut state = late.state.lock().unwrap();
        state.lines[0].at = std::time::Instant::now() + std::time::Duration::from_secs(60);
        state.lines[0].at_ms = since_origin_ms() + 60_000;
    }
    let text = panic_text(|| {
        late.wait_for_stream(
            Stream::Stdout,
            "came late",
            std::time::Duration::from_millis(40),
            &[],
        );
    });
    assert!(
        text.contains("no line of the stdout containing \"came late\""),
        "{text}"
    );
    assert!(text.contains("came late"), "{text}");
}

/// Plan of 2026-11-28, section B: a report waits for the last lines of a
/// process that already exited, and everything it says reads that one
/// copy. A line that arrives after the copy was taken is in nothing.
#[test]
fn a_report_reads_the_last_lines_of_an_exited_process_once() {
    const END_LINE: &str = "[pair-diag] receiver punch loop ended: 2 candidate(s), 2 considered, \
         selected [41@2/3]; 6 packet(s) sent (0 low-TTL), 3 tick(s), stopped early: false, \
         start delayed: false";
    let receiver = LineLog::synthetic(
        "receiver",
        &["[task] punching".to_string()],
        &[],
        false,
        Watched::Exited(exit_status(1)),
    );
    receiver.state.lock().unwrap().end = Some((since_origin_ms(), None));
    let stderr = Arc::clone(receiver.stderr.as_ref().unwrap());
    // The last line is still in the pipe: it arrives 150 ms after the exit
    // was seen, and with it the pipe's end.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        let mut state = stderr.lock().unwrap();
        state.lines.push(TimedLine::now(END_LINE.to_string()));
        state.end = Some((since_origin_ms(), None));
    });
    let sender = LineLog::synthetic("sender", &[], &[], true, Watched::Exited(exit_status(1)));
    let chain = [("receiver", &receiver), ("sender", &sender)];
    let watch = PunchWatch::default();
    let text = panic_text(|| {
        assert_punch_arrived(
            &PunchWatched {
                end: WatchEnd::Deadline,
                exit: None,
                deadline_ms: 30_300,
            },
            &watch,
            53421,
            300,
            30_300,
            41,
            "receiver",
            &chain,
        )
    });
    // In the summary …
    assert!(text.contains("first sent on tick 2, 3 packet(s)"), "{text}");
    // … and in the details, once.
    assert_eq!(text.matches(END_LINE).count(), 1, "{text}");
    // A line that arrives after the copy was taken is in neither.
    let frozen = freeze(&chain);
    let taken = frozen.process("receiver").expect("the receiver is frozen");
    assert!(taken.err_text().contains(END_LINE));
    assert_eq!(
        punch_loop_record(&taken.err_text(), 41).describe(),
        "the watched port is target 1 of 1, first sent on tick 2, 3 packet(s)"
    );
    let before = frozen.render();
    receiver
        .stderr
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .lines
        .push(TimedLine::now("written after the copy".to_string()));
    assert!(!frozen.render().contains("written after the copy"));
    assert!(!before.contains("written after the copy"));
}

/// Plan of 2026-11-28 (after review 22), section C: a record's evidence is
/// whole or it is none. A line cut off inside the list, an entry that is
/// not a well-formed target beside the watched one, or the watched port
/// twice — numerically — never reads as `Sent`.
#[test]
fn the_punch_record_takes_only_a_whole_list_of_well_formed_entries() {
    let whole = |selected: &str| {
        format!(
            "[pair-diag] receiver punch loop ended: 9 candidate(s), 8 considered, \
             selected [{selected}]; 80 packet(s) sent (48 low-TTL), 10 tick(s), \
             stopped early: true, start delayed: false"
        )
    };
    // Cut off inside the list: no `];`.
    for cut in ["41@2/3", "41@2/3,", "41@2/", "41@", "4", ""] {
        let line = format!(
            "[pair-diag] receiver punch loop ended: 9 candidate(s), 8 considered, selected [{cut}"
        );
        let record = punch_loop_record(&line, 41);
        assert!(
            matches!(record, PunchRecord::Undecided(_)),
            "{cut:?} cut off: {}",
            record.describe()
        );
    }
    // An entry that is not a well-formed target, beside the watched one.
    for list in [
        "41@2/3, 041@1/1",
        "41@2/3, 42",
        "41@2/3, x@1/1",
        "41@2/3, 42@1/1/5",
        "41@2/3, 42@1/4294967296",
        "41@2/3, 65536@1/1",
        "41@2/3, +42@1/1",
        "41@2/3, 42@+1/1",
        " 41@2/3",
        "41@2/3,",
    ] {
        let record = punch_loop_record(&whole(list), 41);
        assert!(
            matches!(record, PunchRecord::Undecided(_)),
            "{list:?}: {}",
            record.describe()
        );
    }
    // Well-formed: the index counts every entry.
    assert_eq!(
        punch_loop_record(&whole("40@1/2, 41@2/3"), 41),
        PunchRecord::Sent {
            index: 2,
            of: 2,
            tick: 2,
            packets: 3
        }
    );
}

/// Plan of 2026-11-28 (after review 22), section C: after a read that finds
/// nothing queued but takes time, the loop waits only what is left of its
/// budget — never past its deadline.
#[test]
fn the_punch_loop_never_waits_past_its_deadline() {
    const QUIC: u16 = 53421;
    let mut socket = ScriptedSocket::new(vec![Step::Empty { after_ms: 95 }]);
    let mut watch = PunchWatch::default();
    let mut never = || None;
    let watched = watch_punch(&mut socket, QUIC, 100, 5_000, &mut never, &mut watch);
    assert_eq!(watched.end, WatchEnd::Deadline);
    assert_eq!(watched.deadline_ms, 100, "the deadline it worked with");
    assert_eq!(
        socket.sleeps,
        vec![std::time::Duration::from_millis(5)],
        "only what was left after the read"
    );
    assert_eq!(socket.reads, 1);
    assert!(
        socket.clock_ms <= 100,
        "the loop waited past its deadline: its clock stands at {}",
        socket.clock_ms
    );
}

/// Plan of 2026-11-28 (after review 22), section C: the whole failure report
/// of test 1's assertion says how the watching ended — a socket that could
/// not be switched, with the error's kind, and that nothing was read — and
/// names the deadline the watching worked with, and where it came from.
/// Plan of 2026-11-30 (after review 23), section C: the start of the
/// watching is named on the report's clock too, from its first line.
#[test]
fn the_punch_report_names_how_the_watching_ended_and_its_deadline() {
    const QUIC: u16 = 53421;
    // The chain's first line is the report's zero, and it comes before
    // everything the report times, as in a real chain. A chain without
    // lines has its zero at the moment of the report — here after the
    // joiner's exit — and the gates of 2026-11-29 on `e195b0f` read
    // +2999 ms for a deadline that was right, and +0 ms for an exit that
    // was before that zero.
    let chain = [(
        "receiver",
        &LineLog::synthetic(
            "receiver",
            &["starting".to_string()],
            &[],
            false,
            Watched::Running,
        ),
    )];
    let given = since_origin_ms() + 30_000;
    // A socket that refuses the switch: nothing is read, and the report
    // says so, with the kind of the error.
    let mut socket = ScriptedSocket::new(vec![probe(1, QUIC)]);
    socket.refuses_nonblocking = true;
    let mut watch = PunchWatch::default();
    let mut never = || None;
    let watched = watch_punch(&mut socket, QUIC, given, 5_000, &mut never, &mut watch);
    assert_eq!(socket.reads, 0);
    let text = panic_text(|| {
        assert_punch_arrived(&watched, &watch, QUIC, 0, given, 41, "receiver", &chain)
    });
    for said in [
        "could not be switched to non-blocking reads",
        "set phase",
        "PermissionDenied",
        "no datagram was read",
        "0 read(s) found nothing queued",
        "30 s after the sender's STUN line",
    ] {
        assert!(text.contains(said), "the report lacks {said:?}:\n{text}");
    }
    // The joiner's exit brings the deadline nearer, and every time the
    // report names is counted from the report's first line — the start of
    // the watching, the exit and the deadline alike (review 23). A chain
    // whose first line is at 1000 ms; the watching begun at 1200; a probe
    // from another source read at 1400, which is when the joiner's exit is
    // first seen; a grace of 3000: the deadline worked with is 4400.
    let receiver = LineLog::synthetic(
        "receiver",
        &["starting".to_string()],
        &[],
        false,
        Watched::Running,
    );
    receiver.state.lock().unwrap().lines[0].at_ms = 1_000;
    let chain = [("receiver", &receiver)];
    let mut socket = ScriptedSocket::new(vec![probe(200, 54000)]);
    socket.clock_ms = 1_200;
    let mut asked = 0;
    let mut joiner = || {
        asked += 1;
        (asked > 1).then(|| "exit code: 1".to_string())
    };
    let mut watch = PunchWatch::default();
    let watched = watch_punch(
        &mut socket,
        QUIC,
        1_200 + 30_000,
        3_000,
        &mut joiner,
        &mut watch,
    );
    assert_eq!(
        (
            &watched.end,
            watched.deadline_ms,
            watched.exit.as_ref().map(|exit| exit.at_ms)
        ),
        (&WatchEnd::Deadline, 4_400, Some(1_400)),
        "the deadline worked with and when the exit was seen"
    );
    // The start of the watching is given on the report's clock, as the
    // deadline is; the report counts both from its first line.
    let text = panic_text(|| {
        assert_punch_arrived(
            &watched,
            &watch,
            QUIC,
            1_200,
            1_200 + 30_000,
            41,
            "receiver",
            &chain,
        )
    });
    let number_after = |marker: &str| -> u128 {
        text.split(marker)
            .nth(1)
            .and_then(|rest| rest.split(" ms").next())
            .and_then(|number| number.trim_start_matches('+').parse::<u128>().ok())
            .unwrap_or_else(|| panic!("no number after {marker:?}"))
    };
    let watching = number_after("watching from +");
    let exit_at = number_after("joiner exit status exit code: 1 at +");
    let before = number_after("before +");
    assert_eq!(
        (watching, exit_at, before),
        (200, 400, 3_400),
        "the start of the watching, the exit and the deadline, each from the first line: \
         +{watching} ms, +{exit_at} ms, +{before} ms"
    );
    assert_eq!(
        before - exit_at,
        3_000,
        "from the exit to the deadline is the grace"
    );
    for said in [
        "the punch grace after the joiner's exit",
        "nearer than the +30200 ms that is 30 s after the sender's STUN line",
    ] {
        assert!(text.contains(said), "the report lacks {said:?}");
    }
}

/// One read of a scripted watched socket.
enum Step {
    /// A datagram from `from_port`, read `after_ms` later: probe-shaped or
    /// not.
    Packet {
        after_ms: u128,
        from_port: u16,
        probe: bool,
    },
    /// Nothing queued, after `after_ms`: the read itself took time.
    Empty {
        after_ms: u128,
    },
    Interrupted,
    /// A read error of this kind, other than "nothing queued".
    Error(std::io::ErrorKind),
}

/// A watched socket that answers from a script: each read returns the next
/// step and moves the clock by the step's delay; an empty script answers
/// `WouldBlock`, and waiting moves the clock too.
struct ScriptedSocket {
    steps: std::collections::VecDeque<Step>,
    clock_ms: u128,
    reads: usize,
    refuses_nonblocking: bool,
    /// Refuse the switch with a real OS error of this code, as a socket
    /// that is not a socket would (review 23).
    refusal_os: Option<i32>,
    /// What the loop asked it to wait, each time it found nothing queued.
    sleeps: Vec<std::time::Duration>,
}

impl ScriptedSocket {
    fn new(steps: Vec<Step>) -> Self {
        ScriptedSocket {
            steps: steps.into(),
            clock_ms: 0,
            reads: 0,
            refuses_nonblocking: false,
            refusal_os: None,
            sleeps: Vec::new(),
        }
    }
}

impl DatagramSource for ScriptedSocket {
    fn set_nonblocking(&mut self, _on: bool) -> std::io::Result<()> {
        if let Some(code) = self.refusal_os {
            Err(std::io::Error::from_raw_os_error(code))
        } else if self.refuses_nonblocking {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        } else {
            Ok(())
        }
    }

    fn recv_from(&mut self, buffer: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
        self.reads += 1;
        match self.steps.pop_front() {
            Some(Step::Packet {
                after_ms,
                from_port,
                probe,
            }) => {
                self.clock_ms += after_ms;
                let packet = if probe {
                    ak_net::holepunch::probe_packet(&[0x5A; 16])
                } else {
                    vec![0u8; 200]
                };
                buffer[..packet.len()].copy_from_slice(&packet);
                Ok((
                    packet.len(),
                    SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), from_port),
                ))
            }
            Some(Step::Empty { after_ms }) => {
                self.clock_ms += after_ms;
                Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            }
            Some(Step::Interrupted) => Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
            Some(Step::Error(kind)) => Err(std::io::Error::from(kind)),
            None => Err(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
        }
    }

    fn now_ms(&self) -> u128 {
        self.clock_ms
    }

    fn wait_a_little(&mut self, at_most: std::time::Duration) {
        self.sleeps.push(at_most);
        self.clock_ms += at_most.as_millis();
    }
}

fn probe(after_ms: u128, from_port: u16) -> Step {
    Step::Packet {
        after_ms,
        from_port,
        probe: true,
    }
}

/// Plan of 2026-11-28, section C: how many reads the loop makes on a
/// scripted socket with a clock of its own. `run` returns how it ended,
/// the joiner's exit status as the loop saw it, the number of reads, the
/// clock when the loop returned, and what was seen.
#[test]
fn the_punch_loop_reads_only_what_its_budget_allows() {
    const QUIC: u16 = 53421;
    let run = |steps: Vec<Step>, deadline_ms: u128, grace_ms: u128, joiner: Option<&str>| {
        let mut socket = ScriptedSocket::new(steps);
        let mut watch = PunchWatch::default();
        let mut exit_status = || joiner.map(str::to_string);
        let watched = watch_punch(
            &mut socket,
            QUIC,
            deadline_ms,
            grace_ms,
            &mut exit_status,
            &mut watch,
        );
        (
            watched.end,
            watched.exit.map(|exit| exit.status),
            socket.reads,
            socket.clock_ms,
            watched.deadline_ms,
            watch,
            socket.sleeps,
        )
    };
    // Another source at +3 ms, the match at +9 ms: two reads; the times
    // are those of the first packet from anywhere and of the match.
    let (ended, exit, reads, _, _, watch, _) =
        run(vec![probe(3, 54000), probe(6, QUIC)], 30_000, 5_000, None);
    assert_eq!((ended, exit, reads), (WatchEnd::Matched, None, 2));
    assert_eq!(
        (
            watch.first_probe_ms,
            watch.first_match_ms,
            watch.last_probe_ms,
            watch.other_source_probes
        ),
        (Some(3), Some(9), Some(9), 1)
    );
    // A datagram that is not a probe packet: one read, no match.
    let (ended, _, reads, _, _, watch, _) = run(
        vec![
            Step::Packet {
                after_ms: 3,
                from_port: QUIC,
                probe: false,
            },
            probe(6, QUIC),
        ],
        30_000,
        5_000,
        None,
    );
    assert_eq!((ended, reads), (WatchEnd::BadPacket, 1));
    assert!(!watch.matched());
    assert_eq!(watch.bad_packets, vec![(200, false)]);
    // The deadline already passed: not one read.
    let (ended, _, reads, _, _, _, _) = run(vec![probe(1, QUIC)], 0, 5_000, None);
    assert_eq!((ended, reads), (WatchEnd::Deadline, 0));
    // A match already queued when the joiner's exit is seen: read.
    let (ended, exit, reads, _, _, watch, _) =
        run(vec![probe(0, QUIC)], 30_000, 5_000, Some("exit code: 0"));
    assert_eq!(
        (ended, exit, reads, watch.matched()),
        (WatchEnd::Matched, Some("exit code: 0".to_string()), 1, true)
    );
    // An empty queue: asked every 10 ms until the deadline, never matched.
    let (ended, _, reads, clock, _, watch, _) = run(vec![], 100, 5_000, None);
    assert_eq!((ended, reads, clock), (WatchEnd::Deadline, 10, 100));
    assert_eq!(watch.empty_reads, 10);
    assert!(!watch.matched());
    // An empty read that takes exactly what was left: nothing is asked of
    // the socket after it, not even a wait of nothing (review 23).
    let (ended, _, reads, clock, _, watch, sleeps) =
        run(vec![Step::Empty { after_ms: 100 }], 100, 5_000, None);
    assert_eq!((ended, reads, clock), (WatchEnd::Deadline, 1, 100));
    assert_eq!(watch.empty_reads, 1);
    assert!(
        sleeps.is_empty(),
        "an empty read that used the whole budget is not waited after: {sleeps:?}"
    );
    // An empty read that leaves less than the poll: the rest is waited, once.
    let (ended, _, _, clock, _, _, sleeps) =
        run(vec![Step::Empty { after_ms: 95 }], 100, 5_000, None);
    assert_eq!((ended, clock), (WatchEnd::Deadline, 100));
    assert_eq!(sleeps, vec![std::time::Duration::from_millis(5)]);
    // Near the deadline: another source every millisecond does not keep
    // the loop reading past it.
    let near: Vec<Step> = (0..20).map(|_| probe(1, 54000)).collect();
    let (ended, _, reads, _, _, watch, _) = run(near, 10, 5_000, None);
    assert_eq!((ended, reads), (WatchEnd::Deadline, 10));
    assert_eq!(watch.other_source_probes, 10);
    // Interrupted reads are retried inside the same budget.
    let (ended, _, reads, _, _, watch, _) = run(
        vec![Step::Interrupted, Step::Interrupted, probe(1, QUIC)],
        30_000,
        5_000,
        None,
    );
    assert_eq!(ended, WatchEnd::Matched);
    assert_eq!(
        (reads, watch.interrupted, watch.first_match_ms),
        (3, 2, Some(1))
    );
    // The joiner's exit shortens the deadline to the grace; the loop
    // works with that one, and waits only up to it.
    let (ended, exit, reads, clock, deadline, watch, sleeps) = run(
        vec![
            probe(1_000, 54000),
            probe(1_000, 54000),
            probe(1_000, 54000),
            probe(1_000, QUIC),
        ],
        30_000,
        3_000,
        Some("exit code: 1"),
    );
    assert_eq!(ended, WatchEnd::Deadline);
    assert_eq!(exit.as_deref(), Some("exit code: 1"));
    assert_eq!((reads, clock), (3, 3_000));
    assert_eq!(deadline, 3_000, "the deadline it worked with: the grace");
    // The time went into the reads; nothing was waited.
    assert!(
        sleeps.is_empty(),
        "three reads took the time, none was waited: {sleeps:?}"
    );
    assert!(!watch.matched());
    // A match read at or after the deadline is not a hit.
    let (ended, _, reads, _, _, watch, _) = run(
        vec![probe(5_000, 54000), probe(2_000, QUIC)],
        6_000,
        5_000,
        None,
    );
    assert_eq!(ended, WatchEnd::Deadline);
    assert_eq!(
        (reads, watch.matched(), watch.late_match_ms),
        (2, false, Some(7_000))
    );
    // The socket cannot be switched: nothing is read.
    let mut socket = ScriptedSocket::new(vec![probe(1, QUIC)]);
    socket.refuses_nonblocking = true;
    let mut watch = PunchWatch::default();
    let mut never = || None;
    let watched = watch_punch(&mut socket, QUIC, 30_000, 5_000, &mut never, &mut watch);
    assert_eq!(
        watched.end,
        WatchEnd::Source {
            kind: std::io::ErrorKind::PermissionDenied,
            os: None,
        }
    );
    assert_eq!(watched.deadline_ms, 30_000, "the deadline it was given");
    assert!(
        socket.sleeps.is_empty(),
        "nothing to wait for: nothing was read"
    );
    assert_eq!(socket.reads, 0);
    // The switch refused with a real OS error: the end carries the kind that
    // error has on this platform and its OS code; nothing is read (review 23).
    let code = if cfg!(windows) { 6 } else { 9 };
    let error = std::io::Error::from_raw_os_error(code);
    let mut socket = ScriptedSocket::new(vec![probe(1, QUIC)]);
    socket.refusal_os = Some(code);
    let mut watch = PunchWatch::default();
    let watched = watch_punch(&mut socket, QUIC, 30_000, 5_000, &mut never, &mut watch);
    assert_eq!(
        watched.end,
        WatchEnd::Source {
            kind: error.kind(),
            os: Some(code)
        },
        "the end of the watching on a real OS error"
    );
    assert_eq!((socket.reads, socket.sleeps.len()), (0, 0));
    let said = how_it_ended(&watched.end);
    for kept in [
        "set phase".to_string(),
        format!("{:?}", error.kind()),
        format!("os error {code}"),
    ] {
        assert!(said.contains(&kept), "the end lacks {kept:?}");
    }
    // A hard read error ends the reading at once.
    let (ended, _, reads, _, _, watch, _) = run(
        vec![
            Step::Error(std::io::ErrorKind::ConnectionReset),
            probe(1, QUIC),
        ],
        30_000,
        5_000,
        None,
    );
    assert_eq!((ended, reads), (WatchEnd::ReadError, 1));
    assert!(watch.read_error.is_some());
}

/// Plan of 2026-11-28, section C: the real API — a datagram queued before
/// the loop starts is read by the first non-blocking read.
#[test]
fn a_queued_probe_is_read_from_the_real_socket() {
    let mut watched = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind the watched socket");
    let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind the sending socket");
    sender
        .send_to(
            &ak_net::holepunch::probe_packet(&[0x07; 16]),
            watched.local_addr().expect("watched address"),
        )
        .expect("queue the datagram");
    std::thread::sleep(std::time::Duration::from_millis(50));
    let mut watch = PunchWatch::default();
    let mut never = || None;
    let result = watch_punch(
        &mut watched,
        sender.local_addr().expect("sender address").port(),
        since_origin_ms() + 2_000,
        100,
        &mut never,
        &mut watch,
    );
    assert_eq!(result.end, WatchEnd::Matched);
    assert_eq!((watch.probes, watch.empty_reads), (1, 0));
}

/// Plan of 2026-11-28, section C: the receiver's record decides only for a
/// target that is the only one with the watched port, and only with both
/// counts positive.
#[test]
fn the_punch_record_decides_only_on_a_unique_target_with_positive_counts() {
    let said = |selected: &str| {
        format!(
            "[pair-diag] receiver punch loop ended: 9 candidate(s), 8 considered, \
             selected [{selected}]; 80 packet(s) sent (48 low-TTL), 10 tick(s), \
             stopped early: true, start delayed: false"
        )
    };
    assert_eq!(punch_loop_record("", 41), PunchRecord::NoEndLine);
    assert_eq!(
        punch_loop_record("some other line\nmore", 41),
        PunchRecord::NoEndLine
    );
    assert_eq!(punch_loop_record(&said(""), 41), PunchRecord::NotSelected);
    assert_eq!(
        punch_loop_record(&said("40@1/2, 42@1/2"), 41),
        PunchRecord::NotSelected
    );
    let sent = punch_loop_record(&said("40@1/2, 41@2/3, 42@1/1"), 41);
    assert_eq!(
        sent,
        PunchRecord::Sent {
            index: 2,
            of: 3,
            tick: 2,
            packets: 3
        }
    );
    assert_eq!(
        sent.describe(),
        "the watched port is target 2 of 3, first sent on tick 2, 3 packet(s)"
    );
    // The last end line is the one that counts.
    assert_eq!(
        punch_loop_record(&format!("{}\n{}", said("40@1/2"), said("41@2/3")), 41),
        PunchRecord::Sent {
            index: 1,
            of: 1,
            tick: 2,
            packets: 3
        }
    );
    assert_eq!(
        punch_loop_record(&said("41@0/0"), 41),
        PunchRecord::NeverSent
    );
    for undecidable in [
        "41@0/3",
        "41@2/0",
        "41@2",
        "41@x/3",
        "41@2/x",
        "41@2/4294967296",
        "41@4294967296/1",
        "41@-1/1",
        "41@1/1, 41@2/3",
    ] {
        let record = punch_loop_record(&said(undecidable), 41);
        assert!(
            matches!(record, PunchRecord::Undecided(_)),
            "{undecidable:?} gave {record:?}"
        );
    }
    // Review 23: the whole list decides. A neighbour with one count zero, an
    // empty item at the front, in the middle or at the end, an item that is
    // not a target, a number beyond its range — none of them gives a
    // first-send conclusion, wherever it stands and however well formed the
    // watched port's own item looks.
    for undecidable in [
        "41@2/3, 42@0/1",
        "42@0/1, 41@2/3",
        "41@2/3, 42@1/0",
        "41@2/3, ",
        ", 41@2/3",
        "41@2/3, , 42@1/1",
        "41@2/3, 42@x/1",
        "70000@1/1, 41@2/3",
        "41@2/3, 42@1/4294967296",
    ] {
        let record = punch_loop_record(&said(undecidable), 41);
        assert!(
            matches!(record, PunchRecord::Undecided(_)),
            "{undecidable:?} is not a list that decides: {record:?}"
        );
    }
    // What an undecided record says: the category, the position and the
    // count — never the list, whose items may be made to carry anything
    // (review 23).
    for (selected, named) in [
        (
            "41@2/3, 42@x/1",
            "target 2 of 2 is not a well-formed target",
        ),
        (
            "41@x/1, 42@1/1",
            "target 1 of 2 is not a well-formed target",
        ),
        (
            "41@2/3, 42@0/1",
            "target 2 of 2 has one count zero and the other not",
        ),
        (
            "41@1/1, 41@2/3",
            "the port of 2 of the 2 selected target(s)",
        ),
    ] {
        let PunchRecord::Undecided(why) = punch_loop_record(&said(selected), 41) else {
            panic!("{selected:?} is not undecided");
        };
        assert!(why.contains(named), "{selected:?} says: {why}");
        for not_shown in ["[", "]", "@", "/"] {
            assert!(
                !why.contains(not_shown),
                "{selected:?} shows text of the list: {why}"
            );
        }
    }
}

/// Plan of 2026-11-30 (after review 23), section C; round 26 (review 24's
/// R1-7): a selected list that is not a list of well-formed targets with
/// pairs of counts goes through test 1's real failure exit —
/// `assert_punch_arrived` → `punch_failure`. Every shape the function-level
/// case decides on is sent through it: a neighbour that is not a target, one
/// with a single count zero, an empty item first, in the middle and last, a
/// number that is not one or is beyond its range, the watched port twice,
/// and the watched port's own item when it is no evidence. The summary says
/// that the evidence does not decide and why — the category, the position
/// and the count —; neither it nor the frozen receiver stderr behind it
/// shows a secret an item of the list was made to carry, and the details
/// still carry the end line itself. A failure names the case only.
#[test]
fn a_bad_selected_list_reports_its_shape_and_not_its_text() {
    const QUIC: u16 = 53421;
    const END: &str =
        "[pair-diag] receiver punch loop ended: 9 candidate(s), 8 considered, selected [";
    let (code, _) = synthetic_code();
    let fingerprint = "9f".repeat(32);
    let not_a_target = "is not a well-formed target";
    let one_zero = "has one count zero and the other not";
    let mut wrong: Vec<String> = Vec::new();
    let cases: Vec<(String, String)> = vec![
        // A neighbour that is not a target, made to carry a secret (the
        // four of review 23).
        (
            format!("41@2/3, 42@{fingerprint}/1"),
            format!("target 2 of 2 {not_a_target}"),
        ),
        (
            "41@2/3, 42@1/C:\\Private Dir\\leaf".to_string(),
            format!("target 2 of 2 {not_a_target}"),
        ),
        (
            format!("{code}, 41@2/3"),
            format!("target 1 of 2 {not_a_target}"),
        ),
        (
            format!("41@2/3, 41@{fingerprint}/1"),
            format!("target 2 of 2 {not_a_target}"),
        ),
        // A neighbour with one count zero: on either side, either way round.
        (
            "41@2/3, 42@0/1".to_string(),
            format!("target 2 of 2 {one_zero}"),
        ),
        (
            "42@0/1, 41@2/3".to_string(),
            format!("target 1 of 2 {one_zero}"),
        ),
        (
            "41@2/3, 42@1/0".to_string(),
            format!("target 2 of 2 {one_zero}"),
        ),
        // An empty item: last, first and in the middle.
        (
            "41@2/3, ".to_string(),
            format!("target 2 of 2 {not_a_target}"),
        ),
        (
            ", 41@2/3".to_string(),
            format!("target 1 of 2 {not_a_target}"),
        ),
        (
            "41@2/3, , 42@1/1".to_string(),
            format!("target 2 of 3 {not_a_target}"),
        ),
        // A number that is not one.
        (
            "41@2/3, 42@x/1".to_string(),
            format!("target 2 of 2 {not_a_target}"),
        ),
        (
            "41@x/1, 42@1/1".to_string(),
            format!("target 1 of 2 {not_a_target}"),
        ),
        (
            "41@2/3, 42@2".to_string(),
            format!("target 2 of 2 {not_a_target}"),
        ),
        // A number beyond its type's range.
        (
            "41@2/3, 42@1/4294967296".to_string(),
            format!("target 2 of 2 {not_a_target}"),
        ),
        (
            "70000@1/1, 41@2/3".to_string(),
            format!("target 1 of 2 {not_a_target}"),
        ),
        (
            "41@2/3, 42@4294967296/1".to_string(),
            format!("target 2 of 2 {not_a_target}"),
        ),
        (
            "41@2/3, 42@1/-1".to_string(),
            format!("target 2 of 2 {not_a_target}"),
        ),
        // The watched port twice.
        (
            "41@1/1, 41@2/3".to_string(),
            "the port of 2 of the 2 selected target(s)".to_string(),
        ),
        // The watched port's own item is no evidence.
        ("41@0/3".to_string(), format!("target 1 of 1 {one_zero}")),
        ("41@2/0".to_string(), format!("target 1 of 1 {one_zero}")),
        ("41@2".to_string(), format!("target 1 of 1 {not_a_target}")),
        (
            "41@2/x".to_string(),
            format!("target 1 of 1 {not_a_target}"),
        ),
        (
            "41@2/4294967296".to_string(),
            format!("target 1 of 1 {not_a_target}"),
        ),
        (
            "41@4294967296/1".to_string(),
            format!("target 1 of 1 {not_a_target}"),
        ),
        (
            "41@-1/1".to_string(),
            format!("target 1 of 1 {not_a_target}"),
        ),
        // Items made to carry a marker: inside a path, the one shape of
        // item the redaction reads from where the item starts (a marker on
        // its own, or an address in the middle of a word, is no shape the
        // rules are about).
        (
            "41@2/3, 42@C:\\ZQMARKERITEM\\leaf".to_string(),
            format!("target 2 of 2 {not_a_target}"),
        ),
        (
            "C:\\ZQMARKERITEM\\leaf@1/1, 41@2/3".to_string(),
            format!("target 1 of 2 {not_a_target}"),
        ),
    ];
    let secrets: [(&str, &str); 4] = [
        ("a fingerprint", fingerprint.as_str()),
        ("a private directory", "Private Dir"),
        ("the task code", code),
        ("a marker", "ZQMARKERITEM"),
    ];
    // The kinds of secret a text shows.
    let shown = |text: &str| -> Vec<&str> {
        secrets
            .iter()
            .filter(|(_, secret)| text.contains(*secret))
            .map(|(kind, _)| *kind)
            .collect()
    };
    // The control: a text that holds all of them is found to hold them all.
    let all = secrets
        .iter()
        .map(|(_, secret)| *secret)
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(shown(&all).len(), secrets.len(), "the scan's control");
    for (index, (selected, named)) in cases.iter().enumerate() {
        let end_line = format!(
            "{END}{selected}]; 80 packet(s) sent (48 low-TTL), 10 tick(s), \
             stopped early: true, start delayed: false"
        );
        let receiver = LineLog::synthetic(
            "receiver",
            &["[task] punching the sender's advertised address".to_string()],
            &[end_line],
            true,
            Watched::Exited(exit_status(0)),
        );
        let chain = [("receiver", &receiver)];
        let now = since_origin_ms();
        let watched = PunchWatched {
            end: WatchEnd::Deadline,
            exit: None,
            deadline_ms: now,
        };
        let text = panic_text(|| {
            assert_punch_arrived(
                &watched,
                &PunchWatch::default(),
                QUIC,
                now,
                now,
                41,
                "receiver",
                &chain,
            )
        });
        let (summary, details) = text.split_once("\n--- ").unwrap_or((text.as_str(), ""));
        if !summary.contains("the evidence does not decide") {
            wrong.push(format!(
                "case {index}: the summary does not say the evidence is undecided"
            ));
        }
        // What it says is `selected target N of M …`, or `the port of N of
        // the M selected target(s)`: the fragment names the category, the
        // position and the count.
        if !summary.contains(named) {
            wrong.push(format!(
                "case {index}: the summary does not name the category, the position and the count"
            ));
        }
        if summary.contains("selected [") || summary.contains('@') {
            wrong.push(format!("case {index}: the summary shows text of the list"));
        }
        // The details carry the end line itself — once, and without what
        // an item was made to carry.
        if details
            .matches("[pair-diag] receiver punch loop ended: ")
            .count()
            != 1
        {
            wrong.push(format!(
                "case {index}: the end line is not in the details once"
            ));
        }
        let carries = shown(&text);
        if !carries.is_empty() {
            wrong.push(format!(
                "case {index}: the report shows {}",
                carries.join(", ")
            ));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

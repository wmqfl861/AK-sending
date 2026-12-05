//! Wave-27 send-side scheduler admission, real-mode integration tests
//! (final-review P1-02; scheduler.md §6).
//!
//! What these tests prove, across real process and network boundaries:
//!
//! * the CLI `send` path consults the identity directory's **Ready pairing
//!   relations** (the `ak-store` pairing journal, `phase applied`) for the
//!   pinned fingerprint and — when one exists — runs the on-channel
//!   scheduler admission (`TaskOpen → Admission → AdmissionAck`) through
//!   [`ak_engine::send_on_channel`], carrying the relation's code group
//!   (in the frozen [`ak_session::runtime::code_group_wire_form`]), the
//!   pinned registry identity and the pairing id (tests 1);
//! * an admission denial surfaces as a bounded BUSY error with the §7
//!   retry copy and NO silent retry loop — exactly one `TaskOpen` ever
//!   reaches the peer, the send exits non-zero, nothing is transferred
//!   (test 2);
//! * a legacy receiver (no `CAP_SCHEDULER` in its Hello) still receives
//!   the file: the send attempt explicitly retried the address on the
//!   frozen v1 protocol — never a silent path choice (test 3);
//! * the daemon-side two-dimensional concurrency matrix (same-code
//!   serial, cross-code parallel, dual-end policy intersection) is
//!   exercised by real multi-process chains whose evidence is the
//!   receiver's per-task activity intervals — `job_started`/`job_done`
//!   NDJSON event ordering — not just terminal states (tests 4–6,
//!   live since the wave-27 daemon-side admission landed; see each
//!   ignore note).
//!
//! The receiver of tests 1–2 is a REAL in-process engine receiver
//! ([`ak_engine::receive_on_channel`] on a real loopback `DirectEndpoint`
//! with a real TLS identity); test 3's receiver is the legacy
//! [`ak_engine::receive_with_addr`] kernel. The sender is always the real
//! `ak-cli` binary built from this workspace.
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ak_engine::{AdmissionDecision, AdmissionRequest, ReceiveSpec};
use ak_identity::{DeviceKeyPair, Fingerprint};
use ak_net::DirectEndpoint as EngineEndpoint;

mod common;

// The chain plumbing is the one the T03 test checks (plan of 2026-11-28,
// section F): both pipes and the exit status of every process, frozen
// once for a report, and the registry database sampled next to it.
use common::report::{
    counts, freeze, frozen_live, frozen_live_with, hold, json_elements, json_members, live_report,
    redact, registry_snapshot_about_until, settle, Frozen, LineLog, Proc, RegistryProc,
    SnapshotFailure, SnapshotStages, StopFailure, Stream, TimedLine, TimedSnapshot, Watched,
};

// ---- process plumbing -------------------------------------------------------

/// Result of one one-shot CLI run: how it ended, what its pipes gave by the
/// time its end was seen, and its whole log. The log is what a failure
/// freezes — on the thread that judges, next to that thread's chain, for a
/// thread's held processes are its own and a one-shot that ran on another
/// thread is not among them. Nothing is settled, frozen or read where it
/// ran (plan of 2026-11-28, round 23, section F).
#[derive(Clone)]
struct RunOutcome {
    /// A command was started.
    started: bool,
    success: bool,
    stdout: String,
    stderr: String,
    /// Both pipes and the exit status, as a report shows them.
    log: LineLog,
    /// (settles, freezes, snapshot script runs) that running it cost the
    /// thread it ran on, after minus before.
    own_counts: (u32, u32, u32),
}

impl RunOutcome {
    /// No command ran: the chain is over and starts nothing more.
    fn not_started(tag: &str) -> RunOutcome {
        RunOutcome {
            started: false,
            success: false,
            stdout: String::new(),
            stderr: String::new(),
            log: LineLog::default().named(tag),
            own_counts: (0, 0, 0),
        }
    }

    fn name(&self) -> &str {
        self.log.name.as_deref().unwrap_or("one-shot")
    }

    /// How it ended, for the first line of a failure.
    fn class(&self) -> String {
        if !self.started {
            return "not started: its chain is over".to_string();
        }
        match self.log.watched() {
            Watched::Exited(status) => format!("it ended with {status}"),
            Watched::Unwatched(_) => "its end is not known: nothing could watch it".to_string(),
            Watched::Running => "it has not ended".to_string(),
        }
    }

    /// What the pipes gave, to the last line: it can still be in a pipe
    /// when the exit is first seen.
    fn read_to_end(&mut self) {
        settle(&[&self.log]);
        self.stdout = self.log.snapshot().join("\n");
        self.stderr = self
            .log
            .lines_of(Stream::Stderr)
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n");
    }

    /// This command alone, as a report shows it.
    fn report(&self) -> String {
        freeze(&[(self.name(), &self.log)]).render()
    }

    /// This command next to this thread's processes and `others`, frozen
    /// once: what its failure prints.
    fn frozen_next_to(&self, others: &[(&str, &LineLog)]) -> Frozen {
        let mut logs: Vec<(&str, &LineLog)> = vec![(self.name(), &self.log)];
        logs.extend_from_slice(others);
        frozen_live_with(&logs)
    }
}

/// Run `ak-cli <args>` to completion (killed and failed after `timeout`),
/// as a process the reports of the running thread name while it lives;
/// `tag` names it in them. Through a chain (`Some`) it is one of the
/// chain's one-shots: it starts unless the chain is over, and it is on the
/// chain's list until it is over.
fn run_cli(tag: &str, args: &[&str], timeout: Duration, sends: Option<&Sends>) -> RunOutcome {
    let owned: Vec<String> = args.iter().map(|text| text.to_string()).collect();
    let before = counts();
    let Some((mut run, registered)) = launch(sends, tag, &owned) else {
        return RunOutcome::not_started(tag);
    };
    let deadline = Instant::now() + timeout;
    while run.exit_status().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if run.exit_status().is_none() {
        run.kill();
        // The watcher sees the kill; the report then says how it ended.
        let until = Instant::now() + Duration::from_secs(1);
        while run.exit_status().is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let outcome = RunOutcome {
        started: true,
        success: run.exit_status().is_some_and(|status| status.success()),
        stdout: run.stdout.snapshot().join("\n"),
        stderr: run
            .stdout
            .lines_of(Stream::Stderr)
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n"),
        log: run.stdout.clone(),
        own_counts: {
            let after = counts();
            (after.0 - before.0, after.1 - before.1, after.2 - before.2)
        },
    };
    drop(registered);
    outcome
}

/// One one-shot a chain has in flight: what stops it, and what a report
/// reads of it.
#[derive(Clone)]
struct InFlight {
    label: String,
    child: Arc<Mutex<std::process::Child>>,
    log: LineLog,
}

/// The one-shots of one chain and the moment the chain stops starting
/// them, behind one lock: whether the chain is over and "start one and
/// write it down" are decided together, so a send that arrives after the
/// chain ended starts nothing (plan of 2026-11-28, round 23, section F).
/// The list also notes, in order, what ended the chain — for the test of
/// the guard, which reads it after the chain is gone.
#[derive(Clone, Default)]
struct Sends {
    state: Arc<Mutex<SendsState>>,
}

#[derive(Default)]
struct SendsState {
    /// The chain is over: nothing more is started through it.
    closed: bool,
    running: Vec<InFlight>,
    /// The logs of the one-shots that ended: a failure's report shows
    /// every send the matrix started, also one that ended before the
    /// verdict.
    ended: Vec<(String, LineLog)>,
    /// How many were started: what the test of the closed list reads.
    started: u32,
    /// How the chain ended, in order.
    steps: Vec<&'static str>,
    /// How many reports the thread that closed the list had frozen by
    /// then, and by the time its processes were stopped: on a failure one
    /// report is frozen in between — before anything is stopped — and on
    /// a normal end none (review 23).
    freezes_when_closed: Option<u32>,
    freezes_when_stopped: Option<u32>,
}

/// What a chain's list held when it was closed: every one-shot it started,
/// the ones in flight with the handles that stop them (plan of
/// 2026-11-30, section F.2).
#[derive(Clone)]
struct Snapshot {
    running: Vec<InFlight>,
    ended: Vec<(String, LineLog)>,
}

impl Snapshot {
    /// Every one-shot, in flight and ended, as a report lists them.
    fn logs(&self) -> Vec<(&str, &LineLog)> {
        self.running
            .iter()
            .map(|flight| (flight.label.as_str(), &flight.log))
            .chain(self.ended.iter().map(|(label, log)| (label.as_str(), log)))
            .collect()
    }
}

thread_local! {
    /// What this thread's next starts of a one-shot wait for before they
    /// take the list's lock, while a test holds them; `None` is nothing.
    static LAUNCH_GATE: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Has the next one-shots this thread starts wait in `gate` before they
/// take their list's lock, until the guard is dropped (a test's fixture: a
/// late start that is to win or to lose the lock).
pub fn hold_launches(gate: impl FnMut() + 'static) -> impl Drop {
    struct Set;
    impl Drop for Set {
        fn drop(&mut self) {
            LAUNCH_GATE.with(|slot| *slot.borrow_mut() = None);
        }
    }
    LAUNCH_GATE.with(|slot| *slot.borrow_mut() = Some(Box::new(gate)));
    Set
}

impl Sends {
    /// Start a one-shot of the chain, unless the chain is over: then
    /// `None`, and nothing was started. The registration leaves with the
    /// caller and takes the command off the list when it is over, however
    /// that is.
    fn launch(&self, tag: &str, args: &[String]) -> Option<(Proc, Registered<'_>)> {
        // A test may keep a late start here, outside the lock.
        LAUNCH_GATE.with(|slot| {
            if let Some(gate) = slot.borrow_mut().as_mut() {
                gate();
            }
        });
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return None;
        }
        let run = Proc::spawn(tag, args);
        state.started += 1;
        state.running.push(InFlight {
            label: tag.to_string(),
            child: Arc::clone(&run.child),
            log: run.stdout.clone(),
        });
        let registered = Registered {
            sends: Some(self),
            child: Arc::clone(&run.child),
            label: tag.to_string(),
            log: run.stdout.clone(),
        };
        Some((run, registered))
    }

    /// A one-shot is over: off the running by its own handle, its log kept
    /// for the verdict.
    fn finished(&self, child: &Arc<Mutex<std::process::Child>>, label: &str, log: LineLog) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .running
            .retain(|flight| !Arc::ptr_eq(&flight.child, child));
        state.ended.push((label.to_string(), log));
    }

    /// The chain is over: from here nothing starts. What it started is
    /// handed out whole — the one-shots in flight with the handles that
    /// stop them, and the ones that ended — taken under the same lock that
    /// decides whether a start is still allowed, so that a late start is
    /// either in this picture or never started (review 23). Closing again
    /// gives the same picture and notes nothing a second time.
    fn close(&self) -> Snapshot {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.closed {
            state.closed = true;
            state.steps.push("list closed");
            state.freezes_when_closed = Some(counts().1);
        }
        Snapshot {
            running: state.running.clone(),
            ended: state.ended.clone(),
        }
    }

    /// The chain's processes are stopped: noted with the freezes made by
    /// then, the first time.
    fn stopped(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.freezes_when_stopped.is_none() {
            state.steps.push("processes stopped");
            state.freezes_when_stopped = Some(counts().1);
        }
    }

    /// Note one step of how the chain ended.
    fn step(&self, what: &'static str) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .steps
            .push(what);
    }

    /// How the chain ended, in order, and how many reports were frozen
    /// before its list closed.
    fn in_order(&self) -> (Vec<&'static str>, Option<u32>) {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (state.steps.clone(), state.freezes_when_closed)
    }

    /// How many reports were frozen between the list closing and the
    /// processes being stopped: `None` while they are not stopped.
    fn freezes_between(&self) -> Option<u32> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .freezes_when_stopped
            .zip(state.freezes_when_closed)
            .map(|(stopped, closed)| stopped.saturating_sub(closed))
    }

    /// Whether the list is closed.
    fn is_closed(&self) -> bool {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).closed
    }

    /// Every one-shot started through the list, running or ended: its
    /// label and both its pipes with its exit status.
    fn logs(&self) -> Vec<(String, LineLog)> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .running
            .iter()
            .map(|flight| (flight.label.clone(), flight.log.clone()))
            .chain(state.ended.iter().cloned())
            .collect()
    }

    /// The one started last, while it runs: for a test that holds its
    /// handle.
    fn last_running(&self) -> Option<InFlight> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .running
            .last()
            .cloned()
    }

    fn started(&self) -> u32 {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).started
    }
}

/// A started one-shot's place on its chain's list, for as long as it runs.
struct Registered<'a> {
    sends: Option<&'a Sends>,
    child: Arc<Mutex<std::process::Child>>,
    label: String,
    log: LineLog,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        if let Some(sends) = self.sends {
            sends.finished(&self.child, &self.label, self.log.clone());
        }
    }
}

/// Start a one-shot of a chain (`Some`), or one on its own (`None`).
fn launch<'a>(
    sends: Option<&'a Sends>,
    tag: &'a str,
    args: &'a [String],
) -> Option<(Proc, Registered<'a>)> {
    let Some(sends) = sends else {
        let run = Proc::spawn(tag, args);
        let registered = Registered {
            sends: None,
            child: Arc::clone(&run.child),
            label: tag.to_string(),
            log: run.stdout.clone(),
        };
        return Some((run, registered));
    };
    sends.launch(tag, args)
}
/// One CLI child of this file's chains, with the pairing trace on (the
/// shared `Proc::spawn` does that for every child). It is registered for
/// the reports of this thread from its first moment.
fn spawn_proc(tag: &str, args: &[&str]) -> Proc {
    let owned: Vec<String> = args.iter().map(|text| text.to_string()).collect();
    Proc::spawn(tag, &owned)
}

/// Extract `"field":"value"` or `"field":number` from a JSON line (the
/// daemon's NDJSON events have a fixed, flat shape).
fn json_field(line: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\":");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    if let Some(value) = rest.strip_prefix('"') {
        let end = value.find('"')?;
        Some(value[..end].to_owned())
    } else {
        let end = rest.find([',', '}']).unwrap_or(rest.len());
        Some(rest[..end].to_owned())
    }
}

// ---- fixtures ---------------------------------------------------------------

/// Deterministic payload (xorshift64 filler; it only needs pseudo-random
/// bytes for byte-identity checks).
fn payload(len: usize) -> Vec<u8> {
    let mut state = 0x00C0_FFEE_1234_5678u64;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Write one Ready pairing relation into an identity directory exactly as
/// the pairing orchestrator's journal does (frozen AKPAIR1 record):
/// `<id>/pairing/<pairing hex>.akpair` with `phase applied`, the code id
/// and the peer's Ed25519 device key.
fn write_ready_relation(id: &Path, pairing_id: &[u8; 16], code_id: &[u8; 16], peer_key: &[u8; 32]) {
    let dir = id.join("pairing");
    std::fs::create_dir_all(&dir).expect("journal dir");
    let text = format!(
        "AKPAIR1\npairing {}\ncode {}\nlookup {}\nsecret {}\npeer {}\nphase applied\ncreated 1000\nupdated 2000\n",
        hex_of(pairing_id),
        hex_of(code_id),
        hex_of(&[0x44u8; 32]),
        hex_of(&[0x55u8; 16]),
        hex_of(peer_key),
    );
    std::fs::write(dir.join(format!("{}.akpair", hex_of(pairing_id))), text)
        .expect("write akpair record");
}

/// Write the registry pin (`AKREG1 <addr> <64hex>`): the registry half of
/// the admission context.
fn write_registry_pin(id: &Path, registry_id: &[u8; 32]) {
    std::fs::write(
        id.join("registry.pin"),
        format!("AKREG1 127.0.0.1:1 {}\n", hex_of(registry_id)),
    )
    .expect("write registry pin");
}

/// The identity fixtures of one admission-capable sender: pairing id,
/// code id and registry id, plus the id-dir holding the Ready relation
/// and the registry pin for `peer`.
struct SenderIdentity {
    id_dir: PathBuf,
    pairing_id: [u8; 16],
    code_id: [u8; 16],
    registry_id: [u8; 32],
}

fn sender_identity_with_relation(base: &Path, tag: &str, peer_key: &[u8; 32]) -> SenderIdentity {
    let id_dir = base.join(format!("sender-{tag}"));
    std::fs::create_dir_all(&id_dir).expect("sender id dir");
    let pairing_id = [0xA7u8; 16];
    let code_id = [0xC9u8; 16];
    let registry_id = [0x91u8; 32];
    write_ready_relation(&id_dir, &pairing_id, &code_id, peer_key);
    write_registry_pin(&id_dir, &registry_id);
    SenderIdentity {
        id_dir,
        pairing_id,
        code_id,
        registry_id,
    }
}

// ---- in-process real receivers ----------------------------------------------

/// A real on-channel receiver on an auto-assigned loopback port: one
/// accepted connection through [`ak_engine::receive_on_channel`], its
/// admission decider captured, and every [`AdmissionRequest`] recorded.
struct OnChannelReceiver {
    addr: SocketAddr,
    fingerprint: Fingerprint,
    /// The receiver's Ed25519 device key (what the sender's `.akpair`
    /// journal record pins).
    peer_public_key: [u8; 32],
    requests: Arc<Mutex<Vec<AdmissionRequest>>>,
    task: tokio::task::JoinHandle<Result<ak_engine::Report, ak_engine::EngineError>>,
}

/// Spawn [`OnChannelReceiver`]: `decide` answers every admission request.
/// Async so the test's runtime awaits the bound address directly (the
/// receiver reports it before parking in `accept`).
async fn spawn_on_channel_receiver(
    out: PathBuf,
    decide: Arc<dyn Fn(&AdmissionRequest) -> AdmissionDecision + Send + Sync>,
) -> OnChannelReceiver {
    let key = DeviceKeyPair::generate();
    let peer_public_key = key.public_key();
    let mut spec = ReceiveSpec::new(out, ak_identity::tls::make_self_signed(&key));
    spec.bind = SocketAddr::from(([127, 0, 0, 1], 0));
    spec.idle_timeout = Duration::from_secs(30);
    spec.authorize = Box::new(|_| true);

    let requests: Arc<Mutex<Vec<AdmissionRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let decider = move |request: &AdmissionRequest| {
        seen.lock().unwrap().push(*request);
        decide(request)
    };

    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let endpoint = EngineEndpoint::bind(spec.bind, &spec.identity).await?;
        let _ = tx.send(endpoint.local_addr()?);
        let channel = endpoint.accept(&spec.authorize).await?;
        ak_engine::receive_on_channel(channel, spec, &decider, &|_| {}).await
    });
    let addr = rx.await.expect("the receiver reports its bound address");
    OnChannelReceiver {
        addr,
        fingerprint: key.fingerprint(),
        peer_public_key,
        requests,
        task,
    }
}

/// Test 3 — legacy fallback with a Ready relation present (scheduler.md
/// §6: old ends keep the old protocol): the receiver is the REAL current
/// `ak-cli daemon` (the wave-24 resident receive loop — the frozen v1
/// kernel, its Hello carries no `CAP_SCHEDULER`), so the sender's
/// admission attempt is refused by the engine before any TaskOpen byte
/// and the CLI explicitly retried the same address on the legacy
/// protocol. This is the wave-26 compatibility scenario verbatim: an
/// upgraded sender against a not-yet-upgraded receiver. The daemon
/// serves both connections (probe, then transfer), reports the job, and
/// the payload lands byte-identically.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_send_with_ready_relation_falls_back_to_legacy_receiver() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let daemon_dir = tmp.path().join("legacy-daemon");
    let out = tmp.path().join("out");
    std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
    std::fs::create_dir_all(&out).expect("out dir");

    let daemon_dir_text = daemon_dir.to_string_lossy().into_owned();
    let out_text = out.to_string_lossy().into_owned();
    let mut daemon = spawn_proc(
        "legacy-daemon",
        &[
            "daemon",
            "--id-dir",
            &daemon_dir_text,
            "--out",
            &out_text,
            "--expect",
            "any",
            "--json-lines",
        ],
    );
    let listening = daemon
        .stdout
        .wait_for("\"type\":\"listening\"", Duration::from_secs(30));
    let daemon_fp = json_field(&listening, "fingerprint").expect("daemon fingerprint");
    let daemon_port: u16 = json_field(&listening, "port")
        .expect("daemon port")
        .parse()
        .expect("daemon port number");

    // The daemon's fingerprint hex IS the pinned digest; the journal
    // record pins the raw public key instead, so take it from the
    // daemon's device.key through the ak-identity loader.
    let device_key = daemon_dir.join("device.key");
    let (key, _) = ak_identity::DeviceKeyPair::load_or_create(&device_key)
        .expect("the daemon wrote its device key");
    let identity = sender_identity_with_relation(tmp.path(), "legacy", &key.public_key());
    // Cross-check: the pinned digest the send will use matches the key.
    assert_eq!(key.fingerprint().to_hex(), daemon_fp.to_ascii_lowercase());

    let src = tmp.path().join("legacy-src.bin");
    let bytes = payload(96 * 1024);
    std::fs::write(&src, &bytes).expect("write source file");

    let sent = run_send(
        &identity.id_dir,
        &src,
        SocketAddr::from(([127, 0, 0, 1], daemon_port)),
        &key.fingerprint(),
    );
    assert!(
        sent.success,
        "send failed:\nstdout:\n{}\nstderr:\n{}\n{}",
        redact(&sent.stdout),
        redact(&sent.stderr),
        sent.report()
    );
    // The fallback is explicit, never a silent path choice.
    assert!(
        sent.stdout.contains("legacy transfer protocol"),
        "the legacy retry must be observable:\n{}",
        redact(&sent.stdout)
    );
    // The daemon committed exactly the one real job (the probe never
    // became a transfer) and the payload is byte-identical.
    let done = daemon
        .stdout
        .wait_for("\"type\":\"job_done\"", Duration::from_secs(30));
    assert_eq!(
        json_field(&done, "bytes")
            .expect("bytes field")
            .parse::<u64>()
            .expect("bytes number"),
        bytes.len() as u64,
        "job_done byte count: {done}"
    );
    assert_eq!(
        std::fs::read(out.join("legacy-src.bin")).expect("received file"),
        bytes,
        "the payload must be byte-identical over the legacy protocol"
    );
    daemon.kill();
}

/// Run the real `ak-cli send` subprocess against `addr`, pining `fp`, and
/// read it to its last line: these tests read what the send said.
fn run_send(id_dir: &Path, src: &Path, addr: SocketAddr, fp: &Fingerprint) -> RunOutcome {
    let dir_text = id_dir.to_string_lossy().into_owned();
    let src_text = src.to_string_lossy().into_owned();
    let addr_text = addr.to_string();
    let fp_text = fp.to_hex();
    let mut sent = run_cli(
        "send",
        &[
            "send",
            &src_text,
            "--to",
            &addr_text,
            "--fp",
            &fp_text,
            "--id-dir",
            &dir_text,
            "--timeout",
            "30",
        ],
        Duration::from_secs(60),
        None,
    );
    sent.read_to_end();
    sent
}

// ---- passing tests: sender-side admission against real receivers ------------

/// Test 1 — the complete sender-side admission path over a real process
/// boundary: a Ready relation in the sender's identity directory drives
/// `ak-cli send` onto the on-channel admission handshake. The real
/// receiver (in-process `receive_on_channel`) grants; the decider must
/// see EXACTLY the journal-derived context — the code group in the frozen
/// `code_group_wire_form`, the pinned registry identity and the pairing
/// id — and the payload must land byte-identical.
///
/// Multi-thread flavor: `run_cli` blocks the test task synchronously, so
/// the receiver task needs the other workers to keep being polled while
/// the real subprocess talks to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_send_with_ready_relation_runs_admission_and_completes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tmp.path().join("out");
    std::fs::create_dir_all(&out).expect("out dir");

    let receiver =
        spawn_on_channel_receiver(out.clone(), Arc::new(|_| AdmissionDecision::Admit)).await;
    let identity = sender_identity_with_relation(tmp.path(), "granted", &receiver.peer_public_key);

    let src = tmp.path().join("admission-src.bin");
    let bytes = payload(128 * 1024);
    std::fs::write(&src, &bytes).expect("write source file");

    let sent = run_send(&identity.id_dir, &src, receiver.addr, &receiver.fingerprint);
    assert!(
        sent.success,
        "send failed:\nstdout:\n{}\nstderr:\n{}\n{}",
        redact(&sent.stdout),
        redact(&sent.stderr),
        sent.report()
    );
    // The send announced the relation-driven path before connecting.
    assert!(
        sent.stdout.contains("requesting scheduler admission"),
        "the relation lookup must be observable:\n{}",
        redact(&sent.stdout)
    );

    let report = tokio::time::timeout(Duration::from_secs(10), receiver.task)
        .await
        .expect("receiver settles")
        .expect("receiver task joinable")
        .expect("receive completes");
    assert_eq!(report.files, 1);
    assert_eq!(
        std::fs::read(out.join("admission-src.bin")).expect("received file"),
        bytes,
        "the payload must be byte-identical"
    );

    // The decider saw exactly the journal-derived admission context.
    let requests = receiver.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "exactly one TaskOpen: {requests:?}");
    assert_eq!(
        requests[0],
        AdmissionRequest {
            group: ak_session::runtime::code_group_wire_form(&identity.code_id),
            group_registry: identity.registry_id,
            pairing_id: identity.pairing_id,
        },
        "the wire context is the Ready relation's own identity"
    );
}

/// Test 2 — an admission denial (receiver queue/serial constraints) is a
/// terminal BUSY error: bounded retry copy per scheduler.md §7, the send
/// exits non-zero, EXACTLY one TaskOpen reached the peer (no silent
/// retry loop), and no file landed. (Multi-thread flavor for the same
/// reason as test 1.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_send_admission_denied_reports_busy_without_silent_retry() {
    for (tag, reason, word) in [
        ("capacity", ak_wire::AdmissionReason::Capacity, "capacity"),
        (
            "serial-wait",
            ak_wire::AdmissionReason::SerialWait,
            "serial_wait",
        ),
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out = tmp.path().join("out");
        std::fs::create_dir_all(&out).expect("out dir");

        let receiver = spawn_on_channel_receiver(
            out.clone(),
            Arc::new(move |_| AdmissionDecision::Deny(reason)),
        )
        .await;
        let identity = sender_identity_with_relation(tmp.path(), tag, &receiver.peer_public_key);

        let src = tmp.path().join("busy-src.bin");
        std::fs::write(&src, payload(16 * 1024)).expect("write source file");

        let sent = run_send(&identity.id_dir, &src, receiver.addr, &receiver.fingerprint);
        assert!(
            !sent.success,
            "{tag}: a denied admission must fail the send"
        );
        let err_text = format!("{}\n{}", redact(&sent.stderr), redact(&sent.stdout));
        assert!(
            err_text.contains("BUSY"),
            "{tag}: the denial must read as BUSY:\n{err_text}"
        );
        assert!(
            err_text.contains(word),
            "{tag}: the denial names its reason ({word}):\n{err_text}"
        );

        // Exactly one TaskOpen was decided — the engine's bounded
        // StalePermit resubmits never apply to capacity/serial_wait, and
        // the CLI must not loop the attempt either.
        let requests = receiver.requests.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            1,
            "{tag}: exactly one TaskOpen may reach the peer"
        );

        // The denied receiver call settles with the same reason and no
        // file ever landed.
        let err = tokio::time::timeout(Duration::from_secs(10), receiver.task)
            .await
            .expect("receiver settles")
            .expect("receiver task joinable")
            .expect_err("a denied receive fails");
        assert!(
            matches!(
                err,
                ak_engine::EngineError::AdmissionDenied { reason: denied } if denied == reason
            ),
            "{tag}: receiver-side denial mirrors the wire reason: {err:?}"
        );
        assert_eq!(
            std::fs::read_dir(&out).expect("out dir").count(),
            0,
            "{tag}: nothing may land from a denied task"
        );
    }
}

// ---- daemon-matrix tests (wave-27 daemon-side admission dependency) ---------

/// One code created by the owner identity (`invite create` subprocess):
/// its bearer display form (the redeem input).
struct CreatedCode {
    display: String,
}

fn parse_created_code(stdout: &str) -> Result<CreatedCode, String> {
    stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("AKI1-"))
        .map(|rest| CreatedCode {
            display: format!("AKI1-{rest}"),
        })
        .ok_or_else(|| "its output names no AKI1- code line".to_string())
}

/// The code an `invite create` named, for the chain. A create that ended
/// badly is the panic — on the thread that holds the chain, with how it
/// ended and one freeze of the create next to the chain's — and so is one
/// that ended well and named no code. The code is read once from what the
/// pipes gave when the exit was seen and, when that names none, again from
/// the frozen create: it can be the last line still in the pipe at that
/// moment. The raw code is for parsing; a failure shows the redacted
/// render only (plan of 2026-11-28, round 23, section F).
fn created_code(run: RunOutcome) -> CreatedCode {
    if !run.success {
        panic!(
            "invite create failed ({}):\n{}",
            run.class(),
            run.frozen_next_to(&[]).render()
        );
    }
    if let Ok(code) = parse_created_code(&run.stdout) {
        return code;
    }
    let frozen = run.frozen_next_to(&[]);
    let again = frozen
        .process(run.name())
        .and_then(|create| parse_created_code(&create.out_text()).ok());
    again.unwrap_or_else(|| {
        panic!(
            "invite create ended well but its output names no AKI1- code line:\n{}",
            frozen.render()
        )
    })
}

/// An exit status with `code`, for a log a test states by hand: a real
/// process is run for it.
fn exit_status(code: i32) -> std::process::ExitStatus {
    let mut command = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" });
    if cfg!(windows) {
        command.args(["/C", "exit", &code.to_string()]);
    } else {
        command.args(["-c", &format!("exit {code}")]);
    }
    command.status().expect("a process to exit with the code")
}

// ---- calibration of the capture (plan of 2026-11-28, round 23, section F) --

/// The pairing the calibration asks the registry about: synthetic, not
/// zero, and in no database.
const CALIBRATION_PAIRING: [u8; 16] = [0xA5; 16];

/// The alias the calibration's lookup of the database goes under.
const CALIBRATION_ALIAS: &str = "calibration";

/// How long a calibration may take: from before its first connection to
/// its verdict.
const CALIBRATION_WINDOW: Duration = Duration::from_secs(10);

/// The calibration's window, made by the test's thread before anything is
/// connected: one start, one deadline. Every wait of the calibration uses
/// what is left of it, and a piece of evidence counts only when it was
/// observed inside it.
#[derive(Clone, Copy, Debug)]
struct Window {
    started: Instant,
    deadline: Instant,
}

impl Window {
    fn open(for_: Duration) -> Window {
        let started = common::report::clock_now();
        Window {
            started,
            deadline: started + for_,
        }
    }

    /// Whether `at` is inside the window: from its start, before its
    /// deadline.
    fn holds(&self, at: Instant) -> bool {
        at >= self.started && at < self.deadline
    }

    /// What is left of the window now — on the clock a test may hold, as
    /// the start was.
    fn left(&self) -> Duration {
        self.deadline
            .saturating_duration_since(common::report::clock_now())
    }

    /// `at` in milliseconds since the window started, for a report.
    fn since(&self, at: Instant) -> u128 {
        at.saturating_duration_since(self.started).as_millis()
    }
}

/// Where a calibration has got to, for a test that holds its steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibrationStep {
    /// The connection is made; nothing is sent yet.
    Connected,
    /// The plane is subscribed; the Prepared is about to be sent.
    AboutToSend,
    /// The registry took the Prepared.
    Sent,
    /// The first reading of the answer ran out at the window's deadline;
    /// the short look behind the deadline begins (round 26, review 24's
    /// R2-06).
    LookingBack,
}

/// What a test puts between the steps of a calibration.
type CalibrationHook = Box<dyn FnMut(CalibrationStep)>;

thread_local! {
    /// What this thread's calibrations tell about each step while a test
    /// holds them; `None` is nothing.
    static CALIBRATION_STEP: std::cell::RefCell<Option<CalibrationHook>> =
        const { std::cell::RefCell::new(None) };

    /// How many Prepared the calibrations of this thread handed over.
    static CALIBRATION_SENDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Has the calibrations of this thread report each step to `hook`, until
/// the guard is dropped (a test's fixture: a connection or a send that is
/// slow).
pub fn on_calibration_step(hook: impl FnMut(CalibrationStep) + 'static) -> impl Drop {
    struct Set;
    impl Drop for Set {
        fn drop(&mut self) {
            CALIBRATION_STEP.with(|slot| *slot.borrow_mut() = None);
        }
    }
    CALIBRATION_STEP.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    Set
}

/// How many Prepared the calibrations of this thread handed over.
pub fn calibration_sends() -> u32 {
    CALIBRATION_SENDS.with(std::cell::Cell::get)
}

fn calibration_step(step: CalibrationStep) {
    if step == CalibrationStep::Sent {
        CALIBRATION_SENDS.with(|sends| sends.set(sends.get() + 1));
    }
    CALIBRATION_STEP.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(step);
        }
    });
}

/// The places of a calibration that wait inside the future the window's
/// budget surrounds, where a test can hold it (round 26, review 24's
/// R2-06): the budget is spent while the calibration is held there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibrationGate {
    /// Inside the connection.
    Connect,
    /// Inside the send of the Prepared.
    Send,
    /// In front of the first reading of the answer.
    Answer,
}

const GATES: [CalibrationGate; 3] = [
    CalibrationGate::Connect,
    CalibrationGate::Send,
    CalibrationGate::Answer,
];

/// A gate a test holds: the calibration that reaches it waits until the
/// test lets it go — or is cancelled by the window's budget running out,
/// which leaves nothing behind.
#[derive(Clone)]
pub struct HeldGate {
    let_go: Arc<std::sync::atomic::AtomicBool>,
    tell: Arc<tokio::sync::Notify>,
}

impl HeldGate {
    /// Let the calibration go.
    pub fn release(&self) {
        self.let_go.store(true, std::sync::atomic::Ordering::SeqCst);
        self.tell.notify_one();
    }

    /// Whether the calibration was let go.
    pub fn released(&self) -> bool {
        self.let_go.load(std::sync::atomic::Ordering::SeqCst)
    }
}

thread_local! {
    /// The gates this thread's calibrations wait at while a test holds
    /// them; a place that is `None` is not held.
    static CALIBRATION_GATES: std::cell::RefCell<[Option<HeldGate>; 3]> =
        const { std::cell::RefCell::new([const { None }; 3]) };
}

/// Has the calibrations of this thread wait at `gate` — inside the future
/// the window's budget surrounds — until the test calls `release` on what
/// comes back, until the guard is dropped (a test's fixture). The wait can
/// be cancelled: when the budget runs out the future is dropped, and
/// letting the gate go afterwards starts nothing.
pub fn hold_calibration_at(gate: CalibrationGate) -> (HeldGate, impl Drop) {
    struct Set(usize);
    impl Drop for Set {
        fn drop(&mut self) {
            CALIBRATION_GATES.with(|slot| slot.borrow_mut()[self.0] = None);
        }
    }
    let held = HeldGate {
        let_go: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        tell: Arc::new(tokio::sync::Notify::new()),
    };
    let at = GATES
        .iter()
        .position(|place| *place == gate)
        .expect("a gate");
    CALIBRATION_GATES.with(|slot| slot.borrow_mut()[at] = Some(held.clone()));
    (held, Set(at))
}

/// Wait at `gate` for as long as a test holds it; over at once when none
/// does.
async fn wait_at(gate: CalibrationGate) {
    let at = GATES
        .iter()
        .position(|place| *place == gate)
        .expect("a gate");
    let Some(held) = CALIBRATION_GATES.with(|slot| slot.borrow()[at].clone()) else {
        return;
    };
    loop {
        // Asked first, then the flag read: a release in between is not missed.
        let told = held.tell.notified();
        if held.released() {
            return;
        }
        told.await;
    }
}

/// One frame of the calibration's plane, behind the gate a test may hold
/// in front of the first reading of the answer.
async fn take_a_frame(
    plane: &mut tokio::sync::mpsc::Receiver<ak_signal::protocol_v2::CtrlMessage>,
) -> Option<ak_signal::protocol_v2::CtrlMessage> {
    wait_at(CalibrationGate::Answer).await;
    plane.recv().await
}

/// What the calibration says when its window ends around its connection
/// and its send (review 23): nothing is started or handed over late.
const WINDOW_ENDED_CONNECTING: &str =
    "the window ended before the connection was made: the Prepared was not sent";
const WINDOW_ENDED_BEHIND_CONNECTION: &str =
    "the window ended behind the connection: the Prepared was not sent";
const WINDOW_ENDED_BEFORE_SEND: &str =
    "the window ended before the Prepared was sent: it was not handed over";
const WINDOW_ENDED_SENDING: &str =
    "the window ended while the Prepared was being sent: it was not handed over";

/// A step of the calibration that failed before its evidence could be
/// looked for. The error's text is redacted.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stage {
    /// The calibration identity could not reach this registry.
    Reach(String),
    /// The Prepared for the synthetic pairing could not be sent.
    Send(String),
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stage::Reach(error) => write!(
                f,
                "the calibration identity could not reach the registry: {error}"
            ),
            Stage::Send(error) => write!(
                f,
                "the Prepared for the calibration pairing could not be sent: {error}"
            ),
        }
    }
}

/// One piece of evidence with the moment it was observed, or finished.
#[derive(Clone)]
struct Seen<T> {
    value: T,
    at: Instant,
}

/// The calibration's four pieces of evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Piece {
    /// The registry's decision line for the calibration pairing (a DEBUG line).
    DecisionLine,
    /// The notice enqueued to the calibration device (a DEBUG line).
    NoticeLine,
    /// The pairing-scoped `unavailable` for the calibration object, taken
    /// by the calibration client.
    AnswerTaken,
    /// A normal zero-row lookup of the calibration alias in this
    /// instance's database.
    ZeroRowSnapshot,
}

impl Piece {
    fn name(self) -> &'static str {
        match self {
            Piece::DecisionLine => "the registry's decision line for the calibration pairing",
            Piece::NoticeLine => "the notice enqueued to the calibration device",
            Piece::AnswerTaken => {
                "the `unavailable` the calibration client took for the calibration object"
            }
            Piece::ZeroRowSnapshot => {
                "the zero-row lookup of the calibration alias in this registry's database"
            }
        }
    }
}

/// What the calibration collected on one registry instance, in one window.
#[derive(Clone)]
struct Calibration {
    window: Window,
    /// The calibration device's first four bytes, as the notice line names
    /// it.
    device: [u8; 4],
    /// The registry's stderr as the worker read it last, and when.
    registry_err: Seen<Vec<String>>,
    /// When the decision line was first seen on the registry's stderr.
    decision: Option<Instant>,
    /// When the notice line was first seen on the registry's stderr.
    notice: Option<Instant>,
    /// What the calibration client took off the wire for the synthetic
    /// pairing, and when.
    taken: Option<Seen<ak_signal::protocol_v2::CtrlMessage>>,
    /// The read of this instance's database for the calibration alias:
    /// what it said, and when it had ended.
    snapshot: Option<Seen<Result<TimedSnapshot, SnapshotFailure>>>,
    /// The step that failed before the pieces could be looked for.
    stage: Option<Stage>,
}

/// Why one piece of the calibration's evidence cannot count.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Missing {
    /// A step failed before the pieces could be looked for.
    Stage(Stage),
    /// Not observed.
    NotSeen(Piece),
    /// Observed, but after the window had closed.
    Late(Piece),
    /// Taken, but not a pairing-scoped `unavailable` for the calibration
    /// object.
    AnotherAnswer,
    /// The read of the database is no normal zero-row lookup for the
    /// calibration alias: why.
    Lookup(String),
    /// The four are in time, but the verdict came after the window had
    /// closed.
    VerdictLate,
}

impl Missing {
    fn describe(&self) -> String {
        match self {
            Missing::Stage(stage) => format!("a step failed: {stage}"),
            Missing::NotSeen(piece) => format!("{} was not observed", piece.name()),
            Missing::Late(piece) => {
                format!(
                    "{} was observed only after the window had closed",
                    piece.name()
                )
            }
            Missing::AnotherAnswer => "what the calibration client took is no \
                 pairing-scoped `unavailable` for the calibration object"
                .to_string(),
            Missing::Lookup(why) => {
                format!("{} cannot count: {why}", Piece::ZeroRowSnapshot.name())
            }
            Missing::VerdictLate => "the verdict came only after the window had closed".to_string(),
        }
    }
}

/// Why the calibration is red: exactly what cannot count, and nothing
/// else.
#[derive(Debug, PartialEq, Eq)]
struct CalibrationFailure {
    missing: Vec<Missing>,
}

impl std::fmt::Display for CalibrationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for missing in &self.missing {
            writeln!(f, "{}", missing.describe())?;
        }
        Ok(())
    }
}

/// Which of the registry's two calibration lines are among `lines`: the
/// decision for the synthetic pairing, and the notice enqueued to the
/// calibration device.
fn calibration_lines_in(lines: &[TimedLine], device: &[u8; 4]) -> (bool, bool) {
    let prefix = hex_of(&CALIBRATION_PAIRING[..4]);
    let device = hex_of(device);
    let decision = lines.iter().any(|line| {
        line.text.contains(&format!(
            "answered unavailable: no transaction to prepare (pairing {prefix})"
        ))
    });
    let notice = lines.iter().any(|line| {
        line.text.contains(&format!("pairing {prefix} notice "))
            && line.text.contains(&format!(" to the requester {device}: "))
            && line.text.contains("; enqueued")
    });
    (decision, notice)
}

/// Whether the read says, by structure, what a normal zero-row lookup says:
/// `ok` is true, the transactions table is there, and the alias has
/// exactly one lookup, with `matches` 0 and a JSON `null` row. Else why
/// it does not — which is never "no such transaction".
fn zero_row_lookup(
    read: &Seen<Result<TimedSnapshot, SnapshotFailure>>,
    alias: &str,
) -> Result<(), String> {
    let snapshot = match &read.value {
        Ok(snapshot) => snapshot,
        Err(failure) => return Err(failure.report()),
    };
    let members = json_members(&snapshot.text).ok_or("the output is not one JSON object")?;
    let member = |name: &str| {
        members
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    if member("ok") != Some("true") {
        return Err(format!("`ok` is {}", member("ok").unwrap_or("not there")));
    }
    match member("pairing_transactions").and_then(json_members) {
        Some(transactions)
            if transactions
                .iter()
                .any(|(key, value)| key == "present" && value == "false") =>
        {
            return Err("the transactions table is not there to look in".to_string());
        }
        None => return Err("the snapshot says nothing of the transactions table".to_string()),
        Some(_) => {}
    }
    let lookups = member("about")
        .and_then(json_elements)
        .ok_or("the snapshot has no lookups")?;
    let wanted = format!("\"{alias}\"");
    let mine: Vec<&String> = lookups
        .iter()
        .filter(|raw| {
            json_members(raw).is_some_and(|fields| {
                fields
                    .iter()
                    .any(|(key, value)| key == "alias" && *value == wanted)
            })
        })
        .collect();
    let [mine] = mine.as_slice() else {
        return Err(match mine.len() {
            0 => format!("no lookup for the alias {alias:?}"),
            _ => format!("{} lookups for the alias {alias:?}", mine.len()),
        });
    };
    let fields = json_members(mine).expect("a lookup is an object");
    let field = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    // Both have to be said: a lookup that is silent on either is no
    // zero-row lookup (plan of 2026-11-29, the second supplementary plan).
    match field("matches") {
        Some("0") => {}
        Some(value) => return Err(format!("the lookup names {value} row(s)")),
        None => {
            return Err("the lookup does not say how many rows it names".to_string());
        }
    }
    match field("row") {
        Some("null") => {}
        Some(_) => return Err("the lookup prints a row".to_string()),
        None => return Err("the lookup does not say whether it prints a row".to_string()),
    }
    Ok(())
}

/// Whether the calibration proves that this registry's decisions are being
/// captured — decided by the thread that holds the chain, at `decided_at`.
/// Four pieces of evidence must have been observed inside the calibration's
/// window: the registry's decision line, the notice enqueued to the
/// calibration device, the `unavailable` the calibration client took, and a
/// normal zero-row lookup in this instance's database; and the verdict
/// itself must be inside the window too. Anything else is red, and the
/// failure says exactly what cannot count — also the lines of another
/// registry instance, which hold none of this one's.
fn calibration_verdict(
    calibration: &Calibration,
    decided_at: Instant,
) -> Result<(), CalibrationFailure> {
    use ak_signal::protocol_v2::{CtrlMessage, ErrorScope, PAIR_UNAVAILABLE};
    if let Some(stage) = &calibration.stage {
        return Err(CalibrationFailure {
            missing: vec![Missing::Stage(stage.clone())],
        });
    }
    let window = calibration.window;
    let mut missing = Vec::new();
    let in_time = |missing: &mut Vec<Missing>, piece: Piece, at: Instant| {
        if !window.holds(at) {
            missing.push(Missing::Late(piece));
        }
    };
    match calibration.decision {
        Some(at) => in_time(&mut missing, Piece::DecisionLine, at),
        None => missing.push(Missing::NotSeen(Piece::DecisionLine)),
    }
    match calibration.notice {
        Some(at) => in_time(&mut missing, Piece::NoticeLine, at),
        None => missing.push(Missing::NotSeen(Piece::NoticeLine)),
    }
    match &calibration.taken {
        Some(seen) => {
            in_time(&mut missing, Piece::AnswerTaken, seen.at);
            if !matches!(
                &seen.value,
                CtrlMessage::PairError {
                    scope: ErrorScope::Pairing,
                    object_id,
                    code: PAIR_UNAVAILABLE,
                    ..
                } if *object_id == CALIBRATION_PAIRING
            ) {
                missing.push(Missing::AnotherAnswer);
            }
        }
        None => missing.push(Missing::NotSeen(Piece::AnswerTaken)),
    }
    match &calibration.snapshot {
        Some(seen) => {
            in_time(&mut missing, Piece::ZeroRowSnapshot, seen.at);
            if let Err(why) = zero_row_lookup(seen, CALIBRATION_ALIAS) {
                missing.push(Missing::Lookup(why));
            }
        }
        None => missing.push(Missing::Lookup("the database was not read".to_string())),
    }
    if !window.holds(decided_at) {
        missing.push(Missing::VerdictLate);
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(CalibrationFailure { missing })
    }
}

impl Calibration {
    /// What the calibration saw, for a report: when each piece was
    /// observed, the step that failed, what the database said and what the
    /// registry's stderr held — all redacted.
    fn describe(&self) -> String {
        let window = self.window;
        let when = |at: Instant| {
            format!(
                "+{} ms{}",
                window.since(at),
                if window.holds(at) {
                    ""
                } else {
                    " (after the window)"
                }
            )
        };
        let mut text = format!(
            "the calibration's window is {} ms long\n",
            (window.deadline - window.started).as_millis()
        );
        if let Some(stage) = &self.stage {
            text.push_str(&format!("the step that failed: {stage}\n"));
        }
        for (piece, at) in [
            (Piece::DecisionLine, self.decision),
            (Piece::NoticeLine, self.notice),
            (Piece::AnswerTaken, self.taken.as_ref().map(|seen| seen.at)),
            (
                Piece::ZeroRowSnapshot,
                self.snapshot.as_ref().map(|seen| seen.at),
            ),
        ] {
            text.push_str(&match at {
                Some(at) => format!("{} observed at {}\n", piece.name(), when(at)),
                None => format!("{} not observed\n", piece.name()),
            });
        }
        if let Some(seen) = &self.snapshot {
            let said = match &seen.value {
                Ok(snapshot) => {
                    format!("{}\n{}", snapshot.text, snapshot.stages.describe())
                }
                Err(failure) => failure.report(),
            };
            text.push_str(&format!("the database said: {}\n", redact(&said)));
        }
        text.push_str(&format!(
            "the registry's stderr as read at {}:\n{}\n",
            when(self.registry_err.at),
            redact(&self.registry_err.value.join("\n"))
        ));
        text
    }
}

/// Read the registry's stderr once: the same read decides both DEBUG
/// lines and is what a report quotes.
fn read_calibration_lines(registry: &RegistryProc, calibration: &mut Calibration) {
    let lines = registry.proc.stdout.lines_of(Stream::Stderr);
    let now = Instant::now();
    let (decision, notice) = calibration_lines_in(&lines, &calibration.device);
    if decision && calibration.decision.is_none() {
        calibration.decision = Some(now);
    }
    if notice && calibration.notice.is_none() {
        calibration.notice = Some(now);
    }
    calibration.registry_err = Seen {
        value: lines.into_iter().map(|line| line.text).collect(),
        at: now,
    };
}

/// Send the calibration's Prepared for the synthetic pairing — the
/// registry's one certain exit for that. A failure comes back as the
/// stage, with the error redacted.
async fn send_calibration_prepared(
    client: &ak_session::pairing::RegistryClient,
) -> Result<(), Stage> {
    client
        .send_pair_prepared(CALIBRATION_PAIRING, [0x5A; 32], [0u8; 64])
        .await
        .map_err(|error| Stage::Send(redact(&error.to_string())))
}

/// Run the calibration on `registry`, inside `window`. It proves only that
/// this registry instance and this capture path work; a natural attempt is
/// aligned on its own lines.
///
/// A calibration identity connects to this registry's address and pin,
/// subscribes to the plane first, and sends a Prepared for a pairing that
/// is in no database. Then, each inside what is left of the window: the
/// answer it takes; the registry's two DEBUG lines — read from the same
/// stderr once the calibration's connection is closed, for the registry's
/// `disconnected` line comes behind them on the same pipe and seals the
/// reading; and one read of this instance's database for the calibration
/// alias. The worker returns what it collected; the thread that holds the
/// chain gives the verdict (`calibrate`).
async fn collect_calibration(registry: &RegistryProc, window: Window) -> Calibration {
    let key = DeviceKeyPair::generate();
    let device: [u8; 4] = key.public_key()[..4].try_into().expect("four bytes");
    let mut calibration = Calibration {
        window,
        device,
        registry_err: Seen {
            value: Vec::new(),
            at: Instant::now(),
        },
        decision: None,
        notice: None,
        taken: None,
        snapshot: None,
        stage: None,
    };
    read_calibration_lines(registry, &mut calibration);
    let mut registry_id = [0u8; 32];
    for (index, slot) in registry_id.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&registry.fp_hex[index * 2..index * 2 + 2], 16)
            .expect("the registry's pin is hex");
    }
    // One absolute deadline for it all (review 23): the connection, the
    // subscription, the send, the answer, the seal, the read and the
    // verdict each take what is left of the window, and the clock is read
    // again whenever an asynchronous step has come back.
    let connected = tokio::time::timeout(window.left(), async {
        // A test may hold the connection here, inside the budget (round 26).
        wait_at(CalibrationGate::Connect).await;
        ak_session::pairing::RegistryClient::connect(
            registry.addr,
            registry_id,
            &key,
            "calibration",
        )
        .await
    })
    .await;
    let client = match connected {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => {
            // No panic here: this is the calibration's own thread, which
            // holds no process. The verdict and the report come from the
            // thread that holds the chain.
            calibration.stage = Some(Stage::Reach(redact(&error.to_string())));
            return calibration;
        }
        Err(_) => {
            calibration.stage = Some(Stage::Reach(WINDOW_ENDED_CONNECTING.to_string()));
            return calibration;
        }
    };
    calibration_step(CalibrationStep::Connected);
    // Back — but inside the window? A connection that came back after the
    // deadline starts nothing.
    if window.left().is_zero() {
        calibration.stage = Some(Stage::Reach(WINDOW_ENDED_BEHIND_CONNECTION.to_string()));
        return calibration;
    }
    let mut plane = client.subscribe_plane();
    calibration_step(CalibrationStep::AboutToSend);
    if window.left().is_zero() {
        calibration.stage = Some(Stage::Reach(WINDOW_ENDED_BEFORE_SEND.to_string()));
        return calibration;
    }
    let sent = match tokio::time::timeout(window.left(), async {
        // A test may hold the send here, inside the budget (round 26).
        wait_at(CalibrationGate::Send).await;
        send_calibration_prepared(&client).await
    })
    .await
    {
        Ok(Ok(())) => {
            calibration_step(CalibrationStep::Sent);
            Ok(())
        }
        Ok(Err(stage)) => Err(stage),
        // Not ended inside the window: dropped, and so not handed over later.
        Err(_) => Err(Stage::Reach(WINDOW_ENDED_SENDING.to_string())),
    };
    if let Err(stage) = sent {
        calibration.stage = Some(stage);
        return calibration;
    }
    // The answer, inside what is left of the window. One that comes only
    // behind the deadline is still recorded — with the moment it came, so
    // the verdict says it is late — and is not looked away (review 23); the
    // look behind the deadline is short and bounded.
    calibration.taken = match tokio::time::timeout(window.left(), take_a_frame(&mut plane)).await {
        Ok(Some(value)) => Some(Seen {
            value,
            at: Instant::now(),
        }),
        Ok(None) => None,
        Err(_) => {
            // The step is told, so that a test holding the first reading
            // can let the answer go as the look begins (round 26).
            calibration_step(CalibrationStep::LookingBack);
            tokio::time::timeout(Duration::from_millis(100), take_a_frame(&mut plane))
                .await
                .ok()
                .flatten()
                .map(|value| Seen {
                    value,
                    at: Instant::now(),
                })
        }
    };
    // The calibration is done with its connection. Closed, the registry
    // logs the device's `disconnected` — behind the two DEBUG lines it
    // wrote for this request, on the same pipe: when that line is read,
    // the two are in, or they were never written.
    client.close().await;
    let disconnected = format!("v2 device {} disconnected", hex_of(&device));
    loop {
        read_calibration_lines(registry, &mut calibration);
        let sealed = calibration
            .registry_err
            .value
            .iter()
            .any(|line| line.contains(&disconnected));
        if (calibration.decision.is_some() && calibration.notice.is_some()) || sealed {
            break;
        }
        let left = window.left();
        if left.is_zero() {
            break;
        }
        tokio::time::sleep(left.min(Duration::from_millis(10))).await;
    }
    // The one read of the database, bound by the window's deadline: when
    // that has passed, the interpreter is killed and the read says so.
    let snapshot = registry_snapshot_about_until(
        &registry.db,
        &[(
            CALIBRATION_ALIAS,
            CALIBRATION_PAIRING[..4].try_into().expect("four bytes"),
        )],
        window.deadline,
    );
    calibration.snapshot = Some(Seen {
        value: snapshot,
        at: Instant::now(),
    });
    calibration
}

/// Run the calibration on `registry` on a thread of its own (the chain
/// fixture is synchronous) and demand that it passes: the window is made
/// here, before anything is connected, and the verdict is given here, by
/// the thread that holds the chain. A red calibration is the panic, with
/// what cannot count, what the calibration saw and the chain's report.
fn calibrate(registry: &RegistryProc) {
    let window = Window::open(CALIBRATION_WINDOW);
    let collected = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Runtime::new()
                    .expect("a runtime for the calibration")
                    .block_on(collect_calibration(registry, window))
            })
            .join()
    });
    let calibration = collected.unwrap_or_else(|_| {
        panic!(
            "the calibration on this registry is red: its worker failed; {}",
            live_report()
        )
    });
    if let Err(failure) = calibration_verdict(&calibration, Instant::now()) {
        panic!(
            "the calibration on this registry is red:\n{failure}\n{}{}",
            calibration.describe(),
            live_report()
        );
    }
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

/// A snapshot as the script prints one for a normal zero-row lookup.
const ZERO_ROWS: &str = "{\"about\": [{\"alias\": \"calibration\", \"matches\": 0, \"row\": null}], \
     \"invite_codes\": {\"by_state\": {}, \"row_detail\": [], \"rows\": 0, \"truncated\": false}, \
     \"ok\": true, \"pairing_relations\": {\"rows\": 0}, \
     \"pairing_transactions\": {\"by_state\": {}, \"row_detail\": [], \"rows\": 0, \"truncated\": false}}";

/// Plan of 2026-11-28 (round 23, section F): the verdict is red whenever a
/// piece of its evidence cannot count — not seen, seen after the window,
/// another answer, a read that is no normal zero-row lookup, a step that
/// failed — and the failure names exactly what cannot count. The pieces
/// are placed by hand on one window's clock.
#[test]
fn the_calibration_is_red_without_any_of_its_four_parts() {
    use ak_signal::protocol_v2::{CtrlMessage, ErrorScope, PAIR_UNAVAILABLE};
    let started = Instant::now();
    let window = Window {
        started,
        deadline: started + Duration::from_secs(10),
    };
    let at = |ms: u64| started + Duration::from_millis(ms);
    let device = [0x11u8; 4];
    let prefix = hex_of(&CALIBRATION_PAIRING[..4]);
    let decision_line = format!(
        "[.. DEBUG ak_signal::server_v2::engine::pairing] prepared from 1a2b3c4d \
         answered unavailable: no transaction to prepare (pairing {prefix})"
    );
    let notice_line = format!(
        "[.. DEBUG ak_signal::server_v2::engine] pairing {prefix} notice 1 to the requester {}: \
         prepared answered unavailable: no transaction on record; enqueued (connection 1)",
        hex_of(&device)
    );
    let answer = || Seen {
        value: CtrlMessage::PairError {
            request_id: [0u8; 16],
            scope: ErrorScope::Pairing,
            object_id: CALIBRATION_PAIRING,
            code: PAIR_UNAVAILABLE,
            retry_after_ms: 0,
        },
        at: at(100),
    };
    let read = |text: &str| Seen {
        value: Ok(TimedSnapshot {
            text: text.to_string(),
            started: at(150),
            ended: at(250),
            stages: SnapshotStages::nothing_at(at(150)),
        }),
        at: at(250),
    };
    let whole = Calibration {
        window,
        device,
        registry_err: Seen {
            value: vec![decision_line.clone(), notice_line.clone()],
            at: at(120),
        },
        decision: Some(at(110)),
        notice: Some(at(120)),
        taken: Some(answer()),
        snapshot: Some(read(ZERO_ROWS)),
        stage: None,
    };
    let verdict = |calibration: &Calibration| calibration_verdict(calibration, at(300));
    let red = |missing: Vec<Missing>| Err(CalibrationFailure { missing });
    assert_eq!(verdict(&whole), Ok(()));

    // Each piece on its own: named, and nothing else. The first of two
    // tables — built, and (review 23 found) once built and not run behind
    // the second one's name.
    let mut pieces: Vec<(&str, Calibration, Vec<Missing>)> = Vec::new();
    let mut broken = whole.clone();
    broken.decision = None;
    pieces.push((
        "no decision line",
        broken,
        vec![Missing::NotSeen(Piece::DecisionLine)],
    ));
    let mut broken = whole.clone();
    broken.notice = None;
    pieces.push((
        "no notice",
        broken,
        vec![Missing::NotSeen(Piece::NoticeLine)],
    ));
    let mut broken = whole.clone();
    broken.taken = None;
    pieces.push((
        "the client took nothing",
        broken,
        vec![Missing::NotSeen(Piece::AnswerTaken)],
    ));
    let mut broken = whole.clone();
    broken.snapshot = None;
    pieces.push((
        "the database was not read",
        broken,
        vec![Missing::Lookup("the database was not read".to_string())],
    ));
    // The lines of another registry instance: none of this one's — the raw
    // line through the reader says so before the case is built.
    let other_instance = "v2 registry server listening on tls 127.0.0.1:9";
    assert_eq!(
        calibration_lines_in(
            &[TimedLine::read_at(at(50), other_instance.to_string())],
            &device,
        ),
        (false, false),
        "another instance's line is no decision and no notice"
    );
    let mut broken = whole.clone();
    broken.registry_err = Seen {
        value: vec![other_instance.to_string()],
        at: at(50),
    };
    broken.decision = None;
    broken.notice = None;
    pieces.push((
        "another instance's log",
        broken,
        vec![
            Missing::NotSeen(Piece::DecisionLine),
            Missing::NotSeen(Piece::NoticeLine),
        ],
    ));
    // A notice to another device, and a dropped notice: not enqueued to the
    // calibration device — the raw line through the reader says so.
    let to_another = format!(
        "pairing {prefix} notice 1 to the requester 22222222: prepared answered \
         unavailable: no transaction on record; enqueued (connection 1)"
    );
    assert_eq!(
        calibration_lines_in(&[TimedLine::read_at(at(120), to_another.clone())], &device),
        (false, false),
        "a notice to another device is no notice line"
    );
    let mut broken = whole.clone();
    broken.notice = None;
    broken.registry_err = Seen {
        value: vec![decision_line.clone(), to_another],
        at: at(120),
    };
    pieces.push((
        "a notice to another device",
        broken,
        vec![Missing::NotSeen(Piece::NoticeLine)],
    ));
    let (decision, notice) = calibration_lines_in(
        &[TimedLine::read_at(
            at(1),
            format!(
                "pairing {prefix} notice 1 to the requester {}: prepared answered unavailable: \
                 no transaction on record; dropped: the device is offline",
                hex_of(&device)
            ),
        )],
        &device,
    );
    assert_eq!(
        (decision, notice),
        (false, false),
        "a dropped notice is no notice line"
    );
    // Another pairing's answer.
    let mut broken = whole.clone();
    broken.taken = Some(Seen {
        value: CtrlMessage::PairError {
            request_id: [0u8; 16],
            scope: ErrorScope::Pairing,
            object_id: [0x5A; 16],
            code: PAIR_UNAVAILABLE,
            retry_after_ms: 0,
        },
        at: at(100),
    });
    pieces.push((
        "the client took another pairing's answer",
        broken,
        vec![Missing::AnotherAnswer],
    ));
    // Each piece after the window closed; the deadline itself is outside.
    for (name, piece, place) in [
        ("the decision line is late", Piece::DecisionLine, 0),
        ("the notice is late", Piece::NoticeLine, 1),
        ("the answer is late", Piece::AnswerTaken, 2),
        ("the database read is late", Piece::ZeroRowSnapshot, 3),
    ] {
        let mut broken = whole.clone();
        match place {
            0 => broken.decision = Some(window.deadline),
            1 => broken.notice = Some(window.deadline + Duration::from_millis(1)),
            2 => {
                broken.taken = Some(Seen {
                    at: window.deadline,
                    ..answer()
                })
            }
            _ => {
                broken.snapshot = Some(Seen {
                    at: window.deadline,
                    ..read(ZERO_ROWS)
                })
            }
        }
        pieces.push((name, broken, vec![Missing::Late(piece)]));
    }
    // The four are in time, but the verdict is not.
    assert_eq!(
        calibration_verdict(&whole, window.deadline),
        red(vec![Missing::VerdictLate])
    );
    // A step that failed: it alone is named, whatever else is there.
    assert_eq!(
        verdict(&Calibration {
            stage: Some(Stage::Reach("pinned TLS dial failed".to_string())),
            ..whole.clone()
        }),
        red(vec![Missing::Stage(Stage::Reach(
            "pinned TLS dial failed".to_string()
        ))])
    );
    // The second table: each way a read is no normal zero-row lookup.
    let one_row = ZERO_ROWS.replacen(
        "\"matches\": 0, \"row\": null",
        "\"matches\": 1, \"row\": {\"state\": \"aborted\"}",
        1,
    );
    // A lookup silent on either half is no zero-row lookup (plan of
    // 2026-11-29, the second supplementary plan): both have to be said.
    let no_count = ZERO_ROWS.replacen("\"matches\": 0, \"row\": null", "\"row\": null", 1);
    let no_row = ZERO_ROWS.replacen("\"matches\": 0, \"row\": null", "\"matches\": 0", 1);
    let lookups: Vec<(&str, &str, &str)> = vec![
        ("the database could not be read", "{\"ok\": false, \"error_kind\": \"missing\"}", "`ok` is false"),
        ("the transactions table is not there", "{\"ok\": true, \"pairing_transactions\": {\"present\": false}}", "the transactions table is not there to look in"),
        ("no lookups", "{\"ok\": true, \"pairing_transactions\": {\"rows\": 0}}", "the snapshot has no lookups"),
        ("another alias", "{\"ok\": true, \"pairing_transactions\": {\"rows\": 0}, \"about\": [{\"alias\": \"other\", \"matches\": 0, \"row\": null}]}", "no lookup for the alias \"calibration\""),
        ("one row", &one_row, "the lookup names 1 row(s)"),
        ("two lookups", "{\"ok\": true, \"pairing_transactions\": {\"rows\": 0}, \"about\": [{\"alias\": \"calibration\", \"matches\": 0, \"row\": null}, {\"alias\": \"calibration\", \"matches\": 0, \"row\": null}]}", "2 lookups for the alias \"calibration\""),
        ("the lookup does not say how many rows", &no_count, "the lookup does not say how many rows it names"),
        ("the lookup does not say whether it prints a row", &no_row, "the lookup does not say whether it prints a row"),
        ("not one object", "not json", "the output is not one JSON object"),
    ];
    // Both tables run, each case by its own name, and each missing set is
    // compared whole; the names run are compared too, so that a table
    // cannot be built and left behind again (review 23).
    let mut ran: Vec<&str> = Vec::new();
    let mut wrong: Vec<String> = Vec::new();
    for (name, broken, missing) in &pieces {
        ran.push(name);
        if verdict(broken) != red(missing.clone()) {
            wrong.push(format!("the pieces, {name}: not the missing set expected"));
        }
    }
    for (name, text, why) in &lookups {
        ran.push(name);
        let mut broken = whole.clone();
        broken.snapshot = Some(read(text));
        if verdict(&broken) != red(vec![Missing::Lookup(why.to_string())]) {
            wrong.push(format!("the lookups, {name}: not the missing set expected"));
        }
    }
    assert_eq!(
        ran,
        [
            "no decision line",
            "no notice",
            "the client took nothing",
            "the database was not read",
            "another instance's log",
            "a notice to another device",
            "the client took another pairing's answer",
            "the decision line is late",
            "the notice is late",
            "the answer is late",
            "the database read is late",
            "the database could not be read",
            "the transactions table is not there",
            "no lookups",
            "another alias",
            "one row",
            "two lookups",
            "the lookup does not say how many rows",
            "the lookup does not say whether it prints a row",
            "not one object",
        ],
        "the cases run, by name and in order"
    );
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    // A read that could not run to an end: its failure says why, and what
    // was timed before it was given up.
    let mut broken = whole.clone();
    let mut stages = SnapshotStages::begun();
    stages.spawned = Some(stages.started + Duration::from_millis(3));
    stages.opening = Some(stages.started + Duration::from_millis(4_000));
    stages.given_up = Some((
        stages.started + Duration::from_secs(10),
        Duration::from_millis(117),
    ));
    broken.snapshot = Some(Seen {
        value: Err(SnapshotFailure::TimedOut {
            cleanup: Duration::from_millis(117),
            stages: Box::new(stages),
        }),
        at: at(200),
    });
    let said = verdict(&broken).unwrap_err().to_string();
    assert!(
        said.contains("within its budget"),
        "the read's failure is the verdict's: {said}"
    );
    for seen in [
        "the interpreter started +3 ms",
        "the script's marker before opening the database was read +4000 ms",
        "the marker after closing it was read not observed",
        "both pipes were read not observed",
        "the deadline passed at +10000 ms",
        "took 117ms",
    ] {
        assert!(said.contains(seen), "{seen:?} is not in:\n{said}");
    }
    // The failure reads, and names what cannot count.
    let mut broken = whole.clone();
    broken.decision = None;
    let text = verdict(&broken).unwrap_err().to_string();
    assert!(
        text.contains("the registry's decision line for the calibration pairing was not observed"),
        "{text}"
    );
}

/// …and on a real registry whose DEBUG lines are not written: the answer
/// is taken, the database gives a normal zero row — both inside the
/// window — and exactly the two DEBUG lines are missing. Anything else
/// wrong, a connection that fails or a database that cannot be read, is
/// not this verdict.
#[tokio::test]
async fn the_calibration_on_a_real_registry_is_red_without_its_debug_lines() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let registry = RegistryProc::spawn_with_log(
        "quiet-registry",
        &server_dir,
        &tmp.path().join("registry.db"),
        "info",
    );
    let window = Window::open(CALIBRATION_WINDOW);
    let before = counts();
    let calibration = collect_calibration(&registry, window).await;
    let own = cost(before, counts());
    // A step that failed comes first: then nothing was read, and that is not
    // a count to check (seen in the baseline of 2026-11-29 on S).
    assert!(calibration.stage.is_none(), "{}", calibration.describe());
    assert_eq!(
        own,
        (0, 0, 1),
        "the calibration itself settles nothing, freezes nothing and reads the database once"
    );
    assert!(
        calibration
            .taken
            .as_ref()
            .is_some_and(|seen| window.holds(seen.at)),
        "{}",
        calibration.describe()
    );
    assert!(
        calibration.snapshot.as_ref().is_some_and(|seen| {
            window.holds(seen.at) && zero_row_lookup(seen, CALIBRATION_ALIAS).is_ok()
        }),
        "{}",
        calibration.describe()
    );
    assert_eq!(
        calibration_verdict(&calibration, Instant::now()),
        Err(CalibrationFailure {
            missing: vec![
                Missing::NotSeen(Piece::DecisionLine),
                Missing::NotSeen(Piece::NoticeLine),
            ]
        }),
        "{}",
        calibration.describe()
    );
    if let Ok(read) = &calibration.snapshot.as_ref().expect("read").value {
        eprintln!("t03 calibration (DEBUG off): {}", read.stages.describe());
    }
}

/// …and green on a real registry that writes its DEBUG lines: the four
/// pieces and the verdict, all inside one window. The times are printed
/// for the handoff.
#[tokio::test]
async fn the_calibration_on_a_real_registry_passes_inside_one_window() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let registry = RegistryProc::spawn(
        "calibrated-registry",
        &server_dir,
        &tmp.path().join("registry.db"),
    );
    let window = Window::open(CALIBRATION_WINDOW);
    // What the calibration itself cost this thread, apart from any report:
    // no settle, no freeze, and its one read of the database.
    let before = counts();
    let calibration = collect_calibration(&registry, window).await;
    let own = cost(before, counts());
    let decided_at = Instant::now();
    assert_eq!(
        calibration_verdict(&calibration, decided_at),
        Ok(()),
        "{}",
        calibration.describe()
    );
    assert_eq!(
        own,
        (0, 0, 1),
        "what the calibration itself settled, froze and read"
    );
    let (read_from, read_to) = match &calibration.snapshot.as_ref().expect("read").value {
        Ok(snapshot) => (window.since(snapshot.started), window.since(snapshot.ended)),
        Err(_) => (0, 0),
    };
    eprintln!(
        "t03 calibration: decision +{} ms, notice +{} ms, answer +{} ms, database read \
         +{read_from} to +{read_to} ms, verdict +{} ms (window {} ms)",
        window.since(calibration.decision.expect("decision")),
        window.since(calibration.notice.expect("notice")),
        window.since(calibration.taken.as_ref().expect("answer").at),
        window.since(decided_at),
        (window.deadline - window.started).as_millis()
    );
    // What could be timed of that one read of the database (plan of
    // 2026-11-29): the two markers were read on a real run.
    let read = match &calibration.snapshot.as_ref().expect("read").value {
        Ok(snapshot) => snapshot,
        Err(failure) => panic!("{}", failure.report()),
    };
    assert!(
        read.stages.opening.is_some()
            && read.stages.closed.is_some()
            && read.stages.open_to_close.is_some(),
        "{}",
        read.stages.describe()
    );
    eprintln!("t03 calibration: {}", read.stages.describe());
}

/// A stand-in for the snapshot script: `body` is Python, written to a file
/// of its own in `dir`.
fn stand_in_snapshot(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    let script = dir.join("stand-in-snapshot.py");
    std::fs::write(&script, body).expect("write the stand-in script");
    script
}

/// Whether the registry logged the calibration's decision (it answers a
/// Prepared for a pairing that is in no database on one certain exit).
fn registry_decided_the_calibration(registry: &RegistryProc) -> bool {
    registry
        .proc
        .stdout
        .lines_of(Stream::Stderr)
        .iter()
        .any(|line| line.text.contains("no transaction to prepare"))
}

/// Plan of 2026-11-30 (after review 23), section F.1: the connection, the
/// send, the answer, the seal, the read and the verdict all live on one
/// absolute deadline. A connection that comes back only after the window
/// starts nothing: no Prepared is handed over, the registry decides
/// nothing, the read does not run, and the verdict names that step alone.
/// The connection is real; the clock is held so that it is back, as far as
/// the calibration can see, a second past the deadline.
#[tokio::test]
async fn a_connection_that_comes_back_after_the_window_sends_nothing() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let registry = RegistryProc::spawn(
        "late-connection",
        &server_dir,
        &tmp.path().join("registry.db"),
    );
    let base = Instant::now();
    let late = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&late);
    let held = common::report::hold_clock(move || {
        if flag.load(Ordering::SeqCst) {
            base + CALIBRATION_WINDOW + Duration::from_secs(1)
        } else {
            base
        }
    });
    let set_late = Arc::clone(&late);
    let hook = on_calibration_step(move |step| {
        if step == CalibrationStep::Connected {
            set_late.store(true, Ordering::SeqCst);
        }
    });
    let window = Window::open(CALIBRATION_WINDOW);
    let before = counts();
    let calibration = collect_calibration(&registry, window).await;
    let own = cost(before, counts());
    // The clock is released before anything real is waited for.
    drop(hook);
    drop(held);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let step = Stage::Reach(WINDOW_ENDED_BEHIND_CONNECTION.to_string());
    let mut wrong: Vec<String> = Vec::new();
    if calibration.stage.as_ref() != Some(&step) {
        wrong.push("the calibration does not end on the late connection".to_string());
    }
    let sends = calibration_sends();
    if sends != 0 {
        wrong.push(format!("the calibration handed over {sends} Prepared"));
    }
    if registry_decided_the_calibration(&registry) {
        wrong.push("the registry decided the calibration's Prepared".to_string());
    }
    if calibration.snapshot.is_some() || own != (0, 0, 0) {
        wrong.push(format!(
            "something was read: a snapshot is {}, the counts are {own:?}",
            if calibration.snapshot.is_some() {
                "there"
            } else {
                "not there"
            }
        ));
    }
    if calibration_verdict(&calibration, Instant::now())
        != Err(CalibrationFailure {
            missing: vec![Missing::Stage(step.clone())],
        })
    {
        wrong.push("the verdict does not name that step alone".to_string());
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Plan of 2026-11-30 (after review 23), section F.1: the deadline is
/// looked at again when the asynchronous steps have returned and right
/// before the Prepared is really sent. A send that cannot start inside the
/// window is not sent: the registry decides nothing, and the verdict names
/// that step alone. A real registry, a real connection, a short window and
/// a hook that waits past it between the subscription and the send.
#[tokio::test]
async fn a_prepared_that_cannot_start_inside_the_window_is_not_sent() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let registry = RegistryProc::spawn("late-send", &server_dir, &tmp.path().join("registry.db"));
    let _hook = on_calibration_step(|step| {
        if step == CalibrationStep::AboutToSend {
            std::thread::sleep(Duration::from_millis(2_500));
        }
    });
    let window = Window::open(Duration::from_secs(2));
    let before = counts();
    let calibration = collect_calibration(&registry, window).await;
    let own = cost(before, counts());
    tokio::time::sleep(Duration::from_millis(200)).await;

    let step = Stage::Reach(WINDOW_ENDED_BEFORE_SEND.to_string());
    let mut wrong: Vec<String> = Vec::new();
    if calibration.stage.as_ref() != Some(&step) {
        wrong.push("the calibration does not end on the late send".to_string());
    }
    let sends = calibration_sends();
    if sends != 0 {
        wrong.push(format!("the calibration handed over {sends} Prepared"));
    }
    if registry_decided_the_calibration(&registry) {
        wrong.push("the registry decided the calibration's Prepared".to_string());
    }
    if calibration.snapshot.is_some() || own != (0, 0, 0) {
        wrong.push("something was read".to_string());
    }
    if calibration_verdict(&calibration, Instant::now())
        != Err(CalibrationFailure {
            missing: vec![Missing::Stage(step.clone())],
        })
    {
        wrong.push("the verdict does not name that step alone".to_string());
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Whether any line of the registry's stderr names `device`, by the four
/// bytes its lines print.
fn registry_heard_of(registry: &RegistryProc, device: &[u8; 4]) -> bool {
    registry
        .proc
        .stdout
        .lines_of(Stream::Stderr)
        .iter()
        .any(|line| line.text.contains(&hex_of(device)))
}

/// Round 26 (review 24's R2-06; the plan of 2026-11-30, section F.1): the
/// window's budget runs out while the connection is still being made — held
/// there by a gate inside the future the budget surrounds. The calibration
/// ends on that step alone: no Prepared is handed over, the registry decides
/// nothing, nothing is read. The gate is let go only after the future that
/// waited was cancelled, and nothing follows: the registry never hears of
/// the calibration's device. A real registry.
#[tokio::test]
async fn a_connection_still_held_when_the_window_ends_is_dropped_and_nothing_follows() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let registry = RegistryProc::spawn(
        "held-connection",
        &server_dir,
        &tmp.path().join("registry.db"),
    );
    let (gate, _held) = hold_calibration_at(CalibrationGate::Connect);
    // Short: the budget is spent while the connection is held.
    let window = Window::open(Duration::from_millis(600));
    let before = counts();
    let calibration = collect_calibration(&registry, window).await;
    let own = cost(before, counts());
    // Let go only now, after the future that waited was dropped; what a
    // release could still start is given time to show.
    gate.release();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let step = Stage::Reach(WINDOW_ENDED_CONNECTING.to_string());
    let mut wrong: Vec<String> = Vec::new();
    if calibration.stage.as_ref() != Some(&step) {
        wrong.push(format!(
            "the calibration does not end on the connection that used up the window: {:?}",
            calibration.stage
        ));
    }
    if calibration_sends() != 0 {
        wrong.push(format!(
            "the calibration handed over {} Prepared",
            calibration_sends()
        ));
    }
    if registry_decided_the_calibration(&registry) {
        wrong.push("the registry decided the calibration's Prepared".to_string());
    }
    if registry_heard_of(&registry, &calibration.device) {
        wrong.push("the registry heard of the calibration's device".to_string());
    }
    if calibration.snapshot.is_some() || own != (0, 0, 0) {
        wrong.push("something was read".to_string());
    }
    if calibration_verdict(&calibration, Instant::now())
        != Err(CalibrationFailure {
            missing: vec![Missing::Stage(step.clone())],
        })
    {
        wrong.push("the verdict does not name that step alone".to_string());
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// …and while the Prepared is being sent: the connection was made inside
/// the window, the send is held by a gate inside the future the budget
/// surrounds, and the budget runs out there. The calibration ends on that
/// step alone — no Prepared is handed over and the registry decides
/// nothing —, also once the gate is let go after the future that waited was
/// cancelled; nothing is read. A real registry, a real connection.
#[tokio::test]
async fn a_send_still_held_when_the_window_ends_is_dropped_and_nothing_follows() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let registry = RegistryProc::spawn("held-send", &server_dir, &tmp.path().join("registry.db"));
    let (gate, _held) = hold_calibration_at(CalibrationGate::Send);
    // Long enough for the real connection and the subscription, and no
    // longer than a test wants to wait for its budget to run out.
    let window = Window::open(Duration::from_secs(2));
    let before = counts();
    let calibration = collect_calibration(&registry, window).await;
    let own = cost(before, counts());
    gate.release();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let step = Stage::Reach(WINDOW_ENDED_SENDING.to_string());
    let mut wrong: Vec<String> = Vec::new();
    if calibration.stage.as_ref() != Some(&step) {
        wrong.push(format!(
            "the calibration does not end on the send that used up the window: {:?}",
            calibration.stage
        ));
    }
    if calibration_sends() != 0 {
        wrong.push(format!(
            "the calibration handed over {} Prepared",
            calibration_sends()
        ));
    }
    if registry_decided_the_calibration(&registry) {
        wrong.push("the registry decided the calibration's Prepared".to_string());
    }
    if calibration.snapshot.is_some() || own != (0, 0, 0) {
        wrong.push("something was read".to_string());
    }
    if calibration_verdict(&calibration, Instant::now())
        != Err(CalibrationFailure {
            missing: vec![Missing::Stage(step.clone())],
        })
    {
        wrong.push("the verdict does not name that step alone".to_string());
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// What the two cases of an answer behind the deadline share: the first
/// reading of the answer is held by a gate until the window's budget runs
/// out; with `let_go_at_the_look` the gate is opened from the step that
/// says the look behind the deadline begins, so that the registry's real
/// answer, waiting since, is taken there — without it, never. The registry
/// and its directory come back too: the test keeps them as long as it runs.
#[allow(clippy::type_complexity)] // what the two cases both need
async fn answer_behind_the_deadline(
    let_go_at_the_look: bool,
) -> (
    tempfile::TempDir,
    RegistryProc,
    Calibration,
    (u32, u32, u32),
) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let registry = RegistryProc::spawn("late-answer", &server_dir, &tmp.path().join("registry.db"));
    let (gate, held) = hold_calibration_at(CalibrationGate::Answer);
    let _hook = let_go_at_the_look.then(|| {
        let let_go = gate.clone();
        on_calibration_step(move |step| {
            if step == CalibrationStep::LookingBack {
                let_go.release();
            }
        })
    });
    // Long enough for the real connection, the subscription and the send;
    // the first reading then waits at the gate until the budget runs out.
    let window = Window::open(Duration::from_secs(2));
    let before = counts();
    let calibration = collect_calibration(&registry, window).await;
    let own = cost(before, counts());
    drop(held);
    (tmp, registry, calibration, own)
}

/// Round 26 (review 24's R2-06; the plan of 2026-11-30, section F.1): the
/// first reading of the answer runs out at the window's deadline, and the
/// registry's real answer is let go as the short look behind the deadline
/// begins. It is taken there: the frame is the pairing-scoped `unavailable`
/// for the calibration object, and the moment it was taken is behind the
/// deadline — so it is late, and so is everything else the calibration
/// observed from there on; the whole missing set says so. The look is the
/// existing one: nothing of it is new but the telling of its start.
#[tokio::test]
async fn an_answer_taken_only_behind_the_deadline_is_late() {
    use ak_signal::protocol_v2::{CtrlMessage, ErrorScope, PAIR_UNAVAILABLE};
    let (_tmp, _registry, calibration, own) = answer_behind_the_deadline(true).await;
    let window = calibration.window;
    let mut wrong: Vec<String> = Vec::new();
    if calibration.stage.is_some() {
        wrong.push("a step failed before the answer".to_string());
    }
    // The frame.
    let Some(seen) = &calibration.taken else {
        panic!("the answer was not taken in the look behind the deadline");
    };
    if !matches!(
        &seen.value,
        CtrlMessage::PairError {
            scope: ErrorScope::Pairing,
            object_id,
            code: PAIR_UNAVAILABLE,
            ..
        } if *object_id == CALIBRATION_PAIRING
    ) {
        wrong.push("another frame was taken".to_string());
    }
    // The moment it was taken: at or behind the deadline, never inside the
    // window.
    if window.holds(seen.at) || seen.at < window.deadline {
        wrong.push("the answer was taken inside the window".to_string());
    }
    if own != (0, 0, 1) {
        wrong.push(format!(
            "the counts are {own:?}, not one read and nothing else"
        ));
    }
    // The whole missing set: the answer, and with it all that was observed
    // only behind the deadline.
    let why = match &calibration.snapshot.as_ref().expect("the read").value {
        Err(failure) => failure.report(),
        Ok(_) => {
            wrong.push("the read behind the deadline was taken".to_string());
            String::new()
        }
    };
    // The whole missing set, in the order the verdict names it: the two
    // DEBUG lines, read behind the deadline; the answer; the read; the
    // verdict itself.
    let verdict = calibration_verdict(&calibration, Instant::now()).unwrap_err();
    if verdict.missing
        != [
            Missing::Late(Piece::DecisionLine),
            Missing::Late(Piece::NoticeLine),
            Missing::Late(Piece::AnswerTaken),
            Missing::Late(Piece::ZeroRowSnapshot),
            Missing::Lookup(why),
            Missing::VerdictLate,
        ]
    {
        wrong.push(format!(
            "the missing set is not the whole of what was late: {:?}",
            verdict.missing
        ));
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// …and the control that never has a frame taken (round 26, review 24's
/// R2-06): the gate is never let go, so the look behind the deadline waits
/// at it and runs out too. Nothing was taken — `NotSeen`, not `Late` —,
/// and the rest is as above: everything observed behind the deadline.
#[tokio::test]
async fn an_answer_that_is_never_taken_is_not_seen() {
    let (_tmp, _registry, calibration, own) = answer_behind_the_deadline(false).await;
    let mut wrong: Vec<String> = Vec::new();
    if calibration.stage.is_some() {
        wrong.push("a step failed before the answer".to_string());
    }
    if calibration.taken.is_some() {
        wrong.push("an answer was taken".to_string());
    }
    if own != (0, 0, 1) {
        wrong.push(format!(
            "the counts are {own:?}, not one read and nothing else"
        ));
    }
    let why = match &calibration.snapshot.as_ref().expect("the read").value {
        Err(failure) => failure.report(),
        Ok(_) => {
            wrong.push("the read behind the deadline was taken".to_string());
            String::new()
        }
    };
    let verdict = calibration_verdict(&calibration, Instant::now()).unwrap_err();
    if verdict.missing
        != [
            Missing::Late(Piece::DecisionLine),
            Missing::Late(Piece::NoticeLine),
            Missing::NotSeen(Piece::AnswerTaken),
            Missing::Late(Piece::ZeroRowSnapshot),
            Missing::Lookup(why),
            Missing::VerdictLate,
        ]
    {
        wrong.push(format!(
            "the missing set is not what was never seen and what was late: {:?}",
            verdict.missing
        ));
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Plan of 2026-11-30 (after review 23), section F.1: the control with
/// DEBUG off is red on its own when its connection fails — a real one, to
/// the right address with the wrong pin. The dependency comes first: the
/// step that failed, and only it — not the two DEBUG lines; then the
/// counts that apply: nothing was read.
#[tokio::test]
async fn the_debug_off_control_is_red_itself_when_its_connection_fails() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let mut registry = RegistryProc::spawn_with_log(
        "wrong-pin",
        &server_dir,
        &tmp.path().join("registry.db"),
        "info",
    );
    registry.fp_hex = registry
        .fp_hex
        .chars()
        .map(|digit| if digit == '0' { '1' } else { '0' })
        .collect();
    let window = Window::open(CALIBRATION_WINDOW);
    let before = counts();
    let calibration = collect_calibration(&registry, window).await;
    let own = cost(before, counts());

    let mut wrong: Vec<String> = Vec::new();
    let Some(Stage::Reach(why)) = calibration.stage.as_ref() else {
        panic!(
            "the control does not end on its connection:\n{}",
            calibration.describe()
        );
    };
    let _ = why;
    if calibration_verdict(&calibration, Instant::now())
        != Err(CalibrationFailure {
            missing: vec![Missing::Stage(calibration.stage.clone().expect("the step"))],
        })
    {
        wrong.push("the verdict does not name the failed connection alone".to_string());
    }
    if calibration.snapshot.is_some() || own != (0, 0, 0) {
        wrong.push("something was read".to_string());
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Plan of 2026-11-30 (after review 23), section F.1: the control with
/// DEBUG off is red on its own when its read of the database is no normal
/// zero-row lookup — here the database says it cannot be read. Besides the
/// two DEBUG lines the control is about, the verdict names the read, and
/// nothing else; then the counts that apply: the one read.
#[tokio::test]
async fn the_debug_off_control_is_red_itself_when_the_database_cannot_be_read() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let registry = RegistryProc::spawn_with_log(
        "quiet-unreadable",
        &server_dir,
        &tmp.path().join("registry.db"),
        "info",
    );
    let script = stand_in_snapshot(
        tmp.path(),
        "import sys\nsys.stdout.buffer.write(b'{\"ok\": false, \"error_kind\": \"missing\"}')\n",
    );
    let _held = common::report::hold_snapshot_script(script);
    let window = Window::open(CALIBRATION_WINDOW);
    let before = counts();
    let calibration = collect_calibration(&registry, window).await;
    let own = cost(before, counts());

    let mut wrong: Vec<String> = Vec::new();
    if calibration.stage.is_some() {
        wrong.push("a step failed before the read".to_string());
    }
    // What the read said of itself is the reason the verdict gives.
    let why = match &calibration.snapshot.as_ref().expect("the read").value {
        Err(failure) => failure.report(),
        Ok(_) => panic!(
            "the stand-in's answer is no failure:\n{}",
            calibration.describe()
        ),
    };
    let verdict = calibration_verdict(&calibration, Instant::now());
    // With DEBUG off the two DEBUG lines are missing anyway; the control is
    // red here for the read as well, and for nothing else.
    if verdict
        != (Err(CalibrationFailure {
            missing: vec![
                Missing::NotSeen(Piece::DecisionLine),
                Missing::NotSeen(Piece::NoticeLine),
                Missing::Lookup(why),
            ],
        }))
    {
        wrong.push(format!(
            "the verdict does not name the read: {}",
            verdict
                .err()
                .map(|failure| failure.to_string())
                .unwrap_or_default()
        ));
    }
    if own != (0, 0, 1) {
        wrong.push(format!(
            "the counts are {own:?}, not one read and nothing else"
        ));
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Plan of 2026-11-28 (round 23, section F): a Prepared that cannot be
/// sent, on a connection that is closed, comes back as a stage — to the
/// thread that decides — and the verdict names that stage and nothing
/// else.
#[tokio::test]
async fn a_prepared_that_cannot_be_sent_comes_back_as_a_stage() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let registry = RegistryProc::spawn(
        "closed-connection",
        &server_dir,
        &tmp.path().join("registry.db"),
    );
    let key = DeviceKeyPair::generate();
    let mut registry_id = [0u8; 32];
    for (index, slot) in registry_id.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&registry.fp_hex[index * 2..index * 2 + 2], 16)
            .expect("the registry's pin is hex");
    }
    let client = ak_session::pairing::RegistryClient::connect(
        registry.addr,
        registry_id,
        &key,
        "send-refused",
    )
    .await
    .expect("the registry is up");
    client.close().await;
    let stage = send_calibration_prepared(&client)
        .await
        .expect_err("a closed connection cannot send");
    assert!(matches!(stage, Stage::Send(_)), "{stage:?}");
    let started = Instant::now();
    let calibration = Calibration {
        window: Window {
            started,
            deadline: started + CALIBRATION_WINDOW,
        },
        device: key.public_key()[..4].try_into().expect("four bytes"),
        registry_err: Seen {
            value: Vec::new(),
            at: started,
        },
        decision: None,
        notice: None,
        taken: None,
        snapshot: None,
        stage: Some(stage),
    };
    assert_eq!(
        calibration_verdict(&calibration, Instant::now()),
        Err(CalibrationFailure {
            missing: vec![Missing::Stage(
                calibration.stage.clone().expect("the stage")
            )]
        })
    );
}

/// …and a registry that is not there: the stage of reaching it.
#[tokio::test]
async fn a_registry_that_cannot_be_reached_comes_back_as_a_stage() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server_dir = tmp.path().join("server");
    std::fs::create_dir_all(&server_dir).expect("server dir");
    let mut registry = RegistryProc::spawn(
        "gone-registry",
        &server_dir,
        &tmp.path().join("registry.db"),
    );
    registry.proc.kill();
    let window = Window::open(CALIBRATION_WINDOW);
    let calibration = collect_calibration(&registry, window).await;
    assert!(
        matches!(calibration.stage, Some(Stage::Reach(_))),
        "{}",
        calibration.describe()
    );
    assert!(
        matches!(
            calibration_verdict(&calibration, Instant::now()),
            Err(CalibrationFailure { missing }) if matches!(&missing[..], [Missing::Stage(Stage::Reach(_))])
        ),
        "{}",
        calibration.describe()
    );
}

/// One owner daemon plus N redeemer daemons, every device a real
/// subprocess against a real registry: the matrix fixture of tests 4–6.
/// The owner's NDJSON stream is the interval-evidence source.
struct DaemonChain {
    #[allow(dead_code)]
    registry: RegistryProc,
    redeemer_dirs: Vec<PathBuf>,
    owner: Proc,
    redeemers: Vec<Proc>,
    owner_fp: String,
    owner_port: u16,
    /// The one-shots of this chain, and when it stopped starting them.
    sends: Sends,
    /// Last of all: it is removed once the processes are over, for they
    /// hold its files open while they run.
    tmp: tempfile::TempDir,
}

impl DaemonChain {
    /// `codes` codes created up front; `redeemers` daemon processes redeem
    /// `codes[i % codes.len()]` (same code for every redeemer when only
    /// one exists). `same_code`/`cross_code` shape the owner's policy.
    fn spawn(
        tag: &str,
        codes: usize,
        redeemers: usize,
        same_code: &str,
        cross_code: &str,
    ) -> DaemonChain {
        let tmp = tempfile::tempdir().expect("tempdir");
        let server_dir = tmp.path().join("server");
        let owner_dir = tmp.path().join("owner");
        std::fs::create_dir_all(&server_dir).expect("server dir");
        std::fs::create_dir_all(&owner_dir).expect("owner dir");
        let sends = Sends::default();
        let registry = RegistryProc::spawn(tag, &server_dir, &tmp.path().join("registry.db"));
        // Before any natural redeem: from here on, every report of this
        // thread shows what this registry decided, without the
        // calibration's own lines.
        calibrate(&registry);
        registry.mark_decision_cursor();
        let addr = registry.addr.to_string();
        let fp = registry.fp_hex.clone();

        let owner_out = tmp.path().join("owner-out");
        std::fs::create_dir_all(&owner_out).expect("owner out dir");
        let owner_dir_text = owner_dir.to_string_lossy().into_owned();
        let owner_out_text = owner_out.to_string_lossy().into_owned();
        let owner_name = format!("owner-{tag}");
        let mut created = Vec::new();
        for _ in 0..codes {
            let run = run_cli(
                "invite-create",
                &[
                    "invite",
                    "create",
                    "--long-lived",
                    "--id-dir",
                    &owner_dir_text,
                    "--server",
                    &addr,
                    "--registry-fp",
                    &fp,
                ],
                Duration::from_secs(30),
                Some(&sends),
            );
            created.push(created_code(run));
        }

        let owner = spawn_proc(
            &format!("{tag}-owner"),
            &[
                "daemon",
                "--id-dir",
                &owner_dir_text,
                "--out",
                &owner_out_text,
                "--expect",
                "any",
                "--json-lines",
                "--pairing",
                "--same-code",
                same_code,
                "--cross-code",
                cross_code,
                "--name",
                &owner_name,
                "--server",
                &addr,
                "--registry-fp",
                &fp,
            ],
        );
        owner.wait_for_line(
            Stream::Stderr,
            "pairing service: answering redeems",
            Duration::from_secs(30),
            &[("registry", &registry.proc.stdout)],
        );
        let listening = owner
            .stdout
            .wait_for("\"type\":\"listening\"", Duration::from_secs(30));
        let owner_fp = json_field(&listening, "fingerprint").expect("owner fingerprint");
        let owner_port: u16 = json_field(&listening, "port")
            .expect("owner port")
            .parse()
            .expect("owner port number");

        let mut redeemer_dirs = Vec::new();
        let mut redeemer_procs = Vec::new();
        for index in 0..redeemers {
            let dir = tmp.path().join(format!("redeemer-{index}"));
            std::fs::create_dir_all(&dir).expect("redeemer dir");
            let out = tmp.path().join(format!("redeemer-out-{index}"));
            std::fs::create_dir_all(&out).expect("redeemer out dir");
            // Every redeemer of a one-code chain redeems the SAME code
            // (the same-code matrix); with several codes they take one
            // each (the cross-code matrix).
            let code = created[index % created.len()].display.clone();
            let dir_text = dir.to_string_lossy().into_owned();
            let out_text = out.to_string_lossy().into_owned();
            let name = format!("redeemer-{tag}-{index}");
            let proc = spawn_proc(
                &format!("{tag}-redeemer-{index}"),
                &[
                    "daemon",
                    "--id-dir",
                    &dir_text,
                    "--out",
                    &out_text,
                    "--json-lines",
                    "--invite-code",
                    &code,
                    "--name",
                    &name,
                    "--server",
                    &addr,
                    "--registry-fp",
                    &fp,
                ],
            );
            // The redeemer's listening event fires only after its redeem
            // committed the owner into peers.book (the pairing barrier).
            proc.stdout.wait_for_reporting(
                "\"type\":\"listening\"",
                Duration::from_secs(60),
                &[("registry", &registry.proc.stdout)],
            );
            redeemer_dirs.push(dir);
            redeemer_procs.push(proc);
        }

        DaemonChain {
            registry,
            redeemer_dirs,
            owner,
            redeemers: redeemer_procs,
            owner_fp,
            owner_port,
            sends,
            tmp,
        }
    }

    /// Run a one-shot of this chain: on the chain's list from before it
    /// starts until it is over, and not started once the chain is over.
    fn one_shot(&self, tag: &str, args: &[&str], timeout: Duration) -> RunOutcome {
        run_cli(tag, args, timeout, Some(&self.sends))
    }

    /// End the chain. Its list closes first, so that nothing more starts;
    /// then every process is stopped and reaped, the one-shots in flight
    /// first, then the redeemers, the owner and the registry. The thread
    /// that runs the test does this when the test is over — also when the
    /// test failed while another of its threads still holds the chain: the
    /// first matrix run of 2026-11-28 left three processes behind, and the
    /// pipe that captured the test binary's output did not close until
    /// they were killed by hand. A child that cannot be brought to its end
    /// is named by its role and its error's class; the others are ended
    /// all the same, and nothing here panics over the failure being
    /// reported.
    fn stop(&self) {
        let snapshot = self.sends.close();
        let mut ended: Vec<(String, Result<(), StopFailure>)> = snapshot
            .running
            .iter()
            .map(|flight| (flight.label.clone(), Proc::stop_child(&flight.child)))
            .collect();
        ended.extend(
            self.redeemers
                .iter()
                .enumerate()
                .map(|(index, redeemer)| (format!("redeemer {index}"), redeemer.stop())),
        );
        ended.push(("owner".to_string(), self.owner.stop()));
        ended.push(("registry".to_string(), self.registry.proc.stop()));
        for (role, result) in ended {
            if let Err(failure) = result {
                eprintln!("the chain's {role} could not be stopped: {failure}");
            }
        }
        self.sends.stopped();
    }

    /// Every one-shot the chain started, running or ended: its label and
    /// both its pipes with its exit status.
    fn one_shots(&self) -> Vec<(String, LineLog)> {
        self.sends.logs()
    }

    /// The cut of a failure (plan of 2026-11-30, section F.2): the list of
    /// one-shots is closed to new starts and copied whole under its lock —
    /// the ones that ended and the ones in flight —, and with the lock
    /// released everything this thread holds is frozen once, while the
    /// processes still run. A late start is either in that picture or was
    /// never started; nothing is stopped before this.
    fn cut(&self) -> Frozen {
        let snapshot = self.sends.close();
        frozen_live_with(&snapshot.logs())
    }

    /// The chain next to its one-shots, frozen once: for a thread that
    /// leaves without a verdict of its own.
    #[allow(dead_code)]
    fn report(&self) -> String {
        frozen_live_with(&listed(&self.one_shots())).render()
    }

    /// A chain whose four roles are processes that only wait — `ak-cli
    /// stun-server` on a loopback port of its own each — for the tests of
    /// how a test thread's leaving ends its chain: no registry is started
    /// and nothing is paired.
    fn of_waiters(tag: &str, tmp: tempfile::TempDir) -> DaemonChain {
        let waiter = |role: String| {
            let role = role.as_str();
            let waiter = spawn_proc(role, &["stun-server", "--bind", "127.0.0.1", "--port", "0"]);
            waiter
                .stdout
                .wait_for("stun responder on udp", Duration::from_secs(30));
            waiter
        };
        let registry = waiter(format!("{tag}-registry"));
        let owner = waiter(format!("{tag}-owner"));
        let redeemers = (0..2)
            .map(|index| waiter(format!("{tag}-redeemer-{index}")))
            .collect();
        DaemonChain {
            registry: RegistryProc {
                proc: registry,
                addr: SocketAddr::from(([127, 0, 0, 1], 0)),
                fp_hex: String::new(),
                db: PathBuf::new(),
            },
            redeemer_dirs: Vec::new(),
            owner,
            redeemers,
            owner_fp: String::new(),
            owner_port: 0,
            sends: Sends::default(),
            tmp,
        }
    }

    /// Launch one real `ak-cli send` from redeemer `index` to the owner
    /// (the redeemer's identity directory carries its Ready relation, so
    /// the send requests scheduler admission). Runs concurrently when
    /// spawned on threads by the caller. `file_tag` names the source file,
    /// independent of the redeemer index: `dual_policy` sends twice from
    /// redeemer 0, and concurrent sends from the SAME redeemer must pass
    /// distinct tags — two threads rewriting one `matrix-src-N.bin`
    /// (truncate + rewrite) race the running sender's chunk reads into
    /// `Error: source changed during transfer` (observed on CI and loaded
    /// hosts; the send CLI legitimately refuses a mid-transfer mutation).
    fn send_from_file(&self, index: usize, file_tag: usize, bytes: usize) -> RunOutcome {
        let src = self.tmp.path().join(format!("matrix-src-{file_tag}.bin"));
        std::fs::write(&src, payload(bytes)).expect("write matrix source");
        let id_dir = self.redeemer_dirs[index].clone();
        let to = format!("127.0.0.1:{}", self.owner_port);
        let fp = self.owner_fp.clone();
        let src_text = src.to_string_lossy().into_owned();
        let dir_text = id_dir.to_string_lossy().into_owned();
        self.one_shot(
            &format!("send-{file_tag}"),
            &[
                "send",
                &src_text,
                "--to",
                &to,
                "--fp",
                &fp,
                "--id-dir",
                &dir_text,
                "--timeout",
                "60",
            ],
            Duration::from_secs(180),
        )
    }
}

/// The chain's last moment: after it, its fields go in their order — the
/// processes, which are over and only let go of, then the list, then the
/// directory.
impl Drop for DaemonChain {
    fn drop(&mut self) {
        self.sends.step("chain released");
    }
}

/// Interval evidence from the owner daemon's NDJSON stream: for each peer
/// fingerprint, the (start, end) event indices of its task —
/// `job_started(peer)` opening the interval (the handshake completed and
/// the transfer started), `job_done(peer)` closing it (committed). Two
/// tasks are serialized exactly when their intervals are disjoint, and
/// overlapped exactly when both opens precede the other's close.
/// Max simultaneously-in-flight jobs and total started jobs, from the RAW
/// event line order (+1 per job_started, -1 per job_done). Pairing-free by
/// design: job_done.peer is optional (always filled since CR-P3-08, but a
/// peer string is never a concurrency key) and job_started's id is the
/// scheduler task id while job_done's id is the content id — different
/// namespaces, so peer/id-based pairing is inherently ambiguous under
/// parallel completion (CI runs 43029286253/43069873077/43077330860 each
/// tripped a different ambiguity). Serial-vs-parallel semantics live in
/// the ORDER alone.
///
/// The count is taken once, from the one copy a verdict reads: the numbers
/// the verdict judges on and the line it prints are the same (round 26, the
/// plan's "acceptance on one SHA", F.3). `done` is the number of
/// `job_done` lines — one per line, as the in-flight count reads them.
#[derive(Clone, Copy, Debug)]
struct Tasks {
    started: usize,
    done: usize,
    max_in_flight: usize,
}

fn tasks_of(owner_events: &str) -> Tasks {
    let mut in_flight = 0usize;
    let mut tasks = Tasks {
        started: 0,
        done: 0,
        max_in_flight: 0,
    };
    for line in owner_events.lines() {
        if line.contains("\"type\":\"job_started\"") {
            tasks.started += 1;
            in_flight += 1;
            tasks.max_in_flight = tasks.max_in_flight.max(in_flight);
        } else if line.contains("\"type\":\"job_done\"") {
            tasks.done += 1;
            in_flight = in_flight.saturating_sub(1);
        }
    }
    tasks
}

/// The same count as the pair it always was — the most in flight, and how
/// many were started — for the test that reads it next to a verdict.
fn job_concurrency(owner_events: &str) -> (usize, usize) {
    let tasks = tasks_of(owner_events);
    (tasks.max_in_flight, tasks.started)
}

/// The final verdict of the matrix tests, read from one frozen copy of the
/// chain: two jobs completed, and the most that were in flight at once —
/// overlapping for the cross-code matrix, never more than one for the
/// others. A failure is the reason, for the exit that prints that same
/// copy (plan of 2026-11-28, round 23, section F; review 24: the count and
/// the report cannot disagree, and the copy is the chain's). The three
/// counts it judged on are written to stderr as one line, whenever a
/// verdict was judged — also one that fails (round 26, the plan's
/// "acceptance on one SHA", F.3): the three integers and nothing else, for
/// the line goes into a log.
fn check_concurrency(frozen: &Frozen, owner: &str, overlapping: bool) -> Result<(), String> {
    let Some(process) = frozen.process(owner) else {
        return Err(format!(
            "the owner {owner:?} is not among the frozen processes"
        ));
    };
    // One reading of the copy: the verdict and the line are the same count.
    let tasks = tasks_of(&process.out_text());
    eprintln!(
        "concurrency: started={} max_in_flight={} job_done={}",
        tasks.started, tasks.max_in_flight, tasks.done
    );
    let (max_in_flight, started) = (tasks.max_in_flight, tasks.started);
    if started != 2 {
        return Err(format!(
            "two completed tasks: the owner's events say {started}"
        ));
    }
    if overlapping && max_in_flight < 2 {
        return Err(format!(
            "cross-code tasks must run concurrently (max in-flight {max_in_flight})"
        ));
    }
    if !overlapping && max_in_flight > 1 {
        return Err(format!(
            "same-code tasks must be serialized (max in-flight {max_in_flight})"
        ));
    }
    Ok(())
}

/// A synthetic `job_started` event line of the owner's NDJSON stream, in
/// the shape the daemon prints (`DaemonEvent::to_json_line` in `ak-cli`),
/// with synthetic values.
fn task_started_line(peer: &str, id: &str) -> String {
    format!("{{\"type\":\"job_started\",\"peer\":\"{peer}\",\"id\":\"{id}\"}}")
}

/// A synthetic `job_done` event line, in the shape the daemon prints.
fn task_done_line(peer: &str, id: &str) -> String {
    format!(
        "{{\"type\":\"job_done\",\"id\":\"{id}\",\"files\":1,\"bytes\":4194304,\
         \"duration_ms\":182,\"resumed\":0,\"peer\":\"{peer}\"}}"
    )
}

/// Round 26, the plan's "acceptance on one SHA", F.3 — a clause left out of
/// the first dispatch: the verdict of the three matrix tests prints what it
/// judged on. `check_concurrency` counts the owner's events of the one
/// frozen copy it reads and writes the three counts to stderr as one line
/// a log can be searched for — `concurrency: started=N max_in_flight=N
/// job_done=N` — and nothing else: no report text, no process name. It
/// writes it whenever it judged, also when the verdict fails. Two synthetic
/// chains — two tasks at once, and two one after the other, in the daemon's
/// event shapes — are judged in a child copy of this program, so that what
/// is scanned is the real stderr; no process of the product and no network
/// is needed. The same copies are judged here too: the verdicts are as
/// they were.
#[test]
fn a_concurrency_verdict_prints_the_counts_of_the_copy_it_judged_on() {
    const CHILD: &str = "AK_ADMISSION_COUNTS_CHILD";
    const TEST: &str = "a_concurrency_verdict_prints_the_counts_of_the_copy_it_judged_on";
    /// The frozen copy of an owner whose stdout is `events`, still running
    /// with both its pipes open — the state of the chain when a matrix
    /// takes its copy. No registry of the thread is read for it.
    fn frozen_of(events: &[String]) -> Frozen {
        common::report::unregister_registry();
        let owner = LineLog::synthetic("owner", events, &[], false, Watched::Running);
        freeze(&[("owner", &owner)])
    }
    fn two_at_once() -> [String; 4] {
        [
            task_started_line(&"5a".repeat(32), "task-0"),
            task_started_line(&"1a2b".repeat(16), "task-1"),
            task_done_line(&"5a".repeat(32), "task-0"),
            task_done_line(&"1a2b".repeat(16), "task-1"),
        ]
    }
    fn one_after_the_other() -> [String; 4] {
        [
            task_started_line(&"5a".repeat(32), "task-0"),
            task_done_line(&"5a".repeat(32), "task-0"),
            task_started_line(&"1a2b".repeat(16), "task-1"),
            task_done_line(&"1a2b".repeat(16), "task-1"),
        ]
    }
    /// Each chain as the matrix that expects it, and once more as the one
    /// that does not: a verdict that fails was judged all the same.
    fn judge() {
        check_concurrency(&frozen_of(&two_at_once()), "owner", true).expect("two tasks at once");
        check_concurrency(&frozen_of(&one_after_the_other()), "owner", false)
            .expect("one task at a time");
        check_concurrency(&frozen_of(&two_at_once()), "owner", false)
            .expect_err("two tasks at once do not serialize");
        check_concurrency(&frozen_of(&one_after_the_other()), "owner", true)
            .expect_err("one task at a time does not overlap");
    }
    if std::env::var_os(CHILD).is_some() {
        judge();
        return;
    }
    // The verdicts are the same for this thread: the same copies, judged
    // here too.
    judge();
    let mut command = std::process::Command::new(std::env::current_exe().expect("this program"));
    command
        .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1");
    let output = command.output().expect("start the child test process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the child must pass");
    assert!(
        stdout.contains("test result: ok. 1 passed"),
        "the child must have run this one test"
    );
    // The child's stderr, line for line: four lines of the three counts,
    // and nothing else — in the order the verdicts were given.
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        lines,
        [
            "concurrency: started=2 max_in_flight=2 job_done=2",
            "concurrency: started=2 max_in_flight=1 job_done=2",
            "concurrency: started=2 max_in_flight=2 job_done=2",
            "concurrency: started=2 max_in_flight=1 job_done=2",
        ],
        "the child's stderr, line for line"
    );
}

/// One-shots as a report lists them.
fn listed(one_shots: &[(String, LineLog)]) -> Vec<(&str, &LineLog)> {
    one_shots
        .iter()
        .map(|(label, log)| (label.as_str(), log))
        .collect()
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

/// A chain for as long as the test thread runs it, with the threads that
/// send for it. The send threads started and not yet waited for are the
/// guard's: a failure on the test thread finds them here. However that
/// thread goes — back, or through a panic — the chain ends the same way:
/// its list closes, its processes are stopped and reaped, the send threads
/// are waited for, and the chain itself goes last (plan of 2026-11-28,
/// round 23, section F). Not covered: the test binary itself killed or
/// crashed, which unwinds nothing.
struct RunningChain {
    chain: Arc<DaemonChain>,
    /// Started and not yet taken, in the order they were started.
    sends: Vec<(&'static str, std::thread::JoinHandle<RunOutcome>)>,
}

impl RunningChain {
    fn spawn(
        tag: &str,
        codes: usize,
        redeemers: usize,
        same_code: &str,
        cross_code: &str,
    ) -> RunningChain {
        RunningChain {
            chain: Arc::new(DaemonChain::spawn(
                tag, codes, redeemers, same_code, cross_code,
            )),
            sends: Vec::new(),
        }
    }

    /// Start one thread for the guard: it runs `run`, and what it brings
    /// back is waited for by [`Self::sends_ended_well`] — or by the guard
    /// when the test thread goes first.
    fn start(&mut self, label: &'static str, run: impl FnOnce() -> RunOutcome + Send + 'static) {
        self.sends.push((label, std::thread::spawn(run)));
    }

    /// Start one real send on a thread of its own, `delay` from now.
    fn send(
        &mut self,
        label: &'static str,
        redeemer: usize,
        file_tag: usize,
        bytes: usize,
        delay: Duration,
    ) {
        let chain = Arc::clone(&self.chain);
        self.start(label, move || {
            std::thread::sleep(delay);
            chain.send_from_file(redeemer, file_tag, bytes)
        });
    }

    /// Wait for the threads the guard holds, in the order they were
    /// started. The first send that did not end well — or a thread that
    /// panicked — is the reason the chain failed; the report is the
    /// chain's, from its one exit, which also has the sends that ended
    /// before it (review 24). The threads not yet taken stay the guard's.
    fn sends_ended_well(&mut self) -> Result<(), String> {
        while !self.sends.is_empty() {
            let (label, thread) = self.sends.remove(0);
            let sent = match thread.join() {
                Ok(sent) => sent,
                Err(payload) => {
                    return Err(format!(
                        "the thread of {label} panicked; {}",
                        redact(&said(payload.as_ref()))
                    ));
                }
            };
            if !sent.success {
                return Err(format!("{label} send failed ({})", sent.class()));
            }
        }
        Ok(())
    }

    /// Wait until at least `count` lines of `log`'s stdout contain
    /// `needle`; a line counts only when it was read strictly before the
    /// deadline. A wait that runs out — at the deadline, whatever else is
    /// true then — or stops because the process is over and did not end
    /// well, is the reason the chain failed; and before it ends it looks at
    /// the buffer once more, so that a line which came in between its look
    /// and its reading of the clock, read strictly before the deadline, is
    /// taken (round 26, review 24's R1-8). The clock is the one a test may
    /// hold. The report module's own exit is not used here: it knows only
    /// this thread's processes, and so none of the sends, which ran on
    /// threads of their own (review 24). Not a method: it needs no chain.
    fn wait_count(
        log: &LineLog,
        needle: &str,
        count: usize,
        timeout: Duration,
    ) -> Result<(), String> {
        let deadline = common::report::clock_now() + timeout;
        // The words looked for are the test's own; what the wait says shows
        // them as a report shows any other text (round 26, review 24's
        // cross-section hint). The looking itself is by the raw words.
        let what = format!(
            "no line of the stdout with at least {count} line(s) containing {:?}",
            redact(needle)
        );
        loop {
            if log.lines_read_before(Stream::Stdout, needle, deadline) >= count {
                return Ok(());
            }
            let now = common::report::clock_now();
            if now >= deadline {
                // A line may have come in between the look above and this
                // reading of the clock: as the wait is about to end it
                // looks once more.
                if log.lines_read_before(Stream::Stdout, needle, deadline) >= count {
                    return Ok(());
                }
                return Err(format!("{what} (waited the full {timeout:?})"));
            }
            if log.ended_with_error() {
                if log.lines_read_before(Stream::Stdout, needle, deadline) >= count {
                    return Ok(());
                }
                return Err(format!(
                    "{what} (stopped early: {} had already ended without success)",
                    redact(log.name.as_deref().unwrap_or("this process"))
                ));
            }
            std::thread::sleep(
                deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(10)),
            );
        }
    }

    /// The chain's one failure exit (plan of 2026-11-30, section F.2).
    /// `frozen` is the copy taken at the cut: the list closed to new
    /// starts under its lock, every one-shot it started in the copy, and
    /// the processes still running. The chain ends now — stopped,
    /// reaped, its threads joined, itself and its directory released last
    /// — and the panic prints that same copy: the first stop comes after
    /// the freeze, and nothing is frozen twice.
    fn failed(self, what: &str, frozen: &Frozen) -> ! {
        let text = format!(
            "{what}; the chain as it stood at the cut:\n{}",
            frozen.render()
        );
        drop(self);
        panic!("{text}");
    }

    /// Everything a matrix test judges, through the one exit. `waits`
    /// runs first — the sends' ends, the owner's completions —; when all
    /// went well, the copy is taken with the chain still running, and
    /// `verdict` reads it. Any reason either gives is the chain's failure.
    fn judged(
        self,
        what: &str,
        waits: impl FnOnce(&mut RunningChain) -> Result<(), String>,
        verdict: impl FnOnce(&Frozen) -> Result<(), String>,
    ) {
        let mut chain = self;
        if let Err(why) = waits(&mut chain) {
            let frozen = chain.chain.cut();
            chain.failed(&format!("{what}: {why}"), &frozen);
        }
        let frozen = chain.chain.cut();
        if let Err(why) = verdict(&frozen) {
            chain.failed(&format!("{what}: {why}"), &frozen);
        }
    }
}

impl std::ops::Deref for RunningChain {
    type Target = DaemonChain;
    fn deref(&self) -> &DaemonChain {
        &self.chain
    }
}

impl Drop for RunningChain {
    fn drop(&mut self) {
        self.chain.stop();
        for (_, thread) in self.sends.drain(..) {
            let _ = thread.join();
        }
        self.chain.sends.step("threads joined");
    }
}

/// Test 4 — same-code serial: one owner code, two redeemers sending to
/// the owner simultaneously; the owner's two task activity intervals
/// must NOT overlap (contract §2: each code holds at most one active
/// task). Evidence is the owner's `job_started`/`job_done` event
/// ordering, not merely both jobs finishing.
#[tokio::test]
async fn same_code_serial_two_redeemers_never_overlap() {
    let mut chain = RunningChain::spawn("same-code", 1, 2, "serial", "parallel");
    chain.send("redeemer-0", 0, 0, 2 * 1024 * 1024, Duration::ZERO);
    chain.send("redeemer-1", 1, 1, 2 * 1024 * 1024, Duration::ZERO);
    chain.judged(
        "the same-code matrix",
        |chain| {
            chain.sends_ended_well()?;
            RunningChain::wait_count(
                &chain.owner.stdout,
                "\"type\":\"job_done\"",
                2,
                Duration::from_secs(30),
            )
        },
        |frozen| check_concurrency(frozen, "same-code-owner", false),
    );
}

/// Test 5 — cross-code parallel: two codes, one redeemer each, both
/// sending simultaneously; the owner's two task intervals must OVERLAP
/// (contract §2: different codes may transfer concurrently under the
/// default `cross_code = parallel`).
#[tokio::test]
async fn cross_code_parallel_two_redeemers_overlap() {
    let mut chain = RunningChain::spawn("cross-code", 2, 2, "serial", "parallel");
    chain.send("redeemer-0", 0, 0, 4 * 1024 * 1024, Duration::ZERO);
    chain.send("redeemer-1", 1, 1, 4 * 1024 * 1024, Duration::ZERO);
    chain.judged(
        "the cross-code matrix",
        |chain| {
            chain.sends_ended_well()?;
            RunningChain::wait_count(
                &chain.owner.stdout,
                "\"type\":\"job_done\"",
                2,
                Duration::from_secs(30),
            )
        },
        |frozen| check_concurrency(frozen, "cross-code-owner", true),
    );
}

/// Test 6 — dual-end policy intersection (contract §2: "两端策略取交
/// 集"): the receiving owner runs same-code serial while the sending side
/// would allow parallel — two concurrent sends from the SAME redeemer
/// under one code must still be serialized by the receiver.
#[tokio::test]
async fn dual_policy_intersection_serializes_same_code_sends() {
    let mut chain = RunningChain::spawn("intersect", 1, 1, "serial", "parallel");
    // Give the first send a moment to reach admission first; the assertion
    // is about the receiver serializing them, not about winning a connect
    // race.
    chain.send("send-1", 0, 0, 2 * 1024 * 1024, Duration::ZERO);
    chain.send("send-2", 0, 1, 2 * 1024 * 1024, Duration::from_millis(300));
    chain.judged(
        "the dual-policy matrix",
        |chain| {
            chain.sends_ended_well()?;
            RunningChain::wait_count(
                &chain.owner.stdout,
                "\"type\":\"job_done\"",
                2,
                Duration::from_secs(30),
            )
        },
        |frozen| check_concurrency(frozen, "intersect-owner", false),
    );
}
/// What a thread's three counters moved by: for the tests that read them.
fn cost(before: (u32, u32, u32), after: (u32, u32, u32)) -> (u32, u32, u32) {
    (after.0 - before.0, after.1 - before.1, after.2 - before.2)
}

/// Plan of 2026-11-30 (after review 23), section F.2: a wait of the matrix
/// that runs out after a send has ended reports that send too. The real
/// entry: a chain and one real send; then a wait for a second completion
/// that is not coming. The send's command ran on a thread of its own and
/// is over; the report of the wait still lists it once, with its pipes and
/// its one exit status, next to the chain's own processes.
#[tokio::test]
async fn a_wait_that_runs_out_after_a_send_ended_reports_that_send_too() {
    let mut chain = RunningChain::spawn("one-send", 1, 1, "serial", "parallel");
    let registry = chain.registry.proc.stdout.name.clone().unwrap_or_default();
    chain.send("redeemer-0", 0, 0, 2 * 1024 * 1024, Duration::ZERO);
    // Through the one exit: the send's end, the wait for the one completion,
    // then a wait for a second one that is not coming.
    let text = panic_text(|| {
        chain.judged(
            "the one-send matrix",
            |chain| {
                chain.sends_ended_well()?;
                RunningChain::wait_count(
                    &chain.owner.stdout,
                    "\"type\":\"job_done\"",
                    1,
                    Duration::from_secs(60),
                )?;
                RunningChain::wait_count(
                    &chain.owner.stdout,
                    "\"type\":\"job_done\"",
                    2,
                    Duration::from_millis(1_500),
                )
            },
            |_| Ok(()),
        );
    });
    // The four roles the real chain has, each read in the frozen copy: the
    // send that ended, saying so; the chain's three, still running when the
    // copy was taken, with both their pipes still open (round 26, review
    // 24's R2-08).
    let problems = report_problems(
        &text,
        &[
            ("send-0", How::EndedWell),
            ("one-send-owner", How::Running),
            ("one-send-redeemer-0", How::Running),
            (registry.as_str(), How::Running),
        ],
    );
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// One process's part of a report: from its heading up to the next one;
/// `None` when there is none. It does not panic: a report's lines may be
/// made to carry anything, so no failure of a test may print one of them
/// (round 26, review 24's R2-07).
fn section<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let heading = format!("--- {name} (");
    let from = text.find(&heading)?;
    let rest = &text[from..];
    let to = rest[1..].find("\n--- ").map_or(rest.len(), |at| at + 1);
    Some(&rest[..to])
}

/// What a role's part of a report has to say besides being there once,
/// with both its pipes and one line that states its exit at the start of
/// the line.
#[derive(Clone, Copy)]
enum How {
    /// Nothing more.
    Any,
    /// It was still running when the report was frozen: it says so, and
    /// both its pipes are still open.
    Running,
    /// It had ended well: its one exit says so.
    EndedWell,
}

/// The validator of a chain's report, for the tests that check one (round
/// 26, review 24's R2-07 and R2-08): every role once, with both pipes and
/// one exit at the start of a line, and what else `How` asks of it. What is
/// wrong names the role and the check — never text of the report, whose
/// lines may be made to carry anything. A role that is missing or there
/// more than once is recorded, and the other roles are checked all the
/// same.
fn report_problems(text: &str, roles: &[(&str, How)]) -> Vec<String> {
    let mut problems = Vec::new();
    for (role, how) in roles {
        let times = text.matches(&format!("--- {role} (")).count();
        if times != 1 {
            problems.push(format!("{role} is in the report {times} time(s), not once"));
            continue;
        }
        let Some(part) = section(text, role) else {
            problems.push(format!("{role} has no part behind its heading"));
            continue;
        };
        if !(part.contains(" out: ") && part.contains(" err: ")) {
            problems.push(format!("{role} is without one of its pipes"));
        }
        let exits: Vec<&str> = part
            .lines()
            .filter(|line| line.starts_with("exit status:"))
            .collect();
        if exits.len() != 1 {
            problems.push(format!(
                "{role} states its exit {} time(s) at the start of a line, not once",
                exits.len()
            ));
        }
        let still_open = |pipe: &str| {
            part.lines()
                .any(|line| line.ends_with(&format!("{pipe}: <pipe still open>")))
        };
        match how {
            How::Any => {}
            How::Running => {
                if !exits
                    .iter()
                    .any(|line| line.ends_with("<process still running>"))
                {
                    problems.push(format!("{role} does not say it was still running"));
                }
                if !(still_open("out") && still_open("err")) {
                    problems.push(format!("{role} does not have both its pipes still open"));
                }
            }
            How::EndedWell => {
                if !exits.iter().any(|line| line.ends_with(" 0")) {
                    problems.push(format!("{role} does not say it ended well"));
                }
            }
        }
    }
    problems
}

/// The synthetic markers a report is built to carry for the validator's
/// test: one in every line of it.
const REPORT_MARKERS: [&str; 3] = ["ZQMARKERLINE", "ZQMARKERHEADING", "ZQMARKERSTATUS"];

/// A report built for the validator, a marker in every line of it:
/// `kept-role` once, as a role still running; `twice-role` twice. The role
/// that is missing is not in it at all.
fn tagged_report() -> String {
    let part = |role: &str| {
        format!(
            "--- {role} (milliseconds since the first line of this report; ZQMARKERHEADING):\n\
             [+      0 ms] out: ZQMARKERLINE one\n\
             [+      1 ms] err: ZQMARKERLINE two\n\
             [+      ? ms] out: <pipe still open>\n\
             [+      ? ms] err: <pipe still open>\n\
             exit status: <process still running> ZQMARKERSTATUS\n"
        )
    };
    let mut text = part("kept-role");
    text.push_str(&part("twice-role"));
    text.push_str(&part("twice-role"));
    text
}

/// Round 26 (review 24's R2-07): the validator itself, made to fail in a
/// child copy of this program on a report built for it — a role missing, a
/// role twice — whose every line carries a marker. What is scanned is the
/// real stderr and stdout: neither pipe may show text of the report, and
/// the failures are named by role and check. A missing part used to make
/// the validator panic with the whole report.
#[test]
fn a_failing_validator_names_the_roles_and_shows_no_report_text() {
    const CHILD: &str = "AK_ADMISSION_VALIDATOR_CHILD";
    const TEST: &str = "a_failing_validator_names_the_roles_and_shows_no_report_text";
    if std::env::var_os(CHILD).is_some() {
        // The child: the validator on the report, and its problems asserted
        // empty, as the tests that use it fail.
        let problems = report_problems(
            &tagged_report(),
            &[
                ("kept-role", How::Running),
                ("gone-role", How::Running),
                ("twice-role", How::Any),
            ],
        );
        assert!(problems.is_empty(), "{}", problems.join("\n"));
        return;
    }
    let mut command = std::process::Command::new(std::env::current_exe().expect("this program"));
    command
        .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1");
    let output = command.output().expect("start the child test process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the child must fail");
    assert!(
        stdout.contains("test result: FAILED. 0 passed; 1 failed"),
        "the child must have run this one test"
    );
    // The control: a text that holds all the markers is found to hold
    // them all; then both pipes of the child.
    let all = REPORT_MARKERS.join(" ");
    assert_eq!(
        REPORT_MARKERS
            .iter()
            .filter(|marker| all.contains(**marker))
            .count(),
        REPORT_MARKERS.len(),
        "the scan's control"
    );
    for (pipe, text) in [("stdout", stdout.as_ref()), ("stderr", stderr.as_ref())] {
        let shown: Vec<&str> = REPORT_MARKERS
            .iter()
            .filter(|marker| text.contains(**marker))
            .copied()
            .collect();
        assert!(
            shown.is_empty(),
            "the child's {pipe} shows {shown:?} of the report"
        );
    }
    // The control: the failures are named, by role and check.
    for named in [
        "gone-role is in the report 0 time(s), not once",
        "twice-role is in the report 2 time(s), not once",
    ] {
        assert!(
            stderr.contains(named),
            "the child's stderr does not name {named:?}"
        );
    }
}

/// Round 26 (review 24's R1-8 and its cross-section hint): the chain's own
/// wait, the third entry that reads a buffer and then the clock. A line
/// that comes in between the two — after the first look, before the
/// decision — is taken when it was read strictly before the deadline: one
/// nanosecond before it, it is taken; at it and one nanosecond after it,
/// the wait has run out in time. The line is put into the buffer at the
/// very reading of the clock that lets the wait run out, on a clock this
/// test holds. And what the wait says when it runs out shows the words
/// looked for and the process's name as a report shows any other text —
/// only at that point; the looking itself is by the raw words.
#[test]
fn the_chain_s_wait_takes_a_line_read_before_its_deadline_and_shows_no_word_raw() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let budget = Duration::from_secs(10);
    let past = budget + Duration::from_nanos(1);
    let mut wrong: Vec<String> = Vec::new();
    for (named, offset, taken) in [
        ("the line one nanosecond before the deadline", -1, true),
        ("the line at the deadline", 0, false),
        ("the line one nanosecond after the deadline", 1, false),
    ] {
        let base = Instant::now();
        let read_at = match offset {
            -1 => base + budget - Duration::from_nanos(1),
            0 => base + budget,
            _ => base + budget + Duration::from_nanos(1),
        };
        let reads = Arc::new(AtomicUsize::new(0));
        let log = LineLog::synthetic("owner", &[], &[], false, Watched::Running);
        let lines = Arc::clone(&log.state);
        let read = Arc::clone(&reads);
        let waiter = std::thread::spawn(move || {
            let _held = common::report::hold_clock(move || {
                // The first reading gives the deadline; the second is the
                // wait's reading of the clock behind its first look at the
                // buffer: the line is put in right there, and that same
                // reading says the deadline is past.
                let reading = read.fetch_add(1, Ordering::SeqCst);
                if reading == 1 {
                    lines
                        .lock()
                        .unwrap()
                        .lines
                        .push(TimedLine::read_at(read_at, "in time".to_string()));
                    return base + past;
                }
                base
            });
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                RunningChain::wait_count(&log, "in time", 1, budget)
            })) {
                Ok(waited) => waited,
                Err(_) => Err("the wait panicked".to_string()),
            }
        });
        match waiter.join().expect("the waiter ends") {
            Ok(()) if taken => {}
            Ok(()) => wrong.push(format!("{named}: the wait did not run out")),
            Err(_) if taken => wrong.push(format!(
                "{named}: the wait ran out although the line was read before the deadline"
            )),
            Err(reason) => {
                let ran_out = reason.contains(&format!("waited the full {budget:?}"))
                    && !reason.contains("stopped early");
                if !ran_out {
                    wrong.push(format!("{named}: it did not run out in time"));
                }
            }
        }
    }
    // What the wait says: the words looked for and the process's name,
    // each with a marker inside a path, by category.
    let label = "owner C:\\ZQMARKERNAME dir\\leaf";
    let needle = "the peer wants to send under C:\\ZQMARKERNEEDLE dir\\leaf";
    let running = LineLog::synthetic(label, &[], &[], false, Watched::Running);
    let ended = LineLog::synthetic(label, &[], &[], true, Watched::Exited(exit_status(1)));
    let at_deadline = RunningChain::wait_count(&running, needle, 1, Duration::ZERO)
        .expect_err("no line is there");
    let stopped_early = RunningChain::wait_count(&ended, "never comes", 1, Duration::from_secs(30))
        .expect_err("the process is over");
    let looked_for = "no line of the stdout with at least 1 line(s) containing ";
    for (exit, reason, words_shown, keeps) in [
        (
            "at the deadline",
            &at_deadline,
            "\"the peer wants to send under <path>\"",
            "waited the full",
        ),
        (
            "stopped early",
            &stopped_early,
            "\"never comes\"",
            "stopped early: owner <path> had already ended",
        ),
    ] {
        // The words are shown quoted, as a report shows text that is
        // looked for.
        if !reason.contains(looked_for) || !reason.contains(words_shown) || !reason.contains(keeps)
        {
            wrong.push(format!("{exit}: the reason lost what it had to keep"));
        }
        for (category, marker) in [
            ("the words looked for", "ZQMARKERNEEDLE"),
            ("the process's name", "ZQMARKERNAME"),
        ] {
            if reason.contains(marker) {
                wrong.push(format!("{exit}: the reason shows {category}"));
            }
        }
    }
    // The control: the scan reads the markers.
    assert!(
        label.contains("ZQMARKERNAME") && needle.contains("ZQMARKERNEEDLE"),
        "the scan's control"
    );
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Plan of 2026-11-28 (round 23, sections A and F, and the supplementary
/// plan of the same day): the chain's failure exits — a send that failed, a
/// create that ended badly, a create that ended well and named no code, a
/// concurrency verdict that failed — print the whole panic with none of the
/// secrets review 22 found; every held process once, with both pipes and
/// one exit status; the one-shot next to the chain, on the thread that
/// judges. That thread settles, freezes and reads the registry database
/// once per failure; the thread that ran the one-shot does none of it.
#[test]
fn the_chain_s_failure_exits_print_the_whole_chain_and_no_secret() {
    use common::report::{register_registry, run_python, unregister_registry};
    // A synthetic task code in both forms the parser takes (the symbols
    // are from the Crockford alphabet, as a real one's are).
    const CODE: &str = "AKI1-0Z9Y-0Z9Y-0Z9Y-0Z9Y-0Z9Y-0Z9Y-0Z9Y-0Z9Y";
    const UNGROUPED: &str = "AKI10Z9Y0Z9Y0Z9Y0Z9Y0Z9Y0Z9Y0Z9Y0Z9Y";
    // Another synthetic code, valid in form: the one still in the pipe
    // when the create's exit was first seen.
    const LATE_CODE: &str = "AKI1-2N7C-2N7C-2N7C-2N7C-2N7C-2N7C-2N7C-2N7C";
    // A registry database with none of a registry's tables: it can be read.
    const MAKE_DB: &str = "import sqlite3, sys\nc = sqlite3.connect(sys.argv[1])\nc.close()\n";
    let listening = format!(
        "{{\"type\":\"listening\",\"addr\":\"0.0.0.0:41661\",\"port\":41661,\"fingerprint\":\"{}\",\",\"name\":\"Private Name\",\"mdns\":true,\"candidates\":[\"100.64.164.2:41661\",\"127.0.0.1:41661\"]}}",
        "9f".repeat(32)
    );
    let secrets: [(&str, String); 6] = [
        ("the task code", CODE.to_string()),
        ("the ungrouped task code", UNGROUPED.to_string()),
        ("the daemon's name", "Private Name".to_string()),
        ("an external address", "100.64.164.2".to_string()),
        ("a private directory", "Private Dir".to_string()),
        ("a name's tail word", "Tailword".to_string()),
    ];
    let shown_categories = |text: &str| -> Vec<&str> {
        secrets
            .iter()
            .filter(|(_, secret)| text.contains(secret.as_str()))
            .map(|(category, _)| *category)
            .collect()
    };
    let owner = LineLog::synthetic(
        "cross-code-owner",
        &[
            listening,
            "[task] the peer wants to send 1 file(s) (1 KiB under \"192.0.2.7 Tailword\") into C:\\Private Dir\\leaf".to_string(),
        ],
        &[],
        false,
        Watched::Running,
    );
    let registry = LineLog::synthetic(
        "cross-code",
        &[],
        &["redeem from 1a2b3c4d begun under code revision 1 (pairing a5a5a5a5)".to_string()],
        false,
        Watched::Running,
    );
    hold(&owner);
    hold(&registry);

    // Three real one-shots, each on a thread of its own: a send that has
    // no source to send, a create no registry answers, and a command that
    // ends well and names no code (`--version`: a create cannot be made to
    // end well without its code; this stands in for its exit and output).
    let scratch = tempfile::tempdir().expect("tempdir");
    let path = |name: &str| scratch.path().join(name).to_string_lossy().into_owned();
    let on_a_thread = |tag: &'static str, args: Vec<String>| {
        std::thread::spawn(move || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            run_cli(tag, &args, Duration::from_secs(30), None)
        })
        .join()
        .expect("the thread of the one-shot")
    };
    let fp = "11".repeat(32);
    let failed_send = on_a_thread(
        "late-send",
        [
            "send",
            &path("not-there.bin"),
            "--to",
            "127.0.0.1:1",
            "--fp",
            &fp,
            "--id-dir",
            &path("sender"),
            "--timeout",
            "5",
        ]
        .map(String::from)
        .to_vec(),
    );
    let failed_create = on_a_thread(
        "invite-create",
        [
            "invite",
            "create",
            "--long-lived",
            "--id-dir",
            &path("owner"),
            "--server",
            "127.0.0.1:1",
            "--registry-fp",
            &fp,
        ]
        .map(String::from)
        .to_vec(),
    );
    let codeless = on_a_thread("invite-create", ["--version"].map(String::from).to_vec());
    assert!(!failed_send.success, "a send without its source fails");
    assert!(!failed_create.success, "a create no registry answers fails");
    assert!(
        codeless.success,
        "the stand-in for a codeless create ends well"
    );
    for run in [&failed_send, &failed_create, &codeless] {
        assert_eq!(
            run.own_counts,
            (0, 0, 0),
            "what the thread that ran {} settled, froze and read",
            run.name()
        );
    }

    // A registry database this thread can read.
    let db = scratch.path().join("registry.db");
    let made =
        run_python(&["-c", MAKE_DB, &db.to_string_lossy()]).expect("the snapshot's interpreter");
    assert!(
        made.success(),
        "the interpreter could not make the database"
    );
    // An owner whose events show two tasks in flight where one at a time
    // was required: the verdict that fails on it.
    let events = [
        "{\"type\":\"job_started\"}",
        "{\"type\":\"job_started\"}",
        "{\"type\":\"job_done\"}",
        "{\"type\":\"job_done\"}",
    ]
    .map(String::from);
    let serial_owner = LineLog::synthetic("serial-owner", &events, &[], false, Watched::Running);
    hold(&serial_owner);

    // How a chain ended, for the tests that read it after its one exit.
    struct Ended {
        text: String,
        cost: (u32, u32, u32),
        order: Vec<&'static str>,
        /// How many reports were frozen between the list closing and the
        /// processes being stopped.
        between: Option<u32>,
        /// Whether the chain's directory is gone.
        gone: bool,
    }

    // A chain of waiters with a send in flight — a real process of its
    // list on a thread of its own, which the chain's guard stops — and,
    // when given, the real one-shot that fails at once on a thread of its
    // own. With a database this thread can read when asked; without one
    // when not. The chain's list comes back with it: it is what tells how
    // the chain ended.
    fn chain_of_waiters(
        label: &'static str,
        failing: Option<Vec<String>>,
        with_db: bool,
        db: &Path,
    ) -> (RunningChain, Sends, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        let mut chain = RunningChain {
            chain: Arc::new(DaemonChain::of_waiters(label, tmp)),
            sends: Vec::new(),
        };
        if with_db {
            register_registry(&chain.registry.proc.stdout, db.to_path_buf());
        } else {
            // A case before this one may have registered a registry on
            // this thread: without a database means none.
            unregister_registry();
        }
        // The one-shot that fails at once goes first: the guard joins the
        // threads in the order they were started, and the first that did
        // not end well is the chain's failure — so the send in flight is
        // never waited for by the judgement.
        if let Some(args) = failing {
            let list = chain.chain.sends.clone();
            chain.start("late-send", move || {
                run_cli(
                    "late-send",
                    &args.iter().map(String::as_str).collect::<Vec<&str>>(),
                    Duration::from_secs(30),
                    Some(&list),
                )
            });
        }
        let in_flight_list = chain.chain.sends.clone();
        chain.start("send-1", move || {
            let args: Vec<&str> = ["stun-server", "--bind", "127.0.0.1", "--port", "0"].to_vec();
            run_cli(
                "send-1",
                &args,
                Duration::from_secs(120),
                Some(&in_flight_list),
            )
        });
        // The send is in flight: its line was read.
        {
            let by = Instant::now() + Duration::from_secs(60);
            let read = |sends: &Sends| {
                sends
                    .logs()
                    .iter()
                    .any(|(label, log)| label == "send-1" && !log.snapshot().is_empty())
            };
            while !read(&chain.chain.sends) && Instant::now() < by {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // The list comes back too: it is what tells how the chain ended.
        let list = chain.chain.sends.clone();
        (chain, list, dir)
    }

    // What the chain's one exit cost this thread and how the chain ended,
    // read after the panic.
    let ended_by = |list: &Sends, dir: &Path, text: String, before: (u32, u32, u32)| Ended {
        text,
        cost: cost(before, counts()),
        order: list.in_order().0,
        between: list.freezes_between(),
        gone: !dir.exists(),
    };

    // Each failure exit goes through the chain's one exit, with a database
    // and without: a send that failed, a wait that ran out, a verdict that
    // failed. A failure names the exit, the case and the check.
    let mut wrong: Vec<String> = Vec::new();
    for with_db in [true, false] {
        let side = if with_db {
            "with a database"
        } else {
            "without a database"
        };
        let failing: Vec<String> = [
            "send",
            &path("not-there.bin"),
            "--to",
            "127.0.0.1:1",
            "--fp",
            &fp,
            "--id-dir",
            &path("sender"),
            "--timeout",
            "5",
        ]
        .map(String::from)
        .to_vec();

        // A send that failed: its thread's end is the reason.
        let (chain, list, dir) =
            chain_of_waiters("chain-send", Some(failing.clone()), with_db, &db);
        let before = counts();
        let text = panic_text(|| {
            chain.judged(
                "the chain with a send that failed",
                |chain| chain.sends_ended_well(),
                |_| Ok(()),
            )
        });
        let ended = ended_by(&list, &dir, text, before);
        if !ended.text.contains("late-send send failed (it ended with ") {
            wrong.push(format!(
                "the send that failed, {side}: the reason is not named"
            ));
        }
        // Its own part, through the validator: there once, with both pipes
        // and one exit; what is wrong is recorded by role and check, and
        // the other checks go on (round 26, review 24's R2-07).
        let own = section(&ended.text, "late-send");
        for problem in report_problems(&ended.text, &[("late-send", How::Any)]) {
            wrong.push(format!("the send that failed, {side}: {problem}"));
        }
        let last = failed_send
            .log
            .lines_of(Stream::Stderr)
            .pop()
            .map(|line| line.text)
            .expect("the send wrote an error");
        // Its last line is in its part — when its part is there, which
        // the validator has recorded if it is not.
        if own.is_some_and(|own| !own.contains(&redact(&last))) {
            wrong.push(format!(
                "the send that failed, {side}: its last line is missing"
            ));
        }
        // A wait that ran out.
        let (chain, list, dir) = chain_of_waiters("chain-wait", None, with_db, &db);
        let before = counts();
        let text = panic_text(|| {
            chain.judged(
                "the chain with a wait that ran out",
                |chain| {
                    RunningChain::wait_count(
                        &chain.owner.stdout,
                        "never comes",
                        1,
                        Duration::from_millis(300),
                    )
                },
                |_| Ok(()),
            )
        });
        let waited = ended_by(&list, &dir, text, before);
        if !waited.text.contains("(waited the full 300ms)") {
            wrong.push(format!(
                "the wait that ran out, {side}: the reason is not named"
            ));
        }
        // A verdict that failed: two in flight where one at a time was required.
        let (chain, list, dir) = chain_of_waiters("chain-verdict", None, with_db, &db);
        let before = counts();
        let text = panic_text(|| {
            chain.judged(
                "the chain with a verdict that failed",
                |_| Ok(()),
                |frozen| check_concurrency(frozen, "serial-owner", false),
            )
        });
        let judged_wrong = ended_by(&list, &dir, text, before);
        if !judged_wrong
            .text
            .contains("same-code tasks must be serialized (max in-flight 2)")
        {
            wrong.push(format!(
                "the verdict that failed, {side}: the reason is not named"
            ));
        }

        for (exit, ended, label) in [
            ("the send that failed", &ended, "chain-send"),
            ("the wait that ran out", &waited, "chain-wait"),
            ("the verdict that failed", &judged_wrong, "chain-verdict"),
        ] {
            let expected = if with_db { (1, 1, 1) } else { (1, 1, 0) };
            if ended.cost != expected {
                wrong.push(format!(
                    "{exit}, {side}: the thread settled, froze and read {:?}",
                    ended.cost
                ));
            }
            if ended.order
                != [
                    "list closed",
                    "processes stopped",
                    "threads joined",
                    "chain released",
                ]
            {
                wrong.push(format!(
                    "{exit}, {side}: the chain ended in another order ({:?})",
                    ended.order
                ));
            }
            if ended.between != Some(1) {
                wrong.push(format!(
                    "{exit}, {side}: {} report(s) frozen between the cut and the stop",
                    ended.between.map_or("none".to_string(), |n| n.to_string())
                ));
            }
            if !ended.gone {
                wrong.push(format!(
                    "{exit}, {side}: the chain's directory is still there"
                ));
            }
            // Every role the chain has, through the validator (round 26,
            // review 24's R2-08): the one-shot in flight, the owner, the
            // registry and the two redeemers — each still running when the
            // copy was taken, saying so with both its pipes still open —,
            // and the one-shot that ended, when there is one.
            let mut roles: Vec<(String, How)> = vec![
                ("send-1".to_string(), How::Running),
                (format!("{label}-owner"), How::Running),
                (format!("{label}-registry"), How::Running),
                (format!("{label}-redeemer-0"), How::Running),
                (format!("{label}-redeemer-1"), How::Running),
            ];
            if exit == "the send that failed" {
                roles.push(("late-send".to_string(), How::Any));
            }
            let listed: Vec<(&str, How)> = roles
                .iter()
                .map(|(role, how)| (role.as_str(), *how))
                .collect();
            for problem in report_problems(&ended.text, &listed) {
                wrong.push(format!("{exit}, {side}: {problem}"));
            }
            if with_db {
                if !(ended.text.contains("read from +") && ended.text.contains("\"ok\": true")) {
                    wrong.push(format!("{exit}, {side}: the database was not read"));
                }
            } else if !ended
                .text
                .contains("not taken: no registry database was registered on this thread")
            {
                wrong.push(format!(
                    "{exit}, {side}: the report does not say why it has no snapshot"
                ));
            }
            let shown = shown_categories(&ended.text);
            if !shown.is_empty() {
                wrong.push(format!(
                    "{exit}, {side}: the failure shows {}",
                    shown.join(", ")
                ));
            }
        }
    }

    // A create that ended badly; one that ended well and named no code.
    // These exits have no chain: the create alone is frozen — next to this
    // thread's registry and its database, which the last case above took
    // back.
    register_registry(&registry, db.clone());
    fn judged(exit: impl FnOnce()) -> (String, (u32, u32, u32)) {
        let before = counts();
        let text = panic_text(exit);
        (text, cost(before, counts()))
    }
    let (create, create_cost) = judged(|| {
        created_code(failed_create.clone());
    });
    let (codeless_text, codeless_cost) = judged(|| {
        created_code(codeless.clone());
    });
    for (exit, text, costed) in [
        ("the create that ended badly", &create, create_cost),
        (
            "the create that named no code",
            &codeless_text,
            codeless_cost,
        ),
    ] {
        if costed != (1, 1, 1) {
            wrong.push(format!(
                "{exit}: the thread settled, froze and read {costed:?}"
            ));
        }
        if !(text.contains("read from +") && text.contains("\"ok\": true")) {
            wrong.push(format!(
                "{exit}: the database of this thread's registry is not in the failure"
            ));
        }
        for heading in ["--- cross-code-owner (", "--- cross-code ("] {
            let times = text.matches(heading).count();
            if times != 1 {
                wrong.push(format!("{exit}: {heading} {times} times"));
            }
        }
        let shown = shown_categories(text);
        if !shown.is_empty() {
            wrong.push(format!("{exit}: the failure shows {}", shown.join(", ")));
        }
    }

    assert!(
        create.starts_with("invite create failed (it ended with "),
        "the create that ended badly does not say so"
    );
    if create.matches("--- invite-create (").count() != 1 {
        wrong.push("the create that ended badly: its own part is not there once".to_string());
    }
    assert!(
        codeless_text
            .starts_with("invite create ended well but its output names no AKI1- code line"),
        "the create that named no code does not say so"
    );

    // The code was still in the pipe when the exit was first seen: it is
    // read again from the frozen create, in the one freeze.
    let late = RunOutcome {
        started: true,
        success: true,
        stdout: String::new(),
        stderr: String::new(),
        log: LineLog::synthetic(
            "invite-create",
            &["all set".to_string(), LATE_CODE.to_string()],
            &[],
            true,
            Watched::Exited(exit_status(0)),
        ),
        own_counts: (0, 0, 0),
    };
    let before = counts();
    let code = created_code(late.clone());
    if cost(before, counts()) != (1, 1, 1) {
        wrong.push("the late code: not one settle, one freeze, one read".to_string());
    }
    if code.display != LATE_CODE {
        wrong.push("the late code: another code was taken".to_string());
    }
    // Seen at the first read: nothing is settled, frozen or read.
    let seen = RunOutcome {
        stdout: LATE_CODE.to_string(),
        ..late
    };
    let before = counts();
    let code = created_code(seen);
    if cost(before, counts()) != (0, 0, 0) {
        wrong.push("the code seen at once: something was settled, frozen or read".to_string());
    }
    if code.display != LATE_CODE {
        wrong.push("the code seen at once: another code was taken".to_string());
    }

    // The verdict that passed reads the same copy; the count is the count.
    let frozen = frozen_live();
    check_concurrency(&frozen, "serial-owner", true).expect("two in flight were required");
    if job_concurrency(&events.join("\n")) != (2, 2) || job_concurrency("") != (0, 0) {
        wrong.push("the count of the events".to_string());
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}
/// Plan of 2026-11-28 (supplementary): one failure is one freeze, however
/// its processes are listed — the same instance twice, the bare stderr of
/// a process listed, another process of the same name — and the frozen
/// copy reads nothing more when it is rendered again. The registry's
/// decisions are those since its cursor; its database is read once.
#[test]
fn one_failure_freezes_once_however_its_processes_are_listed() {
    use common::report::{frozen_live_with, register_registry, run_python, set_decision_cursor};
    const MAKE_DB: &str = "import sqlite3, sys\nc = sqlite3.connect(sys.argv[1])\nc.close()\n";
    let ended = |name: &str, lines: &[String]| {
        LineLog::synthetic(name, lines, &[], true, Watched::Exited(exit_status(0)))
    };
    let first = ended("send-1", &["the first send".to_string()]);
    // The same process by its bare stderr: another view of it.
    let bare = LineLog {
        state: Arc::clone(first.stderr.as_ref().expect("a stderr")),
        stderr: None,
        name: Some("send-1 (stderr)".to_string()),
        exit: first.exit.clone(),
    };
    // Another process that happens to have the same name.
    let namesake = ended("send-1", &["another process of the same name".to_string()]);
    let registry = LineLog::synthetic(
        "registry",
        &["v2 pairing registry on tls 127.0.0.1:41661 (db <path>)".to_string()],
        &[
            "v2 registry server listening on tls 127.0.0.1:41661 (registry 9f9f9f9f)".to_string(),
            "redeem from 1a2b3c4d begun under code revision 1, 89999 ms before its deadline (pairing a5a5a5a5)".to_string(),
            "pairing a5a5a5a5 notice 1 to the redeemer 1a2b3c4d: explicit abort by the other participant; enqueued (connection 4)".to_string(),
        ],
        false,
        Watched::Running,
    );
    let owner = LineLog::synthetic(
        "owner",
        &["{\"type\":\"listening\"}".to_string()],
        &[],
        false,
        Watched::Running,
    );
    hold(&first);
    hold(&owner);
    hold(&registry);
    let scratch = tempfile::tempdir().expect("tempdir");
    let db = scratch.path().join("registry.db");
    let made =
        run_python(&["-c", MAKE_DB, &db.to_string_lossy()]).expect("the snapshot's interpreter");
    assert!(
        made.success(),
        "the interpreter could not make the database"
    );
    register_registry(&registry, db);
    set_decision_cursor(&registry, 1);

    let listed = [
        ("send-1", &first),
        ("send-1", &first),
        ("send-1 (stderr)", &bare),
        ("send-1", &namesake),
    ];
    let before = counts();
    let frozen = frozen_live_with(&listed);
    assert_eq!(cost(before, counts()), (1, 1, 1));
    let text = frozen.render();
    frozen.render();
    assert_eq!(cost(before, counts()), (1, 1, 1), "rendering reads nothing");

    let names: Vec<&str> = frozen
        .processes
        .iter()
        .map(|process| process.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["send-1", "owner", "registry", "send-1"],
        "each process once, however it is listed; two processes of one name both stay"
    );
    assert_eq!(text.matches("--- send-1 (").count(), 2, "{text}");
    assert!(!text.contains("--- send-1 (stderr)"), "{text}");
    // The first send keeps its stdout: the bare view was not the one kept.
    assert!(
        // The heading is asserted to be there twice just above.
        section(&text, "send-1").is_some_and(|part| part.contains("the first send")),
        "{text}"
    );
    assert!(text.contains("another process of the same name"), "{text}");
    assert!(
        text.contains("--- registry decisions and notices from its stderr line 1 on"),
        "{text}"
    );
    assert!(
        text.contains("\"ok\": true"),
        "the database of this thread's registry, read:\n{text}"
    );
}

/// What the guard's failing thread fails with: looked for in its text.
const GUARD_MARKER: &str = "the test failed on purpose (marker 6d1c)";

/// How the thread that plays the test thread behaves, for the cases of the
/// guard (plan of 2026-11-30, section F.2).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Play {
    /// It holds the chain, starts the one-shot, reports its five, and
    /// fails through the real exit once it is let to.
    FailsWhenLet,
    /// It is gone before it reports anything: its channel closes.
    GoneBeforeReady,
    /// It reports nothing in time.
    NeverReady,
    /// One of the five is over already when it reports.
    OneAlreadyOver,
    /// It reports its five, all running, with the holder holding — and the
    /// outer thread withholds the permit (round 26, review 24's R2-09).
    WithholdsThePermit,
}

/// What the outer thread tells the thread that plays the test thread.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OuterSays {
    /// The five run and the holder holds: fail, through the real exit.
    Fail,
    /// A precondition did not hold: do not fail; end the chain normally.
    Cancel,
}

/// What one case of the guard showed. It is collected first — nothing in
/// [`guard_case`] asserts — and judged by the tests once every thread is
/// done. A reason carries a state or a count, never a report.
#[derive(Debug)]
struct GuardSeen {
    /// Whether the failing thread was let to fail.
    let_to_fail: bool,
    /// Whether the outer thread withheld the permit, the preconditions
    /// holding.
    permit_withheld: bool,
    /// Whether the channel to the player was still connected when the
    /// permit was withheld: the cancel was taken by it.
    channel_open: bool,
    /// How many characters the player said while the permit was withheld,
    /// when it said anything — never what it said.
    said_while_withheld: Option<usize>,
    /// The five handles before it was let to fail, or why it was not.
    before: Result<Vec<&'static str>, String>,
    /// How many held the chain when the holder said it holds, or why it
    /// said nothing.
    holder_before: Result<usize, String>,
    /// What the failing thread said when it was gone, when it did.
    gone: Option<String>,
    /// The five after the guard unwound, read while the holder still held.
    after: Vec<&'static str>,
    /// Whether the holder still held when they were read after.
    holder_held_after: bool,
    /// Whether the holder was released and let go in time.
    holder_released: Result<(), String>,
    /// How the chain ended, and how many reports were frozen between the
    /// list closing and the processes being stopped.
    order: Vec<&'static str>,
    between: Option<u32>,
    /// Whether the late launch started a command, and how many one-shots
    /// were ever started through the list.
    late: Option<(bool, u32)>,
    /// Whether the thread that played the test thread ended without a
    /// panic.
    played: Result<(), String>,
    /// How many of the five still had a pipe that was not at its end once
    /// the chain was down and every thread was waited for.
    pipes_open: usize,
    /// Whether the chain's directory is gone.
    gone_dir: bool,
}

/// One case of the guard, played out to its end. Four real processes that
/// only wait and one one-shot in flight, all started through the list and
/// the guard the three matrix tests use; "ended" is read on the five
/// original handles. The holder holds its own reference to the chain and
/// says so; only the outer thread's word lets it go, and it says so when
/// it is not released in time. The outer thread lets the failing thread
/// fail only once it has read the five handles as running and the holder
/// as holding — otherwise it cancels, which is not the permit to fail. One
/// case has the preconditions hold and the outer thread withhold the
/// permit all the same, for a bounded while, before it cancels.
/// After the guard unwound it reads the same five again while the holder
/// still holds, and releases the holder only then. Whatever was seen, the
/// outer thread brings the chain down, lets every waiter go and waits for
/// every thread before it returns (review 24: the holder once let go of
/// its reference on a timeout of its own, and the outer thread released
/// the failing thread whatever it had read). `ready` is how long the
/// outer thread waits for the player to report its five: starting five
/// processes of this program has taken half a minute on this machine, so
/// a case that is to succeed gives it much more than that.
fn guard_case(play: Play, ready: Duration) -> GuardSeen {
    use std::sync::atomic::{AtomicBool, Ordering};
    const WAIT: Duration = Duration::from_secs(60);
    /// How long the outer thread withholds the permit, watching that the
    /// player says nothing meanwhile.
    const HOLD: Duration = Duration::from_millis(500);
    const STAND_IN: [&str; 5] = ["stun-server", "--bind", "127.0.0.1", "--port", "0"];
    type Child = Arc<Mutex<std::process::Child>>;
    /// Sets its flag when it goes, also on a panic: what a waiting thread
    /// is released by.
    struct Release(Arc<AtomicBool>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    fn wait_for(flag: &AtomicBool) -> bool {
        let until = Instant::now() + WAIT;
        while Instant::now() < until {
            if flag.load(Ordering::SeqCst) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }
    /// What the process of a handle is, read on the handle itself.
    fn state(child: &Child) -> &'static str {
        match child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .try_wait()
        {
            Ok(None) => "running",
            Ok(Some(_)) => "ended",
            Err(_) => "unknown",
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().to_path_buf();
    let holder_go = Arc::new(AtomicBool::new(false));
    let late_go = Arc::new(AtomicBool::new(false));
    let (held_tx, held_rx) = std::sync::mpsc::channel::<Arc<DaemonChain>>();
    let (weak_tx, weak_rx) = std::sync::mpsc::channel::<std::sync::Weak<DaemonChain>>();
    let (holder_ready_tx, holder_ready_rx) = std::sync::mpsc::channel::<usize>();
    let (holder_done_tx, holder_done_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<(Vec<Child>, Vec<LineLog>, Sends)>();
    let (say_tx, say_rx) = std::sync::mpsc::channel::<OuterSays>();
    let (gone_tx, gone_rx) = std::sync::mpsc::channel::<String>();
    let (late_tx, late_rx) = std::sync::mpsc::channel::<(bool, u32)>();
    let mut handles: Vec<Child> = Vec::new();
    let mut logs: Vec<LineLog> = Vec::new();
    let mut list: Option<Sends> = None;
    let mut weak: Option<std::sync::Weak<DaemonChain>> = None;
    let not_reported = "the player did not report its five".to_string();
    let mut seen = GuardSeen {
        let_to_fail: false,
        permit_withheld: false,
        channel_open: false,
        said_while_withheld: None,
        before: Err(not_reported.clone()),
        holder_before: Err("the holder said nothing".to_string()),
        gone: None,
        after: Vec::new(),
        holder_held_after: false,
        holder_released: Err("the holder did not let go".to_string()),
        order: Vec::new(),
        between: None,
        late: None,
        played: Err("the player did not end".to_string()),
        pipes_open: 0,
        gone_dir: false,
    };
    std::thread::scope(|scope| {
        let _holder_goes = Release(Arc::clone(&holder_go));
        let (player_late, _late_goes) = (Arc::clone(&late_go), Release(Arc::clone(&late_go)));
        // The holder: its own reference to the chain, taken from the
        // player; it says how many hold the chain with it, and lets go
        // only on the outer thread's word — or says that none came.
        let holder_flag = Arc::clone(&holder_go);
        let holder = scope.spawn(move || {
            let Ok(held) = held_rx.recv_timeout(WAIT) else {
                return;
            };
            holder_ready_tx.send(Arc::strong_count(&held)).ok();
            let released = wait_for(&holder_flag);
            drop(held);
            let said = if released {
                Ok(())
            } else {
                Err("the holder was not released in time".to_string())
            };
            holder_done_tx.send(said).ok();
        });

        // The thread that plays the test thread: it holds the chain, and
        // does what the case says.
        let player = scope.spawn(move || {
            let chain = Arc::new(DaemonChain::of_waiters("left-behind", tmp));
            let _ = held_tx.send(Arc::clone(&chain));
            let _ = weak_tx.send(Arc::downgrade(&chain));
            let mut guard = RunningChain {
                chain: Arc::clone(&chain),
                sends: Vec::new(),
            };
            // A one-shot of the chain in flight, on a thread the guard
            // owns — as a send is.
            {
                let chain = Arc::clone(&chain);
                guard.start("stand-in", move || {
                    chain.one_shot("stand-in", &STAND_IN, Duration::from_secs(180))
                });
            }
            // A launch that arrives once the outer thread brings the chain
            // down. Its reference is one of the five that hold the chain
            // while the case runs (counted below), and one of the two left
            // once the player has ended.
            scope.spawn({
                let chain = Arc::clone(&chain);
                let late_flag = Arc::clone(&player_late);
                move || {
                    wait_for(&late_flag);
                    let started = chain
                        .one_shot("late", &STAND_IN, Duration::from_secs(180))
                        .started;
                    let ever = chain.sends.started();
                    let _ = late_tx.send((started, ever));
                }
            });
            match play {
                Play::GoneBeforeReady => {
                    drop(guard);
                    return;
                }
                Play::NeverReady => {
                    // It reports nothing; it holds the chain until the outer
                    // thread's word comes, and ends normally then.
                    let _ = say_rx.recv_timeout(WAIT);
                    drop(guard);
                    return;
                }
                _ => {}
            }
            let until = Instant::now() + WAIT;
            let in_flight = loop {
                if let Some(in_flight) = chain.sends.last_running() {
                    break in_flight;
                }
                if Instant::now() >= until {
                    drop(guard);
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            in_flight.log.wait_for("stun responder on udp", WAIT);
            let five: Vec<Child> = [
                Arc::clone(&chain.registry.proc.child),
                Arc::clone(&chain.owner.child),
                Arc::clone(&chain.redeemers[0].child),
                Arc::clone(&chain.redeemers[1].child),
                in_flight.child,
            ]
            .into();
            if play == Play::OneAlreadyOver {
                let _ = Proc::stop_child(&five[3]);
            }
            // The five logs go with the handles: the test reads how the
            // pipes of the five ended.
            let reported: Vec<LineLog> = [
                chain.registry.proc.stdout.clone(),
                chain.owner.stdout.clone(),
                chain.redeemers[0].stdout.clone(),
                chain.redeemers[1].stdout.clone(),
                in_flight.log.clone(),
            ]
            .into();
            let _ = ready_tx.send((five, reported, chain.sends.clone()));
            match say_rx.recv_timeout(WAIT) {
                Ok(OuterSays::Fail) => {
                    // The real failure exit: the cut, the stop, the join,
                    // the release — and the panic with the copy taken at
                    // the cut.
                    let what = GUARD_MARKER.to_string();
                    let text = panic_text(move || {
                        guard.judged("the guard's case", |_| Err(what), |_| Ok(()));
                    });
                    let _ = gone_tx.send(text);
                }
                _ => {
                    drop(guard);
                    let _ = gone_tx.send("cancelled: the chain ended normally".to_string());
                }
            }
        });

        // What was seen is collected first; nothing here asserts.
        weak = weak_rx.recv_timeout(WAIT).ok();
        match ready_rx.recv_timeout(ready) {
            Ok((five, reported, sends)) => {
                handles = five;
                logs = reported;
                list = Some(sends);
                seen.holder_before = holder_ready_rx
                    .recv_timeout(ready)
                    .map_err(|why| format!("the holder did not say that it holds: {why}"));
                let states = handles.iter().map(state).collect::<Vec<_>>();
                // Who holds the chain is counted on the chain itself, off
                // the weak reference the player handed out: the player,
                // its guard, the holder, the thread of the one-shot in
                // flight and the thread of the late launch are five; the
                // holder gone leaves four. The holder's word about how
                // many hold it comes on top.
                let holders = weak.as_ref().map_or(0, std::sync::Weak::strong_count);
                let holder_holds =
                    holders == 5 && matches!(seen.holder_before, Ok(count) if count >= 2);
                if states.iter().all(|state| *state == "running") && holder_holds {
                    seen.before = Ok(states);
                    if play == Play::WithholdsThePermit {
                        // Ready, the holder holding — and the permit is
                        // withheld (round 26, review 24's R2-09): for a
                        // bounded while the player must say nothing; then
                        // the cancel ends its chain normally. A failure
                        // here would be one nobody permitted.
                        seen.permit_withheld = true;
                        seen.said_while_withheld =
                            gone_rx.recv_timeout(HOLD).ok().map(|said| said.len());
                        seen.channel_open = say_tx.send(OuterSays::Cancel).is_ok();
                    } else {
                        seen.let_to_fail = say_tx.send(OuterSays::Fail).is_ok();
                    }
                } else {
                    seen.before = Err(format!(
                        "the five were {states:?}, {holders} hold the chain and the holder's \
                         word is {:?} before it was let to fail",
                        seen.holder_before
                    ));
                    let _ = say_tx.send(OuterSays::Cancel);
                }
                seen.gone = gone_rx.recv_timeout(WAIT).ok();
            }
            Err(why) => {
                seen.before = Err(format!("{not_reported}: {why}"));
                let _ = say_tx.send(OuterSays::Cancel);
            }
        }
        // The player has ended, so its reference and its guard's are gone
        // (the player's waits are bounded, so this ends): the same five,
        // and who holds the chain now — the holder and the thread of the
        // late launch are two; the holder gone leaves one.
        seen.played = player
            .join()
            .map_err(|_| "the thread that played the test thread panicked".to_string());
        seen.after = handles.iter().map(state).collect();
        seen.holder_held_after = weak.as_ref().is_some_and(|weak| weak.strong_count() == 2);
        // The fallback, whatever was seen: nothing of this test outlives
        // it. The cancel is never the permit to fail.
        for child in &handles {
            let _ = Proc::stop_child(child);
        }
        // Both pipes of each of the five reach their end once its process
        // is gone: the threads that read them are let to finish (round 26).
        // Read for as long as it takes, within a bound.
        let by = Instant::now() + Duration::from_secs(5);
        loop {
            seen.pipes_open = logs.iter().filter(|log| !log.pipes_ended()).count();
            if seen.pipes_open == 0 || Instant::now() >= by {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = say_tx.send(OuterSays::Cancel);
        holder_go.store(true, Ordering::SeqCst);
        late_go.store(true, Ordering::SeqCst);
        seen.holder_released = holder_done_rx
            .recv_timeout(WAIT)
            .unwrap_or_else(|why| Err(format!("the holder did not let go: {why}")));
        seen.late = late_rx.recv_timeout(WAIT).ok();
        let _ = holder.join();
    });
    if let Some(list) = &list {
        seen.order = list.in_order().0;
        seen.between = list.freezes_between();
    }
    seen.gone_dir = !dir.exists();
    seen
}
/// Plan of 2026-11-28 (supplementary), rewritten on 2026-11-30 (review 24):
/// a test that fails while another of its threads still holds its chain —
/// with a one-shot of the chain in flight — leaves no process of the chain
/// behind, and the holder of that other reference outlives the guard. The
/// roles are synthetic and the processes are real: four `ak-cli
/// stun-server` and one one-shot in flight, all started through the list
/// and the guard the three matrix tests use. "Ended" is read on the five
/// original handles: a handle answers `try_wait` with a status once its
/// process is gone. The failing thread is let to fail only after the outer
/// thread has read the five handles as running with the holder holding;
/// after the guard unwound the five are read again as ended while the
/// holder still holds. The failing thread fails through the real failure
/// exit, so the order is observed too: the list closes, one report is
/// frozen while everything still runs, the processes end, the threads are
/// waited for, and the chain goes last. A launch that arrives after the
/// chain ended starts nothing. The exit is counted by lines that start
/// with `exit status:`, for what the platform writes after the colon is
/// its own (`exit code: 1` on Windows, `exit status: 1` on Linux).
#[test]
fn matrix_guard_reaps_children_while_a_worker_holds_the_chain() {
    let seen = guard_case(Play::FailsWhenLet, Duration::from_secs(120));
    let mut wrong: Vec<String> = Vec::new();
    if !seen.let_to_fail {
        wrong.push("the failing thread was not let to fail".to_string());
    }
    if seen.before != Ok(vec!["running"; 5]) {
        wrong.push(format!("before it was let to fail: {:?}", seen.before));
    }
    if !matches!(seen.holder_before, Ok(count) if count >= 2) {
        wrong.push(format!(
            "the holder did not say that it holds: {:?}",
            seen.holder_before
        ));
    }
    match &seen.gone {
        Some(text) if text.contains(GUARD_MARKER) => {}
        _ => wrong.push("the failing thread did not fail with its marker".to_string()),
    }
    if seen.after != ["ended"; 5] {
        wrong.push(format!("after the guard unwound: {:?}", seen.after));
    }
    if !seen.holder_held_after {
        wrong.push("the holder had let go when the five were read after".to_string());
    }
    if let Err(why) = &seen.holder_released {
        wrong.push(why.clone());
    }
    if seen.order
        != [
            "list closed",
            "processes stopped",
            "threads joined",
            "chain released",
        ]
    {
        wrong.push(format!(
            "the chain ended in another order: {:?}",
            seen.order
        ));
    }
    if seen.between != Some(1) {
        wrong.push(format!(
            "{} report(s) were frozen between the cut and the stop",
            seen.between.map_or("none".to_string(), |n| n.to_string())
        ));
    }
    if seen.late != Some((false, 1)) {
        wrong.push(format!("the late launch: {:?}", seen.late));
    }
    if let Err(why) = &seen.played {
        wrong.push(why.clone());
    }
    // Both pipes of each of the five ended (round 26).
    if seen.pipes_open != 0 {
        wrong.push(format!(
            "{} of the five still had a pipe that was not at its end",
            seen.pipes_open
        ));
    }
    if !seen.gone_dir {
        wrong.push("the chain's directory is still there".to_string());
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Round 26 (review 24's R2-09; the plan of 2026-11-28, section F.2): the
/// controlled red case that had no test — ready, the channel to the player
/// still connected, the holder holding, and the outer thread withholds the
/// permit. The preconditions hold, so a failure would have been the real
/// one; none is let: for a bounded while the player says nothing, and then
/// the cancel ends its chain normally, without the guard's failure marker.
/// That is the case's own negative — the permit withheld — and it is clean:
/// the cancel is what ended the player, the five original handles are
/// reclaimed, both pipes of each of the five reach their end, the worker's
/// thread and the holder's are joined, and the chain's directory goes last.
#[test]
fn the_guard_case_with_the_permit_withheld_ends_by_the_cancel_and_never_fails() {
    let seen = guard_case(Play::WithholdsThePermit, Duration::from_secs(120));
    let mut wrong: Vec<String> = Vec::new();
    // The preconditions held: a failure would have been let.
    if seen.before != Ok(vec!["running"; 5]) {
        wrong.push(format!(
            "the five were not read as running before the permit was withheld: {:?}",
            seen.before
        ));
    }
    if !matches!(seen.holder_before, Ok(count) if count >= 2) {
        wrong.push(format!(
            "the holder did not say that it holds: {:?}",
            seen.holder_before
        ));
    }
    // The permit was withheld, on a channel still connected.
    if !seen.permit_withheld {
        wrong.push("the permit was not withheld".to_string());
    }
    if !seen.channel_open {
        wrong.push("the channel to the player was gone before it was cancelled".to_string());
    }
    if let Some(characters) = seen.said_while_withheld {
        wrong.push(format!(
            "the player said something ({characters} character(s)) while the permit was withheld"
        ));
    }
    if seen.let_to_fail {
        wrong.push("let to fail although the permit was withheld".to_string());
    }
    // The cancel ended the player.
    match seen.gone.as_deref() {
        Some("cancelled: the chain ended normally") => {}
        _ => wrong.push("the player did not end by the cancel".to_string()),
    }
    if seen
        .gone
        .as_deref()
        .is_some_and(|text| text.contains(GUARD_MARKER))
    {
        wrong.push("it failed through the exit".to_string());
    }
    // The original handles were reclaimed.
    if seen.after != ["ended"; 5] {
        wrong.push(format!("after the player ended: {:?}", seen.after));
    }
    // Both pipes of each of the five ended.
    if seen.pipes_open != 0 {
        wrong.push(format!(
            "{} of the five still had a pipe that was not at its end",
            seen.pipes_open
        ));
    }
    // The holder's thread and the player's were joined; the chain ended
    // as a normal end does, with no report frozen.
    if let Err(why) = &seen.holder_released {
        wrong.push(why.clone());
    }
    if let Err(why) = &seen.played {
        wrong.push(why.clone());
    }
    if seen.order
        != [
            "list closed",
            "processes stopped",
            "threads joined",
            "chain released",
        ]
    {
        wrong.push(format!(
            "the chain ended in another order: {:?}",
            seen.order
        ));
    }
    if seen.between != Some(0) {
        wrong.push(format!(
            "{} report(s) were frozen on an end by the cancel",
            seen.between.map_or("none".to_string(), |n| n.to_string())
        ));
    }
    if seen.late != Some((false, 1)) {
        wrong.push(format!("the late launch: {:?}", seen.late));
    }
    // The directory last.
    if !seen.gone_dir {
        wrong.push("the chain's directory is still there".to_string());
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Plan of 2026-11-30 (review 24), section F.2: when a precondition of the
/// guard's case does not hold — one of the five is over already, the
/// thread that plays the test thread is gone before it reports, or it
/// reports nothing in time — the failing thread is not let to fail: it is
/// cancelled, which is not the permit, and the chain ends normally. Every
/// case is red on its own precondition and clean: no process outlives it,
/// the holder is released, every thread ends, the directory goes.
#[test]
fn the_guard_case_is_not_let_to_fail_when_a_precondition_does_not_hold() {
    for (play, named, ready) in [
        (
            Play::OneAlreadyOver,
            "one of the five over already",
            Duration::from_secs(120),
        ),
        (
            Play::GoneBeforeReady,
            "the thread gone before it reported",
            Duration::from_secs(120),
        ),
        (
            Play::NeverReady,
            "nothing reported in time",
            Duration::from_secs(20),
        ),
    ] {
        let seen = guard_case(play, ready);
        let mut wrong: Vec<String> = Vec::new();
        if seen.let_to_fail {
            wrong.push("let to fail although a precondition did not hold".to_string());
        }
        if seen.before.is_ok() {
            wrong.push("the five were taken for running".to_string());
        }
        if seen
            .gone
            .as_deref()
            .is_some_and(|text| text.contains(GUARD_MARKER))
        {
            wrong.push("it failed through the exit".to_string());
        }
        if seen.after.contains(&"running") {
            wrong.push(format!(
                "a process of the chain outlived the case: {:?}",
                seen.after
            ));
        }
        if let Err(why) = &seen.holder_released {
            wrong.push(why.clone());
        }
        if let Err(why) = &seen.played {
            wrong.push(why.clone());
        }
        // Both pipes of each of the five ended (round 26).
        if seen.pipes_open != 0 {
            wrong.push(format!(
                "{} of the five still had a pipe that was not at its end",
                seen.pipes_open
            ));
        }
        if !seen.gone_dir {
            wrong.push("the chain's directory is still there".to_string());
        }
        eprintln!(
            "{named}: {}",
            seen.before.as_ref().err().cloned().unwrap_or_default()
        );
        assert!(wrong.is_empty(), "{named}:\n{}", wrong.join("\n"));
    }
}

/// …and once in a child copy of this program on Windows, the way a test's
/// output was captured when the first matrix run left processes behind:
/// the two pipes of the child are read to their end by this test, which
/// they reach by themselves, for no process of the chain outlives the
/// child's test.
#[cfg(windows)]
#[test]
fn the_guard_case_in_a_child_copy_ends_with_its_pipes() {
    const CHILD: &str = "AK_ADMISSION_GUARD_CHILD";
    const TEST: &str = "the_guard_case_in_a_child_copy_ends_with_its_pipes";
    if std::env::var_os(CHILD).is_some() {
        matrix_guard_reaps_children_while_a_worker_holds_the_chain();
        return;
    }
    let mut command = std::process::Command::new(std::env::current_exe().expect("this program"));
    command
        .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1");
    let began = Instant::now();
    let output = command.output().expect("start the child test process");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let mut wrong: Vec<String> = Vec::new();
    if !output.status.success() {
        wrong.push(format!(
            "the child copy did not pass (it took {:?})",
            began.elapsed()
        ));
    }
    if !text.contains("test result: ok. 1 passed; 0 failed") {
        wrong.push("the child copy did not run this one test".to_string());
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Plan of 2026-11-30 (review 24), section F.2: a late start is either in
/// the picture taken at the cut, or was never started. The start is kept
/// at a gate outside the list's lock until the test lets it take the lock;
/// the test either closes the list first — the late start finds it closed
/// and starts nothing — or lets the start win the lock first — it is in
/// the picture once, with the handle that stops it. Real programs, on
/// threads of their own.
#[test]
fn a_late_start_is_either_in_the_cut_picture_or_never_started() {
    let args: Vec<String> = ["--version"].map(String::from).to_vec();
    let mut wrong: Vec<String> = Vec::new();

    // The late start loses the lock: the list is closed while it waits.
    let sends = Sends::default();
    let (at_gate_tx, at_gate_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let list = sends.clone();
    let late_args = args.clone();
    let starter = std::thread::spawn(move || {
        let _gate = hold_launches(move || {
            at_gate_tx.send(()).expect("the test is waiting");
            go_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("the test lets it go");
        });
        list.launch("late", &late_args).is_some()
    });
    at_gate_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the late start is at the gate");
    let picture = sends.close();
    go_tx.send(()).expect("the late start is waiting");
    if starter.join().expect("the starter ends") {
        wrong.push("a start after the cut was started".to_string());
    }
    if sends.started() != 0 {
        wrong.push(format!(
            "{} start(s) were made after the cut",
            sends.started()
        ));
    }
    if !picture.running.is_empty() || !picture.ended.is_empty() {
        wrong.push("the picture taken at the cut holds a command".to_string());
    }

    // The late start wins the lock: it is in the picture, once.
    let sends = Sends::default();
    let (at_gate_tx, at_gate_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let list = sends.clone();
    let late_args = args.clone();
    let starter = std::thread::spawn(move || {
        let _gate = hold_launches(move || {
            at_gate_tx.send(()).expect("the test is waiting");
            go_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("the test lets it go");
        });
        // The registration is kept until the test says so: the command
        // stays on the list as in flight while the picture is taken.
        list.launch("late", &late_args).map(|(run, registered)| {
            let _ = done_rx.recv_timeout(Duration::from_secs(30));
            drop(registered);
            run
        })
    });
    at_gate_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the late start is at the gate");
    go_tx.send(()).expect("the late start is waiting");
    let by = Instant::now() + Duration::from_secs(30);
    while sends.started() != 1 && Instant::now() < by {
        std::thread::sleep(Duration::from_millis(5));
    }
    let picture = sends.close();
    if sends.started() != 1 || picture.running.len() != 1 {
        wrong.push(format!(
            "the start that won the lock: {} started, {} in the picture",
            sends.started(),
            picture.running.len()
        ));
    }
    // The handle in the picture is the one that ends the command.
    for flight in &picture.running {
        let _ = Proc::stop_child(&flight.child);
    }
    if !sends.is_closed() {
        wrong.push("the list is not closed".to_string());
    }
    let _ = done_tx.send(());
    drop(starter.join().expect("the starter ends"));
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

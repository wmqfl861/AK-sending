//! Automatic pairing orchestration (wave 21, task A6).
//!
//! This module tree binds the wave-20 deliverables into one end-to-end
//! pairing flow over the **real** v2 control plane:
//!
//! * [`crate::pairing::client`] — [`crate::pairing::RegistryClient`]: a real v2 control client (pinned
//!   TLS 1.3 over `ak-signal::server_v2::tls::connect_pinned`, the frozen
//!   `hello2` signature domains, the frozen frame codec) with a single
//!   reader task, bounded inboxes, idempotent request round-trips and
//!   reconnect. It speaks byte-exactly what the authoritative registry
//!   server verifies. (The wave-20 `ak_signal::client_v2::ClientV2` was
//!   developed in parallel against a scripted fake registry and diverged
//!   from the shipped server on three handshake constants — ALPN token,
//!   pin semantics, TLS-exporter label — so it cannot complete the opening
//!   exchange against `serve_v2`; the details are recorded in the module
//!   docs of [`crate::pairing::client`].)
//! * [`crate::pairing::transport`] — [`crate::pairing::RealTransport`]: the wave-21 real adapter that
//!   implements [`crate::runtime::transport::PairingTransport`] over
//!   [`crate::pairing::RegistryClient`] and plugs into
//!   [`crate::runtime::RuntimeConfig::transport`], the injection seam the
//!   wave-20 runtime left open.
//! * [`crate::pairing::orchestrator`] — [`crate::pairing::PairingOrchestrator`]: the owner/redeemer
//!   orchestration of the frozen pairing transcript
//!   (`InviteClaim` → `InviteRedeem` → offer → `PairChallenge` →
//!   `PairProof` → `PairPrepared` → `PairCommit` → local trust-book apply
//!   → `PairApplied` → `PairReady`), with the `ak-store` pairing journal
//!   for crash recovery and `ak-identity::PeerBookStore` for transactional
//!   `peers.book` writes.
//!
//! Everything here is endpoint-side: invite secrets and `auth_key` values
//! never leave this device, and every server-visible artefact is a fixed,
//! bounded, structured control message (ADR-001).
//!
//! ## Deviations from the wave-21 brief, and why
//!
//! * The brief sketches `create_invite` as
//!   `generate → journal.record_pending → claim`. The frozen
//!   `ak-store::PairingJournal` is **pairing-transaction** scoped: its
//!   identity key is the server-assigned `pairing_id`, which does not
//!   exist at claim time, and a placeholder key would conflate the several
//!   distinct transactions a long-lived code can produce. Journal entries
//!   are therefore recorded at the moment each pairing transaction comes
//!   into existence (redeem acknowledgment on the redeemer, redeem offer
//!   on the owner) — before any proof is exchanged, which is the crash
//!   window that matters.
//! * The brief sequences `send_pair_prepared` after `PairCommit`. The
//!   frozen server commits exactly when **both** `PairPrepared` frames
//!   have arrived, so the orchestrator sends its `PairPrepared` right
//!   after its proof and then awaits `PairCommit` (the only order the
//!   frozen state machine accepts).
#![forbid(unsafe_code)]

pub mod client;
/// One line of the pairing trace the T03 integration test asks for (Q-N3
/// recurrence, 2026-11-27). `AK_PAIR_DIAG` on the process turns it on, and
/// it goes to the `ak_pair_diag` log target, so nothing is written unless a
/// logger with that target enabled is installed as well — only that test
/// does both. A line names the side and the step and counts milliseconds
/// from the redeem deadline (negative is before it); it never carries a
/// code, a key or an id beyond the first four bytes of a pairing id, which
/// only tell one round from another. A failed flow is named by the class of
/// its failure, never by a message that could carry a path or a full id.
macro_rules! pair_diag {
    ($($arg:tt)*) => {
        if $crate::pairing::pair_diag_enabled() {
            log::info!(target: "ak_pair_diag", $($arg)*);
        }
    };
}
pub(crate) use pair_diag;

/// Whether the pairing trace is on: `AK_PAIR_DIAG` non-empty on the process
/// (read once) AND a logger that lets `ak_pair_diag` through at `info`.
/// Whatever a line would cost — a frame description, an id prefix, a place
/// in a reader's count — is built only behind this (review 21), so a
/// process without the trace neither writes nor builds any of it. The
/// logger is asked every time, not cached: one may be installed after the
/// first frame.
pub(crate) fn pair_diag_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("AK_PAIR_DIAG").is_some_and(|value| !value.is_empty()))
        && log::log_enabled!(target: "ak_pair_diag", log::Level::Info)
}

/// Test-only: how many id prefixes the trace built (the switch tests prove
/// that none is built while the trace is off).
#[cfg(test)]
pub(crate) static ID_PREFIXES_BUILT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The first four bytes of an id as hex, for the pairing trace (review 20:
/// the registry's lines carry the same prefix).
pub(crate) fn id_prefix(id: &[u8]) -> String {
    #[cfg(test)]
    ID_PREFIXES_BUILT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    id.iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Test support of the pairing trace (`#[cfg(test)]`): a logger that keeps
/// the `ak_pair_diag` lines in memory, and the re-exec that gives one test
/// a process of its own. The trace's switch has process-wide state — the
/// environment read once, the one logger per process — so a test that
/// changes either runs its body in a child copy of this test executable.
#[cfg(test)]
pub(crate) mod diag_test {
    use std::sync::{Arc, Mutex as StdMutex};

    /// The positions the switch has.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Switch {
        /// `AK_PAIR_DIAG` unset, under a logger that would show the trace.
        Off,
        /// `AK_PAIR_DIAG=1`, under a logger that shows `info` but keeps
        /// `ak_pair_diag` out (the strict half: the log crate's own level
        /// check lets the line through, only the target refuses it).
        LevelOff,
        /// `AK_PAIR_DIAG=1`, under a logger that shows `ak_pair_diag`.
        On,
    }

    impl Switch {
        /// The name a child is started under.
        fn name(self) -> &'static str {
            match self {
                Switch::Off => "off",
                Switch::LevelOff => "level-off",
                Switch::On => "on",
            }
        }
    }

    /// Names the child run of a test; the value says under which switch.
    pub(crate) const CHILD_VAR: &str = "AK_SESSION_PAIR_DIAG_CHILD";

    /// Which check a child fails on purpose (review 23: the leak test of
    /// the failure channel; review 24: the checks of one real test, and a
    /// panic that is not a check's). Set by the parent of that child.
    pub(crate) const FAULT_VAR: &str = "AK_SESSION_PAIR_DIAG_FAULT";

    /// Names the process that is to stand in as the parent of a child
    /// failing on purpose: the leak test, run once more in the parent's
    /// place, so that what it prints at the end is read from a pipe.
    pub(crate) const PARENT_VAR: &str = "AK_SESSION_PAIR_DIAG_PARENT";

    /// The checks a child fails on purpose, one per run. Each is a real
    /// check of a diag test, given something to trip on: a captured line
    /// that carries a full pairing id and a code.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Fault {
        /// `closing_line`: the line does not start with its head.
        ClosingLineHead,
        /// `closing_line`: the line does not end with its tail.
        ClosingLine,
        /// `clock_line`: the line does not start with its head.
        ClockLineHead,
        /// `clock_line`: the line does not end with its tail.
        ClockLine,
        /// `nothing_private`: a line carries a full pairing id and the code.
        NothingPrivate,
        /// `Traced::the_one`: no line contains the needle.
        TheOne,
        /// `Traced::before`: no line contains the first needle.
        Before,
        /// `Traced::before`: no line contains the second needle.
        BeforeSecond,
        /// `Traced::assert_lines`: another number of lines was written.
        Lines,
        /// `Traced::assert_lines`: one line is not the expected one.
        LinesLine,
        /// `Traced::is_line`: the line is not the expected one.
        IsLine,
        /// `Traced::starts_with`: the line does not start as expected.
        LineStart,
        /// `Traced::ends_with`: the line does not end as expected.
        LineEnd,
    }

    impl Fault {
        /// Every check, in the order the leak test runs them.
        pub(crate) const ALL: [Fault; 13] = [
            Fault::ClosingLineHead,
            Fault::ClosingLine,
            Fault::ClockLineHead,
            Fault::ClockLine,
            Fault::NothingPrivate,
            Fault::TheOne,
            Fault::Before,
            Fault::BeforeSecond,
            Fault::Lines,
            Fault::LinesLine,
            Fault::IsLine,
            Fault::LineStart,
            Fault::LineEnd,
        ];

        /// The name under [`FAULT_VAR`].
        pub(crate) fn name(self) -> &'static str {
            match self {
                Fault::ClosingLineHead => "closing-line-head",
                Fault::ClosingLine => "closing-line",
                Fault::ClockLineHead => "clock-line-head",
                Fault::ClockLine => "clock-line",
                Fault::NothingPrivate => "nothing-private",
                Fault::TheOne => "the-one",
                Fault::Before => "before",
                Fault::BeforeSecond => "before-second",
                Fault::Lines => "lines",
                Fault::LinesLine => "lines-line",
                Fault::IsLine => "is-line",
                Fault::LineStart => "line-start",
                Fault::LineEnd => "line-end",
            }
        }
    }

    /// The check this child fails on purpose, as its parent named it.
    pub(crate) fn fault() -> Fault {
        let named = std::env::var(FAULT_VAR).expect("the parent names the check to fail");
        Fault::ALL
            .into_iter()
            .find(|fault| fault.name() == named)
            .expect("the parent names a check there is")
    }

    /// The faults a leak test plants in the real test
    /// `a_stop_before_the_commit_writes_one_line_without_a_stage` (review
    /// 24), one per child run under [`FAULT_VAR`]: two trip a check of
    /// that test itself, the third is a panic there that is not a check's.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Planted {
        /// The line the test's first check reads does not start as expected.
        LineStart,
        /// The line starts as expected — the first check passes — and does
        /// not end as expected.
        LineEnd,
        /// A panic in the test that is not a check's, its message carrying
        /// the line.
        RawPanic,
    }

    impl Planted {
        /// The three, in the order the test's checks read.
        pub(crate) const ALL: [Planted; 3] =
            [Planted::LineStart, Planted::LineEnd, Planted::RawPanic];

        /// The name under [`FAULT_VAR`].
        pub(crate) fn name(self) -> &'static str {
            match self {
                Planted::LineStart => "before-commit-line-start",
                Planted::LineEnd => "before-commit-line-end",
                Planted::RawPanic => "before-commit-raw-panic",
            }
        }
    }

    /// The fault the real test is planted with, as its parent named it;
    /// `None` when the parent named none. A name there is no planted fault
    /// of is refused, as [`fault`] refuses one.
    pub(crate) fn planted() -> Option<Planted> {
        let named = std::env::var(FAULT_VAR).ok()?;
        let found = Planted::ALL.into_iter().find(|fault| fault.name() == named);
        assert!(found.is_some(), "the parent names a planted fault there is");
        found
    }

    /// This test executable, set to run `test` alone with its output not
    /// held back, in a child of this process.
    pub(crate) fn test_command(test: &str) -> std::process::Command {
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("this test executable"));
        command.args(["--exact", test, "--nocapture", "--test-threads=1"]);
        command
    }

    /// [`test_command`] under `switch`: what the parent of a traced child
    /// starts. The leak test starts the same child itself, to read its two
    /// pipes.
    pub(crate) fn child_command(test: &str, switch: Switch) -> std::process::Command {
        let mut command = test_command(test);
        command.env(CHILD_VAR, switch.name());
        match switch {
            Switch::Off => {
                command.env_remove("AK_PAIR_DIAG");
            }
            _ => {
                command.env("AK_PAIR_DIAG", "1");
            }
        }
        command
    }

    /// How often each needle of `text` occurs, per class of needle. Only
    /// the counts come back, never the text: the leak test scans outputs
    /// that may carry exactly what must not be repeated.
    pub(crate) fn occurrences(
        text: &str,
        needles: &[(&'static str, &str)],
    ) -> Vec<(&'static str, usize)> {
        let mut found: Vec<(&'static str, usize)> = Vec::new();
        for (class, needle) in needles {
            let count = text.matches(needle).count();
            if count == 0 {
                continue;
            }
            match found.iter_mut().find(|(seen, _)| seen == class) {
                Some(total) => total.1 += count,
                None => found.push((class, count)),
            }
        }
        found
    }

    /// The switch a child process runs under, and the lines it captured.
    /// A failure names the test — which the panic hook of [`traced_process`]
    /// holds — and nothing of what was captured (review 23).
    pub(crate) struct Traced {
        pub(crate) switch: Switch,
        lines: Arc<StdMutex<Vec<String>>>,
        others: Arc<StdMutex<Vec<String>>>,
    }

    impl Traced {
        /// Every `ak_pair_diag` line written so far, in order.
        pub(crate) fn lines(&self) -> Vec<String> {
            self.lines.lock().expect("captured lines lock").clone()
        }

        /// What the registry and the clients themselves said at `info`, in
        /// order.
        pub(crate) fn others(&self) -> Vec<String> {
            self.others.lock().expect("captured lines lock").clone()
        }

        /// How many lines contain `text`.
        pub(crate) fn count(&self, text: &str) -> usize {
            self.lines()
                .iter()
                .filter(|line| line.contains(text))
                .count()
        }

        /// The lines that contain `text`, in order.
        pub(crate) fn lines_with(&self, text: &str) -> Vec<String> {
            self.lines()
                .into_iter()
                .filter(|line| line.contains(text))
                .collect()
        }

        /// The one line that contains `text` (fails unless exactly one).
        /// The needle is a literal of the test, so it may be named.
        pub(crate) fn the_one(&self, text: &'static str) -> String {
            let found = self.lines_with(text);
            if found.len() != 1 {
                self.fail(
                    "exactly one line",
                    format!(
                        "{} of {} trace lines contain the needle `{text}`",
                        found.len(),
                        self.lines().len()
                    ),
                );
            }
            found[0].clone()
        }

        /// Whether a line containing `first` comes before a line containing
        /// `second`.
        pub(crate) fn before(&self, first: &'static str, second: &'static str) -> bool {
            let lines = self.lines();
            let at = |text: &'static str| lines.iter().position(|line| line.contains(text));
            match (at(first), at(second)) {
                (Some(first), Some(second)) => first < second,
                (None, _) => self.fail(
                    "order",
                    format!(
                        "no trace line contains the needle `{first}` (of {} lines)",
                        lines.len()
                    ),
                ),
                (_, None) => self.fail(
                    "order",
                    format!(
                        "no trace line contains the needle `{second}` (of {} lines)",
                        lines.len()
                    ),
                ),
            }
        }

        /// The lines are exactly `expected`, in order. A difference is
        /// placed by its number and its length, not shown.
        pub(crate) fn assert_lines(&self, expected: &[&str]) {
            let lines = self.lines();
            if lines.len() != expected.len() {
                self.fail(
                    "lines",
                    format!(
                        "{} lines were written, {} expected",
                        lines.len(),
                        expected.len()
                    ),
                );
            }
            for (index, (line, expected)) in lines.iter().zip(expected).enumerate() {
                if line.as_str() != *expected {
                    self.fail(
                        "lines",
                        format!(
                            "line {} is not the expected one (the line is {} characters, the expected {})",
                            index + 1,
                            line.chars().count(),
                            expected.chars().count()
                        ),
                    );
                }
            }
        }

        /// `line` is exactly `expected`. A difference is placed by its
        /// position, not shown.
        pub(crate) fn is_line(&self, line: &str, expected: &str) {
            if line != expected {
                let same = line
                    .chars()
                    .zip(expected.chars())
                    .take_while(|(got, want)| got == want)
                    .count();
                self.fail(
                    "the expected line",
                    format!(
                        "the line differs from the expected one at character {} (the line is {} characters, the expected {})",
                        same + 1,
                        line.chars().count(),
                        expected.chars().count()
                    ),
                );
            }
        }

        /// Whether `line` starts with `start`.
        pub(crate) fn starts_with(&self, line: &str, start: &str) -> bool {
            if !line.starts_with(start) {
                self.fail(
                    "line start",
                    format!(
                        "the line does not start as expected (the line is {} characters, the expected start {})",
                        line.chars().count(),
                        start.chars().count()
                    ),
                );
            }
            true
        }

        /// Whether `line` ends with `end`.
        pub(crate) fn ends_with(&self, line: &str, end: &str) -> bool {
            if !line.ends_with(end) {
                self.fail(
                    "line end",
                    format!(
                        "the line does not end as expected (the line is {} characters, the expected end {})",
                        line.chars().count(),
                        end.chars().count()
                    ),
                );
            }
            true
        }

        /// Fail this test at `check`, with the reason and with how much
        /// was captured — and nothing of what was captured (review 23): a
        /// line can carry a full pairing id or a code, which is what the
        /// failing check may have found. A failure is told by the test,
        /// the check, the reason and the counts.
        ///
        /// The panic carries [`Failed`] (review 24): the one payload the
        /// child's hook repeats, made here and nowhere else. The reason is
        /// what the callers give it, and they give counts and lengths.
        #[track_caller]
        pub(crate) fn fail(&self, check: &str, reason: impl std::fmt::Display) -> ! {
            std::panic::panic_any(Failed {
                check: check.to_string(),
                reason: reason.to_string(),
            });
        }
    }

    /// What the panic of [`Traced::fail`] carries (review 24): the check and
    /// the reason of a failure that was built safely — the two a reader
    /// cannot have from anywhere else. A value of this type is made in this
    /// module alone, so a payload of it went through `Traced::fail`; the
    /// child's hook repeats it and no other payload. It is known by its
    /// type, never by what a message happens to start with. The test and
    /// the counts are not in it: the hook says them from what it holds
    /// itself.
    pub(crate) struct Failed {
        check: String,
        reason: String,
    }

    impl Failed {
        /// The failure as it is told: the check and the reason, and nothing
        /// else.
        fn said(&self) -> String {
            format!("check `{}` failed: {}", self.check, self.reason)
        }
    }

    /// What the child's hook says of a panic that is not a failure of
    /// [`Traced::fail`] (review 24): this fixed category, and nothing of
    /// the payload.
    pub(crate) const NOT_A_CHECK: &str =
        "a panic that is not a check's failure: its message is not repeated";

    /// Keeps what it is shown: the lines of `ak_pair_diag` apart from what
    /// every other target says at `info` (the registry server's decisions,
    /// the client's warnings).
    #[derive(Clone)]
    struct Capturing {
        lines: Arc<StdMutex<Vec<String>>>,
        others: Arc<StdMutex<Vec<String>>>,
        show_trace: bool,
    }

    impl log::Log for Capturing {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Info
                && (metadata.target() != "ak_pair_diag" || self.show_trace)
        }

        fn log(&self, record: &log::Record) {
            if !self.enabled(record.metadata()) {
                return;
            }
            let kept = if record.target() == "ak_pair_diag" {
                &self.lines
            } else {
                &self.others
            };
            kept.lock()
                .expect("captured lines lock")
                .push(record.args().to_string());
        }

        fn flush(&self) {}
    }

    /// `N passed, M failed` of the last summary line a test executable
    /// wrote (`test result: …`), from either pipe; `None` when it wrote
    /// none. The numbers of the line come back, not the line: the pipes
    /// of a child are not repeated.
    fn tally(stdout: &str, stderr: &str) -> Option<(usize, usize)> {
        let line = stdout
            .lines()
            .chain(stderr.lines())
            .rfind(|line| line.starts_with("test result: "))?;
        let words: Vec<&str> = line.split_whitespace().collect();
        let before = |word: &str| {
            words
                .iter()
                .position(|found| *found == word)
                .and_then(|at| at.checked_sub(1))
                .and_then(|at| words[at].parse::<usize>().ok())
        };
        Some((before("passed;")?, before("failed;")?))
    }

    /// In the parent (no child variable): run this very test again in a
    /// child process under `switch` and require that exactly that one test
    /// passed there; `None`. In the child: install the logger of `switch`
    /// and the panic hook that repeats a failure of [`Traced::fail`] alone,
    /// and hand back the lines it captures; `Some`.
    ///
    /// A wrong `test` name cannot pass by running nothing: the child's own
    /// summary must say `1 passed`.
    pub(crate) fn traced_process(test: &'static str, switch: Switch) -> Option<Traced> {
        let name = switch.name();
        let Some(child) = std::env::var_os(CHILD_VAR) else {
            let output = child_command(test, switch)
                .output()
                .expect("start the child test process");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !(output.status.success() && stdout.contains("1 passed")) {
                // Review 23: neither pipe is repeated. What a child printed
                // on a failure is what its checks captured — a line can
                // carry a full pairing id or a code — so the parent says
                // how the run ended and what the child counted, no more.
                let said = match tally(&stdout, &stderr) {
                    Some((passed, failed)) => format!("{passed} passed, {failed} failed"),
                    None => "nothing: no test result line".to_string(),
                };
                // The same words on every platform; a status spells its
                // code differently.
                let ended = match output.status.code() {
                    Some(code) => format!("exit code: {code}"),
                    None => format!("{}", output.status),
                };
                panic!(
                    "test `{test}`: the child run under `{name}` did not pass ({ended}); its own summary says {said}; \
                     its output ({} lines of stdout, {} lines of stderr) is not repeated here",
                    stdout.lines().count(),
                    stderr.lines().count()
                );
            }
            return None;
        };
        assert_eq!(
            child,
            std::ffi::OsString::from(name),
            "the child was started under another switch"
        );
        let lines = Arc::new(StdMutex::new(Vec::new()));
        let others = Arc::new(StdMutex::new(Vec::new()));
        // Whatever fails in this process is told by this hook alone, and
        // only by what is known to be safe (review 23, review 24). The test
        // and the counts come from what the hook holds itself. Of the
        // payload, only a failure of `Traced::fail` is repeated — known by
        // its type, this module's own `Failed`, never by what the payload
        // says: its check and its reason. Any other panic, an assertion
        // with a message of its own first of all, gets its fixed category:
        // its message can carry a captured line, a path or an id. The hook
        // that was here before is not called: that one prints the message,
        // and handed a line it printed the line. The counts show a reader
        // that the capture was not empty.
        let (trace, said) = (Arc::clone(&lines), Arc::clone(&others));
        std::panic::set_hook(Box::new(move |info| {
            let counted =
                |kept: &StdMutex<Vec<String>>| kept.lock().expect("captured lines lock").len();
            let told = match info.payload().downcast_ref::<Failed>() {
                Some(failed) => failed.said(),
                None => NOT_A_CHECK.to_string(),
            };
            eprintln!(
                "--- the child run of `{test}` under `{name}` failed here; {told}; captured so far: {} pairing trace lines, \
                 {} other info lines; neither is repeated after a failure ---",
                counted(&trace),
                counted(&said)
            );
        }));
        log::set_boxed_logger(Box::new(Capturing {
            lines: Arc::clone(&lines),
            others: Arc::clone(&others),
            show_trace: switch != Switch::LevelOff,
        }))
        .expect("no logger is installed in a child process before its test");
        // The level the crate checks first: at `info` even for `LevelOff`,
        // so that case is refused by the target alone.
        log::set_max_level(log::LevelFilter::Info);
        Some(Traced {
            switch,
            lines,
            others,
        })
    }

    /// [`traced_process`] for each position of the switch in turn. In the
    /// parent it runs the three children and returns `None`; in a child it
    /// returns that child's switch and lines.
    pub(crate) fn every_switch(test: &'static str) -> Option<Traced> {
        let child = std::env::var_os(CHILD_VAR);
        if child.is_none() {
            for switch in [Switch::Off, Switch::LevelOff, Switch::On] {
                assert!(traced_process(test, switch).is_none());
            }
            return None;
        }
        let switch = match child.as_deref().and_then(|value| value.to_str()) {
            Some("off") => Switch::Off,
            Some("level-off") => Switch::LevelOff,
            Some("on") => Switch::On,
            _ => panic!("unknown child switch {child:?}"),
        };
        traced_process(test, switch)
    }
}

/// The per-identity registry control-connection lock shared by the CLI
/// task commands, the daemon and the FFI task runtime (R36-P2-04, batch
/// G6 — see the module docs).
pub mod connection_lock;
pub mod error;
pub mod orchestrator;
pub mod task;
/// The v1 task-plane connectivity plumbing shared by ak-ffi and ak-cli
/// (CR-P2-11 dedup — see the module docs). Deliberately NOT re-exported
/// wholesale at the `pairing` root: the adapters import it as
/// `pairing::task_net::{…}` so the shared surface stays greppable.
pub mod task_net;
pub mod transport;

pub use ak_identity::pairing_txn::VerifiedPairing;
pub use client::{ClientConfig, ClientState, RegistryClient};
pub use connection_lock::{
    acquire_connection_lock, spawn_connection_lock_heartbeat, ConnectionLock, ConnectionLockError,
    ConnectionLockLease, CONNECTION_LOCK_FILE, CONNECTION_LOCK_REFRESH, CONNECTION_LOCK_STALE,
};
pub use error::{ClientError, PairFlowError};
pub use orchestrator::{
    redeem_request_mac, CommittedPairing, CreatedInvite, OrchestratorConfig, PairingOrchestrator,
    PersistedCodeSource, RedeemOffer, RedeemOfferGate, TaskRedeem, BOOK_NAME, JOURNAL_SUBDIR,
};
pub use task::{
    decode_endpoint_blob, encode_endpoint_blob, order_candidates_lan_first, probe_peer, ActiveTask,
    CandidateFailure, PeerEndpoint, ProbeOptions, ProbeOutcome, TaskCode, TaskDirection,
    TaskDisconnectReason, TaskError, TaskEvent, TaskPaired, TaskPairing, TaskPairingConfig,
    ENDPOINT_BLOB_MAX_BYTES, ENDPOINT_BLOB_MAX_CANDIDATES, TASK_CODE_TTL_SECS,
};
pub use transport::RealTransport;

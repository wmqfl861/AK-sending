//! What a failure report may show of text captured from a child process
//! (Q-N3 recurrence, 2026-11-27; reviews 19 to 22).
//!
//! [`redact`] is for what a failure prints. The callers that parse a line
//! (the code, the bound port, the candidates) keep the raw text. Hidden:
//! the task code in every form the parser takes; hex runs of 32 or more
//! (a registry fingerprint, a pairing id); paths and file names, quoted or
//! not, spaces included; the source root name the receiver prints;
//! addresses that are not loopback (their ports stay); a device's free
//! display name behind `(name`; a fingerprint check code (`123-456`), and
//! the six bare digits of one behind `pairing code`. The rules are about
//! shapes and a few introducing words, so they cannot see a file name that
//! sits in an ordinary sentence, and only ports are printed, so two
//! loopback targets with the same port are told apart nowhere here.
//!
//! A path never runs on over the words that follow it into the next line.
//! After an unquoted path, a word keeps belonging to it until an explicit
//! delimiter (a clause closer, an `=`, a flag or an opening bracket, a
//! trailing colon) — or, when there is no punctuation at all, until a known
//! system error phrase that reaches the end of the line, so that the cause
//! after such a path is kept. A path with spaces can have a file name in a
//! middle part (`/lab/cache.zip Private Tail/leaf`): behind a part that is
//! a file name it goes on only when a later word before the next delimiter
//! carries a separator. A free word behind a path with spaces cannot be
//! told from a part of it, and goes with it.
//!
//! A word is scanned unit by unit. What follows a path, a closing quote, an
//! address or a boundary inside a word (a clause closer, an `=`) is scanned
//! on from there, so a code, a path or an address behind them is hidden as
//! well. A name in a Debug string (`under {root:?}`) is read with its
//! escapes, and the whole name is hidden. A JSON value — a daemon's event
//! line — is rebuilt field by field: its type, numbers, loopback and
//! unspecified addresses stay; names, fingerprints and other addresses go;
//! any other string is scanned like any other text.

use std::io::{BufRead, BufReader, Read, Write as IoWrite};
use std::net::SocketAddr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// The reportable form of captured text, line by line.
pub fn redact(text: &str) -> String {
    text.split('\n')
        .map(redact_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `c` may sit in front of a secret inside one word. A quote is
/// one only when it is closed later in the line (`'` also ends names and
/// English words): `later` is the rest of the line after it.
fn is_opener(c: char, later: &str) -> bool {
    match c {
        '"' | '“' => true,
        '\'' => later.contains('\''),
        '(' | '[' | '{' | '<' | '（' => true,
        _ => false,
    }
}

/// What closes an opening quote.
fn closing_quote(open: char) -> Option<char> {
    match open {
        '"' => Some('"'),
        '\'' => Some('\''),
        '“' => Some('”'),
        _ => None,
    }
}

/// What ends a path or a name inside one word: what follows it there is
/// other text.
fn is_clause_closer(c: char) -> bool {
    matches!(c, ',' | ';' | ')' | ']' | '}' | '=' | '）' | '＝')
}

/// Punctuation after a secret, kept so the line still reads.
fn is_trailing(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | ',' | ';' | ')' | ']' | '}' | ':' | '.' | '!' | '?' | '”' | '）'
    )
}

/// The words after which a bare file name (`in device.key`) or a quoted
/// name (`under "photos"`) is a name on disk, not a word of the message.
const INTRODUCES_A_NAME: [&str; 15] = [
    "in", "at", "into", "under", "dir", "path", "file", "db", "key", "open", "read", "write",
    "save", "load", "create",
];

/// The system error phrases that end an unquoted path when no punctuation
/// does. ASCII, any case; a trailing period and ` (os error N)` may follow.
const SYSTEM_ERRORS: [&str; 5] = [
    "permission denied",
    "access is denied",
    "no such file or directory",
    "the system cannot find the file specified",
    "the system cannot find the path specified",
];

/// Whether `text`, from a word boundary to the end of the line, is one of
/// [`SYSTEM_ERRORS`], with what may follow it.
fn is_system_error_to_end(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let Some(mut rest) = SYSTEM_ERRORS
        .iter()
        .find_map(|phrase| lower.strip_prefix(phrase))
    else {
        return false;
    };
    rest = rest.strip_prefix('.').unwrap_or(rest);
    match rest.strip_prefix(" (os error ") {
        Some(digits) => digits
            .strip_suffix(')')
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())),
        None => rest.is_empty(),
    }
}

/// `true` for text that is a filesystem path: a drive root, a UNC root,
/// any `/` root (`/private`, `/var/cache/x`), a path from here (`..\x`,
/// `./x`), anything with a backslash, a URL, or with a `/` and a file name
/// as its last part (`src/main.rs`; not prose such as `Y/n`).
fn looks_like_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    let drive_root = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let from_here = ["./", "../", ".\\", "..\\"]
        .iter()
        .any(|start| text.starts_with(start));
    let last = text.rsplit(['\\', '/']).next().unwrap_or(text);
    drive_root
        || text.starts_with('/')
        || text.starts_with(r"\\")
        || from_here
        || text.contains('\\')
        || text.contains("://")
        || (text.contains('/') && is_bare_file_name(last))
}

/// A file name with no separator in it (`device.key`): a dot and a short
/// extension that starts with a letter (`256.00` and `1.5s` are numbers).
fn is_bare_file_name(text: &str) -> bool {
    let Some((base, extension)) = text.rsplit_once('.') else {
        return false;
    };
    let short = !extension.is_empty()
        && extension.len() <= 4
        && extension.bytes().all(|b| b.is_ascii_alphanumeric());
    !base.is_empty() && short && extension.as_bytes()[0].is_ascii_alphabetic()
}

/// An address as text; a zone id (`fe80::1%12`) is left out of the parse.
fn parse_host(text: &str) -> Option<IpAddr> {
    let bare = text.split('%').next()?;
    if let Ok(v6) = bare.parse::<Ipv6Addr>() {
        return Some(IpAddr::V6(v6));
    }
    bare.parse::<Ipv4Addr>().ok().map(IpAddr::V4)
}

/// Loopback and unspecified addresses, and loopback and unspecified in
/// their v4-mapped form, stay in a report.
fn address_stays(address: IpAddr) -> bool {
    let local = |v4: Ipv4Addr| v4.is_loopback() || v4.is_unspecified();
    match address {
        IpAddr::V4(v4) => local(v4),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unspecified() || v6.to_ipv4_mapped().is_some_and(local)
        }
    }
}

/// An IP address at the start of some text.
struct Address {
    /// How many bytes it takes there, its port included.
    len: usize,
    /// Whether it is replaced (`false` for loopback and unspecified).
    hidden: bool,
    /// The port's digits when it has one.
    port: Option<String>,
}

/// The length of an address whose port digits start at `start` in its text.
fn port_then(start: usize, digits: &str) -> (usize, Option<String>) {
    let len = digits.bytes().take_while(|b| b.is_ascii_digit()).count();
    (start + len, (len > 0).then(|| digits[..len].to_string()))
}

/// An IP address at the start of `text`. Forms: `[v6]:port` (the bracket
/// belongs to the address), a bare v6, `v4`, `v4:port`. What follows the
/// port is syntax again, so `ip:port: reason` keeps its second colon (the
/// CLI prints `{addr}: {reason}`).
fn address_prefix(text: &str) -> Option<Address> {
    if let Some(after) = text.strip_prefix('[') {
        let end = after.find(']')?;
        let address = parse_host(&after[..end])?;
        if !address.is_ipv6() {
            return None;
        }
        // In `text` the port's digits start after `[`, the address, `]` and `:`.
        let (digits_start, digits) = match after[end + 1..].strip_prefix(':') {
            Some(digits) => (end + 3, digits),
            None => (end + 2, ""),
        };
        let (len, port) = port_then(digits_start, digits);
        return Some(Address {
            len,
            hidden: !address_stays(address),
            port,
        });
    }
    let run = text
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.' | b'%'))
        .count();
    let candidate = text.get(..run)?;
    if let Some(address) = parse_host(candidate) {
        return Some(Address {
            len: run,
            hidden: !address_stays(address),
            port: None,
        });
    }
    let (host, digits) = candidate.split_once(':')?;
    let address = IpAddr::V4(Ipv4Addr::from_str(host).ok()?);
    let (len, port) = port_then(host.len() + 1, digits);
    Some(Address {
        len,
        hidden: !address_stays(address),
        port,
    })
}

/// A task code in every form the parser takes, from a case-insensitive
/// `AKI1` on: how many bytes it takes. Only the canonical length is read,
/// and the parser's own rules decide, so whatever follows the code — a
/// letter, `-suffix` — is scanned on its own.
fn task_code_len(text: &str) -> Option<usize> {
    if !text.get(..4)?.eq_ignore_ascii_case("AKI1") {
        return None;
    }
    let grouped = text.get(..44).filter(|code| code.as_bytes()[4] == b'-');
    [grouped, text.get(..36)]
        .into_iter()
        .flatten()
        .find(|code| ak_identity::invite::InviteCode::parse(code).is_ok())
        .map(str::len)
}

/// Whether `text` is a fingerprint check code as the CLI prints it
/// (`ak_identity::pairing_code`): three digits, a hyphen, three digits.
fn is_check_code(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 7
        && bytes[..3].iter().all(u8::is_ascii_digit)
        && bytes[3] == b'-'
        && bytes[4..].iter().all(u8::is_ascii_digit)
}

/// The `=` in front of a check code that `stem` (a word's stem, starting at
/// `at` of `line`) is — `""` when there is none — or `None` when the stem is
/// no check code. The code is hidden wherever it stands. Six bare digits
/// are one only behind the words that name it — `pairing code`, with a
/// colon, `is` or `must be` in between —, which is where the CLI echoes the
/// form a user typed; elsewhere six digits are a number like any other.
fn check_code_lead<'a>(stem: &'a str, before: &str) -> Option<&'a str> {
    let (equals, code) = stem
        .strip_prefix('=')
        .map_or(("", stem), |rest| ("=", rest));
    let typed = code.len() == 6
        && code.bytes().all(|byte| byte.is_ascii_digit())
        && names_a_check_code(before);
    (is_check_code(code) || typed).then_some(equals)
}

/// Whether the text in front of a word is the words that name a check code.
fn names_a_check_code(before: &str) -> bool {
    let before = before.trim_end();
    let before = [" must be", " is"]
        .iter()
        .find_map(|gap| before.strip_suffix(gap))
        .unwrap_or(before);
    before
        .strip_suffix(':')
        .unwrap_or(before)
        .ends_with("pairing code")
}

/// Whether a word opens a display name: `name` right behind an opening
/// parenthesis, as the daemon prints a device's free display name.
fn opens_a_name(word: &str) -> bool {
    word.strip_suffix("(name").is_some_and(|head| {
        head.chars()
            .all(|c| matches!(c, '(' | '[' | '{' | '<' | '（'))
    })
}

/// `text` with the task codes and the hex runs of 32 or more hidden,
/// wherever they start. A hex run stops where a code starts, so a
/// fingerprint written right before one does not swallow the code's first
/// letter.
fn redact_plain(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let code = rest
            .char_indices()
            .filter(|(_, c)| c.eq_ignore_ascii_case(&'A'))
            .find_map(|(at, _)| task_code_len(&rest[at..]).map(|len| (at, len)));
        let until = code.map_or(rest.len(), |(at, _)| at);
        hide_hex_runs(&rest[..until], &mut shown);
        let Some((at, len)) = code else {
            return shown;
        };
        shown.push_str("AKI1-<code>");
        rest = &rest[at + len..];
    }
}

fn hide_hex_runs(text: &str, shown: &mut String) {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let run = bytes[at..]
            .iter()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        if run >= 32 {
            shown.push_str("<hex>");
        } else {
            shown.push_str(&text[at..at + run]);
        }
        at += run;
        let other = bytes[at..]
            .iter()
            .take_while(|b| !b.is_ascii_hexdigit())
            .count();
        shown.push_str(&text[at..at + other]);
        at += other;
    }
}

/// A whole text that a report hides.
#[derive(Clone, Copy)]
enum Whole {
    /// An address: what replaces it.
    Address,
    Path,
    Name,
}

/// Whether `text` (no surrounding punctuation) is one whole secret.
fn whole_secret(text: &str, quoted: bool, previous: &str) -> Option<Whole> {
    if let Some(address) = address_prefix(text) {
        if address.len == text.len() {
            return Some(Whole::Address);
        }
    }
    if looks_like_path(text) {
        return Some(Whole::Path);
    }
    let introduced = INTRODUCES_A_NAME.contains(&previous);
    if introduced && is_bare_file_name(text) {
        return Some(Whole::Path);
    }
    (introduced && quoted).then_some(Whole::Name)
}

/// What replaces [`whole_secret`]'s `text`.
fn show_whole(whole: Whole, text: &str) -> String {
    match whole {
        Whole::Address => {
            let address = address_prefix(text).expect("an address was found here");
            if address.hidden {
                format!(
                    "<addr>{}",
                    address
                        .port
                        .map(|port| format!(":{port}"))
                        .unwrap_or_default()
                )
            } else {
                text[..address.len].to_string()
            }
        }
        Whole::Path => "<path>".to_string(),
        Whole::Name => "<name>".to_string(),
    }
}

/// Whether the words after an unquoted path belong to it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunOn {
    /// No path is open.
    No,
    /// An unquoted path is open and takes the words that follow.
    Yes,
    /// An unquoted path whose last part is a file name. It takes more only
    /// when a later word before the next delimiter carries a separator: a
    /// path with spaces can have a file name in a middle part
    /// (`/lab/cache.zip Private Tail/leaf`, review 22).
    Maybe,
}

/// `(stem, tail)`: the text without the punctuation that trails it.
fn strip_trailing(text: &str) -> (&str, &str) {
    let stem_len = text.trim_end_matches(is_trailing).len();
    text.split_at(stem_len)
}

/// Where the first clause closer is in `text`.
fn clause_end(text: &str) -> Option<usize> {
    text.char_indices()
        .find(|(_, c)| is_clause_closer(*c))
        .map(|(at, _)| at)
}

/// Where the first clause closer or `=` is in `text`.
fn boundary_end(text: &str) -> Option<usize> {
    text.char_indices()
        .find(|(_, c)| is_clause_closer(*c) || *c == '=')
        .map(|(at, _)| at)
}

/// What becomes of a word that an unquoted path ran on to.
enum RunEnd {
    /// Still the path: absorbed, and the path is in this state afterwards.
    Path(RunOn),
    /// The path up to this byte of the word; from there the word is other
    /// text.
    Until(usize),
    /// Not the path: the word is handled on its own.
    Other,
}

/// The state of an unquoted path that just took `text`: open, or open
/// only conditionally when its last part is a file name.
fn run_on_after(text: &str) -> RunOn {
    let last = text.rsplit(['\\', '/']).next().unwrap_or(text);
    if is_bare_file_name(last) {
        RunOn::Maybe
    } else {
        RunOn::Yes
    }
}

/// Whether a word before the next delimiter carries a path separator: a
/// path with spaces goes on there. A flag, a bracket, a quote, a clause
/// closer, a trailing colon or a known system error phrase ends the look.
fn path_goes_on_later(line: &str, from: usize) -> bool {
    let mut at = from;
    while at < line.len() {
        let start = match line[at..].find(|c: char| !c.is_whitespace()) {
            Some(offset) => at + offset,
            None => return false,
        };
        let end = line[start..]
            .find(char::is_whitespace)
            .map_or(line.len(), |offset| start + offset);
        let word = &line[start..end];
        if is_system_error_to_end(&line[start..]) {
            return false;
        }
        if starts_something_else(word) {
            return false;
        }
        if word.contains(['\\', '/']) {
            return true;
        }
        if clause_end(word).is_some() || word.ends_with(':') {
            return false;
        }
        at = end;
    }
    false
}

/// Whether a word opens something of its own: a flag, a bracket, a quote.
fn starts_something_else(word: &str) -> bool {
    matches!(
        word.chars().next(),
        Some('-' | '(' | '[' | '{' | '<' | '"' | '“' | '（')
    )
}

/// An unquoted path runs on to the word at `word_at` in `line` until a
/// word that starts a flag or an opening bracket, holds a clause closer,
/// ends with a colon, or starts a known system error phrase that reaches
/// the end of the line. A bracket or closer inside a word that still
/// carries a path separator (`(x86)\Common`) does not end it. A path in
/// the `Maybe` state ends before a word of plain text when no later word
/// before the next delimiter carries a separator.
fn run_on_end(word: &str, line: &str, word_at: usize, word_end: usize, run_on: RunOn) -> RunEnd {
    if is_system_error_to_end(&line[word_at..]) {
        return RunEnd::Other;
    }
    if starts_something_else(word) {
        return if word.contains(['\\', '/']) {
            RunEnd::Path(run_on_after(word))
        } else {
            RunEnd::Other
        };
    }
    match clause_end(word) {
        Some(at) => {
            let after = word[at..]
                .chars()
                .next()
                .map_or(0, |closer| closer.len_utf8());
            if word[at + after..].contains(['\\', '/']) {
                RunEnd::Path(run_on_after(word))
            } else {
                RunEnd::Until(at)
            }
        }
        None if word.ends_with(':') => RunEnd::Until(word.len() - 1),
        None if word.contains(['\\', '/']) => RunEnd::Path(run_on_after(word)),
        None if run_on == RunOn::Maybe && !path_goes_on_later(line, word_end) => RunEnd::Other,
        None => RunEnd::Path(run_on),
    }
}

/// What one word of a line becomes.
struct Shown {
    text: String,
    /// The word took the line up to here (a quoted text that spans
    /// words): the next word starts there at the earliest.
    until: Option<usize>,
    /// Whether the words after this one belong to an unquoted path in it.
    run_on: RunOn,
}

/// What one unit of a word becomes: the text up to its first boundary —
/// the closer of a quote, a clause closer, an `=` — or one secret. What
/// follows a boundary is scanned on its own, so a code or an address
/// behind a path, a closing quote or an address is hidden as well
/// (review 22).
struct Unit {
    text: String,
    /// How many bytes of the word the unit takes.
    len: usize,
    until: Option<usize>,
    run_on: RunOn,
    /// What the next unit of the same word takes as the word before it.
    previous: String,
}

impl Unit {
    /// A unit that hid something: nothing of it introduces a name.
    fn hidden(text: String, len: usize) -> Unit {
        Unit {
            text,
            len,
            until: None,
            run_on: RunOn::No,
            previous: String::new(),
        }
    }

    /// A unit shown as it is, scanned for codes and long identifiers.
    fn plain(text: String, len: usize) -> Unit {
        let previous = the_previous(&text);
        Unit {
            text,
            len,
            until: None,
            run_on: RunOn::No,
            previous,
        }
    }
}

/// What a following unit takes as the word before it: nothing once
/// something was hidden, else the word's letters and digits.
fn the_previous(shown: &str) -> String {
    if shown.contains('<') {
        String::new()
    } else {
        shown
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase()
    }
}

/// Where `closer` first appears in `text` without a backslash escaping
/// it, as the quotes inside a Debug string are escaped.
fn unescaped(text: &str, closer: char) -> Option<usize> {
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if c == closer {
            return Some(at);
        }
    }
    None
}

/// The content of a Debug string with `\"` and `\\` as the characters they
/// stand for. Any other backslash pair is kept as it stands.
fn debug_unescape(text: &str) -> String {
    if !text.contains('\\') {
        return text.to_string();
    }
    let mut said = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            said.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => said.push('"'),
            Some('\\') => said.push('\\'),
            Some(other) => {
                said.push('\\');
                said.push(other);
            }
            None => said.push('\\'),
        }
    }
    said
}

/// What the unit at the start of `rest` becomes. `rest` is the part of the
/// word that starts at `at` in `line`; `word_end` is where the word ends,
/// so a quote may close in a later word; `previous` is the word (or the
/// unit) shown before it; `first` says whether the unit starts the word.
fn show_unit(
    rest: &str,
    line: &str,
    at: usize,
    word_end: usize,
    previous: &str,
    first: bool,
) -> Unit {
    let lead_end = rest
        .char_indices()
        .find(|(i, c)| !is_opener(*c, &line[at + i + c.len_utf8()..]))
        .map_or(rest.len(), |(i, _)| i);
    let (lead, body) = rest.split_at(lead_end);

    // An address that is the word's start, with its own bracket.
    if let Some(address) = address_prefix(rest) {
        return Unit::hidden(show_whole(Whole::Address, rest), address.len);
    }

    // An opening quote: the quoted text is one, up to its closing quote,
    // which may be in a later word. Commas and spaces inside are part of
    // it. A quote comes before an address behind it (`under "192.0.2.7
    // Tailword"` is a name, not an address and a word).
    if let Some(open) = lead
        .chars()
        .next_back()
        .filter(|open| closing_quote(*open).is_some())
    {
        let closer = closing_quote(open).expect("an opening quote has a closing one");
        // A name in a Debug string (`under {root:?}`) escapes its quotes
        // and backslashes: its closing quote is the first one not escaped.
        let escaped = open == '"' && INTRODUCES_A_NAME.contains(&previous);
        let behind = &line[at + lead.len()..];
        if !first && lead == closer.to_string() && !behind.contains(closer) {
            // A closing quote behind other text of the same word: nothing
            // opened here.
            return Unit::plain(closer.to_string(), lead.len());
        }
        let find = |text: &str| {
            if escaped {
                unescaped(text, closer)
            } else {
                text.find(closer)
            }
        };
        let (content, after, len, until) = match find(body) {
            // The rest of the word behind the closer is scanned on from
            // here, where the line is still behind it.
            Some(i) => (&body[..i], "", lead.len() + i + closer.len_utf8(), None),
            None => match find(&line[word_end..]) {
                Some(i) => {
                    let close_at = word_end + i;
                    let from = close_at + closer.len_utf8();
                    let stop = line[from..]
                        .find(char::is_whitespace)
                        .map_or(line.len(), |offset| from + offset);
                    (
                        &line[at + lead.len()..close_at],
                        &line[from..stop],
                        rest.len(),
                        Some(stop),
                    )
                }
                // Never closed: hidden to the end of the line, which starts
                // over.
                None => {
                    return Unit {
                        text: format!("{lead}<unterminated>"),
                        len: rest.len(),
                        until: Some(line.len()),
                        run_on: RunOn::No,
                        previous: String::new(),
                    };
                }
            },
        };
        let content = content.trim();
        // What a Debug string shows as `\"` and `\\` is one character of
        // the name: the name is classified by what it says.
        let said = if escaped {
            debug_unescape(content)
        } else {
            content.to_string()
        };
        let whole = whole_secret(&said, true, previous)
            .or_else(|| INTRODUCES_A_NAME.contains(&previous).then_some(Whole::Name));
        let middle = match whole {
            Some(whole) => show_whole(whole, &said),
            None => redact_plain(content),
        };
        let after = show_piece(after, "").text;
        return Unit {
            text: format!("{lead}{middle}{closer}{after}"),
            len,
            until: until.filter(|end| *end > word_end),
            run_on: RunOn::No,
            previous: String::new(),
        };
    }

    // Openers only (`(` on its own, or before the line ends): the first is
    // shown as it is and takes one character, so that the step takes input
    // and nothing is asked of an empty body (review 23).
    if body.is_empty() {
        return match lead.chars().next() {
            Some(opener) => Unit::plain(opener.to_string(), opener.len_utf8()),
            None => Unit::plain(String::new(), 0),
        };
    }

    // An address behind punctuation that opens the word (`(192.0.2.7:41:`).
    if !lead.is_empty() {
        if let Some(address) = address_prefix(body) {
            return Unit::hidden(
                format!("{lead}{}", show_whole(Whole::Address, body)),
                lead.len() + address.len,
            );
        }
    }

    // A token up to a clause closer or an `=`; what follows is scanned on
    // its own (`key=value`: the value is a unit of its own, introduced by
    // nothing).
    let end = boundary_end(body).unwrap_or(body.len());
    let (stem, tail) = strip_trailing(&body[..end]);
    if stem.is_empty() {
        // Punctuation only: one character, so that every step takes input.
        let c = body.chars().next().expect("a character");
        return Unit::plain(format!("{lead}{c}"), lead.len() + c.len_utf8());
    }
    // A fingerprint check code — `123-456`, what the CLI prints for a peer
    // — is hidden wherever it stands; so is the form a user typed, behind
    // the words that name it (round 26, review 24's R4-11).
    if let Some(equals) = check_code_lead(stem, &line[..at]) {
        return Unit::hidden(
            format!("{lead}{equals}<check code>"),
            lead.len() + stem.len(),
        );
    }
    match whole_secret(stem, false, previous) {
        Some(whole) => {
            // An unquoted path takes the words after it only when it ends
            // the word.
            let run_on = if matches!(whole, Whole::Path) && end == body.len() && tail.is_empty() {
                run_on_after(stem)
            } else {
                RunOn::No
            };
            let mut unit = Unit::hidden(
                format!("{lead}{}", show_whole(whole, stem)),
                lead.len() + stem.len(),
            );
            unit.run_on = run_on;
            unit
        }
        None => Unit::plain(
            format!("{lead}{}", redact_plain(stem)),
            lead.len() + stem.len(),
        ),
    }
}

/// A piece of text scanned unit by unit; a quote in it may close in the
/// rest of `line` after `word_end`.
fn show_units(word: &str, line: &str, word_at: usize, word_end: usize, previous: &str) -> Shown {
    let mut shown = String::new();
    let mut taken = 0;
    let mut until = None;
    let mut run_on = RunOn::No;
    let mut previous = previous.to_string();
    while taken < word.len() {
        let unit = show_unit(
            &word[taken..],
            line,
            word_at + taken,
            word_end,
            &previous,
            taken == 0,
        );
        if unit.len == 0 {
            // Cannot happen with the rules above; a character is taken so
            // that the loop ends.
            let c = word[taken..].chars().next().expect("a character");
            shown.push(c);
            taken += c.len_utf8();
            continue;
        }
        shown.push_str(&unit.text);
        taken += unit.len;
        if let Some(end) = unit.until {
            until = Some(end);
            break;
        }
        run_on = unit.run_on;
        previous = unit.previous;
    }
    Shown {
        text: shown,
        until,
        run_on,
    }
}

/// What the word at `word_at..word_end` of `line` becomes; `previous` is
/// the word shown before it.
fn show_word(word: &str, line: &str, word_at: usize, word_end: usize, previous: &str) -> Shown {
    show_units(word, line, word_at, word_end, previous)
}

/// A piece of a word on its own: a quote in it that is not closed inside
/// it hides it to its end.
fn show_piece(piece: &str, previous: &str) -> Shown {
    show_units(piece, piece, 0, piece.len(), previous)
}

/// Where the JSON value that starts at `start` of `text` ends: the byte
/// after its last one, or `None` when it is cut off. A string is followed
/// through its escapes.
fn json_end(text: &str, start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (at, &byte) in text.as_bytes().iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// A JSON value as a report may show it (a daemon's event line): the event
/// type, numbers and booleans as they are; names, fingerprints and device
/// ids as placeholders; any other string scanned like any other text, so
/// an address that is not loopback, a code or a path in it is hidden. What
/// does not parse is `<unparsed>` from where the parsing stops.
fn show_json(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut at = 0;
    json_value(text, &mut at, "", &mut shown);
    if at < text.len() {
        shown.push_str("<unparsed>");
    }
    shown
}

fn skip_json_space(text: &str, at: &mut usize) {
    while text
        .as_bytes()
        .get(*at)
        .is_some_and(u8::is_ascii_whitespace)
    {
        *at += 1;
    }
}

/// The content of the JSON string whose opening quote is at `*at`, still
/// escaped; `*at` then points past the closing quote. `None`, with `*at`
/// at the end of the text, when the string is not closed.
fn json_string<'a>(text: &'a str, at: &mut usize) -> Option<&'a str> {
    let bytes = text.as_bytes();
    let mut i = *at + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => {
                let content = text.get(*at + 1..i)?;
                *at = i + 1;
                return Some(content);
            }
            _ => i += 1,
        }
    }
    *at = bytes.len();
    None
}

/// A literal that is not a string: a number, `true`, `false` or `null`.
fn json_literal<'a>(text: &'a str, at: &mut usize) -> &'a str {
    let start = *at;
    while text
        .as_bytes()
        .get(*at)
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
    {
        *at += 1;
    }
    &text[start..*at]
}

/// One JSON value from `*at` in `text`, a string under `key`, appended to
/// `shown`. Where it cannot go on it stops, and `*at` says where.
fn json_value(text: &str, at: &mut usize, key: &str, shown: &mut String) {
    skip_json_space(text, at);
    let Some(&first) = text.as_bytes().get(*at) else {
        return;
    };
    match first {
        b'"' => match json_string(text, at) {
            Some(raw) => {
                shown.push('"');
                shown.push_str(&json_string_shown(raw, key));
                shown.push('"');
            }
            None => shown.push_str("<unparsed>"),
        },
        b'{' => {
            *at += 1;
            shown.push('{');
            let mut first = true;
            loop {
                skip_json_space(text, at);
                match text.as_bytes().get(*at) {
                    Some(b'"') => {
                        if !first {
                            shown.push(',');
                        }
                        first = false;
                        let Some(name) = json_string(text, at) else {
                            shown.push_str("<unparsed>");
                            return;
                        };
                        shown.push('"');
                        shown.push_str(&json_string_shown(name, "key"));
                        shown.push('"');
                        skip_json_space(text, at);
                        if text.as_bytes().get(*at) != Some(&b':') {
                            return;
                        }
                        *at += 1;
                        shown.push(':');
                        json_value(text, at, name, shown);
                        skip_json_space(text, at);
                        match text.as_bytes().get(*at) {
                            Some(b',') => *at += 1,
                            Some(b'}') => {
                                *at += 1;
                                shown.push('}');
                                return;
                            }
                            _ => return,
                        }
                    }
                    Some(b'}') => {
                        *at += 1;
                        shown.push('}');
                        return;
                    }
                    _ => return,
                }
            }
        }
        b'[' => {
            *at += 1;
            shown.push('[');
            let mut first = true;
            loop {
                skip_json_space(text, at);
                match text.as_bytes().get(*at) {
                    Some(b']') => {
                        *at += 1;
                        shown.push(']');
                        return;
                    }
                    Some(_) if first || text.as_bytes()[*at] == b',' => {
                        if !first {
                            *at += 1;
                            shown.push(',');
                        }
                        first = false;
                        let before = *at;
                        json_value(text, at, "", shown);
                        if *at == before {
                            return;
                        }
                    }
                    _ => return,
                }
            }
        }
        _ => {
            let literal = json_literal(text, at);
            shown.push_str(if is_json_literal(literal) {
                literal
            } else {
                "<literal>"
            });
        }
    }
}

/// Whether `text` is a JSON literal: `true`, `false`, `null` or a number.
/// Anything else a bare word there is not shown as it stands (review 23).
fn is_json_literal(text: &str) -> bool {
    if matches!(text, "true" | "false" | "null") {
        return true;
    }
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (unsigned, None),
    };
    let (whole, fraction, had_dot) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, fraction, true),
        None => (mantissa, "", false),
    };
    let digits_only =
        |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let whole_ok = whole == "0" || (!whole.starts_with('0') && digits_only(whole));
    let fraction_ok = !had_dot || digits_only(fraction);
    let exponent_ok =
        exponent.is_none_or(|tail| digits_only(tail.strip_prefix(['+', '-']).unwrap_or(tail)));
    whole_ok && fraction_ok && exponent_ok
}

/// The keys of the daemon's events (`DaemonEvent::to_json_line` in
/// `ak-cli`), and what its `type`, `phase` and `reason` can be. A report
/// shows these as they are; any other key, or any other value under those
/// three, is a placeholder (review 23): a word there may be anything.
const EVENT_KEYS: &[&str] = &[
    "type",
    "phase",
    "addr",
    "port",
    "fingerprint",
    "name",
    "mdns",
    "candidates",
    "peer",
    "id",
    "files",
    "bytes",
    "duration_ms",
    "resumed",
    "message",
    "reason",
];
const EVENT_TYPES: &[&str] = &[
    "starting",
    "listening",
    "job_started",
    "job_done",
    "error",
    "stopped",
];
const EVENT_PHASES: &[&str] = &["redeem", "paired"];
const EVENT_REASONS: &[&str] = &["shutdown", "ctrl-c"];

/// What a report shows of a JSON string's content (between its quotes,
/// still escaped) that sits under `key`.
fn json_string_shown(raw: &str, key: &str) -> String {
    match key {
        "name" => return "<name>".to_string(),
        "fingerprint" => return "<hex>".to_string(),
        // Only what the daemon's events can say under these keys is shown
        // as it is; any other word there is a value of nobody's (review 23).
        "type" if EVENT_TYPES.contains(&raw) => return raw.to_string(),
        "phase" if EVENT_PHASES.contains(&raw) => return raw.to_string(),
        "reason" if EVENT_REASONS.contains(&raw) => return raw.to_string(),
        "type" | "phase" | "reason" => return "<value>".to_string(),
        "key" if EVENT_KEYS.contains(&raw) => return raw.to_string(),
        "key" => return "<key>".to_string(),
        _ => {}
    }
    let (text, had_escapes) = json_unescape(raw);
    let shown = scan(&text, true);
    if shown == text {
        return raw.to_string();
    }
    if had_escapes {
        json_escape(&shown)
    } else {
        shown
    }
}

/// A JSON string's content with its escapes resolved, and whether it had
/// any. An escape that is not one of JSON's is kept as it stands.
fn json_unescape(raw: &str) -> (String, bool) {
    if !raw.contains('\\') {
        return (raw.to_string(), false);
    }
    let mut text = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => text.push('"'),
            Some('\\') => text.push('\\'),
            Some('/') => text.push('/'),
            Some('b') => text.push('\u{8}'),
            Some('f') => text.push('\u{c}'),
            Some('n') => text.push('\n'),
            Some('r') => text.push('\r'),
            Some('t') => text.push('\t'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    Some(c) => text.push(c),
                    None => {
                        text.push_str("\\u");
                        text.push_str(&hex);
                    }
                }
            }
            Some(other) => {
                text.push('\\');
                text.push(other);
            }
            None => text.push('\\'),
        }
    }
    (text, true)
}

/// `text` as the content of a JSON string: quotes, backslashes and
/// control characters escaped.
fn json_escape(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => shown.push_str("\\\""),
            '\\' => shown.push_str("\\\\"),
            '\n' => shown.push_str("\\n"),
            '\r' => shown.push_str("\\r"),
            '\t' => shown.push_str("\\t"),
            c if (c as u32) < 0x20 => shown.push_str(&format!("\\u{:04x}", c as u32)),
            c => shown.push(c),
        }
    }
    shown
}

/// One line, scanned word by word. A word is scanned unit by unit, and
/// what follows a path, a closing quote, an address or a boundary inside
/// a word is scanned on from there. A JSON value (a daemon's event) is
/// rebuilt field by field. With `keep_space` the whitespace is copied as
/// it is (inside a JSON string); otherwise words are joined by one space.
fn scan(line: &str, keep_space: bool) -> String {
    let mut shown = String::with_capacity(line.len());
    let mut previous = String::new();
    // Whether an unquoted path is running on over the words, and how.
    let mut run_on = RunOn::No;
    // Whether a display name is open: `(name` was shown, and what follows
    // is the name.
    let mut name_open = false;
    let mut at = 0;
    while at < line.len() {
        let word_at = match line[at..].find(|c: char| !c.is_whitespace()) {
            Some(offset) => at + offset,
            None => {
                if keep_space {
                    shown.push_str(&line[at..]);
                }
                break;
            }
        };
        // The whitespace before the word. With `keep_space` it is copied as
        // it is, and only when the word is shown: a word a path takes goes
        // with its space.
        let space = &line[at..word_at];
        // A display name, to the end of the line: a name may hold any
        // character — a closing parenthesis too —, so no shorter end can be
        // told; one that closes the line is kept (round 26, review 24's
        // R4-11).
        if name_open {
            let rest = line[word_at..].trim_end();
            if keep_space {
                shown.push_str(space);
            } else if !shown.is_empty() {
                shown.push(' ');
            }
            if rest == ")" {
                shown.push(')');
            } else {
                shown.push_str("<name>");
                if rest.ends_with(')') {
                    shown.push(')');
                }
            }
            break;
        }
        let word_end = line[word_at..]
            .find(char::is_whitespace)
            .map_or(line.len(), |offset| word_at + offset);
        at = word_end;
        // A JSON value: rebuilt field by field, to the end of the value.
        if line[word_at..].starts_with("{\"") {
            let end = json_end(line, word_at).unwrap_or(line.len());
            if keep_space {
                shown.push_str(space);
            } else if !shown.is_empty() {
                shown.push(' ');
            }
            shown.push_str(&show_json(&line[word_at..end]));
            previous = String::new();
            run_on = RunOn::No;
            at = end;
            continue;
        }
        let word = &line[word_at..word_end];
        let opens_name = opens_a_name(word);
        let (shown_word, from_the_path) = match run_on {
            RunOn::No => (show_word(word, line, word_at, word_end, &previous), false),
            RunOn::Yes | RunOn::Maybe => match run_on_end(word, line, word_at, word_end, run_on) {
                RunEnd::Path(state) => {
                    run_on = state;
                    continue;
                }
                RunEnd::Until(end) => (show_piece(&word[end..], ""), true),
                RunEnd::Other => (show_word(word, line, word_at, word_end, &previous), false),
            },
        };
        at = shown_word.until.unwrap_or(word_end);
        run_on = shown_word.run_on;
        // A space before the word, unless it is what a path's last word
        // left behind, or it follows the last one without one (the
        // punctuation after a closing quote).
        let attached = from_the_path || space.is_empty();
        if keep_space {
            if !from_the_path {
                shown.push_str(space);
            }
        } else if !shown.is_empty() && !attached {
            shown.push(' ');
        }
        shown.push_str(&shown_word.text);
        previous = the_previous(&shown_word.text);
        // Shown as its own word, `(name` opens the display name behind it.
        name_open |= opens_name;
    }
    shown
}

fn redact_line(line: &str) -> String {
    scan(line, false)
}

/// The subcommand words a spawn failure may name.
const SUBCOMMANDS: [&str; 6] = [
    "task",
    "code-recv",
    "code-send",
    "join-send",
    "join-recv",
    "registry-server",
];

/// What a spawn failure may say about a child's arguments: long flags by
/// name (`--key=value` as `--key=<value>`) and the subcommand words as
/// they are; every other value hidden.
pub fn argv_summary(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            let name = match arg.split_once('=') {
                Some((flag, _)) => flag,
                None => arg.as_str(),
            };
            if name.starts_with("--") || SUBCOMMANDS.contains(&name) {
                if name.len() == arg.len() {
                    arg.clone()
                } else {
                    format!("{name}=<value>")
                }
            } else {
                "<value>".to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---- the chain: processes, logs and one frozen report --------------------

pub fn workspace_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("crates/ak-itests has a workspace root two levels up")
        .to_path_buf()
}

pub fn cargo_bin() -> PathBuf {
    if let Some(cargo) = std::env::var_os("CARGO") {
        return PathBuf::from(cargo);
    }
    std::env::var_os("USERPROFILE")
        .map(|home| {
            PathBuf::from(home).join(".cargo").join(if cfg!(windows) {
                "bin\\cargo.exe"
            } else {
                "bin/cargo"
            })
        })
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("cargo"))
}

/// Path of the `ak-cli` executable (which also provides the
/// `registry-server` subcommand), building it once if needed.
pub fn cli_exe() -> PathBuf {
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    EXE.get_or_init(|| {
        let root = workspace_root();
        let target_dir = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target"));
        let exe = target_dir.join("debug").join(if cfg!(windows) {
            "ak-cli.exe"
        } else {
            "ak-cli"
        });
        let output = Command::new(cargo_bin())
            .args(["build", "-p", "ak-cli"])
            .current_dir(&root)
            .output()
            .unwrap_or_else(|err| panic!("cannot run cargo build -p ak-cli: {err}"));
        assert!(
            output.status.success(),
            "cargo build -p ak-cli failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(exe.exists(), "cargo build produced no {}", exe.display());
        exe
    })
    .clone()
}

/// The port a `registry-server --port 0` bound, from its `v2 pairing
/// registry on tls <addr> (db …)` line. The server prints that line only
/// once it listens (2026-11-19 review), so no port is picked here and
/// bound later by another process, and no client starts too early.
pub fn announced_registry_port(line: &str) -> u16 {
    line.split("v2 pairing registry on tls ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|token| token.parse::<SocketAddr>().ok())
        .map(|addr| addr.port())
        .filter(|port| *port != 0)
        .unwrap_or_else(|| panic!("bound address in the registry line: {}", redact(line)))
}

/// Lines a piped stream produced so far, each stamped with the moment the
/// reader thread read it, fed by a reader thread so a full pipe can never
/// block the child. A stdout log also holds its process's stderr and its
/// exit status (from a watcher thread), so a timed-out wait reports all
/// three (2026-11-19 review: a CLI that fails before its first stdout line
/// says why only on stderr).
///
/// Q-N3 recurrence (2026-11-27): a report shows every line of every process
/// of the chain with milliseconds since the first of those lines, how each
/// pipe ended (closed by the writer, or a read error) and each process's
/// exit status, and never prints a task code, a registry fingerprint, a
/// pairing id, a filesystem path or an address that is not loopback.
///
/// What a report keeps on purpose (round 26, review 24's R4-11), for a
/// failure of a chain is located by it: the first four bytes of an id the
/// product itself prints in that short form — a pairing's, a device's, a
/// registry's, a code's, a peer's — as eight hex digits (`pairing 0badf00d`,
/// `device 1a2b3c4d`, `peer 5a5aa5a5`), never the whole id; and a loopback
/// address with its port. The same four bytes are the key that lines the
/// processes of one chain up: the registry's decision lines name a pairing
/// by them, and the database is asked about them under an alias. A device's
/// free display name behind `(name` and a peer's complete check code are
/// not kept: they locate nothing.
#[derive(Clone, Default)]
pub struct LineLog {
    pub state: Arc<Mutex<LogState>>,
    pub stderr: Option<Arc<Mutex<LogState>>>,
    /// The process tag, for a report's heading.
    pub name: Option<String>,
    /// What the watcher thread concluded about the process's end.
    pub exit: Option<Arc<Mutex<Watched>>>,
}

/// What the watcher of a child process knows about how it ended.
#[derive(Clone, Default)]
pub enum Watched {
    /// Still running (or not watched at all).
    #[default]
    Running,
    Exited(std::process::ExitStatus),
    /// The watcher could not keep polling the child: its end is unknown.
    Unwatched(String),
}

/// One of a process's two pipes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// One line read off a pipe and the moment it was read: precisely, for the
/// decisions a wait makes, and in whole milliseconds since the origin, for
/// the report.
#[derive(Clone)]
pub struct TimedLine {
    /// When the parent read the line.
    pub at: Instant,
    /// The same moment in whole milliseconds since the origin: what the
    /// report prints.
    pub at_ms: u128,
    pub text: String,
}

impl TimedLine {
    /// A line read now.
    pub fn now(text: String) -> TimedLine {
        let at = Instant::now();
        TimedLine {
            at,
            at_ms: since_origin_ms(),
            text,
        }
    }

    /// A line read at `at`.
    pub fn read_at(at: Instant, text: String) -> TimedLine {
        TimedLine {
            at,
            at_ms: ms_since_origin(at),
            text,
        }
    }

    /// Whether the line was read strictly before `deadline`.
    pub fn was_read_before(&self, deadline: Instant) -> bool {
        self.at < deadline
    }
}

#[derive(Default)]
pub struct LogState {
    pub lines: Vec<TimedLine>,
    /// How the pipe ended and when: `None` for the error means the writer
    /// closed it; `None` for the whole field means it is still open.
    pub end: Option<(u128, Option<String>)>,
}

/// The test binary's monotonic origin: every captured line is stamped with
/// the time since it (tests in one binary share it; each report then counts
/// from its own first line).
pub fn origin() -> Instant {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    *ORIGIN.get_or_init(Instant::now)
}

pub fn since_origin_ms() -> u128 {
    origin().elapsed().as_millis()
}

fn ms_since_origin(at: Instant) -> u128 {
    at.checked_duration_since(origin())
        .map_or(0, |since| since.as_millis())
}

/// How long a report waits for the last lines of a process that already
/// exited: they can still be in the pipes when its exit is first seen
/// (review 20), and the first error is often the last line.
pub const SETTLE: std::time::Duration = std::time::Duration::from_millis(1000);

/// How long a report may take for one read of the registry database.
pub const SNAPSHOT_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

thread_local! {
    /// How many times this thread settled, froze and ran the snapshot
    /// script: for the tests that check "once".
    static COUNTS: std::cell::Cell<(u32, u32, u32)> = const { std::cell::Cell::new((0, 0, 0)) };
}

/// (settles, freezes, snapshot script runs) on this thread so far.
pub fn counts() -> (u32, u32, u32) {
    COUNTS.with(|counts| counts.get())
}

fn count_settle() {
    COUNTS.with(|counts| {
        let (settles, freezes, runs) = counts.get();
        counts.set((settles + 1, freezes, runs));
    });
}

fn count_freeze() {
    COUNTS.with(|counts| {
        let (settles, freezes, runs) = counts.get();
        counts.set((settles, freezes + 1, runs));
    });
}

fn count_snapshot_run() {
    COUNTS.with(|counts| {
        let (settles, freezes, runs) = counts.get();
        counts.set((settles, freezes, runs + 1));
    });
}

/// Wait, at most [`SETTLE`], until every process here that already exited
/// has nothing left coming out of its pipes. A process still running is
/// not waited for.
pub fn settle(logs: &[&LineLog]) {
    count_settle();
    let until = Instant::now() + SETTLE;
    while Instant::now() < until {
        let pending = logs
            .iter()
            .any(|log| log.exit().is_some() && !log.pipes_ended());
        if !pending {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn pipes(log: &LineLog) -> impl Iterator<Item = &Arc<Mutex<LogState>>> {
    std::iter::once(&log.state).chain(log.stderr.as_ref())
}

/// Whether two logs are two views of one process: a pipe of one is a pipe
/// of the other.
fn share_a_pipe(a: &LineLog, b: &LineLog) -> bool {
    pipes(a).any(|pipe| pipes(b).any(|other| Arc::ptr_eq(pipe, other)))
}

/// `logs` with every process once: a log is left out when one of its
/// pipes is a pipe of a log already kept (the bare stderr log of a process
/// whose stdout log is listed). A report shows each process once, however
/// the wait that produced it was phrased.
pub fn unique_processes<'a>(logs: &[(&'a str, &'a LineLog)]) -> Vec<(&'a str, &'a LineLog)> {
    let mut kept: Vec<(&str, &LineLog)> = Vec::new();
    for &(name, log) in logs {
        let same = |state: &Arc<Mutex<LogState>>| {
            kept.iter()
                .any(|(_, seen)| pipes(seen).any(|pipe| Arc::ptr_eq(pipe, state)))
        };
        if !pipes(log).any(same) {
            kept.push((name, log));
        }
    }
    kept
}

/// One process as a report froze it.
#[derive(Clone)]
pub struct FrozenProcess {
    pub name: String,
    pub out: Vec<TimedLine>,
    pub err: Vec<TimedLine>,
    /// How each pipe ended and when: the error is `None` when the writer
    /// closed the pipe, the whole field `None` while it is still open.
    pub out_end: Option<(u128, Option<String>)>,
    pub err_end: Option<(u128, Option<String>)>,
    pub exit: Watched,
}

fn copy_process(name: &str, log: &LineLog) -> FrozenProcess {
    let out = log
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let err = log.stderr.as_ref().map(|state| {
        state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    });
    FrozenProcess {
        name: name.to_string(),
        out: out.lines.clone(),
        err: err
            .as_ref()
            .map(|err| err.lines.clone())
            .unwrap_or_default(),
        out_end: out.end.clone(),
        err_end: err.as_ref().and_then(|err| err.end.clone()),
        exit: log.watched(),
    }
}

/// Every process of a chain, taken once for one report (plan of 2026-11-28,
/// after reviews 21 and 22): the last lines of processes that already
/// exited are waited for, then every pipe, every exit status and the common
/// origin are frozen, and the registry database is read once. A summary,
/// the details and whatever a test decides all read this one copy, so they
/// cannot disagree. The registry's decisions are cut from its frozen
/// stderr, not read again; the lookups and the global snapshot come from
/// the one run of the snapshot script. Lines that only arrived after the
/// cut are in nothing here.
pub struct Frozen {
    pub origin: u128,
    pub processes: Vec<FrozenProcess>,
    /// When the pipes were copied.
    pub cut_at_ms: u128,
    /// Which of `processes` is the registry this thread started, when it
    /// is among them.
    registry: Option<usize>,
    /// The registry's decisions since the cursor, redacted; with no cursor,
    /// its whole stderr. With no cursor they are marked where they stand in
    /// the registry's timeline, and listed only when the registry is not
    /// among the processes.
    pub decisions: Vec<String>,
    /// Where the registry's decisions were to be read from: `None` when no
    /// cursor was set on this registry instance.
    pub cursor: Option<usize>,
    /// The lookups of the transactions the decisions name — the `about`
    /// part of the snapshot script's one output — or why there are none.
    pub transactions: Option<String>,
    /// The rest of that output.
    pub snapshot: String,
    /// When the snapshot script was started and when it had ended.
    pub snapshot_from_ms: Option<u128>,
    pub snapshot_to_ms: Option<u128>,
    /// What could be timed of that run of the script, when it ran.
    pub stages: Option<SnapshotStages>,
}

/// The first four bytes of every pairing id that `lines` name where the
/// registry's decision lines print them: behind the word `pairing`, as one
/// word of its own — in a bracket of its own (`(pairing XXXXXXXX)`, closed
/// right behind the digits) or with a field behind it (`pairing XXXXXXXX
/// aborted by …`, `sweep: pairing XXXXXXXX is past …`, `pairing XXXXXXXX
/// notice …`). Only exactly eight hex digits are a prefix, and only when
/// the word's left side is the line's start, a space, or a bracket that is
/// behind one of those: seven or nine digits, a longer identifier, an
/// underscore or another letter behind the digits, a bracket not closed, a
/// word behind the digits that is not there, other bytes — none is a
/// prefix, and none of them makes this panic (review 23). In order of
/// first appearance.
pub fn pairing_prefixes_in<S: AsRef<str>>(lines: impl IntoIterator<Item = S>) -> Vec<[u8; 4]> {
    let mut prefixes: Vec<[u8; 4]> = Vec::new();
    for line in lines {
        let line = line.as_ref();
        let bytes = line.as_bytes();
        let mut at = 0;
        while let Some(found) = line[at..].find("pairing ") {
            let word_at = at + found;
            at = word_at + "pairing ".len();
            // The word's left side: the line's start, a space, or a bracket
            // of its own — one behind the line's start or a space.
            let bracket = word_at > 0 && bytes[word_at - 1] == b'(';
            let left = word_at == 0
                || bytes[word_at - 1] == b' '
                || (bracket && (word_at == 1 || bytes[word_at - 2] == b' '));
            if !left {
                continue;
            }
            let digits = &bytes[at..];
            if digits.len() < 8 || !digits[..8].iter().all(u8::is_ascii_hexdigit) {
                continue;
            }
            // The word's right side closes its shape: the bracket right
            // behind the digits, or a space with a field behind it.
            let right = match (bracket, digits.get(8)) {
                (true, Some(b')')) => true,
                (false, Some(b' ')) => digits.len() > 9,
                _ => false,
            };
            if !right {
                continue;
            }
            let mut prefix = [0u8; 4];
            for (index, slot) in prefix.iter_mut().enumerate() {
                let pair = &line[at + index * 2..at + index * 2 + 2];
                *slot = u8::from_str_radix(pair, 16).expect("eight hex digits");
            }
            at += 8;
            if !prefixes.contains(&prefix) {
                prefixes.push(prefix);
            }
        }
    }
    prefixes
}

/// Whether a registry line is a decision or a notice: it names a pairing.
fn is_decision_line(text: &str) -> bool {
    !pairing_prefixes_in([text]).is_empty()
}

pub fn freeze(logs: &[(&str, &LineLog)]) -> Frozen {
    count_freeze();
    let processes = unique_processes(logs);
    settle(&processes.iter().map(|(_, log)| *log).collect::<Vec<_>>());
    let registry = REGISTRY.with(|slot| slot.borrow().clone());
    let registry_index = registry.as_ref().and_then(|registry| {
        processes
            .iter()
            .position(|(_, log)| share_a_pipe(log, &registry.log))
    });
    let frozen: Vec<FrozenProcess> = processes
        .iter()
        .map(|(name, log)| copy_process(name, log))
        .collect();
    // The registry of this thread is copied with the others, also when the
    // caller left it out: its decisions are read from this copy.
    let registry_copy = registry.as_ref().map(|registry| match registry_index {
        Some(index) => frozen[index].clone(),
        None => copy_process(
            registry.log.name.as_deref().unwrap_or("registry"),
            &registry.log,
        ),
    });
    let origin = frozen
        .iter()
        .flat_map(|process| [&process.out, &process.err])
        .filter_map(|lines| lines.first())
        .map(|line| line.at_ms)
        .min()
        .unwrap_or_else(since_origin_ms);
    let cut_at_ms = since_origin_ms();
    let cursor = registry.as_ref().and_then(|registry| registry.cursor);
    // Between the cut and what is read off it: every pipe is copied and no
    // lock is held. A test's hook runs here, so that a decision the registry
    // writes after the cut can be shown to reach the next report only
    // (review 23).
    after_the_cut();
    let decided: Vec<&TimedLine> = registry_copy
        .iter()
        .flat_map(|copy| copy.err.iter().skip(cursor.unwrap_or(0)))
        .collect();
    let decisions: Vec<String> = decided.iter().map(|line| redact(&line.text)).collect();
    let prefixes = pairing_prefixes_in(decided.iter().map(|line| line.text.as_str()));
    let aliases: Vec<String> = (1..=prefixes.len())
        .map(|index| format!("pairing-attempt-{index}"))
        .collect();
    let about: Vec<(&str, [u8; 4])> = aliases
        .iter()
        .zip(&prefixes)
        .map(|(alias, prefix)| (alias.as_str(), *prefix))
        .collect();
    // The one read of the database: the lookups and the global snapshot
    // come out of it together.
    let mut stages = None;
    let snapshot = registry.as_ref().map(|registry| {
        registry_snapshot_about_until(&registry.db, &about, Instant::now() + SNAPSHOT_BUDGET)
            .inspect(|timed| stages = Some(timed.stages.clone()))
    });
    let (transactions, snapshot, snapshot_from_ms, snapshot_to_ms) = match snapshot {
        None => (None, SnapshotFailure::NoDatabase.report(), None, None),
        Some(Err(failure)) => (None, failure.report(), None, None),
        Some(Ok(timed)) => {
            let transactions = match json_member(&timed.text, "about") {
                Some(raw) => Some(format!("{{\"about\": {raw}}}")),
                // Asked for, and not there: the transactions table is not
                // there to look in — which is not "no such transaction".
                None if !about.is_empty() => Some(
                    "no lookups in the snapshot: it has no \"about\" (the transactions table is not there)"
                        .to_string(),
                ),
                None => None,
            };
            let rest = without_member(&timed.text, "about");
            (
                transactions,
                rest,
                Some(ms_since_origin(timed.started)),
                Some(ms_since_origin(timed.ended)),
            )
        }
    };
    Frozen {
        origin,
        processes: frozen,
        cut_at_ms,
        registry: registry_index,
        decisions,
        cursor,
        transactions,
        snapshot,
        snapshot_from_ms,
        snapshot_to_ms,
        stages,
    }
}

impl Frozen {
    pub fn process(&self, name: &str) -> Option<&FrozenProcess> {
        self.processes.iter().find(|process| process.name == name)
    }

    /// The report's text: each process once, as a timeline of both pipes
    /// counted from the first line any of them wrote, then the registry's
    /// decisions, the transactions they name, and the registry database
    /// with the moments it was read. Nothing is read for it.
    pub fn render(&self) -> String {
        let mut report = String::new();
        for (index, process) in self.processes.iter().enumerate() {
            // The name locates the process inside the report; what the
            // heading shows of it is redacted like any other text (review 23).
            report.push_str(&format!(
                "\n--- {} (milliseconds since the first line of this report):\n",
                redact(&process.name)
            ));
            // With no cursor the registry's decisions are marked where they
            // stand, not listed a second time.
            let marked = self.cursor.is_none() && self.registry == Some(index);
            report.push_str(&process.timeline_with(self.origin, marked).join("\n"));
        }
        match self.cursor {
            Some(from) if !self.decisions.is_empty() => {
                report.push_str(&format!(
                    "\n--- registry decisions and notices from its stderr line {from} on, as the log stood at +{} ms ({} line(s)):\n{}",
                    self.cut_at_ms.saturating_sub(self.origin),
                    self.decisions.len(),
                    self.decisions.join("\n")
                ));
            }
            // The registry is not among the processes: its decisions are
            // listed, the whole log of it, for no cursor was set.
            None if self.registry.is_none() && !self.decisions.is_empty() => {
                report.push_str(&format!(
                    "\n--- registry decisions and notices, its whole stderr as the log stood at +{} ms ({} line(s)):\n{}",
                    self.cut_at_ms.saturating_sub(self.origin),
                    self.decisions.len(),
                    self.decisions.join("\n")
                ));
            }
            _ => {}
        }
        if let Some(about) = &self.transactions {
            report.push_str(&format!(
                "\n--- the transactions those decisions name: the database's only candidate for each pairing's first four bytes. \
                 A candidate is the attempt's only when its decision, its role and its flow agree ({}):\n{}",
                self.read_times(),
                about
            ));
        }
        report.push_str(&format!(
            "\n--- registry database, read-only snapshot ({}; the log was cut at +{} ms):\n{}",
            self.read_times(),
            self.cut_at_ms.saturating_sub(self.origin),
            self.snapshot
        ));
        if let Some(stages) = &self.stages {
            report.push('\n');
            report.push_str(&stages.describe());
        }
        report
    }

    /// When the snapshot script ran, for the report.
    fn read_times(&self) -> String {
        match (self.snapshot_from_ms, self.snapshot_to_ms) {
            (Some(from), Some(to)) => format!(
                "read from +{} ms to +{} ms",
                from.saturating_sub(self.origin),
                to.saturating_sub(self.origin)
            ),
            _ => "not read".to_string(),
        }
    }
}

impl FrozenProcess {
    /// The lines of both pipes, redacted, each with milliseconds since
    /// `origin` and the stream it came from; then how each pipe ended and
    /// the exit status (still-open pipes last).
    pub fn timeline(&self, origin: u128) -> Vec<String> {
        self.timeline_with(origin, false)
    }

    /// [`Self::timeline`]; with `marked`, the registry's decision lines get
    /// a mark in front.
    fn timeline_with(&self, origin: u128, marked: bool) -> Vec<String> {
        let mut rows: Vec<(u128, String)> = Vec::new();
        for (state, ended, tag) in [
            (&self.out, &self.out_end, "out"),
            (&self.err, &self.err_end, "err"),
        ] {
            for line in state {
                let mark = if marked && tag == "err" && is_decision_line(&line.text) {
                    "[decision] "
                } else {
                    ""
                };
                rows.push((
                    line.at_ms,
                    format!(
                        "[+{:>7} ms] {tag}: {mark}{}",
                        line.at_ms.saturating_sub(origin),
                        redact(&line.text)
                    ),
                ));
            }
            match ended {
                Some((at, None)) => rows.push((
                    *at,
                    format!(
                        "[+{:>7} ms] {tag}: <pipe closed by the writer>",
                        at.saturating_sub(origin)
                    ),
                )),
                Some((at, Some(error))) => rows.push((
                    *at,
                    format!(
                        "[+{:>7} ms] {tag}: <pipe lost on a read error: {}>",
                        at.saturating_sub(origin),
                        error_shown(error)
                    ),
                )),
                None => rows.push((u128::MAX, format!("[+      ? ms] {tag}: <pipe still open>"))),
            }
        }
        match &self.exit {
            Watched::Exited(status) if status.success() => {
                rows.push((u128::MAX, format!("exit status: {status}")))
            }
            Watched::Exited(status) => rows.push((u128::MAX - 1, format!("exit status: {status}"))),
            Watched::Unwatched(error) => rows.push((
                u128::MAX - 1,
                format!(
                    "exit status: unknown; the watcher could not poll the child: {}",
                    error_shown(error)
                ),
            )),
            Watched::Running => rows.push((
                u128::MAX,
                "exit status: <process still running>".to_string(),
            )),
        }
        rows.sort_by_key(|(at, _)| *at);
        rows.into_iter().map(|(_, text)| text).collect()
    }

    pub fn out_text(&self) -> String {
        Self::text_of(&self.out)
    }

    pub fn err_text(&self) -> String {
        Self::text_of(&self.err)
    }

    pub fn text_of(lines: &[TimedLine]) -> String {
        lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Why a wait stopped, taken once when it is decided and read by the report.
#[derive(Debug)]
pub enum Stop {
    /// The wait's deadline passed.
    Deadline,
    /// This process or one of the others was over and had not ended well.
    Early(Vec<String>),
}

/// What a report keeps of an I/O error a reader or a watcher of a process
/// met: its kind and, when it has one, its OS code — never the system's
/// words, which can carry a path (review 23).
fn io_error_kept(error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!("{:?} (os error {code})", error.kind()),
        None => format!("{:?}", error.kind()),
    }
}

/// What a report shows of an error's text as a reader or a watcher of a
/// process held it: a kind the text starts with — one of the
/// `std::io::ErrorKind` names — and the OS code it ends with; nothing else
/// of it (review 23). A text that is neither is "an error".
fn error_shown(text: &str) -> String {
    const KINDS: &[&str] = &[
        "AddrInUse",
        "AddrNotAvailable",
        "AlreadyExists",
        "BrokenPipe",
        "ConnectionAborted",
        "ConnectionRefused",
        "ConnectionReset",
        "HostUnreachable",
        "Interrupted",
        "InvalidData",
        "InvalidInput",
        "NetworkDown",
        "NetworkUnreachable",
        "NotADirectory",
        "NotConnected",
        "NotFound",
        "Other",
        "OutOfMemory",
        "PermissionDenied",
        "TimedOut",
        "Uncategorized",
        "UnexpectedEof",
        "Unsupported",
        "WouldBlock",
        "WriteZero",
    ];
    let text = text.trim();
    let kind = KINDS.iter().copied().find(|kind| {
        text.strip_prefix(kind)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    });
    // `(os error 109)` at the end of the text, and digits only inside.
    let code = text
        .rfind("(os error ")
        .filter(|_| text.ends_with(')'))
        .map(|at| &text[at + "(os error ".len()..text.len() - 1])
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()));
    match (kind, code) {
        (Some(kind), Some(code)) => format!("{kind} (os error {code})"),
        (Some(kind), None) => kind.to_string(),
        (None, Some(code)) => format!("os error {code}"),
        (None, None) => "an error".to_string(),
    }
}

impl LineLog {
    pub fn spawn_reader(stream: impl Read + Send + 'static) -> Self {
        let log = LineLog::default();
        let sink = Arc::clone(&log.state);
        std::thread::spawn(move || {
            let mut read_error = None;
            for line in BufReader::new(stream).lines() {
                match line {
                    Ok(text) => {
                        let line = TimedLine::now(text);
                        let mut state = sink.lock().unwrap_or_else(|p| p.into_inner());
                        state.lines.push(line);
                    }
                    Err(error) => {
                        read_error = Some(io_error_kept(&error));
                        break;
                    }
                }
            }
            // The pipe ended: closed by the writer, or on a read error.
            let mut state = sink.lock().unwrap_or_else(|p| p.into_inner());
            state.end = Some((since_origin_ms(), read_error));
        });
        log
    }

    /// Report `stderr` (the same process's other stream) on a timeout.
    pub fn with_stderr(mut self, stderr: &LineLog) -> Self {
        self.stderr = Some(Arc::clone(&stderr.state));
        self
    }

    pub fn named(mut self, name: &str) -> Self {
        self.name = Some(name.to_string());
        self
    }

    pub fn watched_by(mut self, exit: &Arc<Mutex<Watched>>) -> Self {
        self.exit = Some(Arc::clone(exit));
        self
    }

    /// A log that no pipe feeds: the caller states its lines, whether its
    /// pipes ended, and what the watcher concluded — for synthetic reports.
    pub fn synthetic(
        name: &str,
        out: &[String],
        err: &[String],
        ended: bool,
        exit: Watched,
    ) -> LineLog {
        let now = Instant::now();
        let state = |lines: &[String]| -> Arc<Mutex<LogState>> {
            Arc::new(Mutex::new(LogState {
                lines: lines
                    .iter()
                    .map(|text| TimedLine::read_at(now, text.clone()))
                    .collect(),
                end: ended.then_some((since_origin_ms(), None)),
            }))
        };
        LineLog {
            state: state(out),
            stderr: Some(state(err)),
            name: Some(name.to_string()),
            exit: Some(Arc::new(Mutex::new(exit))),
        }
    }

    /// What the watcher concluded so far.
    pub fn watched(&self) -> Watched {
        self.exit
            .as_ref()
            .map(|watched| watched.lock().unwrap_or_else(|p| p.into_inner()).clone())
            .unwrap_or(Watched::Running)
    }

    /// The lines of `stream` so far, for the callers that parse them.
    pub fn lines_of(&self, stream: Stream) -> Vec<TimedLine> {
        let state = match stream {
            Stream::Stdout => &self.state,
            Stream::Stderr => self.stderr.as_ref().unwrap_or(&self.state),
        };
        state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .lines
            .clone()
    }

    /// This stream's raw lines so far.
    pub fn snapshot(&self) -> Vec<String> {
        self.lines_of(Stream::Stdout)
            .into_iter()
            .map(|line| line.text)
            .collect()
    }

    /// The process's exit status once the watcher saw it.
    pub fn exit(&self) -> Option<std::process::ExitStatus> {
        match self.watched() {
            Watched::Exited(status) => Some(status),
            _ => None,
        }
    }

    /// When the first line of this log or its stderr was read.
    pub fn earliest_ms(&self) -> Option<u128> {
        [Stream::Stdout, Stream::Stderr]
            .into_iter()
            .filter_map(|stream| self.lines_of(stream).first().map(|line| line.at_ms))
            .min()
    }

    /// Both pipes ended (closed or on a read error).
    pub fn pipes_ended(&self) -> bool {
        let ended = |state: &Arc<Mutex<LogState>>| {
            state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .end
                .is_some()
        };
        let err = self.stderr.as_ref().map(ended).unwrap_or(true);
        ended(&self.state) && err
    }

    /// The process is over and did not end well: it exited unsuccessfully,
    /// or both its pipes ended after an error record — one condition or the
    /// other, whichever the watcher and the reader threads report first.
    /// An exit status of 0 does not settle it by itself: a process can
    /// print its error and exit 0. It cannot produce the line a wait is
    /// looking for, so the wait stops and reports now.
    pub fn ended_with_error(&self) -> bool {
        let exited_badly = matches!(self.watched(), Watched::Exited(status) if !status.success());
        exited_badly || (self.pipes_ended() && self.has_error_line())
    }

    /// An error record on this process's error stream. None is looked for
    /// on stdout, where a line that starts with `Error:` is text a process
    /// that ended well may write: the CLI's errors and a Rust panic's
    /// header go to stderr (review 23).
    pub fn has_error_line(&self) -> bool {
        self.stderr.as_ref().is_some_and(|state| {
            state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .lines
                .iter()
                .any(|line| is_error_record(&line.text))
        })
    }

    /// This process as one timeline counted from its earliest line. The
    /// last lines of a process that already exited are waited for (see
    /// [`settle`]).
    pub fn report(&self) -> String {
        freeze(&[(self.name.as_deref().unwrap_or("this process"), self)]).render()
    }

    /// First line containing `needle`, polling until it appears.
    pub fn wait_for(&self, needle: &str, timeout: std::time::Duration) -> String {
        self.wait_for_stream(Stream::Stdout, needle, timeout, &[])
    }

    /// [`Self::wait_for`], with `others`' output (stderr included) in the
    /// timeout report too: a wait on one process often runs out because of
    /// another (2026-11-20 review of batch Q: a Windows CI run timed out
    /// waiting for the receiver's offer line, and the report held only
    /// the receiver's side).
    pub fn wait_for_reporting(
        &self,
        needle: &str,
        timeout: std::time::Duration,
        others: &[(&str, &LineLog)],
    ) -> String {
        self.wait_for_stream(Stream::Stdout, needle, timeout, others)
    }

    /// [`Self::wait_for`] on one stream of this process. The stream only
    /// decides where the line is looked for; the report, when the wait
    /// gives up, always comes from this process — both pipes, one exit
    /// status — and from every other process this test thread still
    /// holds, those named in `others` and those not, each once. The wait
    /// stops as soon as this process or one of `others` is over and did
    /// not end well (Q-N3, 2026-11-27): the registry is still alive then,
    /// so its log and a read-only snapshot of its database go into the
    /// report. A line counts only when it was read strictly before the
    /// deadline (review 22); one read later shows in that report and does
    /// not count as the line having come in time. A line can still come in
    /// between the wait's look at the buffer and its reading of the clock;
    /// as the wait is about to end it looks once more, and a line then in
    /// the buffer that was read strictly before the deadline is taken
    /// (round 26, review 24's R1-8). The stop itself is decided once.
    pub fn wait_for_stream(
        &self,
        stream: Stream,
        needle: &str,
        timeout: std::time::Duration,
        others: &[(&str, &LineLog)],
    ) -> String {
        let deadline = clock_now() + timeout;
        loop {
            if let Some(line) = self.line_read_before(stream, needle, deadline) {
                return line.text;
            }
            let now = clock_now();
            if let Some(stop) = self.stop_at(deadline, now, others) {
                if let Some(line) = self.line_read_before(stream, needle, deadline) {
                    return line.text;
                }
                self.give_up(
                    &stop,
                    stream,
                    // The words looked for are the test's own; a report
                    // shows them as it shows any other text (review 23).
                    &format!("containing {:?}", redact(needle)),
                    timeout,
                    others,
                );
            }
            std::thread::sleep(sleep_until(deadline, now));
        }
    }

    /// The first line of `stream` that contains `needle` and was read
    /// strictly before `deadline`: what a wait takes.
    pub fn line_read_before(
        &self,
        stream: Stream,
        needle: &str,
        deadline: Instant,
    ) -> Option<TimedLine> {
        self.lines_of(stream)
            .into_iter()
            .find(|line| line.was_read_before(deadline) && line.text.contains(needle))
    }

    /// How many lines of `stream` contain `needle` and were read strictly
    /// before `deadline`.
    pub fn lines_read_before(&self, stream: Stream, needle: &str, deadline: Instant) -> usize {
        self.lines_of(stream)
            .into_iter()
            .filter(|line| line.was_read_before(deadline) && line.text.contains(needle))
            .count()
    }

    /// Wait until at least `count` lines of stdout contain `needle`; a wait
    /// that gives up reports as [`Self::wait_for_stream`] does, and looks
    /// once more before it gives up as that does.
    pub fn wait_count(&self, needle: &str, count: usize, timeout: std::time::Duration) {
        let deadline = clock_now() + timeout;
        loop {
            if self.lines_read_before(Stream::Stdout, needle, deadline) >= count {
                return;
            }
            let now = clock_now();
            if let Some(stop) = self.stop_at(deadline, now, &[]) {
                if self.lines_read_before(Stream::Stdout, needle, deadline) >= count {
                    return;
                }
                self.give_up(
                    &stop,
                    Stream::Stdout,
                    &format!(
                        "with at least {count} line(s) containing {:?}",
                        redact(needle)
                    ),
                    timeout,
                    &[],
                );
            }
            std::thread::sleep(sleep_until(deadline, now));
        }
    }

    /// Why a wait has run out, decided once: the deadline passed, or before
    /// it this process or one of `others` was over and did not end well.
    /// The deadline decides first: at it or after it the wait has run out
    /// in time, whether or not a process also ended badly at that moment —
    /// "stopped early" says there was budget left (review 23). `None` to
    /// wait on.
    fn stop_at(
        &self,
        deadline: Instant,
        now: Instant,
        others: &[(&str, &LineLog)],
    ) -> Option<Stop> {
        if now >= deadline {
            return Some(Stop::Deadline);
        }
        let mut who: Vec<String> = Vec::new();
        if self.ended_with_error() {
            who.push(self.name.as_deref().unwrap_or("this process").to_string());
        }
        who.extend(
            others
                .iter()
                .filter(|(_, other)| other.ended_with_error())
                .map(|(name, _)| name.to_string()),
        );
        (!who.is_empty()).then_some(Stop::Early(who))
    }

    /// Panic with the report of every process for a wait that ran out.
    /// `stop` is the decision the wait took; it is not looked at again.
    fn give_up(
        &self,
        stop: &Stop,
        stream: Stream,
        what: &str,
        timeout: std::time::Duration,
        others: &[(&str, &LineLog)],
    ) -> ! {
        let why = match stop {
            Stop::Deadline => format!("waited the full {timeout:?}"),
            Stop::Early(who) => format!(
                "stopped early: {} had already ended without success",
                who.iter()
                    .map(|who| redact(who))
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
        };
        let stream = match stream {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        };
        let mut logs: Vec<(&str, &LineLog)> =
            vec![(self.name.as_deref().unwrap_or("this process"), self)];
        logs.extend_from_slice(others);
        // Every other process this test thread still holds goes in too: a
        // wait on one process often runs out because of another, whichever
        // was named.
        let live = live_processes();
        logs.extend(
            live.iter()
                .map(|log| (log.name.as_deref().unwrap_or("process"), log)),
        );
        panic!(
            "no line of the {stream} {what} ({why}){}",
            freeze(&logs).render()
        );
    }
}

/// How long a wait sleeps before it looks again: until its deadline.
fn sleep_until(deadline: Instant, now: Instant) -> std::time::Duration {
    deadline
        .saturating_duration_since(now)
        .min(std::time::Duration::from_millis(50))
}

/// An error record: the CLI's `Error:` at the start of a line, or a Rust
/// panic's header. The same words inside a file name or a message are not
/// one (review 22).
fn is_error_record(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("Error:") || (text.starts_with("thread '") && text.contains(" panicked at "))
}

thread_local! {
    /// Every process this test thread spawned and has not dropped, in spawn
    /// order. A report names them all — also the one a wait gave up on
    /// before its first line (plan of 2026-11-28, section F).
    static LIVE: std::cell::RefCell<Vec<LineLog>> = const { std::cell::RefCell::new(Vec::new()) };

    /// The registry this test thread started last: its log, its database,
    /// and where a report is to start reading its decisions (`None`: no
    /// cursor). Another registry replaces the whole of it, cursor included.
    static REGISTRY: std::cell::RefCell<Option<Registry>> = const { std::cell::RefCell::new(None) };

    /// The clock this thread's waits read while a test holds it; `None` is
    /// the real one.
    static HELD_CLOCK: std::cell::RefCell<Option<Box<dyn Fn() -> Instant>>> =
        const { std::cell::RefCell::new(None) };

    /// What this thread's next freezes call between the cut and what is
    /// read off it, while a test holds it; `None` is nothing.
    static AFTER_THE_CUT: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Now, from the real clock or from the one a test holds on this thread.
pub fn clock_now() -> Instant {
    HELD_CLOCK.with(|slot| match slot.borrow().as_ref() {
        Some(held) => held(),
        None => Instant::now(),
    })
}

/// Has the waits of this thread — [`LineLog::wait_for_stream`] and
/// [`LineLog::wait_count`] — read the time from `now` until the guard is
/// dropped. A test's fixture: the three points round a deadline can be
/// produced without sleeping to them (review 23).
pub fn hold_clock(now: impl Fn() -> Instant + 'static) -> impl Drop {
    struct Held;
    impl Drop for Held {
        fn drop(&mut self) {
            HELD_CLOCK.with(|slot| *slot.borrow_mut() = None);
        }
    }
    HELD_CLOCK.with(|slot| *slot.borrow_mut() = Some(Box::new(now)));
    Held
}

/// [`freeze`](freeze) of this thread calls `hook` once between the cut and
/// what is read off it — every pipe is copied and no lock is held, and no
/// decision, alias or cursor is derived yet — until the guard is dropped. A
/// test's fixture: a decision the registry writes in the hook must reach
/// the next report only (review 23).
pub fn on_after_the_cut(hook: impl FnMut() + 'static) -> impl Drop {
    struct Set;
    impl Drop for Set {
        fn drop(&mut self) {
            AFTER_THE_CUT.with(|slot| *slot.borrow_mut() = None);
        }
    }
    AFTER_THE_CUT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    Set
}

/// The hook a test set for the point between the cut and what is read off
/// it, if any.
fn after_the_cut() {
    AFTER_THE_CUT.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });
}

thread_local! {
    /// The interpreters a snapshot or a fixture tries while a test holds
    /// them; `None` are the usual ones.
    static HELD_INTERPRETERS: std::cell::RefCell<Option<Vec<Vec<std::ffi::OsString>>>> =
        const { std::cell::RefCell::new(None) };

    /// The script a snapshot runs while a test holds it; `None` is the
    /// repository's.
    static HELD_SNAPSHOT_SCRIPT: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };

    /// What this thread's next snapshots call once the interpreter has
    /// ended and before its pipes are read in, while a test holds it;
    /// `None` is nothing.
    static BEFORE_SNAPSHOT_COLLECT: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Has the snapshots and the fixtures of this thread try `candidates`, in
/// order, until the guard is dropped (a test's fixture).
pub fn hold_interpreters(candidates: Vec<Vec<std::ffi::OsString>>) -> impl Drop {
    struct Held;
    impl Drop for Held {
        fn drop(&mut self) {
            HELD_INTERPRETERS.with(|slot| *slot.borrow_mut() = None);
        }
    }
    HELD_INTERPRETERS.with(|slot| *slot.borrow_mut() = Some(candidates));
    Held
}

/// Has the snapshots of this thread run `script` until the guard is
/// dropped (a test's fixture).
pub fn hold_snapshot_script(script: std::path::PathBuf) -> impl Drop {
    struct Held;
    impl Drop for Held {
        fn drop(&mut self) {
            HELD_SNAPSHOT_SCRIPT.with(|slot| *slot.borrow_mut() = None);
        }
    }
    HELD_SNAPSHOT_SCRIPT.with(|slot| *slot.borrow_mut() = Some(script));
    Held
}

/// Has the snapshots of this thread call `hook` once the interpreter has
/// ended and before its pipes are read in, until the guard is dropped (a
/// test's fixture: a parent that collects late).
pub fn on_before_snapshot_collect(hook: impl FnMut() + 'static) -> impl Drop {
    struct Set;
    impl Drop for Set {
        fn drop(&mut self) {
            BEFORE_SNAPSHOT_COLLECT.with(|slot| *slot.borrow_mut() = None);
        }
    }
    BEFORE_SNAPSHOT_COLLECT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    Set
}

fn before_snapshot_collect() {
    BEFORE_SNAPSHOT_COLLECT.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });
}

/// The top-level members of `text` as `(key, raw value)` when `text` is
/// one JSON object and nothing else, written strictly: strings with JSON's
/// escapes only and no raw control character, numbers by JSON's grammar,
/// `true`, `false` and `null`, and no other whitespace than JSON's. `None`
/// for anything else (review 23: what a snapshot hands over is judged by
/// this, not by the lenient scan a report uses to show text).
fn strict_object(text: &str) -> Option<Vec<(&str, &str)>> {
    let bytes = text.as_bytes();
    let mut at = 0;
    fn space(bytes: &[u8], at: &mut usize) {
        while matches!(bytes.get(*at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            *at += 1;
        }
    }
    fn string(bytes: &[u8], at: &mut usize) -> bool {
        if bytes.get(*at) != Some(&b'"') {
            return false;
        }
        *at += 1;
        while let Some(&byte) = bytes.get(*at) {
            match byte {
                b'"' => {
                    *at += 1;
                    return true;
                }
                b'\\' => match bytes.get(*at + 1) {
                    Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => *at += 2,
                    Some(b'u')
                        if bytes
                            .get(*at + 2..*at + 6)
                            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)) =>
                    {
                        *at += 6
                    }
                    _ => return false,
                },
                0..=0x1f => return false,
                _ => *at += 1,
            }
        }
        false
    }
    fn number(bytes: &[u8], at: &mut usize) -> bool {
        let start = *at;
        if bytes.get(*at) == Some(&b'-') {
            *at += 1;
        }
        match bytes.get(*at) {
            Some(b'0') => *at += 1,
            Some(b'1'..=b'9') => {
                while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
                    *at += 1;
                }
            }
            _ => return false,
        }
        if bytes.get(*at) == Some(&b'.') {
            *at += 1;
            if !bytes.get(*at).is_some_and(u8::is_ascii_digit) {
                return false;
            }
            while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
                *at += 1;
            }
        }
        if matches!(bytes.get(*at), Some(b'e' | b'E')) {
            *at += 1;
            if matches!(bytes.get(*at), Some(b'+' | b'-')) {
                *at += 1;
            }
            if !bytes.get(*at).is_some_and(u8::is_ascii_digit) {
                return false;
            }
            while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
                *at += 1;
            }
        }
        *at > start
    }
    fn literal(bytes: &[u8], at: &mut usize, word: &[u8]) -> bool {
        if bytes.get(*at..*at + word.len()) == Some(word) {
            *at += word.len();
            true
        } else {
            false
        }
    }
    fn value(bytes: &[u8], at: &mut usize, depth: usize) -> bool {
        if depth > 64 {
            return false;
        }
        space(bytes, at);
        match bytes.get(*at) {
            Some(b'"') => string(bytes, at),
            Some(b'{') => {
                *at += 1;
                space(bytes, at);
                if bytes.get(*at) == Some(&b'}') {
                    *at += 1;
                    return true;
                }
                loop {
                    space(bytes, at);
                    if !string(bytes, at) {
                        return false;
                    }
                    space(bytes, at);
                    if bytes.get(*at) != Some(&b':') {
                        return false;
                    }
                    *at += 1;
                    if !value(bytes, at, depth + 1) {
                        return false;
                    }
                    space(bytes, at);
                    match bytes.get(*at) {
                        Some(b',') => *at += 1,
                        Some(b'}') => {
                            *at += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'[') => {
                *at += 1;
                space(bytes, at);
                if bytes.get(*at) == Some(&b']') {
                    *at += 1;
                    return true;
                }
                loop {
                    if !value(bytes, at, depth + 1) {
                        return false;
                    }
                    space(bytes, at);
                    match bytes.get(*at) {
                        Some(b',') => *at += 1,
                        Some(b']') => {
                            *at += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b't') => literal(bytes, at, b"true"),
            Some(b'f') => literal(bytes, at, b"false"),
            Some(b'n') => literal(bytes, at, b"null"),
            Some(b'-' | b'0'..=b'9') => number(bytes, at),
            _ => false,
        }
    }
    space(bytes, &mut at);
    if bytes.get(at) != Some(&b'{') {
        return None;
    }
    at += 1;
    let mut members = Vec::new();
    space(bytes, &mut at);
    if bytes.get(at) == Some(&b'}') {
        at += 1;
    } else {
        loop {
            space(bytes, &mut at);
            let key_from = at;
            if !string(bytes, &mut at) {
                return None;
            }
            // The key's content, between its quotes, as written.
            let key = &text[key_from + 1..at - 1];
            space(bytes, &mut at);
            if bytes.get(at) != Some(&b':') {
                return None;
            }
            at += 1;
            space(bytes, &mut at);
            let from = at;
            if !value(bytes, &mut at, 1) {
                return None;
            }
            members.push((key, &text[from..at]));
            space(bytes, &mut at);
            match bytes.get(at) {
                Some(b',') => at += 1,
                Some(b'}') => {
                    at += 1;
                    break;
                }
                _ => return None,
            }
        }
    }
    space(bytes, &mut at);
    (at == bytes.len()).then_some(members)
}

#[derive(Clone)]
struct Registry {
    log: LineLog,
    db: PathBuf,
    cursor: Option<usize>,
}

/// Every process this test thread spawned and still holds.
fn live_processes() -> Vec<LineLog> {
    LIVE.with(|live| live.borrow().clone())
}

/// The report for every process this test thread spawned and still holds,
/// each once, with the registry database of this thread: what a chain test
/// panics with when one of its waits fails.
pub fn live_report() -> String {
    frozen_live().render()
}

/// Every process this test thread holds, frozen once, with more logs in the
/// same copy: [`frozen_live`], then `extra` — a one-shot that ran on
/// another thread, whose held processes are that thread's. The thread's own
/// processes come first, whole; a log already among them (the same
/// instance twice, or the bare stderr of a process listed) is left out by
/// [`freeze`], and two processes that share only a name both stay.
pub fn frozen_live_with(extra: &[(&str, &LineLog)]) -> Frozen {
    let live = live_processes();
    let mut logs: Vec<(&str, &LineLog)> = live
        .iter()
        .map(|log| (log.name.as_deref().unwrap_or("process"), log))
        .collect();
    logs.extend_from_slice(extra);
    freeze(&logs)
}

/// Every process this test thread holds, frozen once: for a test that
/// decides on the copy and prints that same copy.
pub fn frozen_live() -> Frozen {
    frozen_live_with(&[])
}

/// The failure of a wait for a child's exit: the report of every process
/// this test thread holds — the child and the rest of its chain, each once
/// — frozen once, and the panic with it.
pub fn exit_failed(what: &str) -> ! {
    panic!("{what}; {}", live_report())
}

/// For the tests of a report: a log this thread "still holds", as a
/// spawned process's log is held.
pub fn hold(log: &LineLog) {
    LIVE.with(|live| live.borrow_mut().push(log.clone()));
}

/// For the tests of a report: the registry this thread "started", with the
/// database its reports are to read. Another registry replaces the one
/// before, cursor included.
pub fn register_registry(log: &LineLog, db: PathBuf) {
    REGISTRY.with(|slot| {
        *slot.borrow_mut() = Some(Registry {
            log: log.clone(),
            db,
            cursor: None,
        })
    });
}

/// For the tests of a report: this thread started no registry, so its
/// reports read no database and say so (a test that registered one before
/// takes it back with this).
pub fn unregister_registry() {
    REGISTRY.with(|slot| *slot.borrow_mut() = None);
}

/// From here on, every report of this test thread shows what the registry
/// `log` is decided after this moment, and the transactions it names by
/// the first four bytes of their pairing id. Taken once a calibration has
/// shown that this registry's lines are being captured, so the natural
/// attempts are read without the calibration's own lines. The cursor
/// belongs to that registry: line 0 included; another registry that this
/// thread starts has none.
pub fn set_decision_cursor(log: &LineLog, from: usize) {
    REGISTRY.with(|slot| {
        if let Some(registry) = slot
            .borrow_mut()
            .as_mut()
            .filter(|registry| share_a_pipe(&registry.log, log))
        {
            registry.cursor = Some(from);
        }
    });
}

/// The interpreters a snapshot tries, in order: the ones a test holds;
/// else `AK_T03_PYTHON` when set; else the usual names from the PATH.
fn interpreters() -> Vec<Vec<std::ffi::OsString>> {
    if let Some(held) = HELD_INTERPRETERS.with(|slot| slot.borrow().clone()) {
        return held;
    }
    match std::env::var_os("AK_T03_PYTHON") {
        Some(python) => vec![vec![python]],
        None if cfg!(windows) => vec![
            vec!["python".into()],
            vec!["python3".into()],
            vec!["py".into(), "-3".into()],
        ],
        None => vec![vec!["python3".into()], vec!["python".into()]],
    }
}

/// For the tests of a snapshot: an interpreter run with `-I` and `args`,
/// the first of [`interpreters`] that starts — the next is tried only
/// when one does not start, as a snapshot does.
pub fn run_python(args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    let mut last = None;
    for candidate in interpreters() {
        match Command::new(&candidate[0])
            .args(&candidate[1..])
            .arg("-I")
            .args(args)
            .status()
        {
            Ok(status) => return Ok(status),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no interpreter was tried")
    }))
}

/// One read of the registry database: the snapshot script's output, when
/// the read ran, and what could be timed of it.
#[derive(Debug, Clone)]
pub struct TimedSnapshot {
    /// The script's output: one JSON object.
    pub text: String,
    pub started: Instant,
    pub ended: Instant,
    /// What the parent could time of the run.
    pub stages: SnapshotStages,
}

/// What the parent could time of one run of the snapshot script (plan of
/// 2026-11-29, the second supplementary plan). Every moment is on the
/// parent's monotonic clock, and the stages before the script opens the
/// database — the interpreter's start, its imports, its being scheduled —
/// are one stage: what the report calls the marker before opening is read
/// when the parent reads that line. The script's two markers travel on its
/// stderr, only when the parent turned them on for that one child. A marker
/// that did not arrive is `None`: not observed, which is all a report may
/// say of it.
#[derive(Debug, Clone)]
pub struct SnapshotStages {
    /// The call began.
    pub started: Instant,
    /// The interpreter was started; `None` when none could be.
    pub spawned: Option<Instant>,
    /// The script's marker before it opened the database was read.
    pub opening: Option<Instant>,
    /// The script's marker after it closed the database was read.
    pub closed: Option<Instant>,
    /// The script's own measure, from its opening marker to its closing
    /// marker.
    pub open_to_close: Option<std::time::Duration>,
    /// Both pipes were read to their end.
    pub collected: Option<Instant>,
    /// The exit, the output and its being one JSON object were checked.
    pub checked: Option<Instant>,
    /// The deadline passed: when the parent decided so, and how long taking
    /// the interpreter back took (nothing, when it was already over).
    pub given_up: Option<(Instant, std::time::Duration)>,
}

impl SnapshotStages {
    /// The record of a call that begins now.
    pub fn begun() -> SnapshotStages {
        SnapshotStages::nothing_at(Instant::now())
    }

    /// A record begun at `started` in which nothing was observed: for a
    /// test that states a snapshot by hand.
    pub fn nothing_at(started: Instant) -> SnapshotStages {
        SnapshotStages {
            started,
            spawned: None,
            opening: None,
            closed: None,
            open_to_close: None,
            collected: None,
            checked: None,
            given_up: None,
        }
    }

    fn ms(&self, at: Instant) -> u128 {
        at.saturating_duration_since(self.started).as_millis()
    }

    /// The stages as a report prints them: each from the start of the call,
    /// in whole milliseconds; what was not observed says so.
    pub fn describe(&self) -> String {
        let at = |moment: Option<Instant>| {
            moment.map_or("not observed".to_string(), |at| {
                format!("+{} ms", self.ms(at))
            })
        };
        let mut text = format!(
            "stages of the snapshot, each from the start of the call: the interpreter started {}; \
             the script's marker before opening the database was read {}; the marker after \
             closing it was read {}",
            at(self.spawned),
            at(self.opening),
            at(self.closed)
        );
        if let Some(open_to_close) = self.open_to_close {
            // The script's clock moves in steps (on Windows of Python 3.12
            // they are tens of milliseconds): a read shorter than a step
            // reads 0, which is a measure, not a missing one.
            text.push_str(&format!(
                " (the script's own measure from opening to closing: {} ms{})",
                open_to_close.as_millis(),
                if open_to_close.is_zero() {
                    " — shorter than one step of the script's clock"
                } else {
                    ""
                }
            ));
        }
        text.push_str(&format!(
            "; both pipes were read {}; the output was checked {}",
            at(self.collected),
            at(self.checked)
        ));
        if let Some((moment, cleanup)) = self.given_up {
            text.push_str(&format!(
                "; the deadline passed at +{} ms and taking the interpreter back took {cleanup:?}",
                self.ms(moment)
            ));
        }
        text
    }
}

/// Why the registry database could not be read. None of these says "no
/// such row": a report prints the reason, and a lookup that needs the
/// answer treats each as a failure of the lookup.
#[derive(Debug, Clone)]
pub enum SnapshotFailure {
    /// No database was given.
    NoDatabase,
    /// No interpreter could be started; the last start error.
    Interpreter(String),
    /// The deadline passed; the interpreter was killed, how long taking it
    /// back took, and what was timed before.
    TimedOut {
        cleanup: std::time::Duration,
        stages: Box<SnapshotStages>,
    },
    /// The interpreter exited with a status that is not success.
    Exited {
        status: std::process::ExitStatus,
        stderr: String,
        stages: Box<SnapshotStages>,
    },
    /// It exited well, but the output is not what was asked for.
    InvalidOutput(String, Box<SnapshotStages>),
    /// The database could not be read. The text is the snapshot's own
    /// answer — one JSON object with `ok: false` —, or the executor's
    /// sentence for an interpreter it could not be waited for (see
    /// [`COULD_NOT_WAIT`]); a verdict reads it, a report shows a category
    /// and an OS code of it only.
    Unavailable(String, Box<SnapshotStages>),
}

impl SnapshotFailure {
    /// What was timed of the run, when an interpreter was run.
    pub fn stages(&self) -> Option<&SnapshotStages> {
        match self {
            SnapshotFailure::TimedOut { stages, .. }
            | SnapshotFailure::Exited { stages, .. }
            | SnapshotFailure::InvalidOutput(_, stages)
            | SnapshotFailure::Unavailable(_, stages) => Some(stages),
            SnapshotFailure::NoDatabase | SnapshotFailure::Interpreter(_) => None,
        }
    }

    /// The reason as a report prints it, with what was timed of the run.
    pub fn report(&self) -> String {
        let mut text = match self {
            SnapshotFailure::NoDatabase => {
                "not taken: no registry database was registered on this thread".to_string()
            }
            SnapshotFailure::Interpreter(error) => {
                format!("not taken: cannot start the interpreter ({error})")
            }
            SnapshotFailure::TimedOut { cleanup, .. } => format!(
                "not taken: the snapshot did not end within its budget (taking the interpreter back took {cleanup:?})"
            ),
            SnapshotFailure::Exited { status, stderr, .. } => {
                format!("not taken: exit status {status}; stderr: {stderr}")
            }
            SnapshotFailure::InvalidOutput(why, _) => {
                format!("not taken: the snapshot's output is not usable ({why})")
            }
            SnapshotFailure::Unavailable(output, _) => {
                format!(
                    "not taken: the database could not be read: {}",
                    unavailable_shown(output)
                )
            }
        };
        if let Some(stages) = self.stages() {
            text.push_str("; ");
            text.push_str(&stages.describe());
        }
        text
    }
}

/// The executor's own sentence for an interpreter it could not be waited
/// for (see [`registry_snapshot_about_until`]). Behind it, in what the
/// failure holds, is what was kept of the wait's error — its kind and its
/// OS code —, then `; stderr: ` and the interpreter's stderr as [`redact`]
/// showed it; a report shows the sentence, the kind and the code only.
const COULD_NOT_WAIT: &str = "the interpreter could not be waited for: ";

/// The kinds the snapshot names under `error_kind` that a report shows as
/// they are: the script's own two, the `sqlite3` module's exception classes
/// and the errors Python raises for a file it cannot deal with. Anything
/// else there is a value of nobody's (round 26).
const SNAPSHOT_KINDS: &[&str] = &[
    "missing",
    "usage",
    "Warning",
    "Error",
    "InterfaceError",
    "DatabaseError",
    "DataError",
    "OperationalError",
    "IntegrityError",
    "InternalError",
    "ProgrammingError",
    "NotSupportedError",
    "OSError",
    "FileNotFoundError",
    "PermissionError",
    "IsADirectoryError",
    "NotADirectoryError",
    "FileExistsError",
    "UnicodeError",
    "UnicodeDecodeError",
    "UnicodeEncodeError",
    "ValueError",
    "MemoryError",
];

/// What a report shows of why the database could not be read
/// ([`SnapshotFailure::Unavailable`]): the error category — when it is one
/// this knows — and the OS code, and nothing else of the output, whose free
/// words may be anything. The output stays whole inside the failure, for
/// the verdict that reads it (round 26, review 24's cross-section hint).
fn unavailable_shown(output: &str) -> String {
    if let Some(rest) = output.strip_prefix(COULD_NOT_WAIT) {
        // The executor's own sentence: what follows it is shown as an
        // error's kept form is — a kind and an OS code.
        let kept = rest.split_once("; stderr: ").map_or(rest, |(kept, _)| kept);
        return format!("{COULD_NOT_WAIT}{}", error_shown(kept));
    }
    // The snapshot's own answer: one object with `ok` false.
    let Some(members) = json_members(output) else {
        return "<value>".to_string();
    };
    let text_of = |name: &str| {
        members
            .iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, raw)| raw.strip_prefix('"').and_then(|raw| raw.strip_suffix('"')))
            .map(|raw| json_unescape(raw).0)
    };
    let kind = text_of("error_kind").map_or("<value>".to_string(), |kind| {
        if SNAPSHOT_KINDS.contains(&kind.as_str()) {
            kind
        } else {
            "<value>".to_string()
        }
    });
    match text_of("error").and_then(|error| os_code_in(&error)) {
        Some(code) => format!("{kind} (os error {code})"),
        None => kind,
    }
}

/// The first OS code `text` carries, as the executor writes one —
/// `(os error 32)` — or as Python does — `[WinError 32]`, `[Errno 13]`.
fn os_code_in(text: &str) -> Option<String> {
    ["(os error ", "[WinError ", "[Errno "]
        .iter()
        .find_map(|opening| {
            let from = text.find(opening)? + opening.len();
            let end = from + text[from..].bytes().take_while(u8::is_ascii_digit).count();
            (end > from).then(|| text[from..end].to_string())
        })
}

/// A pipe read to its end on a thread of its own: what it gave.
/// The snapshot's reader threads that are running, by the thread that
/// started their snapshot, for a test that checks its own were all joined.
static SNAPSHOT_READERS: std::sync::Mutex<Vec<std::thread::ThreadId>> =
    std::sync::Mutex::new(Vec::new());

/// How many of the snapshot's reader threads started by this thread have
/// not ended.
pub fn snapshot_readers_alive() -> usize {
    let me = std::thread::current().id();
    SNAPSHOT_READERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter(|thread| **thread == me)
        .count()
}

/// Counts a snapshot's reader thread while it runs.
struct Reading(std::thread::ThreadId);

impl Reading {
    fn start() -> Reading {
        let me = std::thread::current().id();
        SNAPSHOT_READERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(me);
        Reading(me)
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        let mut readers = SNAPSHOT_READERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(at) = readers.iter().position(|thread| *thread == self.0) {
            readers.swap_remove(at);
        }
    }
}

fn read_all(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let _reading = Reading::start();
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

/// The environment variable that turns the snapshot script's two stage
/// markers on: set by the parent for that one child only.
const STAGE_ENV: &str = "AK_SNAPSHOT_STAGES";

/// How each of the script's stage markers begins.
const STAGE_MARK: &str = "AK_SNAPSHOT_STAGE=";

/// An interpreter's stderr, read on a thread of its own: what it gave, and
/// when each line of it was read.
#[derive(Default)]
struct ReadErr {
    text: Vec<u8>,
    lines: Vec<(Instant, String)>,
}

fn read_stderr(pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<ReadErr> {
    std::thread::spawn(move || {
        let _reading = Reading::start();
        let mut reader = BufReader::new(pipe);
        let mut read = ReadErr::default();
        let mut raw = Vec::new();
        loop {
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) => break,
                Ok(_) => {
                    let at = Instant::now();
                    read.text.extend_from_slice(&raw);
                    read.lines
                        .push((at, String::from_utf8_lossy(&raw).trim_end().to_string()));
                }
                Err(_) => break,
            }
        }
        read
    })
}

/// The script's stage markers, as read: the first of each is the one.
fn stage_marks(lines: &[(Instant, String)], stages: &mut SnapshotStages) {
    for (at, line) in lines {
        let Some(mark) = line.trim_start().strip_prefix(STAGE_MARK) else {
            continue;
        };
        if mark == "opening" {
            if stages.opening.is_none() {
                stages.opening = Some(*at);
            }
        } else if let Some(nanos) = mark.strip_prefix("closed:") {
            if stages.closed.is_none() {
                if let Ok(nanos) = nanos.trim().parse::<u64>() {
                    stages.closed = Some(*at);
                    stages.open_to_close = Some(std::time::Duration::from_nanos(nanos));
                }
            }
        }
    }
}

/// `scripts/t03_pairing_snapshot.py` on the registry database once, within
/// `deadline`: the global snapshot, and under `about` the transactions
/// whose pairing ids start with given four bytes, each under its alias —
/// one `(alias, prefix)` per pairing a failure is about, all in the one
/// read; the bytes looked up are never printed. The interpreter is
/// `AK_T03_PYTHON` when set; else the usual names are tried from the PATH
/// in turn (`python`, `python3`, `py -3` on Windows; `python3`, `python`
/// elsewhere) and the first that starts is used. The deadline is absolute:
/// it is looked at before anything is started, while the interpreter runs,
/// and once more after an interpreter that is over had both its pipes read
/// in and what it said judged — and from the deadline on nothing of that
/// counts, be it a success or any other way of ending (round 26). When it
/// passes while the interpreter runs, the interpreter is killed and waited
/// for. What could be timed of the run is kept with the outcome, be it a
/// snapshot or the reason there is none.
pub fn registry_snapshot_about_until(
    db: &std::path::Path,
    about: &[(&str, [u8; 4])],
    deadline: Instant,
) -> Result<TimedSnapshot, SnapshotFailure> {
    count_snapshot_run();
    // A test's stand-in script while one is held.
    let script = HELD_SNAPSHOT_SCRIPT
        .with(|slot| slot.borrow().clone())
        .unwrap_or_else(|| {
            workspace_root()
                .join("scripts")
                .join("t03_pairing_snapshot.py")
        });
    let specs: Vec<String> = about
        .iter()
        .map(|(alias, prefix)| {
            let prefix: String = prefix.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("{alias}={prefix}")
        })
        .collect();
    let candidates = interpreters();
    let mut stages = SnapshotStages::begun();
    if clock_now() >= deadline {
        stages.given_up = Some((Instant::now(), std::time::Duration::ZERO));
        return Err(SnapshotFailure::TimedOut {
            cleanup: std::time::Duration::ZERO,
            stages: Box::new(stages),
        });
    }
    let mut failure = SnapshotFailure::Interpreter("no interpreter was tried".to_string());
    for candidate in candidates {
        // Before every start: a start needs budget.
        if clock_now() >= deadline {
            stages.given_up = Some((Instant::now(), std::time::Duration::ZERO));
            return Err(SnapshotFailure::TimedOut {
                cleanup: std::time::Duration::ZERO,
                stages: Box::new(stages),
            });
        }
        let mut command = Command::new(&candidate[0]);
        command
            .args(&candidate[1..])
            .arg("-I")
            .arg(&script)
            .arg(db)
            .env(STAGE_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for spec in &specs {
            command.arg("--about").arg(spec);
        }
        let mut child = match command.spawn() {
            Ok(child) => {
                stages.spawned = Some(Instant::now());
                child
            }
            Err(error) => {
                failure = SnapshotFailure::Interpreter(io_error_kept(&error));
                // And when one fails: a start may have used up the budget.
                if clock_now() >= deadline {
                    stages.given_up = Some((Instant::now(), std::time::Duration::ZERO));
                    return Err(SnapshotFailure::TimedOut {
                        cleanup: std::time::Duration::ZERO,
                        stages: Box::new(stages),
                    });
                }
                continue;
            }
        };
        let stdout = read_all(child.stdout.take());
        let stderr = read_stderr(child.stderr.take().expect("stderr piped"));
        // `None` for the error: the deadline passed.
        let outcome: Result<std::process::ExitStatus, Option<std::io::Error>> = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if clock_now() >= deadline {
                        break Err(None);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => break Err(Some(error)),
            }
        };
        let timed_out = matches!(outcome, Err(None));
        if timed_out {
            let given_up = Instant::now();
            let _ = child.kill();
            let _ = child.wait();
            // The pipes close with the interpreter: the readers end.
            let _ = stdout.join();
            stage_marks(&stderr.join().unwrap_or_default().lines, &mut stages);
            stages.given_up = Some((given_up, given_up.elapsed()));
            return Err(SnapshotFailure::TimedOut {
                cleanup: given_up.elapsed(),
                stages: Box::new(stages),
            });
        }
        // The interpreter is over; a test may hold the parent here before
        // it reads the pipes in.
        before_snapshot_collect();
        let stdout = stdout.join().unwrap_or_default();
        let read = stderr.join().unwrap_or_default();
        stages.collected = Some(Instant::now());
        stage_marks(&read.lines, &mut stages);
        // What the interpreter said of itself is not for the report.
        let stderr = redact(
            &read
                .lines
                .iter()
                .filter(|(_, line)| !line.starts_with(STAGE_MARK))
                .map(|(_, line)| line.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let status = match outcome {
            Ok(status) => status,
            Err(Some(error)) => {
                // The error by its kind and its OS code, never the system's
                // words (round 26).
                return Err(SnapshotFailure::Unavailable(
                    format!(
                        "{COULD_NOT_WAIT}{}; stderr: {stderr}",
                        io_error_kept(&error)
                    ),
                    Box::new(stages),
                ));
            }
            Err(None) => unreachable!("a timeout returned above"),
        };
        // What the interpreter said, judged: both pipes are read in first,
        // then this (round 26, review 24's R2-03).
        enum Judged {
            Taken(String),
            Unavailable(String),
            Invalid(&'static str),
            Exited(std::process::ExitStatus),
        }
        let judged = if !status.success() {
            Judged::Exited(status)
        } else {
            match String::from_utf8(stdout) {
                Err(_) => Judged::Invalid("not UTF-8"),
                Ok(text) => {
                    // Around the object, JSON's whitespace and nothing else:
                    // space, tab, CR, LF (round 26, review 24's R2-04 —
                    // `str::trim` also took a no-break space and more).
                    let text = text.trim_matches([' ', '\t', '\r', '\n']).to_string();
                    // A success is one JSON object, written strictly, with
                    // exactly one `ok` at the top level that is `true`.
                    // `ok:false` is the database being unavailable; anything
                    // else is no output to go by (review 23).
                    let ok = strict_object(&text).map(|members| {
                        members
                            .iter()
                            .filter(|(key, _)| *key == "ok")
                            .map(|(_, value)| *value)
                            .collect::<Vec<&str>>()
                    });
                    match ok.as_deref() {
                        None => Judged::Invalid("not one JSON object, written strictly"),
                        Some([]) => Judged::Invalid("no `ok` at the top level"),
                        Some([value]) if *value == "true" => Judged::Taken(text),
                        Some([value]) if *value == "false" => Judged::Unavailable(text),
                        Some([_]) => Judged::Invalid("`ok` is not a boolean"),
                        Some(_) => Judged::Invalid("`ok` more than once"),
                    }
                }
            }
        };
        stages.checked = Some(Instant::now());
        // The deadline is absolute (round 26, review 24's R2-03): read in
        // and checked after it is still late — whatever the interpreter,
        // which is over, said: a success as much as `ok:false`, output that
        // is not usable or an exit that is not success. The interpreter
        // was reaped already: there is nothing to take back.
        if clock_now() >= deadline {
            stages.given_up = Some((Instant::now(), std::time::Duration::ZERO));
            return Err(SnapshotFailure::TimedOut {
                cleanup: std::time::Duration::ZERO,
                stages: Box::new(stages),
            });
        }
        return match judged {
            Judged::Taken(text) => Ok(TimedSnapshot {
                text,
                started: stages.started,
                ended: stages.checked.unwrap_or_else(Instant::now),
                stages,
            }),
            Judged::Unavailable(text) => Err(SnapshotFailure::Unavailable(text, Box::new(stages))),
            Judged::Invalid(why) => Err(SnapshotFailure::InvalidOutput(
                why.to_string(),
                Box::new(stages),
            )),
            Judged::Exited(status) => Err(SnapshotFailure::Exited {
                status,
                stderr,
                stages: Box::new(stages),
            }),
        };
    }
    Err(failure)
}

/// Moves `*at` past one JSON value; `false` where it cannot.
fn json_skip(text: &str, at: &mut usize) -> bool {
    skip_json_space(text, at);
    let Some(&first) = text.as_bytes().get(*at) else {
        return false;
    };
    // 0: a member or the end may come; 1: a member's value was read; 2: a
    // member must come.
    let mut state = 0;
    let close = match first {
        b'"' => return json_string(text, at).is_some(),
        b'{' => b'}',
        b'[' => b']',
        _ => return is_json_literal(json_literal(text, at)),
    };
    *at += 1;
    loop {
        skip_json_space(text, at);
        match (text.as_bytes().get(*at), state) {
            (Some(b'"'), 0 | 2) if close == b'}' => {
                if json_string(text, at).is_none() {
                    return false;
                }
                skip_json_space(text, at);
                if text.as_bytes().get(*at) != Some(&b':') {
                    return false;
                }
                *at += 1;
                if !json_skip(text, at) {
                    return false;
                }
                state = 1;
            }
            (Some(_), 0 | 2)
                if close == b']'
                    && text.as_bytes()[*at] != close
                    && text.as_bytes()[*at] != b',' =>
            {
                if !json_skip(text, at) {
                    return false;
                }
                state = 1;
            }
            (Some(b','), 1) => {
                *at += 1;
                state = 2;
            }
            (Some(_), 0 | 1) if text.as_bytes()[*at] == close => {
                *at += 1;
                return true;
            }
            _ => return false,
        }
    }
}

/// Where the top-level member `key` of the JSON object `text` is: the
/// offset of its name, of its value, and the offset after its value.
fn json_member_span(text: &str, key: &str) -> Option<(usize, usize, usize)> {
    let mut at = 0;
    skip_json_space(text, &mut at);
    if text.as_bytes().get(at) != Some(&b'{') {
        return None;
    }
    at += 1;
    let mut state = 0;
    loop {
        skip_json_space(text, &mut at);
        match (text.as_bytes().get(at), state) {
            (Some(b'"'), 0 | 2) => {
                let name_at = at;
                let name = json_string(text, &mut at)?;
                skip_json_space(text, &mut at);
                if text.as_bytes().get(at) != Some(&b':') {
                    return None;
                }
                at += 1;
                skip_json_space(text, &mut at);
                let value_at = at;
                if !json_skip(text, &mut at) {
                    return None;
                }
                if name == key {
                    return Some((name_at, value_at, at));
                }
                state = 1;
            }
            (Some(b','), 1) => {
                at += 1;
                state = 2;
            }
            (Some(b'}'), 0 | 1) => return None,
            _ => return None,
        }
    }
}

/// The raw value of the top-level member `key` of the JSON object `text`.
fn json_member<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    json_member_span(text, key).map(|(_, from, to)| &text[from..to])
}

/// `text` without its top-level member `key`.
fn without_member(text: &str, key: &str) -> String {
    match json_member_span(text, key) {
        None => text.to_string(),
        Some((name_at, _, to)) => {
            let (mut before, mut after) = (&text[..name_at], &text[to..]);
            // The comma that went with the member: the one after it, or —
            // when it was the last — the one before it.
            if let Some(rest) = after.strip_prefix(',') {
                after = rest;
            } else {
                before = before.strip_suffix(',').unwrap_or(before);
            }
            format!("{before}{after}")
        }
    }
}

/// The members of one JSON object, by structure: each name and its raw
/// value. `None` when `text` is not one object and nothing else.
pub fn json_members(text: &str) -> Option<Vec<(String, String)>> {
    let mut at = 0;
    skip_json_space(text, &mut at);
    if text.as_bytes().get(at) != Some(&b'{') {
        return None;
    }
    at += 1;
    let mut members = Vec::new();
    let mut state = 0;
    loop {
        skip_json_space(text, &mut at);
        match (text.as_bytes().get(at), state) {
            (Some(b'"'), 0 | 2) => {
                let name = json_string(text, &mut at)?;
                skip_json_space(text, &mut at);
                if text.as_bytes().get(at) != Some(&b':') {
                    return None;
                }
                at += 1;
                skip_json_space(text, &mut at);
                let from = at;
                if !json_skip(text, &mut at) {
                    return None;
                }
                members.push((name.to_string(), text[from..at].to_string()));
                state = 1;
            }
            (Some(b','), 1) => {
                at += 1;
                state = 2;
            }
            (Some(b'}'), 0 | 1) => {
                at += 1;
                break;
            }
            _ => return None,
        }
    }
    skip_json_space(text, &mut at);
    (at == text.len()).then_some(members)
}

/// The elements of one JSON array, each raw. `None` when `text` is not
/// one array and nothing else.
pub fn json_elements(text: &str) -> Option<Vec<String>> {
    let mut at = 0;
    skip_json_space(text, &mut at);
    if text.as_bytes().get(at) != Some(&b'[') {
        return None;
    }
    at += 1;
    let mut elements = Vec::new();
    let mut state = 0;
    loop {
        skip_json_space(text, &mut at);
        match (text.as_bytes().get(at), state) {
            (Some(b']'), 0 | 1) => {
                at += 1;
                break;
            }
            (Some(_), 0 | 2) => {
                let from = at;
                if !json_skip(text, &mut at) {
                    return None;
                }
                elements.push(text[from..at].to_string());
                state = 1;
            }
            (Some(b','), 1) => {
                at += 1;
                state = 2;
            }
            _ => return None,
        }
    }
    skip_json_space(text, &mut at);
    (at == text.len()).then_some(elements)
}

/// A member of one JSON object by structure, raw.
pub fn json_member_text(text: &str, key: &str) -> Option<String> {
    json_members(text)?
        .into_iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

/// What every CLI child of a chain runs with (Q-N3, 2026-11-27): the
/// endpoints' pairing trace on stderr (`AK_PAIR_DIAG` turns it on inside
/// `ak-cli task`; `RUST_LOG` keeps everything else at warnings).
pub const PAIR_DIAG_ENV: &[(&str, &str)] = &[
    ("AK_PAIR_DIAG", "1"),
    ("RUST_LOG", "warn,ak_pair_diag=info"),
];

/// Why a child could not be brought to a known end by [`Proc::stop_child`]:
/// the error's kind and OS code. A report prints these, never the message,
/// which can carry a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopFailure {
    pub kind: std::io::ErrorKind,
    pub code: Option<i32>,
}

impl StopFailure {
    fn of(error: &std::io::Error) -> StopFailure {
        StopFailure {
            kind: error.kind(),
            code: error.raw_os_error(),
        }
    }
}

impl std::fmt::Display for StopFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(f, "{:?} (os error {code})", self.kind),
            None => write!(f, "{:?}", self.kind),
        }
    }
}

/// A resident CLI child with captured stdout/stderr and a WRITABLE stdin
/// (the receive consent prompt reads real terminal input). A watcher
/// thread records its exit status, so a wait can tell "ended with status
/// N" from "closed its pipes" (Q-N3).
pub struct Proc {
    /// Behind a lock: the watcher thread polls it, `kill` ends it.
    pub child: Arc<Mutex<Child>>,
    pub stdout: LineLog,
    #[allow(dead_code)]
    pub stderr: LineLog,
    pub stdin: Option<ChildStdin>,
}

impl Proc {
    pub fn spawn(tag: &str, args: &[String]) -> Proc {
        Proc::spawn_with_env(tag, args, PAIR_DIAG_ENV)
    }

    /// [`Self::spawn`] with extra environment variables for the child.
    pub fn spawn_with_env(tag: &str, args: &[String], env: &[(&str, &str)]) -> Proc {
        Self::spawn_program(cli_exe(), tag, args, env)
    }

    /// [`Self::spawn_with_env`] of `program` instead of the CLI: for a test
    /// of what a start that fails prints, which needs a program that does
    /// not start.
    pub fn spawn_program(
        program: impl AsRef<std::ffi::OsStr>,
        tag: &str,
        args: &[String],
        env: &[(&str, &str)],
    ) -> Proc {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::piped());
        for (key, value) in env {
            command.env(key, value);
        }
        let child = command.spawn().unwrap_or_else(|err| {
            // The tag is shown as any other text is, the error by its kind
            // and its OS code, the arguments by their summary (round 26,
            // review 24's cross-section hint).
            panic!(
                "spawn {} ({}): {}",
                redact(tag),
                argv_summary(args),
                io_error_kept(&err)
            )
        });
        let child = Arc::new(Mutex::new(child));
        let stderr = LineLog::spawn_reader(
            child
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .stderr
                .take()
                .expect("stderr piped"),
        )
        .named(&format!("{tag} (stderr)"));
        let exit: Arc<Mutex<Watched>> = Arc::new(Mutex::new(Watched::Running));
        let stdout = LineLog::spawn_reader(
            child
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .stdout
                .take()
                .expect("stdout piped"),
        )
        .with_stderr(&stderr)
        .named(tag)
        .watched_by(&exit);
        // Registered from its first moment, before any line of it exists.
        LIVE.with(|live| live.borrow_mut().push(stdout.clone()));
        let stdin = child.lock().unwrap_or_else(|p| p.into_inner()).stdin.take();
        let watched = Arc::clone(&child);
        let tag = tag.to_string();
        std::thread::spawn(move || loop {
            let status = {
                let mut child = watched.lock().unwrap_or_else(|p| p.into_inner());
                child.try_wait()
            };
            match status {
                Ok(Some(status)) => {
                    *exit.lock().unwrap_or_else(|p| p.into_inner()) = Watched::Exited(status);
                    break;
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                Err(error) => {
                    eprintln!(
                        "t03: cannot poll the child {}: {}",
                        redact(&tag),
                        io_error_kept(&error)
                    );
                    // The report says the end is unknown, not "still running".
                    *exit.lock().unwrap_or_else(|p| p.into_inner()) =
                        Watched::Unwatched(io_error_kept(&error));
                    break;
                }
            }
        });
        Proc {
            child,
            stdout,
            stderr,
            stdin,
        }
    }

    /// The exit status once the watcher saw it.
    pub fn exit_status(&self) -> Option<std::process::ExitStatus> {
        self.stdout.exit()
    }

    /// Wait for a line of one stream of this process; the report, when
    /// the wait gives up, is this process's (both pipes, one exit status)
    /// and `others`'. See [`LineLog::wait_for_stream`].
    pub fn wait_for_line(
        &self,
        stream: Stream,
        needle: &str,
        timeout: std::time::Duration,
        others: &[(&str, &LineLog)],
    ) -> String {
        self.stdout.wait_for_stream(stream, needle, timeout, others)
    }

    /// This process's stdout and stderr as one timeline.
    pub fn report(&self) -> String {
        let mut text = format!("{}:", self.stdout.name.as_deref().unwrap_or("process"));
        for line in self.stdout.report().split('\n') {
            text.push('\n');
            text.push_str(line);
        }
        text
    }

    /// Answer the consent prompt. The prompt itself is a `print!` without
    /// a newline (so it never forms a readable line) and the CLI DISCARDS
    /// input older than the question — so feed a fresh `y` every 100 ms
    /// from the moment the (newline-terminated) offer line appeared until
    /// the receiver moves on; a `y` that lands after the question started
    /// is genuinely fresh and accepts.
    pub fn consent_yes(&mut self, done_needles: &[&str], budget: std::time::Duration) {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if let Some(stdin) = self.stdin.as_mut() {
                if writeln!(stdin, "y").and_then(|_| stdin.flush()).is_err() {
                    break; // the child is gone
                }
            }
            let log = self.stdout.snapshot().join("\n");
            if done_needles.iter().any(|needle| log.contains(needle)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Wait until the child exited, and it exited successfully. Its last
    /// lines are read in first: they can still be in the pipes when the
    /// exit is first seen, and the caller reads the log right after this.
    /// A failure — a non-zero exit, or no exit in time — is one freeze of
    /// every process this test thread holds, this one and the rest of its
    /// chain, each once (review 22: it used to settle first and then
    /// freeze this process alone).
    pub fn wait_exit_ok(&mut self, timeout: std::time::Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.exit_status() {
                if status.success() {
                    settle(&[&self.stdout]);
                    return;
                }
                exit_failed(&format!("cli child exited with {status}"));
            }
            if Instant::now() >= deadline {
                exit_failed(&format!("cli child did not exit within {timeout:?}"));
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    pub fn kill(&mut self) {
        self.stdin.take();
        let mut child = self.child.lock().unwrap_or_else(|p| p.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }

    /// [`Self::stop_child`] on this process.
    pub fn stop(&self) -> Result<(), StopFailure> {
        Self::stop_child(&self.child)
    }

    /// Bring a child to a known end from whoever holds its handle, any
    /// time, under the child's own lock: one that already exited is left
    /// as it ended — the status a report shows is the one it came to by
    /// itself — and one still running is killed and reaped. A kill that
    /// fails is read again, for the child may have exited meanwhile; what
    /// is still an error comes back as its class, for the caller to report
    /// it and go on with the next child. Calling it again changes nothing.
    pub fn stop_child(child: &Arc<Mutex<Child>>) -> Result<(), StopFailure> {
        let mut child = child.lock().unwrap_or_else(|p| p.into_inner());
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(error) => return Err(StopFailure::of(&error)),
        }
        if let Err(error) = child.kill() {
            return match child.try_wait() {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err(StopFailure::of(&error)),
                Err(later) => Err(StopFailure::of(&later)),
            };
        }
        child
            .wait()
            .map(|_| ())
            .map_err(|error| StopFailure::of(&error))
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        LIVE.with(|live| {
            live.borrow_mut()
                .retain(|log| !Arc::ptr_eq(&log.state, &self.stdout.state))
        });
        self.kill();
    }
}

/// The real v2 registry as a subprocess (`ak-cli registry-server`), same
/// shape as the invite-pairing itests.
pub struct RegistryProc {
    /// Owning the process keeps the registry alive (killed on drop).
    #[allow(dead_code)]
    pub proc: Proc,
    pub addr: SocketAddr,
    pub fp_hex: String,
    /// The database this registry writes. A lookup from another thread
    /// takes it explicitly: the thread-local one is its own thread's.
    pub db: PathBuf,
}

impl RegistryProc {
    pub fn spawn(tag: &str, server_dir: &std::path::Path, db: &std::path::Path) -> RegistryProc {
        RegistryProc::spawn_with_log(tag, server_dir, db, "info,ak_signal::server_v2=debug")
    }

    /// [`Self::spawn`] with the registry's `RUST_LOG` given: the tests of
    /// the calibration (plan of 2026-11-28, section F) show that it is red
    /// when the decision lines are not written.
    pub fn spawn_with_log(
        tag: &str,
        server_dir: &std::path::Path,
        db: &std::path::Path,
        rust_log: &str,
    ) -> RegistryProc {
        let args: Vec<String> = [
            "registry-server",
            "--port",
            "0",
            "--db-path",
            &db.to_string_lossy(),
            "--id-dir",
            &server_dir.to_string_lossy(),
        ]
        .iter()
        .map(|text| text.to_string())
        .collect();
        // Q-N3 (2026-11-27): the registry's DEBUG lines say which branch
        // did what (a ghost redeem expiring, a delivery that went
        // nowhere); everything else stays at INFO.
        let proc = Proc::spawn_with_env(tag, &args, &[("RUST_LOG", rust_log)]);
        // This replaces the registry this thread had, cursor included.
        REGISTRY.with(|slot| {
            *slot.borrow_mut() = Some(Registry {
                log: proc.stdout.clone(),
                db: db.to_path_buf(),
                cursor: None,
            })
        });
        let listening = proc.stdout.wait_for(
            "v2 pairing registry on tls ",
            std::time::Duration::from_secs(60),
        );
        let port = announced_registry_port(&listening);
        let line = proc.stdout.wait_for(
            "registry id (pin with --registry-fp): ",
            std::time::Duration::from_secs(60),
        );
        let fp_hex = line
            .rsplit(' ')
            .next()
            .expect("hex id is the last token")
            .to_ascii_lowercase();
        assert_eq!(
            fp_hex.len(),
            64,
            "registry id line: {}",
            redact(line.as_ref())
        );
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        RegistryProc {
            proc,
            addr,
            fp_hex,
            db: db.to_path_buf(),
        }
    }

    /// From here on, every report of this test thread shows what this
    /// registry decided after this moment, and the transactions it names
    /// by the first four bytes of their pairing id (see
    /// [`set_decision_cursor`]).
    pub fn mark_decision_cursor(&self) {
        let taken = self.proc.stdout.lines_of(Stream::Stderr).len();
        set_decision_cursor(&self.proc.stdout, taken);
    }
}

#!/usr/bin/env python3
"""Read-only snapshot of one v2 pairing registry database, printed as JSON.

Q-N3 recurrence (2026-11-27): crates/ak-itests/tests/t03_ipv6_loopback.rs
spawns a real `ak-cli registry-server` per test with its database under a
temp dir. When a task-code chain fails (the joiner got PAIR_UNAVAILABLE and
timed out), the test reports what the three processes said -- but the
registry's INFO log does not name the branch that answered, and a
transaction row's final state alone cannot tell a sweep from an abort from a
late Prepared. This script reads that database ONCE, read-only, while the
registry is still alive, and prints one JSON object holding only counts,
states, ages and "is this column set" flags:

- invite_codes: rows by state, how many are active and not expired, and per
  row the age, the time left until expiry, max_redeems and whether an owner
  endpoint is stored;
- pairing_transactions: rows by state, and per row the state, the age, the
  time left until the deadline, the time since the last update and which of
  the proof / Prepared / Commit / Applied columns are set;
- pairing_relations: the row count.

The two per-row tables are read oldest first and cut at MAX_ROWS rows: what
they print describes the rows shown only, and their `truncated` flag says
whether more were left out. pairing_relations is counted in full.

A looked-up transaction is found over the WHOLE pairing_transactions table,
whatever the cut above: `--about ALIAS=PREFIX` (repeatable) takes the alias
a report uses for one pairing attempt and the first four bytes of its
pairing id as eight hex digits. Under `about` the snapshot then says how
many transactions start with those bytes (0, 1 or more) and prints the row
— state, ages, and which proof / Prepared / Commit / Applied columns are
set — only when exactly one does. The bytes looked up are never printed.

Nothing else leaves the database: no ids, digests, signatures, endpoints or
paths are printed. The database is opened with `mode=ro` and every read runs
inside one deferred transaction, so the picture is consistent and no byte is
changed.

The `file:` URI it is opened with is built here for a plain local path -- on
Windows a drive's absolute path (an ASCII letter, a colon, a separator) or
a path with no colon that does not begin with two separators, elsewhere any
path that does not begin with two slashes -- percent-encoded once with
`urllib.parse` alone. Such a URI is the one the standard library's
`pathname2url` makes of the path, byte for byte, on CPython 3.11 to 3.14:
the rule was read from the source of every final release (the case of the
drive letter, the empty authority of a root, the codec, and the separators
of the oldest line), and what the rule's encoding refuses is refused in the
same words. A path of another shape (a UNC share, an extended `\\\\?\\`
path, one relative to the current directory of its drive, one with a second
colon, ...) is converted by the standard library's `pathname2url`, which is
imported for that path alone -- as is every path on a Python the rules were
not read for (3.15 on), and a plain path the rules of a maintenance release
newer than the last one read could disagree on. `urllib.request` brings in
`http.client` and `ssl` and was most of what the interpreter loaded at
start-up; a plain path no longer loads it.

Usage
-----
    python -I scripts/t03_pairing_snapshot.py <db-path> [--about ALIAS=PREFIX ...]

One JSON object goes to stdout. `ok` is false with an `error_kind` when the
database cannot be read (missing file, locked, schema not created yet); the
exit status is 0 whenever an object was printed, so the caller records the
outcome instead of failing the test over a missing snapshot.

Stage markers
-------------
A parent that times a slow snapshot sets `AK_SNAPSHOT_STAGES` -- set, and
not empty -- for this one process, and the script writes two lines to
stderr, each written out the moment it is written and ending in one `\\n`
on every platform:

    AK_SNAPSHOT_STAGE=opening
    AK_SNAPSHOT_STAGE=closed:<ns>

`opening` comes once the read-only URI is ready and before the database is
opened. `closed:<ns>` comes after the connection is closed, normally or
after an error in the read; `<ns>` is how far a monotonic clock advanced
between the two markers, in nanoseconds: on a clock of coarse steps a read
shorter than a step reads 0. A database that could not be opened gets
`opening` alone. The markers go to the bytes under `sys.stderr`, not to its
text stream, which would end them `\\r\\n` on Windows, and on through the
unbuffered layer under them, which keeps nothing: no marker waits in a
buffer. One that cannot be written is lost -- on a stderr nobody reads,
every one is -- and costs the snapshot nothing else, its exit status
included. Without the variable nothing is written to stderr; errors are
never written there, they go into the object.
"""

from __future__ import annotations

import json
import os
import sqlite3
import sys
import time
from urllib.parse import quote_from_bytes

MAX_ROWS = 64
STAGES_VARIABLE = "AK_SNAPSHOT_STAGES"
STAGE_PREFIX = "AK_SNAPSHOT_STAGE="
TRANSACTION_FLAGS = (
    "owner_proof",
    "redeemer_proof",
    "owner_prepared",
    "redeemer_prepared",
    "committed",
    "owner_applied",
    "redeemer_applied",
    "owner_endpoint",
    "redeemer_endpoint",
)


def _standard_uri(path) -> str:
    """The URI as the standard library's `pathname2url` builds it.

    `urllib.request` brings in `http.client` and `ssl`, so it is imported
    here: for a path whose rule is not this script's to apply -- one of
    another shape, or one the rules that may hold on this Python disagree on
    -- never for a plain path whose rule is known.
    """
    import urllib.request

    return "file:" + urllib.request.pathname2url(path) + "?mode=ro"


def _quote(text: str, encoding: str, errors: str) -> str:
    """`urllib.parse.quote(text, "/", encoding, errors)`: percent-encoded once, `/` kept.

    It is the encoding that refuses a lone surrogate, with the error the
    standard library's `quote` raises, for the same piece of the path.
    """
    return quote_from_bytes(text.encode(encoding, errors), "/")


def _drive_letter(drive: str, as_given: bool) -> str:
    """An ASCII drive letter as the rule writes it.

    Python 3.11 to 3.13 put it in upper case; 3.14 keeps it as the path had
    it (https://docs.python.org/3.14/library/urllib.request.html#urllib.request.pathname2url).
    """
    return drive if as_given else drive.upper()


def _pieces(path: str, encoding: str, errors: str) -> str:
    """Windows, CPython 3.11.0 to 3.11.18, 3.12.0 to 3.12.7 and 3.13.0: the
    path as it came, cut at every `\\`; what is after the drive is quoted
    piece by piece, so a `/` right after the drive is a piece of its own and
    `C:/x` reads `///C://x`."""
    if ":" in path:
        drive, tail = path.split(":", maxsplit=2)
        uri = "///" + _drive_letter(drive, as_given=False) + ":"
        for piece in tail.split("\\"):
            if piece:
                uri += "/" + _quote(piece, encoding, errors)
        return uri
    return _quote("/".join(path.split("\\")), encoding, errors)


def _separators(path: str, encoding: str, errors: str) -> str:
    """Windows, CPython 3.12.8 to 3.13.18: every `\\` a `/` first, then the
    drive in upper case and the rest."""
    plain = path.replace("\\", "/")
    if ":" in plain:
        drive, tail = plain.split(":", maxsplit=2)
        return "///" + _drive_letter(drive, as_given=False) + ":" + _quote(tail, encoding, errors)
    return _quote(plain, encoding, errors)


def _whole(path: str, encoding: str, errors: str) -> str:
    """POSIX, CPython 3.11.0 to 3.13.18: the path quoted whole, a `\\` in it
    an ordinary character."""
    return _quote(path, encoding, errors)


def _root_and_tail(path: str, encoding: str, errors: str) -> str:
    """CPython 3.14.0 to 3.14.10, both platforms: drive, root and tail as
    `os.path.splitroot` cuts them; the drive as given; a root without a
    drive an empty authority."""
    if os.name == "nt":
        plain = path.replace("\\", "/")
        if ":" in plain:  # `X:/tail`
            return "///" + _drive_letter(plain[:1], as_given=True) + ":/" + _quote(plain[3:], encoding, errors)
        if plain[:1] == "/":
            return "///" + _quote(plain[1:], encoding, errors)
        return _quote(plain, encoding, errors)
    if path[:1] == "/":
        return "///" + _quote(path[1:], encoding, errors)
    return _quote(path, encoding, errors)


# What `urllib.request.pathname2url` makes of a plain path, read from the source of every final
# CPython release from 3.11.0 to 3.14.10 (`Lib/nturl2path.py`, which `urllib.request` uses on
# Windows up to 3.13, and `Lib/urllib/request.py`). Per line of releases, newest first: the
# first micro that has the rule, the rule on Windows and the rule on POSIX, each with the codec
# it is quoted with -- "strict" is UTF-8, which refuses a lone surrogate; "filesystem" is
# `sys.getfilesystemencoding()` with `sys.getfilesystemencodeerrors()`. The two columns change
# at different releases: on Windows the codec changes at 3.13.16, on POSIX at 3.12.8 (3.13.0,
# cut from its line before that, quotes strictly: `return quote(pathname)`).
_CUTS = {
    11: ((0, "pieces-strict", "whole-strict"),),
    12: ((8, "separators-strict", "whole-filesystem"), (0, "pieces-strict", "whole-strict")),
    13: ((16, "separators-filesystem", "whole-filesystem"),
         (1, "separators-strict", "whole-filesystem"),
         (0, "pieces-strict", "whole-strict")),
    14: ((0, "root-and-tail-filesystem", "root-and-tail-filesystem"),),
}
_READ_THROUGH = {11: 18, 12: 16, 13: 18, 14: 10}  # the last release of each line whose source was read
# Where the main line of releases changed rule after 3.11. A maintenance release newer than
# `_READ_THROUGH` was not read: it may follow its line's rule or one of these. (3.13.0 is an
# older cut than 3.12.8 on both columns and stands in `_CUTS` alone.)
_MAIN_LINE = (
    ((3, 12, 8), "separators-strict", "whole-filesystem"),
    ((3, 13, 16), "separators-filesystem", "whole-filesystem"),
    ((3, 14, 0), "root-and-tail-filesystem", "root-and-tail-filesystem"),
)
_RULES = {"pieces": _pieces, "separators": _separators, "whole": _whole, "root-and-tail": _root_and_tail}


def _candidate_rules() -> list:
    """The rules a plain path may follow on this interpreter, newest first:
    `(how the path is cut, encoding, errors)`.

    A final release up to the last one read of its line follows one rule. A
    later maintenance release of the same line was not read: it may follow
    its line's rule or one the main line took up later, so each of those is a
    candidate. Nothing for any other Python -- 3.15 on, a pre-release, before
    3.11, another platform: there the standard library converts every path.
    """
    major, minor, micro, level, _serial = sys.version_info
    if level != "final" or major != 3 or minor not in _READ_THROUGH:
        return []
    column = {"nt": 1, "posix": 2}.get(os.name)
    if column is None:
        return []
    rows = _CUTS[minor]
    names = [next(row[column] for row in rows if micro >= row[0])]
    if micro > _READ_THROUGH[minor]:
        read = (major, minor, _READ_THROUGH[minor])
        names += [row[column] for row in _MAIN_LINE if row[0] > read]
    rules = []
    for name in dict.fromkeys(names):  # each once, newest first
        cut, codec = name.rsplit("-", 1)
        if codec == "filesystem":
            encoding, errors = sys.getfilesystemencoding(), sys.getfilesystemencodeerrors()
        else:
            encoding, errors = "utf-8", "strict"
        rules.append((_RULES[cut], encoding, errors))
    return rules


def _plain(path: str) -> bool:
    """Whether `path` is of the plain shape of this platform: on Windows a
    drive's absolute path -- an ASCII letter, a colon, a separator -- with no
    second colon, or a path with no colon that does not begin with two
    separators; elsewhere a path that does not begin with two slashes."""
    if os.name == "nt":
        slash = path.replace("\\", "/")
        drive, tail = slash[:1], slash[2:]
        if drive.isascii() and drive.isalpha() and slash[1:2] == ":" and tail[:1] == "/":
            return ":" not in tail  # a second colon names a stream
        return ":" not in slash and not slash.startswith("//")
    return path[:2] != "//"  # two leading slashes name a host


def _read_only_uri(path) -> str:
    """`file:` URI that opens an existing database without creating it.

    The path is percent-encoded ONCE: a literal `%` becomes `%25` and a space
    `%20`. Encoding the result again would turn those into `%2525` and
    `%2520` and make SQLite look for another file.

    For a plain path the URI is the one the standard library's `pathname2url`
    makes of it, byte for byte -- its refusal too, in the same words -- on
    CPython 3.11 to 3.14, by the rule of the release read from its source:
    the case of a drive letter, the empty authority of a root, the codec and
    the separators. It is built with `urllib.parse` alone. Any other path --
    a UNC share, an extended `\\\\?\\` path, one relative to the current
    directory of its drive, one with a second colon, not a `str` -- and any
    path on a Python whose rule was not read, or a plain path the rules of a
    release newer than the last one read disagree on, is left to the
    standard library's conversion, imported for that path alone.
    """
    if not isinstance(path, str) or not _plain(path):
        return _standard_uri(path)
    rules = _candidate_rules()
    if len(rules) == 1:
        # The rule of a release that was read: what it gives is the standard library's.
        cut, encoding, errors = rules[0]
        return "file:" + cut(path, encoding, errors) + "?mode=ro"
    answers = set()
    for cut, encoding, errors in rules:
        try:
            answers.add(cut(path, encoding, errors))
        except UnicodeEncodeError:
            return _standard_uri(path)  # one candidate refuses: for the standard library to say
    if len(answers) != 1:
        return _standard_uri(path)  # the candidates differ, or there is none
    return "file:" + answers.pop() + "?mode=ro"


def _cut_at_max(rows: list) -> tuple[list, bool]:
    """The first MAX_ROWS rows, and whether the query returned more."""
    return rows[:MAX_ROWS], len(rows) > MAX_ROWS


def _by_state(rows: list) -> dict:
    counts: dict = {}
    for row in rows:
        counts[row[0]] = counts.get(row[0], 0) + 1
    return counts


def _invite_codes(conn: sqlite3.Connection, now_ms: int) -> dict:
    # state, created, expires, max_redeems, owner endpoint present
    rows = conn.execute(
        "SELECT state, created_unix_ms, expires_unix_ms, max_redeems,"
        " owner_endpoint IS NOT NULL"
        " FROM invite_codes ORDER BY created_unix_ms LIMIT ?",
        (MAX_ROWS + 1,),
    ).fetchall()
    rows, truncated = _cut_at_max(rows)
    detail = []
    for state, created, expires, max_redeems, endpoint in rows:
        detail.append(
            {
                "state": state,
                "age_ms": now_ms - created,
                "expires_in_ms": None if expires is None else expires - now_ms,
                "max_redeems": max_redeems,
                "has_owner_endpoint": bool(endpoint),
            }
        )
    active_unexpired = sum(
        1
        for state, _created, expires, _max, _endpoint in rows
        if state == "active" and (expires is None or expires > now_ms)
    )
    return {
        "rows": len(rows),
        "truncated": truncated,
        "by_state": _by_state(rows),
        "active_unexpired": active_unexpired,
        "row_detail": detail,
    }


_TRANSACTION_COLUMNS = (
    "state, created_unix_ms, updated_unix_ms, deadline_unix_ms, code_revision,"
    " owner_proof_mac IS NOT NULL, redeemer_proof_mac IS NOT NULL,"
    " owner_prepared_signature IS NOT NULL, redeemer_prepared_signature IS NOT NULL,"
    " commit_revision IS NOT NULL,"
    " owner_applied_signature IS NOT NULL, redeemer_applied_signature IS NOT NULL,"
    " owner_endpoint IS NOT NULL, redeemer_endpoint IS NOT NULL"
)


def _transaction_row(row, now_ms: int) -> dict:
    item = {
        "state": row[0],
        "age_ms": now_ms - row[1],
        "updated_age_ms": now_ms - row[2],
        "deadline_in_ms": row[3] - now_ms,
        "code_revision": row[4],
    }
    for name, value in zip(TRANSACTION_FLAGS, row[5:]):
        item[name] = bool(value)
    return item


def _pairing_transactions(conn: sqlite3.Connection, now_ms: int) -> dict:
    rows = conn.execute(
        "SELECT " + _TRANSACTION_COLUMNS + " FROM pairing_transactions ORDER BY created_unix_ms LIMIT ?",
        (MAX_ROWS + 1,),
    ).fetchall()
    rows, truncated = _cut_at_max(rows)
    return {
        "rows": len(rows),
        "truncated": truncated,
        "by_state": _by_state(rows),
        "row_detail": [_transaction_row(row, now_ms) for row in rows],
    }


def _about(conn: sqlite3.Connection, now_ms: int, alias: str, prefix: bytes) -> dict:
    # The first four bytes of a pairing id are what the registry's decision
    # lines print; they are never printed here, only the alias is.
    rows = conn.execute(
        "SELECT " + _TRANSACTION_COLUMNS + " FROM pairing_transactions"
        " WHERE substr(pairing_id, 1, 4) = ?",
        (prefix,),
    ).fetchall()
    found = {
        "alias": alias,
        # 0: no such transaction; 1: this row; more: the prefix names no single one.
        "matches": len(rows),
        "row": None,
    }
    if len(rows) == 1:
        found["row"] = _transaction_row(rows[0], now_ms)
    return found


def _read_all(conn: sqlite3.Connection, now_ms: int, about: list = ()) -> dict:
    """Every read inside one deferred transaction (one consistent picture).

    `about` lists `(alias, prefix)` pairs: for each, the whole
    `pairing_transactions` table is searched for pairing ids that start with
    those bytes, and the row is printed under its alias only when exactly
    one matches.
    """
    conn.execute("BEGIN DEFERRED")
    try:
        tables = {
            row[0]
            for row in conn.execute(
                "SELECT name FROM sqlite_master WHERE type = 'table'"
                " AND name IN ('invite_codes', 'pairing_transactions', 'pairing_relations')"
            )
        }
        out = {}
        for name, reader in (
            ("invite_codes", _invite_codes),
            ("pairing_transactions", _pairing_transactions),
        ):
            out[name] = reader(conn, now_ms) if name in tables else {"present": False}
        if "pairing_transactions" in tables:
            # Looked-up transactions are searched over the WHOLE table, not
            # the 64 rows above: the one a failure is about can be older.
            out["about"] = [_about(conn, now_ms, alias, prefix) for alias, prefix in about]
        if "pairing_relations" in tables:
            count = conn.execute("SELECT COUNT(*) FROM pairing_relations").fetchone()[0]
            out["pairing_relations"] = {"rows": count}
        else:
            out["pairing_relations"] = {"present": False}
    finally:
        try:
            conn.execute("COMMIT")
        except sqlite3.Error:
            pass  # a failed read rolled the transaction back; the connection is closed next
    return out


def _stage(line: str) -> None:
    """One stage marker on stderr: one ASCII line, written out at once.

    The parent that asked for markers reads them while the snapshot runs,
    so a marker must not wait anywhere on its way out. It goes to the
    bytes under `sys.stderr` -- the text stream ends a line with the
    platform's own sequence (`\\r\\n` on Windows) -- and from there to the
    UNBUFFERED layer, the one the text stream's buffer writes to, which
    keeps nothing of what it is given. Written to that buffer instead, a
    marker stayed in it when the write underneath failed (a pipe whose
    reader is gone): the interpreter flushes stderr once more on its way
    out, that flush failed on the same bytes, and the exit status of the
    snapshot turned from 0 into 120. One that cannot be written is lost; it
    must not cost the snapshot its object or its exit status.
    """
    try:
        buffer = sys.stderr.buffer
        pipe = getattr(buffer, "raw", buffer)  # under an unbuffered stderr the buffer is that layer itself
        pipe.write((line + "\n").encode("ascii"))
    except Exception:
        pass  # a diagnostic that could not be delivered: the snapshot goes on


def read_snapshot(path: str, now_ms: int | None = None, about: list = ()) -> dict:
    """The JSON-able snapshot of the database at `path` (see the module doc).

    `now_ms` is the wall-clock millisecond the ages are measured against;
    it defaults to the current time and is recorded in the result so a
    caller can line the ages up with its own timeline. `about` lists
    `(alias, prefix)` pairs (see `_read_all`).

    Under `STAGES_VARIABLE` (see the module doc) two stage markers are
    written to stderr: `opening` between the URI and `sqlite3.connect`,
    `closed:<ns>` after the connection is closed.
    """
    if now_ms is None:
        now_ms = int(time.time() * 1000)
    out: dict = {"ok": False, "now_unix_ms": now_ms}
    if not os.path.isfile(path):
        out["error_kind"] = "missing"
        return out
    stages = bool(os.environ.get(STAGES_VARIABLE))  # set and not empty: the parent times the stages
    try:
        uri = _read_only_uri(path)
        opened_at = None
        if stages:
            _stage(STAGE_PREFIX + "opening")
            opened_at = time.monotonic_ns()
        conn = sqlite3.connect(uri, uri=True, timeout=2.0, isolation_level=None)
        try:
            conn.execute("PRAGMA query_only = ON")
            out["journal_mode"] = str(conn.execute("PRAGMA journal_mode").fetchone()[0])
            out.update(_read_all(conn, now_ms, about))
        finally:
            conn.close()
            if opened_at is not None:
                _stage(STAGE_PREFIX + "closed:" + str(time.monotonic_ns() - opened_at))
        out["ok"] = True
    except Exception as error:  # the caller records the kind; nothing else is known here
        out["error_kind"] = type(error).__name__
        out["error"] = str(error).replace(path, "<db>")[:200]
    return out


def _parse_about(argv: list) -> tuple:
    """Split the arguments into the database path and the `(alias, prefix)` pairs.

    A pair is written `--about ALIAS=PREFIX`, the prefix being the first
    four bytes of a pairing id as eight hex digits.
    """
    about = []
    rest = list(argv)
    while "--about" in rest:
        at = rest.index("--about")
        spec = rest[at + 1] if at + 1 < len(rest) else ""
        del rest[at : at + 2]
        alias, separator, prefix = spec.partition("=")
        prefix = prefix.lower()
        if not separator or not alias or len(prefix) != 8 or any(c not in "0123456789abcdef" for c in prefix):
            raise ValueError("usage")
        about.append((alias, bytes.fromhex(prefix)))
    if len(rest) != 1:
        raise ValueError("usage")
    return rest[0], about


def main(argv: list) -> int:
    try:
        path, about = _parse_about(argv[1:])
    except ValueError as error:
        print(json.dumps({"ok": False, "error_kind": str(error)}, sort_keys=True))
        return 0
    print(json.dumps(read_snapshot(path, about=about), sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))

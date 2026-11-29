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
Windows a drive's absolute path or one without a drive, elsewhere any path
that does not begin with two slashes -- percent-encoded once with
`urllib.parse` alone. On Windows the drive letter is the one the standard
library of the running Python writes: in upper case before 3.14, as given
from 3.14 on. A path of another shape (a UNC share, an extended
`\\\\?\\` path, ...) is converted by the standard library's `pathname2url`,
which is imported for that path alone. `urllib.request` brings in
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
    here: for the one path that needs it, never for a plain one.
    """
    import urllib.request

    return "file:" + urllib.request.pathname2url(path) + "?mode=ro"


def _drive_letter(drive: str) -> str:
    """A drive letter as `pathname2url` of THIS interpreter writes it.

    Python 3.11 to 3.13 put it in upper case; 3.14 keeps it as the path had
    it (https://docs.python.org/3.14/library/urllib.request.html#urllib.request.pathname2url).
    """
    return drive if sys.version_info >= (3, 14) else drive.upper()


def _read_only_uri(path: str) -> str:
    """`file:` URI that opens an existing database without creating it.

    The path is percent-encoded ONCE: a literal `%` becomes `%25` and a space
    `%20`. Encoding the result again would turn those into `%2525` and
    `%2520` and make SQLite look for another file.

    A plain local path is encoded here with `urllib.parse` alone, to the URI
    the standard library makes of it. On Windows that is a drive's absolute
    path (`C:\\dir\\db`, either separator, the drive letter as the running
    Python's `pathname2url` writes it: in upper case before 3.14, as given
    from 3.14 on) or a path without a drive. Anywhere else it is every path
    that does not begin with two slashes. A path of another shape -- a UNC
    share, an extended `\\\\?\\` path, one relative to the current directory
    of its drive (`C:dir`), one with a second colon, not a `str` -- is left
    to the standard library's conversion, imported for it alone.
    """
    if not isinstance(path, str):
        return _standard_uri(path)
    if os.name == "nt":
        plain = path.replace("\\", "/")
        drive, tail = plain[:1], plain[2:]
        if drive.isascii() and drive.isalpha() and plain[1:2] == ":" and tail[:1] == "/":
            if ":" in tail:
                return _standard_uri(path)  # a second colon names a stream: left to the standard library
            return "file:///" + _drive_letter(drive) + ":" + quote_from_bytes(tail.encode("utf-8"), "/") + "?mode=ro"
        if ":" in plain or plain.startswith("//"):
            return _standard_uri(path)
        encoding, errors = "utf-8", "strict"  # what `urllib.parse.quote` encodes a `str` with
    else:
        if path[:2] == "//":
            return _standard_uri(path)  # two leading slashes name a host
        plain = path
        encoding, errors = sys.getfilesystemencoding(), sys.getfilesystemencodeerrors()
    return "file:" + quote_from_bytes(plain.encode(encoding, errors), "/") + "?mode=ro"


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

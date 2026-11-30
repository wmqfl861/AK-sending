"""Tests for the T03 pairing-database snapshot script (a test diagnostic, not product code)."""
from __future__ import annotations
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile
import unittest
import unittest.mock
import urllib.request
from urllib.parse import quote

script = Path(__file__).resolve().parents[1] / "t03_pairing_snapshot.py"
spec = importlib.util.spec_from_file_location("t03_pairing_snapshot", script)
assert spec is not None and spec.loader is not None
snapshot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(snapshot)

NOW = 1_800_000_000_000


def standard_uri(path) -> str:
    """The standard library's own conversion of a path: the reference for the script's.

    The script built every URI this way (`urllib.request.pathname2url`) before it
    encoded a plain path itself. This test module imports `urllib.request` for the
    comparison; the script must not, for a plain path.
    """
    return "file:" + urllib.request.pathname2url(path) + "?mode=ro"


def outcome(function, path):
    """What `function(path)` returns, or the exception it raises: `(type, message)`.

    Some paths are refused by a conversion: `OSError` for a Windows path with a
    second colon, `UnicodeEncodeError` for a lone surrogate. A refusal is part of
    the behaviour that is compared.
    """
    try:
        return function(path)
    except Exception as error:
        return (type(error), str(error))

def refused_at(position, character="\\udcff"):
    """The refusal of a strict UTF-8 encoding, as `outcome` gives it: a lone surrogate in a `str`."""
    return (UnicodeEncodeError, "'utf-8' codec can't encode character '" + character
            + "' in position " + str(position) + ": surrogates not allowed")


class _NamedOs:
    """The `os` module as a Python of another platform shows it: the same module under another `name`."""

    def __init__(self, real, name):
        self._real, self.name = real, name

    def __getattr__(self, attribute):
        return getattr(self._real, attribute)


def _rules_cover_this_interpreter():
    """Whether the rules were read for the interpreter running the tests: a final release of
    CPython 3.11 to 3.14. On another Python the script hands every path to the standard library,
    which then loads `urllib.request`."""
    version = sys.version_info
    return version.releaselevel == "final" and version.major == 3 and 11 <= version.minor <= 14
# Only the columns the snapshot reads; constraints are irrelevant here.
DDL = """
CREATE TABLE invite_codes (
  lookup_digest BLOB(32) PRIMARY KEY, code_id BLOB(16) UNIQUE NOT NULL,
  owner_device_id BLOB(32) NOT NULL, created_unix_ms INTEGER NOT NULL,
  expires_unix_ms INTEGER NULL,
  state TEXT NOT NULL CHECK (state IN ('active','revoked','expired')),
  revision INTEGER NOT NULL, create_request_id BLOB(16) NOT NULL,
  owner_endpoint BLOB NULL, max_redeems INTEGER NOT NULL DEFAULT 0);
CREATE TABLE pairing_transactions (
  pairing_id BLOB(16) PRIMARY KEY, state TEXT NOT NULL,
  created_unix_ms INTEGER NOT NULL, updated_unix_ms INTEGER NOT NULL,
  deadline_unix_ms INTEGER NOT NULL, code_revision INTEGER NOT NULL,
  owner_proof_mac BLOB(32), redeemer_proof_mac BLOB(32),
  owner_prepared_signature BLOB(64), redeemer_prepared_signature BLOB(64),
  commit_revision INTEGER, owner_applied_signature BLOB(64),
  redeemer_applied_signature BLOB(64), owner_endpoint BLOB, redeemer_endpoint BLOB);
CREATE TABLE pairing_relations (pairing_id BLOB(16) PRIMARY KEY);
"""

CODE_DETAIL_KEYS = {"state", "age_ms", "expires_in_ms", "max_redeems", "has_owner_endpoint"}
TRANSACTION_DETAIL_KEYS = {
    "state", "age_ms", "updated_age_ms", "deadline_in_ms", "code_revision",
    "owner_proof", "redeemer_proof", "owner_prepared", "redeemer_prepared",
    "committed", "owner_applied", "redeemer_applied", "owner_endpoint", "redeemer_endpoint",
}


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.db = Path(self._tmp.name) / "registry.db"

    def tearDown(self):
        self._tmp.cleanup()

    def _create(self, expires_unix_ms=NOW + 595_000, with_rows=True):
        conn = sqlite3.connect(str(self.db))
        conn.executescript(DDL)
        if with_rows:
            conn.execute(
                "INSERT INTO invite_codes VALUES (?,?,?,?,?,?,?,?,?,?)",
                (b"\x01" * 32, b"\x02" * 16, b"\x03" * 32, NOW - 5_000, expires_unix_ms,
                 "active", 3, b"\x04" * 16, b"endpoint", 1),
            )
            # Swept or aborted before the joiner's half arrived: owner proof only.
            conn.execute(
                "INSERT INTO pairing_transactions (pairing_id, state, created_unix_ms,"
                " updated_unix_ms, deadline_unix_ms, code_revision, owner_proof_mac)"
                " VALUES (?,?,?,?,?,?,?)",
                (b"\x05" * 16, "aborted", NOW - 4_000, NOW - 3_000, NOW + 6_000, 3, b"\x06" * 32),
            )
            # Both halves and the commit present; Applied not yet.
            conn.execute(
                "INSERT INTO pairing_transactions (pairing_id, state, created_unix_ms,"
                " updated_unix_ms, deadline_unix_ms, code_revision, owner_proof_mac,"
                " redeemer_proof_mac, owner_prepared_signature, redeemer_prepared_signature,"
                " commit_revision, owner_endpoint, redeemer_endpoint)"
                " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
                (b"\x07" * 16, "committed", NOW - 4_000, NOW - 2_500, NOW + 6_000, 3,
                 b"\x08" * 32, b"\x09" * 32, b"\x0a" * 64, b"\x0b" * 64, 7, b"owner", b"redeemer"),
            )
            conn.execute("INSERT INTO pairing_relations VALUES (?)", (b"\x0c" * 16,))
        conn.commit()
        conn.close()

    @staticmethod
    def _detail(out, table, state):
        return next(row for row in out[table]["row_detail"] if row["state"] == state)

    def test_missing_file_is_reported_and_never_created(self):
        out = snapshot.read_snapshot(str(self.db), NOW)
        self.assertFalse(out["ok"])
        self.assertEqual(out["error_kind"], "missing")
        self.assertFalse(self.db.exists(), "mode=ro must not create the database")

    def test_tables_absent_before_the_registry_creates_them(self):
        sqlite3.connect(str(self.db)).close()  # an empty database file
        out = snapshot.read_snapshot(str(self.db), NOW)
        self.assertTrue(out["ok"])
        for table in ("invite_codes", "pairing_transactions", "pairing_relations"):
            self.assertEqual(out[table], {"present": False}, table)

    def test_states_ages_and_flags_are_read(self):
        self._create()
        out = snapshot.read_snapshot(str(self.db), NOW)
        self.assertTrue(out["ok"])
        self.assertEqual(out["now_unix_ms"], NOW)
        codes = out["invite_codes"]
        self.assertEqual((codes["rows"], codes["by_state"], codes["active_unexpired"]), (1, {"active": 1}, 1))
        self.assertEqual(codes["row_detail"], [{
            "state": "active", "age_ms": 5_000, "expires_in_ms": 595_000,
            "max_redeems": 1, "has_owner_endpoint": True,
        }])
        transactions = out["pairing_transactions"]
        self.assertEqual(transactions["rows"], 2)
        self.assertEqual(transactions["by_state"], {"aborted": 1, "committed": 1})
        aborted = self._detail(out, "pairing_transactions", "aborted")
        self.assertEqual((aborted["age_ms"], aborted["updated_age_ms"], aborted["deadline_in_ms"]), (4_000, 3_000, 6_000))
        self.assertEqual(aborted["code_revision"], 3)
        self.assertTrue(aborted["owner_proof"])
        for key in ("redeemer_proof", "owner_prepared", "redeemer_prepared", "committed", "owner_applied"):
            self.assertFalse(aborted[key], key)
        committed = self._detail(out, "pairing_transactions", "committed")
        for key in ("owner_proof", "redeemer_proof", "owner_prepared", "redeemer_prepared",
                    "committed", "owner_endpoint", "redeemer_endpoint"):
            self.assertTrue(committed[key], key)
        self.assertFalse(committed["owner_applied"])
        self.assertEqual(committed["updated_age_ms"], 2_500)
        self.assertEqual(out["pairing_relations"], {"rows": 1})

    def test_an_expired_code_is_not_counted_as_live(self):
        self._create(expires_unix_ms=NOW - 1)
        out = snapshot.read_snapshot(str(self.db), NOW)
        codes = out["invite_codes"]
        self.assertEqual(codes["by_state"], {"active": 1})  # the sweeper has not rewritten it yet
        self.assertEqual(codes["active_unexpired"], 0)
        self.assertEqual(codes["row_detail"][0]["expires_in_ms"], -1)

    def test_output_carries_no_row_material(self):
        self._create()
        out = snapshot.read_snapshot(str(self.db), NOW)
        text = json.dumps(out, sort_keys=True)
        self.assertNotRegex(text, r"[0-9a-f]{16,}")
        self.assertNotIn("AKI1-", text)
        self.assertNotIn(self._tmp.name, text)
        self.assertTrue(set(out["invite_codes"]["row_detail"][0]) <= CODE_DETAIL_KEYS)
        for row in out["pairing_transactions"]["row_detail"]:
            self.assertTrue(set(row) <= TRANSACTION_DETAIL_KEYS)
        self.assertEqual(set(out) <= {"ok", "now_unix_ms", "journal_mode", "invite_codes",
                                      "pairing_transactions", "pairing_relations", "about"}, True)

    def test_a_transaction_is_looked_up_by_its_first_four_bytes_under_an_alias(self):
        self._create()
        # Two transactions created in the same millisecond (the fixture's).
        lookup = [("attempt-1", bytes.fromhex("05050505")), ("attempt-2", bytes.fromhex("07070707"))]
        out = snapshot.read_snapshot(str(self.db), NOW, about=lookup)
        about = {item["alias"]: item for item in out["about"]}
        self.assertEqual(about["attempt-1"]["matches"], 1)
        row = about["attempt-1"]["row"]
        self.assertEqual(row["state"], "aborted")
        self.assertTrue(row["owner_proof"])
        for key in ("redeemer_proof", "owner_prepared", "redeemer_prepared", "committed", "owner_applied"):
            self.assertFalse(row[key], key)
        self.assertEqual(about["attempt-2"]["matches"], 1)
        self.assertEqual(about["attempt-2"]["row"]["state"], "committed")
        self.assertTrue(about["attempt-2"]["row"]["committed"])
        self.assertFalse(about["attempt-2"]["row"]["owner_applied"])
        # No transaction starts with these bytes.
        self.assertEqual(about.get("attempt-3"), None)
        missing = snapshot.read_snapshot(str(self.db), NOW, about=[("attempt-3", bytes.fromhex("ffffffff"))])
        self.assertEqual(missing["about"], [{"alias": "attempt-3", "matches": 0, "row": None}])
        # Only the alias is printed, never the bytes looked up.
        text = json.dumps(out, sort_keys=True)
        self.assertNotIn("attempt", text.replace('"attempt-1"', "").replace('"attempt-2"', ""))
        self.assertNotRegex(text, r"05050505|07070707")

    def test_a_prefix_shared_by_two_transactions_names_neither(self):
        self._create()
        conn = sqlite3.connect(str(self.db))
        for tail in (b"\x01" * 12, b"\x02" * 12):
            conn.execute(
                "INSERT INTO pairing_transactions (pairing_id, state, created_unix_ms,"
                " updated_unix_ms, deadline_unix_ms, code_revision) VALUES (?,?,?,?,?,?)",
                (bytes.fromhex("0b0b0b0b") + tail, "pending", NOW - 1_000, NOW - 900, NOW + 5_000, 1),
            )
        conn.commit()
        conn.close()
        out = snapshot.read_snapshot(str(self.db), NOW, about=[("attempt", bytes.fromhex("0b0b0b0b"))])
        self.assertEqual(out["about"], [{"alias": "attempt", "matches": 2, "row": None}])

    def test_a_transaction_beyond_the_detail_rows_is_still_looked_up(self):
        self._create()
        conn = sqlite3.connect(str(self.db))
        # 70 rows newer than the fixture's: the 64-row detail cuts the newest.
        for index in range(70):
            created = NOW - 500 + index
            conn.execute(
                "INSERT INTO pairing_transactions (pairing_id, state, created_unix_ms,"
                " updated_unix_ms, deadline_unix_ms, code_revision) VALUES (?,?,?,?,?,?)",
                (bytes([0xC0, index >> 8, index & 255, 0xEE]) + b"\x0e" * 12, "ready", created, created, NOW + 6_000, 1),
            )
        conn.commit()
        conn.close()
        out = snapshot.read_snapshot(str(self.db), NOW, about=[("newest", bytes([0xC0, 0x00, 69, 0xEE]))])
        self.assertTrue(out["pairing_transactions"]["truncated"])
        self.assertEqual(out["pairing_transactions"]["rows"], 64)
        shown = [row for row in out["pairing_transactions"]["row_detail"] if row["state"] == "ready"]
        self.assertEqual(len(shown), 64 - 2)  # the fixture's two rows are the oldest
        self.assertEqual(out["about"][0]["matches"], 1)
        self.assertEqual(out["about"][0]["row"]["state"], "ready")
        self.assertEqual(out["about"][0]["row"]["age_ms"], 500 - 69)

    def test_a_lookup_changes_nothing_and_needs_a_readable_database(self):
        self._create()
        before = hashlib.sha256(self.db.read_bytes()).hexdigest()
        snapshot.read_snapshot(str(self.db), NOW, about=[("attempt", bytes.fromhex("05050505"))])
        self.assertEqual(hashlib.sha256(self.db.read_bytes()).hexdigest(), before)
        missing = Path(self._tmp.name) / "nowhere" / "registry.db"
        out = snapshot.read_snapshot(str(missing), NOW, about=[("attempt", bytes.fromhex("05050505"))])
        self.assertFalse(out["ok"])
        self.assertEqual(out["error_kind"], "missing")
        self.assertNotIn("about", out)

    def test_the_command_line_takes_lookups_as_alias_equals_prefix(self):
        self._create()
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            code = snapshot.main([
                "t03_pairing_snapshot.py", str(self.db),
                "--about", "attempt-1=05050505", "--about", "attempt-2=07070707",
            ])
        self.assertEqual(code, 0)
        out = json.loads(stdout.getvalue())
        self.assertEqual([item["alias"] for item in out["about"]], ["attempt-1", "attempt-2"])
        self.assertEqual([item["matches"] for item in out["about"]], [1, 1])
        for bad in (["--about"], ["--about", "05050505"], ["--about", "a=xyz"], ["--about", "a=0505"], ["extra"]):
            with self.subTest(bad=bad):
                stdout = io.StringIO()
                with contextlib.redirect_stdout(stdout):
                    code = snapshot.main(["t03_pairing_snapshot.py", str(self.db), *bad])
                self.assertEqual(code, 0)
                self.assertEqual(json.loads(stdout.getvalue()), {"ok": False, "error_kind": "usage"})

    def test_the_read_changes_nothing_and_leaves_no_lock(self):
        self._create()
        before = hashlib.sha256(self.db.read_bytes()).hexdigest()
        self.assertTrue(snapshot.read_snapshot(str(self.db), NOW)["ok"])
        self.assertEqual(hashlib.sha256(self.db.read_bytes()).hexdigest(), before)
        conn = sqlite3.connect(str(self.db))
        conn.execute("INSERT INTO pairing_relations VALUES (?)", (b"\x0d" * 16,))
        conn.commit()
        conn.close()  # a second ordinary connection still writes: no lock was left behind

    def test_cli_prints_one_json_object(self):
        self._create()
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            code = snapshot.main(["t03_pairing_snapshot.py", str(self.db)])
        self.assertEqual(code, 0)
        self.assertTrue(json.loads(stdout.getvalue())["ok"])
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            self.assertEqual(snapshot.main(["t03_pairing_snapshot.py"]), 0)
        self.assertEqual(json.loads(stdout.getvalue()), {"ok": False, "error_kind": "usage"})

    def test_the_uri_is_encoded_exactly_once(self):
        # One encoding turns a literal `%` into `%25` and a space into `%20`;
        # a second would turn those into `%2525` and `%2520`.
        uri = snapshot._read_only_uri("/tmp/a b/100%#x/registry.db")
        self.assertIn("a%20b/100%25%23x/registry.db", uri)
        self.assertNotIn("%2520", uri)
        self.assertNotIn("%2525", uri)
        self.assertTrue(uri.startswith("file:"))
        self.assertTrue(uri.endswith("?mode=ro"))

    def test_tables_are_cut_at_max_rows_and_say_so(self):
        limit = snapshot.MAX_ROWS
        self._create()
        conn = sqlite3.connect(str(self.db))
        for index in range(limit + 3):
            # Later than the two rows of `_create`, so they are cut first.
            created = NOW - 1_000 + index
            conn.execute(
                "INSERT INTO pairing_transactions (pairing_id, state, created_unix_ms,"
                " updated_unix_ms, deadline_unix_ms, code_revision)"
                " VALUES (?,?,?,?,?,?)",
                (bytes([0x40 + index // 256, index % 256]) + b"\x0e" * 14, "ready",
                 created, created, NOW + 6_000, 1),
            )
        conn.commit()
        conn.close()
        out = snapshot.read_snapshot(str(self.db), NOW)
        transactions = out["pairing_transactions"]
        self.assertTrue(transactions["truncated"])
        self.assertEqual(transactions["rows"], limit)
        self.assertEqual(len(transactions["row_detail"]), limit)
        # The oldest rows are kept; the counts describe the rows shown only.
        self.assertEqual(sorted(row["state"] for row in transactions["row_detail"])[:2],
                         ["aborted", "committed"])
        self.assertEqual(transactions["by_state"], {"aborted": 1, "committed": 1, "ready": limit - 2})
        self.assertFalse(out["invite_codes"]["truncated"])
        self.assertEqual(out["invite_codes"]["rows"], 1)
        self.assertEqual(out["pairing_relations"], {"rows": 1})  # counted in full, never cut

        # A table under the limit is not marked.
        fresh = Path(self._tmp.name) / "fresh"
        fresh.mkdir()
        self.db = fresh / "registry.db"
        self._create()
        out = snapshot.read_snapshot(str(self.db), NOW)
        for table in ("invite_codes", "pairing_transactions"):
            self.assertFalse(out[table]["truncated"], table)

    def test_paths_with_spaces_percent_hash_and_non_ascii_are_read(self):
        for name in ("temp dir", "100% done", "hash#dir", "缓存", "a%20b"):
            with self.subTest(name=name):
                base = Path(self._tmp.name) / name
                base.mkdir()
                self.db = base / "registry.db"
                self._create()
                out = snapshot.read_snapshot(str(self.db), NOW)
                self.assertTrue(out["ok"], out)
                self.assertEqual(out["invite_codes"]["active_unexpired"], 1)
                self.assertEqual(out["pairing_transactions"]["rows"], 2)

    def _insert(self, *rows):
        """Add `(pairing_id, state, age_ms)` transactions, created that long before NOW."""
        conn = sqlite3.connect(str(self.db))
        for pairing_id, state, age_ms in rows:
            conn.execute(
                "INSERT INTO pairing_transactions (pairing_id, state, created_unix_ms,"
                " updated_unix_ms, deadline_unix_ms, code_revision) VALUES (?,?,?,?,?,?)",
                (pairing_id, state, NOW - age_ms, NOW - age_ms, NOW + 6_000, 1),
            )
        conn.commit()
        conn.close()

    def _main(self, *argv):
        """`main`'s exit status and what it printed for the database of the test."""
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            code = snapshot.main(["t03_pairing_snapshot.py", str(self.db), *argv])
        return code, stdout.getvalue()

    def test_the_only_row_with_a_prefix_is_a_candidate_not_proof_of_the_target(self):
        """`matches == 1` names the only transaction in the database whose
        pairing id starts with the bytes looked up: a prefix candidate, not
        necessarily the transaction the lookup is about. The target's full id
        is not stored here, and the output carries no id, so the script cannot
        tell the two apart; a caller confirms the row with its own decision
        line, role and flow."""
        self._create(with_rows=False)
        # Another transaction, created 1,234 ms ago. The target shares its first four bytes only.
        self._insert((bytes.fromhex("a1b2c3d4") + b"\x77" * 12, "aborted", 1_234))
        target = bytes.fromhex("a1b2c3d4") + b"\x33" * 12
        conn = sqlite3.connect(str(self.db))
        stored = conn.execute(
            "SELECT COUNT(*) FROM pairing_transactions WHERE pairing_id = ?", (target,)
        ).fetchone()[0]
        conn.close()
        self.assertEqual(stored, 0)
        out = snapshot.read_snapshot(str(self.db), NOW, about=[("attempt", bytes.fromhex("a1b2c3d4"))])
        self.assertTrue(out["ok"])
        # Not `matches: 0`: what is printed under the alias is the other transaction, by its state and age.
        self.assertEqual(out["about"], [{"alias": "attempt", "matches": 1, "row": {
            "state": "aborted", "age_ms": 1_234, "updated_age_ms": 1_234, "deadline_in_ms": 6_000,
            "code_revision": 1, **{name: False for name in snapshot.TRANSACTION_FLAGS},
        }}])

    def test_no_transaction_with_the_prefix_is_matches_zero_and_a_json_null_row(self):
        self._create()
        code, text = self._main("--about", "nobody=ffffffff")
        self.assertEqual(code, 0)
        out = json.loads(text)
        self.assertTrue(out["ok"])
        # Looked up, and nothing starts with these bytes: neither the unique nor the ambiguous outcome.
        self.assertEqual(out["about"], [{"alias": "nobody", "matches": 0, "row": None}])
        # `row` is a key holding JSON null: not a string, not an empty object, not left out.
        self.assertIn('{"alias": "nobody", "matches": 0, "row": null}', text)
        self.assertNotIn('"null"', text)

    def test_an_ambiguous_prefix_reports_how_many_rows_share_it_and_prints_none(self):
        self._create()
        self._insert(  # three more transactions, told apart by their state and age
            (bytes.fromhex("1e1e1e1e") + b"\x21" * 12, "pending", 3_000),
            (bytes.fromhex("1e1e1e1e") + b"\x22" * 12, "ready", 2_000),
            (bytes.fromhex("1e1e1e1e") + b"\x23" * 12, "applied", 1_000),
        )
        code, text = self._main("--about", "attempt=1e1e1e1e")
        self.assertEqual(code, 0)
        # Ambiguous: how many share the bytes is said, and no row is printed, neither the oldest nor the newest.
        self.assertEqual(json.loads(text)["about"], [{"alias": "attempt", "matches": 3, "row": None}])
        self.assertIn('{"alias": "attempt", "matches": 3, "row": null}', text)

    def test_an_ambiguous_prefix_beyond_the_detail_rows_is_still_ambiguous(self):
        limit = snapshot.MAX_ROWS
        self._create()
        # `limit + 6` rows newer than the fixture's two: the detail shows the first `limit - 2`
        # of them, after the fixture's, and leaves out the last six.
        first_cut = limit - 2
        both_cut = bytes([0xD1, 0, 0, 0xEE])  # shared by two rows the detail leaves out
        one_cut = bytes([0xD2, 0, 0, 0xEE])  # shared by a row shown and a row left out
        straddling = bytes([0xD3, 0, 0, 0xEE])  # shared by three rows shown and two left out
        prefixes = [bytes([0xD0, 0, index, 0xEE]) for index in range(limit + 6)]  # each its own, unless shared below
        for index, prefix in {
            first_cut: both_cut, limit + 5: both_cut,
            0: one_cut, first_cut + 1: one_cut,
            first_cut - 3: straddling, first_cut - 2: straddling, first_cut - 1: straddling,
            first_cut + 2: straddling, first_cut + 3: straddling,
        }.items():
            prefixes[index] = prefix
        self._insert(*[
            (prefixes[index] + bytes([index]) + b"\x0e" * 11, "ready", 500 - index)
            for index in range(limit + 6)
        ])
        out = snapshot.read_snapshot(str(self.db), NOW, about=[
            ("both-cut", both_cut), ("one-cut", one_cut), ("straddling", straddling), ("absent", b"\xff\xff\xff\xff"),
        ])
        transactions = out["pairing_transactions"]
        self.assertTrue(transactions["truncated"])
        self.assertEqual(transactions["rows"], limit)
        # Which of them the detail shows: the first `first_cut`, known by their age.
        ages = {500 - index for index in range(limit + 6)}
        self.assertEqual({row["age_ms"] for row in transactions["row_detail"]} & ages,
                         {500 - index for index in range(first_cut)})
        # The lookup covers the whole table: a row the detail leaves out still makes the prefix ambiguous.
        self.assertEqual(out["about"], [
            {"alias": "both-cut", "matches": 2, "row": None},
            {"alias": "one-cut", "matches": 2, "row": None},
            {"alias": "straddling", "matches": 5, "row": None},
            {"alias": "absent", "matches": 0, "row": None},
        ])

    def test_a_lookup_where_the_transaction_table_is_missing_is_not_a_zero_row(self):
        self._create()
        code, text = self._main("--about", "attempt=ffffffff")
        # Where the table exists, the alias is answered: looked up, none found.
        self.assertEqual(json.loads(text)["about"], [{"alias": "attempt", "matches": 0, "row": None}])
        empty = Path(self._tmp.name) / "empty.db"
        sqlite3.connect(str(empty)).close()  # the file is there; the registry has not created its tables
        partial = Path(self._tmp.name) / "partial.db"
        conn = sqlite3.connect(str(partial))
        conn.executescript(DDL)
        conn.execute("DROP TABLE pairing_transactions")
        conn.commit()
        conn.close()
        garbage = Path(self._tmp.name) / "garbage.db"
        garbage.write_bytes(b"not a database " * 64)
        for name, db, read in (("no tables", empty, True), ("no transaction table", partial, True),
                               ("not a database", garbage, False)):
            self.db = db
            with self.subTest(database=name):
                code, text = self._main("--about", "attempt=ffffffff")
                self.assertEqual(code, 0)
                out = json.loads(text)
                # No alias is answered, so nothing here reads as `matches: 0`.
                self.assertNotIn("about", out)
                self.assertNotIn("matches", text)
                if read:
                    # `ok` stays true; the table itself says it is not there: the lookup could not run.
                    self.assertTrue(out["ok"])
                    self.assertEqual(out["pairing_transactions"], {"present": False})
                else:
                    self.assertFalse(out["ok"])
                    self.assertTrue(out["error_kind"])

    def test_about_is_empty_without_about_and_holds_only_the_aliases_asked_for(self):
        self._create()
        code, text = self._main()
        self.assertEqual(code, 0)
        # Nothing was asked for: `about` is there and empty, so no reader finds an alias in it.
        self.assertEqual(json.loads(text)["about"], [])
        self.assertIn('"about": []', text)
        # The aliases asked for are answered in the order given, and no other is.
        code, text = self._main("--about", "first=07070707", "--about", "second=ffffffff")
        out = json.loads(text)
        self.assertEqual([item["alias"] for item in out["about"]], ["first", "second"])
        self.assertEqual((out["about"][0]["matches"], out["about"][0]["row"]["state"]), (1, "committed"))
        # `second` was looked up and none was found; `third` is missing from `about`: not the same thing.
        self.assertEqual(out["about"][1], {"alias": "second", "matches": 0, "row": None})
        self.assertNotIn("third", text)

    def test_a_prefix_must_be_exactly_eight_hex_digits(self):
        self._create()
        self._insert((bytes.fromhex("abcdef01") + b"\x77" * 12, "pending", 2_000))
        # Upper and lower case are both taken, and find the same transaction.
        code, text = self._main("--about", "upper=ABCDEF01", "--about", "lower=abcdef01", "--about", "mixed=AbCdEf01")
        self.assertEqual([item["matches"] for item in json.loads(text)["about"]], [1, 1, 1])
        self.assertEqual(snapshot._parse_about(["db", "--about", "Attempt=ABCDEF01"]),
                         ("db", [("Attempt", b"\xab\xcd\xef\x01")]))
        # Six, seven, nine or ten digits; a character that is not hexadecimal; full-width digits;
        # whitespace that `bytes.fromhex` skips, also when it pads to eight characters. The whole
        # call is a usage error, also when another lookup of the same call is valid: no `about`,
        # no snapshot, and still the exit status 0.
        for bad in ("a=abcdef", "a=abcdef0", "a=abcdef012", "a=abcdef0123",
                    "a=abcdef0g", "a=abcdeZ01",
                    "a=abcd ef12", "a=abcd\tef12", "a= abcdef ", "a=０５０５０５０５"):
            with self.subTest(bad=bad):
                code, text = self._main("--about", "ok=abcdef01", "--about", bad)
                self.assertEqual(code, 0)
                self.assertEqual(text, '{"error_kind": "usage", "ok": false}\n')

    def test_zero_unique_and_ambiguous_aliases_are_answered_in_one_read_transaction(self):
        self._create()
        self._insert((bytes.fromhex("05050505") + b"\x21" * 12, "pending", 1_000))  # now two share `many`
        statements = []
        connect = snapshot.sqlite3.connect

        def traced(*args, **kwargs):
            conn = connect(*args, **kwargs)
            conn.set_trace_callback(statements.append)
            return conn

        with unittest.mock.patch.object(snapshot.sqlite3, "connect", traced):
            code, text = self._main("--about", "none=ffffffff", "--about", "one=07070707", "--about", "many=05050505")
        self.assertEqual(code, 0)
        self.assertEqual(text.count("\n"), 1)  # one JSON object, on one line
        out = json.loads(text)
        self.assertTrue(out["ok"])
        none, one, many = out["about"]
        self.assertEqual(none, {"alias": "none", "matches": 0, "row": None})
        self.assertEqual((one["alias"], one["matches"], one["row"]["state"]), ("one", 1, "committed"))
        self.assertEqual(set(one["row"]), TRANSACTION_DETAIL_KEYS)
        self.assertEqual(many, {"alias": "many", "matches": 2, "row": None})
        # One deferred transaction: every read, the detail and the three lookups alike, lies
        # between its BEGIN and its COMMIT. A traced statement has its parameters filled in
        # or left as `?`, by the Python version, so a lookup is told by the part before the value.
        self.assertEqual(statements.count("BEGIN DEFERRED"), 1)
        self.assertEqual(statements.count("COMMIT"), 1)
        begin, end = statements.index("BEGIN DEFERRED"), statements.index("COMMIT")
        lookups = [at for at, statement in enumerate(statements) if "substr(pairing_id, 1, 4) = " in statement]
        self.assertEqual(len(lookups), 3)
        self.assertTrue(all(begin < at < end for at, statement in enumerate(statements)
                            if statement.startswith("SELECT")))

    # ---- the path: what is imported to encode it, and what becomes of each shape ----

    @staticmethod
    def _new_interpreter(*arguments, cwd=None):
        """Exit status, stdout and stderr of a NEW `-I` interpreter (this test's own) given `arguments`."""
        done = subprocess.run([sys.executable, "-I", *arguments], cwd=cwd, stdin=subprocess.DEVNULL, capture_output=True)
        return done.returncode, done.stdout, done.stderr

    def _assert_the_fixture(self, out):
        """`out` is a whole snapshot of the fixture's database: one live code, two transactions, one relation."""
        self.assertEqual(out["invite_codes"]["active_unexpired"], 1)
        self.assertEqual(out["pairing_transactions"]["by_state"], {"aborted": 1, "committed": 1})
        self.assertEqual(out["pairing_relations"], {"rows": 1})

    def _assert_a_normal_snapshot(self, code, stdout):
        """Exit status 0, and stdout one JSON object: the fixture's database, read whole."""
        self.assertEqual(code, 0)
        out = json.loads(stdout)
        self.assertTrue(out["ok"], out)
        self._assert_the_fixture(out)

    @staticmethod
    def _drive_spellings(path):
        """The database's path as it is and -- on Windows, where a drive is the same drive
        in either case -- once more with its drive letter in lower case."""
        if os.name == "nt" and path.drive[1:] == ":" and path.drive[0].isupper():
            return [path, Path(path.drive.lower() + str(path)[len(path.drive):])]
        return [path]

    @unittest.skipUnless(_rules_cover_this_interpreter(), "no rule was read for this Python: every path is the standard library's here, which loads urllib.request")
    def test_a_full_snapshot_in_a_new_interpreter_imports_no_urllib_request(self):
        """A full snapshot of a real temporary database at a plain path, run by a NEW `-I`
        interpreter, imports no `urllib.request`. With `http.client` and `ssl` behind it,
        that import was most of what the interpreter loaded before its first read.
        `-X importtime` has the interpreter list on stderr every module it imports;
        the LIST is checked, never a duration: no number of milliseconds holds across
        machines. Red while the script imports `urllib.request` for a plain path.
        The database is given under both spellings of its drive letter, upper and lower
        case: each is a plain path, and each snapshot is of this database."""
        self._create()
        for db in self._drive_spellings(self.db):
            with self.subTest(drive=db.drive):
                code, stdout, stderr = self._new_interpreter("-X", "importtime", str(script), str(db))
                self._assert_a_normal_snapshot(code, stdout)
                # One line per import, `import time:  self [us] |  cumulative [us] |  name`, a nested name indented.
                names = [name.decode("ascii", "replace").strip()
                         for name in re.findall(rb"^import time:\s+\d+\s+\|\s+\d+\s+\|\s*(\S[^\r\n]*)", stderr, re.M)]
                self.assertIn("sqlite3", names, stderr)  # this run's own list
                self.assertNotIn("urllib.request", names, "urllib.request was imported for a plain path")

    # Run in a child: the script as `__main__` (what `python -I script db` does), its stdout
    # kept aside, then what the interpreter holds in `sys.modules` once it has run.
    MODULES_PROBE = (
        "import contextlib, io, json, runpy, sys\n"
        "loaded = 'urllib.request' in sys.modules  # before the script ran: the probe itself must not have\n"
        "script, *arguments = sys.argv[1:]\n"
        "captured = io.StringIO()\n"
        "sys.argv = [script, *arguments]\n"
        "code = None\n"
        "with contextlib.redirect_stdout(captured):\n"
        "    try:\n"
        "        runpy.run_path(script, run_name='__main__')\n"
        "    except SystemExit as done:\n"
        "        code = done.code\n"
        "sys.stdout.write(captured.getvalue())\n"
        "print('MODULES_PROBE', json.dumps({'code': code, 'loaded_before': loaded,\n"
        "      'loaded_after': 'urllib.request' in sys.modules}))\n"
    )

    @unittest.skipUnless(_rules_cover_this_interpreter(), "no rule was read for this Python: every path is the standard library's here, which loads urllib.request")
    def test_after_a_full_snapshot_in_a_new_interpreter_urllib_request_is_in_no_sys_modules(self):
        """The same full snapshot in a NEW `-I` interpreter, read from the interpreter
        itself: `urllib.request` is not in its `sys.modules` once the script has run.
        A second witness to the import list, for the plain path of a real database.
        Red while the script imports `urllib.request` for a plain path.
        The database is given under both spellings of its drive letter, upper and lower case."""
        self._create()
        for db in self._drive_spellings(self.db):
            with self.subTest(drive=db.drive):
                code, stdout, stderr = self._new_interpreter("-c", self.MODULES_PROBE, str(script), str(db))
                self.assertEqual(stderr, b"")
                lines = stdout.decode("utf-8").splitlines()
                self.assertEqual(len(lines), 2, stdout)  # the snapshot, then the probe's own line
                self._assert_a_normal_snapshot(code, lines[0].encode("utf-8"))
                self.assertTrue(lines[1].startswith("MODULES_PROBE "), lines[1])
                report = json.loads(lines[1][len("MODULES_PROBE "):])
                self.assertEqual(report["code"], 0)
                self.assertFalse(report["loaded_before"], "the probe itself loaded urllib.request: it would prove nothing")
                self.assertFalse(report["loaded_after"], "urllib.request was in sys.modules after a snapshot of a plain path")

    # Paths of the plain shape (the Windows ones are ordinary relative names elsewhere): what the
    # script encodes itself, without `urllib.request`. `C:\\x` and `C:\/x` are a drive's absolute
    # path with an empty first piece. The three before them hold a lone surrogate, which a rule
    # either refuses or encodes by its codec.
    PLAIN_PATHS = [
        r"C:\dir\registry.db", "C:/dir/registry.db", r"c:\DIR\Registry.DB", "C:\\", "C:/", "C:\\dir\\",
        r"D:\a b\100%\x#y?\z\db.sqlite", r"C:\temp dir\100% done\hash#dir\缓存\a%20b\q?.db",
        "C:/é ü ☃.db", "C:/\U0001F600.db", "C:/x~y", "C:/x@y", "C:/x+y=z&w", "C:/x[y]", "C:/\udcffx",
        r"dir\registry.db", "dir/registry.db", r".\x.db", r"..\x.db", r"\dir\x.db", r"\dir\a b.db", "/dir/x.db",
        "x.db", "/", "", "/tmp/x.db", "/tmp/a b/100%/a%20b/#x/q?.db", "/tmp/a b/100%#x/缓存/registry.db",
        "a b/100%#x.db", "x?y.db", "~/.x", "../a b/c?.db",
        "\udcffx", "a\ud800 b.db", r"C:\\x", r"C:\/x",
    ]

    @staticmethod
    def _drive_by_the_rule_of_this_interpreter(letter):
        """A drive letter as `pathname2url` of THIS interpreter writes it: Python 3.11 to
        3.13 put it in upper case, 3.14 keeps it as it was given."""
        return letter.upper() if sys.version_info < (3, 14) else letter

    def test_a_plain_path_is_encoded_once_by_urllib_parse_alone(self):
        """A plain local path -- on Windows a drive's absolute path, or a path with no colon that
        does not begin with two separators, elsewhere every path that does not begin with two
        slashes -- is encoded here, ONCE, with `urllib.parse` alone, to the URI the standard
        library of the running Python makes of it, byte for byte; what its encoding refuses, the
        script refuses in the same words. For each path of PLAIN_PATHS that is so with
        `urllib.request` kept out: its import is made to fail for the duration. A literal `%` is
        `%25`, so a name holding `%20` is `%2520`: encoded twice, a space would be `%2520` and
        the file would not be found. Red while a root without a drive, the case of a drive
        letter or a lone surrogate is written one fixed way on a Python whose standard library
        writes it another."""
        self.assertEqual(snapshot._read_only_uri("a b/100%/a%20b/#x/q?.db"), "file:a%20b/100%25/a%2520b/%23x/q%3F.db?mode=ro")
        self.assertEqual(snapshot._read_only_uri("缓存/x~y@z.db"), "file:%E7%BC%93%E5%AD%98/x~y%40z.db?mode=ro")
        self.assertEqual(snapshot._read_only_uri(""), "file:?mode=ro")
        if os.name == "nt":
            # `///` before the drive and the drive letter as this interpreter's `pathname2url`
            # writes it: alike under every rule of the path.
            self.assertEqual(snapshot._read_only_uri(r"c:\DIR\a b\100%\a%20b\#x\q?.db"),
                             "file:///" + self._drive_by_the_rule_of_this_interpreter("c")
                             + ":/DIR/a%20b/100%25/a%2520b/%23x/q%3F.db?mode=ro")
        for path in self.PLAIN_PATHS:
            with self.subTest(path=ascii(path)):
                expected = outcome(standard_uri, path)
                with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):  # its import fails
                    self.assertEqual(outcome(snapshot._read_only_uri, path), expected)

    # Paths of another shape (they are plain names elsewhere than Windows): left to the
    # standard library's conversion. The last four are not a `str` at all.
    OTHER_SHAPES = [
        r"\\server\share\dir\x.db", r"\\server\share", r"\\server\share\a b\100%.db", "//host/share/x.db", r"\/host/x.db",
        r"\\?\C:\dir\x.db", r"\\?\C:\a b\x.db", r"\\?\UNC\server\share\x.db", r"\\.\C:\x.db", r"\\?\C:x.db", r"\\?\x.db",
        "C:foo", "C:", r"C:foo\bar", "c:foo", "1:/foo", r"1:\foo", ":/foo", r":\foo", "é:/foo", r"é:\foo",
        "foo:bar", "foo:bar:baz", "a:b", "a::b", "C:/a:b", r"C:\a:b", r"C::", r"C:\dir\file.db:stream", r"\\server\share:80\x.db",
        r"\\server\share\x.db:ads", "//", r"\\", "\\\\", "///x", "C:/[::1]/x",
        None, 123, b"C:\\x.db", Path("x.db"),
    ]

    # Pythons the script is told it runs, to show that a path of another shape is handed over
    # whoever answers for it: an old release, the newest read, one past them and a pre-release.
    OTHER_PYTHONS = ((3, 11, 18, "final", 0), (3, 14, 10, "final", 0), (3, 13, 19, "final", 0),
                     (3, 15, 2, "final", 0), (3, 14, 0, "candidate", 1))

    def test_a_path_of_another_shape_is_converted_as_the_standard_library_converts_it(self):
        """A path of another shape -- a UNC share, an extended `\\\\?\\` path, one relative
        to the current directory of its drive, one with a second colon, a name that is not a
        `str` -- is not encoded here: the standard library's `pathname2url` converts it as it
        always did, URI for URI and refusal for refusal. (Elsewhere than Windows most of these
        are plain relative names, and are encoded here like any other.) Such a path is handed
        over exactly as it was given and once -- whatever Python the script is told it runs, on
        either platform -- and `urllib.request` is imported for it alone: with its import made
        to fail, nothing else converts it. A path that two leading separators make a host name
        goes the same way."""
        real = snapshot._standard_uri
        handed = []

        def recording(path):
            handed.append(path)
            return real(path)

        # Of another shape on this platform: every path of OTHER_SHAPES on Windows, where they were
        # made to be; elsewhere only a host name (two leading slashes) and what is not a `str` -- the
        # rest are plain relative names there, which the first loop compares as such.
        shapes = self.OTHER_SHAPES if os.name == "nt" else [
            path for path in self.OTHER_SHAPES if not isinstance(path, str) or path[:2] == "//"]
        asked = list(shapes)  # every path the standard library is to be asked for, in order
        with unittest.mock.patch.object(snapshot, "_standard_uri", recording):
            for path in self.OTHER_SHAPES:
                with self.subTest(rule="this interpreter's own", path=ascii(path)):
                    self.assertEqual(outcome(snapshot._read_only_uri, path), outcome(standard_uri, path))
            # What is of another shape depends on the platform: a share, a drive-relative path and a
            # second colon are Windows shapes; on POSIX they are plain relative names. A host name
            # (two leading slashes) and a non-`str` are of another shape on both.
            hosts_of = {"nt": (r"\\server\share\dir\x.db", "C:foo", r"C:\a:b", "//host/share/x.db", None),
                        "posix": ("//host/share/x.db", None)}
            for release in self.OTHER_PYTHONS:
                for platform, hosts in hosts_of.items():
                    for path in hosts:
                        with self.subTest(python=release, platform=platform, path=ascii(path)):
                            outcome(lambda p: self._as(("", release, platform, ("utf-8", "surrogatepass")),
                                                       snapshot._read_only_uri, p), path)
                            asked.append(path)
        self.assertEqual(len(handed), len(asked))
        for got, wanted in zip(handed, asked):
            self.assertIs(got, wanted)  # the very object, as it was given
        # Imported for that path alone: with its import made to fail, nothing else converts it.
        with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):
            with self.assertRaises(ImportError):
                snapshot._read_only_uri("//host/share/x.db")

    def test_the_same_database_is_read_through_a_relative_path_with_either_separator(self):
        """The same temporary database is read, whole, through a relative path -- plain,
        with a `.` and with a `..` in it -- and, on Windows where `/` separates as well
        as `\\`, with either separator. Each URI is the standard library's."""
        self._create()
        (Path(self._tmp.name) / "sub").mkdir()
        forms = ["registry.db", os.path.join(".", "registry.db"), os.path.join("sub", "..", "registry.db")]
        if os.altsep:
            forms += [form.replace(os.sep, os.altsep) for form in list(forms)]
        former = os.getcwd()
        os.chdir(self._tmp.name)
        try:
            for form in forms:
                with self.subTest(path=form):
                    out = snapshot.read_snapshot(form, NOW)
                    self.assertTrue(out["ok"], out)
                    self._assert_the_fixture(out)
                    self.assertEqual(snapshot._read_only_uri(form), standard_uri(form))
        finally:
            os.chdir(former)

    def test_a_name_with_a_percent_sequence_is_encoded_once_and_opens_its_own_file(self):
        """A name may hold what an encoded name looks like: `%20`, a literal percent
        sign, `#`, and a `?` where a name may hold one. Each is encoded ONCE, so that
        SQLite decodes it back to that name, and the database opened is the one under
        that name -- told by its own number of relations, not the fixture's one -- and
        not one under the name the bytes would decode to if they were left as they
        are, or encoded twice. The URI is the one the call that opened the database was
        given."""
        quoted = {
            "100% done": "100%25%20done", "a%20b": "a%2520b", "a%2520b": "a%252520b", "end%": "end%25", "%%": "%25%25",
            "hash#dir": "hash%23dir", "#": "%23", "缓存": "%E7%BC%93%E5%AD%98", "é ü ☃": "%C3%A9%20%C3%BC%20%E2%98%83",
            "\U0001F600": "%F0%9F%98%80", "a+b=c&d": "a%2Bb%3Dc%26d",
        }
        if os.name != "nt":
            quoted.update({"q?.db": "q%3F.db", "*?": "%2A%3F"})  # a POSIX name may hold `?` and `*`
        for index, (name, encoded) in enumerate(quoted.items()):
            with self.subTest(name=name):
                base = Path(self._tmp.name) / f"case{index}"
                (base / name).mkdir(parents=True)
                self.db = base / name / "registry.db"
                self._create()
                conn = sqlite3.connect(str(self.db))
                conn.executemany("INSERT INTO pairing_relations VALUES (?)",  # this database's own mark
                                 [(bytes([0xD0, index, more]) + b"\x00" * 13,) for more in range(index)])
                conn.commit()
                conn.close()
                connect = unittest.mock.Mock(wraps=snapshot.sqlite3.connect)
                with unittest.mock.patch.object(snapshot.sqlite3, "connect", connect):
                    out = snapshot.read_snapshot(str(self.db), NOW)
                self.assertTrue(out["ok"], out)
                self.assertEqual(out["pairing_relations"], {"rows": index + 1}, "another database was opened")
                uri = connect.call_args.args[0]
                self.assertEqual(uri, standard_uri(str(self.db)))
                self.assertTrue(uri.endswith(encoded + "/registry.db?mode=ro"), uri)

    @unittest.skipUnless(os.name == "nt", "a drive-relative path and an extended-length path are Windows shapes")
    def test_a_drive_relative_or_extended_length_path_opens_the_same_database(self):
        """Two other shapes of the temporary database's own path on Windows -- relative
        to the current directory of its drive (`C:registry.db`), and the extended-length
        form (`\\\\?\\C:\\...`) -- are not encoded here, and still open that same
        database, whole, through the standard library's conversion."""
        self._create()
        drive, _rest = os.path.splitdrive(str(self.db))
        if len(drive) != 2 or drive[1] != ":":
            self.skipTest("the temporary directory is not on a drive")
        shapes = (("drive-relative", drive + self.db.name), ("extended-length", "\\\\?\\" + str(self.db)))
        former = os.getcwd()
        os.chdir(self._tmp.name)
        try:
            for shape, path in shapes:
                with self.subTest(shape=shape):
                    out = snapshot.read_snapshot(path, NOW)
                    self.assertTrue(out["ok"], out)
                    self._assert_the_fixture(out)
                    self.assertEqual(outcome(snapshot._read_only_uri, path), outcome(standard_uri, path))
        finally:
            os.chdir(former)

    # The rules `urllib.request.pathname2url` has had for a plain path, read from the source of
    # every final CPython release from 3.11.0 to 3.14.10 (`Lib/nturl2path.py`, which
    # `urllib.request` uses on Windows up to 3.13, and `Lib/urllib/request.py`): a release that
    # has the rule, the platform, and the codec a Python of that release and platform quotes
    # with ("strict" is UTF-8, which refuses a lone surrogate). Every rule is driven on whatever
    # interpreter runs the tests: the script is told the release, the platform and the codec,
    # and what it answers is compared with values written here from those sources -- never with
    # what this interpreter's own standard library says.
    WINDOWS_RULES = (
        ("CPython 3.11.0 to 3.11.18, 3.12.0 to 3.12.7, 3.13.0: each piece after the drive on its own; strict",
         (3, 11, 18, "final", 0), "nt", ("utf-8", "strict")),
        ("CPython 3.12.8 to 3.12.16, 3.13.1 to 3.13.15: every separator a slash first; strict",
         (3, 12, 16, "final", 0), "nt", ("utf-8", "strict")),
        ("CPython 3.13.16 to 3.13.18: every separator a slash first; the file system's codec",
         (3, 13, 18, "final", 0), "nt", ("utf-8", "surrogatepass")),
        ("CPython 3.14.0 to 3.14.10: drive, root and tail, the drive as given, a root without a drive an empty"
         " authority; the file system's codec",
         (3, 14, 10, "final", 0), "nt", ("utf-8", "surrogatepass")),
    )
    POSIX_RULES = (
        ("CPython 3.11.0 to 3.12.7: the path quoted whole; strict",
         (3, 12, 7, "final", 0), "posix", ("utf-8", "strict")),
        ("CPython 3.12.8 to 3.13.15: the path quoted whole; the file system's codec",
         (3, 13, 15, "final", 0), "posix", ("utf-8", "surrogateescape")),
        ("CPython 3.14.0 to 3.14.10: root and tail, a root an empty authority; the file system's codec",
         (3, 14, 10, "final", 0), "posix", ("utf-8", "surrogateescape")),
    )

    def _as(self, rule, function, path):
        """What `function(path)` answers with the script told it runs the Python of `rule`."""
        _label, release, platform, codec = rule
        with unittest.mock.patch.object(snapshot, "os", _NamedOs(os, platform)), \
                unittest.mock.patch.object(snapshot.sys, "version_info", release), \
                unittest.mock.patch.object(snapshot.sys, "getfilesystemencoding", lambda: codec[0]), \
                unittest.mock.patch.object(snapshot.sys, "getfilesystemencodeerrors", lambda: codec[1]):
            return function(path)

    @staticmethod
    def _whole(expected):
        """A rule's answer as the URI the script gives: a refusal stays what it is."""
        return expected if isinstance(expected, tuple) else "file:" + expected + "?mode=ro"

    # A maintenance release newer than the last one whose source was read (3.11.19, 3.12.17,
    # 3.13.19, 3.14.11 on) was not read: the script keeps to what the rules that release may
    # follow agree on, and hands the rest to the standard library. (The release, the platform,
    # a plain path, whether it is handed over.)
    UNREAD = (
        ((3, 13, 19, "final", 0), "nt", r"C:\dir\x.db", False),
        ((3, 13, 19, "final", 0), "nt", r"c:\dir\x.db", True),      # the drive's case: 3.13 against 3.14
        ((3, 13, 19, "final", 0), "nt", r"\dir\x.db", True),        # the root's empty authority: 3.13 against 3.14
        ((3, 13, 19, "final", 0), "nt", "/tmp/x.db", True),
        ((3, 13, 19, "final", 0), "nt", "C:/dir/x.db", False),
        ((3, 12, 17, "final", 0), "nt", r"C:\dir\x.db", False),
        ((3, 12, 17, "final", 0), "nt", "C:/dir/x.db", False),
        ((3, 12, 17, "final", 0), "nt", r"c:\dir\x.db", True),
        ((3, 11, 19, "final", 0), "nt", r"C:\dir\x.db", False),
        ((3, 11, 19, "final", 0), "nt", "C:/dir/x.db", True),       # a `/` after the drive: 3.11 against 3.12.8
        ((3, 14, 11, "final", 0), "nt", r"c:\dir\x.db", False),     # no later rule was read that differs
        ((3, 14, 11, "final", 0), "nt", r"\dir\x.db", False),
        ((3, 13, 19, "final", 0), "posix", "/tmp/x.db", True),
        ((3, 13, 19, "final", 0), "posix", "dir/x.db", False),
        ((3, 12, 17, "final", 0), "posix", "/tmp/x.db", True),
        ((3, 14, 11, "final", 0), "posix", "/tmp/x.db", False),
        ((3, 11, 19, "final", 0), "posix", r"\dir\x.db", False),
    )
    # Pythons no rule was read for: 3.15 on, a pre-release, before 3.11. Every path is the
    # standard library's there, plain or not.
    UNREAD_PYTHONS = ((3, 15, 0, "final", 0), (3, 15, 2, "final", 0), (3, 14, 0, "candidate", 1),
                      (3, 10, 14, "final", 0))

    def _assert_what_is_handed_over(self, cases):
        """For each (release, platform, path, handed over?) of `cases`: the path is given to the
        standard library exactly as it was, once, or is not given to it at all."""
        real = snapshot._standard_uri
        handed = []

        def recording(path):
            handed.append(path)
            return real(path)

        with unittest.mock.patch.object(snapshot, "_standard_uri", recording):
            for release, platform, path, goes in cases:
                with self.subTest(python=release, platform=platform, path=ascii(path)):
                    del handed[:]
                    # What the standard library of THIS interpreter then makes of it is not asked
                    # here (it may well refuse it): whether it was asked is.
                    outcome(lambda p: self._as(("", release, platform, ("utf-8", "surrogatepass")),
                                               snapshot._read_only_uri, p), path)
                    self.assertEqual(len(handed), 1 if goes else 0)
                    if goes:
                        self.assertIs(handed[0], path)

    # A drive's absolute path: either separator, the drive in either case, a tail of what the
    # encoding deals with, a tail the older rules refuse, and no tail at all.
    DRIVE_PATHS = [
        r"C:\dir\registry.db", "C:/dir/registry.db", r"c:\DIR\Registry.DB", "c:/dir/registry.db", "Z:/q", "z:\\",
        r"d:\a b\100%\x#y?\z\db.sqlite", r"e:\temp dir\100% done\hash#dir\缓存\a%20b\q?.db",
        "F:/é ü ☃.db", "g:/\U0001F600.db", "H:/x~y", "i:/x@y", "J:/x+y=z&w", "K:/x[y]", "L:/\udcffx",
        "M:\\", "n:/", "O:\\dir\\", "p:/dir/",
    ]
    # What each Windows rule makes of DRIVE_PATHS: the part of the URI between `file:` and
    # `?mode=ro`, or the encoding's refusal. One dict per rule of WINDOWS_RULES, in its order.
    DRIVE_URIS = (
        {  # each piece after the drive on its own: a `/` right after the drive is a piece of its own
            r"C:\dir\registry.db": "///C:/dir/registry.db",
            "C:/dir/registry.db": "///C://dir/registry.db",
            r"c:\DIR\Registry.DB": "///C:/DIR/Registry.DB",
            "c:/dir/registry.db": "///C://dir/registry.db",
            "Z:/q": "///Z://q",
            "z:\\": "///Z:",
            r"d:\a b\100%\x#y?\z\db.sqlite": "///D:/a%20b/100%25/x%23y%3F/z/db.sqlite",
            r"e:\temp dir\100% done\hash#dir\缓存\a%20b\q?.db": "///E:/temp%20dir/100%25%20done/hash%23dir/%E7%BC%93%E5%AD%98/a%2520b/q%3F.db",
            "F:/é ü ☃.db": "///F://%C3%A9%20%C3%BC%20%E2%98%83.db",
            "g:/\U0001F600.db": "///G://%F0%9F%98%80.db",
            "H:/x~y": "///H://x~y",
            "i:/x@y": "///I://x%40y",
            "J:/x+y=z&w": "///J://x%2By%3Dz%26w",
            "K:/x[y]": "///K://x%5By%5D",
            "L:/\udcffx": refused_at(1),
            "M:\\": "///M:",
            "n:/": "///N://",
            "O:\\dir\\": "///O:/dir",
            "p:/dir/": "///P://dir/",
        },
        {  # every separator a slash first; strict
            r"C:\dir\registry.db": "///C:/dir/registry.db",
            "C:/dir/registry.db": "///C:/dir/registry.db",
            r"c:\DIR\Registry.DB": "///C:/DIR/Registry.DB",
            "c:/dir/registry.db": "///C:/dir/registry.db",
            "Z:/q": "///Z:/q",
            "z:\\": "///Z:/",
            r"d:\a b\100%\x#y?\z\db.sqlite": "///D:/a%20b/100%25/x%23y%3F/z/db.sqlite",
            r"e:\temp dir\100% done\hash#dir\缓存\a%20b\q?.db": "///E:/temp%20dir/100%25%20done/hash%23dir/%E7%BC%93%E5%AD%98/a%2520b/q%3F.db",
            "F:/é ü ☃.db": "///F:/%C3%A9%20%C3%BC%20%E2%98%83.db",
            "g:/\U0001F600.db": "///G:/%F0%9F%98%80.db",
            "H:/x~y": "///H:/x~y",
            "i:/x@y": "///I:/x%40y",
            "J:/x+y=z&w": "///J:/x%2By%3Dz%26w",
            "K:/x[y]": "///K:/x%5By%5D",
            "L:/\udcffx": refused_at(1),
            "M:\\": "///M:/",
            "n:/": "///N:/",
            "O:\\dir\\": "///O:/dir/",
            "p:/dir/": "///P:/dir/",
        },
        {  # every separator a slash first; the file system's codec
            r"C:\dir\registry.db": "///C:/dir/registry.db",
            "C:/dir/registry.db": "///C:/dir/registry.db",
            r"c:\DIR\Registry.DB": "///C:/DIR/Registry.DB",
            "c:/dir/registry.db": "///C:/dir/registry.db",
            "Z:/q": "///Z:/q",
            "z:\\": "///Z:/",
            r"d:\a b\100%\x#y?\z\db.sqlite": "///D:/a%20b/100%25/x%23y%3F/z/db.sqlite",
            r"e:\temp dir\100% done\hash#dir\缓存\a%20b\q?.db": "///E:/temp%20dir/100%25%20done/hash%23dir/%E7%BC%93%E5%AD%98/a%2520b/q%3F.db",
            "F:/é ü ☃.db": "///F:/%C3%A9%20%C3%BC%20%E2%98%83.db",
            "g:/\U0001F600.db": "///G:/%F0%9F%98%80.db",
            "H:/x~y": "///H:/x~y",
            "i:/x@y": "///I:/x%40y",
            "J:/x+y=z&w": "///J:/x%2By%3Dz%26w",
            "K:/x[y]": "///K:/x%5By%5D",
            "L:/\udcffx": "///L:/%ED%B3%BFx",
            "M:\\": "///M:/",
            "n:/": "///N:/",
            "O:\\dir\\": "///O:/dir/",
            "p:/dir/": "///P:/dir/",
        },
        {  # drive, root and tail; the drive as given; the file system's codec
            r"C:\dir\registry.db": "///C:/dir/registry.db",
            "C:/dir/registry.db": "///C:/dir/registry.db",
            r"c:\DIR\Registry.DB": "///c:/DIR/Registry.DB",
            "c:/dir/registry.db": "///c:/dir/registry.db",
            "Z:/q": "///Z:/q",
            "z:\\": "///z:/",
            r"d:\a b\100%\x#y?\z\db.sqlite": "///d:/a%20b/100%25/x%23y%3F/z/db.sqlite",
            r"e:\temp dir\100% done\hash#dir\缓存\a%20b\q?.db": "///e:/temp%20dir/100%25%20done/hash%23dir/%E7%BC%93%E5%AD%98/a%2520b/q%3F.db",
            "F:/é ü ☃.db": "///F:/%C3%A9%20%C3%BC%20%E2%98%83.db",
            "g:/\U0001F600.db": "///g:/%F0%9F%98%80.db",
            "H:/x~y": "///H:/x~y",
            "i:/x@y": "///i:/x%40y",
            "J:/x+y=z&w": "///J:/x%2By%3Dz%26w",
            "K:/x[y]": "///K:/x%5By%5D",
            "L:/\udcffx": "///L:/%ED%B3%BFx",
            "M:\\": "///M:/",
            "n:/": "///n:/",
            "O:\\dir\\": "///O:/dir/",
            "p:/dir/": "///p:/dir/",
        },
    )

    @unittest.skipUnless(os.name == "nt", "a drive letter is a Windows shape")
    def test_the_drive_letter_is_written_by_the_rule_of_this_interpreter_s_standard_library(self):
        """The URI of a drive's absolute path is what `pathname2url` of the running Python makes
        of it, byte for byte -- the case of the drive letter included, and the encoding's refusal
        in the same words. Under this interpreter's own rule that is the standard library's for
        each path of DRIVE_PATHS, with `urllib.request` kept out. Then each Windows rule is driven
        on this machine, by a release that has it, and under each the URI of every path of
        DRIVE_PATHS is the one written here from that release's source: the drive in upper case
        up to 3.13.18 and as given from 3.14.0 on; a `/` right after the drive a second slash
        under the oldest rule and one slash under the others; a lone surrogate refused up to
        3.13.15 and encoded from 3.13.16 on. Where one rule gives way to the next is a release
        each, asked at both of its sides. Red while the letter, the separators or the surrogate
        is written one fixed way."""
        for path in self.DRIVE_PATHS:
            with self.subTest(rule="this interpreter's own", path=ascii(path)):
                expected = outcome(standard_uri, path)
                with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):  # its import fails
                    self.assertEqual(outcome(snapshot._read_only_uri, path), expected)
        for rule, uris in zip(self.WINDOWS_RULES, self.DRIVE_URIS):
            self.assertEqual(sorted(map(ascii, uris)), sorted(map(ascii, self.DRIVE_PATHS)))  # each path, once
            for path in self.DRIVE_PATHS:
                with self.subTest(rule=rule[0], path=ascii(path)):
                    with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):  # its import fails
                        self.assertEqual(outcome(lambda p: self._as(rule, snapshot._read_only_uri, p), path),
                                         self._whole(uris[path]))
        # Where one rule gives way to the next, release by release: one path at each side.
        strict, windows = ("utf-8", "strict"), ("utf-8", "surrogatepass")
        for release, codec, path, expected in (
            ((3, 12, 7, "final", 0), strict, "C:/dir/x.db", "file:///C://dir/x.db?mode=ro"),    # pieces
            ((3, 12, 8, "final", 0), strict, "C:/dir/x.db", "file:///C:/dir/x.db?mode=ro"),     # separators first
            ((3, 13, 0, "final", 0), strict, "C:/dir/x.db", "file:///C://dir/x.db?mode=ro"),    # cut before the fix
            ((3, 13, 1, "final", 0), strict, "C:/dir/x.db", "file:///C:/dir/x.db?mode=ro"),
            ((3, 13, 18, "final", 0), windows, "c:/dir/x.db", "file:///C:/dir/x.db?mode=ro"),   # upper case
            ((3, 14, 0, "final", 0), windows, "c:/dir/x.db", "file:///c:/dir/x.db?mode=ro"),    # as given
        ):
            with self.subTest(python=release, path=ascii(path)):
                with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):
                    self.assertEqual(self._as(("", release, "nt", codec), snapshot._read_only_uri, path), expected)
        self._assert_what_is_handed_over(tuple(case for case in self.UNREAD if case[1] == "nt"))
        self._assert_what_is_handed_over(
            tuple((release, "nt", r"C:\dir\x.db", True) for release in self.UNREAD_PYTHONS))

    # A path that is rooted and names no drive -- on Windows one that begins with one separator,
    # elsewhere every absolute path -- and the controls beside it: the root alone, a relative
    # path with either separator, a name with a space, and nothing at all. (`\dir\x.db` is a
    # relative name on POSIX, where a backslash is an ordinary character: a control there.)
    ROOTED_PATHS = [r"\dir\x.db", "/dir/x.db", "/", r"\a b\100%\x#y?\z\db.sqlite", "/tmp/x.db",
                    "/tmp/a b/100%#x/缓存/registry.db", "/a%20b/#x/q?.db", r"dir\x.db", "dir/x.db", "a b.db", ""]
    W_OLD_ROOTED = {  # CPython 3.11.0 to 3.13.18 on Windows: no authority, with either separator
        r"\dir\x.db": "/dir/x.db", "/dir/x.db": "/dir/x.db", "/": "/",
        r"\a b\100%\x#y?\z\db.sqlite": "/a%20b/100%25/x%23y%3F/z/db.sqlite",
        "/tmp/x.db": "/tmp/x.db",
        "/tmp/a b/100%#x/缓存/registry.db": "/tmp/a%20b/100%25%23x/%E7%BC%93%E5%AD%98/registry.db",
        "/a%20b/#x/q?.db": "/a%2520b/%23x/q%3F.db",
        r"dir\x.db": "dir/x.db", "dir/x.db": "dir/x.db", "a b.db": "a%20b.db", "": "",
    }
    W_NEW_ROOTED = {  # CPython 3.14.0 to 3.14.10 on Windows: a root without a drive an empty authority
        r"\dir\x.db": "///dir/x.db", "/dir/x.db": "///dir/x.db", "/": "///",
        r"\a b\100%\x#y?\z\db.sqlite": "///a%20b/100%25/x%23y%3F/z/db.sqlite",
        "/tmp/x.db": "///tmp/x.db",
        "/tmp/a b/100%#x/缓存/registry.db": "///tmp/a%20b/100%25%23x/%E7%BC%93%E5%AD%98/registry.db",
        "/a%20b/#x/q?.db": "///a%2520b/%23x/q%3F.db",
        r"dir\x.db": "dir/x.db", "dir/x.db": "dir/x.db", "a b.db": "a%20b.db", "": "",
    }
    P_OLD_ROOTED = {  # CPython 3.11.0 to 3.13.15 on POSIX: no authority
        r"\dir\x.db": "%5Cdir%5Cx.db", "/dir/x.db": "/dir/x.db", "/": "/",
        r"\a b\100%\x#y?\z\db.sqlite": "%5Ca%20b%5C100%25%5Cx%23y%3F%5Cz%5Cdb.sqlite",
        "/tmp/x.db": "/tmp/x.db",
        "/tmp/a b/100%#x/缓存/registry.db": "/tmp/a%20b/100%25%23x/%E7%BC%93%E5%AD%98/registry.db",
        "/a%20b/#x/q?.db": "/a%2520b/%23x/q%3F.db",
        r"dir\x.db": "dir%5Cx.db", "dir/x.db": "dir/x.db", "a b.db": "a%20b.db", "": "",
    }
    P_NEW_ROOTED = {  # CPython 3.14.0 to 3.14.10 on POSIX: a root an empty authority
        r"\dir\x.db": "%5Cdir%5Cx.db", "/dir/x.db": "///dir/x.db", "/": "///",
        r"\a b\100%\x#y?\z\db.sqlite": "%5Ca%20b%5C100%25%5Cx%23y%3F%5Cz%5Cdb.sqlite",
        "/tmp/x.db": "///tmp/x.db",
        "/tmp/a b/100%#x/缓存/registry.db": "///tmp/a%20b/100%25%23x/%E7%BC%93%E5%AD%98/registry.db",
        "/a%20b/#x/q?.db": "///a%2520b/%23x/q%3F.db",
        r"dir\x.db": "dir%5Cx.db", "dir/x.db": "dir/x.db", "a b.db": "a%20b.db", "": "",
    }
    ROOTED_URIS = (W_OLD_ROOTED, W_OLD_ROOTED, W_OLD_ROOTED, W_NEW_ROOTED,
                   P_OLD_ROOTED, P_OLD_ROOTED, P_NEW_ROOTED)

    def test_a_rooted_path_gets_an_empty_authority_by_the_rule_of_this_interpreter_s_standard_library(self):
        """A path that is rooted and names no drive -- on Windows one that begins with one
        separator, elsewhere every absolute path -- has the URI the standard library of the
        running Python makes of it, byte for byte: no authority up to CPython 3.13, an empty one
        from 3.14.0 on (`/dir/x` is then `file:///dir/x`); a relative path or an empty one gets
        none under any rule. Under this interpreter's own rule that is the standard library's for
        each path of ROOTED_PATHS, with `urllib.request` kept out. Then every rule, of both
        platforms, is driven on this machine and under each the URI of every path is the one
        written here from that release's source. Red while the root is written one fixed way on
        a Python whose standard library writes it another."""
        for path in self.ROOTED_PATHS:
            with self.subTest(rule="this interpreter's own", path=ascii(path)):
                expected = outcome(standard_uri, path)
                with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):  # its import fails
                    self.assertEqual(outcome(snapshot._read_only_uri, path), expected)
        for rule, uris in zip(self.WINDOWS_RULES + self.POSIX_RULES, self.ROOTED_URIS):
            self.assertEqual(sorted(map(ascii, uris)), sorted(map(ascii, self.ROOTED_PATHS)))  # each path, once
            for path in self.ROOTED_PATHS:
                with self.subTest(rule=rule[0], path=ascii(path)):
                    with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):  # its import fails
                        self.assertEqual(self._as(rule, snapshot._read_only_uri, path), self._whole(uris[path]))
        # Where one rule gives way to the next, release by release: one path at each side.
        for release, platform, codec, path, expected in (
            ((3, 13, 18, "final", 0), "nt", ("utf-8", "surrogatepass"), r"\dir\x.db", "file:/dir/x.db?mode=ro"),
            ((3, 14, 0, "final", 0), "nt", ("utf-8", "surrogatepass"), r"\dir\x.db", "file:///dir/x.db?mode=ro"),
            ((3, 13, 15, "final", 0), "posix", ("utf-8", "surrogateescape"), "/tmp/x.db", "file:/tmp/x.db?mode=ro"),
            ((3, 14, 0, "final", 0), "posix", ("utf-8", "surrogateescape"), "/tmp/x.db", "file:///tmp/x.db?mode=ro"),
        ):
            with self.subTest(python=release, platform=platform, path=ascii(path)):
                with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):
                    self.assertEqual(self._as(("", release, platform, codec), snapshot._read_only_uri, path), expected)
        self._assert_what_is_handed_over(tuple(case for case in self.UNREAD if ":" not in case[2]))
        self._assert_what_is_handed_over(
            tuple((release, "nt", r"\dir\x.db", True) for release in self.UNREAD_PYTHONS))

    # Plain paths that hold a lone surrogate. They are URI-layer cases: no file of such a name
    # is made. What each rule of WINDOWS_RULES + POSIX_RULES makes of them, in that order.
    W_STRICT = {  # CPython 3.11.0 to 3.13.15 on Windows: refused, for the piece the rule quotes
        "C:/\udcffx": refused_at(1),
        "\\dir\\\udcffx": refused_at(5),
        "\udcffx": refused_at(0),
        "a\ud800 b.db": refused_at(1, "\\ud800"),
        "/\udcffx": refused_at(1),
        "/\ud800x": refused_at(1, "\\ud800"),
        "dir\\\udcffx": refused_at(4),
    }
    W_FS = {  # CPython 3.13.16 to 3.13.18 on Windows: encoded with surrogatepass, no authority
        "C:/\udcffx": "///C:/%ED%B3%BFx",
        "\\dir\\\udcffx": "/dir/%ED%B3%BFx",
        "\udcffx": "%ED%B3%BFx",
        "a\ud800 b.db": "a%ED%A0%80%20b.db",
        "/\udcffx": "/%ED%B3%BFx",
        "/\ud800x": "/%ED%A0%80x",
        "dir\\\udcffx": "dir/%ED%B3%BFx",
    }
    W_TAIL_FS = {  # CPython 3.14.0 to 3.14.10 on Windows: the same bytes, a root an empty authority
        "C:/\udcffx": "///C:/%ED%B3%BFx",
        "\\dir\\\udcffx": "///dir/%ED%B3%BFx",
        "\udcffx": "%ED%B3%BFx",
        "a\ud800 b.db": "a%ED%A0%80%20b.db",
        "/\udcffx": "///%ED%B3%BFx",
        "/\ud800x": "///%ED%A0%80x",
        "dir\\\udcffx": "dir/%ED%B3%BFx",
    }
    P_STRICT = {  # CPython 3.11.0 to 3.12.7 on POSIX: refused, the whole path quoted at once
        "C:/\udcffx": refused_at(3),
        "\\dir\\\udcffx": refused_at(5),
        "\udcffx": refused_at(0),
        "a\ud800 b.db": refused_at(1, "\\ud800"),
        "/\udcffx": refused_at(1),
        "/\ud800x": refused_at(1, "\\ud800"),
        "dir\\\udcffx": refused_at(4),
    }
    P_WHOLE_FS = {  # CPython 3.12.8 to 3.13.15 on POSIX: the whole path with surrogateescape
        "C:/\udcffx": "C%3A/%FFx",
        "\\dir\\\udcffx": "%5Cdir%5C%FFx",
        "\udcffx": "%FFx",
        "a\ud800 b.db": refused_at(1, "\\ud800"),  # not one surrogateescape can stand for: still refused
        "/\udcffx": "/%FFx",
        "/\ud800x": refused_at(1, "\\ud800"),
        "dir\\\udcffx": "dir%5C%FFx",
    }
    P_TAIL_FS = {  # CPython 3.14.0 to 3.14.10 on POSIX: the tail alone, so the refusal's place moves
        "C:/\udcffx": "C%3A/%FFx",
        "\\dir\\\udcffx": "%5Cdir%5C%FFx",
        "\udcffx": "%FFx",
        "a\ud800 b.db": refused_at(1, "\\ud800"),
        "/\udcffx": "///%FFx",
        "/\ud800x": refused_at(0, "\\ud800"),
        "dir\\\udcffx": "dir%5C%FFx",
    }
    CODEC_PATHS = list(W_STRICT)
    CODEC_URIS = (W_STRICT, W_STRICT, W_FS, W_TAIL_FS, P_STRICT, P_WHOLE_FS, P_TAIL_FS)

    def test_a_plain_path_uses_the_filesystem_encoding_when_the_standard_library_does(self):
        """A plain path that holds a lone surrogate is encoded, or refused, the way the standard
        library of the running Python does it: with UTF-8, which refuses it, up to CPython 3.13.15
        on Windows and 3.12.7 on POSIX; with the file system's own codec from the release that
        took it up (3.13.16 on Windows, 3.12.8 on POSIX) and on 3.14 -- `surrogatepass` there,
        `surrogateescape` on POSIX. A refusal is the encoding's own, raised for the same piece of
        the path the rule quotes, so it names the same place: the whole path where the rule
        quotes it whole, the tail alone where the rule of 3.14 cuts it off. Under this
        interpreter's rule the outcome is the standard library's for each path of CODEC_PATHS,
        `urllib.request` kept out. Then every rule, of both platforms, is driven on this machine
        and under each the outcome of every path is the one written here from that release's
        source. Where one rule gives way to the next is a release each, asked at both of its
        sides; on a maintenance release newer than the last one read a path the candidates
        disagree on is handed over. Red while a lone surrogate is always refused or always
        encoded, whatever Python the script runs on."""
        for path in self.CODEC_PATHS:
            with self.subTest(rule="this interpreter's own", path=ascii(path)):
                expected = outcome(standard_uri, path)
                with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):  # its import fails
                    self.assertEqual(outcome(snapshot._read_only_uri, path), expected)
        for rule, uris in zip(self.WINDOWS_RULES + self.POSIX_RULES, self.CODEC_URIS):
            self.assertEqual(sorted(map(ascii, uris)), sorted(map(ascii, self.CODEC_PATHS)))  # each path, once
            for path in self.CODEC_PATHS:
                with self.subTest(rule=rule[0], path=ascii(path)):
                    with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):  # its import fails
                        self.assertEqual(outcome(lambda p: self._as(rule, snapshot._read_only_uri, p), path),
                                         self._whole(uris[path]))
        # Where one rule gives way to the next, release by release: one path at each side. The codec
        # told is the one a Python of that release and platform reports (surrogatepass on Windows,
        # surrogateescape on POSIX): what changes at each boundary is the rule alone.
        for release, platform, codec, path, expected in (
            ((3, 12, 7, "final", 0), "posix", ("utf-8", "surrogateescape"), "/\udcffx", refused_at(1)),
            ((3, 12, 8, "final", 0), "posix", ("utf-8", "surrogateescape"), "/\udcffx", "file:/%FFx?mode=ro"),
            ((3, 13, 15, "final", 0), "nt", ("utf-8", "surrogatepass"), "C:/\udcffx", refused_at(1)),
            ((3, 13, 16, "final", 0), "nt", ("utf-8", "surrogatepass"), "C:/\udcffx", "file:///C:/%ED%B3%BFx?mode=ro"),
        ):
            with self.subTest(python=release, platform=platform, path=ascii(path)):
                with unittest.mock.patch.dict(sys.modules, {"urllib.request": None}):
                    self.assertEqual(outcome(lambda p: self._as(("", release, platform, codec),
                                                            snapshot._read_only_uri, p), path), expected)
        self._assert_what_is_handed_over((
            ((3, 12, 17, "final", 0), "nt", "C:/\udcffx", True),    # strict refuses it, the codec of 3.13.16 encodes it
            ((3, 13, 19, "final", 0), "nt", "C:/\udcffx", False),   # both candidates encode it alike
            ((3, 11, 19, "final", 0), "posix", "\udcffx", True),
            ((3, 12, 17, "final", 0), "posix", "\udcffx", False),
        ))
        self._assert_what_is_handed_over(
            tuple((release, "nt", r"C:\dir\x.db", True) for release in self.UNREAD_PYTHONS))

    @unittest.skipUnless(os.name == "nt", "a drive letter is a Windows shape")
    def test_an_upper_and_a_lower_case_drive_open_the_same_database_under_either_drive_rule(self):
        """A temporary database under a name that holds a space, a literal `%`, a name
        `%20`, a `#` and non-ASCII text has a number of relations of its own. Two decoys
        lie under the names its URI would decode to if it were not encoded at all (`a b`)
        and if it were encoded twice (`a%2520b`), with other numbers. The database is
        addressed through its drive in upper case and in lower case, under each of the
        Windows rules: each of the URIs is the one the rule writes -- written here, not
        taken from this interpreter -- ends in `?mode=ro`, encodes each of those characters
        ONCE, and, opened by SQLite itself, reads the target's own number, never a decoy's.
        Through the script's own read, under this interpreter's rule, SQLite is given the
        standard library's URI for either spelling. A database that is not there stays
        missing under either spelling and every rule: `mode=ro` does not create it. Red when
        a rule is not followed, for a second encoding, or for a decoy read in place of the
        database."""
        drive, rest = str(self._tmp.name)[:1], str(self._tmp.name)[1:]
        if not (drive.isascii() and drive.isalpha() and rest[:1] == ":"):
            self.skipTest("the temporary directory is not on a drive")
        upper, lower = drive.upper(), drive.lower()
        tail = r"\a%20b\100% done\hash#dir\缓存\registry.db"
        # Each character of the name ONCE in the URI: a space `%20`, a literal `%` `%25`, a
        # name holding `%20` therefore `%2520`, a `#` `%23`, non-ASCII as UTF-8; the query last.
        encoded = "/a%2520b/100%25%20done/hash%23dir/%E7%BC%93%E5%AD%98/registry.db?mode=ro"
        head = "file:///"

        def database_at(path, relations, mark):
            """The fixture's database at `path`, with `relations` relations in all, its own number."""
            self.db = Path(path)
            self.db.parent.mkdir(parents=True, exist_ok=True)
            self._create()
            conn = sqlite3.connect(str(self.db))
            conn.executemany("INSERT INTO pairing_relations VALUES (?)",
                             [(bytes([mark, more >> 8, more & 255]) + b"\x00" * 13,) for more in range(relations - 1)])
            conn.commit()
            conn.close()

        target = upper + rest + tail
        database_at(target, 7, 0xD4)
        database_at(upper + rest + r"\a b\100% done\hash#dir\缓存\registry.db", 70, 0xD5)
        database_at(upper + rest + r"\a%2520b\100% done\hash%23dir\缓存\registry.db", 700, 0xD6)
        for label, release, _platform, codec in self.WINDOWS_RULES:
            for letter in (upper, lower):
                with self.subTest(rule=label, drive=letter):
                    path = letter + rest + tail
                    # By the rule: the drive in upper case up to 3.13.18, as given from 3.14.0 on; the
                    # directories of the temporary path and the pieces of this name come out alike
                    # under all four. The directories are quoted here with `urllib.parse`.
                    expected = (head + (letter if release >= (3, 14) else letter.upper()) + ":"
                                + quote(rest[1:].replace("\\", "/"), "/") + encoded)
                    uri = self._as(("", release, "nt", codec), snapshot._read_only_uri, path)
                    self.assertEqual(uri, expected)
                    conn = sqlite3.connect(uri, uri=True)
                    try:
                        found = conn.execute("SELECT COUNT(*) FROM pairing_relations").fetchone()[0]
                    finally:
                        conn.close()
                    self.assertEqual(found, 7, "another database was opened")
        for letter in (upper, lower):
            with self.subTest(read="the script's own", drive=letter):
                path = letter + rest + tail
                connect = unittest.mock.Mock(wraps=snapshot.sqlite3.connect)
                with unittest.mock.patch.object(snapshot.sqlite3, "connect", connect):
                    out = snapshot.read_snapshot(path, NOW)
                self.assertTrue(out["ok"], out)
                self.assertEqual(out["pairing_relations"], {"rows": 7})
                self.assertEqual(out["invite_codes"]["rows"], 1)
                self.assertEqual(connect.call_args.args[0], standard_uri(path))
        nowhere = lower + rest + r"\nowhere\registry.db"
        out = snapshot.read_snapshot(nowhere, NOW)
        self.assertEqual((out["ok"], out["error_kind"]), (False, "missing"))
        self.assertFalse(Path(nowhere).exists(), "mode=ro must not create the database")
        for label, release, _platform, codec in self.WINDOWS_RULES:
            with self.subTest(rule=label, missing="through the URI alone"):
                uri = self._as(("", release, "nt", codec), snapshot._read_only_uri, nowhere)
                with self.assertRaises(sqlite3.OperationalError):
                    conn = sqlite3.connect(uri, uri=True)
                    try:
                        conn.execute("SELECT COUNT(*) FROM sqlite_master")
                    finally:
                        conn.close()
                self.assertFalse(Path(nowhere).exists(), "mode=ro must not create the database")


class _Stderr:
    """Stands in for `sys.stderr` in a test.

    The real stream is text over a buffered layer over an unbuffered one, and `buffer` is
    the buffered one. Here all are one object: every call on any of them is listed in
    `calls`, in order, and a marker written to the bytes is told by what was written.
    """

    def __init__(self, calls):
        self.calls = calls
        self.buffer = self
        self.raw = self  # the unbuffered layer a marker goes to: here the same object

    def write(self, data):
        self.calls.append(("write", data))
        return len(data)

    def flush(self):
        self.calls.append("flush")


class _Gone:
    """A stderr that takes nothing: every write and every flush raises, as a pipe does whose reader is gone."""

    def __init__(self):
        self.buffer = self
        self.raw = self  # the layer a marker goes to: its write raises at once

    def write(self, data):
        raise OSError(22, "Invalid argument")

    def flush(self):
        raise OSError(22, "Invalid argument")


def _stderr_over_a_buffer_that_cannot_be_flushed():
    """A real text stderr over a REAL buffer whose layer underneath takes nothing.

    A write to the buffer succeeds -- it returns the length and keeps the bytes until a
    flush -- and the flush fails: the shape that left a marker waiting in the buffer, for
    the interpreter's last flush to fail on again. `given`, on the buffer, lists what it
    was asked to keep.
    """
    class Taking(io.RawIOBase):
        def writable(self):
            return True

        def write(self, data):
            raise OSError(22, "Invalid argument")

    class Kept(io.BufferedWriter):
        def __init__(self):
            super().__init__(Taking())
            self.given = []

        def write(self, data):
            self.given.append(bytes(data))
            return super().write(data)

    return io.TextIOWrapper(Kept(), encoding="utf-8", line_buffering=True)


TWO_MARKERS = re.compile(rb"\AAK_SNAPSHOT_STAGE=opening\nAK_SNAPSHOT_STAGE=closed:([0-9]+)\n\Z")
OPENING_ALONE = b"AK_SNAPSHOT_STAGE=opening\n"
TWO_MARKERS_AT_ZERO = b"AK_SNAPSHOT_STAGE=opening\nAK_SNAPSHOT_STAGE=closed:0\n"


class StageMarkerTests(unittest.TestCase):
    """`AK_SNAPSHOT_STAGES`: the two stage markers a parent asks for, to time one snapshot."""

    # Run in a child: the script's `main` with the wall clock stopped at NOW.
    FROZEN_MAIN = (
        "import importlib.util, sys, time\n"
        f"time.time = lambda: {NOW // 1000}.0\n"
        "spec = importlib.util.spec_from_file_location('t03_pairing_snapshot', sys.argv[1])\n"
        "snapshot = importlib.util.module_from_spec(spec)\n"
        "spec.loader.exec_module(snapshot)\n"
        "sys.exit(snapshot.main(sys.argv[1:]))\n"
    )
    # The same with the monotonic clock stopped too, so that the number in `closed:<ns>` is
    # fixed: two readings alike give 0, for a read that did not cross a step of the clock.
    STOPPED_MAIN = "import time\n" + f"time.monotonic_ns = lambda: {1_000_000_000_000}\n" + FROZEN_MAIN

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.db = Path(self._tmp.name) / "registry.db"
        conn = sqlite3.connect(str(self.db))
        conn.executescript(DDL)
        conn.execute("INSERT INTO pairing_relations VALUES (?)", (b"\x0c" * 16,))
        conn.commit()
        conn.close()
        self.garbage = Path(self._tmp.name) / "garbage.db"
        self.garbage.write_bytes(b"not a database " * 64)
        self.missing = Path(self._tmp.name) / "nowhere.db"

    # A database of the fixture: whether its snapshot succeeds, the `error_kind` when it does
    # not, and how many markers a parent with a healthy stderr sees for it.
    DATABASES = (
        ("a database that is read", "db", True, None, 2),
        ("a file that is not a database: opened, it fails its first statement, and is closed", "garbage", False,
         "DatabaseError", 2),
        ("a database that is not there: no URI is built for it", "missing", False, "missing", 0),
    )

    @staticmethod
    def _environment(value):
        """The environment of a child: the variable absent (`value` is None), or set to `value`."""
        env = dict(os.environ)
        env.pop("AK_SNAPSHOT_STAGES", None)
        if value is not None:
            env["AK_SNAPSHOT_STAGES"] = value
        return env

    def _child(self, *arguments, value=None, frozen=False, stopped=False, unbuffered=False):
        """A NEW `-I` interpreter running the script on `arguments`: exit status, stdout, stderr.

        The variable is absent, or set to `value`. `frozen`: the script's `main` under
        `FROZEN_MAIN`, with the wall clock stopped, so that two runs print the same bytes;
        `stopped`: under `STOPPED_MAIN`, the monotonic clock stopped as well.
        `unbuffered`: the interpreter is started with `-u`, its stderr without a buffer.
        """
        head = [sys.executable, "-I", *(["-u"] if unbuffered else [])]
        program = self.STOPPED_MAIN if stopped else self.FROZEN_MAIN if frozen else None
        head += ["-c", program, str(script)] if program else [str(script)]
        done = subprocess.run([*head, *arguments], env=self._environment(value), stdin=subprocess.DEVNULL, capture_output=True)
        return done.returncode, done.stdout, done.stderr

    def _child_stderr_reader_gone(self, *arguments, value=None, frozen=False, timeout=60):
        """A NEW `-I` interpreter as `_child` starts it, its stderr on a pipe that nobody reads.

        An OS pipe is made and its READ end is closed BEFORE the child is started; only
        the write end is given to the child's stderr, so its first byte there meets a pipe
        with no reader. The interpreter's buffering is left as it is (no `-u`, and `-I`
        ignores PYTHONUNBUFFERED). stdout is read to the child's end and the child is
        waited for: `(exit status, stdout)`. The parent's own copy of the write end is
        closed as soon as the child is started. A child that has not ended after
        `timeout` seconds is killed and waited for too, and `"timeout"` is its status.
        """
        read_end, write_end = os.pipe()
        os.close(read_end)  # the reader is gone BEFORE there is a child
        try:
            head = [sys.executable, "-I", *(["-c", self.FROZEN_MAIN, str(script)] if frozen else [str(script)])]
            child = subprocess.Popen([*head, *arguments], env=self._environment(value), stdin=subprocess.DEVNULL,
                                     stdout=subprocess.PIPE, stderr=write_end)
        finally:
            os.close(write_end)  # from here only the child holds the write end, if there is a child
        try:
            stdout, _ = child.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            child.kill()
            stdout, _ = child.communicate()
            return "timeout", stdout
        return child.returncode, stdout

    @staticmethod
    def _one_object(stdout):
        """The one JSON object stdout holds, or None when it is not exactly one."""
        try:
            text = stdout.decode("utf-8")
        except UnicodeDecodeError:
            return None
        if text.count("\n") != 1 or not text.endswith("\n"):
            return None
        try:
            out = json.loads(text)
        except ValueError:
            return None
        return out if isinstance(out, dict) else None

    def test_without_the_variable_nothing_reaches_stderr(self):
        """Without `AK_SNAPSHOT_STAGES` -- absent, or present and empty -- stderr is what
        it always was: nothing, whether the database is read, is missing, is not a
        database, or the arguments are of no use. Red when a marker is written that
        nobody asked for, or when an empty value is taken for a request."""
        cases = {
            "read": ([str(self.db)], True),
            "not a database": ([str(self.garbage)], False),
            "missing": ([str(Path(self._tmp.name) / "nowhere.db")], False),
            "usage": ([], False),
        }
        for value in (None, ""):
            for label, (arguments, read) in cases.items():
                for frozen in (False, True):
                    with self.subTest(variable=value, database=label, frozen=frozen):
                        code, stdout, stderr = self._child(*arguments, value=value, frozen=frozen)
                        self.assertEqual(code, 0)
                        self.assertEqual(json.loads(stdout)["ok"], read, stdout)
                        self.assertEqual(stderr, b"")

    def test_with_the_variable_stderr_is_exactly_the_two_markers_in_order(self):
        """With `AK_SNAPSHOT_STAGES` set and not empty, the script in a NEW `-I`
        interpreter writes to stderr exactly two lines, in this order and nothing
        else: `AK_SNAPSHOT_STAGE=opening`, then `AK_SNAPSHOT_STAGE=closed:<ns>`, `<ns>`
        a run of digits. Each ends with one `\\n`, on every platform: the text stream
        under `sys.stderr` would end them `\\r\\n` on Windows. stdout is still the one
        JSON object and the exit status still 0. Red while no marker is written, and
        for a third line, a number with a sign or a space, or another line ending."""
        for value in ("1", "yes"):
            with self.subTest(value=value):
                code, stdout, stderr = self._child(str(self.db), value=value)
                self.assertEqual(code, 0)
                self.assertTrue(json.loads(stdout)["ok"], stdout)
                self.assertRegex(stderr, TWO_MARKERS, stderr)

    def test_the_markers_change_neither_stdout_nor_the_exit_status(self):
        """With the variable, stdout is byte for byte what it is without it, and the
        exit status is the same: the markers go to stderr and nowhere else. These
        children run under a stopped wall clock, for `now_unix_ms` is the only byte of
        a snapshot that differs between two runs. A read writes two markers; so does a
        file that is not a database, which is opened before its first read fails; a
        missing database and a usage error write none: no URI is ever built for them.
        """
        for label, arguments, markers in (
            ("read", [str(self.db)], 2),
            ("lookup", [str(self.db), "--about", "attempt=ffffffff"], 2),
            ("not a database", [str(self.garbage)], 2),
            ("missing", [str(Path(self._tmp.name) / "nowhere.db")], 0),
            ("usage", [], 0),
        ):
            with self.subTest(database=label):
                plain, marked = (self._child(*arguments, value=value, frozen=True) for value in (None, "1"))
                self.assertEqual((marked[0], marked[1]), (plain[0], plain[1]))
                self.assertEqual(plain[2], b"")
                self.assertEqual(len(marked[2].splitlines()), markers, marked[2])
                if markers:
                    self.assertRegex(marked[2], TWO_MARKERS, marked[2])
                else:
                    self.assertEqual(marked[2], b"")

    def _one_read_traced(self, readings):
        """`main` on the fixture's database under a traced connection and a monotonic clock that
        returns `readings` in turn: the exit status, every call the trace made, what was printed."""
        calls, clock = [], iter(readings)
        connect = snapshot.sqlite3.connect

        class Connection:
            def __init__(self, inner):
                self._inner = inner

            def execute(self, *args):
                calls.append("execute")
                return self._inner.execute(*args)

            def close(self):
                self._inner.close()
                calls.append("close")

        def traced(*args, **kwargs):
            calls.append("connect")
            return Connection(connect(*args, **kwargs))

        def monotonic_ns():
            calls.append("monotonic_ns")
            return next(clock)

        with unittest.mock.patch.dict(os.environ, {"AK_SNAPSHOT_STAGES": "1"}), \
                unittest.mock.patch.object(snapshot.sqlite3, "connect", traced), \
                unittest.mock.patch.object(snapshot.time, "monotonic_ns", monotonic_ns), \
                contextlib.redirect_stderr(_Stderr(calls)), contextlib.redirect_stdout(io.StringIO()) as stdout:
            code = snapshot.main(["t03_pairing_snapshot.py", str(self.db)])
        return code, calls, stdout.getvalue()

    def test_opening_is_written_before_the_open_and_closed_after_the_close_each_written_out_at_once(self):
        """What happens in one read, in order: `opening` is written out; the monotonic
        clock is read (that reading is the open time); the database is opened and read;
        the connection is closed; the clock is read again; `closed:<ns>` is written out,
        `<ns>` the second reading less the first. A marker goes to the bytes under
        `sys.stderr`, on to the layer under them that keeps nothing of what it is given:
        written is written out, there is nothing to flush, and it never reaches the text
        stream. Red for a marker written late or early, for a number other than the
        difference of the two readings, and for one handed to a layer that may keep it."""
        code, calls, text = self._one_read_traced((1_000_000_000, 1_000_002_500))
        self.assertEqual(code, 0)
        self.assertTrue(json.loads(text)["ok"])
        self.assertEqual([call for call in calls if call != "execute"], [
            ("write", b"AK_SNAPSHOT_STAGE=opening\n"), "monotonic_ns",
            "connect", "close", "monotonic_ns",
            ("write", b"AK_SNAPSHOT_STAGE=closed:2500\n"),
        ])
        self.assertEqual((calls.count("connect"), calls.count("close")), (1, 1))
        # The clock did not move between its two readings: `closed:0`, the whole marker. It says
        # the read was shorter than a step of the clock, not that the close went unseen.
        code, calls, text = self._one_read_traced((1_000_000_000, 1_000_000_000))
        self.assertEqual(code, 0)
        self.assertEqual([call for call in calls if call != "execute"], [
            ("write", b"AK_SNAPSHOT_STAGE=opening\n"), "monotonic_ns",
            "connect", "close", "monotonic_ns",
            ("write", b"AK_SNAPSHOT_STAGE=closed:0\n"),
        ])

    def test_no_closed_marker_without_a_connection_and_no_marker_without_a_uri(self):
        """When the connection is not opened, `opening` stands alone: no `closed`
        marker follows, and the parent, reading none, records the stage as not seen.
        When the URI itself cannot be built, not even `opening` is written. In both the
        error is in the JSON object, the same object as without the variable. Red when
        a `closed` marker follows a connection that was never made, or a marker is
        written before the URI is ready."""
        cases = (
            ("the database is not opened", snapshot.sqlite3, "connect",
             sqlite3.OperationalError("unable to open database file"), [("write", b"AK_SNAPSHOT_STAGE=opening\n")]),
            ("the URI is refused", snapshot, "_read_only_uri", OSError("Bad path: x"), []),
        )
        for label, owner, attribute, failure, markers in cases:
            with self.subTest(where=label):
                answers = []
                for value in (None, "1"):
                    calls = []
                    with unittest.mock.patch.dict(os.environ, self._environment(value), clear=True), \
                            unittest.mock.patch.object(owner, attribute, side_effect=failure), \
                            contextlib.redirect_stderr(_Stderr(calls)), contextlib.redirect_stdout(io.StringIO()) as stdout:
                        code = snapshot.main(["t03_pairing_snapshot.py", str(self.db)])
                    out = json.loads(stdout.getvalue())
                    answers.append((code, calls, {key: item for key, item in out.items() if key != "now_unix_ms"}))
                plain, marked = answers
                self.assertEqual((plain[0], plain[2]), (marked[0], marked[2]))
                self.assertEqual(plain[1], [])
                self.assertEqual((marked[2]["ok"], marked[2]["error_kind"]), (False, type(failure).__name__))
                self.assertEqual(marked[1], markers)

    def test_a_marker_that_cannot_be_written_costs_the_marker_and_not_the_snapshot(self):
        """A marker is the parent's diagnostic. When stderr cannot take one -- it has no
        bytes under it, or its reader is gone -- the snapshot is still the one taken
        without the variable: same exit status, same object. A read that fails still
        reports ITS error in the object, not the marker's. Red when a failed marker
        turns a read snapshot into a failed one, or hides the error of a failed read."""
        for label, db, read in (("read", self.db, True), ("not a database", self.garbage, False)):
            def run(value, stderr):
                with unittest.mock.patch.dict(os.environ, self._environment(value), clear=True), \
                        contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(io.StringIO()) as stdout:
                    code = snapshot.main(["t03_pairing_snapshot.py", str(db)])
                out = json.loads(stdout.getvalue())
                return code, {key: item for key, item in out.items() if key != "now_unix_ms"}

            baseline = run(None, _Stderr([]))
            self.assertEqual(baseline[1]["ok"], read)
            for shape, stderr in (("text only, no bytes under it", io.StringIO()), ("its reader is gone", _Gone())):
                with self.subTest(database=label, stderr=shape):
                    self.assertEqual(run("1", stderr), baseline)

    def test_a_stderr_pipe_with_no_reader_costs_the_markers_and_not_stdout_or_the_exit_status(self):
        """The real thing. A NEW `-I` interpreter has AK_SNAPSHOT_STAGES set and its stderr
        on a pipe whose read end the parent closed BEFORE the child was started: every
        marker it writes meets a pipe with no reader. For a database that is read and for
        a file that is not a database -- two markers each, on the two paths a snapshot can
        take -- the control is taken first with a healthy stderr and the wall clock
        stopped; then the stdout of the child on the broken pipe is read to its end and
        the child is waited for. The exit status must be 0, and stdout the control's bytes:
        the one JSON object, a success for the database and, for the file that is not one,
        its own `ok: false` object. A database that is not there has no marker to lose and
        answers the same. Written to the buffer under stderr, a marker stayed in it when
        the write underneath failed; the interpreter flushes stderr once more on its way
        out, that flush failed on the same bytes, and the exit status became 120. Red while
        a lost marker costs the snapshot its exit status or its object."""
        for label, attribute, read, kind, markers in self.DATABASES:
            with self.subTest(database=label):
                path = str(getattr(self, attribute))
                code, stdout, stderr = self._child(path, value="1", frozen=True)  # the control
                self.assertEqual(code, 0)
                self.assertEqual(len(stderr.splitlines()), markers, stderr)
                if markers:
                    self.assertRegex(stderr, TWO_MARKERS, stderr)
                else:
                    self.assertEqual(stderr, b"")
                code, broken_stdout = self._child_stderr_reader_gone(path, value="1", frozen=True)
                self.assertEqual(code, 0, "the exit status of the snapshot is not 0 on a stderr nobody reads")
                self.assertEqual(broken_stdout, stdout)
                out = self._one_object(broken_stdout)
                self.assertIsNotNone(out, broken_stdout)
                self.assertEqual((out["ok"], out.get("error_kind")), (read, kind))

    def test_with_a_healthy_stderr_each_marker_is_one_line_of_one_lf_and_a_still_clock_gives_closed_0(self):
        """With a healthy stderr the markers arrive as written, for a database that is read
        and for a file that is not a database -- which is opened, fails its first
        statement and is closed, so the parent sees both markers and knows that the open
        was reached and that the close came. In a child whose clocks are stopped stderr is
        exactly `opening`, then `closed:0`: each one ASCII line ended by ONE `\\n` and by
        no `\\r`, in this order and nothing else; the 0 says the read was shorter than a
        step of the clock, not that the close went unseen. The same from an interpreter
        started unbuffered, when there is no buffer under stderr: a marker then goes to
        the layer the text stream writes to itself. Without the variable stderr is empty.
        Red for a CR, another order, a sign or a space in the number, a third line, or
        anything on a stderr that nobody asked a marker for."""
        for label, attribute, read, kind, markers in self.DATABASES[:2]:
            with self.subTest(database=label):
                path = str(getattr(self, attribute))
                for value in (None, ""):
                    code, stdout, stderr = self._child(path, value=value, stopped=True)
                    self.assertEqual((code, stderr), (0, b""))
                code, stdout, stderr = self._child(path, value="1", stopped=True)
                self.assertEqual((code, stderr), (0, TWO_MARKERS_AT_ZERO))
                out = self._one_object(stdout)
                self.assertEqual((out["ok"], out.get("error_kind")), (read, kind))
        code, stdout, stderr = self._child(str(self.db), value="1", unbuffered=True)
        self.assertEqual(code, 0)
        self.assertRegex(stderr, TWO_MARKERS, stderr)
        self.assertNotIn(b"\r", stderr)

    @unittest.skipUnless(os.name == "nt", "the file is held without sharing it through CreateFileW")
    def test_a_database_that_cannot_be_opened_leaves_opening_alone_whatever_its_stderr_is_worth(self):
        """When the connection is not made, `opening` stands alone: no `closed` follows,
        for nothing was closed, and the error is in the object. Here it is a real child
        and a real refusal: this process holds the database and shares it with nobody, so
        SQLite cannot open the file and `sqlite3.connect` fails. On a healthy stderr the
        parent sees exactly `opening`; on a stderr nobody reads that one marker is lost as
        two are, and the snapshot keeps the exit status 0 and the control's stdout. In the
        end the handle is let go, and the database is read again, with both markers."""
        import ctypes
        from ctypes import wintypes

        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateFileW.restype = wintypes.HANDLE
        kernel32.CreateFileW.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p,
                                         wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE)
        kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
        read_access, share_with_nobody, open_existing = 0x80000000, 0, 3
        handle = kernel32.CreateFileW(str(self.db), read_access, share_with_nobody, None, open_existing, 0, None)
        self.assertTrue(handle not in (None, 0, wintypes.HANDLE(-1).value),
                        f"the database could not be held: {ctypes.FormatError()}")
        try:
            code, stdout, stderr = self._child(str(self.db), value="1", stopped=True)  # the control
            out = self._one_object(stdout)
            self.assertIsNotNone(out, stdout)
            if out["ok"]:
                self.skipTest("this file system lets the database be opened while another process holds it")
            self.assertEqual((code, stderr), (0, OPENING_ALONE))
            self.assertEqual((out["ok"], out.get("error_kind")), (False, "OperationalError"))
            code, broken_stdout = self._child_stderr_reader_gone(str(self.db), value="1", frozen=True)
            self.assertEqual(code, 0, "the exit status of the snapshot is not 0 on a stderr nobody reads")
            self.assertEqual(broken_stdout, stdout)
            self.assertFalse(self._one_object(broken_stdout)["ok"])
        finally:
            kernel32.CloseHandle(handle)  # let go: the database can be opened again
        code, stdout, stderr = self._child(str(self.db), value="1", stopped=True)
        self.assertEqual((code, stderr), (0, TWO_MARKERS_AT_ZERO))
        self.assertTrue(self._one_object(stdout)["ok"])

    def test_a_marker_is_never_left_in_a_buffer_for_the_interpreter_to_flush_at_exit(self):
        """A controlled witness, in this process, to the real broken pipe. The stderr here
        is real text over a REAL buffer whose layer underneath takes nothing: a write to
        the buffer succeeds -- it returns the length and keeps the bytes until a flush --
        and the flush fails. That is the shape that left a marker waiting in the buffer,
        for the interpreter's last flush to fail on again and the exit status to turn
        into 120. After a snapshot, of a database that is read and of a file that is not
        one, the buffer has been given no marker byte, so the flush of the interpreter's
        exit has nothing to fail on; the object is what a snapshot without the variable
        prints, and `main` answers 0. Red while a marker is handed to a layer that keeps
        it."""
        for label, attribute, read, kind, markers in self.DATABASES[:2]:
            def run(value, stderr):
                with unittest.mock.patch.dict(os.environ, self._environment(value), clear=True), \
                        contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(io.StringIO()) as stdout:
                    code = snapshot.main(["t03_pairing_snapshot.py", str(db)])
                out = json.loads(stdout.getvalue())
                return code, {key: item for key, item in out.items() if key != "now_unix_ms"}

            with self.subTest(database=label):
                db = str(getattr(self, attribute))
                baseline = run(None, _Stderr([]))
                self.assertEqual((baseline[0], baseline[1]["ok"], baseline[1].get("error_kind")), (0, read, kind))
                stderr = _stderr_over_a_buffer_that_cannot_be_flushed()
                self.assertEqual(run("1", stderr), baseline)
                self.assertEqual(stderr.buffer.given, [],
                                 "a marker was handed to the buffer: it would wait there for the interpreter's last flush")
                stderr.buffer.flush()  # what the interpreter does on its way out
                stderr.flush()


if __name__ == "__main__":
    unittest.main()

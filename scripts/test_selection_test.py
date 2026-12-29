"""Run with python3 scripts/test_selection_test.py. No server or network is needed."""

import os
from pathlib import Path
import sqlite3
import tempfile
import time
import unittest
from unittest.mock import patch

import test_selection as plan


class Selection(unittest.TestCase):
    def setUp(self):
        self.guard = plan.GUARD
        self.network = "network::proxy"
        self.trash = "trash::restore"
        self.names = {self.guard, self.network, self.trash, "first_start::empty", "profile::ops::songs"}

    def test_helpers_and_unmapped_paths_still_keep_guards(self):
        self.assertEqual(plan.select(["README.md"], self.names, {}), {self.guard})
        self.assertEqual(plan.select(["src/library/trash.rs"], self.names, {}),
                         {self.guard, self.trash})
        self.assertIn(self.network, plan.select(["src/http/admin/traffic.rs"], self.names, {}))
        self.assertIn("profile::ops::songs",
                      plan.select(["tests/service/profile_ops.rs"], self.names, {}))
        with self.assertRaises(ValueError):
            plan.select([], set(), {})

    def test_names_uncovered_sources_and_excluded_tests_separately(self):
        chosen, units, notes = plan.local_plan(
            {"src/network.rs", "src/trash.rs", "src/other.rs", "src/fresh.rs", "docs/note.md"},
            self.names, {"fresh::check", "fresh::compare_clap_reference"}, {}, {self.trash},
            {"src/fresh.rs": {"fresh::"}},
        )
        self.assertEqual(chosen, {self.guard, self.network})
        self.assertEqual(units, {"fresh::check"})
        for name in ("src/trash.rs", "src/other.rs", self.trash, "fresh::compare_clap_reference"):
            self.assertIn(name, notes)
        for name in ("docs/note.md", "src/network.rs", "src/fresh.rs"):
            self.assertNotIn(name, notes)

    def test_only_builds_units_for_source_modules_with_tests(self):
        with tempfile.TemporaryDirectory() as folder:
            previous = os.getcwd()
            try:
                os.chdir(folder)
                Path("src/cast").mkdir(parents=True)
                Path("src/cast/mod.rs").write_text("mod stream;")
                Path("src/cast/driver.rs").write_text("fn play() {}")
                Path("src/cast/stream.rs").write_text("    #[tokio::test(flavor = \"current_thread\")]")
                self.assertEqual(plan.unit_modules({"src/cast/driver.rs", "tests/service.rs"}), {})
                self.assertEqual(plan.unit_modules({"src/cast/mod.rs"}), {"src/cast/mod.rs": {"cast::"}})
                Path("src/cast/tests.rs").write_text("#[test]")
                self.assertEqual(plan.unit_modules({"src/cast/driver.rs"}),
                                 {"src/cast/driver.rs": {"cast::tests::"}})
            finally:
                os.chdir(previous)

    def test_shared_routes_do_not_select_a_whole_server_for_one_handler(self):
        ranges = [(1, 8, [0, 1]), (11, 20, [0]), (21, 28, [1])]
        names = ["casting", "trash"]
        self.assertEqual(plan.covered_hunks("@@ -12 +12 @@", ranges, names), {"casting"})
        self.assertEqual(plan.covered_hunks("@@ -20,0 +21 @@", ranges, names), set(names))
        self.assertEqual(plan.covered_hunks("@@ -2,3 +2,5 @@", ranges, names), set(names))
        self.assertIsNone(plan.covered_hunks("@@ -12 +12 @@\n@@ -30 +30 @@", ranges, names))

    def test_publish_and_load_the_coverage_of_a_common_file(self):
        names = {f"case_{n}" for n in range(30)}
        with tempfile.TemporaryDirectory() as folder:
            cache = Path(folder) / "coverage.gz"
            db = Path(folder) / "coverage.db"
            with sqlite3.connect(db) as conn:
                conn.execute("CREATE TABLE test_regions(test_name,source_file,binary_id,collect_sha,line_start,line_end)")
                conn.executemany("INSERT INTO test_regions VALUES(?,?,'heya::service',?,?,?)",
                                 [(t, f, "1" * 40, 1, 9) for t in names for f in ("src/main.rs", "src/a.rs")]
                                 + [("case_1", "src/a.rs", "1" * 40, 10, 15)])
            with patch.object(plan, "git", return_value="1" * 40):
                plan.publish(db, cache, names)
            with patch.object(plan.subprocess, "run") as run:
                run.return_value.returncode = 0
                run.return_value.stdout = "@@ -11,2 +11,3 @@"
                self.assertEqual(plan.recording(cache, ["src/a.rs"])[0]["src/a.rs"], ["case_1"])
                run.return_value.stdout = "@@ -16 +16,2 @@"
                self.assertEqual(set(plan.recording(cache, ["src/a.rs"])[0]["src/a.rs"]), names)

    def test_casting_setting_does_not_run_the_whole_player(self):
        path = "src/http/admin/casting.rs"
        address = "casting::an_administrator_sets_the_casting_address"
        others = {"admin::settings", "casting::stream"}
        names = {self.guard, address} | others
        self.assertEqual(plan.select([path], names, {path: list(names)}), {self.guard, address})
        self.assertEqual(plan.select(["src/http/cast/mod.rs"], names, {}),
                         {self.guard, address, "casting::stream"})

    def test_incomplete_or_stale_recordings_cannot_replace_module_checks(self):
        with tempfile.TemporaryDirectory() as folder:
            cache = Path(folder) / "coverage.gz"
            db = Path(folder) / "coverage.db"
            self.assertEqual(plan.recording(cache)[1], "no recording")
            cache.write_bytes(b"unfinished")
            self.assertEqual(plan.recording(cache)[1], "invalid recording")
            with sqlite3.connect(db) as conn:
                conn.execute("CREATE TABLE test_regions(test_name,source_file,binary_id,collect_sha)")
                conn.executemany("INSERT INTO test_regions VALUES(?,?,'heya::service','revision')",
                                 [(self.network, "src/main.rs"), (self.network, "src/a.rs")])
            with patch.object(plan, "git", return_value="revision"):
                with self.assertRaises(ValueError):
                    plan.publish(db, cache, self.names)
                self.assertEqual(cache.read_bytes(), b"unfinished")
                plan.publish(db, cache, {self.network})
                with patch.object(plan.subprocess, "run") as run:
                    run.return_value.returncode = 0
                    files, reason = plan.recording(cache)
                    self.assertEqual(reason, "recording")
                    self.assertEqual(plan.select(["src/a.rs"], self.names, files),
                                     {self.network, self.guard})
                    run.return_value.returncode = 1
                    self.assertEqual(plan.recording(cache)[1], "unrelated recording")
                past = time.time() - plan.MAX_AGE - 1
                os.utime(db, (past, past))
                plan.publish(db, cache, {self.network})
                self.assertEqual(plan.recording(cache)[1], "stale recording")

    def test_includes_untracked_files_and_both_sides_of_renames(self):
        with patch.object(plan, "git", side_effect=["old.rs\0new.rs\0", "new file.rs\0"]):
            self.assertEqual(plan.changes(), {"old.rs", "new.rs", "new file.rs"})


if __name__ == "__main__":
    unittest.main()

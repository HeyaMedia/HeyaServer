"""Choose local Rust tests by changed paths. GitHub still runs the full suite."""

import gzip
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile
import time

BASE = "origin/main"
CACHE = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "heya/test-coverage"
MAX_AGE = 36 * 3600
GUARD = "song_join::every_key_to_a_song_is_moved_or_goes_with_it"

# Service modules with names different from their source directory.
AREAS = {
    "trash": {"trash"},
    "scan": {"scanner", "counts", "folder_albums"},
    "scanner": {"scanner"},
    "volume": {"scanner", "storage", "hanging_disks"},
    "rights": {"rights", "ages"},
    "auth": {"accounts", "api_tokens", "device_code", "network"},
    "account": {"accounts", "rights"},
    "works": {"music_people"},
    "metadata": {"hierarchy", "provider_pause", "metadata_tree"},
    "matching": {"match_undo", "hierarchy", "file_import"},
    "services": {"file_import", "plex_import", "playlist_sync"},
    "playback": {"playback", "play_audio", "play_intent", "play_tracks", "progressive"},
    "sonic": {"sonic", "song_edges", "analyze"},
    "scrobble": {"history_resume", "scrobbling"},
    "jobs": {"work", "work_hours", "video_made", "artwork_jobs"},
    "db": {"first_start", "song_join"},
    "main": {"first_start", "admin", "scanner"},
    "library": {"scanner"},
    "http": {"admin"},
    "cast": {"casting"},
    "catalog": {"browse", "hierarchy"},
    "music": {"music_people", "music_facts"},
    "operations": {"admin", "work"},
    "requests": {"requests"},
    "traffic": {"network"},
    "settings": {"work", "work_hours"},
    "provider": {"provider_pause"},
    "search": {"search", "search_start"},
    "sync": {"hierarchy", "provider_pause"},
    "runtime": {"first_start", "work"},
    "support": {"first_start", "network", "work"},
    "postgres": {"first_start", "counts"},
    "service": {"first_start", "receipts"},
    "areas": {"routes"},
    "engine": {"first_start", "admin", "scanner"},
    "openapi": {"admin", "routes"},
}


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip("\n")


def changes():
    tracked = git("diff", "--name-only", "--no-renames", "-z", BASE, "--")
    others = git("ls-files", "-z", "--others", "--exclude-standard")
    return set((tracked + others).split("\0")) - {""}


def publish(database, cache, expected):
    """Only share complete recordings. No absolute source paths or test output."""
    with sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True) as db:
        sha = git("rev-parse", "HEAD")
        records = db.execute(
            "SELECT DISTINCT test_name,source_file FROM test_regions "
            "WHERE collect_sha=? AND binary_id='heya::service' ORDER BY test_name,source_file", (sha,)
        )
        files = {}
        for name, path in records:
            if name in expected:
                files.setdefault(path, []).append(name)
        # Registering HTTP routes touches almost every handler file, even
        # when only a handful of tests exercise the handler. Keep line ranges
        # for widely shared files so an edit within one function can be narrow.
        common = {f for f, names in files.items() if source(f).startswith("src/") and len(names) >= 30}
        indices = {n: i for i, n in enumerate(sorted(expected))}
        regions = {}
        if common:
            rows = db.execute(
                "SELECT source_file,line_start,line_end,test_name FROM test_regions "
                "WHERE collect_sha=? AND binary_id='heya::service' AND line_end<1000000", (sha,)
            )
            for path, first, last, name in rows:
                if path in common and name in indices:
                    regions.setdefault(path, {}).setdefault((first, last), []).append(indices[name])
    missing = expected - {name for names in files.values() for name in names}
    if not expected or missing or "src/main.rs" not in files:
        raise ValueError(f"incomplete server coverage ({len(missing)} tests missing)")
    data = {"recorded": database.stat().st_mtime, "base": git("rev-parse", BASE),
            "sha": sha, "files": files, "tests": sorted(expected),
            "regions": {f: [[a, b, ids] for (a, b), ids in rows.items()]
                        for f, rows in regions.items()}}
    cache.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=cache.parent, delete=False) as tmp:
        tmp.write(gzip.compress(json.dumps(data, separators=(",", ":")).encode()))
    os.replace(tmp.name, cache)


def covered_hunks(diff, ranges, names):
    """Match old lines in a zero-context diff. Insertions touch both neighbours."""
    chosen = set()
    for start, count in re.findall(r"^@@ -(\d+)(?:,(\d+))? \+", diff, re.M):
        lo = int(start)
        hi = lo + (1 if count == "0" else int(count or 1) - 1)
        hits = {names[i] for a, b, ids in ranges if b >= lo and a <= hi for i in ids}
        if not hits:
            return None  # An uncovered hunk can change a type or macro used anywhere.
        chosen.update(hits)
    return chosen or None


def recording(cache, paths=()):
    try:
        data = json.loads(gzip.decompress(cache.read_bytes()))
        if not 0 <= time.time() - data["recorded"] <= MAX_AGE:
            return {}, "stale recording"
        if subprocess.run(["git", "merge-base", "--is-ancestor", data["base"], BASE],
                          stderr=subprocess.DEVNULL).returncode:
            return {}, "unrelated recording"
        if not isinstance(data["files"], dict) or not all(
                isinstance(v, list) and all(isinstance(n, str) for n in v)
                for v in data["files"].values()):
            return {}, "invalid recording"
        shared = set(paths).intersection(data.get("regions", {}))
        # A local recording made before a rebase can retain ranges for files
        # that are byte-for-byte identical at the shared base commit.
        lines_at = data.get("lines_at", data["sha"])
        if shared and re.fullmatch(r"[a-f0-9]{40,64}", lines_at):
            for path in shared:
                diff = subprocess.run(
                    ["git", "diff", "--no-renames", "--unified=0", lines_at, "--", path],
                    text=True, capture_output=True,
                )
                if diff.returncode == 0:
                    hits = covered_hunks(diff.stdout, data["regions"][path], data["tests"])
                    if hits:
                        data["files"][path] = sorted(hits)
        return data["files"], "recording"
    except FileNotFoundError:
        return {}, "no recording"
    except (OSError, EOFError, ValueError, KeyError, TypeError, IndexError):
        return {}, "invalid recording"


def source(path):
    """The module path stays the same when a file moves to a library."""
    return re.sub(r"^crates/[^/]+/", "", path)


def unit_target(path):
    if path.startswith("crates/"):
        area = path.split("/")[1].replace("-", "_")
        return ("heya_server_" if area == "media" else "heya_") + area
    return "heya"


def modules(path):
    parts = Path(path).with_suffix("").parts
    names = set(parts) - {"tests", "src", "mod", "rs"}
    if len(parts) > 2:
        names -= {"http", "client", "service"}
    return names | {alias for name in names for alias in AREAS.get(name, ())}


def select(paths, names, files):
    selected = set()
    for actual in paths:
        path = source(actual)
        # The file and media crates are pinned together. Their code is outside
        # the server recording, including the moves needed to restore a file.
        if path in ("Cargo.toml", "Cargo.lock"):
            selected.update(n for n in names if n.startswith("trash::"))
        if path in ("Cargo.toml", "Cargo.lock", "web-client.ref", "build.rs"):
            selected.update(n for n in names if n.startswith(("first_start::", "admin::")))
        if not path.startswith(("src/", "tests/", "migrations/", ".sqlx/")):
            continue
        # This handler only reads and writes the address. Registering its
        # route during startup touches the file in every HTTP test.
        if path == "src/http/admin/casting.rs":
            address = "casting::an_administrator_sets_the_casting_address"
            if address in names:
                selected.add(address)
                continue
        # Test harness and crate-root sentinels occur even in tests that never
        # run the changed branch. Use the module checks for those files.
        if path not in {"src/main.rs", "src/engine.rs", "tests/service.rs",
                                   "tests/service/postgres.rs", "tests/service/support.rs"}:
            selected.update(set(files.get(actual, ())) & names)
        areas = modules(path)
        if path.startswith(("migrations/", ".sqlx/")):
            areas.update(("db", "song_join", "first_start"))
        if path.endswith(".sql") and path.startswith("src/"):
            areas.update(("browse", "dashboard", "search"))
        # It reads the names of all types in the API, and any route can add one.
        if path.startswith("src/http/"):
            selected.update({"admin::administrator_contract"} & names)
        for name in names:
            parts = name.split("::")[:-1]
            if any(part in areas for part in parts) or "_".join(parts) in areas:
                selected.add(name)
    if GUARD not in names:
        raise ValueError(f"missing guard {GUARD}")
    selected.add(GUARD)
    return selected


TEST = re.compile(r"(?m)^\s*#\[\s*(?:tokio::)?test\s*(?:\(|\])")


def unit_modules(paths):
    """Check Rust sources before asking Cargo for a second build of the server."""
    found = {}
    for value in paths:
        path = Path(value)
        relative = source(value)
        if not relative.startswith("src/"):
            continue
        direct = path.with_suffix(".rs")
        module = path.parent if path.name == "mod.rs" else path.with_suffix("")
        root = path.parents[len(Path(relative).parts) - 2]
        prefix = "::".join(module.relative_to(root).parts)
        candidates = {direct: prefix}
        if module.is_dir() and module != root:
            candidates.update((f, prefix) for f in module.rglob("*.rs"))
        if path.name in ("main.rs", "engine.rs", "lib.rs"):
            candidates[direct] = "tests"
        # A separate tests module may exercise a sibling without inline tests.
        parent = path.parent
        for tests in (parent / "tests.rs", parent / "tests" / "mod.rs"):
            candidates[tests] = "::".join((*parent.relative_to(root).parts, "tests"))
        for f, name in candidates.items():
            if f.is_file() and TEST.search(f.read_text()):
                found.setdefault(value, set()).add(name + "::")
    return found


def local_plan(paths, service, unit, files, excluded, prefixes):
    """Report each gap even if another file selected plenty of tests."""
    picked = select([], service, files)
    units, skipped, uncovered = set(), set(), set()
    for path in paths:
        candidates = select([path], service, files)
        unit_tests = {t for t in unit if t.startswith(tuple(prefixes.get(path, ())))}
        private = {t for t in unit_tests if "compare_clap_reference" in t}
        skipped.update((candidates & excluded) | private)
        local = candidates - excluded
        available = unit_tests - private
        picked.update(local)
        units.update(available)
        if source(path).startswith(("src/", "tests/", "migrations/", ".sqlx/")) and not (
                local - {GUARD} or available):
            uncovered.add(path)
    notes = [f"No local test covers {p}, GitHub checks it." for p in sorted(uncovered)]
    if skipped:
        notes.append(f"Skipped locally (run alone or left out): {', '.join(sorted(skipped))}.")
    return picked, units, " ".join(notes)


def local_checks(paths, service, unit, files, excluded, prefixes, *, all_matches=False):
    """Keep every changed module and unit test even for a broad recording."""
    full = local_plan(paths, service, unit, files, excluded, prefixes)
    if all_matches or len(full[0]) <= 30:
        return full
    selected, units, notes = local_plan(paths, service, unit, {}, excluded, prefixes)
    deferred = len(full[0] - selected)
    if not deferred:
        return full
    notice = (f"Coverage matched {len(full[0])} service tests. Running changed modules and "
              f"leaving {deferred} more to GitHub. Use --all to include them locally.")
    return selected, units, f"{notice} {notes}".rstrip()


def groups():
    # Keep the list of expensive or unbundled tests in scripts/test-part.
    script = Path("scripts/test-part").read_text()
    def group(name):
        body = re.search(rf"^{name}=\((.*?)^\)", script, re.M | re.S)
        if not body:
            raise ValueError(f"cannot read {name} in scripts/test-part")
        return set(re.findall(r"^\s*([a-z0-9_:]+)\s*$", body[1], re.M))
    return group("alone"), group("left_out"), group("slow")

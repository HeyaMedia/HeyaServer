"""Exercise the V3 CLI, River worker and PostgreSQL against offline fixtures."""
from collections import Counter
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

BACKEND = Path(__file__).resolve().parents[1]
DATA = BACKEND / "testdata"
sys.path.insert(0, str(BACKEND.parent / "metadata/tests"))
from acceptance import Service, eventually, http, postgres

# Expected primary plans come from the original Heya scanner contracts.
# We also keep episode-specific NFO files in the inventory.
# kind, files, primary, extras, ambiguous names, invalid media, malformed sidecars
EXPECTED = {
    "movies": ("movies", 110, 30, 6, 4, 24, 1),
    "tv": ("tv", 214, 79, 5, 4, 76, 2),
    "anime": ("anime", 196, 107, 4, 3, 111, 1),
    "anime-absolute": ("anime", 64, 58, 0, 0, 58, 0),
    "music": ("music", 190, 100, 0, 6, 0, 2),
    "musicidv3": ("music", 4, 4, 0, 0, 0, 0),
    "books": ("books", 6, 6, 0, 0, 0, 0),
    "audiobooks": ("audiobooks", 9, 9, 0, 0, 0, 0),
}


def call(service, *args):
    return json.loads(service.cli("library", *args, timeout=60))


def inspect_inventory(service, sql):
    paths = list((DATA / "library").rglob("*"))
    assert sum(p.is_file() for p in paths) == 799
    links = [p for p in paths if p.is_symlink()]
    assert len(links) == 379 and all(p.resolve(strict=True).is_relative_to(DATA) for p in links)
    entries = {}
    for name, (kind, total, primary, extra, review, invalid, malformed) in EXPECTED.items():
        args = ("add", name, kind, DATA / "library" / name, "--link-root", DATA / "media")
        assert call(service, *args) == call(service, *args)
        result = call(service, "scan", name)
        assert result["added"] == total == result["files"], result
        assert result["classes"]["primary"] == primary
        assert result["classes"].get("extra", 0) == extra
        assert result["needs_review"] == review and result["identified"] == primary - review
        assert result["invalid_media"] == invalid and result["invalid_sidecars"] == malformed
        files = call(service, "files", name)
        assert len({f["path"] for f in files}) == total
        assert all(not Path(f["path"]).is_absolute() for f in files)
        assert sum(bool(f["issue"]) and f["class"] == "primary" and not f["entry"] for f in files) == review
        assert all(f["class"] == "primary" for f in files if f["entry"])
        entries[name] = {f["path"]: f["entry"] for f in files if f["entry"]}
        assert len(entries[name]) == primary - review
        if name == "movies":
            assert not any("@eaDir" in f["path"] for f in files)
            assert result["classes"]["subtitle"] == 2 and result["classes"]["index"] == 1
            assert any(s.get("width") == 3840 for f in files for s in (f["probe"] or {}).get("streams", []))
        if name == "music":
            assert result["classes"]["lyrics"] == 19 and result["classes"]["artwork"] == 47
            assert result["probes"] < primary
        if name == "tv":
            assert result["classes"]["plexmatch"] == 2
        if name == "musicidv3":
            assert all(float(f["probe"]["format"]["duration"]) > 119 for f in files)
        print(f"{name} · {total} files, {len(entries[name])} identified, {review} names for review")

    def snapshot():
        return sql("SELECT id, xmin, path, revision FROM library_file ORDER BY id")

    before = snapshot()
    for name, (_, total, *_) in EXPECTED.items():
        repeat = call(service, "scan", name)
        assert repeat["unchanged"] == total and repeat["probes"] == 0, repeat
        assert not any(repeat[k] for k in ("added", "updated", "missing", "restored"))
    assert before == snapshot()
    assert sql("SELECT count(*) FROM library_entry") == "376"
    for name, kind, expected in [
        ("movies", "movie", 25), ("tv", "tv", 20), ("tv", "episode", 79),
        ("music", "artist", 16), ("music", "album", 22), ("musicidv3", "album", 2),
        ("anime", "anime", 12), ("anime-absolute", "anime", 9),
        ("books", "book", 6), ("audiobooks", "audiobook", 3)
    ]:
        rows = call(service, "items", name)
        assert sum(i["kind"] == kind for i in rows) == expected, (name, kind, expected)
        ids = {i["id"] for i in rows}
        assert all(not i["parent_id"] or i["parent_id"] in ids for i in rows)
    assert sql("SELECT count(*) FROM metadata_item") == "0"
    with service.run("serve") as url:
        stats = json.loads(http(url + "/stats")[0])
        assert stats["library"] == dict(libraries=8, files=793, identified=376, needs_review=17,
                                        invalid_media=269, invalid_sidecars=6)
        assert str(DATA) not in json.dumps(stats)
    return entries


def inspect_entries(entries):
    def one(name, fragment):
        found = [e for p, e in entries[name].items() if fragment in p]
        assert len(found) == 1, (name, fragment, found)
        return found[0]

    films = entries["movies"].values()
    assert len({(e["title"], e["year"]) for e in films}) == 25
    assert sorted(e["part"] for e in films if e["title"].startswith("Kill Bill")) == [1, 2]
    corrected = one("movies", "Definitely Not This Movie")
    assert (corrected["title"], corrected["year"], corrected["ids"]) == (
        "Definitely Not This Movie", 2020, {"imdb": "tt9999999"},
    )
    assert one("movies", "Alien (1979)")["ids"]["imdb"] == "tt0078748"
    assert one("movies", "Everything Everywhere")["ids"]["tmdb"] == "545611"
    tv = entries["tv"].values()
    assert len({(e["title"], e["year"]) for e in tv}) == 20
    assert sum(len(e["episodes"]) for e in tv) == 79
    assert one("tv", "Sherlock")["episodes"] == [1, 2, 3]
    assert one("tv", "Slow.Horses.S01E03")["episodes"] == [3, 4]
    assert one("tv", "The Christmas Invasion")["season"] == 0
    assert {e["year"] for e in tv if e["title"] == "Doctor Who"} == {1963, 2005}
    assert {e["ids"]["tvdb"] for e in tv if e["title"] == "3 Body Problem"} == {"421555"}
    anime = entries["anime"].values()
    assert len({e["title"] for e in anime}) == 12
    assert sorted(e["episodes"][0] for e in anime if e["ids"].get("tvdb") == "371898") == list(range(1, 24))
    assert all(e["absolute"] and e["season"] is None for e in entries["anime-absolute"].values())
    assert one("anime-absolute", "02v2")["ids"]["anidb"] == "452"
    assert one("anime-absolute", "Yamato 2 - 24")["absolute"] == 24

    tracks = entries["music"].values()
    assert len({e["creator"] for e in tracks}) == 16
    assert len({(e["creator"], e["ids"].get("itunes_album", e["album"]), e["year"]) for e in tracks}) == 22
    assert one("music", "Blue Calx")["disc"] == 2
    assert one("music", "Lust for Life")["artist"] == "Iggy Pop"
    assert one("music", "Horn in the Middle")["track"] is None
    assert one("music", "freaks_out")["ids"]["itunes_artist"] == "591024034"
    assert one("music", "Polyethylene")["disc"] == 2
    tagged = entries["musicidv3"].values()
    assert len({e["ids"]["musicbrainz_release_group"] for e in tagged}) == 2
    assert {(e["creator"], e["title"], e["track"]) for e in tagged} == {
        ("ano", "ちゅ、多様性。", 1), ("ano", "Chu,Tayousei.", 1), ("Ado", "うっせぇわ", 1), ("Ado", "踊", 2)
    }
    assert one("books", "Dune Messiah")["creator"] == "Frank Herbert"
    assert Counter(e["title"] for e in entries["audiobooks"].values()) == {
        "The Hobbit": 3, "The Martian": 2, "Project Hail Mary": 4
    }
    print("Local identities, numbering, provider IDs, real streams, ID3 and unchanged rescans passed")


def interrupted_scan(service, workspace, root):
    """Inventory commits before probing and retains the old media on inspector failure."""
    tools = workspace / "bin"
    tools.mkdir()
    probe = tools / "ffprobe"
    probe.write_text(
        '#!/bin/sh\n'
        'touch "$GATE/started"\n'
        'while [ ! -e "$GATE/continue" ]; do sleep 0.05; done\n'
        'exec "$REAL_PROBE" "$@"\n'
    )
    probe.chmod(0o755)
    env = dict(service.env, GATE=str(tools), REAL_PROBE=shutil.which("ffprobe"),
               PATH=str(tools) + os.pathsep + os.environ["PATH"])
    args = [service.binary, "library", "scan", "new", "--reprobe"]
    before = call(service, "files", "new")
    with subprocess.Popen(args, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as scan:
        try:
            eventually(lambda: (tools / "started").exists())
            blocked = subprocess.run(args, env=service.env, capture_output=True, text=True, timeout=5)
            assert blocked.returncode != 0 and "already scanning" in blocked.stderr
            (root / "incoming.mkv").touch()
        finally:
            (tools / "continue").touch()
        output, error = scan.communicate(timeout=10)
        assert scan.returncode == 0 and json.loads(output)["files"] == len(before), error
    (root / "incoming.mkv").unlink()
    assert call(service, "files", "new") == before
    unavailable = subprocess.run(args, env=dict(service.env, PATH=str(workspace / "absent")),
                                 capture_output=True, text=True, timeout=5)
    assert unavailable.returncode != 0 and "ffprobe" in unavailable.stderr
    assert call(service, "files", "new") == before
    print("Concurrent scan exclusion, post-inventory changes and missing ffprobe passed")


def lifecycle(service, sql, workspace):
    def cli(*args):
        return call(service, *args)

    def rejected(*args):
        service.cli("library", *args, success=False)

    root = workspace / "films"
    root.mkdir()
    folder = root / "One (2000)"
    folder.mkdir()
    first = folder / "One (2000).mkv"
    second = root / "Two (2001).mp4"
    source = DATA / "media/video/res/test-480p.mp4"
    shutil.copyfile(source, first)
    second.write_bytes(b"corrupt video data" * 10)
    (root / "loop").symlink_to(root, target_is_directory=True)
    (root / ".hidden").mkdir()
    (root / ".hidden/hidden.mkv").touch()
    cli("add", "new", "movies", root)
    rejected("add", "new", "music", root)
    rejected("add", "alternate", "movies", root)
    rejected("scan", "nonexistent")
    first_scan = cli("scan", "new")
    assert first_scan["added"] == 2 and first_scan["invalid_media"] == 1
    assert len(cli("files", "new", "--review")) == 1
    original = {f["path"]: f["id"] for f in cli("files", "new")}
    nfo = folder / "movie.nfo"
    nfo.write_text("<movie><title>Correction</title><originaltitle>One</originaltitle><year>2000</year></movie>")
    result = cli("scan", "new")
    assert (result["added"], result["updated"], result["probes"]) == (1, 1, 0)
    assert any((f["entry"] or {}).get("title") == "Correction" for f in cli("files", "new"))
    nfo.write_text("<movie>")
    result = cli("scan", "new")
    assert result["invalid_sidecars"] == 1 and result["updated"] == 2
    assert any((f["entry"] or {}).get("title") == "One" for f in cli("files", "new"))
    nfo.unlink()
    first.unlink()
    result = cli("scan", "new")
    assert result["missing"] == 2 and len(cli("files", "new")) == 1
    assert len(cli("files", "new", "--missing")) == 3
    shutil.copyfile(source, first)
    shutil.copyfile(source, second)
    result = cli("scan", "new")
    assert result["restored"] == 1 and result["updated"] == 1 and result["invalid_media"] == 0
    assert original == {f["path"]: f["id"] for f in cli("files", "new")}
    assert cli("scan", "new", "--reprobe")["probes"] == 2
    interrupted_scan(service, workspace, root)

    before = cli("files", "new")
    unsafe = root / "escape.mp4"
    unsafe.symlink_to(source)
    rejected("scan", "new")
    unsafe.unlink()
    unsafe.symlink_to("missing")
    rejected("scan", "new")
    unsafe.unlink()
    offline = workspace / "offline"
    root.rename(offline)
    rejected("scan", "new")
    root.mkdir()
    rejected("scan", "new")
    assert before == cli("files", "new")
    assert cli("scan", "new", "--allow-empty")["missing"] == 2
    root.rmdir()
    offline.rename(root)
    assert cli("scan", "new")["restored"] == 2
    assert before == cli("files", "new")

    # A failure during the second database batch must roll back the first.
    for i in range(520):
        (root / f"Test {i:03d} (2021).mkv").touch()
    sql("ALTER TABLE library_file ADD CONSTRAINT late_failure CHECK(path <> 'Test 519 (2021).mkv')")
    rejected("scan", "new")
    assert cli("files", "new") == before
    sql("ALTER TABLE library_file DROP CONSTRAINT late_failure")
    job = cli("scan", "new", "--queue")
    assert cli("scan", "new", "--queue") == job
    with service.run("worker"):
        eventually(lambda: sql(f"SELECT state FROM river_job WHERE id={job['job_id']}") == "completed")
        eventually(lambda: len(cli("items", "new")) == 522)
    assert len(cli("files", "new")) == 522
    assert cli("scan", "new")["unchanged"] == 522
    print("Sidecar edits, broken links, offline and empty roots, restore, rollback and River deduplication passed")


def artist_rescan(service, sql, workspace):
    root = workspace / "artist-credit"
    album = root / "Duo" / "2024 - First"
    album.mkdir(parents=True)
    (album / "01 - Example.flac").touch()
    sidecar = album.parent / "artist.nfo"
    sidecar.write_text("<artist><name>Duo</name><musicbrainzartistid>11111111-1111-4111-8111-111111111111</musicbrainzartistid></artist>")
    lib = call(service, "add", "credit", "music", root)
    service.cli("library", "configure", "credit", "--enrich", "true")
    call(service, "scan", "credit", "--probe-limit", "0")
    artist = sql(f"SELECT id FROM media_item WHERE library_id='{lib}' AND kind='artist'")
    sql(f"""UPDATE metadata_item SET state='ready',entity_id=gen_random_uuid(),language='en-US',
        local_edits=jsonb_build_object('title','Custom') WHERE local_id='{artist}'""")
    sidecar.unlink()
    call(service, "scan", "credit", "--probe-limit", "0")
    assert sql(f"""SELECT m.state,m.entity_id IS NULL,m.language IS NULL,m.local_edits->>'title'
        FROM metadata_item m JOIN media_item i ON i.id::text=m.local_id
        WHERE m.local_id='{artist}' AND i.available""") == "queued|t|t|Custom"
    print("Correcting an album artist clears the old provider match and keeps local edits")


if __name__ == "__main__":
    with postgres() as (base, execute), tempfile.TemporaryDirectory() as tmp:
        service = Service("heya", base + "/postgres")
        service.cli("migrate")
        inspect_entries(inspect_inventory(service, execute))
        lifecycle(service, execute, Path(tmp))
        artist_rescan(service, execute, Path(tmp))

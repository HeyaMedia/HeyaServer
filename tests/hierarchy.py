"""Verify hierarchy jobs against synthetic metadata and disposable PostgreSQL."""
import argparse
from collections import Counter
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import tempfile
from threading import Thread
from urllib.parse import parse_qs, urlsplit
from uuid import uuid4

from library import Service, call, postgres


class Catalogue:
    def __init__(self):
        self.stream = str(uuid4())
        self.roots = {}
        self.records = {}
        self.links = {}
        self.saved_lists = {}
        self.calls = Counter()
        self.submissions = []
        self.outcomes = {}
        self.full = False
        self.pending = {}
        self.receipts = {}

    def record(self, kind, title, *, root=False, **fields):
        id = str(uuid4())
        data = {
            "season": {"series_id": "100", "number": 0},
            "anime_season": {"series_id": "200", "number": 2},
            "episode": {"series_id": "100", "season": 0, "episode": 1},
            "anime_episode": {"series_id": "200", "season": 2, "episode": 1},
            "release_group": {"secondary_types": []},
            "release": {"media": []},
            "recording": {"isrcs": []},
        }.get(kind, {})
        data.update(fields)
        self.records[id] = {
            "revision": 1,
            "record": {
                "id": id, "title": title, "language": "en-US", "detail": {"kind": kind, "data": data},
                "ids": {}, "aliases": [], "genres": [], "ratings": [], "artwork": [],
                "counts": {}, "evidence": {}, "policy": 1,
            },
        }
        if root:
            self.roots[kind] = id
        return id

    def link(self, owner, relation, id, *, date=None, **fields):
        record = self.records[id]["record"]
        list_ = self.links.setdefault((owner, relation), [])
        list_.append({
            "entity_id": id, "title": record["title"], "relation": relation, "date": date,
            "target": {"kind": record["detail"]["kind"], "scheme": "fixture", "value": id},
            **fields,
        })

    @contextmanager
    def serve(self):
        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def reply(self, body, status=200, **headers):
                payload = json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                for key, value in headers.items():
                    self.send_header(key, value)
                self.end_headers()
                self.wfile.write(payload)

            def do_POST(self):
                lookup = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if self.path == "/v1/batch":
                    self.reply([
                        {"id": row["id"], "state": "unchanged" if row["revision"] == 1 else "changed",
                         "revision": 1, "language": "en-US"}
                        for row in lookup["items"]
                    ])
                    return
                assert self.path == "/v1/lookups", self.path
                request_id = str(uuid4())
                owner = catalogue.roots.get(lookup["evidence"]["kind"])
                catalogue.submissions.append(lookup)
                key = lookup["evidence"].get("ids", {}).get("tmdb")
                if key in catalogue.outcomes:
                    self.reply(dict(catalogue.outcomes[key], request_id=request_id))
                    return
                self.reply({"state": "ready", "request_id": request_id, "entity_id": owner}
                           if owner else {"state": "no_match", "request_id": request_id})

            def do_GET(self):
                path = urlsplit(self.path)
                parts = path.path.strip("/").split("/")
                if parts[-1] in ("changes", "completions"):
                    self.reply({"stream_id": catalogue.stream, "head": 0, "next": 0,
                                parts[-1]: []})
                    return
                if parts[:2] == ["v1", "requests"]:
                    request_id = parts[2]
                    catalogue.calls[request_id, "status"] += 1
                    state = catalogue.receipts.get(request_id)
                    if state is None:
                        return self.reply({"code": "not_found"}, 404)
                    return self.reply({"state": state, "attempts": 0, "revision": 0})
                assert parts[:2] == ["v1", "catalog"], self.path
                id = parts[2]
                if id not in catalogue.records:
                    self.reply({"code": "not_found"}, 404)
                    return
                if len(parts) == 3:
                    catalogue.calls[id, "record"] += 1
                    if id in catalogue.pending:
                        return self.reply({"request_id": catalogue.pending[id]}, 202, **{"Retry-After": "30"})
                    if catalogue.full:
                        self.reply({"code":"queue_full"}, 429)
                        return
                    self.reply(catalogue.records[id], ETag='"fixture"', **{"X-Heya-Freshness": "fresh"})
                    return
                if parts[3] == "discography":
                    catalogue.calls[id, "discography"] += 1
                    self.reply({"artist_id": id, "items": [
                        {"title": catalogue.records[group]["record"]["title"], "category": "album",
                         "aliases": [], "track_lists": releases,
                         "versions": [{"entity_id": group, "relation": "release_group"}]}
                        for (artist, group), releases in catalogue.saved_lists.items() if artist == id
                    ]})
                    return
                assert parts[3] == "links", self.path
                query = parse_qs(path.query)
                relation = query["relation"][0]
                key = (id, relation)
                catalogue.calls[key] += 1
                rows = catalogue.links.get(key, [])
                start = int(query["offset"][0])
                stop = start + int(query["limit"][0])
                self.reply({"revision": 1, "links": rows[start:stop],
                            "next": stop if stop < len(rows) else None})

        catalogue = self
        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                yield f"http://127.0.0.1:{server.server_port}"
            finally:
                server.shutdown()
                thread.join()


def fixture(catalogue, path):
    tv = catalogue.record("tv", "Blue Harbor", root=True)
    specials = catalogue.record("season", "Specials")
    catalogue.link(tv, "season", specials, position=0)
    for n in range(1, 101):
        catalogue.link(specials, "episode", catalogue.record("episode", f"Special {n}", episode=n), position=n)
    special = catalogue.record("episode", "One Hundred One", episode=101)
    catalogue.link(specials, "episode", special, position=101)
    (path / "tv").mkdir()
    (path / "tv" / "Blue Harbor - S00E101.mkv").touch()
    (path / "tv" / "Blue Harbor - S00E103.mkv").touch()
    (path / "tv" / "Blue Harbor - S00E104.mkv").touch()

    anime = catalogue.record("anime", "Star Circuit", root=True)
    anime_season = catalogue.record("anime_season", "Season 2")
    catalogue.link(anime, "season", anime_season, position=2)
    episode = catalogue.record("anime_episode", "The Crossing")
    mapped = [{"scheme": "thexem", "season": 2, "episode": "1", "absolute": "13"}]
    catalogue.link(anime, "episode", episode, position=13, placements=mapped)
    catalogue.link(anime_season, "episode", episode, position=1, placements=mapped)
    catalogue.link(anime, "episode", catalogue.record("anime_episode", "Unknown Order"), position=99)
    (path / "anime").mkdir()
    for name in ("Star Circuit - 13.mkv", "Star Circuit - 99.mkv",
                 "Star Circuit - S02E01 - 013.mkv", "Star Circuit - S02E02 - 014.mkv"):
        (path / "anime" / name).touch()
    other = catalogue.record("anime_episode", "Conflicting Order")
    catalogue.link(anime_season, "episode", other, position=2, placements=[
        {"scheme": "thexem", "season": 2, "episode": "2", "absolute": "15"},
    ])

    artist = catalogue.record("artist", "Alex Duo", root=True)
    artist_mbid = str(uuid4())
    catalogue.records[artist]["record"].update(ids={"musicbrainz": artist_mbid}, aliases=["アレックス"])
    album = catalogue.record("release_group", "Offshore")
    catalogue.link(artist, "release_group", album, date="2024-01-01")
    catalogue.link(artist, "release_group", catalogue.record("release_group", "Offshore"), date="2016")
    release = catalogue.record("release", "Offshore")
    other_release = catalogue.record("release", "Offshore Alternate")
    catalogue.link(album, "release", release)
    catalogue.link(album, "release", other_release)
    catalogue.saved_lists[artist, album] = [release, other_release]
    for n in range(10):
        catalogue.link(album, "release", catalogue.record("release", f"Other Pressing {n}"))
    music = path / "music" / "Alex Duo" / "2024 - Offshore" / "Disc 2"
    music.mkdir(parents=True)
    ids = []
    for n in range(1, 37):
        title = f"Song {n}"
        id = catalogue.record("recording", title if n != 3 else title + " (Live)")
        catalogue.link(release, "track", id, medium=2, position=n,
                       credits=[{"name": "Alex Duo" if n != 4 else "Another Artist", "join_phrase": "",
                                 "id": str(uuid4()) if n == 5 else None}])
        (music / f"{n:02d} - {title}.flac").touch()
        ids.append(id)
    catalogue.link(other_release, "track", catalogue.record("recording", "Song 2"),
                   medium=2, position=2, credits=[{"name": "Alex Duo", "join_phrase": ""}])
    signal = catalogue.record("release_group", "Signal Fire")
    catalogue.records[signal]["record"]["date"] = "2021-04-04"
    catalogue.link(artist, "release_group", signal, date="2021-04-04")
    # The local alias found the group, whose editions use the canonical title.
    catalogue.records[signal]["record"]["title"] = "Signal – Fire"
    signal_edition = catalogue.record("release", "Signal – Fire")
    catalogue.link(signal, "release", signal_edition, date="2021-04-04")
    for n in range(10):
        catalogue.link(signal, "release", catalogue.record("release", "Signal – Fire"), date=f"2021-05-{n + 1:02d}")
    flame = catalogue.record("recording", "Flame")
    catalogue.link(signal_edition, "track", flame, medium=1, position=1,
                   credits=[{"name": "アレックス", "id": artist_mbid, "join_phrase": ""}])
    signal_path = path / "music" / "Alex Duo" / "2021 - Signal Fire"
    signal_path.mkdir()
    (signal_path / "01 - Flame.flac").touch()
    return tv, specials, special, episode, album, release, other_release, ids, signal, flame


def exchange(server, offline, db, catalogue, path):
    tv, specials, special, episode, album, release, other_release, tracks, signal, flame = fixture(catalogue, path)
    for kind in ("tv", "anime", "music"):
        call(server, "add", kind, kind, path / kind)
        server.cli("library", "configure", kind, "--enrich", "true", "--upstream", "true")
        call(server, "scan", kind)
    assert db("SELECT count(*) FROM metadata_item WHERE state='queued'") == "3"
    assert db("SELECT count(*) FROM metadata_hierarchy_job") == "0"

    def sync():
        return json.loads(server.cli("metadata", "sync"))

    def bindings(library, kind):
        return db(f"""
            SELECT coalesce(string_agg(i.title||'|'||m.entity_id,',' ORDER BY i.title),'')
            FROM media_item i JOIN library l ON l.id=i.library_id
            JOIN metadata_item m ON m.local_id=i.id::text
            WHERE l.name='{library}' AND i.kind='{kind}' AND m.state='ready'
        """).split(",")

    manual = str(uuid4())
    db(f"""
        INSERT INTO metadata_item(local_id,intent,original,payload,state,entity_id,language,local_edits)
        SELECT id::text,gen_random_uuid(),'{{}}','{{}}','ready','{manual}','en-US','{{"title":"My title"}}'
        FROM media_item WHERE title='Episode 104'
    """)
    for _ in range(12):
        sync()
    assert {look["evidence"]["kind"] for look in catalogue.submissions} == {"tv", "anime", "artist"}
    assert len(catalogue.submissions) == 3
    assert bindings("tv", "season") == [f"Specials|{specials}"]
    actual = bindings("tv", "episode")
    assert actual == [f"Episode 101|{special}", f"Episode 104|{manual}"], (
        actual,
        db("""SELECT i.kind,i.title,j.error_code,j.due FROM metadata_hierarchy_job j
              JOIN media_item i ON i.id=j.scope_id ORDER BY i.title"""),
        db("""SELECT i.kind,i.title,i.number,i.parent_id,m.state,s.wanted,s.error_code,s.edition#>>'{record,detail,kind}'
              FROM media_item i LEFT JOIN metadata_item m ON m.local_id=i.id::text
              LEFT JOIN metadata_snapshot s USING(entity_id,language)
              WHERE i.kind<>'track' ORDER BY i.kind,i.title"""),
        catalogue.calls,
    )
    assert db("SELECT local_edits->>'title' FROM metadata_item WHERE local_edits<>'{}'") == "My title"
    assert bindings("anime", "episode") == [f"Episode 1|{episode}", f"Episode 13|{episode}"]
    assert bindings("music", "album") == [f"Offshore|{album}", f"Signal Fire|{signal}"]
    actual = sorted(bindings("music", "track"))
    assert actual == [f"Flame|{flame}"] + sorted(
        f"Song {n}|{id}" for n, id in enumerate(tracks, 1) if n not in (2, 3, 4, 5)
    ), actual
    assert catalogue.calls[specials, "episode"] == 2
    assert catalogue.calls[release, "track"] == catalogue.calls[other_release, "track"] == 1
    calls = catalogue.calls.copy()
    for _ in range(3):
        assert sync()["hierarchy"] == {"scopes": 0, "bound": 0}
    assert catalogue.calls == calls

    # One new local child wakes a completed scope. A disabled library keeps
    # queued work offline until it is enabled again.
    (path / "tv" / "Blue Harbor - S00E01.mkv").touch()
    call(server, "scan", "tv")
    server.cli("library", "configure", "tv", "--enrich", "false")
    assert sync()["hierarchy"] == {"scopes": 0, "bound": 0}
    server.cli("library", "configure", "tv", "--enrich", "true")
    assert sync()["hierarchy"] == {"scopes": 1, "bound": 1}
    assert len(bindings("tv", "episode")) == 3

    # Simulate previously matched parents after an upgrade. Their scopes
    # are queued in bounded pages without a service URL or bearer token.
    db(f"""
        INSERT INTO library(name,kind,root_path,enrich) VALUES ('old','tv','/synthetic/hierarchy',true);
        INSERT INTO media_item(id,library_id,key,kind,title,ids)
        SELECT gen_random_uuid(),id,'series'||n,'tv','Old series '||n,'{{}}'
        FROM library CROSS JOIN generate_series(1,3) n WHERE name='old';
        INSERT INTO media_item(id,library_id,parent_id,key,kind,title,number,ids)
        SELECT gen_random_uuid(),library_id,id,key||'-season','season','Specials',0,'{{}}'
        FROM media_item WHERE key LIKE 'series%';
        INSERT INTO metadata_item(local_id,intent,original,payload,state,entity_id,language)
        SELECT id::text,gen_random_uuid(),'{{}}','{{}}','ready','{tv}','en-US'
        FROM media_item WHERE key LIKE 'series%' AND kind='tv';
    """)
    calls = catalogue.calls.copy()
    for n in (2, 1, 0):
        assert json.loads(offline.cli("metadata", "backfill", "--library", "old", "--limit", "2")) == {
            "queued": n,
        }
    db("""
        UPDATE metadata_hierarchy_job SET due=NULL,error_code='list_limit'
        WHERE scope_id=(SELECT id FROM media_item WHERE title='Old series 1')
    """)
    assert json.loads(offline.cli("metadata", "backfill", "--library", "old")) == {"queued": 0}
    for n in (1, 0):
        assert json.loads(offline.cli("metadata", "backfill", "--library", "old", "--retry-errors")) == {
            "queued": n,
        }
    assert catalogue.calls == calls
    print("Hierarchy · TV pagination, anime orders, large release groups, stable choices and bounded retries passed")


def identities(server, db, catalogue, path):
    root = path / "series-ids"
    for idx in ("761", "762", "763", "764"):
        folder = root / ("Series " + idx)
        folder.mkdir(parents=True)
        (folder / f"Series {idx} - S01E01.mkv").touch()
        (folder / "tvshow.nfo").write_text(
            f"<tvshow><title>Series {idx}</title><tmdbid>{idx}</tmdbid><tvdbid>9{idx}</tvdbid>"
            f"<tvmazeid>8{idx}</tvmazeid><anidbid>7{idx}</anidbid></tvshow>")
        candidate = catalogue.record("anime", "Series " + idx, runtimes=[], languages=[], countries=[],
                                     keywords=[], certifications={})
        catalogue.records[candidate]["record"]["ids"] = {"tmdb": idx, "tvdb": "9"+idx}
        if idx in ("761", "762"):
            catalogue.outcomes[idx] = {"state":"failed", "error_code":"identity_conflict"}
        else:
            if idx == "764":
                catalogue.records[candidate]["record"]["ids"]["tvmaze"] = "99999"
            catalogue.outcomes[idx] = {"state":"needs_selection",
                                       "candidates":[{"kind":"anime","id":candidate,"title":"Series "+idx}]}
    call(server, "add", "identities", "anime", root)
    server.cli("library", "configure", "identities", "--enrich", "true")
    call(server, "scan", "identities")
    def current(idx):
        return db(f"""SELECT m.state,m.identity_rechecks,(m.original#>'{{evidence,ids}}')?'tvmaze',
            i.ids?'anidb',(m.original#>'{{evidence,ids}}')?'anidb'
            FROM metadata_item m JOIN media_item i ON i.id::text=m.local_id
            WHERE i.kind='anime' AND i.ids->>'tmdb'='{idx}'""")
    def sync():
        return json.loads(server.cli("metadata", "sync"))["submitted"]
    def advance():
        db("UPDATE metadata_item SET due=now() WHERE error_code='identity_conflict'")
    assert sync() == 4
    assert current("761") == "failed|0|t|t|f", current("761")
    del catalogue.outcomes["763"]
    assert sync() == 1
    assert current("763") == "ready|2|t|t|f"
    assert current("764") == "needs_selection|2|t|t|f"
    assert sync() == 0
    advance()
    del catalogue.outcomes["761"]
    assert sync() == 2
    assert current("761") == "ready|1|t|t|f"
    assert current("762") == "failed|1|t|t|f"
    advance()
    assert sync() == 1
    assert current("762") == "failed|2|t|t|f"
    requests = [r for r in catalogue.submissions if r["evidence"].get("ids",{}).get("tmdb") == "762"]
    assert len({r["key"] for r in requests}) == 3
    assert all(r["evidence"] == requests[0]["evidence"] for r in requests)
    advance()
    call(server, "scan", "identities")
    assert sync() == 0
    print("Identity · late provider IDs, disagreement, bounded retry and scan stability passed")
    db("UPDATE metadata_snapshot SET wanted=true,due=now(),error_code=NULL")
    catalogue.full = True
    throttled = json.loads(server.cli("metadata", "sync"))
    assert throttled["reads"] == 1 and throttled["hierarchy"]["scopes"] == 0, throttled
    assert db("SELECT count(*) FROM metadata_snapshot WHERE wanted AND error_code='queue_full'") == "1"
    quiet = json.loads(server.cli("metadata", "sync"))
    assert quiet["reads"] == 0 and quiet["hierarchy"]["scopes"] == 0, quiet
    catalogue.full = False
    db("UPDATE metadata_snapshot SET due=now() WHERE error_code='queue_full'")
    assert json.loads(server.cli("metadata", "sync"))["reads"] > 0
    assert db("SELECT count(*) FROM metadata_snapshot WHERE error_code='queue_full'") == "0"
    print("Saturated provider queue pauses new child scopes and resumes without losing snapshots")


def pending_reads(server, db, catalogue):
    entity = catalogue.roots["artist"]
    receipt = str(uuid4())
    snapshot = f"metadata_snapshot WHERE entity_id='{entity}'"
    def advance():
        db(f"UPDATE metadata_snapshot SET due=now() WHERE entity_id='{entity}'")
        server.cli("metadata", "sync")
    def start():
        catalogue.pending[entity] = receipt
        db(f"UPDATE metadata_snapshot SET wanted=true,attempts=0 WHERE entity_id='{entity}'")
        advance()
        assert db(f"SELECT pending_request='{receipt}' AND due>now()+interval '20 seconds' "
                  f"AND edition IS NOT NULL FROM {snapshot}") == "t"

    start()
    reads = catalogue.calls[entity, "record"]
    # Each CLI invocation starts a new process. The durable receipt owns the retry.
    for state in ("queued", "running"):
        catalogue.receipts[receipt] = state
        advance()
        assert catalogue.calls[entity, "record"] == reads
    assert catalogue.calls[receipt, "status"] == 2
    assert db(f"SELECT attempts=3 AND due>now()+interval '4 seconds' FROM {snapshot}") == "t"
    del catalogue.pending[entity]
    catalogue.receipts[receipt] = "ready"
    advance()
    assert catalogue.calls[entity, "record"] == reads + 1
    assert db(f"SELECT pending_request IS NULL AND NOT wanted AND attempts=0 FROM {snapshot}") == "t"
    for state, code in (("missing", "missing"), ("failed", "request_failed")):
        start()
        reads = catalogue.calls[entity, "record"]
        catalogue.receipts[receipt] = state
        advance()
        advance()
        assert catalogue.calls[entity, "record"] == reads
        assert db(f"SELECT NOT wanted AND pending_request IS NULL AND error_code='{code}' "
                  f"AND edition IS NOT NULL FROM {snapshot}") == "t"
    start()
    del catalogue.pending[entity]
    del catalogue.receipts[receipt]
    advance()
    assert db(f"SELECT pending_request IS NULL AND NOT wanted AND error_code IS NULL FROM {snapshot}") == "t"
    print("Record receipts · backoff, restart, completion, expired receipt and retained snapshots passed")


def receipt_capacity(server, db):
    # Deferred receipts are still consuming provider slots. Pending reads in
    # a disabled library must not block other libraries.
    db("""
        INSERT INTO library(name,kind,root_path,enrich) VALUES ('busy','tv','/synthetic/busy',true);
        INSERT INTO media_item(id,library_id,key,kind,title,ids)
        SELECT gen_random_uuid(),id,'busy-'||n,'episode','Busy '||n,'{}'
        FROM library CROSS JOIN generate_series(1,100) n WHERE name='busy';
        INSERT INTO metadata_item(local_id,intent,original,payload,state,entity_id,language)
        SELECT id::text,gen_random_uuid(),'{}','{}','ready',gen_random_uuid(),'en-US'
        FROM media_item WHERE key LIKE 'busy-%';
        INSERT INTO metadata_snapshot(entity_id,language,pending_request,due)
        SELECT b.entity_id,b.language,gen_random_uuid(),now()+interval '1 hour'
        FROM media_item i JOIN metadata_item b ON b.local_id=i.id::text WHERE i.key LIKE 'busy-%';
        UPDATE metadata_hierarchy_job SET due=now()
        WHERE scope_id=(SELECT id FROM media_item WHERE title='Old series 1')
    """)
    assert json.loads(server.cli("metadata", "sync"))["hierarchy"]["scopes"] == 0
    db("UPDATE library SET enrich=false WHERE name='busy'")
    assert json.loads(server.cli("metadata", "sync"))["hierarchy"]["scopes"] == 1
    print("Backpressure · pending receipts count during backoff and disabled libraries release capacity")


def scale(server, offline, db, catalogue):
    db("""
        BEGIN;
        SET LOCAL session_replication_role='replica';
        WITH l AS (
            INSERT INTO library(name,kind,root_path,enrich)
            VALUES ('large','music','/synthetic/large',true) RETURNING id
        ), parent AS (
            INSERT INTO media_item(id,library_id,key,kind,title,ids)
            SELECT gen_random_uuid(),id,'album','album','Unmatched','{}' FROM l
            RETURNING id,library_id
        )
        INSERT INTO media_item(id,library_id,parent_id,key,kind,title,disc,number,ids)
        SELECT gen_random_uuid(),library_id,id,'large-track-'||n,'track','Track '||n,1,n,'{}'
        FROM parent CROSS JOIN generate_series(1,400000) n;
        COMMIT;
        ANALYZE media_item
    """)
    assert db("SELECT count(*) FROM media_item WHERE kind='track'") == "400000"
    assert json.loads(offline.cli("metadata", "backfill", "--library", "large")) == {"queued": 0}
    for _ in range(3):
        assert json.loads(server.cli("metadata", "sync"))["hierarchy"] == {"scopes": 0, "bound": 0}
    assert not catalogue.calls and not catalogue.submissions
    print("Hierarchy · 400,000 unmatched tracks generated no jobs, lookups or list requests")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scale", action="store_true", help="Add 400,000 synthetic tracks")
    args = parser.parse_args()
    catalogue = Catalogue()
    storage = "768m" if args.scale else "256m"
    with postgres(storage=storage) as (base, sql), catalogue.serve() as origin, tempfile.TemporaryDirectory() as folder:
        offline = Service("heya", base + "/postgres")
        server = Service("heya", base + "/postgres", HEYA_METADATA_URL=origin, HEYA_METADATA_TOKEN="fixture")
        offline.cli("migrate")
        if args.scale:
            scale(server, offline, sql, catalogue)
        exchange(server, offline, sql, catalogue, Path(folder))
        identities(server, sql, catalogue, Path(folder))
        pending_reads(server, sql, catalogue)
        receipt_capacity(server, sql)

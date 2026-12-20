"""Verify ranked music queues using synthetic audio features and disposable PostgreSQL."""
import re
import sys
import time
from pathlib import Path
from urllib.parse import urlencode
from uuid import uuid4

from client import API, account
from library import Service, postgres

VERSION = re.search(
    r'pub const VERSION: &str = "([^"]+)"',
    (Path(__file__).resolve().parents[1] / "src/sonic/models.rs").read_text(),
)[1]
PROFILE = "/v1/profile/"
MUSIC = "/v1/music/"


def insert_id(sql, statement):
    return sql(statement + " RETURNING id").splitlines()[0]


def library(sql, name):
    return insert_id(sql, f"INSERT INTO library(name,kind,root_path) VALUES ('{name}','music','/synthetic/{name}')")


def publish(sql, name, vector, job):
    sql(f"INSERT INTO sonic_profile(stamp,version,job_id,embedding)"
        f" VALUES ('{name}','{VERSION}',{job},{vector})")


def direction(phase, factor=0.07):
    return f"ARRAY(SELECT sin(n * {factor} + {phase})::real FROM generate_series(1,1280) n)"


def catalog(sql):
    visible = library(sql, "music")
    hidden = library(sql, "hidden")

    def item(name, kind, scope, parent=None):
        x = str(uuid4())
        parent_value = f"'{parent}'" if parent else "NULL"
        sql("INSERT INTO media_item(id,library_id,key,title,kind,parent_id,ids) VALUES "
            f"('{x}','{scope}','{name}','{name}','{kind}',{parent_value},'{{}}')")
        return x

    def artist(name, scope=visible):
        a = item(name, "artist", scope)
        return scope, a, item(name + "-album", "album", scope, a)

    def track(name, parent, vector=None, stamp=None, job=None):
        scope, a, album = parent
        x = item(name, "track", scope, album)
        stamp = stamp or name
        file = insert_id(sql, f"""
            INSERT INTO library_file(id,library_id,path,class,size_bytes,modified_ns,stamp,revision,probe)
            VALUES(gen_random_uuid(),'{scope}','{name}.flac','primary',1,1,'{stamp}','','{{"streams":[{{"codec_type":"audio"}}]}}')
        """)
        sql(f"INSERT INTO media_source VALUES ('{x}','{file}',1)")
        if vector is not None:
            publish(sql, stamp, vector, job)
        return x, file, a, album

    a = artist("A")
    b = artist("B")
    c = artist("C")
    d = artist("D")
    e = artist("E")
    secret = artist("Secret", hidden)
    # Include a second file in another library for an existing analyzed stamp.
    # The association also has to be indexed when the file arrives later.
    rows = {
        "seed": track("seed", a, direction(0), job=1),
        "sibling": track("sibling", a, direction(0.06), job=2),
        "nearest": track("nearest", b, direction(0.01), job=3),
        "next": track("next", c, direction(0.2), job=4),
        "veto": track("veto", d, direction(0.14), job=5),
        "old": track("old", e, direction(0.1, 0.41), job=6),
        "quiet": track("quiet", e),
        "secret": track("secret", secret, stamp="seed"),
    }
    return visible, rows


def queue(api, mix, seed=None, code=200, **extra):
    query = dict(mix=mix, **extra)
    if seed is not None:
        query["seed_id"] = seed
    return api.fetch(MUSIC + "queue?" + urlencode(query), code=code)


def patch(api, section, values):
    state = api.fetch(PROFILE + section)
    return api.fetch(PROFILE + section, "PATCH", dict(revision=state["revision"], set=values))["revision"]


def statuses(api):
    return {option["id"]: option["available"] for option in api.fetch(MUSIC + "mixes")}


def listening(api, id, position=800, finished=False):
    api.fetch(f"/v1/items/{id}/progress", "PUT",
              dict(position=position, unit="ms", finished=finished), code=204)


def similar(api, seed, code=200):
    return api.fetch(f"/v1/items/{seed}/similar", code=code)


def enlarge(sql, visible, count):
    # Populate every indexed band for the scale corpus. Distractor buckets
    # collide with the seed. The catalog fixtures exercise real file links.
    sql(f"""
        ALTER TABLE sonic_search SET UNLOGGED;
        ALTER TABLE sonic_projection SET UNLOGGED;
        ALTER TABLE sonic_profile SET UNLOGGED;
        INSERT INTO sonic_profile(stamp,version,job_id)
        SELECT 'scale-' || n, '{VERSION}', n + 100 FROM generate_series(1,{count}) n;
        INSERT INTO sonic_projection
        SELECT stamp, version, array_fill(0::smallint,ARRAY[16]) FROM sonic_profile
        WHERE stamp >= 'scale-' AND stamp < 'scale.';
        INSERT INTO sonic_search
        SELECT '{visible}', '{VERSION}', b, ((n::bigint * (2017 + b * 113) + 71 * b) % 1024),
            'scale-' || n
        FROM generate_series(1,8) b CROSS JOIN generate_series(1,{count}) n;
        ANALYZE sonic_search;
    """)
    assert sql(f"SELECT count(*) FROM sonic_search WHERE library_id='{visible}' AND band=1") == str(count + 6)


def run(server, sql, scale):
    visible, rows = catalog(sql)
    creds = account(server, "viewer", "music")
    cold_creds = account(server, "cold", "music")
    outsider_creds = account(server, "outsider", "hidden")
    seed, _, seed_artist, seed_album = rows["seed"]
    nearest, nearest_file, nearest_artist, nearest_album = rows["nearest"]
    sibling = rows["sibling"][0]
    next_track = rows["next"][0]
    veto = rows["veto"][0]
    old = rows["old"][0]
    quiet = rows["quiet"][0]
    secret = rows["secret"][0]
    with server.run("serve") as url:
        viewer, cold, outsider, guest = (API(url) for _ in range(4))
        viewer.login(creds)
        cold.login(cold_creds)
        outsider.login(outsider_creds)
        guest.fetch(MUSIC + "mixes", code=401)
        queue(guest, "radio", seed, code=401)
        queue(viewer, "radio", code=400)
        queue(viewer, "daily", seed, code=400)
        queue(viewer, "discovery", code=400, limit=101)
        queue(viewer, "bad", code=400)
        queue(viewer, "radio", secret, code=404)
        queue(outsider, "radio", seed, code=404)
        assert queue(viewer, "radio", quiet) == []
        similar(viewer, quiet, code=404)
        assert statuses(cold) == dict.fromkeys(("daily", "favorites", "rediscover", "discovery"), False)
        assert all(queue(cold, mix) == [] for mix in statuses(cold))

        assert similar(viewer, seed)[0]["id"] == nearest
        assert similar(viewer, seed_album)[0]["id"] == nearest_album
        assert similar(viewer, seed_artist)[0]["id"] == nearest_artist
        assert all(row["id"] != secret for row in similar(viewer, seed))
        assert similar(outsider, secret) == []

        patch(viewer, "loved", {seed: True, quiet: True, veto: True})
        patch(viewer, "reactions", {sibling: 1, veto: -1})
        listening(viewer, seed)
        listening(viewer, old, finished=True)
        listening(viewer, next_track, position=0)
        sql(f"UPDATE media_progress SET updated_at = now() - interval '45 days' WHERE item_id='{old}'")
        assert all(statuses(viewer).values())
        assert set(queue(viewer, "favorites")) == {seed, sibling, quiet}
        assert queue(viewer, "rediscover") == [old]
        assert set(queue(viewer, "discovery")) == {nearest, next_track}
        daily = queue(viewer, "daily")
        assert {seed, sibling, old, quiet, nearest, next_track}.issubset(daily) and veto not in daily
        resolved = viewer.fetch("/v1/browse/resolve", "POST", {"ids": daily})
        assert resolved["shelves"]["results"] == daily
        assert set(daily).issubset(item["id"] for item in resolved["items"])
        artists = {id: artist for id, _, artist, _ in rows.values()}
        assert all(artists[a] != artists[b] for a, b in zip(daily, daily[1:], strict=False))
        assert all(queue(cold, mix) == [] for mix in statuses(cold))
        for id in (seed, seed_album, seed_artist):
            radio = queue(viewer, "radio", id)
            assert {nearest, next_track}.issubset(radio)
            assert {secret, veto, quiet, old}.isdisjoint(radio)
            assert len(radio) == len(set(radio))
        radio = queue(viewer, "radio", seed)
        assert seed not in radio and len(queue(viewer, "radio", seed, limit=1)) == 1
        assert queue(viewer, "radio", seed) == radio
        assert nearest in queue(cold, "radio", seed) and veto in queue(cold, "radio", seed)

        sql(f"UPDATE library_file SET retired=true WHERE id='{nearest_file}'")
        assert nearest not in queue(viewer, "radio", seed)
        assert nearest_artist not in [row["id"] for row in similar(viewer, seed_artist)]
        sql(f"UPDATE library_file SET retired=false WHERE id='{nearest_file}'")
        assert nearest in queue(viewer, "radio", seed)
        sql(f"UPDATE library_file SET stamp='replacement' WHERE id='{nearest_file}'")
        assert nearest not in queue(viewer, "radio", seed)
        assert sql(f"SELECT count(*) FROM sonic_search WHERE library_id='{visible}' AND stamp='nearest'") == "0"
        publish(sql, "replacement", direction(0.01), 7)
        assert nearest in queue(viewer, "radio", seed)

        # A visible track backed by an identical hidden recording stays scoped.
        server.cli("user", "grant", "viewer", "hidden")
        assert secret in [row["id"] for row in similar(viewer, seed)]
        server.cli("user", "revoke", "viewer", "hidden")
        assert secret not in [row["id"] for row in similar(viewer, seed)]

        start = time.monotonic()
        enlarge(sql, visible, scale)
        first = time.monotonic()
        assert {nearest, next_track}.issubset(queue(viewer, "radio", seed))
        assert similar(viewer, seed)[0]["id"] == nearest
        assert similar(viewer, seed_artist)[0]["id"] == nearest_artist
        print(f"Indexed retrieval · {scale:,} additional stamp keys, loaded in {first-start:.2f}s,"
              f" three ranked HTTP requests in {time.monotonic()-first:.2f}s")
        assert secret not in queue(viewer, "radio", seed)


if __name__ == "__main__":
    scale = 400_000 if "--scale" in sys.argv else 640
    with postgres(storage="3g" if scale > 640 else "256m") as (base, sql):
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        run(server, sql, scale)
    print("Sonic mixes, feedback, similar artists, radio, indexed retrieval and grants passed")

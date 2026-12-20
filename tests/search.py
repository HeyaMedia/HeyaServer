"""Check independent search groups and account visibility in a disposable catalog."""
import json
from pathlib import Path
import tempfile
from urllib.parse import urlencode

from client import API, account
from library import Service, call, postgres


def seed(server, sql, folder):
    names = {name: name for name in ("movies", "tv", "anime", "music", "books", "audiobooks")}
    names["private"] = "movies"
    for name, kind in names.items():
        path = folder / name
        path.mkdir()
        call(server, "add", name, kind, path)
    viewer = account(server, "viewer", "movies")
    for name in names:
        if name not in ("private", "movies"):
            server.cli("user", "grant", "viewer", name)
    sql("""
        INSERT INTO media_item(id,library_id,key,title,kind,year,ids)
        SELECT md5(l.name||n)::uuid,l.id,l.name||n,
               CASE WHEN l.name='music' THEN 'Dr. Peacock' ELSE 'Avalanche '||l.name||' '||n END,
               t.kind,CASE WHEN l.name='movies' THEN 2025 ELSE 1980 END,'{}'
          FROM (VALUES ('movies','movie',75),('private','movie',1),('tv','tv',1),
                       ('anime','anime',1),('music','artist',1),('books','book',1),
                       ('audiobooks','audiobook',1)) t(name,kind,total)
          JOIN library l USING(name) CROSS JOIN LATERAL generate_series(1,t.total) n;
        INSERT INTO media_item(id,library_id,key,title,kind,parent_id,number,ids)
          SELECT md5('season')::uuid,library_id,'season','Season 1','season',id,1,'{}'
            FROM media_item WHERE key='tv1';
        INSERT INTO media_item(id,library_id,key,title,kind,parent_id,number,ids)
          SELECT md5('episode'||n)::uuid,library_id,'episode'||n,'Avalanche Episode '||n,'episode',id,n,'{}'
            FROM media_item CROSS JOIN generate_series(1,63) n WHERE key='season';
        INSERT INTO media_item(id,library_id,key,title,kind,parent_id,ids)
          SELECT md5('album'||n)::uuid,library_id,'album'||n,'Avalanche Été '||n,'album',id,'{}'
            FROM media_item CROSS JOIN generate_series(1,13) n WHERE key='music1';
        INSERT INTO media_item(id,library_id,key,title,kind,parent_id,number,ids)
          SELECT md5('song'||n)::uuid,library_id,'song'||n,'Avalanche Song '||n,'track',id,n,'{}'
            FROM media_item CROSS JOIN generate_series(1,61) n WHERE key='album1';
        INSERT INTO metadata_item(local_id,intent,original,payload,state,entity_id,language)
          SELECT id::text,gen_random_uuid(),'{}','{}','ready',md5(key||'remote')::uuid,'en'
            FROM media_item WHERE key IN ('private1','movies1','movies2');
        INSERT INTO metadata_snapshot(entity_id,language,actual_language,revision,edition)
          SELECT entity_id,'en','en',1,'{"record":{"detail":{"kind":"movie"}}}' FROM metadata_item;
        INSERT INTO metadata_display_link(entity_id,language,actual_language,revision,details)
          SELECT entity_id,'en','en',1,jsonb_build_object('cast',(
            SELECT jsonb_agg(jsonb_build_object('person','actor'||n, 'name','Avalanche Performer '||n))
            FROM generate_series(1,CASE WHEN local_id=md5('private1')::uuid::text THEN 65 ELSE 64 END) n))
            FROM metadata_item;
        UPDATE browse_item SET genres=ARRAY['Drama'] WHERE title='Avalanche movies 1';
    """)
    return viewer, dict(row.split("|") for row in sql("SELECT name,id FROM library").splitlines())


def read(api, code=200, **query):
    return api.fetch("/v1/browse?" + urlencode({"view": "search", "q": "avalanche", **query}), code=code)


def hits(data, section):
    if section["id"] == "people":
        return [p["id"] for p in data["people"]]
    return data["shelves"][section["shelf"]]


def exercise(server, sql, folder):
    viewer, libraries = seed(server, sql, folder)
    with server.run("serve") as url:
        api = API(url)
        read(api, code=401)
        api.login(viewer)
        read(api, code=400, group="invalid")
        read(api, code=400, group="people", sort="not-a-sort")
        read(api, code=400, q="x " * 25)
        read(api, code=400, offset=60)
        read(api, code=404, library_id=libraries["private"])
        for term in ("", "  ", "%_*"):
            data = read(api, q=term)
            assert not data["items"] and not data["search"]["sections"] and not data["search"]["total"]

        expected = dict(movies=75, series=1, anime=1, episodes=63, music=1, albums=13,
                        songs=61, books=1, audiobooks=1, people=64)
        data = read(api, sort="title")
        overview = data["search"]
        assert overview["group"] == "all" and data["next_offset"] is None
        assert overview["total"] == data["total"] == sum(expected.values())
        assert [f["id"] for f in overview["filters"]] == ["all", *expected]
        assert [s["id"] for s in overview["sections"]] == list(expected)
        assert all(p["titles"] == 2 for p in data["people"])
        assert libraries["private"] not in json.dumps(data)
        for section in overview["sections"]:
            group = section["id"]
            total = expected[group]
            assert section["total"] == total
            assert len(hits(data, section)) == min(12, total)
            if total <= 12:
                assert section["more"] is None
                continue
            more = section["more"]
            assert more == dict(view="search", q="avalanche", group=group, sort="title", limit=60)
            found = []
            offset = 0
            while offset is not None:
                page = read(api, **more, offset=offset)
                current, = page["search"]["sections"]
                assert current["id"] == group and current["more"] is None
                assert page["total"] == page["search"]["total"] == current["total"] == total
                assert page["search"]["group"] == group
                found.extend(hits(page, current))
                offset = page["next_offset"]
                assert offset == (len(found) if len(found) < total else None)
            assert found[:12] == hits(data, section) and len(set(found)) == len(found) == total
            end = read(api, **more, offset=total)
            assert end["total"] == total and end["next_offset"] is None and not end["search"]["sections"]

        assert read(api, group="tv")["total"] == 2
        artist, = read(api, q="DR peacock")["items"]
        assert artist["title"] == "Dr. Peacock" and read(api, q="Dr. Peacock")["items"] == [artist]
        assert read(api, q="ete", group="music")["total"] == 1
        assert read(api, q="ete", group="albums")["total"] == 13
        album_data = read(api, q="ete", group="albums", id=artist["id"])
        assert album_data["total"] == 13
        albums = {item["title"]: item["id"] for item in album_data["items"] if item["kind"] == "album"}
        assert read(api, group="songs", id=artist["id"])["total"] == 61
        assert read(api, group="songs", id=albums["Avalanche Été 1"])["total"] == 61
        assert read(api, group="songs", id=albums["Avalanche Été 2"])["total"] == 0
        assert read(api, group="people", genre="Missing")["total"] == 0
        drama = read(api, genre="Drama")
        people = next(s for s in drama["search"]["sections"] if s["id"] == "people")
        assert people["more"]["genre"] == "Drama" and people["total"] == 64
        assert all(p["titles"] == 1 for p in read(api, **people["more"])["people"])
        assert read(api, group="movies", limit=2)["next_offset"] == 2
        scoped = read(api, library_id=libraries["music"], sort="rating")
        assert [s["id"] for s in scoped["search"]["sections"]] == ["music", "albums", "songs"]
        dest = scoped["search"]["sections"][-1]["more"]
        assert dest["library_id"] == libraries["music"] and read(api, **dest)["total"] == 61
        server.cli("user", "revoke", "viewer", "music")
        read(api, code=404, **dest)
        assert not read(api, group="songs", offset=60)["items"]
        assert not any(s["id"] in ("music", "albums", "songs") for s in read(api)["search"]["filters"])
        server.cli("user", "revoke", "viewer", "movies")
        assert read(api, group="people")["total"] == 0
        assert not read(api)["people"]
        for name in ("tv", "anime", "books", "audiobooks"):
            server.cli("user", "revoke", "viewer", name)
        empty = read(api)
        assert empty["search"] == dict(group="all", total=0, sections=[], filters=[dict(id="all", title="All")])
        assert not empty["items"] and not empty["people"]
        print("Search · ten groups, deep pages, counts, scoped links, folded terms, people and revoked grants passed")


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as root:
        service = Service("heya", base + "/postgres")
        service.cli("migrate")
        exercise(service, sql, Path(root))

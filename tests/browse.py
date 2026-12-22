"""Exercise bounded browse payloads and grant filtering on a disposable catalog."""
import json
import os
from pathlib import Path
import tempfile
from time import monotonic
from urllib.parse import urlencode

from client import API, account
from library import call
from acceptance import Service, postgres

def run(server, sql, folder):
    count = int(os.environ.get("HEYA_BROWSE_TRACKS", "600"))
    call(server, "add", "songs", "music", folder)
    library=sql("SELECT id FROM library WHERE name='songs'")
    credentials = account(server, "listener", "songs")
    sql(f"""INSERT INTO media_item(id,library_id,key,title,kind,ids)
        VALUES (md5('artist')::uuid,'{library}','artist','Dr. Peacock','artist','{{}}'),
        (md5('album')::uuid,'{library}','album','Un été à Paris','album','{{}}');
        UPDATE media_item SET parent_id=md5('artist')::uuid WHERE key='album';
        INSERT INTO media_item(id,library_id,key,parent_id,title,kind,number,ids)
        SELECT md5(n::text)::uuid,'{library}',n::text,md5('album')::uuid,
            'Song '||lpad(n::text,7,'0'),'track',n,'{{}}' FROM generate_series(1,{count}) n;
        INSERT INTO library_file(id,library_id,path,class,size_bytes,modified_ns,stamp,revision,probe)
        SELECT id,'{library}',key||'.flac','primary',123,1,key,'',
           CASE WHEN number=1 THEN '{{"encrypted":true}}'::jsonb WHEN number=2 THEN '{{"error":"io"}}'::jsonb
            ELSE '{{"pending":true}}'::jsonb END
        FROM media_item WHERE kind='track';
        INSERT INTO media_source SELECT id,id,0 FROM media_item WHERE kind='track';
        ANALYZE media_source; ANALYZE library_file; ANALYZE media_item; ANALYZE browse_item;""")
    with server.run("serve") as url:
        api=API(url)
        api.fetch("/v1/browse",code=401)
        api.login(credentials)
        def page(query):
            t=monotonic()
            data=api.fetch("/v1/browse"+query)
            print(query or "Home",len(data["items"]),"records",len(json.dumps(data)),"bytes",round(monotonic()-t,3),"seconds",flush=True)
            return data
        home=page("")
        assert home["totals"]["track"]==count and len(home["items"])<=5
        assert [row["id"] for row in home["home"]["sections"]] == ["albums"]
        assert home["totals"]["artist"] == home["home"]["sections"][0]["total"] == 1
        assert home["home"]["empty"] is None and home["home"]["hero"] == home["shelves"]["featured"]
        assert home["home"]["sections"][0]["more"] == {"group": "albums", "sort": "added"}
        remote=API(url)
        remote.login(credentials)
        def save_layout(revision, rows):
            return api.fetch("/v1/profile/preferences", "PATCH", dict(
                revision=revision, set={"homeRows":[dict(id=key, shown=shown) for key,shown in rows]}))["revision"]
        changed = save_layout("0", [("albums", True), ("summary", True), ("retired", True)])
        updated = remote.fetch("/v1/browse?view=home")
        assert updated["revision"]["content"] != home["revision"]["content"]
        # The retired summary row and unknown rows are ignored.
        assert [r["id"] for r in updated["home"]["sections"]] == ["albums"]
        changed = save_layout(changed, [("albums", False)])
        assert remote.fetch("/v1/browse?view=home")["home"]["empty"] == "all_hidden"
        save_layout(changed, [])
        artist=home["shelves"]["artist"][0]
        assert home["shelves"]["sidebar_artists"] == [artist]
        album=home["shelves"]["album"][0]
        assert page("?view=search&q=dr%20peacock")["shelves"]["results"] == [artist]
        assert page("?view=search&q=ete%20paris")["shelves"]["results"] == [artist]
        found=page(f"?view=search&q=song%20{count:07}")
        assert len(found["shelves"]["track"])==1
        track=found["shelves"]["track"][0]
        assert len(found["items"])==3
        all_songs = page("?view=search&q=song")
        tracks, = all_songs["search"]["sections"]
        assert tracks["id"] == "songs" and tracks["total"] == count
        assert len(all_songs["shelves"][tracks["shelf"]]) == 12 and len(all_songs["items"]) == 14
        batch = page("?" + urlencode(tracks["more"]))
        assert batch["total"] == count and batch["next_offset"] == 60
        assert batch["shelves"]["results"][:12] == all_songs["shelves"]["track"]
        assert len(batch["items"]) == 62
        api.fetch("/v1/profile/loved","PATCH",dict(revision="0",set={track:True}))
        api.fetch("/v1/profile/playlists","PATCH",dict(revision="0",set={"set1":{"name":"Set one","tracks":[track]}}))
        for name in ("loved","set1"):
            assert page("?view=playlist&sort=shuffle&list="+name)["shelves"]["results"] == [track]
        one=page("?view=library&group=songs&sort=title&limit=100")
        assert one["next_offset"]==100 and len(one["items"])==102
        two=page("?view=library&group=songs&sort=title&limit=100&offset=100")
        assert set(one["shelves"]["results"]).isdisjoint(two["shelves"]["results"])
        album_detail = page(f"?view=detail&id={album}")
        assert "detail" not in album_detail
        assert len(album_detail["shelves"]["children"])==200
        assert {i["id"] for i in album_detail["items"] if i.get("album_playback")} == set(album_detail["shelves"]["children"])
        assert not any(i.get("album_playback") for i in one["items"])
        bad=set(sql("SELECT id FROM media_item WHERE number IN (1,2)").splitlines())
        shuffled = page("?view=shuffle&group=songs&limit=100")["shelves"]["results"]
        assert len(set(shuffled)) == 100 and not bad.intersection(shuffled)
        if count <= 1000:
            album_order = page(f"?view=library&group=songs&id={album}&sort=sequence")
            assert any(i.get("album_playback") for i in album_order["items"])
            artist_order = page(f"?view=library&group=songs&id={artist}&sort=sequence")
            assert not any(i.get("album_playback") for i in artist_order["items"])
            song_sequence = artist_order["shelves"]["results"]
            assert song_sequence[0] == sql("SELECT id FROM media_item WHERE number=3")
        api.fetch("/v1/browse?view=library&sort=bogus", code=400)
        sql("UPDATE media_item SET title='Renamed' WHERE key='artist'")
        assert page("?view=search&q=Renamed")["shelves"]["results"]==[artist]
        sql(f"""INSERT INTO metadata_item(local_id,intent,original,payload,state,local_edits)
            VALUES ('{artist}',gen_random_uuid(),'{{}}','{{}}','no_match','{{"title":"My Artist"}}')""")
        assert page("?view=search&q=My%20Artist")["shelves"]["results"]==[artist]
        before=api.fetch("/v1/browse/revision")
        sql(f"""INSERT INTO media_item(id,library_id,key,title,kind,ids)
            VALUES(md5('movie')::uuid,'{library}','film','Test film','movie','{{}}');
            INSERT INTO metadata_item(local_id,intent,original,payload,state,entity_id,language)
              VALUES(md5('movie')::uuid::text,gen_random_uuid(),'{{}}','{{}}','ready',md5('entity')::uuid,'en');
            INSERT INTO metadata_snapshot(entity_id,language,actual_language,revision,edition)
              VALUES(md5('entity')::uuid,'en','en',1,'{{"record":{{"detail":{{"kind":"movie"}}}}}}');
            INSERT INTO metadata_display_link(entity_id,language,actual_language,revision,details)
              VALUES(md5('entity')::uuid,'en','en',1,'{{"cast":[{{"person":"a1","name":"Zoë Smith","role":"Captain"}}]}}')""")
        assert api.fetch("/v1/browse/revision")["content"] != before["content"]
        credits=page("?view=search&q=zoe%20smith")["people"]
        assert len(credits)==1 and credits[0]["id"]=="a1" and credits[0]["titles"]==1
        assert page("?view=person&person=a1")["items"][0]["details"]["cast"][0]["role"]=="Captain"
        film = sql("SELECT id FROM media_item WHERE key='film'")
        api.fetch(f"/v1/items/{film}/progress","PUT",dict(position=250,unit="ms"),code=204)
        assert not page("")["shelves"]["continuing"]
        api.fetch(f"/v1/items/{film}/progress","PUT",dict(position=1500,unit="ms"),code=204)
        progress = page("")
        assert progress["shelves"]["continuing"] == [film]
        assert progress["home"]["sections"][0]["shelf"] == "continuing"
        assert progress["home"]["sections"][0]["total"] == 1
        assert progress["home"]["sections"][0]["title"] == "Continue watching"
        watching = page("?view=home&section=watching")
        assert watching["shelves"]["results"] == [film] and watching["total"] == 1
        assert watching["next_offset"] is None and "home" not in watching
        assert watching["revision"] == progress["revision"]
        original = api.fetch(f"/v1/items/{film}")["item"]
        shelf = api.fetch("/v1/browse/revision")
        route = f"/v1/items/{film}/continue"
        api.fetch(route,"PUT",dict(hidden=True),code=204)
        assert not page("")["shelves"]["continuing"]
        assert api.fetch("/v1/browse/revision")["content"] != shelf["content"]
        hidden = api.fetch(f"/v1/items/{film}")["item"]
        assert hidden["continue_hidden"] and hidden["position"] == 1500 and not hidden["finished"]
        assert hidden["progress_at"] == original["progress_at"]
        api.fetch(route,"PUT",dict(hidden=False),code=204)
        assert page("")["shelves"]["continuing"] == [film]
        api.fetch(route,"PUT",dict(hidden=True),code=204)
        api.fetch(f"/v1/items/{film}/progress","PUT",dict(position=2000,unit="ms"),code=204)
        assert page("")["shelves"]["continuing"] == [film]
        api.fetch("/v1/profile/lists","PATCH",dict(revision="0",set={"mylist":{"name":"Weekend","items":[film,artist]}}))
        assert set(page("?view=saved&list=mylist")["shelves"]["results"]) == {film,artist}
        assert page("?view=saved&list=mylist&group=movies")["shelves"]["results"] == [film]
        assert not page("?view=saved")["shelves"]["results"]
        sql("UPDATE metadata_snapshot SET revision=2 WHERE entity_id=md5('entity')::uuid")
        assert not page("?view=search&q=zoe%20smith")["people"]
        prior=api.fetch("/v1/browse/revision")
        sql("UPDATE metadata_display_link SET revision=2 WHERE entity_id=md5('entity')::uuid")
        assert api.fetch("/v1/browse/revision")["content"] != prior["content"]
        server.cli("user","revoke","listener","songs")
        api.fetch(route,"PUT",dict(hidden=True),code=404)
        assert not page("?view=saved&list=mylist")["items"]
        api.fetch("/v1/browse?view=person&person=a1",code=404)
        assert not page("?view=search&q=zoe%20smith")["people"]
        assert not page("?view=shuffle&group=songs")["items"]
        api.fetch(f"/v1/browse?view=detail&id={album}",code=404)
        assert not page("?view=search&q=Renamed")["items"]
        assert not api.fetch("/v1/browse/resolve","POST",dict(ids=[track]))["items"]
        revoked = page("")
        assert not revoked["items"]
        assert revoked["home"]["empty"] == "no_grants" and not revoked["home"]["sections"]
        assert revoked["home"]["hero"] == revoked["shelves"]["featured"] == []
        empty_path = folder / "empty-shelf"
        empty_path.mkdir()
        call(server, "add", "empty-shelf", "books", empty_path)
        server.cli("user", "grant", "listener", "empty-shelf")
        empty = page("")
        assert empty["home"]["empty"] == "no_titles" and not empty["home"]["sections"]
        print("Browse ·",count,"tracks, search, hierarchy, edits and revocation passed")


def video(server, sql, folder, count):
    for name in ("films", "private", "shows"):
        root = folder / name
        root.mkdir()
        call(server, "add", name, "tv" if name == "shows" else "movies", root)
    films = sql("SELECT id FROM library WHERE name='films'")
    private = sql("SELECT id FROM library WHERE name='private'")
    shows = sql("SELECT id FROM library WHERE name='shows'")
    viewer = account(server, "viewer", "films")
    server.cli("user", "grant", "viewer", "shows")
    guest = account(server, "guest", "films")
    sql(f"""INSERT INTO media_item(id,library_id,key,title,kind,year,ids)
        SELECT md5(key)::uuid, CASE WHEN key='hidden-film' THEN '{private}'::uuid ELSE '{films}'::uuid END,
            key,title,'movie',year,'{{}}' FROM (VALUES
            ('matrix','The Matrix',1999), ('eclair','An Éclair',2001), ('zoo','A Zoo',2012),
            ('speed','2 Fast',2003), ('odd','[Odd]',2005), ('beacon','Original Title',2007),
            ('hidden-film','Hidden Film',1600)
        ) films(key,title,year);
        INSERT INTO media_item(id,library_id,key,title,kind,year,ids)
        SELECT md5('film'||n)::uuid,'{films}', 'film'||n, 'Movie '||lpad(n::text,5,'0'),
            'movie',1980+n%40,'{{}}' FROM generate_series(7,{count}) n;
        INSERT INTO metadata_item(local_id,intent,original,payload,state,entity_id,language)
        SELECT md5(key)::uuid::text,gen_random_uuid(),'{{}}','{{}}','ready',md5(key||'entity')::uuid,'en'
        FROM unnest(ARRAY['matrix','eclair','beacon']) key;
        INSERT INTO metadata_item(local_id,intent,original,payload,state)
        VALUES(md5('zoo')::uuid::text,gen_random_uuid(),'{{}}','{{}}','no_match');
        INSERT INTO metadata_snapshot(entity_id,language,actual_language,revision,edition) VALUES
          (md5('matrixentity')::uuid,'en','en-US',1,'{{"record":{{
            "date":"1999-03-31","genres":["Action","Science Fiction"],
            "ratings":[{{"value":8.7,"scale":10,"system":"Internet Movie Database"}},
                       {{"value":73,"scale":100,"system":"Metacritic"}}],
            "detail":{{"kind":"movie","data":{{"countries":["US","AU"],"runtime":136,
                "releases":[{{"region":"AU","certification":"M"}},{{"region":"US","certification":"R"}}]}}}}
          }}}}'),
          (md5('eclairentity')::uuid,'en','en',1,'{{"record":{{"genres":["Comédie"],
              "date":"2001-02-04","detail":{{"kind":"movie","data":{{"countries":["FR"]}}}}}}}}'),
          (md5('beaconentity')::uuid,'en','en',1,'{{"record":{{"sort_title":"Béacon","detail":{{"kind":"movie"}}}}}}');
        INSERT INTO metadata_display_link(entity_id,language,actual_language,revision,details) VALUES
          (md5('matrixentity')::uuid,'en','en-US',1,'{{
            "collection":{{"id":"tmdb:collection:2344","label":"The Matrix Collection"}},
            "studios":["Warner Bros."],
            "cast":[{{"person":"z1","name":"Zoë Smith","character":"Trinity"}},
                    {{"person":"z1","name":"Zoë Smith","character":"Other"}},
                    {{"person":"a1","name":"Amy A","character":"Oracle"}}],
            "crew":[{{"person":"d1","name":"Lana","job":"Director"}},
                    {{"person":"d1","name":"Lana","job":"Screenplay"}},
                    {{"person":"p1","name":"Lilly","job":"Executive Producer"}}]}}'),
          (md5('eclairentity')::uuid,'en','en',1,'{{"cast":[{{"person":"z1","name":"Zoë Smith"}}]}}');
        INSERT INTO library_file(id,library_id,path,class,size_bytes,modified_ns,stamp,revision,probe)
        VALUES (md5('matrixmain')::uuid,'{films}','matrix.mkv','primary',123,1,'matrix','',
            '{{"format":{{"duration":"8160.125","bit_rate":"45000000"}},"streams":[
                {{"codec_type":"video","width":3840,"height":2160,"color_transfer":"smpte2084",
                    "side_data_list":[{{"side_data_type":"DOVI configuration record","dv_profile":8}},
                                      {{"side_data_type":"HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"}}]}},
                {{"codec_type":"audio","profile":"Dolby TrueHD + Dolby Atmos"}}]}}'),
            (md5('matrixother')::uuid,'{films}','matrix-other.mkv','primary',123,1,'matrix2','','{{"pending":true}}');
        INSERT INTO media_source VALUES (md5('matrix')::uuid,md5('matrixmain')::uuid,1),
            (md5('matrix')::uuid,md5('matrixother')::uuid,1);
        INSERT INTO media_item(id,library_id,key,title,kind,parent_id,ids) VALUES
            (md5('show')::uuid,'{shows}','show','The Show','tv',NULL,'{{}}'),
            (md5('season')::uuid,'{shows}','season','Season 1','season',md5('show')::uuid,'{{}}'),
            (md5('episode1')::uuid,'{shows}','episode1','Episode 1','episode',md5('season')::uuid,'{{}}'),
            (md5('episode2')::uuid,'{shows}','episode2','Episode 2','episode',md5('season')::uuid,'{{}}');
        ANALYZE media_item; ANALYZE browse_item; ANALYZE browse_credit;""")
    matrix, eclair, zoo, beacon, series, episode = sql("""SELECT md5(key)::uuid FROM
        unnest(ARRAY['matrix','eclair','zoo','beacon','show','episode1']) key""").splitlines()
    with server.run("serve") as url:
        api = API(url)
        api.login(viewer)

        def browse(**params):
            return api.fetch("/v1/browse?" + urlencode(params))

        def library(**params):
            return browse(view="library", group="movies", library_id=films, **params)

        def facets(field, **params):
            return browse(view="facets", group="movies", library_id=films, field=field, **params)

        def timed(label, read):
            start = monotonic()
            result = read()
            print(f"Browse · {count:,} films · {label} · {monotonic()-start:.3f}s", flush=True)
            return result

        first = timed("total and letters", lambda: library(limit=6))
        assert first["total"] == count and len(first["items"]) == 6
        assert first["next_offset"] == (6 if count > 6 else None)
        assert first["shelves"]["results"][2:5] == [beacon, eclair, matrix]
        assert first["letters"] == [
            {"letter": "#", "offset": 0}, {"letter": "B", "offset": 2},
            {"letter": "E", "offset": 3}, {"letter": "M", "offset": 4},
            {"letter": "Z", "offset": count-1},
        ]
        descending = library(sort="title", order="desc", limit=1)
        assert descending["shelves"]["results"] == [zoo]
        assert [(row["letter"], row["offset"]) for row in descending["letters"]] == [
            ("Z", 0), ("M", 1), ("E", count-4), ("B", count-3), ("#", count-2),
        ]
        later = library(offset=count-1, limit=1)
        assert later["shelves"]["results"] == [zoo] and later["next_offset"] is None
        assert not {"total", "letters", "options"} & later.keys()
        options = first["options"]
        counts = {row["id"]: row["count"] for row in options["filters"]}
        assert counts == {"unwatched": count, "uhd": 1, "hdr": 1, "dolby_vision": 1,
                          "hdr10_plus": 1, "atmos": 1, "duplicates": 1, "unmatched": 1}
        assert set(options["fields"]) == {"genre", "year", "decade", "content_rating", "collection",
                                          "director", "actor", "writer", "producer", "country", "studio",
                                          "resolution", "hdr", "video_codec", "audio_codec",
                                          "audio_language", "subtitle_language"}
        assert {"title", "year", "release", "rating", "critic_rating", "audience_rating", "content_rating",
                "duration", "added", "resolution", "bitrate", "random"} == set(options["sorts"])
        film = next(row for row in first["items"] if row["id"] == matrix)
        assert film["title"] == "The Matrix" and film["resolution"] == "2160p"
        assert film["watch_state"] == "unwatched" and film["added_at"] and film["rating"] == 8.7
        assert film["content_rating"] == "R" and film["duration_ms"] == 8160125
        assert all(film.get(flag) for flag in ("hdr", "dolby_vision", "hdr10_plus", "atmos"))
        detail = timed("movie detail", lambda: browse(view="detail", id=matrix))
        assert detail["detail"]["primary"] == dict(action="play", item_id=matrix, season=None, number=None, position_ms=0)
        assert detail["detail"]["sections"][0]["id"] == "cast"
        assert browse(view="detail", id=zoo)["detail"]["primary"] is None
        series_page = browse(view="detail", id=series)
        row = series_page["detail"]["sections"][0]
        assert row["layout"] == "episodes" and row["shelf"] == "previews" and row["total"] == 2
        assert len(series_page["shelves"]["previews"]) == 2

        # Section pages continue a Home or dashboard row in the order of its first page.
        home = timed("home", lambda: browse(view="home"))
        movies = next(s for s in home["home"]["sections"] if s["id"] == "movies")
        pages = [browse(view="home", section="movies", offset=n, limit=2) for n in (0, 2, 4)]
        assert sum((p["shelves"]["results"] for p in pages), []) == home["shelves"]["movie"][:6]
        assert all(p["total"] == movies["total"] == count and "home" not in p for p in pages)
        assert [p["next_offset"] for p in pages] == [2, 4, 6 if count > 6 else None]
        end = timed("last home section page", lambda: browse(view="home", section="movies", offset=count - 1))
        assert len(end["shelves"]["results"]) == 1 and end["next_offset"] is None
        board = browse(view="dashboard", group="movies")
        recent = board["shelves"]["recent"]
        section = browse(view="dashboard", group="movies", section="recent", limit=len(recent))
        assert section["shelves"]["results"] == recent and "dashboard" not in section
        assert section["total"] == count and not section["libraries"]
        later = browse(view="dashboard", group="movies", section="recent", offset=len(recent))
        assert not set(later["shelves"]["results"]) & set(recent)
        for bad in (dict(view="home", section="bogus"), dict(view="dashboard", group="movies", section="bogus"),
                    dict(view="dashboard", group="movies", section=f"library-{private}")):
            api.fetch("/v1/browse?" + urlencode(bad), code=400)

        years = timed("year facet", lambda: facets("year", limit=3))
        assert years["next_offset"] == 3 and len(years["values"]) == 3
        assert [int(row["id"]) for row in years["values"]] == sorted(
            (int(row["id"]) for row in years["values"]), reverse=True
        )
        assert "1600" not in {row["id"] for row in browse(view="facets", group="movies", field="year")["values"]}
        filtered = timed("filtered sort", lambda: library(decade=1990, sort="year", order="desc", limit=10))
        expected = sql(f"SELECT count(*) FROM media_item WHERE library_id='{films}' AND year BETWEEN 1990 AND 1999")
        assert filtered["total"] == int(expected) and "letters" not in filtered and filtered["options"] == options
        assert all(1990 <= row["year"] <= 1999 for row in filtered["items"])
        assert library(sort="newest", limit=3)["shelves"] == library(sort="year", order="desc", limit=3)["shelves"]
        assert library(sort="oldest", limit=3)["shelves"] == library(sort="year", order="asc", limit=3)["shelves"]
        order = library(sort="random", seed=7, limit=8)["shelves"]["results"]
        assert order[:4] == library(sort="random", seed=7, limit=4)["shelves"]["results"]
        assert order[4:] == library(sort="random", seed=7, offset=4, limit=4)["shelves"]["results"]

        if count == 6:
            assert facets("genre", q="COMEDIE") == {
                "values": [{"id": "Comédie", "label": "Comédie", "count": 1}], "next_offset": None,
            }
            assert facets("actor")["values"] == [
                {"id": "z1", "label": "Zoë Smith", "count": 2}, {"id": "a1", "label": "Amy A", "count": 1},
            ]
            assert facets("actor", q="ZOE", limit=1)["values"][0]["id"] == "z1"
            for field, value in [("director", "d1"), ("writer", "d1"), ("producer", "p1"),
                                 ("collection", "tmdb:collection:2344"), ("content_rating", "R"),
                                 ("country", "AU"), ("studio", "Warner Bros."), ("decade", "1990")]:
                assert value in {row["id"] for row in facets(field)["values"]}
            conditions = dict(genre="Action", person="d1", role="director", filter="hdr10_plus", year=1999,
                              decade=1990, country="AU", studio="Warner Bros.", content_rating="R",
                              collection="tmdb:collection:2344", type="movies")
            assert library(**conditions)["shelves"]["results"] == [matrix]
            conditions["country"] = "FR"
            assert library(**conditions)["total"] == 0
            assert library(filter="unmatched")["shelves"]["results"] == [zoo]
            assert library(filter="duplicates")["shelves"]["results"] == [matrix]
            sql("UPDATE media_source SET position=2 WHERE file_id=md5('matrixother')::uuid")
            assert library(filter="duplicates")["total"] == 0
            sql("UPDATE library_file SET missing_since=now() WHERE id=md5('matrixmain')::uuid")
            assert library(filter="hdr")["total"] == 0
            sql("UPDATE library_file SET missing_since=NULL WHERE id=md5('matrixmain')::uuid")
            assert library(filter="hdr")["total"] == 1
            sql("UPDATE metadata_snapshot SET revision=2 WHERE entity_id=md5('matrixentity')::uuid")
            assert not facets("collection")["values"]
            sql("UPDATE metadata_display_link SET revision=2 WHERE entity_id=md5('matrixentity')::uuid")
            assert facets("collection")["values"][0]["count"] == 1
            assert library(sort="critic_rating")["shelves"]["results"][0] == matrix
            api.fetch(f"/v1/items/{matrix}/progress", "PUT", dict(position=120000, unit="ms"), code=204)
            primary = browse(view="detail", id=matrix)["detail"]["primary"]
            assert primary["action"] == "resume" and primary["position_ms"] == 120000
            in_progress = library(filter="in_progress", sort="progress")
            assert in_progress["shelves"]["results"] == [matrix]
            assert in_progress["items"][0]["viewed_at"] and in_progress["items"][0]["watch_state"] == "in_progress"
            api.fetch(f"/v1/items/{matrix}/watched", "PUT", dict(finished=True), code=204)
            assert browse(view="detail", id=matrix)["detail"]["primary"]["action"] == "replay"
            assert library(filter="watched", sort="viewed")["shelves"]["results"] == [matrix]
            api.fetch("/v1/profile/saved", "PATCH", dict(revision="0", set={matrix: True, eclair: True}))
            assert browse(view="saved", genre="Action", filter="watched")["total"] == 1
            api.fetch(f"/v1/items/{episode}/watched", "PUT", dict(finished=True), code=204)
            show = browse(view="library", group="tv", filter="in_progress")
            assert show["shelves"]["results"] == [series]
            assert show["items"][0]["watch_state"] == "in_progress" and show["items"][0]["viewed_at"]
            api.fetch(f"/v1/items/{series}/watched", "PUT", dict(finished=True), code=204)
            assert browse(view="library", group="tv", filter="watched")["shelves"]["results"] == [series]
            api.login(guest)
            assert browse(view="detail", id=matrix)["detail"]["primary"]["action"] == "play"
            assert library(filter="watched")["total"] == 0 and library(filter="unwatched")["total"] == count
            api.fetch(f"/v1/browse?view=facets&field=year&library_id={private}", code=404)
            api.fetch("/v1/browse?view=library&role=actor", code=400)
            movie_sections(server, sql, api, films, matrix, eclair, beacon)
    print(f"Browse · {count:,} films · library contract passed", flush=True)


def movie_sections(server, sql, api, films, matrix, eclair, beacon):
    """Keep local destinations inside both the requested scope and current grants."""
    hidden = sql("SELECT md5('hidden-film')::uuid")
    sql("""INSERT INTO metadata_item(local_id,intent,original,payload,state,entity_id,language)
             VALUES(md5('hidden-film')::uuid::text,gen_random_uuid(),'{}','{}','ready',md5('hidden-entity')::uuid,'en');
           INSERT INTO metadata_snapshot(entity_id,language,actual_language,revision,edition)
             VALUES(md5('hidden-entity')::uuid,'en','en',1,'{"record":{"detail":{"kind":"movie"}}}');
           UPDATE metadata_display_link SET details=details || '{"clips":[{"id":"test"}]}'::jsonb
             || jsonb_build_object('related',jsonb_build_array(
               jsonb_build_object('id',md5('hidden-entity')::uuid),
               jsonb_build_object('id',md5('eclairentity')::uuid),
               jsonb_build_object('id',md5('beaconentity')::uuid),
               jsonb_build_object('id',md5('eclairentity')::uuid)))
             WHERE entity_id=md5('matrixentity')::uuid;
           INSERT INTO metadata_display_link(entity_id,language,actual_language,revision,details) VALUES
             (md5('hidden-entity')::uuid,'en','en',1,'{}');
           UPDATE metadata_display_link SET details=details || '{
             "collection":{"id":"tmdb:collection:2344","label":"The Matrix Collection"},
             "crew":[{"person":"d1","name":"Lana","job":"Director"}]}'::jsonb
             WHERE entity_id IN (md5('hidden-entity')::uuid,md5('eclairentity')::uuid);""")

    def page(**params):
        return api.fetch("/v1/browse?" + urlencode({k: v for k, v in params.items() if v is not None}))

    def check(library_id=None):
        data = page(view="detail", id=matrix, library_id=library_id)
        sections = {s["id"]: s for s in data["detail"]["sections"]}
        assert list(sections) == ["cast", "extras", "collection", "director", "related"]
        assert data["shelves"]["collection"] == [matrix, eclair]
        assert data["shelves"]["director"] == [eclair]
        assert data["shelves"]["related"] == [eclair, beacon]
        assert sections["director"]["title"] == "More from Lana"
        assert sections["collection"]["total"] == 2 and sections["director"]["total"] == 1
        assert hidden not in json.dumps(data)
        for key in ("director", "collection"):
            more = sections[key]["more"]
            assert more["library_id"] == library_id
            assert set(page(**more)["shelves"]["results"]) == {matrix, eclair}

    check()
    server.cli("user", "grant", "guest", "private")
    with_access = page(view="detail", id=matrix)
    assert with_access["shelves"]["related"] == [hidden, eclair, beacon]
    assert with_access["shelves"]["collection"] == [hidden, matrix, eclair]
    check(films)
    server.cli("user", "revoke", "guest", "private")
    check()
    sql("""UPDATE metadata_display_link SET details=details-'related' WHERE entity_id=md5('matrixentity')::uuid;
           UPDATE browse_item SET genres=ARRAY['Action'] WHERE id IN (md5('beacon')::uuid,md5('hidden-film')::uuid);""")
    assert page(view="detail", id=matrix)["shelves"]["related"] == [beacon]


if __name__=="__main__":
    with postgres(storage="3g") as (base, sql), tempfile.TemporaryDirectory() as path:
        server=Service("heya",base+"/postgres")
        server.cli("migrate")
        run(server,sql,Path(path))
        video(server, sql, Path(path), 50000 if int(os.environ.get("HEYA_BROWSE_TRACKS", "600")) >= 400000 else 6)

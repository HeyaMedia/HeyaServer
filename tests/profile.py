"""Verify profile synchronization against synthetic catalog data in disposable PostgreSQL."""
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
from hashlib import sha256
import json
from time import monotonic, time_ns
from urllib import error, parse, request
from uuid import UUID, uuid4

from client import API, account
from library import Service, eventually, postgres

PROFILE = "/v1/profile/"


def catalog(sql):
    libraries = {
        "video": "tv", "music": "music", "second": "music",
        "reading": "books", "spoken": "audiobooks",
    }
    ids = {name: str(uuid4()) for name in libraries}
    for name, kind in libraries.items():
        sql(f"INSERT INTO library(id,name,kind,root_path) VALUES ('{ids[name]}','{name}',"
            f"'{kind}','/synthetic/{name}')")

    def item(name, library, kind, parent=None):
        ids[name] = str(uuid4())
        parent_value = f"'{ids[parent]}'" if parent else "NULL"
        sql(f"INSERT INTO media_item(id,library_id,key,title,kind,parent_id,ids) VALUES "
            f"('{ids[name]}','{ids[library]}','{name}','{name}','{kind}',{parent_value},'{{}}')")

    for library in ("music", "second"):
        artist, album, track = (library + "_" + kind for kind in ("artist", "album", "track"))
        item(artist, library, "artist")
        item(album, library, "album", artist)
        item(track, library, "track", album)
        ids[library + "_song"] = "/".join(ids[key] for key in (artist, album, track))
    item("series", "video", "tv")
    item("season", "video", "season", "series")
    item("episode", "video", "episode", "season")
    item("movie", "video", "movie")
    item("book", "reading", "book")
    item("audiobook", "spoken", "audiobook")
    item("other_book", "spoken", "audiobook")
    item("podcast", "spoken", "podcast")
    item("podcast_episode", "spoken", "episode", "podcast")
    ids["chapter"] = str(uuid4())
    sql(f"INSERT INTO library_file(id,library_id,path,class,size_bytes,modified_ns,stamp,revision,probe) "
        f"VALUES ('{ids['chapter']}','{ids['spoken']}','chapter.mp3','primary',100,0,'synthetic','','{{}}')")
    sql(f"INSERT INTO media_source VALUES ('{ids['audiobook']}','{ids['chapter']}',1)")
    return ids


def read(api, section, **query):
    suffix = "?" + parse.urlencode(query) if query else ""
    return api.fetch(PROFILE + section + suffix)


def change(api, section, revision, set_entries=None, remove=(), code=200):
    return api.fetch(PROFILE + section, "PATCH",
                     dict(revision=revision, set=set_entries or {}, remove=list(remove)), code=code)


def entries(api, section):
    return read(api, section)["entries"]


def create(api, section, set_entries):
    result = change(api, section, "0", set_entries)
    assert result == {"revision": "1"}, result
    assert entries(api, section) == set_entries


def concurrent_status(api, revision, settings):
    data = json.dumps(dict(revision=revision, set=settings)).encode()
    req = request.Request(api.base + PROFILE + "preferences", data=data, method="PATCH",
                          headers={**api.auth, "Content-Type": "application/json"})
    try:
        response = request.urlopen(req, timeout=10)
    except error.HTTPError as ex:
        response = ex
    with response:
        return response.status


def device_sessions(sql, guest, alice, device, bob, credentials, chapter):
    endpoint = "/v1/sessions"
    guest.fetch(endpoint, code=401)
    phone, expired = API(alice.base), API(alice.base)
    phone.login({**credentials, "client_name": "Phone"})
    expired.login({**credentials, "client_name": "Expired"})
    expired_id = next(row["id"] for row in expired.fetch(endpoint) if row["current"])
    sql(f"UPDATE login_session SET expires_at = now() - interval '1 minute' WHERE id = '{expired_id}'")
    expired.fetch(endpoint, code=401)

    sessions = alice.fetch(endpoint)
    assert len(sessions) == 3
    expected = {"id", "client_name", "current", "created_at", "last_seen_at", "expires_at", "valid_tickets"}
    for row in sessions:
        assert set(row) == expected
        assert row["valid_tickets"] == 0
        assert datetime.fromisoformat(row["created_at"].replace("Z", "+00:00")) < datetime.fromisoformat(
            row["expires_at"].replace("Z", "+00:00"))
    assert [row["client_name"] for row in sessions] == ["Phone", "A device with an arbitrary name", None]
    alice_id = next(row["id"] for row in sessions if row["current"])
    device_id = next(row["id"] for row in device.fetch(endpoint) if row["current"])
    phone_id = next(row["id"] for row in phone.fetch(endpoint) if row["current"])
    assert len({alice_id, device_id, phone_id}) == 3
    [bob_session] = bob.fetch(endpoint)
    assert bob_session["current"] and bob_session["id"] not in {alice_id, device_id, phone_id}
    alice.fetch(f"{endpoint}/{bob_session['id']}", "DELETE", code=404)
    bob.fetch(f"{endpoint}/{phone_id}", "DELETE", code=404)
    guest.fetch(f"{endpoint}/{phone_id}", "DELETE", code=401)
    alice.fetch(f"{endpoint}/{uuid4()}", "DELETE", code=404)
    assert phone.fetch("/v1/sessions/current")["username"] == "alice-profile"

    ticket_path = f"/v1/files/{chapter}/ticket"
    phone.fetch(ticket_path, "POST")
    sql(f"UPDATE file_ticket t SET expires_at = now() - interval '1 minute' FROM login_session s "
        f"WHERE t.session_digest = s.digest AND s.id = '{phone_id}'")
    active_ticket = phone.fetch(ticket_path, "POST")["url"]
    alice.fetch(ticket_path, "POST")
    counts = {row["id"]: row["valid_tickets"] for row in alice.fetch(endpoint)}
    assert counts == {alice_id: 1, device_id: 0, phone_id: 1}
    alice.fetch(f"{endpoint}/{phone_id}", "DELETE", code=204)
    alice.fetch(f"{endpoint}/{phone_id}", "DELETE", code=404)
    phone.fetch(endpoint, code=401)
    guest.fetch(active_ticket, code=404)
    assert sql("SELECT count(*) FROM file_ticket") == "1"
    assert {row["id"] for row in alice.fetch(endpoint)} == {alice_id, device_id}
    assert bob.fetch(endpoint) == [bob_session]

    device.fetch(f"{endpoint}/{device_id}", "DELETE", code=204)
    device.fetch(endpoint, code=401)
    assert [row["id"] for row in alice.fetch(endpoint)] == [alice_id]
    device.login({**credentials, "client_name": "A device with an arbitrary name"})


def named_lists(server, sql, alice, device, bob, ids):
    movie, book, audio = (ids[k] for k in ("movie", "book", "audiobook"))
    weekend = {"weekend": {"name": "Weekend", "items": [movie, book, audio]}}
    assert read(alice, "lists") == dict(revision="0", entries={}, next=None)
    create(alice, "lists", weekend)
    assert entries(device, "lists") == weekend
    assert entries(bob, "lists") == {}
    change(bob, "lists", "0", weekend, code=404)
    create(bob, "lists", {"weekend": {"name": "Artists", "items": [ids["music_artist"]]}})
    change(alice, "lists", "1", {"bad key": weekend["weekend"]}, code=400)
    change(alice, "lists", "1", {"weekend": {"name": "", "items": []}}, code=400)
    change(alice, "lists", "1", {"weekend": {"name": "Too many", "items": [movie] * 501}}, code=400)
    change(alice, "lists", "1", {"weekend": {"name": "Composite", "items": [ids["music_song"]]}}, code=400)
    change(alice, "lists", "1", {"weekend": {"name": "Song", "items": [ids["music_track"]]}}, code=404)
    assert entries(alice, "lists") == weekend

    server.cli("user", "revoke", "alice-profile", "reading")
    assert entries(device, "lists") == {"weekend": {"name": "Weekend", "items": [movie, audio]}}
    changed = {"weekend": {"name": "Next weekend", "items": [audio, movie]}}
    assert change(device, "lists", "1", changed) == {"revision": "2"}
    change(alice, "lists", "1", weekend, code=409)
    assert entries(alice, "lists") == changed
    row = sql("SELECT e.value FROM profile_entry e JOIN account a ON a.id=e.account_id "
              "WHERE a.username='alice-profile' AND e.section='lists' AND e.key='weekend'")
    assert json.loads(row) == {"name": "Next weekend", "items": [audio, book, movie]}
    server.cli("user", "grant", "alice-profile", "reading")
    assert entries(device, "lists") == {"weekend": {"name": "Next weekend", "items": [audio, book, movie]}}
    assert change(alice, "lists", "2", {"temporary": {"name": "Temporary", "items": []}}) == {"revision": "3"}
    assert change(alice, "lists", "3", remove=["temporary"]) == {"revision": "4"}


def run(server, sql, ids):
    credentials = account(server, "alice-profile", "video")
    other_credentials = account(server, "bob-profile", "music")
    for library in ("music", "reading", "spoken"):
        server.cli("user", "grant", credentials["username"], library)
    with server.run("serve") as url:
        guest, alice, device, bob = (API(url) for _ in range(4))
        guest.fetch(PROFILE + "saved", code=401)
        guest.fetch(PROFILE + "history", code=401)
        alice.login(credentials)
        device.login({**credentials, "client_name": "A device with an arbitrary name"})
        bob.login(other_credentials)
        device_sessions(sql, guest, alice, device, bob, credentials, ids["chapter"])
        assert read(alice, "preferences") == dict(revision="0", entries={}, next=None)
        create(alice, "preferences", {"ambient": False, "homeRows": [{"id": "movies", "shown": True}],
                                      "accent": "blue", "surface": "midnight", "reduceTransparency": True,
                                      "corners": "square", "motion": "reduced"})
        change(device, "preferences", "1", {"surface": "unknown"}, code=400)
        assert entries(device, "preferences") == entries(alice, "preferences")
        assert entries(bob, "preferences") == {}
        assert change(device, "preferences", "0", {"ambient": True}, code=409) == {"code": "conflict"}
        change(device, "preferences", "1", {"token": "synthetic-token"}, code=400)
        change(device, "preferences", "1", {"homeRows": [{"id": "movies", "shown": True, "extra": True}]}, code=400)
        with ThreadPoolExecutor(max_workers=2) as pool:
            updates = [
                pool.submit(concurrent_status, alice, "1", {"textScale": 1.15}),
                pool.submit(concurrent_status, device, "1", {"compactGrid": True}),
            ]
            assert sorted(update.result() for update in updates) == [200, 409]
        assert read(alice, "preferences")["revision"] == "2"
        assert change(alice, "preferences", "2", {"ambient": False}) == {"revision": "2"}
        assert change(alice, "preferences", "2", remove=["ambient"]) == {"revision": "3"}
        assert "ambient" not in entries(device, "preferences")
        create(bob, "preferences", {"ambient": True})

        movie, book = ids["movie"], ids["book"]
        create(alice, "saved", {movie: True, book: True})
        change(bob, "saved", "0", {movie: True}, code=404)
        change(alice, "saved", "1", {"fixture-movie": True}, code=400)
        page = read(alice, "saved", limit=1)
        assert len(page["entries"]) == 1 and page["next"] not in ids.values()
        tail = read(device, "saved", after=page["next"], revision=page["revision"], limit=1)
        assert {**page["entries"], **tail["entries"]} == {movie: True, book: True}
        assert tail["next"] is None
        change(alice, "saved", "1", remove=[movie])
        device.fetch(PROFILE + "saved?" + parse.urlencode(
            dict(after=page["next"], revision=page["revision"])), code=409)
        device.fetch(PROFILE + "saved?after=" + page["next"], code=400)
        named_lists(server, sql, alice, device, bob, ids)

        song, outside = ids["music_song"], ids["second_song"]
        forged = "/".join((ids["music_artist"], ids["music_album"], ids["second_track"]))
        change(alice, "loved", "0", {song: True, forged: True}, code=404)
        assert read(alice, "loved")["revision"] == "0" and not entries(alice, "loved")
        create(alice, "loved", {song: True})
        create(alice, "reactions", {song: -1})
        change(alice, "reactions", "1", {song: 0}, code=400)
        assert not entries(bob, "loved") and not entries(bob, "reactions")
        assert sql(f"SELECT item_id FROM profile_entry WHERE section='loved' AND key='{song}'") == ids["music_track"]
        change(alice, "playlists", "0", {"mix": {"name": "Mix", "tracks": [outside]}}, code=404)

        chapter, audiobook = ids["chapter"], ids["audiobook"]
        episode = ids["series"] + "/" + ids["episode"]
        mark = dict(parent=audiobook, item=chapter, title="Chapter one", at=12)
        mark_id = chapter + "@12"
        change(alice, "audio_bookmarks", "0", {mark_id: {**mark, "parent": ids["other_book"]}}, code=404)
        create(alice, "audio_bookmarks", {mark_id: mark})
        create(alice, "book_bookmarks", {book: [{"at": 3.25, "label": "Chapter 4"}]})
        create(alice, "subscriptions", {ids["podcast"]: True})
        change(alice, "subscriptions", "1", {audiobook: True}, code=404)

        server.cli("user", "grant", "alice-profile", "second")
        change(alice, "loved", "1", {forged: True}, code=404)
        change(alice, "loved", "1", {outside: True})
        create(alice, "playlists", {"mix": {"name": "Mix", "tracks": [song, outside]}})
        create(alice, "queue", {"active": {"items": [outside, song, episode, chapter], "index": 1}})
        change(alice, "queue", "1", {"active": {"items": [song], "index": 1}}, code=400)
        change(alice, "queue", "1", {"active": {"items": [movie + "/" + ids["episode"]], "index": 0}}, code=404)

        for item, ms, finished in ((ids["music_track"], 2500, False),
                                   (ids["second_track"], 1000, True), (movie, 2500, False),
                                   (audiobook, 0, False)):
            alice.fetch(f"/v1/items/{item}/progress", "PUT",
                        dict(position=ms, unit="ms", finished=finished), code=204)
        recent = read(device, "history", limit=1)
        assert recent["entries"][0]["id"] == ids["second_track"] and recent["entries"][0]["finished"]
        history = read(device, "history", before=recent["next"], limit=1)
        assert history["next"] is None
        assert history["entries"][0]["id"] == ids["music_track"]
        assert not read(bob, "history")["entries"]

        server.cli("user", "revoke", "alice-profile", "second")
        assert entries(device, "loved") == {song: True}
        assert entries(device, "playlists") == {"mix": {"name": "Mix", "tracks": [song]}}
        assert entries(device, "queue") == {"active": {"items": [song, episode, chapter], "index": 0}}
        assert [row["id"] for row in read(device, "history")["entries"]] == [ids["music_track"]]
        change(device, "playlists", "1", {"mix": {"name": "Renamed", "tracks": [song]}})
        server.cli("user", "grant", "alice-profile", "second")
        assert entries(alice, "playlists") == {"mix": {"name": "Renamed", "tracks": [song, outside]}}
        server.cli("user", "revoke", "alice-profile", "spoken")
        assert entries(device, "audio_bookmarks") == {} and entries(device, "subscriptions") == {}
        assert chapter not in json.dumps(entries(device, "queue"))
        server.cli("user", "grant", "alice-profile", "spoken")
        sql(f"UPDATE library_file SET retired = true WHERE id = '{chapter}'")
        assert not entries(device, "audio_bookmarks")
        assert chapter not in json.dumps(entries(device, "queue"))
        alice.fetch("/v1/sessions/current", "DELETE", code=204)
        alice.fetch(PROFILE + "preferences", code=401)
        assert entries(device, "reactions") == {song: -1}

    with server.run("serve") as url:
        relaunched = API(url)
        relaunched.login(credentials)
        assert entries(relaunched, "reactions") == {song: -1}
        assert entries(relaunched, "book_bookmarks") == {book: [{"at": 3.25, "label": "Chapter 4"}]}
        assert entries(relaunched, "lists") == {
            "weekend": {"name": "Next weekend", "items": [ids["audiobook"], book, movie]},
        }


def feed_bookmarks(server, sql, ids):
    owner = account(server, "bookmark-owner", "spoken")
    other = account(server, "bookmark-other", "spoken")
    show, episode, unrelated = (str(uuid4()) for _ in range(3))
    sql(f"""
        INSERT INTO listen_podcast(id,account_id,feed_url,title,publisher,summary)
        SELECT '{show}',id,'https://8.8.8.8/feed.xml','Test podcast','Publisher','Summary'
        FROM account WHERE username='bookmark-owner';
        INSERT INTO listen_episode(id,podcast_id,source_key,title,summary,audio_url,ordinal)
        VALUES ('{episode}','{show}','first','Episode one','','https://8.8.8.8/one.mp3',0);
    """)
    with server.run("serve") as url:
        alice, bob = API(url), API(url)
        alice.login(owner)
        bob.login(other)
        [source] = alice.fetch(f"/v1/podcasts/{show}/episodes")["items"]
        assert source["id"] == episode
        key = episode + "@12"
        mark = dict(parent=show, item=episode, title=source["title"], at=12)
        assert change(alice, "audio_bookmarks", "0", {key: mark}) == {"revision": "1"}
        assert entries(alice, "audio_bookmarks") == {key: mark}
        change(bob, "audio_bookmarks", "0", {key: mark}, code=404)
        change(alice, "audio_bookmarks", "1", {key: {**mark, "parent": unrelated}}, code=404)
        catalog_episode = ids["podcast_episode"]
        catalog_mark = dict(parent=ids["podcast"], item=catalog_episode, title="Local podcast", at=12)
        assert change(alice, "audio_bookmarks", "1", {catalog_episode + "@12": catalog_mark}) == {"revision": "2"}
        alice.fetch(f"/v1/podcasts/{show}", "DELETE", code=204)
        assert entries(alice, "audio_bookmarks") == {catalog_episode + "@12": catalog_mark}


def op_id(ms=None):
    ms = time_ns() // 1_000_000 if ms is None else ms
    bits = (ms << 80) | (7 << 76) | (uuid4().int & ((1 << 76) - 1))
    return str(UUID(int=bits))


def without_time(value):
    response = value.copy()
    assert datetime.fromisoformat(response.pop("server_time").replace("Z", "+00:00")).tzinfo
    return response


def send_operation(api, section, body, code=200):
    return without_time(api.fetch(PROFILE + section + "/ops", "POST", body, code=code))


def operation(api, section, op, *, code=200, **fields):
    return send_operation(api, section, {"op_id": op_id(), "op": op, **fields}, code)


def feed(api, cursor=None, **options):
    suffix = "?" + parse.urlencode({"since": cursor}) if cursor is not None else ""
    return without_time(api.fetch(PROFILE + "changes" + suffix, **options))


def operation_contract(server, sql, ids):
    owner = account(server, "operation-owner", "video")
    other = account(server, "operation-other", "video")
    for library in ("music", "second", "reading"):
        server.cli("user", "grant", owner["username"], library)
    movie, book, series = (ids[k] for k in ("movie", "book", "series"))
    song, track = ids["music_song"], ids["music_track"]
    outside = ids["second_track"]
    with server.run("serve") as url:
        alice, device, bob = API(url), API(url), API(url)
        for api, credential in ((alice, owner), (device, owner), (bob, other)):
            api.login(credential)
        with ThreadPoolExecutor(max_workers=2) as pool:
            initial, parallel = pool.map(feed, (alice, alice))
        assert initial == parallel
        assert sql("SELECT count(*) FROM profile_cursor c JOIN account a ON a.id=c.account_id "
                   "WHERE a.username='operation-owner'") == "1"
        assert set(initial["sections"]) == {
            "preferences", "saved", "loved", "reactions", "playlists", "lists",
            "book_bookmarks", "audio_bookmarks", "subscriptions", "queue",
        }
        cursor = initial["cursor"]
        assert feed(device, cursor) == {"cursor": cursor, "sections": {}}
        feed(bob, cursor, code=410)
        error_clock(sql, url, alice)

        endpoint = PROFILE + "lists/ops"
        create_input = dict(op_id=op_id(), op="create", name="  Weekend  ", items=[movie, movie])
        req = request.Request(url + endpoint, method="POST", data=json.dumps(create_input).encode(),
                              headers={**alice.auth, "Content-Type": "application/json"})
        with request.urlopen(req, timeout=10) as response:
            assert response.status == 200
        created = send_operation(device, "lists", create_input)
        key = created["id"]
        assert created["applied_revision"] == "1"
        assert created["entry"] == dict(name="Weekend", items=[movie], count=1)
        assert created["state"]["entries"] == {key: created["entry"]}
        assert send_operation(device, "lists", {**create_input, "name": "Other"}, 409) == {
            "code": "op_id_reused",
        }
        other_created = send_operation(bob, "lists", create_input)
        assert other_created["id"] != key and key not in other_created["state"]["entries"]

        for invalid_name in (" My LiSt ", "x" * 81, "a\x01b", "  "):
            assert operation(alice, "lists", "create", name=invalid_name, code=400)["code"] == "invalid_name"
        assert operation(device, "lists", "create", name="WEEKEND", code=409)["code"] == "name_taken"
        with ThreadPoolExecutor(max_workers=2) as pool:
            edits = [pool.submit(operation, api, "lists", "add", id=key, items=[item])
                     for api, item in ((alice, book), (device, series))]
            assert {edit.result()["applied_revision"] for edit in edits} == {"2", "3"}
        alice.fetch("/v1/sessions/current", "DELETE", code=204)
        send_operation(alice, "lists", create_input, 401)
        feed(alice, cursor, code=401)
        alice.login(owner)
        changed = feed(alice, cursor)
        assert set(changed["sections"]) == {"lists"}
        assert changed["sections"]["lists"]["entries"][key]["count"] == 3
        assert set(changed["sections"]["lists"]["entries"][key]["items"]) == {movie, book, series}
        assert changed["sections"]["lists"]["revision"] == "3"
        cursor = changed["cursor"]
        removed = operation(device, "lists", "remove", id=key, item=series)
        assert not removed["unchanged"]
        assert operation(alice, "lists", "remove", id=key, item=series)["unchanged"]
        conflict = operation(alice, "lists", "move", id=key, item=movie, before=series, code=409)
        assert conflict["reason"] == "target_changed" and conflict["entry"]["items"] == [movie, book]
        assert conflict["state"]["revision"] == "4"
        strict = operation(alice, "lists", "delete", id=key, expected_revision="3", code=409)
        assert strict["reason"] == "revision_changed" and strict["entry"] == conflict["entry"]
        assert operation(alice, "lists", "delete", id=key, code=400)["code"] == "invalid_input"
        assert operation(alice, "lists", "move", id=key, item=book, before=movie)["entry"]["items"] == [book, movie]
        server.cli("user", "revoke", owner["username"], "reading")
        feed(device, cursor, code=410)
        assert read(device, "lists", format="operations")["entries"][key] == {
            "name": "Weekend", "items": [movie], "count": 1,
        }
        server.cli("user", "grant", owner["username"], "reading")
        assert read(device, "lists", format="operations")["entries"][key]["items"] == [book, movie]

        assert operation(alice, "playlists", "create", name=" Loved Songs ", code=400)["code"] == "invalid_name"
        playlist = operation(alice, "playlists", "create", items=[song, track, outside])
        assert playlist["entry"] == dict(name="New playlist 1", tracks=[track, outside], count=2)
        assert operation(alice, "playlists", "rename", id=playlist["id"], name=" Evening ")["entry"]["name"] == "Evening"
        legacy = {"legacy": {"name": "Legacy aliases", "tracks": [song, outside, track]}}
        assert change(device, "playlists", "2", legacy)["revision"] == "3"
        assert alice.fetch("/v1/browse?view=playlist&list=legacy")["shelves"]["results"] == [track, outside]
        removed = operation(device, "playlists", "delete", id="legacy", expected_revision="3")
        assert removed["entry"] is None and "legacy" not in removed["state"]["entries"]
        create(alice, "loved", {song: True, track: True, outside: True})
        loved = read(alice, "loved", format="operations", limit=1)
        assert loved["count"] == 2 and len(loved["order"]) == 1 and loved["next"]
        tail = read(device, "loved", format="operations", after=loved["next"], revision=loved["revision"], limit=1)
        assert set(loved["order"] + tail["order"]) == {track, outside} and tail["next"] is None
        assert alice.fetch("/v1/browse?view=playlist&list=loved")["shelves"]["results"] == loved["order"] + tail["order"]
        loved = operation(alice, "loved", "remove", item=track)["state"]
        assert loved["entries"] == {outside: True} and loved["count"] == 1
        assert operation(alice, "loved", "add", items=[track, song])["state"]["count"] == 2

        queue_contract(alice, device, ids)
        cursor = feed(alice)["cursor"]
        pending = dict(op_id=op_id(), op="select", item=outside)
        selected = send_operation(alice, "queue", pending)
        assert selected["state"]["entries"]["active"]["items"][selected["state"]["entries"]["active"]["index"]] == outside
        server.cli("user", "revoke", owner["username"], "second")
        assert feed(device, cursor, code=410)["code"] == "stale_cursor"
        current = feed(device)
        assert outside not in json.dumps(current)
        queue = current["sections"]["queue"]["entries"]["active"]
        assert queue == dict(items=[track, movie, ids["episode"]], index=1, count=3)
        assert current["sections"]["playlists"]["entries"][playlist["id"]]["count"] == 1
        assert current["sections"]["loved"]["count"] == 1
        replay = send_operation(device, "queue", pending)
        assert replay["applied_revision"] == selected["applied_revision"]
        assert outside not in json.dumps(replay)
        conflict = operation(device, "playlists", "move", id=playlist["id"], item=outside, code=409)
        assert conflict["reason"] == "target_changed" and outside not in json.dumps(conflict)
        assert operation(device, "queue", "select", item=outside, code=409) == operation(
            device, "queue", "select", item=str(uuid4()), code=409)
        conflict = operation(device, "queue", "insert_next", items=[movie], expected_current=outside, code=409)
        assert conflict["reason"] == "target_changed" and outside not in json.dumps(conflict)
        hidden_references(device, ids, key, playlist["id"], queue["items"][queue["index"]])
        server.cli("user", "grant", owner["username"], "second")
        feed(device, current["cursor"], code=410)
        current = feed(alice)
        assert current["sections"]["playlists"]["entries"][playlist["id"]]["count"] == 2
        sql(f"UPDATE media_item SET available=false WHERE id='{outside}'")
        feed(device, current["cursor"], code=410)
        current = feed(device)
        assert outside not in json.dumps(current)
        sql(f"UPDATE media_item SET available=true WHERE id='{outside}'")
        feed(device, current["cursor"], code=410)
        current = feed(device)
        cursor = current["cursor"]
        stored = sql("SELECT count(*) FROM profile_cursor")
        assert feed(alice, cursor) == {"cursor": cursor, "sections": {}}
        assert sql("SELECT count(*) FROM profile_cursor") == stored
        change(device, "preferences", "0", {"ambient": True})
        assert feed(alice, cursor)["sections"] == {
            "preferences": dict(revision="1", entries={"ambient": True}, next=None),
        }
        sql(f"UPDATE profile_cursor SET expires_at=now() WHERE cursor='{cursor}'")
        feed(alice, cursor, code=410)
        queue_visibility(server, alice, device, ids, owner["username"])
        visible_limit(server, sql, device, ids, owner["username"])
        retention_contract(sql, alice, device, ids)
        cursor_retention(sql, alice, owner)
        unshuffle_contract(server, alice, device, ids, owner["username"])


def queue_contract(alice, device, ids):
    track, outside, movie, episode = (ids[k] for k in ("music_track", "second_track", "movie", "episode"))

    def active(result):
        return result["state"]["entries"]["active"]

    assert active(operation(alice, "queue", "insert_next", items=[track], expected_current=None))["index"] == 0
    assert active(operation(device, "queue", "append", items=[outside, track, movie]))["items"] == [track, outside, movie]
    assert active(operation(alice, "queue", "move", item=movie, before=outside))["items"] == [track, movie, outside]
    next_result = operation(alice, "queue", "insert_next", items=[outside, episode], expected_current=track)
    assert active(next_result)["items"] == [track, outside, episode, movie]
    select = dict(op="select", op_id=op_id(), item=outside)
    first = send_operation(alice, "queue", select)
    operation(device, "queue", "select", item=episode)
    replay = send_operation(device, "queue", select)
    assert replay["applied_revision"] == first["applied_revision"] and active(replay)["index"] == 2
    conflict = operation(alice, "queue", "clear_upcoming", expected_current=track, code=409)
    assert conflict["reason"] == "target_changed"
    assert operation(alice, "queue", "shuffle_upcoming", expected_current=track, code=409)["reason"] == "target_changed"
    assert operation(alice, "queue", "move", item=track, code=409)["reason"] == "target_changed"
    assert operation(alice, "queue", "move", item=movie, before=episode, code=409)["reason"] == "target_changed"
    assert operation(alice, "queue", "remove", item=episode, code=409)["reason"] == "target_changed"
    assert active(operation(alice, "queue", "clear_upcoming", expected_current=episode))["items"] == [track, outside, episode]
    assert active(operation(device, "queue", "remove", item=outside))["index"] == 1
    current = read(alice, "queue", format="operations")["revision"]
    assert operation(alice, "queue", "replace", items=[], index=0, code=400)["code"] == "invalid_input"
    assert operation(alice, "queue", "replace", items=[], index=0, expected_revision="0", code=409)["reason"] == "revision_changed"
    assert active(operation(alice, "queue", "replace", items=[track, track, outside, movie, episode],
                            index=1, expected_revision=current))["index"] == 0
    shuffle = dict(op="shuffle_upcoming", op_id=op_id(), expected_current=track, seed=3)
    shuffled = send_operation(alice, "queue", shuffle)
    assert active(shuffled)["items"][0] == track and set(active(shuffled)["items"][1:]) == {outside, movie, episode}
    moved = operation(device, "queue", "move", item=active(shuffled)["items"][-1], before=active(shuffled)["items"][1])
    replay = send_operation(device, "queue", shuffle)
    assert replay["applied_revision"] == shuffled["applied_revision"] and active(replay) == active(moved)
    state = operation(device, "queue", "replace", items=[track, outside, movie, episode], index=0,
                      expected_revision=replay["state"]["revision"])
    assert active(state)["count"] == 4
    alice.fetch(f"/v1/items/{track}/progress", "PUT", dict(position=1200, unit="ms", finished=False), code=204)
    assert read(device, "queue", format="operations")["revision"] == state["applied_revision"]


def unshuffle_contract(server, alice, device, ids, username):
    track, outside, movie, episode, current, other, podcast_episode = (
        ids[key] for key in ("music_track", "second_track", "movie", "episode", "audiobook", "other_book", "podcast_episode")
    )
    server.cli("user", "grant", username, "spoken")

    def replace(items):
        revision = read(alice, "queue", format="operations")["revision"]
        return operation(alice, "queue", "replace", items=items, index=0, expected_revision=revision,
                         purpose="album_playback")

    def active(result):
        return result["state"]["entries"]["active"]

    def queue(items, index=0):
        return dict(items=items, index=index, count=len(items), purpose="album_playback")

    def shuffle(expected_current, seed=3):
        return operation(alice, "queue", "shuffle_upcoming", expected_current=expected_current, seed=seed)

    def unshuffle(expected_current, code=200):
        return operation(alice, "queue", "unshuffle_upcoming", expected_current=expected_current, code=code)

    original = [current, movie, track, episode]
    replaced = replace(original)
    untouched = unshuffle(current)
    assert untouched["unchanged"] and untouched["applied_revision"] == replaced["applied_revision"]
    shuffled = shuffle(current)
    for api in (alice, device):
        assert read(api, "queue", format="operations")["entries"]["active"] == active(shuffled)
        assert entries(api, "queue")["active"] == dict(items=active(shuffled)["items"], index=0, purpose="album_playback")
    cursors = [feed(api)["cursor"] for api in (alice, device)]
    operation(device, "queue", "append", items=[outside, other])
    operation(alice, "queue", "insert_next", expected_current=current, items=[podcast_episode, track])
    operation(device, "queue", "move", item=other, before=outside)
    operation(alice, "queue", "remove", item=episode)
    assert unshuffle(movie, code=409)["reason"] == "target_changed"
    request = dict(op_id=op_id(), op="unshuffle_upcoming", expected_current=current)
    restored = send_operation(alice, "queue", request)
    assert active(restored) == queue([current, movie, track, outside, other, podcast_episode])
    assert not restored["unchanged"]
    for api, cursor in zip((alice, device), cursors, strict=True):
        assert feed(api, cursor)["sections"]["queue"] == restored["state"]

    moved = operation(device, "queue", "move", item=podcast_episode, before=movie)
    replay = send_operation(device, "queue", request)
    assert replay["applied_revision"] == restored["applied_revision"] and active(replay) == active(moved)
    fresh = unshuffle(current)
    assert fresh["unchanged"] and active(fresh) == active(moved)

    # Selecting the next item changes the revision, but the current guard still works.
    replace(original)
    shuffled_items = active(shuffle(current))["items"]
    recorded = [current] + shuffled_items[1:][::-1]
    replace(recorded)
    assert active(shuffle(current))["items"] == shuffled_items
    playing = shuffled_items[1]
    operation(device, "queue", "select", item=playing)
    expected = [current, playing] + [item for item in recorded[1:] if item != playing]
    assert active(unshuffle(playing)) == queue(expected, index=1)

    # Removing a member that was before a hidden member must not shift the latter
    # behind another original member when the list is restored.
    replace([current, movie, outside, track, episode])
    server.cli("user", "revoke", username, "second")
    assert outside not in json.dumps(shuffle(current))
    operation(device, "queue", "remove", item=movie)
    assert active(unshuffle(current)) == queue([current, track, episode])
    server.cli("user", "grant", username, "second")
    assert read(device, "queue", format="operations")["entries"]["active"] == queue([current, outside, track, episode])

    # A fresh shuffle replaces the recorded order, while a clear or replace ends it.
    before_second = active(shuffle(current))["items"]
    shuffle(current, seed=4)
    assert active(unshuffle(current)) == queue(before_second)
    shuffle(current)
    replace([current, episode, movie])
    assert unshuffle(current)["unchanged"]
    shuffle(current)
    operation(device, "queue", "clear_upcoming", expected_current=current)
    operation(device, "queue", "append", items=[movie])
    operation(alice, "queue", "insert_next", expected_current=current, items=[episode])
    after_clear = unshuffle(current)
    assert after_clear["unchanged"] and active(after_clear) == queue([current, episode, movie])


def hidden_references(api, ids, list_id, playlist_id, current):
    track, hidden_track, hidden_title = (ids[k] for k in ("music_track", "second_track", "second_artist"))
    missing = str(uuid4())
    revision = read(api, "queue", format="operations")["revision"]
    cases = (
        ("lists", "create", "items", [hidden_title], [missing], 404, dict(name="Hidden check")),
        ("lists", "add", "items", [hidden_title], [missing], 404, dict(id=list_id)),
        ("lists", "remove", "item", hidden_title, missing, 200, dict(id=list_id)),
        ("lists", "move", "item", hidden_title, missing, 409, dict(id=list_id)),
        ("lists", "move", "before", hidden_title, missing, 409, dict(id=list_id, item=ids["movie"])),
        ("playlists", "create", "items", [hidden_track], [missing], 404, dict(name="Hidden check")),
        ("playlists", "add", "items", [hidden_track], [missing], 404, dict(id=playlist_id)),
        ("playlists", "add", "before", hidden_track, missing, 409, dict(id=playlist_id, items=[track])),
        ("playlists", "remove", "item", hidden_track, missing, 200, dict(id=playlist_id)),
        ("playlists", "move", "item", hidden_track, missing, 409, dict(id=playlist_id)),
        ("playlists", "move", "before", hidden_track, missing, 409, dict(id=playlist_id, item=track)),
        ("loved", "add", "items", [hidden_track], [missing], 404, {}),
        ("loved", "remove", "item", hidden_track, missing, 200, {}),
        ("queue", "append", "items", [hidden_track], [missing], 404, {}),
        ("queue", "insert_next", "items", [hidden_track], [missing], 404, dict(expected_current=current)),
        ("queue", "insert_next", "expected_current", hidden_track, missing, 409, dict(items=[track])),
        ("queue", "move", "item", hidden_track, missing, 409, {}),
        ("queue", "move", "before", hidden_track, missing, 409, dict(item=ids["episode"])),
        ("queue", "remove", "item", hidden_track, missing, 200, {}),
        ("queue", "select", "item", hidden_track, missing, 409, {}),
        ("queue", "clear_upcoming", "expected_current", hidden_track, missing, 409, {}),
        ("queue", "shuffle_upcoming", "expected_current", hidden_track, missing, 409, {}),
        ("queue", "unshuffle_upcoming", "expected_current", hidden_track, missing, 409, {}),
        ("queue", "replace", "items", [hidden_track], [missing], 404, dict(index=0, expected_revision=revision)),
    )
    for section, op, field, hidden, absent, status, fields in cases:
        hidden_response = operation(api, section, op, code=status, **fields, **{field: hidden})
        absent_response = operation(api, section, op, code=status, **fields, **{field: absent})
        assert hidden_response == absent_response, (section, op, field, hidden_response, absent_response)
        if status == 200:
            assert hidden_response["unchanged"]


def queue_visibility(server, alice, device, ids, username):
    track, outside, movie, episode = (ids[k] for k in ("music_track", "second_track", "movie", "episode"))

    def replace(items, index=0, **extra):
        revision = read(alice, "queue", format="operations")["revision"]
        return operation(alice, "queue", "replace", items=items, index=index, expected_revision=revision, **extra)

    def active(api):
        return read(api, "queue", format="operations")["entries"]["active"]

    replace([track, movie, outside], index=2, purpose="album_playback")
    server.cli("user", "revoke", username, "second")
    assert active(device) == dict(items=[track, movie], index=1, count=2, purpose="album_playback")
    revision = read(device, "queue", format="operations")["revision"]
    for op, fields in (("clear_upcoming", dict(expected_current=movie)), ("select", dict(item=movie))):
        answer = operation(device, "queue", op, **fields)
        assert answer["unchanged"] and answer["applied_revision"] == revision
    operation(device, "queue", "insert_next", items=[episode], expected_current=movie)
    assert active(device) == dict(items=[track, movie, episode], index=1, count=3, purpose="album_playback")
    server.cli("user", "grant", username, "second")
    assert active(device) == dict(items=[track, outside, movie, episode], index=2, count=4,
                                  purpose="album_playback")

    replace([outside, movie, episode])
    server.cli("user", "revoke", username, "second")
    assert active(device) == dict(items=[movie, episode], index=0, count=2)
    operation(device, "queue", "select", item=episode)
    operation(device, "queue", "insert_next", items=[track], expected_current=episode)
    assert active(device) == dict(items=[movie, episode, track], index=1, count=3)
    server.cli("user", "grant", username, "second")
    assert active(device) == dict(items=[outside, movie, episode, track], index=2, count=4)

    replace([outside])
    server.cli("user", "revoke", username, "second")
    assert active(device) == dict(items=[], index=0, count=0)
    assert operation(device, "queue", "clear_upcoming", expected_current=None)["unchanged"]
    server.cli("user", "grant", username, "second")
    assert active(device)["items"] == [outside]
    server.cli("user", "revoke", username, "second")
    revision = read(device, "queue", format="operations")["revision"]
    dropped = replace([])
    assert dropped["unchanged"] and dropped["applied_revision"] == revision
    server.cli("user", "grant", username, "second")
    assert active(device) == dict(items=[], index=0, count=0)

    change(alice, "queue", revision, {"active": {"items": [track, movie, track], "index": 2}})
    assert active(device) == dict(items=[movie, track], index=1, count=2)
    assert operation(device, "queue", "clear_upcoming", expected_current=track)["unchanged"]


def visible_limit(server, sql, api, ids, username):
    tracks = sql(f"""
        INSERT INTO media_item(id,library_id,key,title,kind,parent_id,ids)
        SELECT gen_random_uuid(), '{ids['music']}', 'extra-'||n, 'Extra '||n, 'track', '{ids['music_album']}', '{{}}'
        FROM generate_series(1, 501) n RETURNING id
    """).splitlines()
    tracks = [str(UUID(row)) for row in tracks if len(row) == 36]
    assert len(tracks) == 501
    batch = [tracks[2], tracks[0], tracks[1]]
    state = operation(api, "loved", "add", items=batch)["state"]
    assert state["order"][:3] == batch
    assert api.fetch("/v1/browse?view=playlist&list=loved")["shelves"]["results"][:3] == batch
    first = read(api, "loved", format="operations", limit=1)
    second = read(api, "loved", format="operations", after=first["next"], revision=first["revision"], limit=2)
    assert first["order"] + second["order"] == batch

    patch_tracks = sorted(tracks[3:7])
    change(api, "loved", state["revision"], dict.fromkeys(reversed(patch_tracks), True))
    patched = read(api, "loved", format="operations")
    assert patched["order"][:len(patch_tracks) + len(batch)] == patch_tracks + batch
    assert api.fetch("/v1/browse?view=playlist&list=loved")["shelves"]["results"] == patched["order"]

    outside = ids["second_track"]
    created = operation(api, "playlists", "create", name="Visible limit", items=[outside] + tracks[:499])
    key = created["id"]
    server.cli("user", "revoke", username, "second")
    assert operation(api, "playlists", "add", id=key, items=tracks[499:500])["entry"]["count"] == 500
    server.cli("user", "grant", username, "second")
    assert read(api, "playlists", format="operations")["entries"][key]["tracks"] == [outside] + tracks[:500]
    operation(api, "playlists", "add", id=key, items=tracks[500:], code=400)
    assert operation(api, "playlists", "remove", id=key, item=tracks[499])["entry"]["count"] == 500


def retention_contract(sql, alice, device, ids):
    payload = dict(op_id=op_id(), op="append", items=[ids["episode"]])
    with ThreadPoolExecutor(max_workers=2) as pool:
        first, second = [job.result() for job in (
            pool.submit(send_operation, alice, "queue", payload),
            pool.submit(send_operation, device, "queue", payload),
        )]
    assert first == second and not first["unchanged"]
    assert sql(f"SELECT count(*) FROM profile_operation WHERE op_id='{payload['op_id']}'") == "1"

    legacy = str(uuid4())
    expired = op_id(time_ns() // 1_000_000 - 8 * 86_400_000)
    target = ids["second_track"]
    for historic in (legacy, expired):
        body = dict(op_id=historic, expected_revision=None, op="append", items=[target])
        fingerprint = sha256(json.dumps(["queue", body], separators=(",", ":")).encode()).hexdigest()
        sql(f"""
            INSERT INTO profile_operation (account_id,op_id,request_hash,applied_revision,unchanged,created_at)
            SELECT id,'{historic}',decode('{fingerprint}','hex'),1,false,now()-interval '10 days'
            FROM account WHERE username='operation-owner'
        """)
        assert send_operation(device, "queue", body)["applied_revision"] == "1"
    sql("""
        INSERT INTO profile_operation (account_id,op_id,request_hash,applied_revision,unchanged,created_at)
        SELECT id,gen_random_uuid(),decode(repeat('00',32),'hex'),0,true,now()-interval '9 days'
        FROM account CROSS JOIN generate_series(1,70) n WHERE username='operation-other'
    """)
    assert operation(alice, "queue", "remove", item=str(uuid4()))["unchanged"]
    assert sql("SELECT count(*) FROM profile_operation WHERE created_at<now()-interval '8 days'") == "8"
    assert sql("SELECT issued_before > '-infinity' FROM profile_receipt_pruning") == "t"
    future = op_id(time_ns() // 1_000_000 + 900_000)
    for rejected, reason in ((legacy, "legacy_id"), (expired, "too_old"), (future, "too_far_in_future")):
        assert send_operation(device, "queue", dict(op_id=rejected, op="append", items=[target]), 410) == {
            "code": "operation_expired", "reason": reason,
        }
    assert read(device, "queue", format="operations")["revision"] == first["applied_revision"]
    oversized = dict(op_id=op_id(), op="append", items=["x" * (512 * 1024)])
    assert send_operation(alice, "queue", oversized, 413)["code"] == "payload_too_large"

    cutoff = sql("WITH removed AS (DELETE FROM profile_receipt_pruning RETURNING issued_before) "
                 "SELECT issued_before FROM removed")
    fresh = dict(op_id=op_id(), op="append", items=[target])
    try:
        assert send_operation(device, "queue", fresh, 500) == {"code": "receipt_cutoff_missing"}
        assert send_operation(device, "queue", payload)["applied_revision"] == first["applied_revision"]
        assert sql(f"SELECT count(*) FROM profile_operation WHERE op_id='{fresh['op_id']}'") == "0"
    finally:
        sql(f"INSERT INTO profile_receipt_pruning (issued_before) VALUES ('{cutoff}')")

    sql("""
        INSERT INTO profile_cursor (account_id,version,scope,revisions,expires_at)
        SELECT id,2,'cap test',jsonb_build_object('preferences',n),now()+interval '1 hour'
        FROM account CROSS JOIN generate_series(1,140) n WHERE username='operation-owner';
        INSERT INTO profile_cursor (account_id,version,scope,revisions,expires_at)
        SELECT id,2,'expired test',jsonb_build_object('preferences',n),now()-interval '1 day'
        FROM account CROSS JOIN generate_series(1,70) n WHERE username='operation-other'
    """)
    prefs = read(device, "preferences")["revision"]
    change(device, "preferences", prefs, {"ambient": False})
    cursor = feed(alice)["cursor"]
    assert feed(alice)["cursor"] == cursor
    assert sql("SELECT count(*) FROM profile_cursor c JOIN account a ON a.id=c.account_id "
               "WHERE a.username='operation-owner'") == "128"
    assert sql("SELECT count(*) FROM profile_cursor WHERE scope='expired test'") == "6"
    sql(f"UPDATE profile_cursor SET expires_at=now() WHERE cursor='{cursor}'")
    feed(alice, cursor, code=410)
    assert feed(alice)["cursor"] != cursor


def cursor_retention(sql, active, credentials):
    sleeper = API(active.base)
    sleeper.login(credentials)
    sleeping_cursor = feed(sleeper)["cursor"]
    busy_cursor = feed(active)["cursor"]
    assert sleeping_cursor != busy_cursor
    sql(f"UPDATE profile_cursor SET expires_at=now()+interval '12 hours' WHERE cursor='{sleeping_cursor}'")
    page = read(active, "queue")
    queue = page["entries"]["active"]
    revision = page["revision"]
    for _ in range(130):
        queue["index"] = (queue["index"] + 1) % len(queue["items"])
        revision = change(active, "queue", revision, {"active": queue})["revision"]
        busy_cursor = feed(active, busy_cursor)["cursor"]
    assert sql("SELECT count(*) FROM profile_cursor c JOIN account a ON a.id=c.account_id "
               "WHERE a.username='operation-owner'") == "128"
    resumed = feed(sleeper, sleeping_cursor)
    assert set(resumed["sections"]) == {"queue"}
    assert resumed["sections"]["queue"] == read(sleeper, "queue", format="operations")

    resumed_cursor = resumed["cursor"]
    sql(f"UPDATE profile_cursor SET expires_at=now()+interval '1 hour' WHERE cursor='{resumed_cursor}'")
    assert feed(sleeper)["cursor"] == resumed_cursor
    assert sql(f"SELECT expires_at>now()+interval '6 days' FROM profile_cursor WHERE cursor='{resumed_cursor}'") == "t"
    sql(f"UPDATE profile_cursor SET expires_at=now()+interval '1 day' WHERE cursor='{resumed_cursor}'")
    assert feed(sleeper, resumed_cursor) == {"cursor": resumed_cursor, "sections": {}}
    assert sql(f"SELECT expires_at>now()+interval '6 days' FROM profile_cursor WHERE cursor='{resumed_cursor}'") == "t"
    stamp = sql(f"SELECT xmin FROM profile_cursor WHERE cursor='{resumed_cursor}'")
    assert feed(sleeper, resumed_cursor) == {"cursor": resumed_cursor, "sections": {}}
    assert sql(f"SELECT xmin FROM profile_cursor WHERE cursor='{resumed_cursor}'") == stamp


def error_clock(sql, url, signed_in):
    # Hold the session table long enough for twelve valid requests to occupy the pool.
    # The unauthenticated responses can still be generated without using a connection.
    with ThreadPoolExecutor(max_workers=13) as pool:
        lock = pool.submit(sql, "BEGIN; LOCK TABLE login_session IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(8); COMMIT")
        eventually(lambda: sql("SELECT EXISTS (SELECT FROM pg_locks WHERE relation='login_session'::regclass "
                               "AND mode='AccessExclusiveLock' AND granted)") == "t")
        blockers = [pool.submit(feed, signed_in) for _ in range(12)]
        eventually(lambda: sql("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type='Lock' "
                               "AND query LIKE '%FROM login_session s JOIN account%'") == "12")
        guest = API(url)
        started = monotonic()
        assert feed(guest, code=401)["code"] == "invalid_session"
        assert operation(guest, "loved", "add", items=[], code=401)["code"] == "invalid_session"
        assert monotonic() - started < 2
        lock.result()
        for blocker in blockers:
            blocker.result()


if __name__ == "__main__":
    with postgres() as (base, sql):
        sql("ALTER DATABASE postgres SET default_transaction_isolation TO 'repeatable read'")
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        ids = catalog(sql)
        run(server, sql, ids)
        feed_bookmarks(server, sql, ids)
        operation_contract(server, sql, ids)
    print("Profile sections, device sessions, profile operations, change feed, bookmarks and restart passed")

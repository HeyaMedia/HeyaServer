"""Verify multi-device profile sync across the gap between inventory and publication."""
import json
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import shutil
import tempfile
from uuid import uuid4

from client import API, account
from library import Service, call, eventually, postgres
from profile import catalog, change, create, entries, feed, operation
from scanner import MEDIA, completed, processed


def unchanged(device, cursor):
    result = feed(device, cursor)
    assert result["cursor"] == cursor and not result["sections"], result


def refreshed(device, cursor):
    assert feed(device, cursor, code=410)["code"] == "stale_cursor"
    return feed(device)


def delayed_removal(server, sql, root):
    files = [root / f"{title} (2023).mp4" for title in ("First", "Second")]
    for path in files:
        shutil.copyfile(MEDIA, path)
    library = call(server, "add", "cinema", "movies", root)
    call(server, "scan", "cinema")
    items = {item["title"]: item["id"] for item in call(server, "items", "cinema")}
    first, second = items["First"], items["Second"]
    owner = account(server, "owner", "cinema")
    stranger = account(server, "other-account", "reading")
    with server.run("serve") as url:
        player, remote, other = API(url), API(url), API(url)
        player.login(owner)
        remote.login(owner)
        other.login(stranger)
        create(player, "queue", {"active": {"items": [first, second], "index": 1}})
        initial = feed(player)["cursor"]
        private = feed(other)["cursor"]
        # A provider or local title edit updates the browse projection.
        sql(f"""INSERT INTO metadata_item(local_id,intent,original,payload,state,local_edits)
                VALUES ('{first}',gen_random_uuid(),'{{}}','{{}}','queued','{{"title":"Edited"}}')""")
        assert sql(f"SELECT title FROM browse_item WHERE id='{first}'") == "Edited"
        unchanged(remote, initial)
        sql("""INSERT INTO river_queue(name,paused_at) VALUES('library_processing',now())
               ON CONFLICT(name) DO UPDATE SET paused_at=now()""")
        files[0].unlink()
        job = call(server, "scan", "cinema", "--queue")["job_id"]
        with server.run("worker"):
            eventually(lambda: completed(sql, job))
            assert sql(f"SELECT available FROM media_item WHERE id='{first}'") == "t"
            unchanged(remote, initial)
            after_inventory = feed(remote)["cursor"]
        sql("UPDATE river_queue SET paused_at=NULL WHERE name='library_processing'")
        with server.run("worker"):
            eventually(lambda: processed(sql, library))
        current = refreshed(remote, after_inventory)
        assert first not in json.dumps(current)
        active = current["sections"]["queue"]["entries"]["active"]
        assert active["items"] == [second] and active["index"] == 0
        shutil.copyfile(MEDIA, files[0])
        call(server, "scan", "cinema")
        restored = refreshed(remote, current["cursor"])
        active = restored["sections"]["queue"]["entries"]["active"]
        assert active["items"] == [first, second] and active["index"] == 1
        call(server, "scan", "cinema")
        unchanged(remote, restored["cursor"])
        shutil.copyfile(MEDIA, root / "Third (2025).mp4")
        call(server, "scan", "cinema")
        unchanged(remote, restored["cursor"])
        unchanged(other, private)


def chapters_and_feeds(server, sql, ids):
    credentials = account(server, "listener", "spoken")
    chapter = ids["chapter"]
    with server.run("serve") as url:
        client = API(url)
        client.login(credentials)
        create(client, "queue", {"active": {"items": [chapter], "index": 0}})
        initial = feed(client)["cursor"]
        sql(f"UPDATE library_file SET missing_since=now() WHERE id='{chapter}'")
        hidden = refreshed(client, initial)
        assert chapter not in json.dumps(hidden)
        sql(f"UPDATE library_file SET missing_since=NULL WHERE id='{chapter}'")
        visible = refreshed(client, hidden["cursor"])
        assert chapter in json.dumps(visible)
        sql(f"DELETE FROM media_source WHERE file_id='{chapter}'")
        hidden = refreshed(client, visible["cursor"])
        assert chapter not in json.dumps(hidden)
        sql(f"INSERT INTO media_source VALUES ('{ids['audiobook']}','{chapter}',1)")
        restored = refreshed(client, hidden["cursor"])
        assert chapter in json.dumps(restored)
        # A first probe or a new file without a saved reference should not
        # discard an unrelated device's entire profile during a scan.
        new_file = uuid4()
        sql(f"""INSERT INTO library_file(id,library_id,path,class,size_bytes,modified_ns,stamp,revision,probe)
                VALUES ('{new_file}','{ids['spoken']}','another.mp3','primary',100,0,'fresh','','{{"pending":true}}');
                INSERT INTO media_source VALUES ('{ids['other_book']}','{new_file}',1);
                UPDATE library_file SET probe='{{"format":{{"duration":"300"}}}}' WHERE id='{new_file}'""")
        unchanged(client, restored["cursor"])
        sql("""INSERT INTO listen_podcast(account_id,feed_url,title,publisher,summary)
               SELECT id,'https://example.test/rss','Test','Publisher','Test'
               FROM account WHERE username='listener'""")
        cursor = feed(client)["cursor"]
        sql("UPDATE listen_podcast SET fetched_at=clock_timestamp()")
        unchanged(client, cursor)
        sql("""INSERT INTO listen_episode(podcast_id,source_key,title,summary,audio_url,ordinal)
               SELECT id,'ep','One','First','https://example.test/one',0 FROM listen_podcast""")
        unchanged(client, cursor)
        episode = sql("SELECT id FROM listen_episode")
        change(client, "queue", "1", {"active": {"items": [episode], "index": 0}}, code=404)
        show = sql("SELECT id FROM listen_podcast")
        mark = dict(parent=show, item=episode, title="First", at=12)
        create(client, "audio_bookmarks", {episode + "@12": mark})
        added = feed(client)
        sql("UPDATE listen_episode SET title='Updated'")
        unchanged(client, added["cursor"])
        sql("DELETE FROM listen_episode")
        removed = refreshed(client, added["cursor"])
        assert episode not in json.dumps(removed)


def hierarchy_changes(server, sql, ids):
    owner = account(server, "series-owner", "video")
    series, season, episode = (ids[k] for k in ("series", "season", "episode"))
    alternate = uuid4()
    with server.run("serve") as url:
        api = API(url)
        api.login(owner)
        initial = feed(api)
        sql(f"""INSERT INTO media_item(id,library_id,key,title,kind,ids)
                VALUES ('{alternate}','{ids['video']}','alternate','Alternate','tv','{{}}');
                UPDATE media_item SET parent_id='{alternate}' WHERE id='{season}'""")
        unchanged(api, initial["cursor"])
        # Legacy composite keys are checked against the current hierarchy.
        ref = f"{alternate}/{episode}"
        create(api, "queue", {"active": {"items": [ref], "index": 0}})
        current = feed(api)
        sql(f"UPDATE media_item SET parent_id='{series}' WHERE id='{season}'")
        refreshed(api, current["cursor"])
        assert ref not in json.dumps(entries(api, "queue"))


def concurrent_grant_change(server, sql, ids):
    owner = account(server, "grant-test", "spoken")
    server.cli("user", "grant", owner["username"], "video")
    with server.run("serve") as url, ThreadPoolExecutor(max_workers=1) as pool:
        api = API(url)
        api.login(owner)
        # Match the admin transaction. Once it owns the account row, even a
        # legacy PATCH of an existing queue must wait before reading grants.
        active = dict(items=[ids["movie"], ids["chapter"]], index=0)
        create(api, "queue", {"active": active})
        revoke = pool.submit(sql, """BEGIN;
            SELECT id FROM account WHERE username='grant-test' FOR UPDATE;
            SELECT pg_sleep(3);
            DELETE FROM library_access USING account
            WHERE account.id=library_access.account_id AND username='grant-test';
            COMMIT""")
        eventually(lambda: sql("""SELECT EXISTS (SELECT FROM pg_stat_activity
            WHERE wait_event='PgSleep' AND query LIKE '%grant-test%')""") == "t")
        change(api, "queue", "1", {"active": {**active, "index": 1}}, code=404)
        revoke.result()
        assert not entries(api, "queue")["active"]["items"]
        server.cli("user", "grant", owner["username"], "spoken")
        server.cli("user", "grant", owner["username"], "video")
        assert entries(api, "queue")["active"] == active


def embedded_chapters(server, sql, ids):
    # Saved chapter IDs must survive upgrades. Two files deliberately share
    # the lookup prefix, chapter numbers and times but belong to different books.
    source = "9c82d0ff-82ae-4156-9895-72d0ace0fca2"
    other = "9c82d0ff-82ae-4156-9895-72d0ace0fca3"
    intro = "9c82d0ff-82ae-890f-8f6d-1d4f94de50e7"
    main = "9c82d0ff-82ae-81a8-a416-d8613397097a"
    another = "9c82d0ff-82ae-8a13-b20a-3ec661d08d87"
    probe = json.dumps({
        "format": {"duration": "90"},
        "chapters": [
            {"id": 0, "start_time": "0", "end_time": "30"},
            {"id": 1, "start_time": "30", "end_time": "90"},
        ],
    })
    for file, book in ((source, ids["audiobook"]), (other, ids["other_book"])):
        sql(f"""INSERT INTO library_file(id,library_id,path,class,size_bytes,modified_ns,stamp,revision,probe)
                VALUES ('{file}', '{ids['spoken']}', '{file}.m4b','primary',123,0,'{file}','','{probe}');
                INSERT INTO media_source VALUES ('{book}','{file}',2)""")
    owner = account(server, "chapter-owner", "spoken")
    with server.run("serve") as url:
        player, remote = API(url), API(url)
        player.login(owner)
        remote.login(owner)
        chapter_list = remote.fetch(f"/v1/items/{ids['audiobook']}/chapters")["items"]
        assert [row["id"] for row in chapter_list if row["file_id"] == source] == [intro, main]
        assert another not in {row["id"] for row in chapter_list}
        queue = [intro, main, another, ids["chapter"]]
        result = operation(player, "queue", "replace", items=queue, index=1, expected_revision="0")
        assert result["state"]["entries"]["active"]["items"] == queue
        assert entries(remote, "queue")["active"]["index"] == 1
        mark = dict(parent=ids["audiobook"], item=main, title="Part two", at=12)
        key = main + "@12"
        change(player, "audio_bookmarks", "0", {key: {**mark, "parent": ids["other_book"]}}, code=404)
        create(player, "audio_bookmarks", {key: mark})
        fake = main[:-1] + "b"
        change(player, "queue", "1", {"active": {"items": [fake], "index": 0}}, code=404)
        cursor = feed(remote)["cursor"]
        sql(f"UPDATE library_file SET probe=probe #- '{{chapters,1}}' WHERE id='{source}'")
        hidden = refreshed(remote, cursor)
        assert main not in json.dumps(hidden)
        assert entries(remote, "audio_bookmarks") == {}
        assert entries(remote, "queue")["active"]["items"] == [intro, another, ids["chapter"]]
        sql(f"UPDATE library_file SET probe='{probe}' WHERE id='{source}'")
        restored = refreshed(remote, hidden["cursor"])
        assert entries(remote, "audio_bookmarks") == {key: mark}
        assert entries(remote, "queue")["active"] == {"items": queue, "index": 1}
        sql(f"""UPDATE library_file SET probe=probe||'{{"encrypted":true}}' WHERE id='{source}'""")
        unavailable = refreshed(remote, restored["cursor"])
        assert main not in json.dumps(unavailable) and intro not in json.dumps(unavailable)
        assert entries(remote, "queue")["active"]["items"] == [another, ids["chapter"]]
        sql(f"UPDATE library_file SET probe='{probe}' WHERE id='{source}'")
        restored = refreshed(remote, unavailable["cursor"])
        assert entries(remote, "audio_bookmarks") == {key: mark}
        server.cli("user", "revoke", owner["username"], "spoken")
        revoked = refreshed(remote, restored["cursor"])
        assert all(item not in json.dumps(revoked) for item in queue)
        denied = remote.fetch("/v1/browse/resolve", "POST", {"ids": queue})
        assert not denied["items"] and not denied.get("chapters") and not denied["shelves"]["results"]
        server.cli("user", "grant", owner["username"], "spoken")
        assert entries(remote, "queue")["active"]["items"] == queue


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as root:
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        ids = catalog(sql)
        delayed_removal(server, sql, Path(root))
        chapters_and_feeds(server, sql, ids)
        embedded_chapters(server, sql, ids)
        hierarchy_changes(server, sql, ids)
        concurrent_grant_change(server, sql, ids)
    print("Deferred visibility, restoration, isolation, chapters and podcast membership passed")

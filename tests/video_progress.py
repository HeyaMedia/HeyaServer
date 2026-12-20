"""Verify session-bound video progress against a disposable synthetic catalog."""
from datetime import datetime, timedelta, timezone
from hashlib import sha256
import json
from pathlib import Path
import tempfile
from uuid import uuid4

from client import API, account
from library import Service, call, postgres


def seed(server, sql, folder):
    call(server, "add", "cinema", "movies", folder)
    library = sql("SELECT id FROM library WHERE name='cinema'")
    tracks = {
        "multipart": [
            ("default", 10, 100, [(80, 100)]),
            ("extended", 10, 160, [(130, 160)]),
            ("final", 20, 80, [(50, 60), (65, 80)]),
        ],
        "unknown_prefix": [("unknown", 1, None, []), ("last", 2, 100, [])],
        "unknown_tail": [("known", 1, 100, []), ("tail", 2, None, [])],
        "single": [("only", 11, 120, [])],
    }
    ids = {}
    rows = []
    for title, parts in tracks.items():
        item = ids[title] = str(uuid4())
        rows.append(f"""INSERT INTO media_item(id,library_id,key,title,kind,ids)
                        VALUES ('{item}','{library}','{title}','{title}','movie','{{}}')""")
        for key, order, seconds, credits in parts:
            # Pick the short cut deterministically before a playback chooses an edition.
            file = ids[key] = "00000000-0000-4000-8000-000000000022" if key == "default" else str(uuid4())
            probe = json.dumps({
                "format": {"duration": str(seconds)} if seconds is not None else {},
                "streams": [{"codec_type": "video", "codec_name": "h264", "width": 640, "height": 360}],
                "chapters": [
                    {"start_time": str(start), "end_time": str(end), "tags": {"title": "End Credits"}}
                    for start, end in credits
                ],
            })
            rows.append(f"""INSERT INTO library_file(id,library_id,path,class,size_bytes,modified_ns,stamp,revision,probe)
                            VALUES ('{file}','{library}','{key}.mp4','primary',123,1,'{key}','','{probe}')""")
            rows.append(f"INSERT INTO media_source VALUES ('{item}','{file}',{order})")
    sql(";\n".join(rows))
    return ids, library


def playback(sql, api, item, parts, index):
    """Create the same ticket and _intent shape as the play intent route."""
    digest = sha256(api.auth["Authorization"].split()[-1].encode()).hexdigest()
    ticket, play = uuid4().hex, str(uuid4())
    file = parts[index][0]
    start = 0
    timeline = []
    for part, (source, duration) in enumerate(parts):
        timeline.append(dict(index=part, file_id=source, start_ms=start, duration_ms=duration))
        start = start + duration if start is not None and duration is not None else None
    plan = json.dumps(dict(action="direct", _intent=dict(
        item_id=item, file_id=file, part_index=index, parts=timeline,
    )))
    sql(f"""INSERT INTO file_ticket(digest,session_digest,file_id,stamp)
            SELECT decode('{ticket}','hex'),decode('{digest}','hex'),id,stamp FROM library_file WHERE id='{file}';
            INSERT INTO playback(id,ticket,plan,boundaries)
            VALUES ('{play}',decode('{ticket}','hex'),'{plan}','{{}}')""")
    return play


def item_path(item):
    return f"/v1/items/{item}"


def detail(api, item):
    return api.fetch(item_path(item))["item"]


def save(api, item, position, code=200, **extra):
    return api.fetch(item_path(item) + "/progress?return_item=true", "PUT",
                     dict(position=position, unit="ms", **extra), code=code)


def observe(api, item, file, play, local, stamp, code=200, **extra):
    return save(api, item, local, code, file_id=file, playback_id=play,
                observed_at=stamp, **extra)


def stamps():
    base = datetime.now(timezone.utc) - timedelta(minutes=1)
    return [(base + timedelta(seconds=index)).isoformat() for index in range(25)]


def multipart(sql, alice, remote, stranger, ids):
    item, first, final = (ids[key] for key in ("multipart", "extended", "final"))
    times = stamps()
    parts = [(first, 160000), (final, 80000)]
    first_play = playback(sql, alice, item, parts, 0)
    final_play = playback(sql, alice, item, parts, 1)
    remote_play = playback(sql, remote, item, parts, 1)
    assert detail(alice, item)["duration_ms"] == 180000
    save(alice, item, 1, 400, playback_id=first_play, observed_at=times[0])
    save(alice, item, 1, 400, playback_id=first_play, file_id=first)
    observe(alice, item, final, first_play, 1000, times[0], code=404)
    observe(alice, ids["single"], first, first_play, 1000, times[0], code=404)
    for api in (remote, stranger):
        observe(api, item, first, first_play, 1000, times[0], code=404)

    early = observe(alice, item, first, first_play, 2500, times[0], finished=True)
    assert early["position"] == 2500 and not early["finished"]
    assert early["duration_ms"] == 240000 and early["progress_fraction"] == 2500 / 240000
    assert detail(remote, item)["duration_ms"] == 240000
    assert detail(stranger, item)["duration_ms"] == 180000
    assert next(row for row in remote.fetch("/v1/browse?view=library&group=movies")["items"]
                if row["id"] == item)["duration_ms"] == 240000
    assert not observe(alice, item, first, first_play, 140000, times[1])["finished"]
    first_end = observe(alice, item, first, first_play, 160000, times[2], finished=True)
    assert first_end["position"] == 160000 and not first_end["finished"]
    in_final = observe(alice, item, final, final_play, 10000, times[3], finished=True)
    assert in_final["position"] == 170000 and not in_final["finished"]
    repeated = observe(remote, item, final, remote_play, 10000, times[5])
    assert repeated["progress_at"] == in_final["progress_at"]
    assert observe(alice, item, final, final_play, 4000, times[4])["position"] == 170000
    assert observe(alice, item, final, final_play, 1000, times[5])["position"] == 170000

    post_credit = observe(remote, item, final, remote_play, 55000, times[6])
    assert post_credit["position"] == 215000 and not post_credit["finished"]
    end_credit = observe(alice, item, final, final_play, 65000, times[7])
    assert end_credit["position"] == 225000 and end_credit["finished"]
    assert end_credit["progress_fraction"] == 1 and end_credit["resume_position"] == 0
    assert item not in remote.fetch("/v1/browse?view=home")["shelves"]["continuing"]
    assert observe(alice, item, final, final_play, 250000, times[8])["position"] == 240000
    future = (datetime.now(timezone.utc) + timedelta(days=1)).isoformat()
    observe(alice, item, final, final_play, 80000, future)
    current = datetime.now(timezone.utc).isoformat()
    assert observe(remote, item, final, remote_play, 12000, current)["position"] == 172000
    assert observe(alice, item, final, final_play, 80000, future)["position"] == 172000
    # The explicit edition remains part of the account's timeline after playback closes.
    sql(f"DELETE FROM file_ticket WHERE digest=(SELECT ticket FROM playback WHERE id='{final_play}')")
    assert detail(remote, item)["duration_ms"] == 240000
    observe(alice, item, final, final_play, 1100, times[9], code=404)
    return first_play, times


def unknown_durations(sql, api, ids):
    times = stamps()
    prefix, final = ids["unknown_prefix"], ids["last"]
    play = playback(sql, api, prefix, [(ids["unknown"], None), (final, 100000)], 1)
    mid = observe(api, prefix, final, play, 20000, times[0])
    assert mid["duration_ms"] is None and mid["position"] is None
    assert mid["progress_fraction"] is None and not mid["finished"]
    action = api.fetch("/v1/browse?view=detail&id=" + prefix)["detail"]["primary"]
    assert action["action"] == "resume" and action["position_ms"] is None
    end = observe(api, prefix, final, play, 96000, times[1])
    assert end["position"] is None and end["finished"] and end["progress_fraction"] == 1.0
    clear = api.fetch(item_path(prefix) + "/watched?return_item=true", "PUT", {"finished": False})
    assert clear["position"] == 0 and not clear["finished"] and clear["progress_fraction"] == 0.0
    tail, file = ids["unknown_tail"], ids["tail"]
    play = playback(sql, api, tail, [(ids["known"], 100000), (file, None)], 1)
    row = observe(api, tail, file, play, 40000, times[2], finished=True)
    assert row["position"] == 140000 and row["duration_ms"] is None
    assert row["progress_fraction"] is None and not row["finished"]
    # A missing last file must not turn its predecessor into the end of the movie.
    sql(f"UPDATE library_file SET missing_since=now() WHERE id='{file}'")
    first = ids["known"]
    play = playback(sql, api, tail, [(first, 100000)], 0)
    assert not observe(api, tail, first, play, 98000, times[3], finished=True)["finished"]


def access(server, sql, alice, remote, ids, library, first_play, times):
    item, first = ids["multipart"], ids["extended"]
    sql(f"UPDATE library_file SET stamp='updated' WHERE id='{first}'")
    assert observe(alice, item, first, first_play, 5000, times[10], code=409)["code"] == "rescan_required"
    sql(f"UPDATE library_file SET stamp='extended' WHERE id='{first}'")
    sql(f"UPDATE library_file SET missing_since=now() WHERE id='{first}'")
    observe(alice, item, first, first_play, 5000, times[10], code=404)
    sql(f"UPDATE library_file SET missing_since=NULL WHERE id='{first}'")
    sql(f"DELETE FROM media_source WHERE item_id='{item}' AND file_id='{first}'")
    observe(alice, item, first, first_play, 5000, times[10], code=404)
    sql(f"INSERT INTO media_source VALUES ('{item}','{first}',10)")
    sql(f"UPDATE file_ticket SET expires_at=now() WHERE digest=(SELECT ticket FROM playback WHERE id='{first_play}')")
    observe(alice, item, first, first_play, 5000, times[10], code=404)
    play = playback(sql, remote, item, [(first, 160000), (ids["final"], 80000)], 0)
    sql(f"""DELETE FROM library_access WHERE library_id='{library}'
           AND account_id=(SELECT id FROM account WHERE username='alice')""")
    assert sql(f"SELECT count(*) FROM playback WHERE id='{play}'") == "1"
    observe(remote, item, first, play, 5000, times[10], code=404)
    server.cli("user", "grant", "alice", "cinema")
    remote.fetch("/v1/sessions/current", "DELETE", code=204)
    observe(remote, item, first, play, 5000, times[10], code=401)


def exercise(server, sql, folder):
    ids, library = seed(server, sql, folder)
    owner = account(server, "alice", "cinema")
    other = account(server, "other", "cinema")
    with server.run("serve") as url:
        alice, remote, stranger = API(url), API(url), API(url)
        alice.login(owner)
        remote.login(owner)
        stranger.login(other)
        first_play, times = multipart(sql, alice, remote, stranger, ids)
        unknown_durations(sql, alice, ids)
        # A player with only a title ID must not pin an arbitrary UUID as
        # the user's preferred version for the next device.
        item = ids["multipart"]
        def choices():
            return json.loads(sql(f"""SELECT reading_state#>'{{video,files}}' FROM media_progress p
                JOIN account a ON a.id=p.account_id WHERE p.item_id='{item}' AND a.username='other'"""))
        save(stranger, item, 12000)
        assert choices() == []
        save(stranger, item, 15000, file_id=ids["extended"])
        assert choices() == [ids["extended"]]
        save(stranger, item, 18000)
        assert choices() == [ids["extended"]]
        access(server, sql, alice, remote, ids, library, first_play, times)
        single = ids["single"]
        assert save(alice, single, 1000)["position"] == 1000
        assert save(alice, single, 2000, file_id=ids["only"], finished=True)["finished"]
        assert not save(stranger, ids["multipart"], 100000, file_id=ids["default"], finished=True)["finished"]
        last = save(stranger, ids["multipart"], 65000, file_id=ids["final"])
        assert last["position"] == 165000 and last["finished"]
    print("Video progress · original login, stale writes, selected versions, multipart credits, unknown offsets and legacy passed")


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as folder:
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        exercise(server, sql, Path(folder))

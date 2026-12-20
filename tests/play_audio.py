"""Verify server-selected sequences, actual stream formats and private listening state."""
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
from pathlib import Path
import subprocess
import tempfile
from uuid import uuid4

from client import API, account
from library import Service, call, postgres
from reading import make_audio, observe

NATIVE = dict(preset="native", max_channels=32, max_opus_channels=2, hls=False, exclusive=True)


def play(api, item, intent="start", code=201, **kwargs):
    return api.fetch("/v1/play/audio", "POST", {"item": item, "intent": intent, "profile": NATIVE, **kwargs}, code)


def album(root):
    folder = root / "Sine" / "Waves"
    folder.mkdir(parents=True)
    for n in range(1, 4):
        path = folder / f"{n:02d} - Tone {n}.flac"
        subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-f", "lavfi", "-i",
                        f"sine=frequency={250*n}:duration=6:sample_rate=96000",
                        "-c:a", "flac", "-sample_fmt", "s32",
                        "-metadata", f"track={n}", "-metadata", "artist=Sine", "-metadata", "album=Waves",
                        "-metadata", "REPLAYGAIN_TRACK_GAIN=-4.5 dB", "-metadata", "REPLAYGAIN_ALBUM_GAIN=-2 dB",
                        "-metadata", "R128_ALBUM_GAIN=-256", path], check=True)
    (folder / "01 - Tone 1.lrc").write_text("[00:00.01]Hello")


def music(api, second, other, db, parent, ids):
    one, two, three = ids
    play(other, parent, code=404)
    play(other, one, code=404)
    play(api, one, member=two, code=404)
    play(api, parent, member=str(uuid4()), code=404)
    play(api, one, profile=dict(NATIVE, max_sample_rate=10), code=422)
    assert db("SELECT count(*) FROM file_ticket") == "0"
    start = play(api, parent)
    assert start["item"]["id"] == one and start["item"]["album_playback"] and start["item"]["has_lyrics"]
    assert start["index"] == 0 and start["total"] == 3 and start["next_id"] == two and start["previous_id"] is None
    assert start["context"]["purpose"] == "album_playback"
    assert start["loudness"]["mode"] == "album" and start["loudness"]["gain_db"] == -2
    assert start["loudness"]["album"]["r128_gain_db"] == -1
    assert start["playback"]["plan"]["action"] == "direct" and start["playback"]["expires_in_seconds"] == 14400
    quality = start["quality"]
    assert quality["source"]["label"] == "FLAC 24/96" and quality["delivered"] == quality["source"]
    assert quality["original_audio"] and quality["source"]["sample_rate"] == 96000
    preload = play(api, parent, member=two)
    assert preload["index"] == 1 and preload["previous_id"] == one and preload["next_id"] == three
    assert db("SELECT count(*) FROM playback") == "2" and db("SELECT count(*) FROM media_progress") == "0"
    for deck in (start, preload):
        data, _ = other.fetch(deck["playback"]["url"], code=206, Range="bytes=0-3")
        assert data == b"fLaC"
    api.fetch("/v1/playback/" + start["playback"]["id"], "DELETE", code=204)
    other.fetch(start["playback"]["url"], code=404)
    assert other.fetch(preload["playback"]["url"], code=206, Range="bytes=0-3")[0] == b"fLaC"
    solo = play(api, one)
    assert not solo["item"].get("album_playback") and solo["total"] == 1
    assert solo["loudness"]["mode"] == "track" and solo["loudness"]["gain_db"] == -4.5
    assert solo["next_id"] is None
    untouched = play(api, one, profile=dict(NATIVE, bit_perfect=True))
    assert untouched["quality"]["original_audio"] and untouched["loudness"]["gain_db"] is None
    observe(api, two, 3456, "ms")
    resume = play(second, parent, "resume")
    assert resume["index"] == 1 and resume["position_ms"] == resume["file_position_ms"] == 3456
    assert play(second, two, "resume")["position_ms"] == 3456
    assert play(second, parent, member=two)["position_ms"] == 0
    observe(api, two, 6000, "ms", finished=True)
    assert play(second, parent, "resume")["item"]["id"] == three
    assert play(api, parent, member=three, repeat="all")["next_id"] == one
    assert play(api, parent, member=two, repeat="one")["next_id"] == two
    limited = dict(NATIVE, max_sample_rate=48000, max_bit_depth=16)
    assert play(api, one, profile=limited, code=422)["code"] == "no_compatible_output"
    play(api, one, profile=dict(limited, hls=True, bit_perfect=True), code=422)
    converted = play(api, one, profile=dict(limited, hls=True))
    assert converted["playback"]["plan"]["action"] == "convert_audio"
    assert set(converted["playback"]["plan"]["reasons"]) == {"audio_sample_rate", "audio_bit_depth"}
    assert not converted["quality"]["original_audio"]
    delivered = converted["quality"]["delivered"]
    assert delivered["codec"] == "aac" and delivered["sample_rate"] == 48000 and delivered["bit_depth"] is None
    decoded = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "a:0", "-show_entries",
                              "stream=codec_name,sample_rate", "-of", "csv=p=0", api.base + converted["playback"]["url"]],
                             timeout=20, capture_output=True)
    assert decoded.returncode == 0 and b"aac,48000" in decoded.stdout
    print("Album and song gain, two decks, direct FLAC, converted AAC and cross-device resume passed")


def replace(api, items, purpose=None):
    revision = api.fetch("/v1/profile/queue")["revision"]
    return api.fetch("/v1/profile/queue", "PATCH", dict(
        revision=revision, set={"active": dict(items=items, index=0, purpose=purpose)}))["revision"]


def queue(api, second, db, ids):
    one, two, three = ids
    rev = replace(api, [three, one, two])
    selected = play(second, one, context="queue", member=one)
    assert selected["index"] == 1 and selected["previous_id"] == three and selected["next_id"] == two
    assert selected["context"] == dict(kind="queue", id=None, purpose=None, revision=rev)
    def order(item, code=200, **extra):
        return api.fetch("/v1/play/audio/order", "POST", {"item":item,"intent":"start","context":"queue",**extra}, code)
    tickets = db("SELECT count(*) FROM file_ticket")
    navigation = order(one)
    assert navigation == {k: selected[k] for k in ("context", "index", "total", "previous_id", "next_id", "member")}
    assert order(two, repeat="all")["next_id"] == three
    order(two, code=404, member=one)
    assert db("SELECT count(*) FROM file_ticket") == tickets
    assert not selected["item"].get("album_playback") and selected["loudness"]["gain_db"] == -4.5
    assert play(second, two, context="queue", repeat="all")["next_id"] == three
    assert play(second, three, context="queue", repeat="all")["previous_id"] == two
    assert api.fetch("/v1/profile/queue")["entries"]["active"]["index"] == 0
    play(api, two, context="queue", member=one, code=404)
    replace(api, [one, three], "album_playback")
    assert order(one)["next_id"] == three
    order(two, code=404)
    play(api, two, context="queue", code=404)
    assert play(api, one, context="queue")["loudness"]["gain_db"] == -2
    assert db("SELECT count(*) FROM media_progress") == "1"
    print("Account queue, purpose, repeat, invalid members and preload without advancing passed")


def spoken(api, second, other, db, long, parts):
    first = play(api, long)
    assert first["chapter"]["number"] == 1 and first["total"] == 213
    chapters = api.fetch("/v1/items/" + long + "/chapters?offset=200")["items"]
    current = chapters[1]["id"]
    observe(api, long, 370, "ms", chapter_id=current)
    resumed = play(second, long, "resume")
    assert resumed["chapter"]["id"] == current and resumed["index"] == 201
    assert resumed["position_ms"] == 370 and resumed["file_position_ms"] == 201370
    assert resumed["previous_id"] == chapters[0]["id"] and resumed["next_id"] == chapters[2]["id"]
    assert resumed["file_id"] == first["file_id"]
    assert play(api, long, member=current)["file_position_ms"] == 201000
    assert play(other, long, "resume")["index"] == 0
    play(api, parts, member=current, code=404)
    chapter = play(api, parts)
    last = play(api, parts, member=chapter["next_id"])
    assert last["file_id"] != chapter["file_id"] and last["file_position_ms"] == 0
    assert last["next_id"] is None and last["previous_id"] == chapter["chapter"]["id"]
    replace(api, [last["chapter"]["id"], current])
    assert play(api, long, context="queue", member=current)["previous_id"] == last["chapter"]["id"]
    order = api.fetch("/v1/play/audio/order", "POST", dict(item=long, intent="resume"))
    assert order["member"] == current and order["next_id"] == resumed["next_id"]
    api.fetch("/v1/play/audio/order", "POST", dict(item=parts, member=current, intent="resume",context="queue"),404)
    assert db("SELECT count(*) FROM media_progress") == "2"
    print("Chapter 202, absolute file seek, standalone files, grant separation and queue chapters passed")


def play_counts(api, second, db, ids):
    one, two, _ = ids
    song = play(api, one)
    ticket = song["playback"]["id"]
    route = f"/v1/items/{one}/progress?return_item=true"
    initial = datetime.now(timezone.utc) - timedelta(seconds=10)

    def report(seq, heard, position, client=api, code=200, **changes):
        body = dict(file_id=song["file_id"], playback_id=ticket, unit="ms",
                    observed_at=(initial + timedelta(seconds=seq)).isoformat(),
                    position=position, listened_ms=heard)
        return client.fetch(route, "PUT", {**body, **changes}, code)

    report(1, 2000, 1000, second, 404)
    report(1, 2000, 1000, code=404, file_id=str(uuid4()))
    report(1, -1, 2000, code=400)
    api.fetch(f"/v1/items/{two}/progress", "PUT",
              dict(file_id=song["file_id"], playback_id=ticket, unit="ms", position=5,
                   observed_at=initial.isoformat(), listened_ms=0), code=404)
    # Advance only the disposable ticket's age. A seek or preload cannot count.
    db(f"UPDATE playback SET created_at=now()-interval '10 seconds' WHERE id='{ticket}'")
    assert report(1, 0, 5900)["play_count"] == 0
    assert report(2, 2900, 5600)["play_count"] == 0
    api.fetch(song["playback"]["url"])
    assert report(3, 2999, 5900)["play_count"] == 0
    with ThreadPoolExecutor(2) as workers:
        rows = list(workers.map(lambda _: report(4, 3000, 3200), range(2)))
    assert [row["play_count"] for row in rows] == [1, 1]
    assert report(3, 3500, 200)["position"] == 3200
    assert report(5, 4000, 6000, finished=True)["play_count"] == 1
    history = second.fetch("/v1/profile/history")["entries"]
    record = next(entry for entry in history if entry["id"] == one)
    assert record["play_count"] == 1 and record["last_played_at"]
    api.fetch("/v1/playback/" + ticket, "DELETE", code=204)
    report(6, 4300, 5000, code=404)
    song = play(api, one)
    ticket = song["playback"]["id"]
    db(f"UPDATE playback SET created_at=now()-interval '10 seconds' WHERE id='{ticket}'")
    api.fetch(song["playback"]["url"])
    observe(second, one, 1400, "ms")
    late = report(7, 3300, 4500)
    assert late["play_count"] == 2 and late["position"] == 1400
    print("Seek exclusion, duplicate reports, device binding, history and independent play counts passed")


def exercise(server, db, root):
    album(root / "music")
    make_audio(root / "spoken")
    for name, kind in (("music", "music"), ("spoken", "audiobooks")):
        call(server, "add", name, kind, root / name)
        assert call(server, "scan", name)["invalid_media"] == 0
    tracks = db("SELECT id FROM media_item WHERE kind='track' ORDER BY number,title").splitlines()
    parent = db("SELECT id FROM media_item WHERE kind='album'")
    books = dict(line.split("|") for line in db("SELECT title,id FROM media_item WHERE kind='audiobook'").splitlines())
    owner = account(server, "listener", "music")
    server.cli("user", "grant", "listener", "spoken")
    stranger = account(server, "stranger", "spoken")
    with server.run("serve") as url:
        api, second, other = API(url), API(url), API(url)
        play(api, parent, code=401)
        api.login(owner)
        second.login(owner)
        other.login(stranger)
        music(api, second, other, db, parent, tracks)
        queue(api, second, db, tracks)
        spoken(api, second, other, db, books["Long Story"], books["Separately Spoken"])
        play_counts(api, second, db, tracks)
        server.cli("user", "grant", "stranger", "music")
        for group in ("songs", "albums", "music"):
            query = "/v1/browse?view=library&sort=plays&group=" + group
            page = second.fetch(query)
            assert "plays" in page["options"]["sorts"]
            top = page["shelves"]["results"][0]
            row = next(item for item in page["items"] if item["id"] == top)
            assert row["play_count"] == 2 and row["last_played_at"]
            if group == "songs":
                assert top == tracks[0]
                assert second.fetch(query + "&order=asc")["shelves"]["results"][-1] == top
            assert all(i["play_count"] == 0 for i in other.fetch(query)["items"])
        print("Track, album and artist counts, play sorting and listener isolation passed")
        ticket = play(api, parent)["playback"]["url"]
        replace(api, [tracks[0], books["Long Story"]])
        server.cli("user", "revoke", "listener", "music")
        play(second, tracks[0], context="queue", code=404)
        other.fetch(ticket, code=404)
        assert play(second, books["Long Story"], context="queue")["total"] == 1


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as folder:
        service = Service("heya", base + "/postgres")
        service.cli("migrate")
        exercise(service, sql, Path(folder))

"""Exercise video intents, session replacement and automatic transitions on disposable media."""
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path
import json
import shutil
import subprocess
import tempfile
from urllib import error, request

from client import API, account
from library import call, DATA, Service, postgres

PROFILE = {"preset": "native", "hdr": False, "hls": True}


def play(api, item, intent="start", code=201, **kwargs):
    return api.fetch("/v1/play", "POST", {"item": item, "intent": intent, "profile": PROFILE, **kwargs}, code)


def session(row):
    return "/v1/play/" + row["playback"]["id"]


def report(api, row, ms, code=200):
    return api.fetch("/v1/items/" + row["item"]["id"] + "/progress?return_item=true", "PUT",
                     dict(unit="ms", position=ms, file_id=row["file_id"], playback_id=row["playback"]["id"],
                          observed_at=datetime.now(timezone.utc).isoformat()), code)


def next_video(api, row, automatic=True, code=201):
    return api.fetch(session(row) + "/next", "POST", dict(automatic=automatic), code)


def race(api, row):
    req = request.Request(api.base + session(row) + "/next", data=b"{}",
                          headers={**api.auth, "Content-Type": "application/json"})
    try:
        response = request.urlopen(req, timeout=10)
    except error.HTTPError as ex:
        response = ex
    with response:
        return response.status, json.loads(response.read())


def check_movie(sql, viewer, device, guest, movie):
    first = play(viewer, movie)
    assert first["part_index"] == 0 and first["duration_ms"] == 240000
    assert first["up_next"]["action"] == "next_part" and first["up_next"]["show_at_ms"] == 120000
    assert sql("SELECT count(*) FROM file_ticket") == "1"
    link = first["playback"]["url"]
    # Decode an actual frame from the HTTP ticket, without printing its value.
    result = subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-i", guest.base + link, "-frames:v", "1",
                             "-f", "null", "-"], timeout=20, capture_output=True)
    assert result.returncode == 0, "could not decode the first video frame"
    assert not report(viewer, first, 119000)["finished"]
    report(device, first, 1000, code=404)
    next_video(device, first, code=404)
    device.fetch(session(first) + "/renew", "POST", {"part_position_ms": 400}, 404)
    # Only one of two simultaneous transitions can consume the ticket.
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda _: race(viewer, first), range(2)))
    assert sorted(status for status, _ in results) == [201, 404], [status for status, _ in results]
    second = next(value for status, value in results if status == 201)
    assert second["part_index"] == 1 and second["part_position_ms"] == 0 and second["position_ms"] == 120000
    assert second["up_next"]["action"] == "none"
    assert first["playback"]["id"] != second["playback"]["id"]
    guest.fetch(link, code=404)
    report(viewer, first, 119500, code=404)
    assert sql("SELECT count(*) FROM file_ticket") == "1"
    progress = report(viewer, second, 5000)
    assert progress["position"] == 125000 and not progress["finished"]
    switched = viewer.fetch(session(second) + "/tracks", "POST", {"subtitle_track": -1, "part_position_ms": 5000})
    assert switched["reused"] and switched["replacement"] is None
    assert sql("SELECT count(*) FROM playback WHERE plan#>'{_intent,last_observed_at}' IS NOT NULL") == "1"
    renewed = viewer.fetch(session(second) + "/renew", "POST", {"part_position_ms": 5100}, 201)
    assert renewed["part_position_ms"] == 5100 and renewed["position_ms"] == 125100
    guest.fetch(second["playback"]["url"], code=404)
    resumed = play(device, movie, "resume")
    assert resumed["position_ms"] == 125000 and resumed["part_index"] == 1 and resumed["part_position_ms"] == 5000
    assert report(device, resumed, 119000)["finished"]
    assert play(viewer, movie, "resume")["position_ms"] == 0
    assert next_video(viewer, renewed, code=409)["code"] == "no_next"
    sql(f"UPDATE file_ticket SET expires_at=now()-interval '1 second' WHERE file_id='{renewed['file_id']}'")
    assert viewer.fetch(session(renewed)+"/renew","POST",{"part_position_ms":1},410)["code"]=="playback_expired"
    sql(f"UPDATE library_file SET missing_since=now() WHERE id='{first['file_id']}'")
    assert play(viewer, movie, code=422)["code"] == "missing_source"
    sql(f"UPDATE library_file SET missing_since=NULL WHERE id='{first['file_id']}'")
    print("Decoded real video, simultaneous transitions, cross-device progress, direct track changes and renewal passed")


def check_series(server, viewer, guest, series, episodes):
    def preference(value, revision):
        return viewer.fetch("/v1/profile/preferences", "PATCH", dict(revision=revision, set={"autoplay": value}))

    first = play(viewer, series)
    assert first["item"]["id"] == episodes[0] and first["up_next"]["item"]["id"] == episodes[1]
    episode = play(viewer, episodes[1], "episode", context={"kind":"series","id":series})
    assert episode["up_next"]["item"]["id"] == episodes[2]
    assert report(viewer, episode, 118000)["finished"]
    assert play(viewer, series, "resume")["item"]["id"] == episodes[2]
    assert play(viewer, series, "random")["item"]["id"] in episodes
    revision = preference(False, "0")["revision"]
    assert next_video(viewer, first, code=409)["code"] == "autoplay_disabled"
    fresh = play(viewer, series)
    assert not fresh["up_next"]["autoplay"] and fresh["up_next"]["item"]["id"] == episodes[1]
    assert next_video(viewer, fresh, False)["item"]["id"] == episodes[1]
    preference(True, revision)
    current = first
    for n in range(1, 4):
        current = next_video(viewer, current)
        assert current["item"]["id"] == episodes[n] and current["up_next"]["consecutive"] == n
    assert current["up_next"]["requires_confirmation"]
    assert next_video(viewer, current, code=409)["code"] == "confirmation_required"
    last = next_video(viewer, current, False)
    assert last["up_next"]["consecutive"] == 0 and last["up_next"]["action"] == "none"
    server.cli("user", "revoke", "viewer", "tv")
    play(viewer, series, code=404)
    guest.fetch(last["playback"]["url"], code=404)
    next_video(viewer, last, code=404)
    print("Server episode order, random episode, autoplay changes, confirmation and grant revocation passed")


def run(server, sql, folder):
    movies = folder / "movies"
    film = movies / "Two Parts (2025)"
    tv = folder / "tv"
    show = tv / "Tides (2025)" / "Season 01"
    for source in (film, show):
        source.mkdir(parents=True)
    sample = DATA / "media/video/res/test-480p.mp4"
    for i in range(1,3):
        shutil.copyfile(sample, film / f"Two Parts (2025) - cd{i}.mp4")
    for i in range(1,6):
        shutil.copyfile(sample, show / f"Tides (2025) - S01E{i:02}.mp4")
    for root in (movies,tv):
        call(server, "add", root.name, root.name, root)
        call(server, "scan", root.name)
    movie = sql("SELECT id FROM media_item WHERE kind='movie'")
    series = sql("SELECT id FROM media_item WHERE kind='tv'")
    episodes = sql("SELECT id FROM media_item WHERE kind='episode' ORDER BY number").splitlines()
    assert len(episodes) == 5
    credentials = account(server, "viewer", "movies")
    server.cli("user", "grant", "viewer", "tv")
    with server.run("serve") as url:
        viewer, device, guest = API(url), API(url), API(url)
        viewer.login(credentials)
        device.login(credentials)
        play(guest, movie, code=401)
        play(viewer, episodes[0], "episode", code=404, context={"kind":"series", "id":movie})
        play(viewer, movie, code=404, file_id=sql("SELECT file_id FROM media_source WHERE item_id='" + episodes[0] + "'"))
        check_movie(sql, viewer, device, guest, movie)
        check_series(server, viewer, guest, series, episodes)
    server.env["PATH"] = str(folder)
    with server.run("serve") as url:
        viewer = API(url)
        viewer.login(credentials)
        assert play(viewer, movie)["playback"]["plan"]["action"] == "direct"
        mismatch = {"preset": "native", "max_height": 240, "hls": False}
        assert play(viewer, movie, profile=mismatch, code=422)["code"] == "no_compatible_output"
        assert play(viewer, movie, profile={**mismatch, "hls": True}, code=503)["code"] == "transcoder_unavailable"
        print("Original delivery and distinct capability and missing-transcoder errors passed")


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as root:
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        run(server, sql, Path(root))

#!/usr/bin/env python3
"""Check the subtitle files beside a film. Run it through heya_server.py."""

import http.client
import json
import os
import pathlib
import urllib.parse

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
USER, PASSWORD = os.environ["JELLYFIN_USER"], os.environ["JELLYFIN_PASSWORD"]
failed = []


def ask(path, token=None, body=None):
    own = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
    link = http.client.HTTPConnection(urllib.parse.urlsplit(URL).netloc, timeout=30)
    link.request("GET" if body is None else "POST", path, None if body is None else json.dumps(body),
                 own if path.startswith("/v1/") else
                 {"Authorization": 'MediaBrowser Client="Infuse", Device="TV"' + (f', Token="{token}"' if token else "")})
    answer = link.getresponse()
    data = answer.read()
    link.close()
    return answer.status, data, answer.headers


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


token = json.loads(ask("/Users/AuthenticateByName", body={"Username": USER, "Pw": PASSWORD})[1])["AccessToken"]
films = json.loads(ask("/Items?includeItemTypes=Movie&recursive=true", token)[1])["Items"]
item = next(film["Id"] for film in films if film["Name"] == "Blue Card")
place = sql(BOX, "SELECT p.path||'/'||s.external_path FROM file_streams s JOIN library_files f ON f.id=s.file_id"
                 " JOIN library_paths p ON p.id=f.library_path_id WHERE s.source='sidecar' AND s.codec='subrip'")
real = pathlib.Path(place).read_bytes()


def info(*formats):
    profile = {"SubtitleProfiles": [{"Format": name, "Method": "External"} for name in formats]}
    body = {"DeviceProfile": profile} if formats else {}
    source = json.loads(ask(f"/Items/{item}/PlaybackInfo", token, body)[1])["MediaSources"][0]
    return source, [s for s in source["MediaStreams"] if s["Type"] == "Subtitle"]


source, tracks = info()
beside, inside = tracks[0], tracks[1:]
expect("beside the film", (beside["DeliveryMethod"], beside["IsExternal"], beside["Index"]), ("External", True, 0))
expect("inside the film", {(t["DeliveryMethod"], "DeliveryUrl" in t) for t in inside}, {("Embed", False)})
own = beside["DeliveryUrl"]
expect("no token in the address", (token in own, "?" in own), (False, False))
expect("no row of the database", "Stored" in beside, False)
status, data, headers = ask(own)
expect("as it is", (status, data, headers["Content-Type"]), (200, real, "application/x-subrip; charset=utf-8"))
expect("not kept", (headers["Cache-Control"], headers["Referrer-Policy"]), ("private, no-store", "no-referrer"))
status, data, headers = ask(own.replace(".srt", ".js"))
events = json.loads(data)["TrackEvents"]
expect("as a list of lines", (status, headers["Content-Type"], len(events), events[1]), (200, "application/json", 6,
       {"Id": "2", "Text": "Line 2", "StartPositionTicks": 100_000_000, "EndPositionTicks": 150_000_000}))
inner = info("vtt")[1][1:]
expect("for an app that cannot look inside", {t["DeliveryMethod"] for t in inner}, {"External"})
for track, line in zip(inner, (b"Line 6", b"Styled 6")):
    status, data, headers = ask(track["DeliveryUrl"])
    expect(f"{line.decode()} from inside", (status, data[:6], line in data, headers["Content-Type"]),
           (200, b"WEBVTT", True, "text/vtt; charset=utf-8"))
    expect("not as it is", ask(track["DeliveryUrl"].replace(".vtt", ".srt"))[0], 501)
vtt = info("vtt", "ass")[1][0]["DeliveryUrl"]
status, data, headers = ask(vtt)
expect("as WebVTT", (status, data[:6], b"Line 6" in data, headers["Content-Type"]),
       (200, b"WEBVTT", True, "text/vtt; charset=utf-8"))
expect("keeps its own format", info("srt")[1][0]["DeliveryUrl"], own)
base = f"/Videos/{item}/{source['Id']}/Subtitles"
for what, path, wanted in (("without a start", f"{base}/0/Stream.srt", 200), ("from later on", f"{base}/0/500/Stream.srt", 501),
                           ("a format that it is not", f"{base}/0/0/Stream.ass", 501), ("a track inside", f"{base}/{inside[0]['Index']}/0/Stream.vtt", 200),
                           ("the picture", f"{base}/{len(tracks) + 40}/0/Stream.vtt", 404), ("no number", f"{base}/x/0/Stream.vtt", 400)):
    expect(what, ask(path)[0], wanted)
expect("wrong ID", ask(own.replace(source["Id"], "0" * 32))[0], 401)
expect("wrong token", ask(own + "?ApiKey=" + "0" * 32)[0], 401)
expect("ID of the title and a token", ask(own.replace(source["Id"], item), token)[0], 200)

# A film with a styled subtitle beside it, when the samples have one.
for film, name in [row.split("|") for row in sql(BOX, "SELECT m.entity_id,p.path||'/'||s.external_path FROM file_streams s"
                   " JOIN entity_files m ON m.file_id=s.file_id JOIN library_files f ON f.id=s.file_id"
                   " JOIN library_paths p ON p.id=f.library_path_id WHERE s.codec='ass' AND s.source='sidecar'").splitlines()]:
    tracks = json.loads(ask(f"/Items/{film}/PlaybackInfo", token, {})[1])["MediaSources"][0]["MediaStreams"]
    styled = next(t["DeliveryUrl"] for t in tracks if t["IsExternal"])
    status, data, headers = ask(styled)
    expect("styled", (status, data, headers["Content-Type"]),
           (200, pathlib.Path(name).read_bytes(), "text/x-ssa; charset=utf-8"))
    status, data, _ = ask(styled.replace(".ass", ".vtt"))
    expect("styled as WebVTT", (status, data[:6], b"Styled 1" in data), (200, b"WEBVTT", True))
    print("checked a styled subtitle")

# Heya's own player reads the same files.
own_token = json.loads(ask("/v1/sessions", body={"username": USER, "password": PASSWORD})[1])["token"]


def play(**more):
    status, data, _ = ask("/v1/play", own_token, {"item": item, "intent": "start", "profile": {
        "preset": "portable", "hls": False, "fragmented_mp4": True, "adaptive": False, "max_channels": 2,
        "containers": ["mp4"], "video_codecs": ["h264"], "audio_codecs": ["aac"], "subtitle_codecs": []}, **more})
    expect("Heya's own player starts", status, 201)
    return json.loads(data)


track = next(t["id"] for t in play()["subtitle_tracks"] if t["external"])
status, data, _ = ask(play(subtitle_track=track)["playback"]["subtitle_url"])
expect("Heya's own player", (status, data[:6], b"Line 6" in data), (200, b"WEBVTT", True))

sql(BOX, "UPDATE accounts SET is_admin=false,max_video_height=144")
expect("above the limits, for the stream that Heya makes", (ask(own)[0], ask(own, token)[0]), (200, 200))
sql(BOX, "UPDATE accounts SET may_convert_video=false")
expect("above the limits", (ask(own)[0], ask(own, token)[0]), (404, 404))
sql(BOX, "UPDATE accounts SET max_video_height=NULL,may_convert_video=true")
sql(BOX, "DELETE FROM library_access")
expect("without the library", (ask(own)[0], ask(own, token)[0]), (404, 404))
print(f"failed: {len(failed)}")
raise SystemExit(bool(failed))

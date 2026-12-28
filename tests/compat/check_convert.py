#!/usr/bin/env python3
"""Check the streams that Heya makes for Jellyfin apps, with `samples.py --conversion`. Run it through heya_server.py."""

import concurrent.futures
import http.client
import json
import os
import re
import subprocess
import urllib.parse
import zlib

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
USER, PASSWORD = os.environ["JELLYFIN_USER"], os.environ["JELLYFIN_PASSWORD"]
HOST = urllib.parse.urlsplit(URL).netloc
PROFILE = {
    "DirectPlayProfiles": [{"Type": "Video", "Container": "mkv,mp4", "VideoCodec": "h264", "AudioCodec": "aac,ac3"}],
    "TranscodingProfiles": [{"Type": "Video", "Protocol": "hls", "Container": "ts", "VideoCodec": "h264",
                             "AudioCodec": "aac", "Context": "Streaming"}],
    "SubtitleProfiles": [{"Format": "vtt", "Method": "External"}]}
failed = []


def ask(path, token=None, body=None, method=None, device="TV"):
    link = http.client.HTTPConnection(HOST, timeout=60)
    own = f', Token="{token}"' if token else ""
    link.request(method or ("GET" if body is None else "POST"), path, None if body is None else json.dumps(body),
                 {"Authorization": f'MediaBrowser Client="Test", Device="{device}"{own}'})
    answer = link.getresponse()
    data = answer.read()
    link.close()
    return answer.status, data, answer.headers


def expect(what, got, wanted=True):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


def sign_in(device="TV"):
    return json.loads(ask("/Users/AuthenticateByName", None, {"Username": USER, "Pw": PASSWORD}, device=device)[1])


def rows():
    return int(sql(BOX, "SELECT count(*) FROM playback_sessions"))


def info(item, profile=PROFILE, **more):
    """The first file, and the ID of this playing."""
    body = {**({"DeviceProfile": profile} if profile else {}), **more}
    answer = json.loads(ask(f"/Items/{item}/PlaybackInfo", token, body)[1])
    return (answer["MediaSources"] or [None])[0], answer


def begin(address):
    """The address of the stream, as a player without a token gets it."""
    status, _, headers = ask(address)
    return headers["Location"] if status == 302 else status


def lines(address):
    status, data, _ = ask(address)
    return [urllib.parse.urljoin(address, l) for l in data.decode().splitlines() if l and l[0] != "#"] if status == 200 else status


def parts(address):
    """The segments, through the list of qualities when there is one."""
    found = lines(address)
    return lines(found[0]) if isinstance(found, list) and "index.m3u8" in found[0] else found


def look(address):
    """What a segment has: codecs, height, loudness and the brightness where the box is."""
    status, data, _ = ask(address)
    if status != 200:
        return status
    probe = json.loads(subprocess.run(
        ["ffprobe", "-v", "error", "-show_entries", "stream=codec_name,height,color_space,color_primaries,color_range", "-of", "json", "-"],
        input=data, capture_output=True, check=True).stdout)
    streams = {s["codec_name"]: s.get("height") for s in probe["streams"]}
    colors = {s.get(k) for s in probe["streams"] if s.get("height") for k in ("color_space", "color_primaries", "color_range")}
    done = subprocess.run(["ffmpeg", "-v", "info", "-i", "-", "-map", "0:a", "-af", "volumedetect", "-f", "null", "-"],
                          input=data, capture_output=True)
    loud = float(re.search(rb"mean_volume: (\S+)", done.stderr)[1])
    height = max(filter(None, streams.values()))
    scale = height / 480
    box = f"crop={int(100 * scale)}:{int(20 * scale)}:{int(80 * scale)}:{int(410 * scale)},scale=1:1"
    grey = subprocess.run(["ffmpeg", "-v", "error", "-i", "-", "-map", "0:v", "-vf", box, "-frames:v", "1",
                           "-pix_fmt", "gray", "-f", "rawvideo", "-"], input=data, capture_output=True, check=True).stdout
    return {"codecs": sorted(streams), "height": height, "loud": loud > -60, "box": grey[0] > 220, "colors": colors == {"smpte170m", "tv"}}


first, second = sign_in(), sign_in("Mac")
token = first["AccessToken"]
films = {f["Name"]: f["Id"] for f in json.loads(ask("/Items?includeItemTypes=Movie&recursive=true", token)[1])["Items"]}
known, foreign = films["Known Card"], films["Foreign Card"]
files = sql(BOX, "SELECT string_agg(replace(id::text,'-',''),' ') FROM library_files").split()

# An app gets the file when it can play it, and an address when it cannot.
source, _ = info(known)
expect("a known film is not converted", (source["SupportsDirectPlay"], source.get("TranscodingUrl")), (True, None))
tracks = {(s["Type"], s.get("Codec")): s["Index"] for s in source["MediaStreams"]}
tone, silent = tracks["Audio", "ac3"], tracks["Audio", "aac"]
text, boxes = tracks["Subtitle", "subrip"], tracks["Subtitle", "hdmv_pgs_subtitle"]
expect("nor without a word about the app", info(foreign, None)[0]["SupportsDirectPlay"])
expect("nor for a text subtitle", info(known, SubtitleStreamIndex=text)[0]["SupportsDirectPlay"])
small, answer = info(known, MaxStreamingBitrate=700_000)
address, play = small["TranscodingUrl"], answer["PlaySessionId"]
expect("a lower quality is converted", (small["SupportsDirectPlay"], small["SupportsTranscoding"], small["TranscodingSubProtocol"],
                                        small["TranscodingContainer"]), (False, True, "hls", "ts"))
strange = info(foreign)[0]["TranscodingUrl"]
second_audio = info(known, AudioStreamIndex=silent, EnableDirectPlay=False)[0]["TranscodingUrl"]
drawn = info(known, SubtitleStreamIndex=boxes)[0]["TranscodingUrl"]
ways = {s["Index"]: s for s in small["MediaStreams"] if s["Type"] == "Subtitle"}
expect("text beside the stream", (ways[text]["DeliveryMethod"], b"Line 6" in ask(ways[text]["DeliveryUrl"])[1]), ("External", True))
expect("a picture is drawn", (ways[boxes]["DeliveryMethod"], ways[boxes].get("DeliveryUrl")), ("Encode", None))
none = info(foreign, {**PROFILE, "TranscodingProfiles": []})
expect("no HLS, no stream", (none[0], none[1]["ErrorCode"]), (None, "NoCompatibleStream"))
for name, one in (("quality", address), ("codec", strange), ("audio", second_audio), ("subtitle", drawn)):
    expect(f"{name}: no secret in the address", any(secret in one for secret in (token, *files)), False)
# AV1 goes out only when an app names it. This one says that it plays everything.
modern, every = films["Modern Card"], {**PROFILE, "DirectPlayProfiles": [{"Type": "Video"}]}
named = {**PROFILE, "DirectPlayProfiles": [{"Type": "Video", "VideoCodec": "h264,av1"}]}
eight = {**named, "CodecProfiles": [{"Type": "Video", "Codec": "av1", "Conditions": [
    {"Property": "VideoBitDepth", "Condition": "LessThanEqual", "Value": "8"}]}]}
for name, profile, direct in (("names nothing", every, False), ("names others", PROFILE, False), ("names it", named, True),
                              ("takes 8 bits", eight, False), ("says nothing at all", None, False)):
    found = info(modern, profile)[0]
    expect(f"AV1, an app that {name}", (found["SupportsDirectPlay"], bool(found.get("TranscodingUrl"))), (direct, not direct))
expect("AV1, an app that takes no stream", info(modern, eight, EnableTranscoding=False)[0]["SupportsDirectPlay"])
sql(BOX, "UPDATE accounts SET may_convert_video=false,is_admin=false")
expect("AV1, an account without conversion", info(modern, every)[0]["SupportsDirectPlay"])
sql(BOX, "UPDATE accounts SET may_convert_video=true,is_admin=true")
av1 = info(modern, every)[0]["TranscodingUrl"]

# What an administrator says of the device wins, both ways.
own = http.client.HTTPConnection(HOST, timeout=60)
own.request("POST", "/v1/sessions", json.dumps({"username": USER, "password": PASSWORD}), {"Content-Type": "application/json"})
own = json.loads(own.getresponse().read())["token"]


def heya(method, path, body=None):
    link = http.client.HTTPConnection(HOST, timeout=60)
    link.request(method, path, None if body is None else json.dumps(body),
                 {"Authorization": f"Bearer {own}", "Content-Type": "application/json"})
    answer = link.getresponse()
    return answer.status, answer.read()


def device():
    return next(s for s in json.loads(heya("GET", "/v1/admin/sessions")[1])
                if s["app"] == "jellyfin" and "TV" in s["client_name"])


def able(**what):
    return heya("PUT", f"/v1/admin/sessions/{device()['id']}/abilities", what)[0]


expect("a device that can play AV1", (able(av1=True), info(modern, every)[0]["SupportsDirectPlay"]), (204, True))
expect("a device that cannot, whatever the app says", (able(av1=False), info(modern, named)[0]["SupportsDirectPlay"]), (204, False))
expect("a device without 10 bits", (able(ten_bit=False), info(modern, named)[0]["SupportsDirectPlay"]), (204, False))
expect("other films stay as they are", info(known)[0]["SupportsDirectPlay"])
expect("a device for small pictures", (able(max_height=720), info(known)[0]["SupportsDirectPlay"]), (204, True))
expect("a size that there is not", able(max_height=100), 400)
expect("the list says it", (device()["abilities"]["max_height"], device()["abilities"]["av1"]), (720, None))
expect("back to what the app says", (able(), info(modern, named)[0]["SupportsDirectPlay"]), (204, True))
expect("a question about the address", ask(address, method="HEAD")[0], 200)
expect("none of this starts anything", rows(), 0)
expect("AV1, the file by itself", ask(f"/Videos/{modern}/stream?static=true", token)[0], 200)
pieces = parts(begin(av1))
expect("AV1 becomes H.264", [look(one)["codecs"] for one in (pieces[0], pieces[-2])], [["aac", "h264"]] * 2)
sql(BOX, "DELETE FROM playback_sessions")

# How fast the way is.
status, data, headers = ask("/Playback/BitrateTest?Size=1000000", token)
expect("a speed test", (status, len(data), len(zlib.compress(data)) > 990_000), (200, 1_000_000, True))
expect("a speed test, again", ask("/Playback/BitrateTest", token)[0], 200)
for size in ("0", "10000001", "x", "-1"):
    expect(f"a speed test of {size}", ask(f"/Playback/BitrateTest?Size={size}", token)[0], 400)
expect("only for a sign-in", ask("/Playback/BitrateTest?Size=10")[0], 401)

# The stream itself, one after the other. The films do not name their colors. Converted video does, because a
# player guesses them from the size. The second audio track comes with the video as it is.
for name, one, wanted in (("quality", address, {"height": 360, "box": False, "loud": True}),
                          ("codec", strange, {"height": 480, "box": False, "loud": True}),
                          ("audio", second_audio, {"height": 480, "box": False, "loud": False}),
                          ("subtitle", drawn, {"height": 480, "box": True, "loud": True})):
    target = begin(one)
    expect(f"{name}: starts", isinstance(target, str) and token not in target)
    found = parts(target)
    expect(f"{name}: covers the film", len(found) in range(12, 32))
    expect(f"{name}: a part in the middle", look(found[len(found) // 2]),
           {"codecs": ["aac", "h264"], "colors": name != "audio", **wanted})
    expect(f"{name}: with a token", ask(one, token)[0], 302)
expect("the row names title and way", sql(BOX, "SELECT DISTINCT mode||' '||(entity_id IS NOT NULL) FROM playback_sessions"), "transcode true")

# One name plays one stream.
sql(BOX, "DELETE FROM playback_sessions")
target = begin(address)
expect("again the same", begin(address), target)
with concurrent.futures.ThreadPoolExecutor(6) as pool:
    expect("at once the same", set(pool.map(begin, [address] * 6)), {target})
other = begin(address.replace("AllowAudioStreamCopy=false", "AllowAudioStreamCopy=true"))
expect("another wish is another stream", other != target and rows() == 1)
expect("the first has ended", parts(target), 404)
begin(address.replace(play, "0" * 32))
expect("another name plays beside it", (rows(), isinstance(parts(other), list)), (2, True))
expect("a long name", begin(address.replace(play, "a" * 65)), 400)
for n in range(9):
    begin(address.replace(play, f"many{n}"))
expect("not without end", rows(), 8)

# Another sign-in cannot end it. Its own reports do.
for name, how in (("a report", lambda who: ask("/Sessions/Playing/Stopped", who, {
        "ItemId": known, "MediaSourceId": source["Id"], "PlaySessionId": play, "PositionTicks": 300_000_000})),
                  ("a request", lambda who: ask(f"/Videos/ActiveEncodings?deviceId=x&playSessionId={play}", who, method="DELETE"))):
    target = begin(address)
    segment = parts(target)[0]
    before = rows()
    expect(f"{name} of another device", (how(second["AccessToken"])[0], rows()), (204, before))
    expect(f"{name} without a sign-in", how(None)[0], 401)
    expect(f"{name} ends it", (how(token)[0], rows(), ask(segment)[0]), (204, before - 1, 404))
    expect(f"{name} twice", how(token)[0], 204)

# Reading moves the end, and never beyond the sign-in.
session = first["SessionInfo"]["Id"]
sql(BOX, f"UPDATE account_sessions SET expires_at=now()+interval '1 hour' WHERE id='{session}'")
segment = parts(begin(address))[0]
left = "SELECT round(extract(epoch FROM max(expires_at)-now())/3600) FROM playback_sessions"
sql(BOX, "DELETE FROM playback_sessions WHERE expires_at>now()+interval '2 hours'")
expect("reads", ask(segment)[0], 200)
expect("not beyond the sign-in", sql(BOX, left), "1")
sql(BOX, f"UPDATE account_sessions SET expires_at=now()+interval '9 days' WHERE id='{session}'")
ask(segment)
expect("reading moves the end", sql(BOX, left), "4")

# The limits of the account.
sql(BOX, "UPDATE accounts SET is_admin=false,max_video_height=240; DELETE FROM playback_sessions")
limited = info(known, None)[0]
expect("above the limit without a word about the app", (limited["SupportsDirectPlay"], limited["SupportsTranscoding"]), (False, True))
wide = re.sub(r"&(VideoBitrate|MaxHeight)=\d+", "", limited["TranscodingUrl"])
wide = wide.replace("StreamCopy=false", "StreamCopy=true") + "&VideoBitrate=90000000&MaxHeight=4000"
for name, one in (("the address", limited["TranscodingUrl"]), ("a changed address", wide), ("an old address", address)):
    expect(f"{name} stays below", look(parts(begin(one))[0])["height"] <= 240)
expect("not the file", ask(f"/Videos/{known}/stream?static=true", token)[0], 403)
may = lambda: json.loads(ask("/Users/Me", token)[1])["Policy"]["EnableVideoPlaybackTranscoding"]
expect("the app may offer a quality", may())
sql(BOX, "UPDATE accounts SET may_convert_video=false; DELETE FROM playback_sessions")
expect("or not", may(), False)
expect("no conversion, no film", info(known)[1]["ErrorCode"], "NoCompatibleStream")
expect("nor by the address", begin(address), 404)
sql(BOX, "UPDATE accounts SET max_video_height=NULL")
expect("the file still plays", info(known)[0]["SupportsDirectPlay"])
expect("a foreign one does not", info(foreign)[1]["ErrorCode"], "NoCompatibleStream")
sql(BOX, "UPDATE accounts SET may_convert_video=true,max_streams=1")
begin(address)
expect("a second device has to wait", begin(re.sub("MediaSourceId=[^&]+", "x=1", address)), 401)
expect("also with its token", ask(re.sub("MediaSourceId=[^&]+", "x=1", address), second["AccessToken"], device="Mac")[0], 403)
one = begin(address)
other = begin(address.replace(play, "0" * 32))
expect("one stream at once also on one device", (rows(), parts(one), isinstance(parts(other), list)), (1, 404, True))
sql(BOX, "UPDATE accounts SET max_streams=NULL")

# What ends a stream that runs.
def ends(name, change, back, wanted):
    segment = parts(begin(strange))
    segment = segment[-1] if isinstance(segment, list) else segment
    sql(BOX, change)
    expect(f"{name} ends it", ask(segment)[0] in (401, 404, 409))
    expect(f"{name} refuses the next", begin(strange), wanted)
    sql(BOX, back)


ends("an age limit", "UPDATE accounts SET max_age=10", "UPDATE accounts SET max_age=NULL", 404)
movies = "FROM libraries WHERE kind='movies'"
ends("the library", f"DELETE FROM library_access WHERE library_id IN (SELECT id {movies})",
     f"INSERT INTO library_access(account_id,library_id) SELECT (SELECT id FROM accounts LIMIT 1),id {movies}", 404)
expect("plays again", isinstance(begin(strange), str))
expect("the switch", (sql(BOX, "UPDATE config SET value='false' WHERE key='jellyfin_api'"), begin(strange))[1], 404)
sql(BOX, "UPDATE config SET value='true' WHERE key='jellyfin_api'")
segment = parts(begin(strange))[-1]
expect("sign out", ask("/Sessions/Logout", token, {})[0], 204)
expect("ends it", (ask(segment)[0] in (401, 404), begin(strange)), (True, 401))
log = open(os.environ["HEYA_TEST_LOG"]).read()
expect("nothing secret in the log", [w for w in (token, "ticket=") if w in log], [])

print(f"{len(failed)} failed")
raise SystemExit(bool(failed))

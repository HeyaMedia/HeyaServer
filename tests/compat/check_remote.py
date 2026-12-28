#!/usr/bin/env python3
"""Check how one app controls another of the same account, and that nobody else can.
Run it through heya_server.py."""

import json
import os
import time
import urllib.error
import urllib.parse
import urllib.request

from heya_server import sql
from live import Live

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
WHO = {"Username": os.environ["JELLYFIN_USER"], "Pw": os.environ["JELLYFIN_PASSWORD"]}
failed = []


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


class App:
    def __init__(self, device, name=WHO["Username"]):
        self.device, self.token = device, None
        self.token = self.ask("/Users/AuthenticateByName", {**WHO, "Username": name})[1]["AccessToken"]
        self.me = self.ask("/Users/Me")[1]["Id"]

    def ask(self, path, body=None, method=None, **query):
        headers = {"Authorization": f'MediaBrowser Client="Remote", Device="{self.device}", '
                                    f'DeviceId="id-{self.device}", Version="1"'
                                    + (f', Token="{self.token}"' if self.token else "")}
        address = URL + path + ("?" + urllib.parse.urlencode(query) if query else "")
        data = None if body is None else json.dumps(body).encode()
        try:
            answer = urllib.request.urlopen(urllib.request.Request(address, data, headers, method=method), timeout=30)
        except urllib.error.HTTPError as error:
            answer = error
        with answer:
            data = answer.read()
            return answer.status, json.loads(data) if data and "json" in answer.headers["Content-Type"] else data

    def others(self, **query):
        return self.ask("/Sessions", controllableByUserId=self.me, **query)[1]

    def order(self, session, path, body=None, **query):
        return self.ask(f"/Sessions/{session}{path}", {} if body is None else body, "POST", **query)[0]


sql(BOX, """INSERT INTO accounts(username,password_hash) SELECT 'somebody else',password_hash FROM accounts LIMIT 1""")
tv, phone, stranger = App("TV"), App("Phone"), App("Other", "somebody else")
films = phone.ask("/Items", Recursive="true", IncludeItemTypes="Movie", Fields="MediaSources")[1]["Items"]
film = films[0]
source = film["MediaSources"][0]["Id"]

expect("nobody is there yet", phone.others(), [])
able = {"PlayableMediaTypes": ["Video"], "SupportedCommands": ["SetVolume", "Mute"], "SupportsMediaControl": True}
expect("what it can do", tv.ask("/Sessions/Capabilities/Full", able)[0], 204)
expect("not without a connection", phone.others(), [])
line = Live(f"/socket?ApiKey={tv.token}&deviceId=id-TV")
line.read(5)
found = phone.others()
expect("one device", [(d["DeviceName"], d["DeviceId"], d["Client"], d["PlayableMediaTypes"], d["SupportedCommands"],
                       d["SupportsRemoteControl"], "NowPlayingItem" in d) for d in found],
       [("TV", "id-TV", "Remote", ["Video"], ["SetVolume", "Mute"], True, False)])
session = found[0]["Id"]
expect("by its device", (len(phone.others(deviceId="id-TV")), len(phone.others(deviceId="x"))), (1, 0))
expect("without the question only itself", [d["DeviceName"] for d in phone.ask("/Sessions")[1]], ["Phone"])

play = {"playCommand": "PlayNow", "itemIds": film["Id"], "startPositionTicks": 30_000_000}
for what, status in (
        ("play", stranger.order(session, "/Playing", **play)),
        ("pause", stranger.order(session, "/Playing/Pause")),
        ("volume", stranger.order(session, "/Command", {"Name": "Mute"}))):
    expect(f"a stranger cannot {what}", status, 404)
expect("a stranger sees nobody", (stranger.others(), stranger.ask("/Sessions", controllableByUserId=tv.me)[0]), ([], 403))
expect("and nothing arrived", line.read(1), None)

expect("play", phone.order(session, "/Playing", mediaSourceId=source, audioStreamIndex=1, subtitleStreamIndex=-1, **play), 204)
news = line.read(5)
expect("the order", (news["MessageType"], {k: v for k, v in news["Data"].items() if k != "MediaSourceId"}),
       ("Play", {"ItemIds": [film["Id"]], "PlayCommand": "PlayNow", "StartPositionTicks": 30_000_000,
                 "AudioStreamIndex": 1, "SubtitleStreamIndex": -1, "ControllingUserId": tv.me}))
own = news["Data"]["MediaSourceId"]
mine = {s["Id"] for f in tv.ask("/Items", ids=film["Id"], Fields="MediaSources")[1]["Items"] for s in f["MediaSources"]}
expect("the version by the ID of the TV", own in mine, True)
report = {"ItemId": film["Id"], "MediaSourceId": own, "PositionTicks": 30_000_000, "CanSeek": True,
          "IsPaused": True, "VolumeLevel": 40, "AudioStreamIndex": 1, "SubtitleStreamIndex": -1}
expect("it reports", tv.ask("/Sessions/Playing/Progress", report)[0], 204)
now = phone.others()[0]
state = now["PlayState"]
expect("what it plays", (now["NowPlayingItem"]["Id"], state["PositionTicks"], state["IsPaused"], state["CanSeek"],
                         state["VolumeLevel"], state["AudioStreamIndex"], state["SubtitleStreamIndex"]),
       (film["Id"], 30_000_000, True, True, 40, 1, -1))
expect("the version by the ID of the phone", state["MediaSourceId"] in {s["Id"] for s in film["MediaSources"]}, True)

for path, query, wanted in (("Unpause", {}, {"Command": "Unpause"}), ("nexttrack", {}, {"Command": "NextTrack"}),
                            ("Seek", {"seekPositionTicks": 70}, {"Command": "Seek", "SeekPositionTicks": 70})):
    expect(path, phone.order(session, f"/Playing/{path}", **query), 204)
    news = line.read(5)
    expect(f"{path} arrives", (news["MessageType"], news["Data"]), ("Playstate", {**wanted, "ControllingUserId": tv.me}))
expect("the volume", phone.order(session, "/Command", {"Name": "SetVolume", "Arguments": {"Volume": "30"}}), 204)
news = line.read(5)
expect("it arrives", (news["MessageType"], news["Data"]),
       ("GeneralCommand", {"Name": "SetVolume", "Arguments": {"Volume": "30"}, "ControllingUserId": tv.me}))
expect("what is not there", [phone.order(session, "/Playing/Explode"), phone.order(session, "/Command", {"Name": "Reboot"}),
                             phone.order(session, "/Playing", playCommand="PlayNow", itemIds="0" * 32),
                             phone.order("0" * 32, "/Playing/Pause")], [400, 400, 404, 404])

expect("it stops", tv.ask("/Sessions/Playing/Stopped", report)[0], 204)
expect("and shows nothing", "NowPlayingItem" in phone.others()[0], False)

again = Live(f"/socket?ApiKey={tv.token}&deviceId=id-TV")
again.read(5)
line.line.close()
time.sleep(1)
expect("a new connection takes over", (phone.order(session, "/Playing/Pause"), again.read(5)["Data"]["Command"]), (204, "Pause"))
tv.ask("/Sessions/Logout", {})
for _ in range(20):
    if not (left := phone.others()):
        break
    time.sleep(0.5)
expect("gone after the sign-out", (left, phone.order(session, "/Playing/Pause")), ([], 404))

# The pictures over the seek bar, when a film of the samples has some.
for item in phone.ask("/Items", ids=",".join(f["Id"] for f in films), Fields="Trickplay,MediaSources")[1]["Items"]:
    expect("a map for each film", isinstance(item["Trickplay"], dict), True)
    for version, sizes in item["Trickplay"].items():
        for width, info in sizes.items():
            count = -(-info["ThumbnailCount"] // (info["TileWidth"] * info["TileHeight"]))
            path = f"/Videos/{item['Id']}/Trickplay/{width}/"
            status, data = phone.ask(path + "0.jpg", mediaSourceId=version)
            expect("a sheet", (status, data[:2]), (200, b"\xff\xd8"))
            expect("no other sheet", [phone.ask(path + name, mediaSourceId=version)[0]
                                      for name in (f"{count}.jpg", "x.jpg", "0.png")], [404] * 3)
            expect("nor for a stranger", stranger.ask(path + "0.jpg", mediaSourceId=version)[0], 404)
            status, data = phone.ask(path + "tiles.m3u8")
            sheets = [line for line in data.decode().splitlines() if not line.startswith("#")]
            expect("a list of the sheets", (status, len(sheets)), (200, count))
            with urllib.request.urlopen(URL + path + sheets[-1], timeout=30) as answer:
                expect("which open without a token", answer.read(2), b"\xff\xd8")
            print("looked at the seek-bar pictures of", item["Name"])
expect("not in a list", any("Trickplay" in f and f["Trickplay"] for f in
                            phone.ask("/Items", Recursive="true", Fields="Trickplay")[1]["Items"]), False)
expect("no live television", (phone.ask("/LiveTv/Channels")[0], phone.ask("/LiveTv/Channels")[1]["Items"]), (200, []))

print(f"failed: {len(failed)}")
raise SystemExit(bool(failed))

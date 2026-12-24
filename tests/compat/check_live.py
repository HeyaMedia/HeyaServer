#!/usr/bin/env python3
"""Check the live connection of an app: what it says, to whom, and what ends it. Run it through heya_server.py."""

import base64
import json
import os
import socket
import struct
import time
import urllib.error
import urllib.parse
import urllib.request

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
SLOW = os.environ.get("HEYA_TEST_SLOW")
failed, token = [], None


def ask(path, body=None, method=None, **query):
    headers = {"Authorization": 'MediaBrowser Client="Live", Device="TV", DeviceId="1", Version="1"'
               + (f', Token="{token}"' if token else "")}
    address = URL + path + ("?" + urllib.parse.urlencode(query) if query else "")
    data = None if body is None else json.dumps(body).encode()
    try:
        answer = urllib.request.urlopen(urllib.request.Request(address, data, headers, method=method), timeout=30)
    except urllib.error.HTTPError as error:
        answer = error
    with answer:
        data = answer.read()
        return answer.status, json.loads(data) if data and "json" in answer.headers["Content-Type"] else data


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


class Live:
    """A small client for the connection, because Python has none."""

    def __init__(self, path):
        place = urllib.parse.urlparse(URL)
        self.line = socket.create_connection((place.hostname, place.port), 10)
        self.line.sendall((f"GET {path} HTTP/1.1\r\nHost: {place.netloc}\r\nConnection: Upgrade\r\n"
                           "Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: "
                           + base64.b64encode(os.urandom(16)).decode() + "\r\n\r\n").encode())
        head = b""
        while b"\r\n\r\n" not in head:
            head += self.line.recv(1) or b"\r\n\r\n"
        self.status = int(head.split()[1])

    def exactly(self, size):
        data = b""
        while len(data) < size:
            part = self.line.recv(size - len(data))
            if not part:
                raise ConnectionError
            data += part
        return data

    def read(self, seconds):
        """The next message, "closed", or None when nothing comes. The one about new titles, which comes
        at any time, is left out unless this check waits for it."""
        found = self.any(seconds)
        if isinstance(found, dict) and found["MessageType"] == "LibraryChanged" and not SLOW:
            return self.read(seconds)
        return found

    def any(self, seconds):
        self.line.settimeout(seconds)
        try:
            kind, size = self.exactly(2)
            if size == 126:
                size = struct.unpack(">H", self.exactly(2))[0]
            elif size == 127:
                size = struct.unpack(">Q", self.exactly(8))[0]
            data = self.exactly(size)
        except TimeoutError:
            return None
        except ConnectionError:
            return "closed"
        return json.loads(data) if kind & 15 == 1 else "closed" if kind & 15 == 8 else self.any(seconds)

    def say(self, message):
        data = json.dumps(message).encode()
        self.line.sendall(bytes([129, 128 | len(data)]) + bytes(4) + data)


def titles(message):
    return {one["ItemId"] for one in message["Data"]["UserDataList"]} if isinstance(message, dict) else message


token = ask("/Users/AuthenticateByName", {"Username": os.environ["JELLYFIN_USER"],
                                          "Pw": os.environ["JELLYFIN_PASSWORD"]})[1]["AccessToken"]
me = ask("/Users/Me")[1]["Id"]
sql(BOX, "UPDATE accounts SET is_admin=false")
views = {view["CollectionType"]: view["Id"] for view in ask("/UserViews")[1]["Items"]}
film = ask("/Items", parentId=views["movies"])[1]["Items"][0]["Id"]
show = ask("/Items", parentId=views["tvshows"])[1]["Items"][0]["Id"]
season = ask(f"/Shows/{show}/Seasons")[1]["Items"][1]["Id"]
episode = ask(f"/Shows/{show}/Episodes", seasonId=season)[1]["Items"][0]["Id"]

expect("no sign-in", Live("/socket").status, 401)
expect("a wrong token", Live("/socket?ApiKey=" + "0" * len(token)).status, 401)
live, other = Live(f"/socket?ApiKey={token}&deviceId=1"), Live(f"/socket?api_key={token}")
expect("open", (live.status, other.status), (101, 101))
hello = live.read(5)
expect("the greeting", (hello["MessageType"], hello["Data"], len(hello["MessageId"])), ("ForceKeepAlive", 60, 32))
live.say({"MessageType": "KeepAlive"})
expect("a sign of life", live.read(5)["MessageType"], "KeepAlive")
live.say({"MessageType": "SessionsStart", "Data": "0,1500"})
expect("quiet when nothing happens", live.read(7), None)

if SLOW:
    # Libraries are looked at once a minute.
    sql(BOX, f"UPDATE entities SET added_at=now(),changed_at=now() WHERE id='{film}'")
    news = live.read(70)
    # The titles of the first scan can still be among them.
    expect("a new film", (news["MessageType"], film in news["Data"]["ItemsAdded"],
                          views["movies"] in news["Data"]["CollectionFolders"]), ("LibraryChanged", True, True))
    print(f"failed: {len(failed)}")
    raise SystemExit(bool(failed))

ask(f"/UserPlayedItems/{film}", {}, "POST")
news = live.read(8)
expect("a film was watched", (news["MessageType"], news["Data"]["UserId"], titles(news)), ("UserDataChanged", me, {film}))
expect("and its mark", news["Data"]["UserDataList"][0]["Played"], True)
expect("told once", live.read(6), None)
ask(f"/UserPlayedItems/{film}", None, "DELETE")
news = live.read(8)
expect("the mark is gone", (titles(news), news["Data"]["UserDataList"][0]["Played"]), ({film}, False))
ask(f"/UserFavoriteItems/{film}", {}, "POST")
news = live.read(8)
expect("a favourite", (titles(news), news["Data"]["UserDataList"][0]["IsFavorite"]), ({film}, True))
ask(f"/UserPlayedItems/{episode}", {}, "POST")
expect("an episode with its season and show", titles(live.read(8)), {episode, season, show})

# A long show at once: every episode is told, in messages of 50.
sql(BOX, f"""WITH made AS (
    INSERT INTO entities(id,library_id,parent_id,kind,entity_key,title,display_title,sort_title,available)
    SELECT gen_random_uuid(),library_id,parent_id,kind,entity_key||'/'||n,'Long '||n,'Long '||n,'long '||n,true
    FROM entities, generate_series(1,120) n WHERE id='{episode}' RETURNING id)
  INSERT INTO tv_episodes(id,episode_number) SELECT id,1000+row_number() OVER () FROM made""")
ask(f"/UserPlayedItems/{episode}", None, "DELETE")
expect("one mark goes", titles(live.read(8)), {episode, season, show})
ask(f"/UserPlayedItems/{season}", {}, "POST")
told, marks = set(), []
while isinstance(news := live.read(7), dict):
    marks.append(len(news["Data"]["UserDataList"]))
    told |= titles(news)
long = {one["Id"] for one in ask(f"/Shows/{show}/Episodes", seasonId=season)[1]["Items"]}
expect("a long show", (len(long) > 120, long - told, {season, show} <= told, max(marks)), (True, set(), True, 50))

# A player reports its place. The app hears of it when the player has stopped.
began = time.monotonic()
for second in range(1, 4):
    ask("/Sessions/Playing/Progress", {"ItemId": film, "PositionTicks": second * 20_000_000})
    time.sleep(2)
news = live.read(30)
expect("the place", (titles(news), time.monotonic() - began > 15), ({film}, True))

# What the account may not see is not told, and a change of the rights counts at once.
sql(BOX, f"UPDATE entities SET min_age=16 WHERE id='{film}'")
sql(BOX, "UPDATE accounts SET max_age=12,show_unrated=true")
sql(BOX, f"UPDATE entity_progress SET play_count=play_count+1,updated_at=now() WHERE entity_id='{film}'")
expect("a film above the age limit", live.read(8), None)
sql(BOX, "UPDATE accounts SET max_age=NULL")
many = [Live(f"/socket?ApiKey={token}") for _ in range(7)]
expect("a limit for an account", [one.status for one in many], [101] * 6 + [429])
sql(BOX, "UPDATE config SET value='false' WHERE key='jellyfin_api'")
while (last := other.read(8)) not in ("closed", None):
    pass
expect("ends with the switch", last, "closed")
sql(BOX, "UPDATE config SET value='true' WHERE key='jellyfin_api'")
again = Live(f"/socket?ApiKey={token}")
again.read(5)
ask("/Sessions/Logout", {})
while (last := again.read(8)) not in ("closed", None):
    pass
expect("ends with the sign-out", last, "closed")

print(f"failed: {len(failed)}")
raise SystemExit(bool(failed))

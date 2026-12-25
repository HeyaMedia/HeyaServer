#!/usr/bin/env python3
"""Check watched marks, saved titles, reports of players and the answer before
playing. Run it through heya_server.py."""

import json
import os
import urllib.error
import urllib.parse
import urllib.request

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
failed, token = [], None


def ask(path, body=None, method=None, **query):
    url = URL + path + ("?" + urllib.parse.urlencode(query) if query else "")
    headers = {"Authorization": 'MediaBrowser Client="Infuse", Device="TV"' +
               (f', Token="{token}"' if token else "")}
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(url, data, headers, method=method)
    try:
        answer = urllib.request.urlopen(request, timeout=30)
    except urllib.error.HTTPError as error:
        answer = error
    with answer:
        data = answer.read()
        kind = answer.headers.get("Content-Type") or ""
        return answer.status, json.loads(data) if data and "json" in kind else data


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


def marks(item, *names):
    data = ask(f"/Items/{item}")[1]["UserData"]
    return tuple(data[name] for name in names)


def names(path="/Items", **query):
    return [item["Name"] for item in ask(path, **query)[1]["Items"]]


signed_in = ask("/Users/AuthenticateByName", {"Username": os.environ["JELLYFIN_USER"],
                                              "Pw": os.environ["JELLYFIN_PASSWORD"]})[1]
token, me = signed_in["AccessToken"], signed_in["User"]["Id"]
views = {view["CollectionType"]: view["Id"] for view in ask("/UserViews")[1]["Items"]}
film = ask("/Items", searchTerm="blue", recursive="true", includeItemTypes="Movie")[1]["Items"][0]["Id"]
show = ask("/Items", parentId=views["tvshows"])[1]["Items"][0]["Id"]
season = ask(f"/Shows/{show}/Seasons")[1]["Items"][1]["Id"]
episodes = [e["Id"] for e in ask(f"/Shows/{show}/Episodes", seasonId=season)[1]["Items"]]

# Watched marks, in the new and the old address.
code, data = ask(f"/UserPlayedItems/{film}", method="POST")
expect("watched", (code, data["Played"], data["PlayCount"], data["ItemId"]), (200, True, 1, film))
expect("found as watched", names(parentId=views["movies"], isPlayed="true"), ["Blue Card"])
code, data = ask(f"/Users/{me}/PlayedItems/{film}", method="DELETE")
expect("not watched", (code, data["Played"], data["PlayCount"]), (200, False, 0))
code, data = ask(f"/UserPlayedItems/{season}", method="POST")
expect("a season", (code, data["Played"], data["UnplayedItemCount"]), (200, True, 0))
expect("its episodes", [marks(e, "Played")[0] for e in episodes], [True] * len(episodes))
ask(f"/UserPlayedItems/{season}", method="DELETE")
expect("the first one again", marks(episodes[0], "Played"), (False,))

# The account's own list.
for path in (f"/UserFavoriteItems/{film}", f"/Users/{me}/FavoriteItems/{show}"):
    code, data = ask(path, method="POST")
    expect(f"saved {path}", (code, data["IsFavorite"]), (200, True))
ask(f"/UserFavoriteItems/{film}", method="POST")
found = {"recursive": "true", "includeItemTypes": "Movie,Series"}
expect("two saved", len(names(filters="IsFavorite", **found)), 2)
expect("saved films", names(parentId=views["movies"], isFavorite="true"), ["Blue Card"])
expect("the others", "Blue Card" in names(parentId=views["movies"], isFavorite="false"), False)
expect("among named", names(ids=f"{film},{episodes[0]}", filters="IsFavorite"), ["Blue Card"])
expect("in Heya's own list", sql(BOX, "SELECT count(*) FROM list_items i JOIN lists l ON l.id=i.list_id"
                                      " WHERE l.type='saved'"), "2")
ask(f"/UserFavoriteItems/{show}", method="DELETE")
expect("not saved", marks(show, "IsFavorite"), (False,))

# What an app asks before it plays.
code, info = ask(f"/Items/{film}/PlaybackInfo", {"UserId": me, "DeviceProfile": {"Name": "x"}})
source = info["MediaSources"][0]
expect("playback", (code, len(info["PlaySessionId"]), "ErrorCode" in info, source["SupportsDirectPlay"]),
       (200, 32, False, True))
expect("one version by ID", len(ask(f"/Items/{film}/PlaybackInfo", mediaSourceId=source["Id"])[1]["MediaSources"]), 1)
expect("another account's", ask(f"/Items/{film}/PlaybackInfo", {"UserId": "0" * 31 + "1"})[0], 403)
expect("a series has no file", ask(f"/Items/{show}/PlaybackInfo", {})[1]["ErrorCode"], "NoCompatibleStream")
expect("a broken body", ask(f"/Items/{film}/PlaybackInfo", [1])[0], 400)
expect("nothing before it", ask(f"/Items/{film}/Intros")[1]["TotalRecordCount"], 0)

# Reports. The film is two minutes long.
second = 10_000_000
length = source["RunTimeTicks"]
at = {"ItemId": film, "MediaSourceId": source["Id"], "PlaySessionId": info["PlaySessionId"], "CanSeek": True}
expect("start", ask("/Sessions/Playing", {**at, "PositionTicks": 0})[0], 204)
expect("start says nothing", marks(film, "PlaybackPositionTicks"), (0,))
expect("progress", ask("/Sessions/Playing/Progress", {**at, "PositionTicks": 30 * second, "IsPaused": True})[0], 204)
expect("position", marks(film, "PlaybackPositionTicks", "Played"), (30 * second, False))
expect("to continue", names("/UserItems/Resume"), ["Blue Card"])
expect("start keeps it", ask("/Sessions/Playing", {**at, "PositionTicks": 0})[0], 204)
ask("/Sessions/Playing/Progress", {**at, "PositionTicks": 0})
ask("/Sessions/Playing/Stopped", {**at, "PositionTicks": 90 * second, "Failed": True})
expect("still there", marks(film, "PlaybackPositionTicks"), (30 * second,))
expect("ping", ask("/Sessions/Playing/Ping", method="POST", playSessionId="1")[0], 204)
expect("old progress", ask(f"/Users/{me}/PlayingItems/{film}/Progress", method="POST", positionTicks=40 * second)[0], 204)
expect("old position", marks(film, "PlaybackPositionTicks"), (40 * second,))
expect("the end", ask("/Sessions/Playing/Stopped", {**at, "PositionTicks": length - second})[0], 204)
expect("finished, and begins anew", marks(film, "Played", "PlaybackPositionTicks"), (True, 0))
expect("nothing to continue", names("/UserItems/Resume"), [])
expect("a play by this device", sql(BOX, "SELECT count(*),max(device_name) FROM play_events"), "1|Infuse, TV")
expect("an episode", ask("/Sessions/Playing/Stopped", {"ItemId": episodes[0], "PositionTicks": 10**12})[0], 204)
expect("the next one", [i["Id"] for i in ask("/Shows/NextUp")[1]["Items"]], [episodes[1]])
expect("no title", ask("/Sessions/Playing/Progress", {"PositionTicks": 5})[0], 400)
code, data = ask(f"/UserItems/{film}/UserData", {"Played": False, "IsFavorite": False, "PlaybackPositionTicks": 20 * second})
expect("several marks", (code, data["Played"], data["IsFavorite"], data["PlaybackPositionTicks"]),
       (200, False, False, 20 * second))

# Without a right to the library, and without a sign-in.
before = sql(BOX, "SELECT string_agg(p::text,',' ORDER BY entity_id) FROM entity_progress p")
sql(BOX, "UPDATE accounts SET is_admin=false")
sql(BOX, "DELETE FROM library_access WHERE library_id IN (SELECT id FROM libraries WHERE kind='movies')")
requests = (("POST", f"/UserPlayedItems/{film}", None), ("DELETE", f"/UserPlayedItems/{film}", None),
            ("POST", f"/UserFavoriteItems/{film}", None), ("DELETE", f"/UserFavoriteItems/{film}", None),
            ("GET", f"/UserItems/{film}/UserData", None), ("POST", f"/UserItems/{film}/UserData", {"Played": True}),
            ("POST", f"/Items/{film}/PlaybackInfo", {}), ("POST", "/Sessions/Playing", at),
            ("POST", "/Sessions/Playing/Progress", {**at, "PositionTicks": 50 * second}),
            ("POST", "/Sessions/Playing/Stopped", {**at, "PositionTicks": 50 * second}))
for method, path, body in requests:
    expect(f"hidden {method} {path}", ask(path, body, method)[0], 404)
expect("nothing to continue without the library", names("/UserItems/Resume"), [])
token = None
for method, path, body in requests:
    expect(f"signed out {method} {path}", ask(path, body, method)[0], 401)
after = sql(BOX, "SELECT string_agg(p::text,',' ORDER BY entity_id) FROM entity_progress p")
expect("a refused request changes nothing", after == before, True)

print(f"failed: {len(failed)}")
raise SystemExit(bool(failed))

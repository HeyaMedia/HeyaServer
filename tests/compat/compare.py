#!/usr/bin/env python3
"""Compare Heya's Jellyfin API with a real Jellyfin server.

    compare.py save FILE     walk the server and save its answers
    compare.py check FILE    walk the server and report what differs from FILE

The server comes from JELLYFIN_URL, JELLYFIN_USER and JELLYFIN_PASSWORD, so
`reference.py SAMPLES -- compare.py save FILE` saves the real answers. Both
servers must hold the library of samples.py. The walk is the one of Infuse in
Direct Mode, as others recorded it. It changes the watched state of an episode.

Compared are the status, the media type and the shape of the JSON: which fields
exist and of what type. Values differ between servers, so only a few count.
"""

import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

from reference import CLIENT, Server

LIST = ("DateCreated,Etag,Genres,MediaSources,AlternateMediaSources,Overview,ParentId,Path,"
        "ProviderIds,SortName,RecursiveItemCount,ChildCount")
PROFILE = {
    "MaxStaticBitrate": 200000000, "MaxStreamingBitrate": 200000000,
    "SubtitleProfiles": [{"Format": f, "Method": "External"} for f in ("vtt", "ass", "ssa")],
    "TranscodingProfiles": [{"Type": "Video", "Container": "ts", "Protocol": "hls",
                             "VideoCodec": "h264,hevc", "AudioCodec": "aac",
                             "Context": "Streaming", "MaxAudioChannels": "2"}],
}
# Values that must be equal, by the last part of their place in the answer.
SAME = {"Type", "MediaType", "CollectionType", "Name", "IndexNumber", "ParentIndexNumber",
        "ProductionYear", "TotalRecordCount", "StartIndex", "Protocol", "Container", "Codec",
        "OfficialRating", "Played", "SupportsDirectPlay", "IsFolder", "VideoRangeType",
        "SeriesName", "SeasonName", "LocationType", "UnplayedItemCount"}


class Walk:
    def __init__(self, url, user, password):
        self.server, self.seen = Server(url), {}
        self.user, self.password = user, password

    def ask(self, name, method, path, body=None, headers=None, token=True, **query):
        server = self.server
        auth = CLIENT + (f', Token="{server.token}"' if token and server.token else "")
        url = server.url + path + ("?" + urllib.parse.urlencode(query) if query else "")
        request = urllib.request.Request(
            url, None if body is None else json.dumps(body).encode(),
            {"Authorization": auth, "Content-Type": "application/json", **(headers or {})},
            method=method)
        try:
            answer = urllib.request.urlopen(request, timeout=30)
        except urllib.error.HTTPError as e:
            answer = e
        with answer:
            data, kind = answer.read(), (answer.headers.get("Content-Type") or "").split(";")[0]
            found = {"status": answer.status, "kind": kind,
                     "length": "Content-Length" in answer.headers,
                     "ranges": answer.headers.get("Accept-Ranges"),
                     "etag": "ETag" in answer.headers}
        if kind == "application/json" and data:
            found["json"] = json.loads(data)
        self.seen[name] = found
        return found.get("json")

    def run(self):
        ask, me = self.ask, None
        ask("info public", "GET", "/System/Info/Public", token=False)
        ask("wrong password", "POST", "/Users/AuthenticateByName",
            {"Username": self.user, "Pw": "wrong"}, token=False)
        found = ask("sign in", "POST", "/Users/AuthenticateByName",
                    {"Username": self.user, "Pw": self.password, "Password": self.password},
                    token=False)
        self.server.token, me = found["AccessToken"], found["User"]["Id"]
        ask("no token", "GET", "/UserViews", token=False, userId=me)
        ask("me", "GET", f"/Users/{me}")
        ask("users me", "GET", "/Users/Me")
        ask("info", "GET", "/System/Info")
        views = ask("views", "GET", "/UserViews", userId=me)["Items"]
        view = {v.get("CollectionType"): v["Id"] for v in views}
        for name in ("/UserViews/GroupingOptions", "/Plugins", "/Packages",
                     "/Library/VirtualFolders"):
            ask(name, "GET", name, **({"userId": me} if "User" in name else {}))
        ask("display", "GET", "/DisplayPreferences/usersettings", userId=me, client="emby")

        def items(name, **query):
            return ask(name, "GET", "/Items", userId=me, fields=LIST, **query)["Items"]

        order = {"sortBy": "SortName", "sortOrder": "Ascending", "recursive": "true"}
        films = items("films", parentId=view["movies"], includeItemTypes="Movie", limit=50,
                      startIndex=0, excludeLocationTypes="Virtual", **order)
        items("films page 2", parentId=view["movies"], includeItemTypes="Movie", limit=2,
              startIndex=2, **order)
        shows = items("shows", parentId=view["tvshows"], includeItemTypes="Series", limit=50, **order)
        items("mixed", includeItemTypes="Movie,Series,Episode", limit=50, **order)
        items("search", searchTerm="card", includeItemTypes="Movie,Series,Episode", limit=20,
              recursive="true")
        items("nothing found", searchTerm="zzzzqq", includeItemTypes="Movie", recursive="true")
        ask("persons", "GET", "/Persons", userId=me, searchTerm="ada", limit=20)
        for kind, name in (("movies", "latest films"), ("tvshows", "latest shows")):
            ask(name, "GET", "/Items/Latest", userId=me, parentId=view[kind], limit=20, fields=LIST)
        film = {f["Name"]: f for f in films}
        blue, two, show = film["Blue Card"], film["Two Sizes"], shows[0]["Id"]
        for name, item in (("film", blue["Id"]), ("film versions", two["Id"]), ("show", show),
                           ("view", view["movies"])):
            ask(name, "GET", f"/Items/{item}", userId=me)
        ask("unknown item", "GET", "/Items/" + "0" * 31 + "1", userId=me)
        ask("bad id", "GET", "/Items/xyz", userId=me)
        seasons = ask("seasons", "GET", f"/Shows/{show}/Seasons", userId=me, limit=200,
                      fields=LIST)["Items"]
        season = next(s["Id"] for s in seasons if s.get("IndexNumber") == 1)
        episodes = ask("episodes", "GET", f"/Shows/{show}/Episodes", userId=me, seasonId=season,
                       fields=LIST)["Items"]
        first = episodes[0]["Id"]
        ask("episode", "GET", f"/Items/{first}", userId=me)
        for name in ("LocalTrailers", "SpecialFeatures"):
            ask(name, "GET", f"/Items/{blue['Id']}/{name}", userId=me)
        ask("segments", "GET", f"/MediaSegments/{blue['Id']}")

        image, tag = f"/Items/{blue['Id']}/Images", blue["ImageTags"]["Primary"]
        ask("poster", "GET", f"{image}/Primary", tag=tag)
        ask("poster small", "GET", f"{image}/Primary", tag=tag, maxWidth=100, format="jpg")
        ask("backdrop", "GET", f"{image}/Backdrop/0", tag=blue["BackdropImageTags"][0])
        ask("no logo", "GET", f"{image}/Logo")

        source = blue["MediaSources"][0]["Id"]
        info = ask("playback", "POST", f"/Items/{blue['Id']}/PlaybackInfo", {
            "UserId": me, "MediaSourceId": source, "DeviceProfile": PROFILE, "IsPlayback": True,
            "EnableDirectPlay": True, "AutoOpenLiveStream": True,
            "MaxStreamingBitrate": 200000000, "DirectPlayProtocols": ["Http"]}, userId=me)
        stream = f"/Videos/{blue['Id']}/stream"
        for name, value in (("range start", "bytes=0-99"), ("range middle", "bytes=5000-5099"),
                            ("range last", "bytes=-100"), ("range outside", "bytes=99999999999-")):
            ask(name, "GET", stream, headers={"Range": value}, MediaSourceId=source, Static="true")
        ask("stream head", "HEAD", stream, MediaSourceId=source, Static="true")
        for track in info["MediaSources"][0]["MediaStreams"]:
            if track.get("DeliveryUrl"):
                path, _, query = track["DeliveryUrl"].partition("?")
                ask(f"subtitle {track['Codec']}", "GET", path,
                    **dict(urllib.parse.parse_qsl(query)))

        # Play the first episode halfway, look at resume, finish it, look at what is next.
        source = episodes[0]["MediaSources"][0]
        state = {"ItemId": first, "MediaSourceId": source["Id"], "PlaySessionId": "check",
                 "PlayMethod": "DirectStream", "PositionTicks": 0, "IsPaused": False,
                 "CanSeek": True}
        half = source["RunTimeTicks"] // 2
        ask("playing", "POST", "/Sessions/Playing", state)
        ask("progress", "POST", "/Sessions/Playing/Progress", {**state, "PositionTicks": half})
        ask("stopped", "POST", "/Sessions/Playing/Stopped", {**state, "PositionTicks": half})
        ask("resume", "GET", "/UserItems/Resume", userId=me, limit=40, mediaTypes="Video", fields=LIST)
        ask("episode halfway", "GET", f"/Items/{first}", userId=me)
        ask("watched", "POST", f"/UserPlayedItems/{first}", userId=me)
        ask("resume empty", "GET", "/UserItems/Resume", userId=me, limit=40, mediaTypes="Video")
        ask("next up", "GET", "/Shows/NextUp", userId=me, limit=20, fields=LIST)
        ask("not watched", "DELETE", f"/UserPlayedItems/{first}", userId=me)
        ask("logout", "POST", "/Sessions/Logout")
        ask("after logout", "GET", "/Users/Me")
        return self.seen


def shape(value, place="", out=None):
    """Every place in an answer with its type. Lists fold into one element."""
    out = {} if out is None else out
    if isinstance(value, dict):
        out.setdefault(place, set()).add("object")
        for key, inner in value.items():
            shape(inner, f"{place}.{key}", out)
    elif isinstance(value, list):
        out.setdefault(place, set()).add("list")
        for inner in value:
            shape(inner, f"{place}[]", out)
    else:
        kind = {bool: "bool", int: "number", float: "number", str: "text"}.get(type(value), "null")
        if kind == "text":
            kind = ("id" if re.fullmatch("[0-9a-f]{32}", value) else
                    "time" if re.fullmatch(r"\d{4}-\d\d-\d\dT[\d:.]+Z", value) else "text")
        out.setdefault(place, set()).add(kind)
    return out


def values(value, place="", out=None):
    out = {} if out is None else out
    if isinstance(value, dict):
        for key, inner in value.items():
            values(inner, f"{place}.{key}", out)
    elif isinstance(value, list):
        for n, inner in enumerate(value):
            values(inner, f"{place}[{n}]", out)
    elif place.rpartition(".")[2] in SAME:
        out[place] = value
    return out


def differences(want, got):
    found = []
    for name, a in want.items():
        b = got.get(name)
        if b is None:
            found.append((name, "not asked"))
            continue
        found += [(name, f"{k}: {a[k]!r}, here {b[k]!r}")
                  for k in ("status", "kind", "ranges") if a[k] != b[k]]
        # A length more than the real server sends does no harm. An ETag on JSON does.
        if a["length"] and not b["length"]:
            found.append((name, "no Content-Length"))
        if b["etag"] and not a["etag"]:
            found.append((name, "an ETag that the real server does not send"))
        if a["status"] != b["status"] or "json" not in a or "json" not in b:
            continue
        x, y = shape(a["json"]), shape(b["json"])
        found += [(name, f"missing {p or '.'} ({'/'.join(sorted(x[p]))})")
                  for p in x if p not in y and p.rpartition(".")[0].rstrip("[]") in
                  {q.rstrip("[]") for q in y}]
        found += [(name, f"{p}: {'/'.join(sorted(x[p]))}, here {'/'.join(sorted(y[p]))}")
                  for p in x if p in y and not y[p] <= x[p]]
        found += [(name, f"unknown {p}") for p in y if p not in x]
        x, y = values(a["json"]), values(b["json"])
        found += [(name, f"{p} is {x[p]!r}, here {y[p]!r}") for p in x if p in y and x[p] != y[p]]
    return found


def main():
    if len(sys.argv) != 3 or sys.argv[1] not in ("save", "check"):
        raise SystemExit(__doc__)
    walk, stopped = Walk(*(os.environ[f"JELLYFIN_{k}"] for k in ("URL", "USER", "PASSWORD"))), None
    try:
        walk.run()
    except (KeyError, IndexError, TypeError) as error:
        # A later request needs something that an earlier answer does not have.
        stopped = f"stopped after {list(walk.seen)[-1]!r}: no {error}"
    seen = walk.seen
    if sys.argv[1] == "save":
        if stopped:
            raise SystemExit(stopped)
        text = json.dumps(seen, indent=1, ensure_ascii=False)
        text = re.sub(r'(ApiKey=|"AccessToken": ")[0-9a-f]{32}', r"\g<1>" + "0" * 32, text)
        with open(sys.argv[2], "w", encoding="utf-8") as out:
            out.write(text + "\n")
        print(f"{len(seen)} answers saved")
        return 0
    with open(sys.argv[2], encoding="utf-8") as saved:
        found = differences(json.load(saved), seen)
    for name, what in found:
        print(f"{name}: {what}")
    if stopped:
        print(stopped)
    print(f"{len(found)} differences in {len({n for n, _ in found})} of {len(seen)} answers")
    return bool(found or stopped)


if __name__ == "__main__":
    sys.exit(main())

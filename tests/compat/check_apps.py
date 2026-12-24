#!/usr/bin/env python3
"""Ask what each app asks, and read the answers as strictly as the app does. Run it through heya_server.py.

The requests come from the sources of Android TV, Findroid, Swiftfin, Streamyfin and
Android. HEYA_JELLYFIN_KITS names a folder with the kits that they use:
kotlin-1.8 and kotlin-1.9 (jellyfin-sdk-kotlin) and swift-3.4 (jellyfin-sdk-swift).
Streamyfin does not check what it reads, so only the status counts there.
This does not show that an app works. Only a run of the app does.
"""

import collections
import json
import os
import urllib.error
import urllib.parse
import urllib.request

from kits import Kotlin, Swift

KITS = os.environ["HEYA_JELLYFIN_KITS"]
A, F, S, T, M = "Android TV", "Findroid", "Swiftfin", "Streamyfin", "Android"
ALL = [A, F, S, T, M]
kits = {A: Kotlin(KITS + "/kotlin-1.8"), F: Kotlin(KITS + "/kotlin-1.9"), S: Swift(KITS + "/swift-3.4")}
kits[M] = kits[A]
URL, token = os.environ["JELLYFIN_URL"], None
# What Heya refuses on purpose, with the reason.
REFUSED = {
    "POST /devices/options -> 501": "an app cannot rename itself",
    "POST /displaypreferences/{} -> 501": "Heya does not keep the settings of an app yet",
}
problems, counts = collections.defaultdict(set), collections.Counter()


def ask(method, path, body=None, **query):
    headers = {"Authorization": 'MediaBrowser Client="Check", Device="d", DeviceId="1", Version="1"'
               + (f', Token="{token}"' if token else ""), "Content-Type": "application/json"}
    address = URL + path + ("?" + urllib.parse.urlencode(query) if query else "")
    data = None if body is None else json.dumps(body).encode()
    try:
        answer = urllib.request.urlopen(urllib.request.Request(address, data, headers, method=method), timeout=60)
    except urllib.error.HTTPError as error:
        answer = error
    with answer:
        data = answer.read()
        text = data and "json" in (answer.headers.get("Content-Type") or "")
        return answer.status, json.loads(data) if text else data


def look(apps, method, path, template=None, body=None, fine=(200, 204), **query):
    status, value = ask(method, path, body, **query)
    name = (template or path).lower()
    for app in apps:
        counts[app] += 1
        if status not in fine:
            problems[f"{method} {name} -> {status}"].add(app)
        elif kit := kits.get(app):
            kind = kit.answers.get((method, name))
            if not kind:
                problems[f"{method} {name}: the kit does not have it"].add(app)
            elif status == 200 and kind not in ("Unit", "ByteArray", "Void", "Data"):
                for at, why in kit.problems(kind, value):
                    problems[f"{method} {name}: {at} {why}"].add(app)
    return value


look([A, F, S, T, M], "GET", "/System/Info/Public")
look([A, F, S], "GET", "/Users/Public")
look([A, F, S], "GET", "/Branding/Configuration")
look([F, S, T], "GET", "/QuickConnect/Enabled")
s = look([A, F, S, T], "POST", "/Users/AuthenticateByName", body={"Username": os.environ["JELLYFIN_USER"],
        "Pw": os.environ["JELLYFIN_PASSWORD"]})
token, me = s["AccessToken"], s["User"]["Id"]
look([A, F, T, M], "GET", "/Users/Me")
look([S], "GET", f"/Users/{me}", "/Users/{}")
look([A, F], "POST", "/Sessions/Capabilities", playableMediaTypes="Video", supportsMediaControl="true")
look([T], "POST", "/Sessions/Capabilities/Full", body={"PlayableMediaTypes": ["Video"]})
views = {v["CollectionType"]: v["Id"] for v in look(ALL, "GET", "/UserViews", userId=me)["Items"]}
films, shows = views["movies"], views["tvshows"]
full = "CanDelete,ChannelInfo,Chapters,ChildCount,CumulativeRunTimeTicks,DateCreated,DisplayPreferencesId,Genres,ItemCounts,MediaSourceCount,MediaSources,MediaStreams,Overview,Path,PrimaryImageAspectRatio,Taglines,Trickplay"
look([A], "GET", "/DisplayPreferences/usersettings", "/DisplayPreferences/{}", userId=me, client="jellyfin-androidtv")
prefs = look([A], "GET", f"/DisplayPreferences/{films}", "/DisplayPreferences/{}", userId=me,
        client="jellyfin-androidtv")
look([A], "POST", f"/DisplayPreferences/{films}", "/DisplayPreferences/{}", body={**prefs,
        "CustomPrefs": {"PosterSize": "MED"}}, userId=me, client="jellyfin-androidtv")
look([A, S], "GET", "/Branding/Splashscreen", fine=(200, 404))
look([A, S], "GET", "/UserImage", fine=(200, 404), userId=me)
movies = look(ALL, "GET", "/Items", userId=me, parentId=films, includeItemTypes="Movie", recursive="true",
        sortBy="SortName", sortOrder="Ascending", startIndex=0, limit=100, fields=full,
        enableTotalRecordCount="true")["Items"]
series = look(ALL, "GET", "/Items", userId=me, parentId=shows, includeItemTypes="Series", recursive="true",
        sortBy="IsFolder,SortName", fields=full)["Items"]
look([F], "GET", "/Items", userId=me)
look([A, S, T, F], "GET", "/Items", userId=me, searchTerm="a", includeItemTypes="Movie,Series,Episode",
        recursive="true", limit=20)
look([S, T, F], "GET", "/Items", userId=me, filters="IsFavorite", includeItemTypes="Movie,Series,Episode",
        recursive="true")
for kind in ("BoxSet", "Playlist", "Person", "Program", "Audio", "MusicAlbum", "Video", "MusicArtist"):
    look([A, S, T], "GET", "/Items", userId=me, searchTerm="a", includeItemTypes=kind, recursive="true", limit=20)
for parent in (films, shows):
    look(ALL, "GET", "/Items/Latest", userId=me, parentId=parent, limit=16, fields=full, imageTypeLimit=1,
            groupItems="true")
    look([T], "GET", "/Items/Filters", userId=me, parentId=parent)
    look([T, S], "GET", "/Items/Filters2", userId=me, parentId=parent, includeItemTypes="Movie")
    look([A, S], "GET", "/Genres", parentId=parent, sortBy="SortName")
look([A, F, S, T], "GET", "/UserItems/Resume", userId=me, limit=12, mediaTypes="Video",
        includeItemTypes="Movie,Episode", fields=full)
look([A], "GET", "/UserItems/Resume", userId=me, limit=12, mediaTypes="Audio")
look([A, F, S, T], "GET", "/Shows/NextUp", userId=me, limit=24, enableResumable="false", fields=full)
look([F, T], "GET", "/Items/Suggestions", userId=me, limit=6, type="Movie,Series")
look([A, T], "GET", "/Shows/Upcoming", userId=me, parentId=shows, limit=20)
look([S, T], "GET", "/Persons", searchTerm="ada", limit=20, userId=me)
look([S, T], "GET", "/Studios", userId=me, searchTerm="a")
look([T], "GET", "/Localization/Cultures")
look([S, T], "GET", "/Sessions", activeWithinSeconds=360)
look([T], "GET", "/GetUtcTime")
look([F], "POST", "/Devices/Options", id="1", body={"CustomName": "x"})
look([M, T], "GET", "/System/Endpoint")
people = {}
for it in movies + series:
    i = it["Id"]
    d = look(ALL, "GET", f"/Items/{i}", "/Items/{}", userId=me)
    people |= {p["Id"]: p for p in d.get("People", [])}
    look([A, S, T], "GET", f"/Items/{i}/Similar", "/Items/{}/Similar", userId=me, limit=20, fields="Genres")
    look([A, S], "GET", f"/Items/{i}/LocalTrailers", "/Items/{}/LocalTrailers", userId=me)
    look([A, S], "GET", f"/Items/{i}/SpecialFeatures", "/Items/{}/SpecialFeatures", userId=me)
    look([S], "GET", f"/Items/{i}/Collections", "/Items/{}/Collections", userId=me)
    look([T], "GET", f"/Items/{i}/ThemeSongs", "/Items/{}/ThemeSongs", userId=me)
    look([T], "GET", f"/Items/{i}/Ancestors", "/Items/{}/Ancestors", userId=me)
for p in list(people)[:1]:
    look([A, F, S, T], "GET", f"/Items/{p}", "/Items/{}", userId=me)
    look([A, F, S, T], "GET", "/Items", userId=me, personIds=p, includeItemTypes="Movie,Series", recursive="true",
            fields=full)
sid = series[0]["Id"]
seasons = look(ALL, "GET", f"/Shows/{sid}/Seasons", "/Shows/{}/Seasons", userId=me, fields=full)["Items"]
eps = look(ALL, "GET", f"/Shows/{sid}/Episodes", "/Shows/{}/Episodes", userId=me, seasonId=seasons[-1]["Id"],
        fields=full)["Items"]
look([F, S, T], "GET", "/Shows/NextUp", userId=me, seriesId=sid)
look(ALL, "GET", f"/Items/{seasons[-1]['Id']}", "/Items/{}", userId=me)
profile = {"Name": "x", "MaxStreamingBitrate": 120000000, "MaxStaticBitrate": 100000000,
        "DirectPlayProfiles": [{"Type": "Video", "Container": "mkv,mp4,mov", "VideoCodec": "h264,hevc",
        "AudioCodec": "aac,ac3,flac,mp3"}], "TranscodingProfiles": [{"Type": "Video", "Container": "ts",
        "Protocol": "hls", "Context": "Streaming", "VideoCodec": "h264", "AudioCodec": "aac"}],
        "ContainerProfiles": [], "CodecProfiles": [], "SubtitleProfiles": [{"Format": "srt", "Method": "External"},
        {"Format": "ass", "Method": "External"}, {"Format": "vtt", "Method": "Hls"}]}
for it in movies + eps[:1]:
    i = it["Id"]
    look(ALL, "GET", f"/Items/{i}", "/Items/{}", userId=me)
    look([A], "GET", f"/Items/{i}/Intros", "/Items/{}/Intros", userId=me)
    look([A, S], "GET", f"/Videos/{i}/AdditionalParts", "/Videos/{}/AdditionalParts", userId=me)
    look(ALL, "GET", f"/MediaSegments/{i}", "/MediaSegments/{}", includeSegmentTypes="Intro,Outro")
    for q in ({}, {"MaxStreamingBitrate": 200000}):
        info = look(ALL, "POST", f"/Items/{i}/PlaybackInfo", "/Items/{}/PlaybackInfo", body={"UserId": me,
                "DeviceProfile": profile, "MaxStreamingBitrate": 120000000, "EnableDirectPlay": True,
                "EnableDirectStream": True, "EnableTranscoding": True, "AutoOpenLiveStream": True, **q})
        src = (info.get("MediaSources") or [{}])[0]
        rep = {"ItemId": i, "MediaSourceId": src.get("Id"), "PlaySessionId": info.get("PlaySessionId"),
                "PositionTicks": 0, "IsPaused": False, "IsMuted": False, "CanSeek": True,
                "PlayMethod": "DirectPlay", "RepeatMode": "RepeatNone", "PlaybackOrder": "Default"}
    look(ALL, "POST", "/Sessions/Playing", body=rep)
    look(ALL, "POST", "/Sessions/Playing/Progress", body={**rep, "PositionTicks": 20000000})
    look(ALL, "POST", "/Sessions/Playing/Stopped", body={**rep, "PositionTicks": 20000000, "Failed": False})
    look([S, T], "POST", "/LiveStreams/Close", liveStreamId="none", fine=(200, 204, 400, 404))
    for m in ("POST", "DELETE"):
        look([A, F, S, T], m, f"/UserPlayedItems/{i}", "/UserPlayedItems/{}", userId=me)
        look([A, F, S, T], m, f"/UserFavoriteItems/{i}", "/UserFavoriteItems/{}", userId=me)
    look([F, T], "POST", f"/UserItems/{i}/UserData", "/UserItems/{}/UserData", body={"Played": False,
            "PlaybackPositionTicks": 10000000}, userId=me)
look([S], "GET", "/Playback/BitrateTest", size=100000)
look([T], "POST", "/Sessions/Logout")

for app in ALL:
    print(f"{app}: {counts[app]} requests")
bad = {text: apps for text, apps in problems.items() if text not in REFUSED}
for text, apps in sorted(problems.items()):
    print(REFUSED.get(text, "FAILED"), "|", text, "|", ", ".join(sorted(apps)))
print(f"failed: {len(bad)}")
raise SystemExit(bool(bad))

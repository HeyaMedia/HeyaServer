#!/usr/bin/env python3
"""Ask what Finamp asks, and read the answers as strictly as it does. Run it through heya_server.py.

HEYA_FINAMP names a folder with its sources. This does not show that the app works.
Only a run of the app does.
"""

import collections
import json
import os
import subprocess
import urllib.error
import urllib.parse
import urllib.request

from kits import Dart

kit = Dart(os.environ["HEYA_FINAMP"])
URL, token = os.environ["JELLYFIN_URL"], None
LIST, FIELDS = "QueryResult_BaseItemDto", (
    "ChildCount,DateCreated,DateLastMediaAdded,Etag,Genres,ParentId,ProviderIds,Tags,SortName")
problems, count = collections.Counter(), 0


def send(method, path, body=None, header=True, **query):
    headers = {"Content-Type": "application/json"}
    if header:
        headers["Authorization"] = ('MediaBrowser Client="Finamp", Device="d", DeviceId="1", Version="1"'
                                    + (f', Token="{token}"' if token else ""))
    address = URL + path + ("?" + urllib.parse.urlencode(query) if query else "")
    data = None if body is None else json.dumps(body).encode()
    try:
        answer = urllib.request.urlopen(urllib.request.Request(address, data, headers, method=method), timeout=60)
    except urllib.error.HTTPError as error:
        answer = error
    with answer:
        return answer.status, answer.headers.get("Content-Type") or "", answer.read()


def look(method, path, kind=None, body=None, fine=(200, 204), **query):
    global count
    count += 1
    status, form, data = send(method, path, body, **query)
    name = method + " " + "/".join("{}" if len(part) == 32 else part for part in path.split("/"))
    if status not in fine:
        problems[f"{name} -> {status}"] += 1
        return {}
    value = json.loads(data) if data and "json" in form else None
    if kind and status == 200:
        for at, why in kit.problems(kind, value):
            problems[f"{name}: {at} {why}"] += 1
    return value


def expect(name, found, wanted):
    if found != wanted:
        problems[f"{name}: {found!r} and not {wanted!r}"] += 1


look("GET", "/System/Info/Public", "PublicSystemInfoResult")
look("GET", "/Users/Public", "List<UserDto>")
look("GET", "/QuickConnect/Enabled")
signed = look("POST", "/Users/AuthenticateByName", "AuthenticationResult",
              {"Username": os.environ["JELLYFIN_USER"], "Pw": os.environ["JELLYFIN_PASSWORD"]})
token, me = signed["AccessToken"], signed["User"]["Id"]
look("GET", "/Users/Me", "UserDto")
look("GET", f"/Users/{me}", "UserDto")
look("GET", "/System/Endpoint")
look("POST", "/Sessions/Capabilities/Full", body={"PlayableMediaTypes": ["Audio"], "SupportedCommands": [],
     "SupportsMediaControl": True, "SupportsPersistentIdentifier": False})
[music] = [view["Id"] for view in look("GET", f"/Users/{me}/Views", LIST)["Items"] if view["CollectionType"] == "music"]
every = f"/Users/{me}/Items"


def items(path=every, **query):
    return look("GET", path, LIST, **{"Fields": FIELDS, "StartIndex": 0, "Limit": 100, **query}).get("Items", [])


artists = items("/Artists/AlbumArtists", ParentId=music, SortBy="SortName", SortOrder="Ascending", UserId=me)
items("/Artists", ParentId=music, SortBy="SortName", SortOrder="Ascending")
albums = items(IncludeItemTypes="MusicAlbum", ParentId=music, Recursive="true", SortBy="SortName")
songs = items(IncludeItemTypes="Audio", ParentId=music, Recursive="true", SortBy="Album,SortName")
expect("counts", (len(artists), len(albums), len(songs)), (1, 1, 4))
artist, album, song = artists[0]["Id"], albums[0]["Id"], songs[0]["Id"]
for order in ("AlbumArtist", "CommunityRating", "CriticRating", "DateCreated", "PremiereDate", "ProductionYear",
              "PlayCount", "DatePlayed", "Random", "Runtime"):
    expect("sorted by " + order, len(items(IncludeItemTypes="Audio", ParentId=music, Recursive="true", SortBy=order,
           SortOrder="Descending")), 4)
subprocess.run(["docker", "exec", os.environ["HEYA_TEST_DATABASE"], "psql", "-U", "heya", "-d", "heya", "-q", "-c",
                "INSERT INTO entities_details(entity_id,key,ordinal,value) SELECT id,'genre',n,v FROM entities, "
                "unnest(ARRAY['Ambient','Noise']) WITH ORDINALITY g(v,n) WHERE kind IN ('album','track')"], check=True)
genres = items("/Genres", ParentId=music, SortBy="SortName")
expect("genres of music", [(genre["Name"], genre["Type"]) for genre in genres],
       [("Ambient", "MusicGenre"), ("Noise", "MusicGenre")])
for genre in genres[:1]:
    expect("albums of a genre", len(items(GenreIds=genre["Id"], IncludeItemTypes="MusicAlbum", ParentId=music,
           Recursive="true")), 1)
    items("/Artists/AlbumArtists", GenreIds=genre["Id"], ParentId=music, UserId=me)
expect("genres by letter", [one["Name"] for one in items("/Genres", ParentId=music, NameStartsWith="N")], ["Noise"])
expect("genres before a letter", [one["Name"] for one in items("/Genres", ParentId=music, NameLessThan="B")],
       ["Ambient"])
expect("genres from the end", [one["Name"] for one in items("/Genres", ParentId=music, SortOrder="Descending")],
       ["Noise", "Ambient"])
expect("albums of the artist", len(items(AlbumArtistIds=artist, IncludeItemTypes="MusicAlbum", Recursive="true",
       SortBy="PremiereDate,SortName")), 1)
expect("songs of the artist", len(items(ArtistIds=artist, IncludeItemTypes="Audio", Recursive="true",
       SortBy="PlayCount", SortOrder="Descending", Limit=5)), 4)
items(ContributingArtistIds=artist, IncludeItemTypes="MusicAlbum", Recursive="true")
expect("songs of the album", len(items(ParentId=album, SortBy="ParentIndexNumber,IndexNumber,SortName")), 4)
expect("these songs", len(items(ids=",".join(one["Id"] for one in songs[:2]))), 2)
expect("without one", len(items(IncludeItemTypes="Audio", Recursive="true", excludeItemIds=song)), 3)
items(IncludeItemTypes="Audio", Recursive="true", SearchTerm="sine")
items(IncludeItemTypes="Audio", Recursive="true", Filters="IsFavorite")
items(ids=song, Fields="Chapters")
items(IncludeItemTypes="Playlist", Recursive="true", SortBy="SortName")
look("GET", f"/Users/{me}/Items/Latest", "List<BaseItemDto>", IncludeItemTypes="Audio", ParentId=music, Limit=20,
     Fields=FIELDS)
for one in (artist, album, song):
    look("GET", f"/Users/{me}/Items/{one}", "BaseItemDto")
    look("GET", f"/Items/{one}/InstantMix", LIST, userId=me, limit=50)
look("GET", f"/Albums/{album}/Similar", LIST, userId=me, limit=10)
look("GET", f"/Items/{song}/PlaybackInfo", "PlaybackInfoResponse", userId=me)
look("POST", f"/Items/{song}/PlaybackInfo", "PlaybackInfoResponse", {"UserId": me})
look("GET", f"/Audio/{song}/Lyrics", "LyricDto", fine=(200, 404))
look("POST", f"/Users/{me}/FavoriteItems/{song}", "UserItemDataDto")
expect("a favorite", len(items(IncludeItemTypes="Audio", Recursive="true", isFavorite="true")), 1)
look("DELETE", f"/Users/{me}/FavoriteItems/{song}", "UserItemDataDto")

# The song has its token in the address, and the app reads parts of it. A smaller one is for its own store.
for name, where in (("the file", f"/Items/{song}/File"), ("a smaller one", f"/Audio/{song}/Universal")):
    said = {} if name == "the file" else {"transcodingContainer": "mp4", "audioCodec": "aac", "audioBitRate": 128000}
    status, form, data = send("GET", where, header=False, ApiKey=token, **said)
    expect(name, (status, form.split("/")[0], len(data) > 10_000), (200, "audio", True))
expect("the cover", send("GET", f"/Items/{album}/Images/Primary", header=False, ApiKey=token, format="jpg", quality=90,
       MaxWidth=300, MaxHeight=300)[0], 200)

progress = {"ItemId": song, "SessionId": "", "IsPaused": False, "IsMuted": False, "PositionTicks": 0,
            "RepeatMode": "RepeatNone", "PlaybackOrder": "Default", "PlayMethod": "DirectPlay", "VolumeLevel": 100,
            "PlaylistItemId": "x", "NowPlayingQueue": [{"Id": song, "PlaylistItemId": "x"}]}
look("POST", "/Sessions/Playing", body=progress)
look("POST", "/Sessions/Playing/Progress", body={**progress, "PositionTicks": 20_000_000})
look("POST", "/Sessions/Playing/Stopped", body={**progress, "PositionTicks": 20_000_000})

made = look("POST", "/Playlists", "NewPlaylistResponse", {"Name": "Road", "Ids": [song], "UserId": me,
            "MediaType": "Audio", "IsPublic": False})["Id"]
look("POST", f"/Playlists/{made}/Items", ids=album)
listed = items(f"/Playlists/{made}/Items", UserId=me)
expect("in the playlist, each song once", len(listed), 4)
look("DELETE", f"/Playlists/{made}/Items", entryIds=listed[0].get("PlaylistItemId"))
look("GET", f"/Playlists/{made}", "PlaylistInfo")
look("GET", f"/Playlists/{made}/Users/{me}", "PlaylistUser")
look("POST", f"/Playlists/{made}", body={"Name": "Street"})
expect("the new name", look("GET", f"/Users/{me}/Items/{made}", "BaseItemDto").get("Name"), "Street")
look("DELETE", f"/Items/{made}")
look("POST", "/Sessions/Logout")

for text, times in sorted(problems.items()):
    print("FAILED |", text, f"| {times} times" if times > 1 else "")
print(f"{count} requests, failed: {len(problems)}")
raise SystemExit(bool(problems))

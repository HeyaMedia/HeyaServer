#!/usr/bin/env python3
"""Check music in the Jellyfin routes: lists, files, playlists, marks and rights.
Run it through heya_server.py."""

import json
import os
import time
import urllib.error
import urllib.parse
import urllib.request

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
APP = 'MediaBrowser Client="Finamp", Device="Phone", DeviceId="1", Version="1"'
failed, token = [], None


def ask(path, body=None, method=None, bare=False, headers=None, **query):
    url = URL + path + ("?" + urllib.parse.urlencode(query) if query else "")
    own = {} if bare else {"Authorization": APP + (f', Token="{token}"' if token else "")}
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(url, data, {**own, **(headers or {})}, method=method)
    try:
        answer = urllib.request.urlopen(request, timeout=90)
    except urllib.error.HTTPError as error:
        answer = error
    with answer:
        data = answer.read()
        text = data and "json" in (answer.headers.get("Content-Type") or "")
        return answer.status, json.loads(data) if text else data, answer.headers


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


def items(path="/Items", **query):
    code, answer, _ = ask(path, **query)
    if code != 200:
        failed.append(path)
        print(f"FAILED {path} {query}: {code} {answer}")
        return []
    return answer["Items"]


def names(path="/Items", **query):
    return [item["Name"] for item in items(path, **query)]


def ids(path="/Items", **query):
    return [item["Id"] for item in items(path, **query)]


token = ask("/Users/AuthenticateByName", {"Username": os.environ["JELLYFIN_USER"],
                                          "Pw": os.environ["JELLYFIN_PASSWORD"]})[1]["AccessToken"]
views = {view["CollectionType"]: view for view in ask("/UserViews")[1]["Items"]}
music, films = views["music"]["Id"], views["movies"]["Id"]
expect("albums of the library", views["music"]["ChildCount"], 1)

# Lists.
[artist] = items(parentId=music, includeItemTypes="MusicArtist", recursive="true")
[album] = items(parentId=music, includeItemTypes="MusicAlbum", recursive="true")
songs = items(parentId=album["Id"], sortBy="ParentIndexNumber,IndexNumber,SortName")
expect("the kinds", (artist["Type"], album["Type"], {s["Type"] for s in songs}),
       ("MusicArtist", "MusicAlbum", {"Audio"}))
order = [song["IndexNumber"] for song in songs]
expect("an album is in its order", (len(order), order), (4, sorted(order)))
expect("without a wish as well", ids(parentId=album["Id"]), [s["Id"] for s in songs])
song = songs[0]
expect("what a song says", (song["Album"], song["AlbumId"], song["AlbumArtist"], song["MediaType"], song["IsFolder"]),
       (album["Name"], album["Id"], artist["Name"], "Audio", False))
expect("whose it is", ([a["Id"] for a in song["AlbumArtists"]], "VideoType" in song), ([artist["Id"]], False))
expect("what an album says", (album["ChildCount"], album["AlbumArtist"], album["IsFolder"]), (4, artist["Name"], True))
expect("lengths", (song["RunTimeTicks"] > 0, album["RunTimeTicks"] >= song["RunTimeTicks"]), (True, True))
every = sorted(s["Id"] for s in songs)
audio = dict(includeItemTypes="Audio", recursive="true")
for by in ("SortName", "Album,SortName", "AlbumArtist,Album,SortName", "Artist", "PlayCount,SortName",
           "DatePlayed,SortName", "Random", "DateCreated", "ProductionYear", "Runtime", "IndexNumber", "CommunityRating"):
    for way in ("Ascending", "Descending"):
        found = ask("/Items", **audio, sortBy=by, sortOrder=way)[1]
        expect(f"songs by {by} {way}", (sorted(i["Id"] for i in found["Items"]), found["TotalRecordCount"]), (every, 4))
        kept = [ids(**audio, sortBy=by, sortOrder=way, startIndex=n, limit=1)[0] for n in range(4)]
        if by != "Random":
            expect(f"one by one by {by} {way}", kept, [i["Id"] for i in found["Items"]])
        expect(f"albums by {by} {way}", ids(includeItemTypes="MusicAlbum", recursive="true", sortBy=by,
                                          sortOrder=way), [album["Id"]])
for name in ("artistIds", "albumArtistIds"):
    expect(name, sorted(ids(**audio, **{name: artist["Id"]})), every)
    expect(f"albums by {name}", ids(includeItemTypes="MusicAlbum", recursive="true", **{name: artist["Id"]}), [album["Id"]])
expect("only as a guest", ids(**audio, contributingArtistIds=artist["Id"]), [])
expect("albumIds", sorted(ids(**audio, albumIds=album["Id"])), every)
expect("in an artist", ids(parentId=artist["Id"]), [album["Id"]])
expect("songs in an artist", sorted(ids(parentId=artist["Id"], **audio)), every)
expect("media type", sorted(ids(mediaTypes="Audio", recursive="true")), every)
expect("by ID", ids(ids=f"{songs[1]['Id']},{album['Id']},{song['Id']}"), [songs[1]["Id"], album["Id"], song["Id"]])
expect("not among films", {i["Type"] for i in items(recursive="true")} & {"Audio", "MusicAlbum", "MusicArtist"}, set())
expect("search", ids(**audio, searchTerm=song["Name"]), [song["Id"]])
for path in ("/Artists", "/Artists/AlbumArtists"):
    expect(path, ids(path), [artist["Id"]])
expect("newest", [i["Id"] for i in ask("/Items/Latest", parentId=music)[1]], [album["Id"]])
expect("one of each", [ask(f"/Items/{i['Id']}")[1]["Type"] for i in (artist, album, song)],
       ["MusicArtist", "MusicAlbum", "Audio"])
sql(BOX, "INSERT INTO entities_details(entity_id,key,ordinal,value) "
         f"VALUES('{song['Id']}','genre',90,'Test Hop'),('{album['Id']}','genre',90,'Test Hop')")
[genre] = [g for g in items("/MusicGenres") if g["Name"] == "Test Hop"]
expect("a genre by its ID", ids(**audio, genreIds=genre["Id"]), [song["Id"]])
expect("a genre by its name", ids(includeItemTypes="MusicAlbum", recursive="true", genres="Test Hop"), [album["Id"]])
expect("genres of the library", "Test Hop" in names("/Genres", parentId=music), True)
expect("not one of films", "Test Hop" in names("/Genres", parentId=films), False)
expect("genres of songs", "Test Hop" in ask("/Items/Filters", includeItemTypes="Audio")[1]["Genres"], True)
for path in (f"/Items/{song['Id']}/Similar", f"/Artists/{artist['Id']}/Similar", f"/Albums/{album['Id']}/Similar"):
    expect(path, ids(path), [])
whole = ask(f"/Items/{artist['Id']}")[1]
expect("all of an artist", (whole["RecursiveItemCount"], whole["RunTimeTicks"]), (4, sum(s["RunTimeTicks"] for s in songs)))
expect("a mix begins with its song", ids(f"/Items/{song['Id']}/InstantMix")[:1], [song["Id"]])
expect("pictures", [ask(f"/Items/{i['Id']}/Images/Primary", maxWidth=60)[1][:2] for i in (album, song)], [b"\xff\xd8"] * 2)
expect("by the tag alone", ask(f"/Items/{album['Id']}/Images/Primary", bare=True, tag=album["ImageTags"]["Primary"])[0], 200)
lined = next(s for s in songs if s["IndexNumber"] == 1)
code, lyrics, _ = ask(f"/Audio/{lined['Id']}/Lyrics")
expect("lyrics", (code, bool(lyrics["Lyrics"][0]["Text"]), lyrics["Metadata"]["IsSynced"]), (200, True, True))

# The files, with a token in the address for two routes and no others.
where = f"/Items/{lined['Id']}"
code, whole, headers = ask(f"{where}/File", bare=True, ApiKey=token)
expect("a song by its file", (code, whole[:4], headers["Content-Disposition"]), (200, b"fLaC", None))
expect("not kept, not told", (headers["Cache-Control"], headers["Referrer-Policy"]), ("private, no-store", "no-referrer"))
code, part, _ = ask(f"{where}/File", bare=True, headers={"Range": "bytes=4-9"}, apiKey=token)
expect("a part", (code, part), (206, whole[4:10]))
expect("only the head", ask(f"{where}/File", method="HEAD", bare=True, api_key=token)[:2], (200, b""))
for path in (where, f"{where}/PlaybackInfo", f"{where}/Similar", f"{where}/InstantMix", "/Items", f"{where}/File/more",
             f"{where}/Files", "/Items/x/File", f"/UserItems/{lined['Id']}/UserData"):
    expect(f"no token in {path}", ask(path, bare=True, ApiKey=token)[0], 401)
for end in ("File", "Download"):
    for method in ("POST", "DELETE", "PUT"):
        expect(f"{method} {end}", ask(f"{where}/{end}", method=method, bare=True, ApiKey=token)[0], 401)
    expect(f"{end} without a token", ask(f"{where}/{end}", bare=True)[0], 401)
sql(BOX, "UPDATE accounts SET is_admin=false,may_download=false")
expect("no download without the right", [ask(f"{where}/{end}", bare=True, ApiKey=token)[0] for end in ("Download", "File")], [403, 200])
sql(BOX, "UPDATE accounts SET may_download=true")
code, data, headers = ask(f"{where}/Download", bare=True, ApiKey=token)
expect("a download", (code, data == whole, headers["Content-Disposition"]), (200, True, "attachment"))
film = ids(parentId=films)[0]
expect("a film has other routes", ask(f"/Items/{film}/File")[0], 501)
expect("as it is", ask(f"/Audio/{lined['Id']}/universal", Container="flac,mp3")[1] == whole, True)
expect("static", ask(f"/Audio/{lined['Id']}/stream", static="true")[1] == whole, True)
code, copy, _ = ask(f"/Audio/{lined['Id']}/universal", Container="mp3,aac", AudioCodec="aac")
expect("another format", (code, copy[4:8]), (200, b"ftyp"))
expect("no playlist", [ask(f"/Audio/{lined['Id']}/{n}")[0] for n in ("main.m3u8", "stream.mpd", "other")], [501] * 3)
flac = {"DeviceProfile": {"DirectPlayProfiles": [{"Type": "Audio", "Container": "flac"}]}}
mp3 = {"DeviceProfile": {"DirectPlayProfiles": [{"Type": "Audio", "Container": "mp3"}]}}
[direct] = ask(f"{where}/PlaybackInfo", flac)[1]["MediaSources"]
expect("played as it is", (direct["SupportsDirectPlay"], direct.get("TranscodingUrl")), (True, None))
[other] = ask(f"{where}/PlaybackInfo", mp3)[1]["MediaSources"]
expect("played as a copy", (other["SupportsDirectPlay"], ask(other["TranscodingUrl"], bare=True)[1][4:8]), (False, b"ftyp"))

# The limit of quality holds at every door.
sql(BOX, "UPDATE accounts SET max_music_kbps=128; DELETE FROM playback_sessions")
for path in (f"{where}/File", f"/Audio/{lined['Id']}/universal", f"/Audio/{lined['Id']}/stream?static=true"):
    code, data, _ = ask(path)
    expect(f"smaller: {path}", (code, data[4:8]), (200, b"ftyp"))
expect("no original", (ask(f"{where}/Download")[0] in (403, 404), ask(f"/Videos/{lined['Id']}/stream", static="true")[0] in (403, 404)), (True, True))
[limited] = ask(f"{where}/PlaybackInfo", flac)[1]["MediaSources"]
expect("a copy is offered", (limited["SupportsDirectPlay"], limited["SupportsTranscoding"]), (False, True))
sql(BOX, "UPDATE accounts SET max_music_kbps=1; DELETE FROM playback_sessions")
expect("no copy is small enough", [ask(f"{where}/File")[0], ask(f"/Audio/{lined['Id']}/universal")[0]], [403, 403])
sql(BOX, "UPDATE accounts SET max_music_kbps=NULL; DELETE FROM playback_sessions")

# What the account loves and plays.
for one, kind in ((song, "Audio"), (album, "MusicAlbum"), (artist, "MusicArtist")):
    path = f"/UserFavoriteItems/{one['Id']}"
    expect(f"love {kind}", ask(path, {})[1]["IsFavorite"], True)
    expect(f"loved {kind}", ids(includeItemTypes=kind, recursive="true", isFavorite="true"), [one["Id"]])
    expect(f"not loved {kind}", one["Id"] in ids(includeItemTypes=kind, recursive="true", isFavorite="false"), False)
expect("as thumbs", sql(BOX, "SELECT count(*) FROM list_items i JOIN lists l ON l.id=i.list_id WHERE l.type='loved'"), "3")
expect("no longer", ask(f"/UserFavoriteItems/{song['Id']}", method="DELETE")[1]["IsFavorite"], False)
expect("none is left", ids(**audio, filters="IsFavorite"), [])
end = song["RunTimeTicks"]
for path, at in (("", 0), ("/Progress", end // 2), ("/Stopped", end), ("/Stopped", end)):
    expect(f"report{path}", ask(f"/Sessions/Playing{path}", {"ItemId": song["Id"], "PositionTicks": at})[0], 204)
marks = ask(f"/UserItems/{song['Id']}/UserData")[1]
expect("one play, no place", (marks["PlayCount"], marks["PlaybackPositionTicks"]), (1, 0))
for by in ("DatePlayed", "PlayCount"):
    expect(f"first by {by}", ids(**audio, sortBy=by, sortOrder="Descending", limit=1), [song["Id"]])
expect("played songs", ids(**audio, filters="IsPlayed", sortBy="DatePlayed", sortOrder="Descending"), [song["Id"]])
expect("the others", len(ids(**audio, isPlayed="false")), 3)
expect("played albums", ids(includeItemTypes="MusicAlbum", recursive="true", isPlayed="true"), [album["Id"]])
expect("not to go on with", ids("/UserItems/Resume"), [])
expect("no mark by hand", ask(f"/UserPlayedItems/{song['Id']}", {})[0], 501)

# Playlists.
made = ask("/Playlists", {"Name": "Road", "Ids": [songs[0]["Id"], songs[1]["Id"]], "MediaType": "Audio"})[1]["Id"]
inside = f"/Playlists/{made}/Items"
expect("listed", [(p["Name"], p["ChildCount"]) for p in items(includeItemTypes="Playlist", recursive="true")], [("Road", 2)])
expect("alone", ask(f"/Items/{made}")[1]["Type"], "Playlist")
expect("its songs", (ids(inside), ids(parentId=made)), ([songs[0]["Id"], songs[1]["Id"]],) * 2)
expect("its cover", ask(f"/Items/{made}/Images/Primary")[0], 200)
expect("one more", ask(inside, method="POST", ids=songs[2]["Id"])[0], 204)
entry = items(inside)[2]["PlaylistItemId"]
expect("to the front", ask(f"{inside}/{entry}/Move/0", method="POST")[0], 204)
expect("the new order", ids(inside), [songs[n]["Id"] for n in (2, 0, 1)])
expect("one less", ask(inside, method="DELETE", entryIds=songs[0]["Id"])[0], 204)
expect("another name", ask(f"/Playlists/{made}", {"Name": "Way"})[0], 204)
expect("both changed", (ask(f"/Items/{made}")[1]["Name"], ids(inside)), ("Way", [songs[2]["Id"], songs[1]["Id"]]))
expect("a whole album", (ask(inside, method="POST", ids=album["Id"])[0], len(ids(inside))), (204, 4))
expect("only its own", [u["CanEdit"] for u in ask(f"/Playlists/{made}/Users")[1]], [True])
expect("not public", ask(f"/Playlists/{made}", {"IsPublic": True})[0], 501)
expect("a song is not deleted", (ask(where, method="DELETE")[0], ask(where)[0]), (403, 200))

# The age limit leaves music alone, and a closed library closes all of it.
sql(BOX, "UPDATE accounts SET max_age=0")
expect("the age limit", (sorted(ids(**audio)), ask(f"{where}/File")[0]), (every, 200))
sql(BOX, "UPDATE accounts SET max_age=NULL")
sql(BOX, "DELETE FROM library_access USING libraries l WHERE l.id=library_id AND l.kind='music'")
expect("no library", [v["CollectionType"] for v in ask("/UserViews")[1]["Items"]], ["movies", "tvshows"])
for query in (audio, dict(includeItemTypes="MusicAlbum", recursive="true"), dict(includeItemTypes="MusicArtist", recursive="true"),
              dict(ids=f"{song['Id']},{album['Id']},{artist['Id']}"), dict(**audio, artistIds=artist["Id"]),
              dict(**audio, albumIds=album["Id"]), dict(**audio, sortBy="DatePlayed", sortOrder="Descending"),
              dict(**audio, sortBy="Album"), dict(**audio, isFavorite="true")):
    code, answer, _ = ask("/Items", **query)
    expect(f"closed: {query}", (code, answer["Items"], answer["TotalRecordCount"]), (200, [], 0))
for path in ("/Artists", "/MusicGenres", inside):
    expect(f"closed: {path}", ids(path), [])
for one in (song, album, artist):
    for path in ("", "/Images/Primary", "/Similar", "/InstantMix", "/Ancestors"):
        expect(f"closed: {one['Type']}{path}", ask(f"/Items/{one['Id']}{path}")[0], 404)
for path in (f"{where}/File", f"{where}/Download"):
    expect(f"closed: {path}", ask(path, bare=True, ApiKey=token)[0], 404)
for path, body in ((f"{where}/PlaybackInfo", {}), (f"/UserFavoriteItems/{song['Id']}", {}),
                   ("/Sessions/Playing/Stopped", {"ItemId": song["Id"], "PositionTicks": end}),
                   (other["TranscodingUrl"], None), (f"/Audio/{lined['Id']}/universal", None),
                   (f"/Audio/{lined['Id']}/Lyrics", None), (f"/Items?parentId={album['Id']}", None)):
    expect(f"closed: {path.split('?')[0]}", ask(path, body)[0], 404)
expect("nothing is lost by a change of the order", (ask(f"/Playlists/{made}", {"Ids": []})[0],
       sql(BOX, f"SELECT count(*) FROM list_items WHERE list_id='{made}'")), (501, "4"))
expect("gone", (ask(f"/Items/{made}", method="DELETE")[0], ask(f"/Items/{made}")[0]), (204, 404))
expect("no error in the log", [line for line in open(os.environ["HEYA_TEST_LOG"]) if " ERROR " in line], [])
expect("no token in the log", token in open(os.environ["HEYA_TEST_LOG"]).read(), False)
print("FAILED" if failed else "music through Jellyfin is right")
raise SystemExit(bool(failed))

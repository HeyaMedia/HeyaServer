#!/usr/bin/env python3
"""Check the calls of music apps. Run it through heya_server.py.

With HEYA_OPENSUBSONIC, the `openapi` folder of the OpenSubsonic description,
each JSON answer is also compared with that description.
"""

import concurrent.futures
import hashlib
import http.client
import json
import os
import pathlib
import socket
import subprocess
import time
import urllib.parse
import xml.etree.ElementTree as xml

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
USER, PASSWORD = os.environ["JELLYFIN_USER"], os.environ["JELLYFIN_PASSWORD"]
HOST = urllib.parse.urlsplit(URL).netloc
SPEC = os.environ.get("HEYA_OPENSUBSONIC")
SPACE = "{http://subsonic.org/restapi}"
failed, compared = [], set()


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


def ask(path, body=None, method=None, headers=None):
    link = http.client.HTTPConnection(HOST, timeout=30)
    link.request(method or ("GET" if body is None else "POST"), path, body, headers or {})
    answer = link.getresponse()
    data = answer.read()
    link.close()
    return answer.status, data, answer.headers


def heya(path, body=None, method=None, token=None):
    headers = {"Content-Type": "application/json"} | ({"Authorization": f"Bearer {token}"} if token else {})
    status, data, _ = ask(path, None if body is None else json.dumps(body), method, headers)
    return status, json.loads(data) if data else None


def differences(value, schema, at, folder):
    """What a JSON value has that its description does not allow."""
    if "$ref" in schema:
        file = (folder / schema["$ref"]).resolve()
        return differences(value, json.loads(file.read_text()), at, file.parent)
    found = []
    for part in schema.get("allOf", []):
        found += differences(value, part, at, folder)
    for kind in ("oneOf", "anyOf"):
        tries = [differences(value, part, at, folder) for part in schema.get(kind, [])]
        if tries and all(tries):
            found += min(tries, key=len)
    if "enum" in schema and value not in schema["enum"]:
        found.append(f"{at}: {value!r} is not one of {schema['enum']}")
    kinds = {"object": dict, "array": list, "string": str, "boolean": bool,
             "integer": int, "number": (int, float)}
    kind = schema.get("type")
    if isinstance(kind, str) and (not isinstance(value, kinds[kind])
                                  or isinstance(value, bool) and kind in ("integer", "number")):
        return found + [f"{at}: {value!r} is no {kind}"]
    if isinstance(value, dict):
        found += [f"{at}: {name} is missing" for name in schema.get("required", []) if name not in value]
        for name, part in schema.get("properties", {}).items():
            if name in value:
                found += differences(value[name], part, f"{at}.{name}", folder)
    if isinstance(value, list) and "items" in schema:
        for entry in value:
            found += differences(entry, schema["items"], f"{at}[]", folder)
    return found


def compare(call, answer):
    if not SPEC:
        return
    file = pathlib.Path(SPEC, "endpoints", f"{call}.json")
    described = json.loads(file.read_text())
    described = described.get("get") or described.get("post")
    answers = described["responses"]["200"]
    folder = file.parent
    while "$ref" in answers:
        file = (folder / answers["$ref"]).resolve()
        answers, folder = json.loads(file.read_text()), file.parent
    schema = answers["content"]["application/json"]["schema"]
    for difference in sorted(set(differences(answer, schema, call, folder))):
        expect(f"description of {call}", difference, None)
    compared.add(call)


def names(answer):
    """The shape of an XML answer, in the way that JSON has it."""
    found = dict(answer.attrib)
    for part in answer:
        found.setdefault(part.tag.removeprefix(SPACE), []).append(names(part))
    return found


def flat(value):
    """All single values with their places, from either form."""
    if isinstance(value, dict):
        # The text of an element is `value` in JSON, and lists say nothing when empty.
        return sorted(x for name, part in value.items() if name != "value"
                      for x in ((name, *rest) for rest in flat(part)))
    if isinstance(value, list):
        return sorted(x for part in value for x in flat(part)) if value and isinstance(value[0], dict) else []
    if isinstance(value, bool):
        return [(str(value).lower(),)]
    return [(str(value),)]


def call(name, sign_in, /, code=None, status=200, **query):
    """The JSON answer, after a comparison with the XML one."""
    query = "&".join(filter(None, [sign_in, urllib.parse.urlencode(query, doseq=True)]))
    got, data, headers = ask(f"/rest/{name}?{query}&f=json")
    expect(f"status of {name}", got, status)
    expect(f"cache of {name}", headers["Cache-Control"], "private, no-store")
    answer = json.loads(data)["subsonic-response"]
    expect(f"code of {name}", answer.get("error", {}).get("code"), code)
    expect(f"result of {name}", answer["status"], "ok" if code is None else "failed")
    if code is None:
        compare(name, json.loads(data))
    if query and "random" not in query and name != "getRandomSongs":
        got, data, headers = ask(f"/rest/{name}.view?{query}")
        tree = xml.fromstring(data)
        expect(f"root of {name}", tree.tag, f"{SPACE}subsonic-response")
        expect(f"XML of {name}", flat(names(tree)), flat(answer))
    return answer


def once(name, /, **query):
    """A call that changes something, so there is no second one for the XML."""
    query = urllib.parse.urlencode(query, doseq=True)
    answer = json.loads(ask(f"/rest/{name}?{ME}&{query}&f=json")[1])
    expect(f"result of {name}", answer["subsonic-response"]["status"], "ok")
    compare(name, answer)
    return answer["subsonic-response"]


def salted(password, user=USER, salt="c19b2d"):
    hashed = hashlib.md5((password + salt).encode()).hexdigest()
    return urllib.parse.urlencode({"u": user, "t": hashed, "s": salt, "v": "1.16.1", "c": "check"})


def plain(password, user=USER):
    return urllib.parse.urlencode({"u": user, "p": password, "v": "1.16.1", "c": "check"})


def switch(on):
    sql(BOX, f"UPDATE config SET value='{str(on).lower()}' WHERE key='subsonic_api'")


token = heya("/v1/sessions", {"username": USER, "password": PASSWORD})[1]["token"]

# App passwords.
status, made = heya("/v1/account/app-passwords", {"name": " Phone "}, token=token)
expect("a new password", (status, made["name"], made["username"], len(made["password"])), (201, "Phone", USER, 20))
SECRET = made["password"]
expect("a name twice", heya("/v1/account/app-passwords", {"name": "Phone"}, token=token)[1]["code"], "name_taken")
expect("no name", heya("/v1/account/app-passwords", {"name": " "}, token=token)[0], 400)
expect("no sign-in", heya("/v1/account/app-passwords", {"name": "x"})[0], 401)
api = heya("/v1/account/tokens", {"name": "script"}, token=token)[1]["token"]
expect("an API token makes none", heya("/v1/account/app-passwords", {"name": "x"}, token=api)[0], 403)
expect("the text is not stored", sql(BOX, f"SELECT count(*) FROM app_passwords WHERE sealed LIKE '%{SECRET}%' OR sealed LIKE '%{SECRET.encode().hex()}%'"), "0")
own = [s for s in heya("/v1/sessions", token=token)[1] if s["id"] == made["id"]]
expect("in the list of sign-ins", [(s["app"], s["client_name"]) for s in own], [("subsonic", "Phone")])
ME = salted(SECRET)

# Ways to sign in.
for way in (ME, plain(SECRET), plain("enc:" + SECRET.encode().hex()), f"apiKey={SECRET}"):
    expect("sign-in", call("ping", way)["type"], "heya")
status, data, _ = ask("/rest/ping", f"{ME}&f=json", headers={"Content-Type": "application/x-www-form-urlencoded"})
expect("sign-in in a form", json.loads(data)["subsonic-response"]["status"], "ok")
messages = set()
for way in (plain(PASSWORD), salted(PASSWORD), plain("x"), salted("x"), plain(SECRET, "nobody"),
            salted(SECRET, "nobody"), salted(SECRET, "a\0b"), plain("x", "a\0b")):
    messages.add(call("ping", way, code=40)["error"]["message"])
expect("one text for every wrong sign-in", len(messages), 1)
jellyfin = json.loads(ask("/Users/AuthenticateByName", json.dumps({"Username": USER, "Pw": PASSWORD}), headers={
    "Authorization": 'MediaBrowser Client="a", Device="b"'})[1])["AccessToken"]
for other in (api, token, jellyfin, "x"):
    call("ping", f"apiKey={other}", code=44)
call("ping", f"apiKey={SECRET}&u={USER}", code=43)
call("ping", f"u={USER}", code=10)
call("ping", "", code=10)
call("jukeboxControl", "", code=10)
expect("no app password opens Heya", heya("/v1/sessions", token=SECRET)[0], 401)
expect("nor Jellyfin's part", ask("/Users/Me", headers={"Authorization": f'MediaBrowser Token="{SECRET}"'})[0], 401)
expect("wrong passwords of an app lock nobody out",
       {json.loads(ask(f"/rest/ping?{plain('x')}&f=json")[1])["subsonic-response"]["error"]["code"] for _ in range(60)}, {40})
expect("not even in Heya", heya("/v1/sessions", {"username": USER, "password": PASSWORD})[0], 200)

# The server and the account.
call("getOpenSubsonicExtensions", "")
expect("license", call("getLicense", ME)["license"], {"valid": True})
folder = call("getMusicFolders", ME)["musicFolders"]["musicFolder"]
expect("folders", [f["name"] for f in folder], ["Music"])
me = call("getUser", ME, username=USER)["user"]
expect("account", (me["username"], me["adminRole"], me["folder"]), (USER, False, [folder[0]["id"]]))
expect("roles", (me["playlistRole"], me["scrobblingEnabled"]), (True, True))
call("getUser", ME, code=50, username="someone")
jobs = sql(BOX, "SELECT count(*) FROM river_job WHERE kind='library_scan'")
for name in ("getScanStatus", "startScan"):
    expect(f"answer of {name}", call(name, ME)["scanStatus"],
           {"scanning": False, "count": int(sql(BOX, "SELECT count(*) FROM entities WHERE kind='track' AND available"))})
expect("no scan was started", sql(BOX, "SELECT count(*) FROM river_job WHERE kind='library_scan'"), jobs)
expect("unknown calls", call("jukeboxControl", ME, code=0, status=501, action="get")["error"]["message"],
       "Heya does not support this call.")

# Browsing.
letters = call("getArtists", ME)["artists"]["index"]
artists = [artist for letter in letters for artist in letter["artist"]]
artist = call("getArtist", ME, id=artists[0]["id"])["artist"]
expect("albums of an artist", artists[0]["albumCount"], len(artist["album"]))
album = call("getAlbum", ME, id=artist["album"][0]["id"])["album"]
songs = album["song"]
expect("songs of an album", (album["songCount"], len(songs) > 1), (len(songs), True))
expect("one song", call("getSong", ME, id=songs[0]["id"])["song"], songs[0])
index = call("getIndexes", ME)["indexes"]
expect("the same artists", [a["id"] for i in index["index"] for a in i["artist"]], [a["id"] for a in artists])
expect("no news", call("getIndexes", ME, ifModifiedSince=index["lastModified"])["indexes"]["index"], [])
below = call("getMusicDirectory", ME, id=artist["id"])["directory"]["child"]
expect("albums as folders", [(b["id"], b["isDir"]) for b in below], [(a["id"], True) for a in artist["album"]])
below = call("getMusicDirectory", ME, id=album["id"])["directory"]
expect("songs in a folder", (below["parent"], below["child"]), (artist["id"], songs))
every = [a["id"] for a in call("getAlbumList2", ME, type="alphabeticalByName", size=500)["albumList2"]["album"]]
for kind in ("random", "newest", "alphabeticalByArtist"):
    got = call("getAlbumList2", ME, type=kind, size=500)["albumList2"]["album"]
    expect(kind, sorted(a["id"] for a in got), sorted(every))
for kind in ("frequent", "recent", "starred", "highest"):
    expect(kind, call("getAlbumList2", ME, type=kind)["albumList2"]["album"], [])
call("getAlbumList", ME, type="newest")
expect("a page", [a["id"] for a in call("getAlbumList2", ME, type="alphabeticalByName", size=1, offset=1)["albumList2"]["album"]], every[1:2])
expect("the wrong years", call("getAlbumList2", ME, type="byYear", fromYear=1801, toYear=1802)["albumList2"]["album"], [])
if album.get("year"):
    for years in ({"fromYear": 1900, "toYear": 2100}, {"fromYear": 2100, "toYear": 1900}):
        got = call("getAlbumList2", ME, type="byYear", size=500, **years)["albumList2"]["album"]
        expect("all years", album["id"] in [a["id"] for a in got], True)
call("getAlbumList2", ME, code=0, type="other")
call("getAlbumList2", ME, code=10)
call("getAlbumList2", ME, code=0, type="newest", size="x")
expect("other folder", call("getArtists", ME, code=70, musicFolderId=1)["error"]["message"], "Not found.")
call("getArtists", ME, musicFolderId=folder[0]["id"])
for genre in call("getGenres", ME)["genres"]["genre"]:
    got = call("getSongsByGenre", ME, genre=genre["value"], count=500)["songsByGenre"]["song"]
    expect("songs of a genre", len(got), genre["songCount"])
expect("no such genre", call("getSongsByGenre", ME, genre="'\"%")["songsByGenre"]["song"], [])
total = int(sql(BOX, "SELECT count(*) FROM entities WHERE kind='track' AND available"))
expect("random songs", len(call("getRandomSongs", ME, size=500)["randomSongs"]["song"]), total)

# Search, and the copy of everything.
for text in ("", '""'):
    all_songs = [call("search3", ME, query=text, artistCount=0, albumCount=0, songCount=1, songOffset=n)["searchResult3"]["song"]
                 for n in range(total + 1)]
    expect("a copy in pages", ([len(p) for p in all_songs], len({p[0]["id"] for p in all_songs[:-1]})), ([1] * total + [0], total))
got = call("search3", ME, query=songs[0]["title"])["searchResult3"]
expect("a title is found first", got["song"][0]["id"], songs[0]["id"])
expect("an artist is found", artist["id"] in [a["id"] for a in call("search3", ME, query=artist["name"].upper())["searchResult3"]["artist"]], True)
for text in ("%", "_", "\\", "qqqq", "'"):
    expect(f"a search for {text}", [len(x) for x in call("search3", ME, query=text)["searchResult3"].values()], [0, 0, 0])
call("search2", ME, query="tone")

# Files and pictures.
where = f"/rest/stream?{ME}&id={songs[0]['id']}"
status, whole, headers = ask(where)
expect("a song", (status, len(whole), headers["Content-Type"]), (200, songs[0]["size"], songs[0]["contentType"]))
status, part, headers = ask(where + "&maxBitRate=128&format=raw", headers={"Range": "bytes=10-19"})
expect("a part", (status, part, headers["Content-Range"]), (206, whole[10:20], f"bytes 10-19/{len(whole)}"))
status, small, headers = ask(where + "&maxBitRate=130")
expect("a smaller copy", (status, headers["Content-Type"], small[4:8], small == whole), (200, "audio/mp4", b"ftyp", False))
seen = json.loads(subprocess.run(["ffprobe", "-v", "error", "-show_format", "-show_streams", "-of", "json", "-"], input=small,
                                 capture_output=True, check=True).stdout)
expect("the copy is the whole song", (seen["streams"][0]["codec_name"], abs(float(seen["format"]["duration"]) - songs[0]["duration"]) < 1), ("aac", True))
status, part, headers = ask(where + "&maxBitRate=130", headers={"Range": "bytes=10-19"})
expect("a part of the copy", (status, part, headers["Content-Range"]), (206, small[10:20], f"bytes 10-19/{len(small)}"))
lossy = next(song for song in songs if song["suffix"] == "mp3")
expect("a small song stays as it is", len(ask(f"/rest/stream?{ME}&id={lossy['id']}&maxBitRate={lossy['bitRate'] + 1}")[1]), lossy["size"])
kept = sql(BOX, f"UPDATE file_streams SET codec='mystery' WHERE kind='audio' AND file_id=(SELECT file_id FROM entity_files WHERE entity_id='{lossy['id']}') RETURNING 1")
expect("an unknown format is changed", kept.split()[0], "1")
for more in ("", "&maxBitRate=128"):
    expect(f"a format that Heya does not know stays as it is {more}", len(ask(f"/rest/stream?{ME}&id={lossy['id']}{more}")[1]), lossy["size"])
sql(BOX, "UPDATE file_streams SET codec='mp3' WHERE codec='mystery'")
expect("only the head", ask(where, method="HEAD")[:2], (200, b""))
expect("a download", ask(where.replace("stream", "download"))[2]["Content-Disposition"], "attachment")
status, cover, headers = ask(f"/rest/getCoverArt?{ME}&id={album['id']}&size=100")
if headers["Content-Type"].startswith("image/"):
    expect("a cover", headers["Content-Type"] in ("image/jpeg", "image/png"), True)
else:
    print("NOT CHECKED: no cover in these samples")
    expect("no cover", b'code="70"' in cover, True)
for name in ("getSong", "getAlbum", "getArtist", "getMusicDirectory"):
    for wrong in ("0", "x", "00000000-0000-0000-0000-000000000000"):
        call(name, ME, code=70, id=wrong)
    call(name, ME, code=10)
film = sql(BOX, "SELECT id FROM entities WHERE kind='movie' LIMIT 1")
if film:
    for name in ("getSong", "getMusicDirectory"):
        call(name, ME, code=70, id=film)
    for name in ("stream", "download", "getCoverArt"):
        expect(f"a film through {name}", b'code="70"' in ask(f"/rest/{name}?{ME}&id={film}")[1], True)


def refused(name, code):
    data = ask(f"/rest/{name}?{ME}&id={songs[0]['id']}")[1]
    expect(f"{name} is refused", f'code="{code}"'.encode() in data[:400], True)


# What the account loves. Apps that browse folders send every ID as `id`.
def loved(name="getStarred2"):
    got = call(name, ME)["starred2" if name.endswith("2") else "starred"]
    return tuple([entry["id"] for entry in got[kind]] for kind in ("artist", "album", "song"))


SONG, SECOND = songs[0]["id"], songs[1]["id"]
expect("nothing loved", loved(), ([], [], []))
call("star", ME, id=[SONG, SECOND], albumId=album["id"], artistId=artist["id"])
expect("loved", loved(), ([artist["id"]], [album["id"]], [SECOND, SONG]))
expect("the same as folders", loved("getStarred"), loved())
expect("starred in lists", [("starred" in entry) for entry in (
    call("getSong", ME, id=SONG)["song"], call("getAlbum", ME, id=album["id"])["album"],
    call("getArtist", ME, id=artist["id"])["artist"], songs[0],
    next(a for i in call("getArtists", ME)["artists"]["index"] for a in i["artist"] if a["id"] == artist["id"]))],
    [True, True, True, False, True])
expect("a list of loved albums", [a["id"] for a in call("getAlbumList2", ME, type="starred")["albumList2"]["album"]], [album["id"]])
expect("Heya has them too", sorted(sql(BOX, "SELECT e.kind FROM lists l JOIN list_items i ON i.list_id=l.id JOIN entities e ON e.id=i.entity_id WHERE l.type='loved'").split()),
       ["album", "artist", "track", "track"])
call("star", ME, id=SONG)
expect("loved once", loved()[2], [SECOND, SONG])
call("unstar", ME, code=70, id=[SONG, "00000000-0000-0000-0000-000000000000"])
expect("nothing changes for a wrong ID", loved()[2], [SECOND, SONG])
call("unstar", ME, id=[album["id"], artist["id"], SECOND])
expect("no longer loved", loved(), ([], [], [SONG]))
call("star", ME, code=10)
if film:
    call("star", ME, code=70, id=film)

# Playlists.
made_list = once("createPlaylist", name="Mix & more", songId=[SECOND, SONG, SECOND])["playlist"]
twin = [p for p in call("getPlaylists", ME)["playlists"]["playlist"] if p["id"] != made_list["id"]]
LIST = made_list["id"]


def entries():
    return [song["id"] for song in call("getPlaylist", ME, id=LIST)["playlist"]["entry"]]


expect("a playlist", (made_list["name"], made_list["owner"], made_list["public"], made_list["songCount"], entries()),
       ("Mix & more", USER, False, 2, [SECOND, SONG]))
expect("in the list", ([(p["id"], p["songCount"], p["coverArt"]) for p in call("getPlaylists", ME)["playlists"]["playlist"]], twin),
       ([(LIST, 2, album["id"])], []))
expect("the length", made_list["duration"], round(sum(int(ms) for ms in sql(BOX, f"SELECT duration_ms FROM entities WHERE id IN ('{SONG}','{SECOND}')").split()) / 1000))
once("updatePlaylist", playlistId=LIST, name="Later", comment="a <b>", songIndexToRemove=0)
got = call("getPlaylist", ME, id=LIST)["playlist"]
expect("another name", (got["name"], got["comment"], [e["id"] for e in got["entry"]]), ("Later", "a <b>", [SONG]))
once("updatePlaylist", playlistId=LIST, songIdToAdd=SECOND, comment="")
got = call("getPlaylist", ME, id=LIST)["playlist"]
expect("one more song", ("comment" in got, [e["id"] for e in got["entry"]]), (False, [SONG, SECOND]))
once("updatePlaylist", playlistId=LIST, songIndexToRemove=0, songIdToAdd=SONG)
expect("a song taken out and put last", entries(), [SECOND, SONG])
once("createPlaylist", playlistId=LIST, songId=[SONG, SECOND])
expect("another order", entries(), [SONG, SECOND])
once("createPlaylist", playlistId=LIST, name="Later still")
expect("a new name keeps the songs", entries(), [SONG, SECOND])
call("updatePlaylist", ME, code=70, playlistId=LIST, songIndexToRemove=2)
call("updatePlaylist", ME, code=70, playlistId=LIST, songIdToAdd="00000000-0000-0000-0000-000000000000")
call("updatePlaylist", ME, code=50, playlistId=LIST, public="true")
call("updatePlaylist", ME, code=0, playlistId=LIST, songIndexToRemove="x")
call("createPlaylist", ME, code=0, name="LATER STILL")
call("createPlaylist", ME, code=10)
call("createPlaylist", ME, code=0, name="Long", songId=[SONG] * 501)
expect("a refused change changes nothing", entries(), [SONG, SECOND])
call("getPlaylists", ME, code=50, username="other")
sql(BOX, "INSERT INTO lists (account_id,type,name,rules) SELECT id,'playlist','Newest','{\"rules\":[],\"sort\":\"added\"}' "
         f"FROM accounts WHERE username='{USER}'")
smart = next(p for p in call("getPlaylists", ME)["playlists"]["playlist"] if p["name"] == "Newest")
expect("rules pick songs", (smart["readonly"], smart["songCount"], len(call("getPlaylist", ME, id=smart["id"])["playlist"]["entry"])),
       (True, min(total, 500), min(total, 500)))
call("updatePlaylist", ME, code=50, playlistId=smart["id"], songIdToAdd=SONG)
sql(BOX, "INSERT INTO accounts(id,username,password_hash) SELECT gen_random_uuid(),'other',password_hash FROM accounts LIMIT 1")
sql(BOX, "INSERT INTO library_access(account_id,library_id) SELECT a.id,l.id FROM accounts a,libraries l WHERE a.username='other'")
stranger = heya("/v1/sessions", {"username": "other", "password": PASSWORD})[1]["token"]
OTHER = salted(heya("/v1/account/app-passwords", {"name": "x"}, token=stranger)[1]["password"], "other")
expect("nobody else sees them", call("getPlaylists", OTHER)["playlists"]["playlist"], [])
for name, key in (("getPlaylist", "id"), ("deletePlaylist", "id"), ("updatePlaylist", "playlistId"), ("createPlaylist", "playlistId")):
    call(name, OTHER, code=70, **{key: LIST})
once("deletePlaylist", id=LIST)
call("getPlaylist", ME, code=70, id=LIST)
call("deletePlaylist", ME, code=70, id=LIST)

# Plays.
def plays():
    return call("getSong", ME, id=SONG)["song"]["playCount"]


now = int(time.time() * 1000)
once("scrobble", id=SONG, submission="false")
expect("what plays now is no play", plays(), 0)
for _ in range(3):
    once("scrobble", id=SONG, time=now - 3_600_000, submission="true")
expect("a play sent again counts once", plays(), 1)
once("scrobble", id=[SONG, SECOND], time=[now - 1_800_000, now])
expect("two plays at once", (plays(), "played" in call("getSong", ME, id=SONG)["song"]), (2, True))
once("scrobble", id=SONG)
expect("a play without a time", plays(), 3)
expect("they are in the history", sql(BOX, f"SELECT count(*) FROM play_events WHERE entity_id='{SONG}' AND completed AND device_name IS NOT NULL"), "3")
for kind in ("frequent", "recent"):
    expect(f"albums by {kind}", [a["id"] for a in call("getAlbumList2", ME, type=kind)["albumList2"]["album"]], [album["id"]])
call("scrobble", ME, code=0, id=SONG, time=now - 40 * 86_400_000)
call("scrobble", ME, code=0, id=SONG, time="yesterday")
call("scrobble", ME, code=0, id=[SONG, SECOND], time=now)
call("scrobble", ME, code=70, id=album["id"])
call("scrobble", ME, code=10)
expect("a refused play does not count", plays(), 3)

# What a phone does when somebody seeks: parts of one song at once, one of them
# near the end, and a connection that ends in the middle. It is one stream.
sql(BOX, "UPDATE accounts SET max_streams=1; DELETE FROM playback_sessions")
for more, all_bytes in (("", whole), ("&maxBitRate=130", small)):
    size = len(all_bytes)
    parts = [(0, None), (size // 2, None), (size - 4096, None), (size // 3, size // 3 + 65535), (0, 1), (size - 1, size - 1)]

    def part(where_from, more=more):
        start, end = where_from
        got = ask(where + more, headers={"Range": f"bytes={start}-{'' if end is None else end}"})
        return got[0], got[1]

    with concurrent.futures.ThreadPoolExecutor(len(parts)) as pool:
        got = list(pool.map(part, parts))
    expect(f"parts at once {more}", [g == (206, all_bytes[a:None if b is None else b + 1]) for g, (a, b) in zip(got, parts)], [True] * len(parts))
    cut = socket.create_connection(HOST.split(":"))
    cut.sendall(f"GET {where}{more} HTTP/1.1\r\nHost: x\r\n\r\n".encode())
    expect("a start that is cut off", len(cut.recv(1000)) > 0, True)
    cut.close()
    expect(f"after a cut connection {more}", part((size // 2, None)), (206, all_bytes[size // 2:]))
    expect(f"a part behind the end {more}", ask(where + more, headers={"Range": f"bytes={size}-"})[0], 416)
expect("all of it is one stream", sql(BOX, "SELECT count(*) FROM playback_sessions"), "1")
sql(BOX, "UPDATE accounts SET max_streams=NULL")

# Rights, as they change.
sql(BOX, "UPDATE accounts SET may_download=false")
refused("download", 50)
expect("playing stays", ask(where)[0:2], (200, whole))
expect("no download role", call("getUser", ME)["user"]["downloadRole"], False)
sql(BOX, "UPDATE accounts SET may_download=true,max_music_kbps=1; DELETE FROM playback_sessions")
refused("stream", 50)
refused("download", 50)
expect("the limit is told", call("getUser", ME)["user"]["maxBitRate"], 1)
sql(BOX, "UPDATE accounts SET max_music_kbps=128")
for more in ("", "&maxBitRate=320", "&format=raw"):
    status, got, headers = ask(where + more)
    expect(f"an account with a limit gets the copy {more}", (status, headers["Content-Type"], got == small), (200, "audio/mp4", True))
refused("download", 50)
sql(BOX, "UPDATE file_streams SET codec='mystery' WHERE codec='flac'")
refused("stream", 50)
sql(BOX, "UPDATE file_streams SET codec='flac' WHERE codec='mystery'")
expect("Heya says that apps can come", heya("/v1/sessions/current", token=token)[1]["subsonic"], True)
sql(BOX, "UPDATE accounts SET max_music_kbps=NULL,max_streams=1; DELETE FROM playback_sessions")
second = salted(heya("/v1/account/app-passwords", {"name": "Tablet"}, token=token)[1]["password"])
expect("the first device", ask(where)[0:2], (200, whole))
for more in ("", "&maxBitRate=128"):
    expect(f"the second device {more}", b'code="50"' in ask(f"/rest/stream?{second}&id={songs[0]['id']}{more}")[1][:400], True)
sql(BOX, "UPDATE accounts SET max_streams=NULL,max_age=0")
expect("the age limit does not touch music", ask(where)[0:2], (200, whole))
sql(BOX, "UPDATE accounts SET max_age=NULL")
sql(BOX, "CREATE TABLE kept AS SELECT * FROM library_access; DELETE FROM library_access")
for name in ("getSong", "getMusicDirectory"):
    call(name, ME, code=70, id=songs[0]["id"] if name == "getSong" else album["id"])
for name in ("stream", "download", "getCoverArt"):
    refused(name, 70)
for name, key in (("getArtists", "index"), ("getMusicFolders", "musicFolder"), ("getGenres", "genre")):
    got = call(name, ME)
    expect(f"{name} without a library", next(v for v in got.values() if isinstance(v, dict))[key], [])
expect("search without a library", [len(x) for x in call("search3", ME, query="")["searchResult3"].values()], [0, 0, 0])
sql(BOX, "INSERT INTO library_access SELECT * FROM kept; DROP TABLE kept")

# Lyrics from a file beside the song. A song without any has an empty list.
by_title = {s["title"].split()[0]: s["id"] for s in songs}
got = call("getLyricsBySongId", ME, id=by_title["sine"])["lyricsList"]["structuredLyrics"]
expect("lyrics with times", got, [{"lang": "und", "synced": True, "line": [
    {"start": 1500, "value": "One & <two>"}, {"start": 62250, "value": "Three"}]}])
got = call("getLyricsBySongId", ME, id=by_title["brown"])["lyricsList"]["structuredLyrics"]
expect("lyrics without times", got, [{"lang": "und", "synced": False, "line": [{"value": "First"}, {"value": "Second"}]}])
expect("no lyrics", call("getLyricsBySongId", ME, id=by_title["pink"])["lyricsList"], {"structuredLyrics": []})
call("getLyricsBySongId", ME, code=70, id=album["id"])
call("getLyricsBySongId", ME, code=10)
expect("the app is told", "songLyrics" in [e["name"] for e in call("getOpenSubsonicExtensions", "")["openSubsonicExtensions"]], True)

# The switch, the end of a password, and the log.
switch(False)
expect("off", ask(f"/rest/ping?{ME}")[0], 404)
expect("Heya says so", heya("/v1/sessions/current", token=token)[1]["subsonic"], False)
expect("no password while it is off", heya("/v1/account/app-passwords", {"name": "x"}, token=token)[1]["code"], "not_ready")
# As an administrator does it, and nobody else.
SWITCH = "/v1/admin/apps/subsonic"
expect("not for everybody", heya(SWITCH, {"enabled": True}, token=token, method="PUT")[0], 403)
sql(BOX, "UPDATE accounts SET is_admin=true")
got = heya(SWITCH, {"enabled": True}, token=token, method="PUT")
expect("turned on", (got[0], got[1]["enabled"], got[1]["missing"]), (200, True, []))
call("ping", ME)
expect("turned off", heya(SWITCH, {"enabled": False}, token=token, method="PUT")[0], 200)
expect("off again", ask(f"/rest/ping?{ME}")[0], 404)
expect("turned on again", heya(SWITCH, {"enabled": True}, token=token, method="PUT")[0], 200)
expect("written down", sql(BOX, "SELECT string_agg(action,' ' ORDER BY id) FROM audit_log WHERE action LIKE 'subsonic.%'"),
       "subsonic.enabled subsonic.disabled subsonic.enabled")
sql(BOX, "UPDATE accounts SET is_admin=false")
call("ping", ME)
sql(BOX, "UPDATE accounts SET disabled=true")
call("ping", ME, code=40)
sql(BOX, "UPDATE accounts SET disabled=false")
sql(BOX, f"UPDATE app_passwords SET sealed=(SELECT sealed FROM app_passwords WHERE session_id<>'{made['id']}' LIMIT 1) WHERE session_id='{made['id']}'")
call("ping", ME, code=40)
call("ping", plain(SECRET))
expect("revoked", heya(f"/v1/sessions/{made['id']}", method="DELETE", token=token)[0], 204)
expect("the password is gone", sql(BOX, f"SELECT count(*) FROM app_passwords WHERE session_id='{made['id']}'"), "0")
call("ping", plain(SECRET), code=40)
call("ping", f"apiKey={SECRET}", code=44)
call("ping", second)
expect("audited", sql(BOX, "SELECT count(*) FROM audit_log WHERE action='app_password.created'"), "3")
sql(BOX, "ALTER TABLE entities RENAME TO broken")
call("search3", second, code=0, status=503, query="secretquery")
sql(BOX, "ALTER TABLE broken RENAME TO entities")
log = pathlib.Path(os.environ["HEYA_TEST_LOG"]).read_text()
hashed = urllib.parse.parse_qs(ME)["t"][0]
for secret in (SECRET, SECRET.encode().hex(), hashed, PASSWORD, "secretquery", "c19b2d"):
    expect("nothing secret in the log", secret in log, False)
print(f"{len(compared)} calls compared with the description" if SPEC else "not compared with the description")
print(f"{len(failed)} failed")
raise SystemExit(bool(failed))

#!/usr/bin/env python3
"""Check files, parts of files and signed IDs, and what ends them. Run it through heya_server.py."""

import concurrent.futures
import hmac
import http.client
import json
import os
import pathlib
import socket
import subprocess
import time
import urllib.parse
import uuid

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
USER, PASSWORD = os.environ["JELLYFIN_USER"], os.environ["JELLYFIN_PASSWORD"]
HOST = urllib.parse.urlsplit(URL).netloc
WEEK = int(time.time()) // (7 * 24 * 3600)
failed = []


def ask(path, token=None, body=None, method=None, headers=None, **query):
    link = http.client.HTTPConnection(HOST, timeout=30)
    headers = {"Authorization": 'MediaBrowser Client="Infuse", Device="TV"' +
               (f', Token="{token}"' if token else ""), **(headers or {})}
    link.request(method or ("GET" if body is None else "POST"),
                 path + ("?" + urllib.parse.urlencode(query) if query else ""),
                 None if body is None else json.dumps(body), headers)
    answer = link.getresponse()
    data = answer.read()
    link.close()
    return answer.status, data, answer.headers


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


def sign_in(device="TV"):
    headers = {"Authorization": f'MediaBrowser Client="Infuse", Device="{device}"'}
    return json.loads(ask("/Users/AuthenticateByName", None, {"Username": USER, "Pw": PASSWORD}, headers=headers)[1])


def signed(session, file, week=WEEK):
    """The ID that the server makes, with the key of this throwaway server."""
    own = hmac.digest(KEY, b"heya.jellyfin.source-key.2", "sha256")
    key = hmac.digest(own, uuid.UUID(session).bytes + week.to_bytes(8, "big"), "sha256")
    return subprocess.run(["openssl", "enc", "-aes-256-ecb", "-nopad", "-K", key.hex()],
                          input=uuid.UUID(file).bytes, capture_output=True, check=True).stdout.hex()


def stream(item, token=None, source=None, method=None, **headers):
    query = {"static": "true", **({"MediaSourceId": source} if source else {})}
    return ask(f"/Videos/{item}/stream", token, method=method,
               headers={name.replace("_", "-"): value for name, value in headers.items()}, **query)


def code(*args, **more):
    return stream(*args, Range="bytes=0-9", **more)[0]


def rows(where="true"):
    return int(sql(BOX, f"SELECT count(*) FROM playback_sessions WHERE {where}"))


first, second = sign_in(), sign_in("Mac")
# The server makes its key when it needs one for the first time.
KEY = (pathlib.Path(os.environ["HEYA_TEST_LOG"]).parent / "data/keys/smb.key").read_bytes()
token, session = first["AccessToken"], first["SessionInfo"]["Id"]
films = {}
for film in json.loads(ask("/Items", token, includeItemTypes="Movie", recursive="true", fields="MediaSources")[1])["Items"]:
    films.setdefault(film["Name"], film)
film, other = films["Blue Card"], films["Bright Card"]
item, source = film["Id"], film["MediaSources"][0]
file = sql(BOX, f"SELECT file_id FROM entity_files WHERE entity_id='{item}'")
strange = sql(BOX, f"SELECT file_id FROM entity_files WHERE entity_id='{other['Id']}'")
real = (pathlib.Path(sql(BOX, f"SELECT p.path||'/'||f.path FROM library_files f JOIN library_paths p"
                              f" ON p.id=f.library_path_id WHERE f.id='{file}'"))).read_bytes()

# The ID of a file.
expect("signed for this sign-in and week", source["Id"], signed(session, file))
expect("says nothing of the file", source["Id"] == file.replace("-", ""), False)
info = json.loads(ask(f"/Items/{item}/PlaybackInfo", second["AccessToken"], {})[1])["MediaSources"][0]
expect("another device has another", info["Id"] == source["Id"], False)

# Whole files and parts, with a token and without one.
for name, way in (("token", {"token": token}), ("token and ID", {"token": token, "source": source["Id"]}),
                  ("ID alone", {"source": source["Id"]})):
    status, data, headers = stream(item, **way)
    expect(f"{name}: all of it", (status, data == real, headers["Accept-Ranges"]), (200, True, "bytes"))
    expect(f"{name}: headers", (headers["Cache-Control"], headers["Referrer-Policy"]), ("private, no-store", "no-referrer"))
    size = len(real)
    for given, start, end in ((f"bytes=0-99", 0, 100), ("bytes=5000-", 5000, size), ("bytes=-7", size - 7, size)):
        status, data, headers = stream(item, Range=given, **way)
        expect(f"{name}: {given}", (status, data == real[start:end], headers["Content-Range"]),
               (206, True, f"bytes {start}-{end - 1}/{size}"))
    expect(f"{name}: beyond the end", stream(item, Range=f"bytes={size}-", **way)[0], 416)
    status, data, headers = stream(item, method="HEAD", **way)
    expect(f"{name}: HEAD", (status, data, headers["Content-Length"]), (200, b"", str(size)))
expect("one ticket for all of these", rows(f"file_id='{file}'"), 1)
expect("with an ending", ask(f"/videos/{item}/stream.mkv", token, headers={"Range": "bytes=0-9"})[0], 206)
expect("token in the address", ask(f"/Videos/{item}/stream", ApiKey=token, headers={"Range": "bytes=0-9"})[0], 206)
expect("no conversion", ask(f"/Videos/{item}/stream", token, static="false")[0], 501)
for name in ("stream.m3u8", "stream.mpd"):
    expect(f"no {name}", ask(f"/Videos/{item}/{name}", token)[0], 501)

# Only the token keeps a sign-in alive. The ID alone does not.
soon = "expires_at<now()+interval '6 days'"
ends = f"SELECT {soon} FROM account_sessions WHERE id='{session}'"
sql(BOX, "UPDATE account_sessions SET created_at=now()-interval '2 hours',"
         "expires_at=now()+interval '5 days',last_seen_at=now()-interval '1 hour'")
expect("the ID plays", ask(f"/Videos/{item}/stream", None, headers={"Range": "bytes=0-9"}, MediaSourceId=source["Id"])[0], 206)
expect("and does not extend", sql(BOX, ends), "t")
ask("/Users/Me", token)
expect("the token extends", sql(BOX, ends), "f")

# Many parts at once, for a file without a ticket yet.
sql(BOX, "DELETE FROM playback_sessions")
with concurrent.futures.ThreadPoolExecutor(12) as pool:
    found = list(pool.map(lambda n: stream(item, source=source["Id"], Range=f"bytes={n * 1000}-{n * 1000 + 999}"), range(24)))
expect("parts at once", all(f[0] == 206 and f[1] == real[n * 1000:n * 1000 + 1000] for n, f in enumerate(found)), True)
expect("still one ticket", rows(), 1)

# IDs that open nothing by themselves.
flipped = f"{int(source['Id'], 16) ^ 1:032x}"
for name, bad in (("one digit changed", flipped), ("the plain ID of the file", file.replace("-", "")),
                  ("the ID of the title", item), ("another file's", signed(session, strange)),
                  ("two weeks old", signed(session, file, WEEK - 2)), ("next week's", signed(session, file, WEEK + 1)),
                  ("nothing", None), ("no ID at all", "x")):
    expect(f"{name}: alone", code(item, source=bad), 401)
expect("last week's", code(item, source=signed(session, file, WEEK - 1)), 206)
expect("for another title", code(other["Id"], source=source["Id"]), 401)
expect("an unknown title", code("0" * 31 + "1", source=source["Id"]), 401)
expect("a wrong token is not replaced by the ID", code(item, token="0" * 32, source=source["Id"]), 401)
expect("nor one of no kind", code(item, token="x", source=source["Id"]), 401)
expect("an old ID with a token", code(item, token=token, source=signed(session, file, WEEK - 30)), 206)
expect("an unknown ID of the only file", code(item, token=token, source=flipped), 206)
sql(BOX, f"UPDATE entity_files SET entity_id='{item}' WHERE file_id='{strange}'")
expect("an unknown ID among two files", code(item, token=token, source=flipped), 404)
expect("an old ID among two files", stream(item, token=token, source=signed(session, file, WEEK - 30))[1] == real, True)
sql(BOX, f"UPDATE entity_files SET entity_id='{other['Id']}' WHERE file_id='{strange}'")

# In Jellyfin a version is an item too, so some apps put its ID in the place of the title.
mine, theirs = {"token": token}, {"token": second["AccessToken"]}
for name, id_, way, wanted in (
        ("with a token", source["Id"], mine, 206), ("and named twice", source["Id"], {**mine, "source": source["Id"]}, 206),
        ("last week's", signed(session, file, WEEK - 1), mine, 206), ("an old one", signed(session, file, WEEK - 30), mine, 206),
        ("too old", signed(session, file, WEEK - 53), mine, 404), ("next week's", signed(session, file, WEEK + 1), mine, 404),
        ("one digit changed", flipped, mine, 404), ("the plain ID of the file", file.replace("-", ""), mine, 404),
        ("of another device", source["Id"], theirs, 404), ("a wrong token", source["Id"], {"token": "0" * 32}, 401),
        ("alone", source["Id"], {}, 401), ("alone and named twice", source["Id"], {"source": source["Id"]}, 401),
        ("last week's, alone", signed(session, file, WEEK - 1), {"source": signed(session, file, WEEK - 1)}, 401)):
    expect(f"version as the title: {name}", code(id_, **way), wanted)
expect("it is the same film", stream(source["Id"], token)[1] == real, True)
expect("the title counts when it is one", stream(item, token, source=signed(session, strange))[1] == real, True)
for path in (f"/Items/{source['Id']}", f"/Users/{first['User']['Id']}/Items/{source['Id']}"):
    expect("a version is looked up as its title", json.loads(ask(path, token)[1]).get("Id"), item)
    expect("not by another device", ask(path, second["AccessToken"])[0], 404)
    expect("nor without a token", ask(path)[0], 401)
for path in ("/Items/{}/Download", "/Items/{}/Images/Primary", "/Items/{}/PlaybackInfo", "/MediaSegments/{}"):
    expect(f"not for {path}", ask(path.format(source["Id"]), token)[0], 404)
for path in ("UserPlayedItems", "UserFavoriteItems"):
    expect("nor to mark it", ask(f"/{path}/{source['Id']}", token, method="POST")[0], 404)
answers = {ask(f"/Videos/{title}/stream", MediaSourceId=id_)[:2] for title, id_ in (
    (other["Id"], source["Id"]), (item, signed(session, file, WEEK - 2)), (item, flipped), (source["Id"], source["Id"]))}
expect("a refused ID never says why", len(answers), 1)

for method, path, body in (("GET", "/Items", None), ("GET", f"/Items/{item}", None), ("GET", f"/Items/{item}/Download", None),
                           ("POST", f"/Items/{item}/PlaybackInfo", {}), ("POST", f"/UserPlayedItems/{item}", None),
                           ("GET", f"/Items/{item}/Images/Primary", None), ("POST", f"/Videos/{item}/stream", None)):
    got = ask(path, None, body, method, MediaSourceId=source["Id"])[0]
    expect(f"the ID does not open {method} {path}", got in (401, 501) and got, 401)
expect("reports name it", ask("/Sessions/Playing/Progress", token,
       {"ItemId": item, "MediaSourceId": source["Id"], "PositionTicks": 300_000_000})[0], 204)

# Downloads are a right of their own.
status, data, headers = ask(f"/Items/{item}/Download", token)
expect("download", (status, data == real, headers["Content-Disposition"]), (200, True, "attachment"))
sql(BOX, "UPDATE accounts SET is_admin=false,may_download=false")
expect("no download", ask(f"/Items/{item}/Download", token)[0], 403)
expect("but it plays", code(item, source=source["Id"]), 206)

# Another account, whose devices do not count here.
sql(BOX, "INSERT INTO accounts(id,username,password_hash) SELECT gen_random_uuid(),'other',password_hash FROM accounts LIMIT 1")
sql(BOX, "INSERT INTO account_sessions(id,account_id,token_hash,expires_at,app) SELECT gen_random_uuid(),id,"
         "sha256('x'),now()+interval '1 day','jellyfin' FROM accounts WHERE username='other'")
foreign = sql(BOX, "SELECT s.id FROM account_sessions s JOIN accounts a ON a.id=s.account_id WHERE a.username='other'")
expect("another account without the library", code(item, source=signed(foreign, file)), 404)


def slowly(change, source=None):
    """Start a film, change something, and read on. True when it was cut off."""
    big = max(films.values(), key=lambda f: f["MediaSources"][0]["Size"])
    source = source or big["MediaSources"][0]["Id"]
    link = socket.socket()
    link.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    link.settimeout(20)
    link.connect((HOST.split(":")[0], int(HOST.split(":")[1])))
    link.sendall(f"GET /Videos/{big['Id']}/stream?static=true&MediaSourceId={source}"
                 f" HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n".encode())
    first = link.recv(4096)
    expect("the film started", first[:12], b"HTTP/1.1 200")
    got = len(first)
    time.sleep(1.2)
    change()
    try:
        while part := link.recv(1 << 16):
            got += len(part)
    except ConnectionError:
        pass
    link.close()
    return got < big["MediaSources"][0]["Size"]


expect("a film to its end", slowly(lambda: None), False)

# What ends a stream that runs, and the next one.
limit = "UPDATE accounts SET max_video_height={}; DELETE FROM playback_sessions"
expect("a stricter limit cuts it off", slowly(lambda: sql(BOX, limit.format(144))), True)
expect("and refuses the next", code(item, source=source["Id"]), 403)
expect("with a token too", code(item, token=token, source=source["Id"]), 403)
sql(BOX, limit.format("NULL"))
expect("until it is lifted", code(item, source=source["Id"]), 206)
sql(BOX, "UPDATE accounts SET max_streams=1")
expect("a second device has to wait", code(item, token=second["AccessToken"]), 403)
expect("but not the same one, signed in again", code(item, token=sign_in()["AccessToken"]), 206)
sql(BOX, "UPDATE accounts SET max_streams=NULL")

take = "DELETE FROM library_access WHERE library_id=(SELECT library_id FROM library_files WHERE id='%s')" % file
grant = sql(BOX, f"SELECT account_id||''','''||library_id FROM library_access"
                 f" WHERE library_id=(SELECT library_id FROM library_files WHERE id='{file}')")
expect("a library that is taken away cuts it off", slowly(lambda: sql(BOX, take)), True)
expect("its ID opens nothing", code(item, source=source["Id"]), 404)
expect("nor does a token", code(item, token=token), 404)
expect("nor as the title", code(source["Id"], token=token), 404)
expect("nor to look it up", ask(f"/Items/{source['Id']}", token)[0], 404)
sql(BOX, f"INSERT INTO library_access(account_id,library_id) VALUES('{grant}')")
expect("given again", code(item, source=source["Id"]), 206)

expect("signing out cuts it off", slowly(lambda: ask("/Sessions/Logout", token, method="POST")), True)
expect("an ended device's ID", code(item, source=source["Id"]), 401)
expect("nor as the title with its token", code(source["Id"], token=token), 401)
expect("the other device goes on", code(item, source=info["Id"]), 206)
sql(BOX, "UPDATE accounts SET disabled=true")
expect("a disabled account", (code(item, source=info["Id"]), code(info["Id"], token=second["AccessToken"])), (401, 401))
sql(BOX, "UPDATE accounts SET disabled=false")

# An administrator sets an age limit while a film runs.
me = sql(BOX, "SELECT id FROM accounts WHERE username<>'other'")
sql(BOX, "UPDATE accounts SET is_admin=true,may_download=true WHERE username='other'")
link = http.client.HTTPConnection(HOST, timeout=30)
link.request("POST", "/v1/sessions", json.dumps({"username": "other", "password": PASSWORD}),
             {"Content-Type": "application/json"})
chief = json.loads(link.getresponse().read())["token"]


def age(limit):
    link = http.client.HTTPConnection(HOST, timeout=30)
    link.request("PATCH", f"/v1/admin/users/{me}", json.dumps({"age": {"max_age": limit}}),
                 {"Authorization": f"Bearer {chief}", "Content-Type": "application/json"})
    expect(f"age limit {limit}", link.getresponse().status, 204)


old = max(films.values(), key=lambda f: f["MediaSources"][0]["Size"])["Id"]
sql(BOX, f"UPDATE entities SET min_age=CASE WHEN id='{old}' THEN 18 ELSE 0 END")
runs = json.loads(ask(f"/Items/{old}/PlaybackInfo", second["AccessToken"], {})[1])["MediaSources"][0]["Id"]
expect("a new age limit cuts a film off", slowly(lambda: age(12), runs), True)
expect("and refuses the next", (code(old, source=runs), code(old, token=second["AccessToken"]),
                             code(runs, token=second["AccessToken"])), (404, 404, 404))
expect("nor to look it up", ask(f"/Items/{runs}", second["AccessToken"])[0], 404)
age(None)
expect("which opens again", ask(f"/Items/{runs}", second["AccessToken"])[0], 200)
expect("until it is lifted", code(old, source=runs), 206)
sql(BOX, "UPDATE accounts SET is_admin=false WHERE username='other'")

# The switch, which an administrator has.
def switch(token, on=None):
    link = http.client.HTTPConnection(HOST, timeout=30)
    link.request("GET" if on is None else "PUT", "/v1/admin/apps/jellyfin",
                 None if on is None else json.dumps({"enabled": on}),
                 {"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
    answer = link.getresponse()
    return answer.status, json.loads(answer.read())


body = json.dumps({"username": USER, "password": PASSWORD})
link = http.client.HTTPConnection(HOST, timeout=30)
link.request("POST", "/v1/sessions", body, {"Content-Type": "application/json"})
own = json.loads(link.getresponse().read())["token"]
expect("not for everybody", (switch(own)[0], switch(own, False)[0]), (403, 403))
expect("nor for an app", switch(second["AccessToken"], False)[0], 401)
sql(BOX, "UPDATE accounts SET is_admin=true,may_download=true WHERE username<>'other'")
status, state = switch(own)
expect("on now", (status, state["enabled"]), (200, True))
if state["missing"]:
    expect("cannot be turned on yet", switch(own, True), (409, {"code": "not_ready", "missing": state["missing"]}))
big = max(films.values(), key=lambda f: f["MediaSources"][0]["Size"])["Id"]
again = json.loads(ask(f"/Items/{big}/PlaybackInfo", second["AccessToken"], {})[1])["MediaSources"][0]["Id"]
expect("turning it off cuts a film off", slowly(lambda: switch(own, False), again), True)
expect("off", (switch(own)[1]["enabled"], code(item, source=info["Id"]), code(item, token=second["AccessToken"]),
               code(info["Id"], token=second["AccessToken"])),
       (False, 404, 404, 404))
expect("no tickets are left", rows("account_session_id IN (SELECT id FROM account_sessions WHERE app='jellyfin')"), 0)
expect("written down", sql(BOX, "SELECT count(*) FROM audit_log WHERE action='jellyfin.disabled'"), "1")
sql(BOX, "UPDATE config SET value='yes' WHERE key='jellyfin_api'")
expect("a damaged value is off", code(item, source=info["Id"]), 404)
sql(BOX, "UPDATE config SET value='true' WHERE key='jellyfin_api'")
expect("the sign-in is still there", code(item, token=second["AccessToken"]), 206)

log = pathlib.Path(os.environ["HEYA_TEST_LOG"]).read_text()
expect("nothing secret in the log", [s for s in (token, second["AccessToken"], source["Id"], info["Id"], PASSWORD,
                                               file, file.replace("-", "")) if s in log], [])
print(f"failed: {len(failed)}")
raise SystemExit(bool(failed))

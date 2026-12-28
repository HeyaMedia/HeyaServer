#!/usr/bin/env python3
"""Check pictures that an app asks for without a token, and what ends that. Run it through heya_server.py."""

import hmac
import http.client
import json
import os
import pathlib
import subprocess
import time
import urllib.parse
import uuid

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
USER, PASSWORD = os.environ["JELLYFIN_USER"], os.environ["JELLYFIN_PASSWORD"]
LOG = pathlib.Path(os.environ["HEYA_TEST_LOG"])
WEEK = int(time.time()) // (7 * 24 * 3600)
failed = []


# The check is a proxy that the server trusts, so it can come from many places.
HOME, ELSEWHERE = "203.0.113.1", "203.0.113.200"


def ask(path, token=None, body=None, device="TV", at=HOME, more=None, **query):
    link = http.client.HTTPConnection(urllib.parse.urlsplit(URL).netloc, timeout=30)
    own = f', Token="{token}"' if token else ""
    headers = {} if device is None else {"Authorization": f'MediaBrowser Client="Test", Device="{device}"{own}'}
    headers |= {"X-Forwarded-For": at} | (more or {})
    link.request("GET" if body is None else "POST", path + ("?" + urllib.parse.urlencode(query) if query else ""),
                 None if body is None else json.dumps(body), headers)
    answer = link.getresponse()
    data = answer.read()
    link.close()
    return answer.status, data


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


def sign_in(device="TV", user=USER):
    return json.loads(ask("/Users/AuthenticateByName", None, {"Username": user, "Pw": PASSWORD}, device)[1])


def titles(token, **query):
    return {i["Name"]: i for i in json.loads(ask("/Items", token, recursive="true", **query)[1])["Items"]}


def picture(shown, tag, kind="Primary", at=ELSEWHERE, **query):
    """As a plain image element asks for it: nothing but the address."""
    return ask(f"/Items/{shown}/Images/{kind}", device=None, at=at, **({"tag": tag} if tag else {}), **query)[0]


def code(session, shown, week=WEEK, purpose=b"heya.jellyfin.picture-key.1"):
    """The code that the server makes, with the key of this throwaway server."""
    own = hmac.digest(KEY, purpose, "sha256")
    key = hmac.digest(own, uuid.UUID(session).bytes + week.to_bytes(8, "big"), "sha256")
    return subprocess.run(["openssl", "enc", "-aes-256-ecb", "-nopad", "-K", key.hex()],
                          input=uuid.UUID(shown).bytes, capture_output=True, check=True).stdout.hex()


sql(BOX, "INSERT INTO network_ranges(kind,range) VALUES('proxy','127.0.0.1/32')")
time.sleep(6)
first, second = sign_in(), sign_in("Mac")
KEY = (LOG.parent / "data/keys/smb.key").read_bytes()
token = first["AccessToken"]
session = first["SessionInfo"]["Id"]
films = titles(token, includeItemTypes="Movie,Series")
shown = [i for i in films.values() if i["ImageTags"].get("Primary")]
film, other = shown[0], shown[1]
item, tag = film["Id"], film["ImageTags"]["Primary"]
revision, own = tag.rsplit("-", 1)
expect("the code is the one for this sign-in", own, code(session, item))

expect("a picture with its tag", picture(item, tag), 200)
expect("in another size", picture(item, tag, fillWidth=100, quality=90), 200)
for name, id_, wrong in (("no tag", item, None), ("only the revision", item, revision), ("a changed code", item, tag[:-1] + ("0" if tag[-1] != "0" else "1")),
                         ("another title", other["Id"], tag), ("no title", str(uuid.uuid4()), tag),
                         ("the week before last", item, f"{revision}-{code(session, item, WEEK - 2)}"),
                         ("the code of a file", item, f"{revision}-{code(session, item, purpose=b'heya.jellyfin.source-key.2')}")):
    expect(name, picture(id_, wrong), 401)
expect("last week's", picture(item, f"{revision}-{code(session, item, WEEK - 1)}"), 200)
expect("a wrong token is not replaced", ask(f"/Items/{item}/Images/Primary", "0" * 32, tag=tag)[0], 401)
expect("nor is another account", picture(item, tag, userId=str(uuid.uuid4())), 403)
theirs = titles(second["AccessToken"], includeItemTypes="Movie,Series")[film["Name"]]["ImageTags"]["Primary"]
expect("each sign-in has its own", (theirs != tag, theirs.rsplit("-", 1)[0], picture(item, theirs)), (True, revision, 200))

# It opens pictures only.
for path in (f"/Items/{item}", f"/Items/{item}/Download", f"/Videos/{item}/stream", f"/Items/{item}/PlaybackInfo", "/Items", "/UserViews"):
    for query in ({"tag": tag}, {"tag": tag, "mediaSourceId": own}, {"api_key": own}, {"mediaSourceId": own, "static": "true"}):
        expect(f"not {path}", ask(path, device=None, **query)[0], 401)

# An app that never sends the tag: the sign-ins at its address count.
def bare(at=HOME, shown=item, **query):
    return picture(shown, None, at=at, **query)


sql(BOX, """INSERT INTO accounts(username,password_hash) SELECT 'child',password_hash FROM accounts LIMIT 1""")
sql(BOX, """INSERT INTO library_access(account_id,library_id) SELECT a.id,l.library_id FROM accounts a, library_access l
            WHERE a.username='child' ON CONFLICT DO NOTHING""")
expect("no tag, where the app is signed in", (bare(), bare(fillWidth=100, quality=90)), (200, 200))
expect("a tag of an old sign-in there", picture(item, "a1b2-" + "0" * 32, at=HOME), 200)
expect("somewhere else", bare(ELSEWHERE), 401)
expect("a proxy that nobody trusts", ask(f"/Items/{item}/Images/Primary", device=None, at="127.0.0.1")[0], 401)
expect("an invented title", bare(shown=str(uuid.uuid4())), 404)
expect("a wrong token there", ask(f"/Items/{item}/Images/Primary", "0" * 32)[0], 401)
expect("somebody else's name", bare(userId=str(uuid.uuid4())), 403)
for path in (f"/Items/{item}", "/Items", f"/Videos/{item}/stream", f"/Items/{item}/Download"):
    expect(f"still not {path}", ask(path, device=None)[0], 401)
expect("a picture of an account", ask(f"/Users/{uuid.uuid4()}/Images/Primary", device=None)[0], 404)
songs = [i for i in json.loads(ask("/Items", token, recursive="true", includeItemTypes="MusicAlbum")[1])["Items"]
         if i["ImageTags"].get("Primary")]
child = sign_in("Tablet", "child")["AccessToken"]
expect("two accounts that both may", (bare(), [bare(shown=a["Id"]) for a in songs]), (200, [200] * len(songs)))
sql(BOX, "UPDATE accounts SET max_age=12 WHERE username='child'")
sql(BOX, f"UPDATE entities SET min_age=16 WHERE id='{item}'")
sql(BOX, "UPDATE entities SET min_age=18 WHERE kind='album'")
sql(BOX, f"UPDATE entities SET min_age=6 WHERE id='{other['Id']}'")
expect("a child at the same address", (bare(), bare(shown=other["Id"])), (404, 200))
expect("nor explicit albums", [bare(shown=a["Id"]) for a in songs], [404] * len(songs))
expect("the one with the tag still sees it", picture(item, tag), 200)
sql(BOX, "UPDATE accounts SET max_age=NULL WHERE username='child'")
sql(BOX, "UPDATE entities SET min_age=NULL")
sql(BOX, "DELETE FROM library_access WHERE account_id=(SELECT id FROM accounts WHERE username='child')")
expect("a library that one of them does not have", bare(), 404)
expect("the child signs out", ask("/Sessions/Logout", child, {}, "Tablet")[0], 204)
expect("then the other one decides", bare(), 200)
print(f"{len(songs)} albums with a picture")

# What the account may no longer see is closed at once.
sql(BOX, "UPDATE accounts SET is_admin=false")
sql(BOX, "UPDATE entities SET min_age=16")
sql(BOX, "UPDATE accounts SET max_age=12")
expect("above the age limit", picture(item, tag), 404)
sql(BOX, "UPDATE accounts SET max_age=NULL")
expect("without the limit", picture(item, tag), 200)
sql(BOX, "CREATE TABLE kept AS SELECT * FROM library_access")
sql(BOX, "DELETE FROM library_access")
expect("without the library", picture(item, tag), 404)
sql(BOX, "INSERT INTO library_access SELECT * FROM kept")
expect("with the library", picture(item, tag), 200)
sql(BOX, "UPDATE accounts SET disabled=true")
expect("a disabled account", picture(item, tag), 401)
sql(BOX, "UPDATE accounts SET disabled=false")
sql(BOX, "UPDATE config SET value='false' WHERE key='jellyfin_api'")
expect("with the API off", picture(item, tag) == 200, False)
sql(BOX, "UPDATE config SET value='true' WHERE key='jellyfin_api'")
expect("and on", picture(item, tag), 200)
expect("sign out", ask("/Sessions/Logout", token, {})[0], 204)
expect("after signing out", (picture(item, tag), picture(item, theirs)), (401, 200))
sql(BOX, "UPDATE account_sessions SET revoked_at=now() WHERE app='jellyfin'")
expect("after all sign-ins ended", (picture(item, theirs), bare()), (401, 401))

text = LOG.read_text()
expect("no code in the log", [c for c in (own, theirs.rsplit("-", 1)[1]) if c in text], [])
print(f"{len(shown)} titles with a picture, {len(failed)} failed")
raise SystemExit(bool(failed))

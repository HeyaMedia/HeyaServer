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


def ask(path, token=None, body=None, device="TV", **query):
    link = http.client.HTTPConnection(urllib.parse.urlsplit(URL).netloc, timeout=30)
    own = f', Token="{token}"' if token else ""
    headers = {} if device is None else {"Authorization": f'MediaBrowser Client="Test", Device="{device}"{own}'}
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


def sign_in(device="TV"):
    return json.loads(ask("/Users/AuthenticateByName", None, {"Username": USER, "Pw": PASSWORD}, device)[1])


def titles(token, **query):
    return {i["Name"]: i for i in json.loads(ask("/Items", token, recursive="true", **query)[1])["Items"]}


def picture(shown, tag, kind="Primary", **query):
    """As a plain image element asks for it: nothing but the address."""
    return ask(f"/Items/{shown}/Images/{kind}", device=None, **({"tag": tag} if tag else {}), **query)[0]


def code(session, shown, week=WEEK, purpose=b"heya.jellyfin.picture-key.1"):
    """The code that the server makes, with the key of this throwaway server."""
    own = hmac.digest(KEY, purpose, "sha256")
    key = hmac.digest(own, uuid.UUID(session).bytes + week.to_bytes(8, "big"), "sha256")
    return subprocess.run(["openssl", "enc", "-aes-256-ecb", "-nopad", "-K", key.hex()],
                          input=uuid.UUID(shown).bytes, capture_output=True, check=True).stdout.hex()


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
expect("after all sign-ins ended", picture(item, theirs), 401)

text = LOG.read_text()
expect("no code in the log", [c for c in (own, theirs.rsplit("-", 1)[1]) if c in text], [])
print(f"{len(shown)} titles with a picture, {len(failed)} failed")
raise SystemExit(bool(failed))

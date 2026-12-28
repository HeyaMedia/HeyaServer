#!/usr/bin/env python3
"""Check who a sign-in of an app lets in. Run it through heya_server.py."""

import base64
import concurrent.futures
import http.client
import json
import os
import time
import urllib.error
import urllib.request

from heya_server import sql

URL, USER = os.environ["JELLYFIN_URL"], os.environ["JELLYFIN_USER"]
PASSWORD, BOX = os.environ["JELLYFIN_PASSWORD"], os.environ["HEYA_TEST_DATABASE"]
DEVICE = 'MediaBrowser Client="Infuse", Device="TV%0A{}", DeviceId="1", Version="8"'
NOBODY = "0" * 8 + "-0000-7000-8000-" + "0" * 12
failed = []


def ask(method, path, body=None, **headers):
    data = None if body is None else json.dumps(body).encode()
    headers = {name.replace("_", "-"): value for name, value in headers.items()}
    if data:
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request(URL + path, data, headers, method=method)
    try:
        answer = urllib.request.urlopen(request, timeout=30)
    except urllib.error.HTTPError as error:
        answer = error
    with answer:
        text = answer.read()
        kind = answer.headers.get("Content-Type") or ""
        return answer.status, json.loads(text) if text and "json" in kind else text, answer.headers


def expect(name, found, wanted):
    if found != wanted:
        failed.append(name)
        print(f"FAILED {name}: {found!r}, expected {wanted!r}")


def app(password=PASSWORD, device="Room"):
    return ask("POST", "/users/authenticatebyname", {"Username": USER, "Pw": password},
               Authorization=DEVICE.format(device))


def status(method, path, **headers):
    return ask(method, path, **headers)[0]


code, found, headers = app()
expect("sign in", code, 200)
expect("no store", headers["Cache-Control"], "private, no-store")
expect("no referrer", headers["Referrer-Policy"], "no-referrer")
token, me = found["AccessToken"], found["User"]["Id"]
expect("token form", len(token), 32)
expect("no administrator", found["User"]["Policy"]["IsAdministrator"], False)

for name, value in {"Authorization": f'MediaBrowser Token="{token}"',
                    "X-Emby-Authorization": f'Emby Token="{token}"',
                    "X-Emby-Token": token, "X-MediaBrowser-Token": token}.items():
    expect(name, status("GET", "/Users/Me", **{name: value}), 200)
expect("my account", status("GET", f"/USERS/{me}/", X_Emby_Token=token), 200)
expect("another account", status("GET", f"/Users/{'1' * 32}", X_Emby_Token=token), 403)
expect("bad account", status("GET", "/Users/xyz", X_Emby_Token=token), 400)
expect("unsupported", status("GET", "/LiveTv/Tuners/Discover", X_Emby_Token=token), 501)
expect("the settings of the server", status("GET", "/System/Configuration", X_Emby_Token=token), 403)
expect("unsupported, stranger", status("GET", "/LiveTv/Tuners/Discover"), 401)
expect("token in the address", status("GET", f"/Users/Me?api_key={token}"), 401)
expect("two tokens", status("GET", f"/Users/Me?api_key={'a' * 32}", X_Emby_Token=token), 401)
expect("no account names", ask("GET", "/Users/Public")[1], [])

# A token of an app opens nothing of Heya's own API.
own = ask("POST", "/v1/sessions", {"username": USER, "password": PASSWORD})[1]["token"]
personal = ask("POST", "/v1/account/tokens", {"name": "script"}, Authorization=f"Bearer {own}")[1]["token"]
ROUTES = [("GET", "/v1/sessions/current"), ("GET", "/v1/libraries"), ("GET", "/v1/browse"),
          ("GET", "/v1/events"), ("GET", "/v1/account/tokens"),
          ("GET", f"/v1/files/{NOBODY}/content"), ("POST", f"/v1/files/{NOBODY}/ticket"),
          ("PUT", f"/v1/items/{NOBODY}/progress"), ("POST", "/v1/play"), ("GET", "/v1/admin/users"),
          ("GET", "/stats"), ("DELETE", "/v1/sessions/current")]
for method, path in ROUTES:
    body = {} if method in ("PUT", "POST") else None
    expect(f"app token on {method} {path}",
           ask(method, path, body, Authorization=f"Bearer {token}")[0], 401)
live_socket = {"Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13",
               "Sec-WebSocket-Key": base64.b64encode(os.urandom(16)).decode()}
for value, wanted in ((token, 401), (own, 101)):
    line = http.client.HTTPConnection(URL.removeprefix("http://"), timeout=10)
    line.request("GET", "/v1/events/ws", headers={**live_socket, "Authorization": f"Bearer {value}"})
    expect("live socket", line.getresponse().status, wanted)
    line.close()
for name, value in (("own", own), ("personal", personal)):
    for header in ({"X_Emby_Token": value}, {"Authorization": f'MediaBrowser Token="{value}"'},
                   {"Authorization": f"Bearer {value}"}):
        expect(f"{name} token on an app route", status("GET", "/Users/Me", **header), 401)

# Infuse signs in several times at once. None ends another.
with concurrent.futures.ThreadPoolExecutor(6) as pool:
    many = list(pool.map(lambda _: app(device="Many"), range(6)))
expect("six at once", [code for code, _, _ in many], [200] * 6)
expect("six stay", [status("GET", "/Users/Me", X_Emby_Token=f["AccessToken"]) for _, f, _ in many], [200] * 6)
expect("names", sql(BOX, "SELECT DISTINCT device_name FROM account_sessions WHERE app='jellyfin' ORDER BY 1"),
       "Infuse, TVMany\nInfuse, TVRoom")
expect("90 days", sql(BOX, "SELECT DISTINCT expires_at-created_at FROM account_sessions WHERE app IS NOT NULL"),
       "90 days")

# Only old and unused ones go, and only beyond the newest ten.
sql(BOX, """INSERT INTO account_sessions(account_id,token_hash,device_name,app,created_at,last_seen_at)
    SELECT id,sha256(n::text::bytea),'Infuse, TVMany','jellyfin',now()-interval '20 days',now()-interval '20 days'
    FROM accounts, generate_series(1,12) n""")
app(device="Many")
expect("left behind", sql(BOX, """SELECT count(*) FILTER (WHERE revoked_at IS NULL),count(*)
    FROM account_sessions WHERE device_name='Infuse, TVMany'"""), "10|19")

# What ends sign-ins ends these too.
live = "SELECT count(*) FROM account_sessions WHERE app='jellyfin' AND revoked_at IS NULL"
expect("sign out", status("POST", "/Sessions/Logout", X_Emby_Token=token), 204)
expect("after sign out", status("GET", "/Users/Me", X_Emby_Token=token), 401)
one = app(device="One")[1]["AccessToken"]
found = sql(BOX, "SELECT id FROM account_sessions WHERE device_name='Infuse, TVOne'")
expect("listed", found in [row["id"] for row in ask("GET", "/v1/sessions", Authorization=f"Bearer {own}")[1]], True)
expect("end one device", ask("DELETE", f"/v1/sessions/{found}", Authorization=f"Bearer {own}")[0], 204)
expect("after that", status("GET", "/Users/Me", X_Emby_Token=one), 401)
expect("end the others", ask("DELETE", "/v1/sessions/others", Authorization=f"Bearer {own}")[0], 200)
expect("others ended", sql(BOX, live), "0")
token = app()[1]["AccessToken"]
new = PASSWORD + "2"
expect("new password", ask("PUT", "/v1/account/password", {"current_password": PASSWORD, "password": new},
                           Authorization=f"Bearer {own}")[0], 204)
expect("all ended", sql(BOX, live), "0")
expect("after the new password", status("GET", "/Users/Me", X_Emby_Token=token), 401)
expect("old password", app()[0], 401)

# The setting closes the routes at once.
token = app(new)[1]["AccessToken"]
sql(BOX, "DELETE FROM config WHERE key='jellyfin_api'")
expect("switched off", [status("GET", path, X_Emby_Token=token) for path in ("/Users/Me", "/System/Info/Public")],
       [404, 404])
sql(BOX, "INSERT INTO config(key,value) VALUES ('jellyfin_api','true')")
sql(BOX, "UPDATE accounts SET disabled=true")
expect("disabled account", [status("GET", "/Users/Me", X_Emby_Token=token), app(new)[0]], [401, 401])
sql(BOX, "UPDATE accounts SET disabled=false")

# A name that PostgreSQL cannot even look for is a wrong one.
expect("impossible name", ask("POST", "/Users/AuthenticateByName", {"Username": "a\0b", "Pw": "x"},
                              Authorization=DEVICE.format("x"))[0], 401)

# A flood of guesses gets few real checks. The others wait or find the server busy.
checked = "SELECT count(*) FROM audit_log WHERE action='account.sign_in_failed'"
before = int(sql(BOX, checked))
with concurrent.futures.ThreadPoolExecutor(60) as pool:
    codes = [code for code, _, _ in pool.map(lambda n: app(f"wrong{n}"), range(60))]
expect("flood", set(codes) <= {401, 503}, True)
time.sleep(1)
checks = int(sql(BOX, checked)) - before
print("flood of 60:", codes.count(401), "refused,", codes.count(503), "busy,", checks, "passwords checked")
expect("few real checks", 1 <= checks <= 14, True)
codes = {app(f"wrong{n}")[0] for n in range(12)}
expect("wrong passwords", codes, {401})
expect("right one while waiting", app(new)[0], 401)
log = open(os.environ["HEYA_TEST_LOG"]).read()
expect("limit is logged", "after too many attempts" in log, True)
expect("no failed query", "ERROR" in log, False)
for secret in (token, own, PASSWORD, "wrong1", USER):
    expect("nothing private in the log", secret in log, False)
print("failed:", len(failed))
raise SystemExit(bool(failed))

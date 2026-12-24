#!/usr/bin/env python3
"""Check that the browser client still gets each of its files while the APIs for
apps are on. Run it through heya_server.py, with the client in HEYA_TEST_WEB."""

import os
import pathlib
import urllib.error
import urllib.request

URL, WEB = os.environ["JELLYFIN_URL"], pathlib.Path(os.environ["HEYA_TEST_WEB"])
failed = files = 0


def get(path, accept="*/*"):
    try:
        with urllib.request.urlopen(urllib.request.Request(URL + path, headers={"Accept": accept}), timeout=30) as answer:
            return answer.status, answer.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def expect(what, got, wanted):
    global failed
    if got != wanted:
        failed += 1
        print(f"FAILED {what}")


page = (200, (WEB / "index.html").read_bytes())
for file in sorted(WEB.rglob("*")):
    name = file.relative_to(WEB).as_posix()
    # The server sends these in place of the file that they are a smaller form of.
    if file.is_file() and file.suffix not in (".br", ".gz"):
        files += 1
        expect(name, get("/" + name), (200, file.read_bytes()))
for path in ("/", "/?view=3"):
    expect(path, get(path, "text/html"), page)
expect("Jellyfin apps", get("/System/Info/Public")[0], 200)
expect("music apps", b"subsonic-response" in get("/rest/ping")[1], True)
print(f"{files} files, {failed} failed")
raise SystemExit(bool(failed))

#!/usr/bin/env python3
"""Run a command beside a real Jellyfin server, then remove the server.

    reference.py SAMPLES -- COMMAND...

SAMPLES is a folder made by samples.py. The command finds the server in
JELLYFIN_URL, JELLYFIN_USER and JELLYFIN_PASSWORD. The server listens on this
computer only, takes at most 1 GB of memory and looks nothing up online.
"""

import json
import os
import pathlib
import secrets
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

IMAGE = "jellyfin/jellyfin:12.4"
CLIENT = 'MediaBrowser Client="Heya check", Device="check", DeviceId="check", Version="1"'


class Server:
    def __init__(self, url, token=None):
        self.url, self.token = url.rstrip("/"), token

    def ask(self, method, path, body=None, **query):
        auth = CLIENT + (f', Token="{self.token}"' if self.token else "")
        url = self.url + path + ("?" + urllib.parse.urlencode(query, doseq=True) if query else "")
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(url, data, {
            "Authorization": auth, "Content-Type": "application/json"}, method=method)
        with urllib.request.urlopen(request, timeout=30) as answer:
            text = answer.read()
            return json.loads(text) if text else None

    def sign_in(self, user, password):
        found = self.ask("POST", "/Users/AuthenticateByName", {"Username": user, "Pw": password})
        self.token = found["AccessToken"]
        return found["User"]


def wait(what, seconds, check):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        try:
            if check():
                return
        except (OSError, urllib.error.URLError, ValueError):
            pass
        time.sleep(0.5)
    raise SystemExit(f"Jellyfin: {what} took longer than {seconds} s")


def docker(*args):
    return subprocess.run(["docker", *args], check=True, capture_output=True, text=True).stdout


def prepare(server, user, password):
    wait("the start", 90, lambda: server.ask("GET", "/Startup/Configuration"))
    server.ask("POST", "/Startup/Configuration", {
        "UICulture": "en-US", "MetadataCountryCode": "US", "PreferredMetadataLanguage": "en"})
    server.ask("GET", "/Startup/User")
    server.ask("POST", "/Startup/User", {"Name": user, "Password": password})
    server.ask("POST", "/Startup/Complete")
    server.sign_in(user, password)
    # The clips last two minutes. Jellyfin remembers no place in anything that short.
    config = server.ask("GET", "/System/Configuration")
    server.ask("POST", "/System/Configuration", {**config, "MinResumeDurationSeconds": 0})
    for name, kind, types in (("Films", "movies", ["Movie"]),
                              ("Shows", "tvshows", ["Series", "Season", "Episode"]),
                              ("Music", "music", ["MusicArtist", "MusicAlbum", "Audio"])):
        off = [{"Type": t, "MetadataFetchers": [], "MetadataFetcherOrder": [],
                "ImageFetchers": [], "ImageFetcherOrder": []} for t in types]
        server.ask("POST", "/Library/VirtualFolders",
                   {"LibraryOptions": {"TypeOptions": off, "EnableRealtimeMonitor": False}},
                   name=name, collectionType=kind, paths=f"/media/{name.lower()}",
                   refreshLibrary="false")
    server.ask("POST", "/Library/Refresh")

    def scanned():
        found = server.ask("GET", "/Items/Counts")
        tasks = server.ask("GET", "/ScheduledTasks", isHidden="false")
        idle = all(t["State"] == "Idle" for t in tasks if t["Key"] == "RefreshLibrary")
        return idle and (found["MovieCount"], found["EpisodeCount"], found["SongCount"]) == (3, 5, 4)

    wait("the scan", 120, scanned)


def main():
    if "--" not in sys.argv or sys.argv.index("--") != 2 or len(sys.argv) < 4:
        raise SystemExit(__doc__)
    samples = pathlib.Path(sys.argv[1]).resolve(strict=True)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    user, password = "tester", secrets.token_urlsafe(18)
    box = docker("run", "-d", "--rm", "--memory", "1g", "--memory-swap", "1g",
                 "--label", "heya.compat=reference", "-p", "127.0.0.1::8096",
                 "--tmpfs", "/cache", "-v", f"{samples}:/media:ro", IMAGE).strip()
    try:
        port = docker("port", box, "8096/tcp").split(":")[-1].strip()
        url = f"http://127.0.0.1:{port}"
        prepare(Server(url), user, password)
        env = {**os.environ, "JELLYFIN_URL": url, "JELLYFIN_USER": user,
               "JELLYFIN_PASSWORD": password}
        return subprocess.run(sys.argv[3:], env=env).returncode
    except urllib.error.HTTPError as e:
        raise SystemExit(f"Jellyfin answered {e.code} to {e.url.partition('?')[0]}")
    finally:
        # The container has its data in a volume of its own, which goes with it.
        subprocess.run(["docker", "rm", "-f", "-v", box], capture_output=True)


if __name__ == "__main__":
    sys.exit(main())

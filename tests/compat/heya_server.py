#!/usr/bin/env python3
"""Run a command beside a separate Heya server, then remove the server.

    heya_server.py PROGRAM SAMPLES -- COMMAND...

PROGRAM is a built `heya`. The server runs from a copy of it, with an empty
database, a port and a data folder of its own. The command finds it in
JELLYFIN_URL, JELLYFIN_USER and JELLYFIN_PASSWORD, and the database container
in HEYA_TEST_DATABASE. HEYA_TEST_WEB can name a built web client. Nothing of another Heya server is used or changed.
"""

import os
import pathlib
import re
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from reference import docker

LIBRARIES = (("Films", "movies"), ("Shows", "tv"), ("Music", "music"))


def sql(box, text):
    return docker("exec", box, "psql", "-U", "heya", "-d", "heya", "-XAtc", text).strip()


def main():
    if "--" not in sys.argv or sys.argv.index("--") != 3 or len(sys.argv) < 5:
        raise SystemExit(__doc__)
    program, samples = (pathlib.Path(p).resolve(strict=True) for p in sys.argv[1:3])
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    user = "tester"
    password = os.environ.get("HEYA_TEST_PASSWORD") or secrets.token_urlsafe(18)
    box = docker("run", "-d", "--rm", "--memory", "512m", "--label", "heya.compat=heya",
                 "-e", "POSTGRES_USER=heya", "-e", "POSTGRES_PASSWORD=heya", "-p", "127.0.0.1::5432",
                 "--tmpfs", "/var/lib/postgresql", "pgvector/pgvector:0.8.7-pg19-trixie").strip()
    server = None
    with tempfile.TemporaryDirectory(prefix="heya-compat-") as folder:
        folder = pathlib.Path(folder)
        try:
            heya = shutil.copy2(program, folder / "heya")
            port = docker("port", box, "5432/tcp").split(":")[-1].strip()
            env = {k: v for k, v in os.environ.items() if not k.startswith("HEYA_")}
            env |= {"HEYA_DATABASE_URL": f"postgres://heya:heya@127.0.0.1:{port}/heya",
                    "HEYA_DATA_DIR": str(folder / "data"), "HEYA_LIBRARY_ROOTS": str(samples)}
            if web := os.environ.get("HEYA_TEST_WEB"):
                env["HEYA_WEB_DIR"] = web

            def run(*args, text=None):
                done = subprocess.run([heya, *args], env=env, input=text, text=True,
                                      capture_output=True, timeout=90)
                if done.returncode:
                    raise SystemExit(f"heya {' '.join(args[:2])}: {done.stderr[-2000:]}")

            for _ in range(60):
                ready = subprocess.run(["docker", "exec", box, "pg_isready", "-h", "127.0.0.1"],
                                       capture_output=True)
                if ready.returncode == 0:
                    break
                time.sleep(0.5)
            run("migrate")
            run("user", "add", user, "--password-stdin", text=password + "\n")
            for name, kind in LIBRARIES:
                run("library", "add", name, kind, str(samples / name.lower()))
                run("library", "configure", name, "--enrich", "false")
                run("user", "grant", user, name)
                run("library", "scan", name)
            sql(box, "INSERT INTO config(key,value) VALUES ('jellyfin_api','true'),('subsonic_api','true')")
            log = open(folder / "log", "w+")
            server = subprocess.Popen([heya, "serve", "--listen", "127.0.0.1:0"], env=env,
                                      stdout=log, stderr=subprocess.STDOUT)
            address = None
            for _ in range(120):
                text = (folder / "log").read_text()
                address = re.search(r"127\.0\.0\.1:([1-9]\d+)", re.sub(r"\x1b\[[0-9;]*m", "", text))
                if address or server.poll() is not None:
                    break
                time.sleep(0.25)
            if not address:
                raise SystemExit("Heya did not start:\n" + (folder / "log").read_text()[-2000:])
            result = subprocess.run(sys.argv[4:], env={"HEYA_TEST_DATA": str(folder / "data"),
                **os.environ, "JELLYFIN_URL": f"http://{address[0]}", "JELLYFIN_USER": user,
                "JELLYFIN_PASSWORD": password, "HEYA_TEST_DATABASE": box,
                "HEYA_TEST_LOG": str(folder / "log")}).returncode
            return result
        finally:
            if server:
                server.terminate()
                server.wait(15)
            subprocess.run(["docker", "rm", "-f", "-v", box], capture_output=True)


if __name__ == "__main__":
    sys.exit(main())

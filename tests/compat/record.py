#!/usr/bin/env python3
"""Let someone try a client on a separate Heya server, and record what it asks.

    record.py PROGRAM SAMPLES OUT [MINUTES]

It prints what to type into the client. Control-C ends it, and so do 60 minutes,
or as many as you name. The server and its database are removed afterwards.
"""

import os
import pathlib
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import threading
import urllib.parse

PORT = 8097
# Easy to read on a television: no letter that looks like a digit.
LETTERS = "abcdefghjkmnpqrstuvwxyz"


def own_address():
    """The address of this computer in the home network. Nothing is sent."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
        probe.connect(("192.0.2.1", 9))
        return probe.getsockname()[0]


def record(out, minutes):
    from proxy import Proxy

    url = urllib.parse.urlsplit(os.environ["JELLYFIN_URL"])
    with open(out, "x", encoding="utf-8") as file:
        proxy = Proxy(("0.0.0.0", PORT), (url.hostname, url.port), file)
        print(f"\n  Address   {own_address()}\n  Port      {PORT}\n  User      {os.environ['JELLYFIN_USER']}"
              f"\n  Password  {os.environ['JELLYFIN_PASSWORD']}\n\nRecording to {out}."
              f"\nPress Control-C when you are done. It ends by itself after {minutes} minutes.", flush=True)
        if caffeinate := shutil.which("caffeinate"):
            # A Mac that sleeps would end the film. This ends with the recording.
            subprocess.Popen([caffeinate, "-i", "-w", str(os.getpid())])
        clock = threading.Timer(minutes * 60, proxy.shutdown)
        clock.daemon = True
        clock.start()
        try:
            proxy.serve_forever()
        except KeyboardInterrupt:
            pass
    asked = sum(1 for _ in open(out, encoding="utf-8"))
    print(f"\nDone. {asked} requests recorded. Removing the server.", flush=True)


def main():
    if len(sys.argv) not in (4, 5):
        raise SystemExit(__doc__)
    program, samples, out = sys.argv[1:4]
    minutes = int(sys.argv[4]) if len(sys.argv) == 5 else 60
    if os.environ.get("HEYA_TEST_DATABASE"):
        return record(out, minutes)
    if pathlib.Path(out).exists():
        raise SystemExit(f"{out} exists. Name another file.")
    import heya_server

    os.environ["HEYA_TEST_PASSWORD"] = "".join(secrets.choice(LETTERS) for _ in range(10))
    # Control-C ends the recording, and the server is removed after that.
    signal.signal(signal.SIGINT, lambda *_: None)
    sys.argv = ["heya_server.py", program, samples, "--", sys.executable, __file__,
                program, samples, os.path.abspath(out), str(minutes)]
    print("Starting a separate Heya server. This takes about half a minute.", flush=True)
    return heya_server.main()


if __name__ == "__main__":
    sys.exit(main())

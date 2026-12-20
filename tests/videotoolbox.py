"""Use real VideoToolbox decode and encode, then simulate losing the device mid-stream."""
from pathlib import Path
import os
import secrets
import shutil
import subprocess as sp
import tempfile
from urllib.parse import urljoin

from client import API
from library import call, DATA
from acceptance import Service, postgres
from playback import inspect


def verify(server, tmp):
    movies = tmp / "Movies"
    movies.mkdir()
    shutil.copyfile(DATA/"media/video/res/test-480p.mp4", movies/"Test (2024).mp4")
    call(server, "add", "movies", "movies", movies)
    call(server, "scan", "movies")
    fid = call(server, "files", "movies")[0]["id"]
    secret = secrets.token_urlsafe(24)
    sp.run([server.binary, "user", "add", "owner", "--admin", "--password-stdin"],
           input=secret+"\n", text=True, env=server.env, check=True)
    server.cli("user", "grant", "owner", "movies")

    # Slow software during calibration only. All successful segments come
    # from the real encoder. Fail the device after the first segment.
    binary = tmp / "ffmpeg"
    binary.write_text("""#!/bin/sh
case " $* " in
    *" -hwaccel videotoolbox "*|*" h264_videotoolbox "*)
        if test -f "$FAILED"; then echo hit >> "$FAILED"; exit 1; fi ;;
esac
case " $* " in
    *" -f null "*)
        case " $* " in
            *" -hwaccel videotoolbox "*" h264_videotoolbox "*) ;;
            *) sleep 1 ;;
        esac ;;
esac
exec "$FFMPEG" "$@"
""")
    binary.chmod(0o700)
    failed = tmp / "failed"
    server.env.update(FFMPEG=shutil.which("ffmpeg"), FAILED=str(failed), PATH=str(tmp)+os.pathsep+os.environ["PATH"])
    with server.run("serve") as url:
        api = API(url)
        api.login(dict(username="owner", password=secret))
        session = api.fetch("/v1/files/"+fid+"/playback", "POST", {"max_height": 240}, 201)
        playlist = api.fetch(session["url"])[0].decode()
        parts = [urljoin(session["url"], line) for line in playlist.splitlines() if line.startswith("segments/")]
        for n in range(3):
            if n == 1:
                failed.touch()
            data = api.fetch(parts[n])[0]
            assert any(s.get("height")==240 for s in inspect(data))
            sp.run(["ffmpeg","-v","error","-xerror","-i","pipe:0","-f","null","-"], input=data, check=True)
            active = api.fetch("/v1/admin/playback")[0]
            expected = "videotoolbox" if n == 0 else "cpu"
            assert active["decoder"] == active["encoder"] == expected, active
            if n == 1:
                failures = failed.read_text()
                assert failures and api.fetch("/v1/admin/hardware")["cooling_down"] > 0
            elif n == 2:
                assert failures == failed.read_text()
            print("Segment", n, "decoded successfully using", expected)
        api.fetch("/v1/admin/playback/"+session["id"], "DELETE", code=204)


if __name__ == "__main__":
    with postgres() as (base,_), tempfile.TemporaryDirectory() as folder:
        server = Service("heya", base+"/postgres")
        server.cli("migrate")
        verify(server, Path(folder))

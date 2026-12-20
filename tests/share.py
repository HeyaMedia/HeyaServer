"""Exercise a disposable library over OrbStack's local NFS mount on macOS."""
import json
from pathlib import Path
import subprocess as sp
import sys
import time
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "metadata/tests"))
from acceptance import Service, eventually, postgres

VOLUMES = Path.home() / "OrbStack/docker/volumes"
COUNT = 5000


def share(volume, script):
    sp.run(["docker", "run", "--rm", "--network", "none", "-v", volume + ":/sample",
            "--entrypoint", "sh", "postgres:18-alpine", "-ec", "cd /sample\n" + script], check=True)


def check(volume, server, sql):
    share(volume, f'''mkdir Films
        i=0
        while [ "$i" -lt {COUNT} ]; do
            echo fixture > "Films/Example $i (2020).mkv"
            i=$((i+1))
        done''')
    folder = VOLUMES / volume / "Films"
    eventually(folder.is_dir)
    print("Share", sp.check_output(["df", "-P", folder], text=True).splitlines()[-1].split()[0])
    server.cli("library", "add", "share", "movies", folder)

    def scan():
        start = time.monotonic()
        result = json.loads(server.cli("library", "scan", "share", timeout=600))
        print(f'{time.monotonic()-start:.2f}s', result)
        return result

    assert scan()["added"] == COUNT
    again = scan()
    assert again["unchanged"] == COUNT and again["probes"] == 0
    share(volume, "mv Films Offline")
    eventually(lambda: not folder.exists())
    server.cli("library", "scan", "share", success=False)
    assert sql("SELECT count(*) FROM media_item WHERE available") == str(COUNT)
    share(volume, "mv 'Offline/Example 1 (2020).mkv' 'Offline/Renamed (2020).mkv'; mv Offline Films")
    eventually(folder.is_dir)
    restored = scan()
    assert restored["moved"] == 1 and restored["unchanged"] == COUNT - 1
    assert sql("SELECT count(*) FROM media_item WHERE available") == str(COUNT)


if __name__ == "__main__":
    if not VOLUMES.is_dir():
        raise SystemExit("This optional test needs the OrbStack NFS volume directory.")
    volume = "heya-scan-test-" + uuid4().hex
    sp.run(["docker", "volume", "create", volume], check=True, stdout=sp.DEVNULL)
    try:
        with postgres(storage="512m") as (base, execute):
            service = Service("heya", base + "/postgres")
            service.cli("migrate")
            check(volume, service, execute)
    finally:
        sp.run(["docker", "volume", "rm", volume], check=True, stdout=sp.DEVNULL)

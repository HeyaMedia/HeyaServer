"""Exercise SMB rejection and bounded inventory without mounting a share."""
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
from pathlib import Path
import secrets
import shutil
import subprocess
import tempfile

from client import API, account
from library import DATA, call
from acceptance import Service, eventually, postgres

SHARE = "smb://media.invalid/Shared%20Media"
URL = f"{SHARE}/TV/Foreign Series"


def reject(server, *args, error):
    result = subprocess.run(
        [server.binary, "library", *args], env=server.env, text=True,
        capture_output=True, timeout=15,
    )
    assert result.returncode != 0 and error in result.stderr, result.stderr
    assert not result.stdout
    return result.stderr


def test(server, sql, mount):
    root = mount / "TV" / "Foreign Series"
    root.mkdir(parents=True)
    sample = DATA / "media/video/res/test-480p.mp4"
    for path in ("First (2024).mp4", "Second (2025).mp4"):
        shutil.copyfile(sample, root / path)

    reject(server, "smb-check", URL, error="configured read-only SMB mount")
    reject(server, "add", "foreign", "movies", URL, error="configured read-only SMB mount")
    reject(server, "add", "foreign", "movies", URL, "--link-root", str(root), error="do not allow --link-root")
    reject(server, "smb-check", "smb://other.invalid/Shared%20Media", error="outside HEYA_SMB_SHARE")
    for address in (
        "smb://user:fixture-secret@media.invalid/Shared%20Media",
        f"{SHARE}/TV/%2e%2e",
        f"{SHARE}/TV%2fForeign%20Series",
    ):
        output = reject(server, "smb-check", address, error="without credentials")
        assert address not in output and "fixture-secret" not in output
    assert not call(server, "list")

    bootstrap_root = mount / "Bootstrap"
    bootstrap_root.mkdir()
    bootstrap_id = call(server, "add", "bootstrap", "music", bootstrap_root)
    reject(server, "scan", "bootstrap", "--batch-size", "2", error="requires an SMB library")
    reject(server, "scan", "bootstrap", "--batch-size", "2", "--probe-limit", "0",
           error="requires an SMB library")
    sql(f"UPDATE library SET smb_url = '{SHARE}/Bootstrap' WHERE id = '{bootstrap_id}'")
    sql(f"INSERT INTO library_bootstrap(library_id,root_stamp,next_entry) VALUES('{bootstrap_id}','fixture',2)")
    sql(f"INSERT INTO library_bootstrap_chunk VALUES('{bootstrap_id}',0,0,'[]','{{}}')")
    for _ in range(2):
        reject(server, "scan", "bootstrap", "--batch-size", "2", error="configured read-only SMB mount")
        assert sql(f"SELECT next_entry FROM library_bootstrap WHERE library_id = '{bootstrap_id}'") == "2"
        assert sql(f"SELECT count(*) FROM library_bootstrap_chunk WHERE library_id = '{bootstrap_id}'") == "1"
        assert not call(server, "files", "bootstrap")
    # Keep the later test focused on the one library that had a successful scan.
    sql(f"DELETE FROM library WHERE id = '{bootstrap_id}'")
    assert sql("SELECT count(*) FROM library_bootstrap_chunk") == "0"

    call(server, "add", "foreign", "movies", root)
    report = call(server, "scan", "foreign", "--probe-limit", "0")
    assert (report["files"], report["probes"], report["pending_probes"]) == (2, 0, 2), report
    files = call(server, "files", "foreign")
    assert all(f["probe"] == {"pending": True} for f in files)
    assert len(call(server, "items", "foreign")) == 2
    reject(server, "scan", "foreign", "--batch-size", "2", error="before the first successful scan")
    first_id = files[0]["id"]
    credentials = account(server, "reader", "foreign")
    with server.run("serve") as address:
        api = API(address)
        api.login(credentials)
        content = f"/v1/files/{first_id}/content"
        start, _ = api.fetch(content, code=206, Range="bytes=0-31")
        assert start == sample.read_bytes()[:32]

        report = call(server, "scan", "foreign", "--probe-limit", "1")
        assert (report["probes"], report["pending_probes"], report["updated"]) == (1, 1, 1), report
        report = call(server, "scan", "foreign", "--probe-limit", "1")
        assert (report["probes"], report["pending_probes"], report["updated"]) == (1, 0, 1), report
        report = call(server, "scan", "foreign", "--probe-limit", "1")
        assert (report["probes"], report["pending_probes"], report["unchanged"]) == (0, 0, 2), report
        assert [f["id"] for f in call(server, "files", "foreign")] == [f["id"] for f in files]

        # Model a previously scanned share whose mount disappeared. The exact
        # same files are still visible under the configured directory.
        sql(f"UPDATE library SET smb_url = '{SHARE}/TV/Foreign%20Series'")
        mapping = sha256(f"{SHARE}\0{mount}".encode()).hexdigest()
        sql(f"UPDATE library_file SET stamp = 'smb1:{mapping}:' || stamp")
        before = call(server, "files", "foreign")
        reject(server, "scan", "foreign", "--allow-empty", error="configured read-only SMB mount")
        assert sql("SELECT error_code FROM scan_run ORDER BY id DESC LIMIT 1") == "root_offline"
        assert call(server, "files", "foreign") == before
        assert api.fetch(content, code=409)["code"] == "rescan_required"
        sql("UPDATE library_file SET probe = '{\"pending\":true}'")
        before = call(server, "files", "foreign")
        reject(server, "probe", "foreign", "--limit", "1", error="configured read-only SMB mount")
        assert call(server, "files", "foreign") == before
    print("SMB URL rejection, fail-closed scans and streaming, and bounded probe passes passed")


def deferred_probes(server, sql, root):
    album = root / "Sample Artist" / "Example Album"
    album.mkdir(parents=True)
    sample = DATA / "media/audio/sine.mp3"
    stale = album / "00 - Replaced.mp3"
    original = album / "01 - Sample.mp3"
    for path in (stale, original, album / "03 - Different.mp3"):
        shutil.copyfile(sample, path)
    (album / "02 - Alias.mp3").hardlink_to(original)
    library_id = call(server, "add", "pending-music", "music", root)
    report = call(server, "scan", "pending-music", "--probe-limit", "0")
    assert report["pending_probes"] == report["identified"] == 4, report

    def catalog():
        return sql(f"""SELECT i.id,i.xmin,f.file_id,e.xmin FROM media_item i
            JOIN media_source f ON f.item_id=i.id JOIN library_entry e USING(file_id)
            WHERE i.library_id='{library_id}' ORDER BY i.id""")

    before = catalog()
    stale.write_bytes(b"changed")
    first = call(server, "probe", "pending-music", "--limit", "2")
    assert first["selected"] == 2 and first["inspected"] == first["rescan_required"] == 1, first
    assert first["more_pending"]
    second = call(server, "probe", "pending-music", "--limit", "1")
    assert second["inspected"] == 0 and second["reused"] == 1 and second["more_pending"], second
    assert sql(f"SELECT count(*) FROM sonic_source WHERE library_id='{library_id}'") == "2"
    assert catalog() == before

    password = secrets.token_urlsafe(24)
    subprocess.run(
        [server.binary, "user", "add", "probe-admin", "--admin", "--password-stdin"],
        input=password + "\n", text=True, env=server.env, check=True, capture_output=True,
    )
    with server.run("serve") as address:
        api = API(address)
        endpoint = f"/v1/admin/libraries/{library_id}/probes"
        api.fetch(endpoint, "POST", {}, 401)
        api.login(dict(username="probe-admin", password=password))
        api.fetch(endpoint, "POST", {"limit": 0}, 400)
        queued = api.fetch(endpoint, "POST", {"limit": 1}, 202)
        assert queued == call(server, "probe", "pending-music", "--limit", "8", "--queue")
    with server.run("worker"):
        job = queued["job_id"]
        eventually(lambda: sql(f"SELECT state FROM river_job WHERE id={job}") == "completed")
        output = json.loads(sql(f"SELECT metadata->'output' FROM river_job WHERE id={job}"))
        assert output["selected"] == output["inspected"] == 1 and not output["more_pending"], output
    assert sql(f"SELECT count(*) FROM sonic_source WHERE library_id='{library_id}'") == "3"
    assert catalog() == before
    empty = call(server, "probe", "pending-music", "--limit", "1")
    assert empty["selected"] == 0 and not empty["more_pending"], empty
    report = call(server, "scan", "pending-music", "--probe-limit", "0")
    assert report["pending_probes"] == 1 and report["probes"] == 0, report
    assert not call(server, "files", "pending-music")[0]["probe"].get("rescan_required")
    print("Deferred CLI and River batches, stamp reuse, Sonic eligibility and stable catalog bindings passed")


def playback_probe_lock(server, sql, root):
    root.mkdir()
    shutil.copyfile(DATA / "media/video/res/test-480p.mp4", root / "Lock Test (2024).mp4")
    call(server, "add", "probe-lock", "movies", root)
    call(server, "scan", "probe-lock", "--probe-limit", "0")
    file_id = call(server, "files", "probe-lock")[0]["id"]
    credentials = account(server, "probe-reader", "probe-lock")
    entered, release = root / "entered", root / "release"
    wrapper = root / "ffprobe"
    executable = shutil.which("ffprobe")
    assert executable
    wrapper.write_text(
        "#!/usr/bin/env python3\n"
        "import os, sys, time\n"
        "from pathlib import Path\n"
        f"Path({str(entered)!r}).touch()\n"
        f"release = Path({str(release)!r})\n"
        "for _ in range(600):\n"
        "    if release.exists():\n"
        f"        os.execv({executable!r}, [{executable!r}, *sys.argv[1:]])\n"
        "    time.sleep(0.01)\n"
        "sys.exit(1)\n"
    )
    wrapper.chmod(0o700)
    path = server.env["PATH"]
    server.env["PATH"] = f"{root}:{path}"
    with server.run("serve") as address, ThreadPoolExecutor(max_workers=2) as executor:
        server.env["PATH"] = path
        api = API(address)
        api.login(credentials)
        request = executor.submit(api.fetch, f"/v1/files/{file_id}/plan", "POST", {"preset": "native"})
        try:
            eventually(entered.exists)
            report = call(server, "probe", "probe-lock", "--limit", "1")
            assert report["busy"] == 1 and report["inspected"] == 0 and report["more_pending"], report
            # Inventory owns the library first. A player finishing FFprobe
            # must leave the file row free until inventory can update it.
            inventory = executor.submit(sql, f"""BEGIN;
                SELECT id FROM library WHERE name='probe-lock' FOR UPDATE;
                SELECT pg_sleep(3);
                SELECT id FROM library_file WHERE id='{file_id}' FOR UPDATE NOWAIT;
                COMMIT""")
            eventually(lambda: sql("""SELECT EXISTS (SELECT FROM pg_stat_activity
                WHERE wait_event='PgSleep' AND query LIKE '%probe-lock%')""") == "t")
        finally:
            release.touch()
        eventually(lambda: sql("""SELECT EXISTS (SELECT FROM pg_stat_activity
            WHERE wait_event_type='Lock' AND query LIKE '%FOR UPDATE OF l%')""") == "t")
        inventory.result()
        assert request.result()["action"] == "direct"
    assert call(server, "probe", "probe-lock", "--limit", "1")["selected"] == 0
    print("Deferred and on-demand playback probes coordinate through the file lock")


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as tmp:
        mount = Path(tmp).resolve() / "SMB Mount"
        server = Service("heya", f"{base}/postgres", HEYA_SMB_SHARE=SHARE, HEYA_SMB_MOUNT=str(mount))
        server.cli("migrate")
        test(server, sql, mount)
        deferred_probes(server, sql, mount / "Deferred music")
        playback_probe_lock(server, sql, mount / "Playback lock")

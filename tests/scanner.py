"""Exercise inventory and River processing with local media and disposable PostgreSQL."""
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import tempfile

from client import API, account
from library import DATA, call
from acceptance import Service, eventually, postgres

MEDIA = DATA / "media/video/res/test-480p.mp4"


def processed(sql, library):
    return sql(f"""SELECT indexed AND NOT scan_catalog_dirty
        AND NOT EXISTS(SELECT FROM library_file_work WHERE library_id=l.id AND due IS NOT NULL)
        AND NOT EXISTS(SELECT FROM river_job WHERE kind='library_process' AND args->>'id'=l.id::text
            AND state IN ('available','scheduled','running','retryable','pending'))
        FROM library l WHERE id='{library}'""") == "t"


def completed(sql, job):
    return sql(f"SELECT state FROM river_job WHERE id={job}") == "completed"


def tools(server, directory):
    directory.mkdir()
    for executable in ("ffprobe", "ffmpeg"):
        real = shutil.which(executable)
        assert real
        wrapper = directory / executable
        wrapper.write_text(
            "#!/bin/sh\n"
            f'printf "%s\\n" "{executable}" >>"$SCAN_TEST_TOOLS/reads"\n'
            'for target; do :; done\n'
            'case "$target" in *"A Change (2020).mp4")\n'
            '  touch "$SCAN_TEST_TOOLS/started"\n'
            '  while [ ! -e "$SCAN_TEST_TOOLS/continue" ]; do sleep 0.05; done;;\n'
            'esac\n'
            f'exec "{real}" "$@"\n'
        )
        wrapper.chmod(0o755)
    server.env.update(SCAN_TEST_TOOLS=str(directory), PATH=str(directory) + os.pathsep + os.environ["PATH"])
    return directory


def reads(directory):
    path = directory / "reads"
    return path.read_text().splitlines() if path.exists() else []


def async_scan(server, sql, scratch, commands):
    root = scratch / "Screen"
    root.mkdir()
    movie = root / "Batman Returns (1992)"
    movie.mkdir()
    shutil.copyfile(MEDIA, root / "A Change (2020).mp4")
    shutil.copyfile(MEDIA, movie / "Batman Returns (1992).mp4")
    (root / "Bad Video (2024).mp4").write_bytes(b"invalid media fixture\n" * 10)
    companion_names = [
        "Batman Returns (1992).en.forced.srt",
        "Batman Returns (1992).da.idx",
        "Batman Returns (1992).da.sub",
        "Batman Returns (1992).bif",
        "Batman Returns (1992).trickplay/320/0.jpg",
        "poster.jpg",
        "backdrop-1.jpg",
    ]
    for name in companion_names:
        target = movie / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(b"sidecar fixture")
    (movie / "movie.nfo").write_text(
        "<movie><title>The Boondock Saints</title><year>1999</year>"
        "<tmdbid>8374</tmdbid></movie>"
    )
    change = root / "A Change (2020).nfo"
    original_title = "<originaltitle>A Change</originaltitle><year>2020</year>"
    change.write_text("<movie><title>Before the edit</title>" + original_title + "</movie>")
    library = call(server, "add", "screen", "movies", root)
    server.cli("library", "configure", "screen", "--enrich", "true", "--upstream", "true")
    credentials = account(server, "scanner-viewer", "screen")
    secret = secrets.token_urlsafe(24)
    subprocess.run(
        [server.binary, "user", "add", "scanner-admin", "--admin", "--password-stdin"],
        input=secret + "\n", text=True, env=server.env, check=True, capture_output=True,
    )
    sql("INSERT INTO river_queue(name,paused_at) VALUES('library_processing',now())")
    endpoint = f"/v1/admin/libraries/{library}/scans"
    with server.run("serve") as url:
        admin = API(url)
        admin.login(dict(username="scanner-admin", password=secret))
        queued = admin.fetch(endpoint, "POST", {}, 202)
        assert queued == call(server, "scan", "screen", "--queue")
        with server.run("worker"):
            eventually(lambda: completed(sql, queued["job_id"]))
            scanned = admin.fetch(f"/v1/admin/scans?job_id={queued['job_id']}")[0]
            assert scanned["stage"] == "completed" and scanned["report"]["processing_pending"] == 5
            assert scanned["report"]["probes"] == 0 and not reads(commands)
            assert sql("SELECT count(*) FROM library_file WHERE sidecar IS NOT NULL") == "0"
            assert not call(server, "items", "screen")
            assert sql("SELECT count(*) FROM river_job WHERE kind='library_process'") == "1"
        sql("UPDATE river_queue SET paused_at=NULL WHERE name='library_processing'")
        with server.run("worker"):
            try:
                eventually(lambda: (commands / "started").exists())
                change.write_text("<movie><title>After the edit</title>" + original_title + "</movie>")
                new_job = admin.fetch(endpoint, "POST", {}, 202)["job_id"]
                eventually(lambda: completed(sql, new_job))
                state = admin.fetch("/v1/admin/libraries")[0]
                assert state["last_stage"] == "completed" and state["processing_pending"] >= 1
                assert sql("SELECT count(*) FROM river_job WHERE kind='library_process'") == "1"
                assert not call(server, "items", "screen")
            finally:
                (commands / "continue").touch()
            eventually(lambda: processed(sql, library))
            rows = {row["title"]: row for row in call(server, "items", "screen")}
            assert set(rows) == {"After the edit", "Bad Video", "Batman Returns"}
            assert rows["Batman Returns"]["ids"] == {}
            assert sql("SELECT count(*) FROM metadata_item WHERE original::text ~ 'Boondock|8374|Before the edit'") == "0"
            assert sql("SELECT count(*) FROM metadata_item WHERE original::text LIKE '%Batman Returns%'") == "1"
            by_name = {Path(f["path"]).name: f for f in call(server, "files", "screen")}
            film = by_name["Batman Returns (1992).mp4"]
            assert film["issue"] == "sidecar_conflict" and film["probe"]["streams"]
            assert by_name["Bad Video (2024).mp4"]["probe"]["error"] == "invalid_media"
            paths = {f["path"].split("/", 1)[1]: f for f in film["companions"]}
            assert set(paths) == set(companion_names) | {"movie.nfo"}, paths
            assert paths["Batman Returns (1992).en.forced.srt"]["forced"]
            assert paths["Batman Returns (1992).en.forced.srt"]["language"] == "en"
            assert paths["Batman Returns (1992).da.idx"]["language"] == "da"
            viewer = API(url)
            viewer.login(credentials)
            found = viewer.fetch("/v1/browse?view=search&q=Batman")
            assert rows["Batman Returns"]["id"] in {item["id"] for item in found["items"]}
            data, _ = viewer.fetch(f"/v1/files/{film['id']}/content", code=206, Range="bytes=0-31")
            assert data == MEDIA.read_bytes()[:32]
            before = reads(commands)
            process_count = sql("SELECT count(*) FROM river_job WHERE kind='library_process'")
            job = call(server, "scan", "screen", "--queue")["job_id"]
            eventually(lambda: completed(sql, job))
            assert reads(commands) == before
            assert sql("SELECT count(*) FROM river_job WHERE kind='library_process'") == process_count

    change.write_text("<movie>")
    report = call(server, "scan", "screen")
    assert report["invalid_sidecars"] == 1 and report["probes"] == 0 and reads(commands) == before
    assert "A Change" in {i["title"] for i in call(server, "items", "screen")}
    change.unlink()
    (movie / companion_names[0]).unlink()
    assert call(server, "scan", "screen")["missing"] == 2
    assert len(next(f for f in call(server, "files", "screen") if f["id"] == film["id"])["companions"]) == len(paths) - 1
    assert reads(commands) == before
    extras = root / "Extras"
    extras.mkdir()
    (root / "A Change (2020).mp4").rename(extras / "A Change (2020).mp4")
    assert call(server, "scan", "screen")["moved"] == 1
    assert {row["title"] for row in call(server, "items", "screen")} == {"Batman Returns", "Bad Video"}
    print("Blocked inspector, generation race, catalog and browse delivery, NFO conflict, sidecar edits and no-change scan passed")


def recovery_and_limits(server, sql, scratch, commands):
    root = scratch / "Limits"
    root.mkdir()
    for name in ("First (2020).mp4", "Second (2021).mp4", "Third (2022).mp4"):
        shutil.copyfile(MEDIA, root / name)
    id = call(server, "add", "limits", "movies", root)
    sql("UPDATE river_queue SET paused_at=now() WHERE name='library_processing'")
    with server.run("worker"):
        job = call(server, "scan", "limits", "--queue")["job_id"]
        eventually(lambda: completed(sql, job))
    before = len(reads(commands))
    zero = call(server, "scan", "limits", "--probe-limit", "0")
    assert zero["identified"] == zero["pending_probes"] == 3 and zero["probes"] == 0, zero
    assert len(reads(commands)) == before
    one = call(server, "scan", "limits", "--probe-limit", "1")
    assert one["probes"] == 1 and one["pending_probes"] == 2, one
    assert len(reads(commands)) == before + 1
    assert sql(f"SELECT count(*) FROM library_file_work WHERE library_id='{id}' AND due IS NOT NULL") == "2"
    assert len(call(server, "items", "limits")) == 3
    # Model a lost delivery after the inventory has committed.
    sql(f"""UPDATE river_job SET state='cancelled',finalized_at=now()
        WHERE kind='library_process' AND state='available' AND args->>'id'='{id}';
        UPDATE river_queue SET paused_at=NULL WHERE name='library_processing'""")
    with server.run("worker"):
        eventually(lambda: processed(sql, id))
    assert len(reads(commands)) == before + 3
    assert call(server, "scan", "limits", "--verify")["decode_checks"] == 3
    assert call(server, "scan", "limits", "--verify")["decode_checks"] == 0
    assert call(server, "scan", "limits", "--reprobe")["probes"] == 3
    print("Paused queue, synchronous probe budget, restart recovery, verify and reprobe passed")


def aliases(server, scratch, commands):
    root = scratch / "Aliases"
    root.mkdir()
    original = root / "First (2020).mp4"
    shutil.copyfile(MEDIA, original)
    for n in range(65):
        (root / f"Alias {n:02} (2021).mp4").hardlink_to(original)
    call(server, "add", "aliases", "movies", root)
    before = len(reads(commands))
    report = call(server, "scan", "aliases")
    assert report["probes"] == 1 and report["identified"] == 66
    assert len(reads(commands)) == before + 1
    report = call(server, "scan", "aliases", "--reprobe", "--verify")
    assert report["probes"] == report["decode_checks"] == 1, report
    assert len(reads(commands)) == before + 3
    assert call(server, "scan", "aliases")["probes"] == 0
    print("Probe and sample reuse across processing batches passed")


def transient_failures(server, sql, scratch):
    root = scratch / "Retries"
    root.mkdir()
    for name in ("Recover (2024).mp4", "Exhausted (2024).mp4"):
        shutil.copyfile(MEDIA, root / name)
    id = call(server, "add", "retries", "movies", root)
    sql("UPDATE river_queue SET paused_at=now() WHERE name='library_processing'")
    with server.run("worker"):
        job = call(server, "scan", "retries", "--queue")["job_id"]
        eventually(lambda: completed(sql, job))
    sql(f"""UPDATE library_file_work SET attempts=3
         WHERE library_id='{id}' AND path='Exhausted (2024).mp4';
         UPDATE river_queue SET paused_at=NULL WHERE name='library_processing'""")
    unreliable = scratch / "unreliable"
    unreliable.mkdir()
    inspector = unreliable / "ffprobe"
    inspector.write_text("#!/nonexistent/ffprobe\n")
    inspector.chmod(0o755)
    original_path = server.env["PATH"]
    server.env["PATH"] = str(unreliable)
    try:
        with server.run("worker"):
            eventually(lambda: sql(f"""SELECT count(*) FROM library_file_work
                  WHERE library_id='{id}' AND error_code='inspection_failed'""") == "2")
            waiting = sql(f"""SELECT attempts,due>now() FROM library_file_work
                  WHERE library_id='{id}' AND path='Recover (2024).mp4'""")
            assert waiting == "1|t", waiting
            assert sql(f"""SELECT attempts,due IS NULL FROM library_file_work
                  WHERE library_id='{id}' AND path='Exhausted (2024).mp4'""") == "4|t"
            replacement = unreliable / "replacement"
            replacement.write_text(f'#!/bin/sh\nexec "{shutil.which("ffprobe")}" "$@"\n')
            replacement.chmod(0o755)
            replacement.replace(inspector)
            eventually(lambda: processed(sql, id))
            assert [item["title"] for item in call(server, "items", "retries")] == ["Recover"]
    finally:
        server.env["PATH"] = original_path
    report = call(server, "scan", "retries")
    assert report["processing_failed"] == 1 and report["probes"] == 0
    report = call(server, "scan", "retries", "--reprobe")
    assert report["processing_failed"] == 0 and report["probes"] == 2
    print("Probe retry backoff, terminal file failure, and explicit retry passed")


def music_processing(server, sql, scratch):
    root = scratch / "Music"
    album = root / "Path Artist" / "Path Album (2020)"
    album.mkdir(parents=True)
    file = album / "01 - Filename.flac"
    subprocess.run(
        [shutil.which("ffmpeg"), "-v", "error", "-f", "lavfi", "-i", "sine=440",
         "-t", "1", "-metadata", "title=Tagged Title", "-metadata", "artist=Tagged Artist",
         "-metadata", "album=Tagged Album", "-metadata", "track=1",
         "-metadata", "LYRICS=[00:00.00]Embedded line", str(file)],
        check=True, capture_output=True,
    )
    lrc = file.with_suffix(".lrc")
    lrc.write_text("[00:00.00]Sidecar line\n")
    id = call(server, "add", "synthetic-tags", "music", root)
    sql(f"UPDATE library SET sonic=true WHERE id='{id}'")
    assert call(server, "scan", "synthetic-tags", "--probe-limit", "0")["probes"] == 0
    assert {i["title"] for i in call(server, "items", "synthetic-tags")} == {
        "Filename", "Path Album", "Path Artist",
    }
    assert call(server, "probe", "synthetic-tags", "--limit", "1")["inspected"] == 1
    items = {i["title"]: i for i in call(server, "items", "synthetic-tags")}
    assert set(items) == {"Tagged Title", "Tagged Album", "Tagged Artist"}
    assert sql(f"SELECT count(*) FROM sonic_source WHERE library_id='{id}'") == "1"
    assert sql(f"SELECT sonic_pending FROM library WHERE id='{id}'") == "t"
    assert call(server, "files", "synthetic-tags")[0]["probe"]["music"]["has_lyrics"]
    # Leave sonic delivery paused in this fixture database. The test only
    # requires the scanner to publish eligibility and signal its queue.
    sql(f"UPDATE library SET sonic=false,sonic_pending=false WHERE id='{id}'")
    credentials = account(server, "lyrics-reader", "synthetic-tags")
    with server.run("serve") as url:
        api = API(url)
        api.login(credentials)
        endpoint = f"/v1/items/{items['Tagged Title']['id']}/lyrics"
        assert api.fetch(endpoint)[0]["text"] == "Sidecar line"
        lrc.unlink()
        assert call(server, "scan", "synthetic-tags")["probes"] == 0
        assert api.fetch(endpoint)[0]["text"] == "Embedded line"
    print("Deferred rich tags, Sonic eligibility, and adjacent and embedded lyrics passed")


def automation(server, sql, scratch, commands):
    root = scratch / "Automated"
    root.mkdir()
    file = root / "Scheduled (2024).mp4"
    shutil.copyfile(MEDIA, file)
    library = call(server, "add", "automated", "movies", root)
    server.cli("library", "configure", "automated", "--scheduled", "true")
    with server.run("worker"):
        server.cli("cron", "run", "library_scan")
        eventually(lambda: processed(sql, library))
        assert [row["title"] for row in call(server, "items", "automated")] == ["Scheduled"]
        server.cli("library", "configure", "automated", "--watch", "true")
        watched = root / "Watched (2026).mp4"
        shutil.copyfile(MEDIA, watched)
        eventually(lambda: {row["title"] for row in call(server, "items", "automated")} == {"Scheduled", "Watched"})
        eventually(lambda: processed(sql, library))
    before = reads(commands)
    unchanged = call(server, "scan", "automated")
    assert unchanged["probes"] == 0 and reads(commands) == before
    print("Scheduled and watched inventory and processing passed")


if __name__ == "__main__":
    with postgres(storage="512m") as (base, sql), tempfile.TemporaryDirectory() as tmp:
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        scratch = Path(tmp).resolve()
        commands = tools(server, scratch / "tools")
        async_scan(server, sql, scratch, commands)
        recovery_and_limits(server, sql, scratch, commands)
        aliases(server, scratch, commands)
        automation(server, sql, scratch, commands)
        transient_failures(server, sql, scratch)
        music_processing(server, sql, scratch)

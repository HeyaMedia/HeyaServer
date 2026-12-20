"""Measure inventory separately from file processing using disposable local paths."""
import argparse
import json
from pathlib import Path
import tempfile
import time

from library import Service, call, postgres
from scanner import processed


def inventory(server, sql, label, count, **changes):
    job = call(server, "scan", "scale", "--queue")["job_id"]
    deadline = time.monotonic() + 300
    while time.monotonic() < deadline:
        state = sql(f"SELECT state FROM river_job WHERE id={job}")
        if state == "completed":
            break
        if state in ("retryable", "discarded", "cancelled"):
            raise RuntimeError(sql(f"SELECT errors FROM river_job WHERE id={job}"))
        time.sleep(0.25)
    else:
        raise TimeoutError(f"{label} inventory did not finish")
    report = json.loads(sql(f"SELECT report FROM scan_run WHERE job_id={job} ORDER BY id DESC LIMIT 1"))
    assert report["files"] == count == report["processing_pending"], report
    assert report["probes"] == report["decode_checks"] == 0 and report["processing_ms"] is None
    assert all(report[key] == expected for key, expected in changes.items()), report
    assert sql("SELECT count(*) FROM river_job WHERE kind='library_process' AND state='available'") == "1"
    print(f"{label} inventory took {report['inventory_ms']} ms for {count:,} files with one processing job")


def drain(server, sql, library, root, count):
    sql("UPDATE river_queue SET paused_at=NULL WHERE name='library_processing'")
    start = time.monotonic()
    with server.run("worker"):
        while not processed(sql, library):
            if time.monotonic() - start > 300:
                raise TimeoutError("processing did not finish")
            time.sleep(0.25)
    assert int(sql("SELECT count(*) FROM media_item WHERE available")) == count
    print(f"Processing and publishing {count:,} items took {time.monotonic() - start:.2f} s")
    unchanged = call(server, "scan", "scale")
    assert unchanged["unchanged"] == count and unchanged["probes"] == 0, unchanged
    (root / "New (2025).mkv").touch()
    added = call(server, "scan", "scale")
    assert added["unchanged"] == count and added["added"] == 1, added
    assert added["processing_pending"] == 0 and added["probes"] <= 1, added
    for name, result in (("Unchanged", unchanged), ("One addition", added)):
        print(f"{name} took {result['inventory_ms']} ms for inventory and {result['processing_ms']} ms to publish")


def run(count):
    with postgres(storage="2500m") as (base, sql), tempfile.TemporaryDirectory() as tmp:
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        root = Path(tmp).resolve()
        for start in range(0, count, 100):
            batch = root / f"Directory {start // 100:05}"
            batch.mkdir()
            for n in range(start, min(start + 100, count)):
                (batch / f"Film {n:07} (2024).mkv").touch()
        library = call(server, "add", "scale", "movies", root)
        sql("INSERT INTO river_queue(name,paused_at) VALUES('library_processing',now())")
        with server.run("worker"):
            inventory(server, sql, "Initial", count, added=count)
            inventory(server, sql, "Unchanged", count, unchanged=count)
            first = root / "Directory 00000"
            (first / "Film 0000000 (2024).mkv").write_bytes(b"edited")
            (first / "Film 0000001 (2024).mkv").rename(first / "Moved (2024).mkv")
            (first / "Added (2024).mkv").touch()
            (first / "Film 0000002 (2024).mkv").unlink()
            inventory(server, sql, "Incremental", count, added=1, moved=1, updated=1, missing=1)
        if count <= 20_000:
            drain(server, sql, library, root, count)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--files", type=int, default=8000)
    args = parser.parse_args()
    if not 3 <= args.files <= 400_000:
        parser.error("choose between 3 and 400000 files")
    run(args.files)

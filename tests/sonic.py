"""Analyze local signals in a disposable database. --models runs the actual neural networks."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess as sp
import sys
import tempfile
import time

from client import API, account
from library import call
from acceptance import Service, eventually, postgres


def audio(folder, artist, name, signal):
    path = folder / artist / "2024 - Demo" / ("01 - " + name + ".flac")
    path.parent.mkdir(parents=True, exist_ok=True)
    sp.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", signal, "-t", "8",
            "-map_metadata", "-1", "-ar", "16000", "-ac", "1", "-y", path], check=True)
    return path


def test(server, sql, tmp, real):
    music, other = tmp / "Music", tmp / "Other"
    sine = "sine=frequency=440:sample_rate=16000"
    first = audio(music, "Alpha", "Tone", sine)
    audio(music, "Beta", "Copy", sine)
    audio(music, "Gamma", "Noise", "anoisesrc=color=pink:seed=1")
    audio(music, "Delta", "Silence", "anullsrc")
    audio(other, "Hidden", "Secret", sine)
    for name, folder in (("music", music), ("other", other)):
        call(server, "add", name, "music", folder)
        call(server, "scan", name)
    assert sql("SELECT count(*) FROM sonic_source") == "5"
    secret = secrets.token_urlsafe(24)
    sp.run([server.binary, "user", "add", "owner", "--admin", "--password-stdin"],
           input=secret+"\n", text=True, env=server.env, check=True)
    viewer = account(server, "viewer", "music")
    outsider = account(server, "outsider", "other")
    with server.run("serve") as url:
        admin, user, unpriv = API(url), API(url), API(url)
        admin.login(dict(username="owner", password=secret))
        user.login(viewer)
        unpriv.login(outsider)
        def coverage():
            return admin.fetch("/v1/admin/sonic")[0]
        lib = coverage()["library_id"]
        endpoint = "/v1/admin/libraries/" + lib + "/sonic"
        if not real:
            # Register the queue and pause it before dispatch. The offline test
            # never asks a model provider to process a file.
            with server.run("worker"):
                eventually(lambda: any(q["name"]=="sonic" and q["registered"]
                                       for q in admin.fetch("/v1/admin/queues")))
                admin.fetch("/v1/admin/queues/sonic", "PUT", {"paused": True}, 204)
        assert coverage()["eligible"] == 4 and coverage()["analyzed"] == 0
        assert admin.fetch(endpoint, "POST", {"scheduled": True}, 202)["queued"] == 4
        assert json.loads(server.cli("sonic", "queue", "music"))["queued"] == 0
        assert json.loads(server.cli("sonic", "status"))[0]["scheduled"]
        assert coverage()["queued"] == 4
        track, album, artist = sql("SELECT track,album,artist FROM sonic_source s JOIN media_item i ON i.id=s.track WHERE i.title='Tone'").split("|")
        item = "/v1/items/" + track
        summary = user.fetch(item)["item"]
        assert summary["playable"] and 7900 <= summary["duration_ms"] <= 8100
        assert summary["parent_title"] == user.fetch("/v1/items/" + album)["item"]["title"]
        assert summary["series_title"] is None
        tracks = user.fetch("/v1/items?parent_id=" + album)
        assert any(t == summary for t in tracks)
        assert unpriv.fetch("/v1/items?parent_id=" + album) == []
        user.fetch(item+"/sonic", code=404)
        API(url).fetch(item+"/similar", code=401)
        unpriv.fetch(item+"/similar", code=404)
        if not real:
            job = admin.fetch("/v1/admin/jobs?queue=sonic")[0]["id"]
            action = "/v1/admin/jobs/" + str(job)
            admin.fetch(action, "POST", {"action": "cancel"}, 200)
            assert coverage()["failed"] == 1
            assert admin.fetch(endpoint, "POST", {"retry": True}, 202)["queued"] == 1
            assert coverage()["queued"] == 4
            for n in range(2, 65):
                shutil.copyfile(first, first.parent / f"{n:02d} - More {n}.flac")
            call(server, "scan", "music")
            with ThreadPoolExecutor(max_workers=3) as clients:
                added = list(clients.map(lambda _: admin.fetch(endpoint, "POST", {}, 202)["queued"], range(3)))
            assert sum(added) == 60 and coverage()["pending"] and coverage()["queued"] == 64
            for job in admin.fetch("/v1/admin/jobs?queue=sonic&state=available")[:3]:
                admin.fetch("/v1/admin/jobs/" + str(job["id"]), "POST", {"action": "cancel"})
            assert coverage()["queued"] == 61
            with server.run("worker"):
                eventually(lambda: not coverage()["pending"])
                assert coverage()["queued"] == 64 and coverage()["failed"] == 3
            assert sql("SELECT count(*) FROM sonic_profile") == "67"
            print("Sonic · concurrent dispatch, 64-job cap, refill, recovery and access checks passed")
            return
        assert json.loads(server.cli("sonic", "queue", "other"))["queued"] == 1
        with server.run("worker"):
            for _ in range(600):
                if not any(row["queued"] for row in admin.fetch("/v1/admin/sonic")):
                    break
                time.sleep(0.1)
            report = coverage()
            assert report["analyzed"] == 3 and report["failed"] == 1, (report, admin.fetch("/v1/admin/jobs?queue=sonic"))
            times = report["latest_timings"]
            selected = report["latest_provider"]
            assert times[selected]["verified"]
            assert times[selected]["us"] == min(v["us"] for v in times.values() if v["verified"])
            print("Sonic · selected", selected, "from", times)
            profile = user.fetch(item+"/sonic")
            assert 0 < len(profile["waveform"]) <= 256 and profile["analyzed_ms"] == 8000
            mix = profile["mix"]
            assert -24 < mix["integrated_lufs"] < -18 and -19 < mix["true_peak_dbtp"] < -17
            deck = user.fetch("/v1/play/audio", "POST", dict(item=track, intent="start", profile={"preset":"native"}), 201)
            assert deck["loudness"]["measured"] == mix
            assert abs(deck["loudness"]["gain_db"] + mix["integrated_lufs"] + 18) < 1e-5
            user.fetch("/v1/playback/" + deck["playback"]["id"], "DELETE", code=204)
            assert len(profile["inference"]["tags"]) == 9
            assert len(profile["inference"]["styles"]) == 5
            assert "timings" not in profile["inference"] and "provider" not in profile["inference"]
            assert sql("SELECT min(octet_length(fingerprint))>0 AND min(cardinality(embedding))=1280 FROM sonic_profile") == "t"
            for ident in (track, album, artist):
                recs = user.fetch("/v1/items/" + ident + "/similar")
                assert 1 <= len(recs) <= 2 and recs[0]["score"] > 0.999, recs
                assert len(recs) == 1 or 0.25 <= recs[1]["score"] < recs[0]["score"], recs
            assert user.fetch(item+"/similar")[0]["title"] == "Copy"
            unpriv.fetch(item+"/sonic", code=404)
            admin.fetch(item+"/sonic", code=404)
            # A profile made before full-mix measurement needs no new inference.
            target = f"stamp IN (SELECT stamp FROM sonic_source WHERE track='{track}')"
            original = sql(f"SELECT md5(embedding::text),finished_at FROM sonic_profile WHERE {target}")
            sql(f"UPDATE sonic_profile SET details=details-'mix' WHERE {target}")
            assert json.loads(server.cli("sonic", "queue", "music"))["queued"] == 1
            assert json.loads(server.cli("sonic", "queue", "music"))["queued"] == 0
            eventually(lambda: user.fetch(item+"/sonic")["mix"] == mix)
            assert sql(f"SELECT md5(embedding::text),finished_at FROM sonic_profile WHERE {target}") == original
            print("Sonic · full-mix playback gain and measurement without repeating inference passed")
        assert json.loads(server.cli("sonic", "queue", "music"))["queued"] == 0
        assert first.exists()
        audio(music, "Alpha", "Tone", "sine=frequency=220:sample_rate=16000")
        call(server, "scan", "music")
        assert coverage()["analyzed"] == 2
        user.fetch(item+"/sonic", code=404)
        server.cli("cron", "run", "sonic_analysis")
        with server.run("worker"):
            for _ in range(450):
                if coverage()["analyzed"] == 3:
                    break
                time.sleep(0.1)
            assert coverage()["analyzed"] == 3
        assert sql("SELECT count(*) FROM sonic_profile WHERE details IS NOT NULL") == "5"
        print("Sonic · classifier scores, fingerprints, similarity, rescan, restart and isolation passed")


def trailing_audio(server, tmp):
    sample = tmp / "tail.mp3"
    sp.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100",
            "-t", "40", "-c:a", "libmp3lame", "-b:a", "192k", sample], check=True)
    with sample.open("ab") as stream:
        stream.write(bytes(1024))
    details = json.loads(server.cli("sonic", "analyze", sample, timeout=90))
    assert abs(details["analyzed_ms"] - 40000) <= 100
    assert details["mix"] and details["mix"]["true_peak_dbtp"] < 0
    assert details["dimensions"] == 1280
    # Older FFmpeg versions may ignore padding on the strict pass.
    sample.write_bytes(bytes(1024))
    server.cli("sonic", "analyze", sample, success=False)
    print("Sonic · trailing padding retained complete audio and rejected an invalid stream")


if __name__ == "__main__":
    real = "--models" in sys.argv
    # Reuse the models downloaded into the checkout's data directory.
    models = Path(os.environ.get("HEYA_DATA_DIR", Path(__file__).resolve().parents[2] / ".data")) / "models"
    models.mkdir(parents=True, exist_ok=True)
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as folder, tempfile.TemporaryDirectory() as data:
        (Path(data) / "models").symlink_to(models, target_is_directory=True)
        server = Service("heya", base + "/postgres", HEYA_DATA_DIR=data)
        server.cli("migrate")
        if real:
            server.cli("sonic", "models", timeout=300)
            trailing_audio(server, Path(folder))
        test(server, sql, Path(folder), real)

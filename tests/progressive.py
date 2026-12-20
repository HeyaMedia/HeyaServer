"""Exercise browser media delivery, including a real seek between keyframes."""
from pathlib import Path
import http.client
import json
import os
import shutil
import subprocess as sp
import tempfile
from urllib import request

from client import API, account
from library import call
from play_tracks import fixture, selected, start
from acceptance import Service, postgres

WEB = dict(preset="portable", hls=False, fragmented_mp4=True, adaptive=False, max_channels=2,
           containers=["mp4", "webm"], video_codecs=["h264", "vp9"], audio_codecs=["aac", "mp3", "opus"],
           subtitle_codecs=[])


def generate(root):
    fixture(root)
    # A long GOP spans a hard cut. Replaying from the last random access
    # point instead of the requested offset would show a red frame.
    sub = root / "input.srt"
    sub.write_text("1\n00:00:00,000 --> 00:00:01,000\nPast\n\n"
                   "2\n00:00:02,000 --> 00:00:05,000\nDuring\n\n"
                   "3\n00:00:06,000 --> 00:00:07,000\nAfter\n")
    sp.run(["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i", "color=red:s=320x180:r=24:d=3",
            "-f", "lavfi", "-i", "color=blue:s=320x180:r=24:d=5", "-f", "lavfi", "-i",
            "sine=frequency=440:sample_rate=48000:d=8", "-i", sub,
            "-filter_complex", "[0:v][1:v]concat=n=2:v=1:a=0[v]", "-map", "[v]", "-map", "2:a", "-map", "3:s",
            "-c:v", "libx264", "-threads", "2", "-g", "192", "-sc_threshold", "0", "-c:a", "aac",
            "-c:s", "srt", root / "Color Cut (2024).mkv"], check=True, timeout=30)
    sub.unlink()


def verify_video(guest, playback, *, blue=False):
    plan = playback["plan"]
    assert plan["output"]["container"] == "fmp4" and not plan["renditions"]
    assert playback["url"].startswith("/v1/playback/" + playback["id"] + "/stream.mp4?ticket=")
    _, head = guest.fetch(playback["url"], "HEAD")
    assert head["Content-Type"] == "video/mp4" and head["Accept-Ranges"] == "none"
    data, headers = guest.fetch(playback["url"], Range="bytes=0-")
    assert data[4:8] == b"ftyp" and data.count(b"moof") >= 2 and b"mdat" in data
    assert "Content-Range" not in headers and "Content-Length" not in headers
    streams = json.loads(sp.check_output(["ffprobe", "-v", "error", "-show_streams", "-of", "json", "pipe:0"], input=data))["streams"]
    assert streams[0]["codec_name"] == "h264" and float(streams[0]["start_time"]) < 0.2
    if len(streams) > 1:
        assert streams[1]["codec_name"] == "aac" and float(streams[1]["start_time"]) < 0.2
    if blue is not None:
        frame = sp.check_output(["ffmpeg", "-v", "error", "-i", "pipe:0", "-frames:v", "1",
                                 "-vf", "scale=1:1", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"], input=data)
        assert frame[2 if blue else 0] > 200, frame
    guest.fetch(playback["url"].replace("stream.mp4", "index.m3u8"), code=404)
    guest.fetch(playback["url"].replace("stream.mp4", "segments/0.ts"), code=404)


def exercise(server, root):
    generate(root)
    call(server, "add", "web", "movies", root)
    call(server, "scan", "web")
    items = {x["title"]: x["id"] for x in call(server, "items", "web")}
    creds = account(server, "browser", "web")
    with server.run("serve") as url:
        api, guest = API(url), API(url)
        api.login(creds)
        direct = start(api, items["Multilingual"], WEB, subtitle_track=-1)
        assert direct["playback"]["plan"]["action"] == "direct"
        alternate = next(t for t in direct["audio_tracks"] if not t["default"])
        played = start(api, items["Multilingual"], WEB, audio_track=alternate["id"])
        assert selected(played, "audio_tracks")["id"] == alternate["id"]
        verify_video(guest, played["playback"], blue=None)
        cut = items["Color Cut"]
        initial = start(api, cut, WEB, subtitle_track=2)["playback"]
        assert initial["plan"]["action"] == "remux" and initial["plan"]["stream_start_ms"] == 0
        verify_video(guest, initial)
        assert b"Past" in guest.fetch(initial["subtitle_url"])[0]
        renewed = api.fetch("/v1/play/" + initial["id"] + "/renew", "POST", {"part_position_ms":3500}, 201)
        after = renewed["playback"]
        assert after["plan"]["stream_start_ms"] == renewed["part_position_ms"] == 3500
        assert after["plan"]["action"] == "transcode"
        guest.fetch(initial["url"], code=404)
        verify_video(guest, after, blue=True)
        cues = guest.fetch(after["subtitle_url"])[0]
        assert b"Past" not in cues and b"00:00:00.000 --> 00:00:01.500" in cues and b"00:00:02.500" in cues
        overlay = dict(WEB, subtitle_delivery="cues")
        text = start(api, cut, overlay, subtitle_track=2)["playback"]
        assert text["plan"]["subtitle_delivery"] == "cues" and text["plan"]["action"] == "remux"
        assert "/subtitles.json?" in text["subtitle_url"]
        guest.fetch(text["subtitle_url"].replace(".json?", ".vtt?"), code=404)
        guest.fetch(after["subtitle_url"].replace(".vtt?", ".json?"), code=404)
        original = guest.fetch(text["subtitle_url"])
        replacement = api.fetch("/v1/play/" + text["id"] + "/renew", "POST", {"part_position_ms":3500}, 201)["playback"]
        guest.fetch(text["subtitle_url"], code=404)
        assert original == guest.fetch(replacement["subtitle_url"])
        assert [row["text"] for row in original] == ["Past", "During", "After"]
        assert original[1]["start_ms"] < 3500 < original[1]["end_ms"]
        assert original[2]["start_ms"] >= 6000
        api.fetch("/v1/playback/" + replacement["id"], "DELETE", code=204)
        guest.fetch(replacement["subtitle_url"], code=404)
        bitmap = start(api,items["Bitmap"],overlay,subtitle_track=1)["playback"]
        assert bitmap["plan"]["burn_subtitle"] and bitmap["subtitle_url"] is None
        verify_video(guest, bitmap, blue=None)
        receiver = start(api,items["Receiver"],WEB)["playback"]
        assert receiver["plan"]["action"] == "convert_audio"
        verify_video(guest, receiver, blue=None)
        guest.fetch(initial["url"].split("?")[0]+"?ticket="+"0"*64, code=404)
        api.fetch("/v1/playback/" + after["id"], "DELETE", code=204)
        guest.fetch(after["url"], code=404)
        print("Fragmented MP4, alternate audio, frame-accurate restart, cue offsets, bitmap burn-in and revocation passed")

    # Throttle just this server's reader so a fast local transcode cannot
    # finish before the client closes it. A revoked pipe must stop early.
    tools = root.parent / "tools"
    tools.mkdir()
    wrapper = tools / "ffmpeg"
    executable = shutil.which("ffmpeg")
    wrapper.write_text("#!/usr/bin/env python3\nimport os,sys\n"
                       f"args=[{executable!r},*sys.argv[1:]]\n"
                       "if '-movflags' in args: args[args.index('-i'):args.index('-i')]=['-re']\n"
                       "os.execv(args[0],args)\n")
    wrapper.chmod(0o700)
    server.env["PATH"] = str(tools) + os.pathsep + server.env["PATH"]
    with server.run("serve") as url:
        api = API(url)
        api.login(creds)
        playing = start(api,items["Color Cut"],WEB)["playback"]
        with request.urlopen(url + playing["url"],timeout=6) as stream:
            assert stream.read(8)[4:] == b"ftyp"
            api.fetch("/v1/playback/" + playing["id"], "DELETE", code=204)
            try:
                remaining = stream.read()
            except http.client.IncompleteRead as closed:
                remaining = closed.partial
            assert remaining.count(b"moof") < 5
    print("A stopped session terminates a live MP4 transfer")


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as tmp:
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        folder = Path(tmp) / "movies"
        folder.mkdir()
        exercise(server, folder)

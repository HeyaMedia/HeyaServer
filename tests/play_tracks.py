"""Verify playback intent tracks with local synthetic media and disposable PostgreSQL."""
from pathlib import Path
import subprocess as sp
import tempfile
from urllib.parse import urljoin
from uuid import UUID

from client import API, account
from library import DATA, call
from playback import bitmap_fixture, inspect
from acceptance import Service, postgres

MEDIA = DATA / "media/video/res/test-480p.mp4"


def fixture(root):
    subtitle = root / "English.srt"
    subtitle.write_text("1\n00:00:00,000 --> 00:00:03,000\nEmbedded English\n")
    sp.run([
        "ffmpeg", "-nostdin", "-v", "error", "-i", MEDIA, "-f", "lavfi", "-i",
        "sine=frequency=330:sample_rate=48000:duration=14", "-i", subtitle,
        "-map", "0:v:0", "-map", "0:a:0", "-map", "1:a:0", "-map", "2:s:0", "-t", "14",
        "-c:v", "copy", "-c:a", "aac", "-c:s", "mov_text",
        "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=dan",
        "-metadata:s:s:0", "language=eng", "-disposition:a:0", "default",
        "-disposition:a:1", "0", root / "Multilingual (2024).mp4",
    ], check=True, capture_output=True, timeout=30)
    subtitle.unlink()
    external = root / "Multilingual (2024).da.forced.srt"
    external.write_text("1\n00:00:01,000 --> 00:00:03,000\nExternal Danish\n")
    (root / "Unrelated.srt").write_text("1\n00:00:00,000 --> 00:00:03,000\nPrivate unrelated cue\n")
    bitmap_fixture(root)
    sp.run([
        "ffmpeg", "-nostdin", "-v", "error", "-i", MEDIA, "-f", "lavfi", "-i",
        "anullsrc=channel_layout=5.1:sample_rate=48000", "-t", "14",
        "-map", "0:v:0", "-map", "1:a", "-c:v", "copy", "-c:a", "ac3", root / "Receiver (2024).mkv",
    ], check=True, capture_output=True, timeout=30)
    return external


def start(api, item, profile, **tracks):
    return api.fetch("/v1/play", "POST", {
        "item": item, "intent": "start", "profile": profile, **tracks,
    }, 201)


def selected(play, field):
    tracks = [track for track in play[field] if track["selected"]]
    assert len(tracks) <= 1, tracks
    return tracks[0] if tracks else None


def segment(guest, playback):
    playlist = guest.fetch(playback["url"])[0].decode()
    path = next(line for line in playlist.splitlines() if line.startswith("segments/"))
    return inspect(guest.fetch(urljoin(playback["url"], path))[0])


def exercise(server, root):
    external = fixture(root)
    call(server, "add", "track-fixture", "movies", root)
    report = call(server, "scan", "track-fixture")
    assert report["identified"] == 3 and report["invalid_media"] == 0, report
    items = {row["title"]: row["id"] for row in call(server, "items", "track-fixture")}
    credentials = account(server, "tracks-viewer", "track-fixture")
    with server.run("serve") as url:
        api, guest = API(url), API(url)
        api.login(credentials)
        codes = api.fetch("/v1/languages")
        assert {"code": "original", "label": "Original"} in codes["audio"]
        assert {"code": "dan", "label": "Danish"} in codes["subtitles"]
        assert {"code": "forced", "label": "Forced"} in codes["subtitles"]
        preferences = "/v1/profile/preferences"
        api.fetch(preferences, "PATCH", {"revision": "0", "set": {
            "audioLanguage": "Danish", "subtitles": "eng",
        }})
        multi = items["Multilingual"]
        native = {"preset": "native", "hdr": False}
        first = start(api, multi, native)
        assert selected(first, "audio_tracks")["language"] == "dan", first
        eng = selected(first, "subtitle_tracks")
        assert eng["language"] == "eng" and not eng["external"], eng
        assert first["playback"]["plan"]["action"] == "direct", first
        assert first["playback"]["subtitle_url"] is None
        assert {"code": "eng", "label": "English"} in first["languages"]["audio"]
        assert {"code": "dan", "label": "Danish"} in first["languages"]["subtitles"]
        assert first["summary"]["video"] and first["summary"]["audio"]
        default = next(track for track in first["audio_tracks"] if track["default"])
        dan = next(track for track in first["subtitle_tracks"] if track["external"])
        assert dan["forced"] and dan["language"] == "dan"
        assert not any("Unrelated" in track["label"] for track in first["subtitle_tracks"])

        switched = api.fetch(f"/v1/play/{first['playback']['id']}/tracks", "POST", {
            "audio_track": default["id"], "subtitle_track": -1, "part_position_ms": 1000,
        })
        assert switched["reused"] and switched["replacement"] is None, switched
        assert switched["plan"]["audio"] == default["id"] and switched["plan"]["subtitle"] is None
        assert selected(switched, "subtitle_tracks") is None
        assert guest.fetch(first["playback"]["url"], "HEAD")
        assert api.fetch(preferences)["entries"] == {"audioLanguage": "Danish", "subtitles": "eng"}

        web = {"preset": "portable", "subtitle_codecs": []}
        direct_web = start(api, multi, web, audio_track=default["id"], subtitle_track=eng["id"])
        playback = direct_web["playback"]
        assert playback["plan"]["action"] == "direct"
        assert b"Embedded English" in guest.fetch(playback["subtitle_url"])[0]
        web_audio = start(api, multi, web, subtitle_track=eng["id"])["playback"]
        assert web_audio["plan"]["action"] == "remux", web_audio
        assert web_audio["plan"]["audio"] == selected(first, "audio_tracks")["id"]
        assert len([s for s in segment(guest, web_audio) if s["codec_type"] == "audio"]) == 1
        assert b"Embedded English" in guest.fetch(web_audio["subtitle_url"])[0]

        native_external = api.fetch(f"/v1/play/{first['playback']['id']}/tracks", "POST", {
            "subtitle_track": dan["id"], "part_position_ms": 1000,
        })
        assert not native_external["reused"] and native_external["replacement"], native_external
        replacement = native_external["replacement"]
        assert selected(replacement, "subtitle_tracks")["id"] == dan["id"]
        sidecar_url = replacement["playback"]["subtitle_url"]
        assert set(replacement["playback"]["plan"]["external_subtitle"]) == {"file_id", "revision"}
        assert b"External Danish" in guest.fetch(sidecar_url)[0]
        cues = start(api, multi, dict(web, subtitle_delivery="cues"),
                     audio_track=default["id"], subtitle_track=dan["id"])
        assert selected(cues, "subtitle_tracks")["forced"]
        assert cues["playback"]["plan"]["action"] == "direct"
        assert cues["playback"]["plan"]["subtitle"] is None
        assert cues["playback"]["plan"]["external_subtitle"]["file_id"]
        plain = cues["playback"]["subtitle_url"]
        assert guest.fetch(plain) == [dict(start_ms=1000, end_ms=3000, text="External Danish")]
        guest.fetch(first["playback"]["url"], code=404, Range="bytes=0-31")
        external.write_text("1\n00:00:01,000 --> 00:00:03,000\nChanged from another observation\n")
        assert guest.fetch(sidecar_url, code=409)["code"] == "rescan_required"
        assert guest.fetch(plain, code=409)["code"] == "rescan_required"
        call(server, "scan", "track-fixture")
        assert guest.fetch(sidecar_url, code=409)["code"] == "rescan_required"
        unrelated = next(f for f in call(server, "files", "track-fixture") if f["path"] == "Unrelated.srt")
        unrelated_track = -2 - (UUID(unrelated["id"]).int % (2**31 - 1))
        invalid_track = {"item": multi, "intent": "start", "profile": native,
                         "subtitle_track": unrelated_track}
        api.fetch("/v1/play", "POST", invalid_track, 422)

        bitmap = start(api, items["Bitmap"], {**native, "subtitle_codecs": ["hdmv_pgs_subtitle"]},
                       subtitle_track=1)["playback"]
        assert bitmap["plan"]["action"] == "direct" and not bitmap["plan"]["burn_subtitle"]
        assert bitmap["plan"]["subtitle"] == 1 and bitmap["subtitle_url"] is None
        burn = start(api, items["Bitmap"], {**native, "subtitle_codecs": []},
                     subtitle_track=1)["playback"]
        assert burn["plan"]["action"] == "transcode" and burn["plan"]["burn_subtitle"]
        assert burn["subtitle_url"] is None

        receiver = {**native, "audio_codecs": ["aac"], "passthrough": ["ac3"]}
        bitstream = start(api, items["Receiver"], receiver, subtitle_track=-1)["playback"]["plan"]
        assert bitstream["action"] == "direct" and bitstream["passthrough"]
        assert bitstream["output"]["audio_codec"] == "ac3"
        remux = start(api, items["Receiver"], {**receiver, "containers": ["mp4"]},
                      subtitle_track=-1)["playback"]
        assert remux["plan"]["action"] == "remux" and remux["plan"]["passthrough"]
        assert any(s["codec_name"] == "ac3" for s in segment(guest, remux))
        fallback = start(api, items["Receiver"], {**receiver, "passthrough": []},
                         subtitle_track=-1)["playback"]["plan"]
        assert fallback["action"] == "convert_audio" and not fallback["passthrough"]
        assert fallback["output"]["audio_codec"] == "aac"

        server.cli("user", "revoke", "tracks-viewer", "track-fixture")
        guest.fetch(playback["subtitle_url"], code=404)
    print("Playback tracks · preferences, explicit switches, signed WebVTT, native bitmap, burn-in and passthrough passed")


if __name__ == "__main__":
    with postgres() as (base, _), tempfile.TemporaryDirectory() as tmp:
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        exercise(server, Path(tmp).resolve())

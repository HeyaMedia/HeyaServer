"""Exercise actual FFmpeg outputs. No provider data or user accounts required."""
from pathlib import Path
import json
import secrets
import shutil
import struct
import subprocess as sp
import tempfile
from urllib.parse import urljoin

from client import API
from library import call, DATA
from acceptance import Service, postgres


def inspect(data):
    raw=sp.check_output(["ffprobe","-v","error","-show_streams","-of","json","-i","pipe:0"],input=data)
    return json.loads(raw)["streams"]


def bitmap_fixture(root):
    """Write a synthetic PGS cue that overlaps the cut at four seconds."""
    def packet(at, kind, payload=b""):
        return struct.pack(">2sIIBH", b"PG", at, at, kind, len(payload)) + payload

    def composition(number, state, objects):
        return struct.pack(">HHBHBBB", 640, 360, 0x10, number, state, 0, 0) + objects

    on, off = int(3.5 * 90_000), int(7.5 * 90_000)
    window = struct.pack(">BBHHHH", 1, 0, 64, 64, 160, 30)
    object_refs = struct.pack(">BHBBHH", 1, 1, 0, 0, 64, 64)
    palette = bytes([0, 0, 1, 235, 128, 128, 255])
    raster = bytes([0, 0xC0, 160, 1, 0, 0]) * 30
    object_data = struct.pack(">HBB", 1, 0, 0xC0) + (len(raster) + 4).to_bytes(3, "big")
    object_data += struct.pack(">HH", 160, 30) + raster
    sup = root / "example.sup"
    sup.write_bytes(b"".join([
        packet(on, 0x16, composition(0, 0x80, object_refs)),
        packet(on, 0x17, window), packet(on, 0x14, palette),
        packet(on, 0x15, object_data), packet(on, 0x80),
        packet(off, 0x16, composition(1, 0, b"\x00")), packet(off, 0x80),
    ]))
    sp.run(["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i", "color=black:s=640x360:r=12:d=12",
            "-itsoffset", "3.5", "-i", sup, "-c:v", "libx264", "-threads:v", "2", "-c:s", "copy", "-disposition:s:0", "forced",
            root / "Bitmap (2024).mkv"], check=True, capture_output=True, timeout=30)
    sup.unlink()


def video_segment(data):
    return next(s for s in inspect(data) if s["codec_type"] == "video")


def adaptive_test(api, guest, origin, base):
    profile = {"preset": "native", "max_width": 1920, "max_kbps": 4000, "adaptive": True}
    response = api.fetch(base + "/playback", "POST", profile, 201)
    session = "/v1/playback/" + response["id"]
    master = guest.fetch(response["url"])[0].decode()
    assert "#EXT-X-INDEPENDENT-SEGMENTS" in master
    assert "#EXTINF:" not in master
    renditions = response["plan"]["renditions"]
    assert [r["height"] for r in renditions] == [1080, 720, 480], renditions
    assert all(r["kbps"] < 4000 for r in renditions)
    variants = [urljoin(response["url"], line) for line in master.splitlines() if not line.startswith("#")]
    assert len(variants) == len(renditions)
    assert all(int(line.split("BANDWIDTH=")[1].split(",")[0]) <= 4_000_000
               for line in master.splitlines() if line.startswith("#EXT-X-STREAM-INF"))
    timelines = []
    start_times = []
    segments = []
    for path, rendition in zip(variants, renditions, strict=True):
        playlist = guest.fetch(path)[0].decode()
        timelines.append([line for line in playlist.splitlines() if line.startswith("#EXTINF:")])
        parts = [urljoin(path, line) for line in playlist.splitlines() if line.startswith("segments/")]
        data = guest.fetch(parts[1])[0]
        assert guest.fetch(parts[1])[0] == data
        video = video_segment(data)
        assert (video["width"], video["height"]) == (rendition["width"], rendition["height"]), video
        start_times.append(float(video["start_time"]))
        segments.append(parts[1])
    assert timelines[0] == timelines[1] == timelines[2]
    assert all(abs(t - 4.0) < 0.1 for t in start_times), start_times
    guest.fetch(variants[-1].rsplit("=", 1)[0] + "=3", code=404)
    guest.fetch(segments[-1].rsplit("&", 1)[0], code=404)
    guest.fetch(variants[0].split("?")[0] + "?ticket=" + "0" * 64 + "&rendition=0", code=404)
    playback = sp.run(["ffmpeg", "-v", "error", "-ss", "4.5", "-i", origin + response["url"],
                       "-map", "0:v:0", "-an", "-t", "0.5", "-f", "null", "-"],
                      timeout=35, capture_output=True)
    assert playback.returncode == 0, "FFmpeg could not seek through the adaptive master"
    api.fetch(session, "DELETE", code=204)
    for part in segments:
        guest.fetch(part, code=404)
    print("Adaptive master, three aligned variants, ticket validation and revocation OK")


def bitmap_test(api, guest, base):
    direct = api.fetch(base + "/plan", "POST", {"preset": "native", "forced_subtitles": True})
    assert direct["action"] == "direct" and direct["subtitle"] == 1
    profile = {"forced_subtitles": True}
    response = api.fetch(base + "/playback", "POST", profile, 201)
    assert response["plan"]["burn_subtitle"] and response["plan"]["subtitle"] == 1
    assert response["subtitle_url"] is None
    sub = response["url"].replace("/index.m3u8?", "/subtitles.vtt?")
    guest.fetch(sub, code=404)
    playlist = guest.fetch(response["url"])[0].decode()
    part = next(urljoin(response["url"], line) for line in playlist.splitlines() if line.startswith("segments/1.ts"))
    data = guest.fetch(part)[0]
    for position, bright in [(1, True), (3.8, False)]:
        raster = sp.check_output(
            ["ffmpeg", "-v", "error", "-i", "pipe:0", "-ss", str(position), "-frames:v", "1",
             "-vf", "crop=8:8:80:74,format=gray", "-f", "rawvideo", "pipe:1"], input=data,
        )
        assert len(raster) == 64 and ((sum(raster) / len(raster) > 200) == bright)
    api.fetch("/v1/playback/" + response["id"], "DELETE", code=204)
    print("Forced PGS cue survives seeking across a segment boundary")


def test(server,root):
    sample=DATA/"media/video/res/test-480p.mp4"
    shutil.copyfile(sample, root/"Original (2024).mp4")
    shutil.copyfile(DATA/"media/video/res/test-2160p.mp4",root/"Large (2025).mp4")
    # The historical HEVC and AV1 fixtures are eight-byte placeholders.
    encoders=sp.check_output(["ffmpeg","-hide_banner","-encoders"],text=True)
    extra=[]
    def create(name,options):
        sp.run(["ffmpeg","-nostdin","-v","error","-f","lavfi","-i","testsrc2=s=640x360:r=12:d=10",
                "-f","lavfi","-i","sine=frequency=440:duration=10","-c:a","aac",*options,
                root/(name+" (2024).mp4")],check=True,capture_output=True,timeout=45)
        extra.append((name,{"max_height":240},"transcode"))
    if "libx265 " in encoders:
        create("HDR",["-c:v","libx265","-preset","ultrafast","-pix_fmt","yuv420p10le",
                      "-x265-params","pools=2:frame-threads=2:log-level=error",
                      "-bsf:v","hevc_metadata=colour_primaries=9:transfer_characteristics=16:matrix_coefficients=9",
                      "-color_primaries","bt2020","-colorspace","bt2020nc","-color_trc","smpte2084"])
        create("HLG", ["-c:v", "libx265", "-preset", "ultrafast", "-pix_fmt", "yuv420p10le",
                       "-x265-params", "pools=2:frame-threads=2:log-level=error",
                       "-bsf:v", "hevc_metadata=colour_primaries=9:transfer_characteristics=18:matrix_coefficients=9",
                       "-color_primaries", "bt2020", "-colorspace", "bt2020nc", "-color_trc", "arib-std-b67"])
    if "libsvtav1 " in encoders:
        create("AV1",["-c:v","libsvtav1","-preset","10","-svtav1-params","lp=2"])
    subs=root/"example.srt"
    subs.write_text("1\n00:00:00,000 --> 00:00:02,000\nHello Heya\n")
    sp.run(["ffmpeg","-v","error","-i",sample,"-i",subs,"-map","0","-map","1","-t","14",
            "-c:v","copy","-c:a","ac3","-c:s","srt",root/"Surround (2024).mkv"],check=True)
    bitmap_fixture(root)
    sp.run(["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i", "color=black:s=640x360:r=12:d=15",
            "-c:v", "libx264", "-threads:v", "2", "-g", "360", "-sc_threshold", "0",
            root / "Sparse (2024).mkv"], check=True, capture_output=True, timeout=30)
    call(server,"add","test","movies",root)
    call(server,"scan","test")
    files={f["path"].split()[0]:f["id"] for f in call(server,"files","test") if f["class"]=="primary"}
    secret=secrets.token_urlsafe(24)
    sp.run([server.binary,"user","add","owner","--admin","--password-stdin"],input=secret+"\n",text=True,check=True,env=server.env)
    server.cli("user","grant","owner","test")
    with server.run("serve") as url:
        api=API(url)
        api.login(dict(username="owner",password=secret,client_name="Test player"))
        guest=API(url)
        src="/v1/files/"+files["Original"]
        guest.fetch(src+"/playback","POST",{},401)
        api.fetch(src+"/plan","POST",{"audio_stream":0},422)
        plan=api.fetch(src+"/plan","POST",{})
        assert plan["action"]=="direct" and not plan["reasons"]
        assert plan["output"]["container"]=="mp4" and plan["output"]["height"]==480
        direct=api.fetch(src+"/playback","POST",{},201)
        playback="/v1/playback/"+direct["id"]
        guest.fetch(playback,code=401)
        other=API(url)
        other.login(dict(username="owner",password=secret,client_name="Second player"))
        other.fetch(playback,code=404)
        api.fetch(playback,code=204)
        guest.fetch(direct["url"],"HEAD")
        assert api.fetch("/v1/admin/playback")[0]["delivered_bytes"]==0
        assert guest.fetch(direct["url"],Range="bytes=0-9",code=206)[0]==sample.read_bytes()[:10]
        assert api.fetch("/v1/admin/playback")[0]["delivered_bytes"]==10
        api.fetch(playback,"DELETE",code=204)
        api.fetch(playback,code=404)
        guest.fetch(direct["url"],code=404)
        assert api.fetch(src+"/preview?at_ms=6000")[0].startswith(b"\xff\xd8")
        for file,profile,action in [
            ("Original",{"containers":["mkv"]},"remux"),
            ("Surround",{"containers":["mkv"],"subtitle_stream":2},"convert_audio"),
            ("Original",{"max_height":240,"max_kbps":1000},"transcode"),
            ("Large",{"max_height":1080,"max_kbps":4000},"transcode"),
            *extra,
        ]:
            base="/v1/files/"+files[file]
            if file in ("HDR", "HLG"):
                local = api.fetch(base + "/playback", "POST",
                                  dict(preset="native", hdr=False, client_tone_mapping=True), 201)
                assert local["plan"]["action"] == "direct" and local["plan"]["client_tone_mapping"]
                assert not local["plan"]["tone_map"]
                guest.fetch(local["url"], code=206, Range="bytes=0-63")
                api.fetch("/v1/playback/" + local["id"], "DELETE", code=204)
                portable = api.fetch(base + "/plan", "POST", dict(preset="portable", client_tone_mapping=True))
                assert not portable["client_tone_mapping"] and portable["tone_map"]
            response=api.fetch(base+"/playback","POST",profile,201)
            assert response["plan"]["action"]==action, response["plan"]
            expected=response["plan"]["output"]
            assert expected["container"]=="mpegts" and expected["video_codec"]=="h264" and expected["audio_codec"]=="aac"
            if file=="Surround":
                assert b"Hello Heya" in guest.fetch(response["subtitle_url"])[0]
            guest.fetch(base+"/content?"+response["url"].split("?")[1],code=404)
            playlist=guest.fetch(response["url"])[0].decode()
            parts=[urljoin(response["url"],p) for p in playlist.splitlines() if p.startswith("segments/")]
            assert len(parts)>=3 and "#EXT-X-ENDLIST" in playlist
            segment=guest.fetch(parts[2])[0]
            streams=inspect(segment)
            assert {s["codec_name"] for s in streams}=={"h264","aac"}
            video=next(s for s in streams if s["codec_type"]=="video")
            assert video["height"]==profile.get("max_height",480), (file,video,response["plan"],api.fetch("/v1/admin/hardware"))
            if file in ("AV1","HDR","HLG"):
                assert all(abs(float(s["start_time"])-8)<0.1 for s in streams),streams
            if file in ("HDR", "HLG"):
                assert response["plan"]["tone_map"] and "bit_depth" in response["plan"]["reasons"]
                assert video["pix_fmt"]=="yuv420p" and video.get("color_transfer")=="bt709"
            if file=="AV1":
                assert response["plan"]["video_codec"]=="av1"
            assert guest.fetch(parts[2])[0]==segment
            check=sp.run(["ffmpeg","-v","error","-nostdin","-ss","5","-i",url+response["url"],
                          "-t","4","-f","null","-"],timeout=35,capture_output=True)
            assert check.returncode==0, (action, "seek/decode failed")
            row=next(s for s in api.fetch("/v1/admin/playback") if s["id"]==response["id"])
            assert row["client_name"]=="Test player" and row["title"]==file, row
            assert row["last_segment_kbps"]>0 and row["plan"]["output"]["height"]==video["height"]
            assert row["seeks"]>=1 and row["delivered_bytes"]>=len(segment)*2
            print(file,action,row["decoder"],row["encoder"],video["height"],"seek, decode, replay OK")
            api.fetch("/v1/playback/"+response["id"],code=204)
            api.fetch("/v1/admin/playback/"+response["id"],"DELETE",code=204)
            api.fetch("/v1/playback/"+response["id"],code=404)
            guest.fetch(parts[2],code=404)
        adaptive_test(api, guest, url, "/v1/files/" + files["Large"])
        bitmap_test(api, guest, "/v1/files/" + files["Bitmap"])
        sparse = "/v1/files/" + files["Sparse"]
        assert api.fetch(sparse + "/plan", "POST", {"adaptive": True})["action"] == "remux"
        fallback = api.fetch(sparse + "/playback", "POST", {"adaptive": True}, 201)
        assert fallback["plan"]["action"] == "transcode" and "keyframe_spacing" in fallback["plan"]["reasons"]
        assert len(fallback["plan"]["renditions"]) == 2
        api.fetch("/v1/playback/" + fallback["id"], "DELETE", code=204)
        if "HDR" in files:
            path = "/v1/files/" + files["HDR"] + "/plan"
            assert api.fetch(path,"POST",{"preset":"native","hdr":True})["action"] == "direct"
            mapped = api.fetch(path,"POST",{"preset":"native","hdr":True,"max_height":240})
            assert mapped["action"] == "transcode" and mapped["tone_map"]
        assert not api.fetch("/v1/admin/playback")
        diag=api.fetch("/v1/admin/hardware")
        for key,results in diag["benchmarks"].items():
            print(key,[(r["decoder"],r["encoder"],r["elapsed_ms"],r["usable"]) for r in results])
        assert len(diag["benchmarks"])>=2 and not any(diag["active"].values())
        assert any(r["usable"] for rows in diag["benchmarks"].values() for r in rows)


if __name__=="__main__":
    with postgres() as (base,_),tempfile.TemporaryDirectory() as folder:
        server=Service("heya",base+"/postgres")
        server.cli("migrate")
        test(server,Path(folder))

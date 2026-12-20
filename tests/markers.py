"""Build original audio and video to check season matching and chapter precedence."""
from array import array
import json
import math
from pathlib import Path
import random
import secrets
import subprocess as sp
import tempfile

from client import API
from library import call
from acceptance import Service, eventually, postgres

RATE = 11025


def phrases(seed, seconds):
    rng = random.Random(seed)
    result = []
    for _ in range(seconds * 3):
        notes = rng.sample(range(48, 85), 4)
        result.append(b"".join([NOTE[n] for n in notes]))
    return b"".join(result)


# A group of twelve notes fits in one second. Four notes use three
# 919-sample chunks and one 918-sample chunk.
def tone(n):
    omega = math.tau * 440 * 2 ** ((n-69)/12) / RATE
    return array("h", (int(18000*math.sin(omega*i)) for i in range(919))).tobytes()


NOTE = {n: tone(n) for n in range(48,85)}


def sequence(seed, seconds):
    data = phrases(seed, seconds)
    return data[:seconds*RATE*2]


def episode(root, n, intro, ending, numbered=True):
    path = root / "Example (2023)" / f"Example (2023) - S01E{n:02d}.mkv"
    path.parent.mkdir(exist_ok=True)
    data = bytearray(sequence(n, 180))
    if numbered:
        for start, duration, seed in [(intro,24,52), (ending,27,84)]:
            data[start*RATE*2:(start+duration)*RATE*2] = sequence(seed,duration)
    args = ["ffmpeg","-v","error","-y","-f","lavfi","-i","color=black:s=160x90:r=2:d=180",
            "-f","s16le","-ar",str(RATE),"-ac","1","-i","pipe:0"]
    if n == 1:
        meta = root / "chapter.txt"
        meta.write_text(";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=12000\nEND=35000\ntitle=Opening credits\n")
        args += ["-f","ffmetadata","-i",meta,"-map_metadata","2","-map_chapters","2"]
    sp.run([*args,"-map","0:v","-map","1:a","-c:v","libx264","-c:a","flac",path],
           input=data,check=True,timeout=20)
    return path


def test(server, sql, folder):
    episode(folder,1,11,142)
    second=episode(folder,2,16,139)
    episode(folder,3,0,0,False)
    library=call(server,"add","shows","tv",folder)
    call(server,"scan","shows")
    episodes={x["number"]:x["id"] for x in call(server,"items","shows") if x["kind"]=="episode"}
    assert len(episodes)==3
    secret=secrets.token_urlsafe(24)
    sp.run([server.binary,"user","add","owner","--admin","--password-stdin"],
           input=secret+"\n",text=True,check=True,env=server.env)
    server.cli("user","grant","owner","shows")
    with server.run("serve") as url:
        api=API(url)
        api.login(dict(username="owner",password=secret))
        def source(n):
            return api.fetch("/v1/items/"+episodes[n])["sources"][0]
        route="/v1/admin/libraries/"+library+"/markers"
        assert source(1)["markers"]==[dict(kind="intro",origin="chapter",start_ms=12000,end_ms=35000)]
        assert not source(2)["markers"]
        job=api.fetch(route,"POST",code=202)["job_id"]
        assert json.loads(server.cli("library","markers","shows"))["job_id"]==job
        def completed(job):
            progress=api.fetch("/v1/admin/jobs/"+str(job))
            assert progress["state"] not in ("retryable","discarded"), progress
            return progress if progress["state"]=="completed" else None
        with server.run("worker"):
            progress=eventually(lambda:completed(job))
            print("Opening and closing matches",source(1)["markers"],source(2)["markers"],source(3)["markers"])
            assert progress["marker_processed"]==3 and progress["marker_failed"]==0 and progress["marker_reused"]==0
            assert len(source(1)["markers"])==2 and source(1)["markers"][0]["origin"]=="chapter"
            details=source(2)
            intro,credits=details["markers"]
            assert intro["origin"]=="chromaprint" and intro["kind"]=="intro" and credits["kind"]=="credits"
            assert abs(intro["start_ms"]-16000)<2500 and abs(intro["end_ms"]-40000)<2500
            assert abs(credits["start_ms"]-139000)<2500 and abs(credits["end_ms"]-166000)<2500
            assert credits["end_ms"]<168500 and not source(3)["markers"]
            session=api.fetch("/v1/files/"+details["id"]+"/playback","POST",{"containers":["mkv"],"audio_codecs":["flac"]},201)
            assert session["markers"]==details["markers"]
            api.fetch("/v1/playback/"+session["id"],"DELETE",code=204)
            again=api.fetch(route,"POST",code=202)["job_id"]
            assert eventually(lambda:completed(again))["marker_reused"]==3
            second.unlink()
            call(server,"scan","shows")
            assert [m["origin"] for m in source(1)["markers"]]==["chapter"]
            assert sql("SELECT count(*) FROM episode_signature")=="3"
        print("Markers · chapter priority, offsets, post-credit scene, caching and removed partner passed")


if __name__=="__main__":
    with postgres() as (base,sql), tempfile.TemporaryDirectory() as root:
        s=Service("heya",base+"/postgres")
        s.cli("migrate")
        test(s,sql,Path(root))

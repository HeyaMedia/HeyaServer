"""Exercise file identity, local accounts, authenticated media delivery and rescan triggers."""
import json
from pathlib import Path
import secrets
import shutil
import subprocess as sp
import sys
import tempfile
from urllib import error, request
import zipfile

from library import DATA, call
from acceptance import Service, eventually, postgres

def account(server, name, library):
    secret = secrets.token_urlsafe(24)
    sp.run([server.binary, "user", "add", name, "--password-stdin"], input=secret+"\n",
           text=True, env=server.env, check=True, timeout=15)
    server.cli("user", "grant", name, library)
    return dict(username=name, password=secret)


class API:
    def __init__(self, base):
        self.base = base
        self.auth = {}

    def fetch(self, path, method="GET", body=None, code=200, **headers):
        if body is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(body).encode()
        req = request.Request(self.base+path, method=method, data=body, headers={**self.auth, **headers})
        try:
            response = request.urlopen(req, timeout=10)
        except error.HTTPError as e:
            response = e
        with response as r:
            assert r.status == code, (path.split("?")[0], r.status, code)
            assert "no-store" in r.headers["Cache-Control"]
            data = r.read()
            if "application/json" in r.headers.get("Content-Type",""):
                return json.loads(data)
            return data, r.headers

    def login(self, credentials):
        token = self.fetch("/v1/sessions", "POST", credentials)["token"]
        self.auth = {"Authorization": "Bearer " + token}


def playback(server, db, tmp):
    movies = tmp / "Films"
    movies.mkdir()
    original = movies / "Local Feature (2022).mp4"
    source = DATA / "media/video/res/test-480p.mp4"
    shutil.copyfile(source, original)
    poster = DATA / "library/movies/Alien (1979)/poster.jpg"
    shutil.copyfile(poster, movies / "Local Feature (2022)-poster.jpg")
    (movies / "Other (2023).mp4").write_bytes(b"fixture\n")
    call(server, "add", "films", "movies", movies)
    assert call(server, "scan", "films", "--verify")["decode_checks"] == 1
    assert call(server, "scan", "films", "--verify")["decode_checks"] == 0
    credentials = account(server, "alice", "films")
    second = account(server, "bob", "reading")
    with server.run("serve") as url:
        guest, alice, bob = API(url), API(url), API(url)
        guest.fetch("/v1/libraries", code=401)
        guest.fetch("/v1/sessions", "POST", dict(username="alice",password="incorrect"), code=401)
        alice.login(credentials)
        bob.login(second)
        assert [l["name"] for l in alice.fetch("/v1/libraries")] == ["films"]
        assert not bob.fetch("/v1/items?q=feature")
        item = alice.fetch("/v1/items?q=feature")[0]
        path = "/v1/items/"+item["id"]
        bob.fetch(path, code=404)
        detail = alice.fetch(path)
        assert str(tmp) not in json.dumps(detail)
        file = detail["sources"][0]
        assert file["available"] and file["probe"]["sample_decoded"]
        assert any(s["codec_name"]=="h264" for s in file["probe"]["streams"])
        fid = file["id"]
        artwork = item["poster"]
        assert artwork.startswith("/v1/files/") and "/artwork?v=" in artwork
        guest.fetch(artwork, code=401)
        bob.fetch(artwork, code=404)
        image, headers = alice.fetch(artwork)
        assert headers["Content-Type"] == "image/jpeg" and image == poster.read_bytes()
        alice.fetch("/v1/files/"+fid+"/artwork", code=404)
        flat = alice.fetch("/v1/items?flat=true&limit=200")
        card = next(row for row in flat if row["id"] == item["id"])
        assert card["poster"] == artwork and card["files"][0]["id"] == fid
        assert "path" not in card["files"][0] and str(tmp) not in json.dumps(flat)
        assert not bob.fetch("/v1/items?flat=true&q=feature")
        # A large inventory can publish this file before its first ffprobe.
        db("UPDATE library_file SET probe='{\"pending\":true}' WHERE id='"+fid+"'")
        plan = "/v1/files/" + fid + "/plan"
        bob.fetch(plan,"POST",{"preset":"native"},code=404)
        assert db("SELECT probe->>'pending' FROM library_file WHERE id='"+fid+"'")=="true"
        assert alice.fetch(plan,"POST",{"preset":"native"})["duration_ms"] > 0
        assert db("SELECT probe->>'inspector' FROM library_file WHERE id='"+fid+"'")=="2"
        alice.fetch(path+"/watched","PUT",dict(finished=True),code=204)
        assert alice.fetch(path)["item"]["finished"]
        bob.fetch(path+"/watched","PUT",dict(finished=False),code=404)
        alice.fetch(path+"/watched","PUT",dict(finished=False),code=204)
        assert not alice.fetch(path)["item"]["finished"]
        content = "/v1/files/" + fid + "/content"
        ticket = "/v1/files/" + fid + "/ticket"
        guest.fetch(content, code=401)
        bob.fetch(content, code=404)
        bob.fetch(ticket, "POST", code=404)
        expected = source.read_bytes()
        data, headers = alice.fetch(content, "HEAD")
        assert not data and int(headers["Content-Length"]) == len(expected)
        assert alice.fetch(content)[0] == expected
        data, headers = alice.fetch(content, Range="bytes=1024-2047", code=206)
        assert data == expected[1024:2048] and headers["Content-Range"] == f"bytes 1024-2047/{len(expected)}"
        alice.fetch(content, Range="bytes=999999999-", code=416)
        grant = alice.fetch(ticket,"POST")["url"]
        assert guest.fetch(grant, Range="bytes=-16", code=206)[0] == expected[-16:]
        guest.fetch(grant.replace(fid,item["id"]), code=404)
        if shutil.which("ffmpeg"):
            status = sp.run(["ffmpeg","-v","error","-nostdin","-ss","35","-i",url+grant,
                             "-frames:v","1","-f","null","-"], capture_output=True, timeout=15)
            assert status.returncode == 0
            print("FFmpeg · seek and decode over the HTTP ticket")
        if shutil.which("mpv"):
            status = sp.run(["mpv","--no-config","--vo=null","--ao=null","--frames=3",
                             "--start=20","--no-ytdl",url+grant], capture_output=True, timeout=15)
            assert status.returncode == 0
            print("mpv · native playback over the HTTP ticket")
        pos = dict(position=35678,unit="ms")
        alice.fetch(path+"/progress", "PUT", pos, code=204)
        alice.fetch(path+"/progress", "PUT", dict(position=7,unit="page"), code=400)
        bob.fetch(path+"/progress", "PUT", pos, code=404)
        assert alice.fetch("/v1/items?continuing=true")[0]["position"] == 35678
        server.cli("user","grant","bob","films")
        assert bob.fetch(path)["item"]["position"] is None
        server.cli("user","revoke","bob","films")
        bob.fetch(path, code=404)

        renamed = movies / "Renamed (2022).mp4"
        original.rename(renamed)
        guest.fetch(grant,code=409)
        assert call(server,"scan","films")["moved"] == 1
        updated = alice.fetch(path)
        assert updated["item"]["position"] == 35678 and updated["item"]["title"] == "Renamed"
        assert updated["sources"][0]["id"] == fid
        other = tmp / "replacement.mp4"
        shutil.copyfile(source, other)
        other.replace(renamed)
        alice.fetch(content, code=409)
        assert call(server,"scan","films")["replaced"] == 1
        alice.fetch(content, code=404)
        fresh = alice.fetch(path)["sources"][0]["id"]
        assert fresh != fid
        ticket = ticket.replace(fid,fresh)
        grant = alice.fetch(ticket,"POST")["url"]
        server.cli("user","revoke","alice","films")
        alice.fetch(artwork, code=404)
        guest.fetch(grant,code=404)
        server.cli("user","grant","alice","films")
        guest.fetch(grant,code=404)
        grant = alice.fetch(ticket,"POST")["url"]
        alice.fetch("/v1/sessions/current","DELETE",code=204)
        guest.fetch(grant,code=404)
        alice.fetch(path,code=401)
        server.cli("user","disable","bob")
        bob.fetch("/v1/libraries",code=401)
        assert db("SELECT count(*) FROM login_session") == "0"
    print("Accounts, grants, range requests, ticket revocation, progress, moves and replacements passed")


def reading(server, db, tmp):
    root = tmp / "Reading"
    root.mkdir()
    for path in (DATA / "media/books").iterdir():
        shutil.copyfile(path, root/path.name)
    (root/"Notes.txt").write_text("Plain text\n")
    (root/"Broken.epub").write_bytes(b"bad")
    (root/"Broken.pdf").write_bytes(b"%PDF-1.6\nbroken")
    (root/"Bad.cbz").write_bytes(b"bad")
    (root/"Sample.fb2").write_text("<FictionBook><book-title>Example</book-title><body><section/></body></FictionBook>")
    with zipfile.ZipFile(root/"Comic.cbz","w") as archive:
        archive.writestr("ComicInfo.xml","<ComicInfo><Title>Series</Title><Writer>Artist</Writer><Number>8</Number></ComicInfo>")
        archive.writestr("001.png",bytes.fromhex("89504e470d0a1a0a0000000d4948445200000040000000800806000000"))
    with zipfile.ZipFile(root/"Spine.epub","w") as archive:
        archive.writestr("META-INF/container.xml",'<container><rootfile full-path="OPS/package.opf"/></container>')
        archive.writestr("OPS/package.opf", '<package><manifest>'
            '<item id="b" media-type="application/xhtml+xml" href="B.xhtml"/>'
            '<item id="a" media-type="application/xhtml+xml" href="../A%20B.xhtml"/>'
            '</manifest><spine><itemref idref="a"/><itemref idref="b"/></spine></package>')
        archive.writestr("A B.xhtml","<html><body>Hi&nbsp;世界!</body></html>")
        archive.writestr("OPS/B.xhtml","<html><body>Second</body></html>")
    call(server,"add","reading","books",root)
    result = call(server,"scan","reading")
    assert result["invalid_media"] == 3, result
    files = {f["path"]: f for f in call(server,"files","reading")}
    probes = {path: f["probe"] for path, f in files.items()}
    assert probes["test.pdf"]["pages"] > 0 and probes["test.pdf"]["first_page_points"][0]>0
    assert probes["test.epub"]["sections"] == 1 and probes["test.epub"]["title"] == "Test Book"
    assert probes["Spine.epub"]["spine"] == [{"href":"A B.xhtml","chars":7},{"href":"OPS/B.xhtml","chars":7}]
    assert probes["Comic.cbz"]["issue"]=="8" and probes["Comic.cbz"]["first_page_pixels"]==[64,128]
    assert probes["Notes.txt"]["characters"]==11 and probes["Sample.fb2"]["sections"]==1
    assert call(server,"scan","reading")["probes"] == 0
    credentials = account(server, "reader", "reading")
    with server.run("serve") as url:
        reader = API(url)
        reader.login(credentials)
        rows = reader.fetch("/v1/browse?view=library&group=books")["items"]
        selected = {row["reader"]["file_id"]: row for row in rows if row.get("reader")}
        assert set(selected) == {files[p]["id"] for p in ("test.epub", "test.pdf", "Comic.cbz", "Spine.epub")}
        for path in ("test.epub", "test.pdf", "Comic.cbz", "Spine.epub"):
            file_id = files[path]["id"]
            row = selected[file_id]
            assert row["reader"] == {"file_id": file_id, "format": probes[path]["reader"]}
            detail = reader.fetch("/v1/items/" + row["id"])["item"]
            assert detail["reader"] == row["reader"] and detail["pages"] == probes[path].get("pages")
            assert "spine" not in json.dumps(row)
        epub, pdf = files["Spine.epub"]["id"], files["test.pdf"]["id"]
        book = selected[epub]["id"]
        route = "/v1/items/" + book
        db(f"INSERT INTO media_source VALUES ('{book}','{pdf}',99)")
        assert reader.fetch(route)["item"]["reader"]["file_id"] == epub
        db(f"UPDATE library_file SET size_bytes=268435457 WHERE id='{epub}'")
        fallback = reader.fetch(route)["item"]
        assert fallback["reader"] == selected[pdf]["reader"] and fallback["pages"] == probes["test.pdf"]["pages"]
        db(f"""UPDATE library_file SET probe=probe||'{{"encrypted":true}}' WHERE id='{pdf}'""")
        assert "reader" not in reader.fetch(route)["item"]
        db(f"UPDATE library_file SET size_bytes=268435456 WHERE id='{epub}'")
        assert reader.fetch(route)["item"]["reader"]["file_id"] == epub
        server.cli("user", "revoke", "reader", "reading")
        reader.fetch(route, code=404)
        reader.fetch("/v1/sessions/current", "DELETE", code=204)
    print("PDF, EPUB, CBZ, FB2, text, malformed documents, reader selection and source fallback passed")


def automation(server, db, tmp):
    folder = tmp/"events"
    folder.mkdir()
    (folder/"Alpha (2005).mkv").touch()
    call(server,"add","events","movies",folder)
    server.cli("library","configure","events","--watch","true","--scheduled","true")
    def count():
        return int(db("SELECT count(*) FROM media_item i JOIN library l ON l.id=i.library_id WHERE l.name='events' AND i.available"))
    with server.run("worker"):
        eventually(lambda: count()==1)
        for i in range(10):
            (folder/f"Beta {i} (2012).mkv").touch()
        eventually(lambda: count()==11)
    server.cli("library","configure","events","--watch","false")
    (folder/"Gamma (2024).mkv").touch()
    db("UPDATE task_schedule SET next_run = now() WHERE name='library_scan'")
    server.cli("cron","once")
    with server.run("worker"):
        eventually(lambda: count()==12)
    assert db("SELECT count(*) FROM river_job WHERE kind='library_scan' AND state='completed'") == "3"
    print("Opt-in native filesystem events, burst coalescing and scheduled recovery passed")


def lyrics(server, db, tmp):
    root = tmp / "Lyrics"
    folder = root / "Singer" / "Album"
    folder.mkdir(parents=True)
    audio = folder / "01 - Song.flac"
    shutil.copyfile(DATA / "media/audio/sine.flac", audio)
    lrc = audio.with_suffix(".LRC")
    lrc.write_text("[ar:Singer]\n[00:02.30][00:00.01]Verse\n[00:01.100]Chorus\n[offset:100]")
    (folder / "02 - Other.lrc").write_text("Wrong song")
    call(server, "add", "lyrics", "music", root)
    call(server, "scan", "lyrics")
    key = db("SELECT i.id FROM media_item i JOIN library l ON l.id=i.library_id WHERE l.name='lyrics' AND i.kind='track'")
    route = f"/v1/items/{key}/lyrics"
    credentials = account(server, "singer", "lyrics")
    with server.run("serve") as url:
        api = API(url)
        api.fetch(route, code=401)
        api.login(credentials)
        assert api.fetch(f"/v1/items/{key}")["item"]["has_lyrics"]
        assert api.fetch(route) == [dict(at_ms=0,text="Verse"), dict(at_ms=1000,text="Chorus"), dict(at_ms=2200,text="Verse")]
        lrc.write_text("A completely new song.")
        api.fetch(route, code=409)
        call(server, "scan", "lyrics")
        assert api.fetch(route) == [dict(at_ms=None,text="A completely new song.")]
        server.cli("user", "revoke", "singer", "lyrics")
        api.fetch(route, code=404)
        server.cli("user", "grant", "singer", "lyrics")
        lrc.unlink()
        call(server, "scan", "lyrics")
        api.fetch(route, code=404)
        assert not api.fetch(f"/v1/items/{key}")["item"].get("has_lyrics")
        # No client or provider needs the text before opening the lyrics panel.
        sp.run(["ffmpeg","-v","error","-nostdin","-y","-f","lavfi","-i","sine=duration=1:sample_rate=96000",
                "-c:a","flac","-sample_fmt","s32","-metadata","lyrics=[00:00.40]Embedded verse",
                "-metadata","composer=Test composer","-metadata","R128_TRACK_GAIN=-1536",
                "-metadata","REPLAYGAIN_ALBUM_PEAK=0.923","-metadata","ISRC=ZZAAA2400001",
                "-metadata","TIDAL_TRACK_ID=123","-metadata","account_id=private-account",
                "-metadata","COMMENT=private-comment",audio],check=True)
        call(server, "scan", "lyrics")
        key = db("SELECT i.id FROM media_item i JOIN library l ON l.id=i.library_id WHERE l.name='lyrics' AND i.kind='track' AND i.available")
        route = f"/v1/items/{key}/lyrics"
        details = api.fetch(f"/v1/items/{key}")
        assert details["item"]["has_lyrics"]
        assert all(x not in json.dumps(details) for x in ["Embedded verse","private-account","private-comment"])
        probe=details["sources"][0]["probe"]
        tags=probe["music"]["tags"]
        assert tags["composer"]==["Test composer"] and tags["isrc"]==["ZZAAA2400001"]
        assert tags["r128_track_gain"]==["-1536"] and tags["replaygain_album_peak"]==["0.923"]
        assert tags["tidal_track_id"]==["123"]
        assert probe["streams"][0]["bits_per_raw_sample"]=="24"
        assert details["item"]["quality"]=="FLAC 24/96"
        album = api.fetch("/v1/items/"+details["item"]["parent_id"])
        assert album["item"]["quality"]=="FLAC 24/96"
        assert api.fetch(route)==[dict(at_ms=400,text="Embedded verse")]
        lrc.write_text("Sidecar wins")
        call(server, "scan", "lyrics")
        assert api.fetch(route)==[dict(at_ms=None,text="Sidecar wins")]
        server.cli("user", "revoke", "singer", "lyrics")
        api.fetch(route, code=404)
        api.fetch("/v1/sessions/current", "DELETE", code=204)
    print("Lyrics · timing, file stamps, plain text, revocation and removed sidecars passed")


if __name__ == "__main__":
    with postgres() as (base, execute), tempfile.TemporaryDirectory() as folder:
        service = Service("heya",base+"/postgres")
        service.cli("migrate")
        workspace = Path(folder)
        lyrics(service, execute, workspace)
        reading(service, execute, workspace)
        playback(service, execute, workspace)
        automation(service, execute, workspace)

"""Check item artwork on a disposable PostgreSQL instance and HTTPS provider."""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import ssl
import struct
import subprocess
import tempfile
from threading import Thread
from time import sleep
from urllib import error, request
from urllib.parse import urlparse
from uuid import uuid4
from zipfile import ZipFile
import zlib

from library import DATA, call
from client import API, account
from acceptance import Service, eventually, postgres

PHOTO = (DATA / "library/movies/Blade Runner (1982)/backdrop.jpg").read_bytes()


def png(width, height):
    def chunk(name, data):
        return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))

    row = b"\x00" + b"\xeb\x4c\x20\x80" * width
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(row * height)) + chunk(b"IEND", b""))


def mp3(cover, **tags):
    """Replace a fixture's ID3 tag with text frames and a front cover."""
    audio = (DATA / "media/audio/sine.mp3").read_bytes()
    if audio[:3] == b"ID3":
        audio = audio[10 + sum(b << 7 * (3 - i) for i, b in enumerate(audio[6:10])):]
    frames = [(name, b"\x00" + value.encode()) for name, value in tags.items()]
    frames.append(("APIC", b"\x00image/png\x00\x03\x00" + cover))
    body = b"".join(name.encode() + struct.pack(">I", len(data)) + b"\x00\x00" + data
                     for name, data in frames)
    return b"ID3\x03\x00\x00" + bytes(len(body) >> s & 0x7F for s in (21, 14, 7, 0)) + body + audio


def folder(parent, item):
    """Find an item folder by its short ID suffix."""
    found = [p for p in parent.iterdir() if p.is_dir() and p.name.endswith(f"[{item[:8]}]")]
    assert len(found) == 1, (parent, item, found)
    return found[0]


def webp(data):
    """Return the dimensions, alpha flag and codec without an image package."""
    assert data[:4] == b"RIFF" and data[8:12] == b"WEBP"
    image = None
    offset = 12
    while offset < len(data):
        name, length = struct.unpack_from("<4sI", data, offset)
        first = offset + 8
        offset = first + length + (length % 2)
        if name == b"VP8L":
            assert data[first] == 0x2F
            bits = int.from_bytes(data[first + 1:first + 5], "little")
            image = ((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1, bool(bits & (1 << 28)), name)
        elif name == b"VP8 ":
            assert data[first + 3:first + 6] == b"\x9d\x01\x2a"
            width, height = struct.unpack_from("<HH", data, first + 6)
            image = (width & 0x3FFF, height & 0x3FFF, False, name)
    assert image is not None
    return image


@contextmanager
def provider(directory):
    ca = directory / "ca.pem"
    ca_key = directory / "ca.key"
    cert = directory / "provider.pem"
    key = directory / "provider.key"
    csr = directory / "provider.csr"
    config = directory / "provider.ext"
    config.write_text("subjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\n")
    subprocess.run([
        "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=Heya Artwork Fixture Root", "-keyout", str(ca_key), "-out", str(ca),
    ], check=True, capture_output=True)
    subprocess.run([
        "openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes",
        "-subj", "/CN=127.0.0.1", "-keyout", str(key), "-out", str(csr),
    ], check=True, capture_output=True)
    subprocess.run([
        "openssl", "x509", "-req", "-in", str(csr), "-CA", str(ca), "-CAkey", str(ca_key),
        "-CAcreateserial", "-days", "1", "-extfile", str(config), "-out", str(cert),
    ], check=True, capture_output=True)
    calls = Counter()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            assert self.headers.get("Authorization") is None
            calls[self.path] += 1
            if self.path.endswith("/redirect.jpg"):
                self.send_response(302)
                self.send_header("Location", f"https://127.0.0.1:{self.server.server_port}/hidden")
                self.end_headers()
                return
            assert self.path.endswith(("/photo.jpg", "/backdrop.jpg")), self.path
            sleep(0.05)
            self.send_response(200)
            self.send_header("Content-Type", "image/jpeg")
            self.send_header("Content-Length", str(len(PHOTO)))
            self.end_headers()
            self.wfile.write(PHOTO)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(cert, key)
        server.socket = ctx.wrap_socket(server.socket, server_side=True)
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield dict(HEYA_ARTWORK_TEST_ORIGIN=f"https://127.0.0.1:{server.server_port}",
                       HEYA_ARTWORK_TEST_CA=str(ca)), calls
        finally:
            server.shutdown()
            thread.join()


def setup(server, sql, directory):
    movies = directory / "Movies"
    movies.mkdir()
    for name in ("Provider", "Text"):
        folder = movies / name
        folder.mkdir()
        shutil.copyfile(DATA / "media/video/res/test-480p.mp4", folder / f"{name} (2020).mp4")
    (movies / "Text/poster.jpg").write_bytes(b"POSTER")
    (movies / "Provider/logo.png").write_bytes(png(200, 80))
    (movies / "Provider/Provider (2020)-thumb.png").write_bytes(png(180, 90))
    call(server, "add", "films", "movies", movies)
    call(server, "scan", "films")

    books = directory / "Books"
    books.mkdir()
    with ZipFile(books / "Embedded.epub", "w") as epub:
        epub.writestr("META-INF/container.xml", '<container><rootfiles><rootfile full-path="OEBPS/book.opf"/></rootfiles></container>')
        epub.writestr("OEBPS/book.opf", '<package version="3.0"><metadata><title>Embedded</title></metadata><manifest>'
                      '<item id="cover" href="cover%20art.png" media-type="image/png" properties="cover-image"/>'
                      '<item id="page" href="page.xhtml" media-type="application/xhtml+xml"/>'
                      '</manifest><spine><itemref idref="page"/></spine></package>')
        epub.writestr("OEBPS/cover art.png", png(250, 375))
        epub.writestr("OEBPS/page.xhtml", "<html><body>Fixture</body></html>")
    call(server, "add", "books", "books", books)
    call(server, "scan", "books")

    album = directory / "Music/Fixture Band/Shared Cover"
    album.mkdir(parents=True)
    for number, title in enumerate(("One", "Two"), 1):
        (album / f"0{number} {title}.mp3").write_bytes(mp3(
            png(300, 300), TPE1="Fixture Band", TPE2="Fixture Band", TALB="Shared Cover",
            TIT2=title, TRCK=str(number), TYER="2001"))
    call(server, "add", "songs", "music", directory / "Music")
    call(server, "scan", "songs")

    provider_id = sql("SELECT id FROM media_item WHERE title='Provider'")
    text_id = sql("SELECT id FROM media_item WHERE title='Text'")
    book_id = sql("SELECT id FROM media_item WHERE kind='book'")
    assert len(provider_id) == len(text_id) == len(book_id) == 36
    remote = json.dumps({"record": {"artwork": [
        {"source": "tmdb", "category": "poster", "path": "/photo.jpg"},
        {"source": "tmdb", "category": "backdrop", "path": "/backdrop.jpg"},
        {"source": "tmdb", "category": "still", "path": "/redirect.jpg"},
    ]}})
    entity = uuid4()
    sql(f"""INSERT INTO metadata_snapshot(entity_id,language,edition,wanted)
            VALUES ('{entity}','en','{remote}',false);
            INSERT INTO metadata_item(local_id,intent,original,payload,state,entity_id,language)
            VALUES ('{provider_id}',gen_random_uuid(),'{{}}','{{}}','ready','{entity}','en');""")
    alice = account(server, "artwork", "films")
    server.cli("user", "grant", "artwork", "books")
    server.cli("user", "grant", "artwork", "songs")
    bob = account(server, "reader", "books")
    return (provider_id, text_id, book_id), alice, bob


def check(url, code=200, auth=None, **headers):
    assert urlparse(url).port not in (3070, 3071)
    req = request.Request(url, headers={**(auth or {}), **headers})
    try:
        res = request.urlopen(req, timeout=15)
    except error.HTTPError as failure:
        res = failure
    with res:
        data = res.read()
        assert res.status == code, (url, res.status, data[:150])
        return data, res.headers


def downloads(calls, name):
    return sum(count for path, count in calls.items() if path.endswith(name))


def verify(server, sql, art, ids, alice, bob, calls):
    movie, text, book = ids
    with server.run("serve") as url:
        assert urlparse(url).port not in (3070, 3071)
        path = f"{url}/v1/items/{movie}/artwork/"
        user = API(url)
        user.login(alice)
        photo, _ = check(path + "backdrop", auth=user.auth)
        assert webp(photo)[:2] == (1280, 720)
        print(f"1280px backdrop · {len(photo)} bytes ({webp(photo)[3].decode().strip()})", flush=True)
        assert len(photo) < 280_000 and webp(photo)[3] == b"VP8 "

        spec = json.loads(check(url + "/openapi.json")[0])
        route = spec["paths"]["/v1/items/{id}/artwork/{role}"]["get"]
        assert {"id", "role", "w", "v"} <= {p["name"] for p in route["parameters"]}
        assert "image/webp" in route["responses"]["200"]["content"]
        assert {"200", "304", "400", "404"} <= route["responses"].keys()

        other = API(url)
        other.login(bob)
        check(path + "poster", 401)
        hidden = check(path + "poster", 404, other.auth)[0]
        assert hidden == check(f"{url}/v1/items/{uuid4()}/artwork/poster", 404, other.auth)[0]
        assert json.loads(check(path + "invalid", 400, user.auth)[0])["code"] == "invalid_input"
        assert json.loads(check(path + "poster?url=https://example.com/image.jpg", 400, user.auth)[0])["code"] == "invalid_input"

        rev = sha256(b"poster\nhttps://image.tmdb.org/t/p/w342/photo.jpg").hexdigest()[:12]
        poster = path + f"poster?w=235&v={rev}"
        with ThreadPoolExecutor(4) as threads:
            results = list(threads.map(lambda _: check(poster, auth=user.auth), range(4)))
        small, headers = results[0]
        assert all(data == small for data, _ in results) and calls["/t/p/original/photo.jpg"] == 1
        assert webp(small)[:2] == (240, 135)
        assert headers["Content-Type"] == "image/webp"
        assert headers["Cache-Control"] == "private, max-age=604800, immutable"
        assert headers["Vary"] == "Authorization"
        tag = '"' + sha256(small).hexdigest() + '"'
        assert headers["ETag"] == tag
        body, cached = check(poster, 304, user.auth, **{"If-None-Match": '"stale", W/' + tag})
        assert body == b"" and cached["ETag"] == tag and cached["Vary"] == "Authorization"
        assert check(path + "poster?w=240&v=old", auth=user.auth)[1]["Cache-Control"] == "private, max-age=604800"

        assert json.loads(check(f"{url}/v1/items/{text}/artwork/poster", 404, user.auth)[0])["code"] == "artwork_missing"
        assert webp(check(path + "logo", auth=user.auth)[0]) == (200, 80, True, b"VP8L")
        assert webp(check(path + "still", auth=user.auth)[0]) == (180, 90, True, b"VP8L")
        # The download tries the original first, then smaller sizes down to the listed one.
        assert [calls[f"/t/p/{size}/redirect.jpg"] for size in ("original", "w1280", "w780")] == [1, 1, 1]
        assert not calls["/hidden"]
        check(path + "still", auth=user.auth)
        assert downloads(calls, "/redirect.jpg") == 3, "failed provider should be cached"

        cover = f"{url}/v1/items/{book}/artwork/cover?w=160"
        assert webp(check(cover, auth=user.auth)[0]) == (160, 240, True, b"VP8L")
        print("Authentication, grants, OpenAPI, provider sizing, single-flight, ETag, redirect rejection, sidecars and EPUB passed", flush=True)

        images = {width: check(path + f"poster?w={width}", auth=user.auth)[0] for width in (160, 240, 320)}
        assert downloads(calls, "/photo.jpg") == 1, "new widths should use the stored original"
        item = art / f"movies/Provider (2020) [{movie[:8]}]"
        assert (item / "poster.jpg").read_bytes() == (item / "backdrop.jpg").read_bytes() == PHOTO
        manifest = json.loads((item / "manifest.json").read_text())
        assert manifest["id"] == movie and manifest["art"]["poster"]["file"] == "poster.jpg"
        assert manifest["art"]["poster"]["source"] == "https://image.tmdb.org/t/p/w342/photo.jpg"
        assert (item / "sizes/poster-240.webp").read_bytes() == small == images[240]
        assert (item / "sizes/backdrop-1280.webp").read_bytes() == photo
        assert "file" not in manifest["art"]["logo"] and not (item / "logo.png").exists()
        assert (item / "sizes/logo-640.webp").is_file() and (item / "sizes/still-640.webp").is_file()
        assert (folder(art / "books", book) / "cover.png").read_bytes() == png(250, 375)

        sql(f"""UPDATE metadata_snapshot s
                SET edition=jsonb_set(s.edition,'{{record,title}}','"Renamed: Movie?"')
                FROM metadata_item m WHERE m.local_id='{movie}'
                AND s.entity_id=m.entity_id AND s.language=m.language""")
        assert webp(check(path + "poster?w=480", auth=user.auth)[0])[0] == 480
        renamed = art / f"movies/Renamed Movie (2020) [{movie[:8]}]"
        assert not item.exists() and (renamed / "sizes/poster-480.webp").is_file()
        assert downloads(calls, "/photo.jpg") == 1
        print("Readable originals, one download per source, sidecars in place and lazy renames passed", flush=True)
        tracks(url, user, sql, art)
        return images


def tracks(url, user, sql, art):
    album = sql("SELECT id FROM media_item WHERE kind='album'")
    artist = sql("SELECT id FROM media_item WHERE kind='artist'")
    one, two = sql("SELECT id FROM media_item WHERE kind='track' ORDER BY number").split()

    def cover(item):
        return check(f"{url}/v1/items/{item}/artwork/cover?w=160", auth=user.auth)[0]

    # Ask for a track first so the album has to take over its original.
    first = cover(two)
    assert cover(album) == first == cover(one)
    place = folder(folder(art / "music", artist), album)
    assert sorted(p.name for p in place.iterdir() if p.is_file()) == ["cover.png", "manifest.json"]
    assert (place / "cover.png").read_bytes() == png(300, 300)
    manifest = json.loads((place / "manifest.json").read_text())
    assert manifest["id"] == album and manifest["art"][f"cover [{two[:8]}]"]["same"] == "cover"
    assert [p.name for p in (place / "sizes").iterdir()] == ["cover-160.webp"]
    tags = (f"[{one[:8]}]", f"[{two[:8]}]")
    assert not any(p.name.endswith(tags) for p in (art / "music").rglob("*"))
    print("Tracks share the album folder and one stored original", flush=True)


def cleanup(server, sql, art, movie):
    gone = uuid4()
    stale = art / f"movies/Gone (1999) [{gone.hex[:8]}]"
    stale.mkdir()
    (stale / "manifest.json").write_text(json.dumps({"id": str(gone)}))
    (stale / "poster.jpg").write_bytes(b"stale")
    legacy = art / ("0" * 64)
    legacy.write_bytes(b"flat preview")
    sql(f"""UPDATE metadata_snapshot s
            SET edition=jsonb_set(s.edition,'{{record,title}}','"Swept Title"')
            FROM metadata_item m WHERE m.local_id='{movie}'
            AND s.entity_id=m.entity_id AND s.language=m.language""")

    def state():
        return next(s for s in json.loads(server.cli("cron", "list")) if s["name"] == "cleanup")["state"]

    server.cli("cron", "run", "cleanup")
    with server.run("worker"):
        eventually(lambda: state() == "completed")
    assert not stale.exists() and not legacy.exists()
    swept = folder(art / "movies", movie)
    assert swept.name == f"Swept Title (2020) [{movie[:8]}]" and (swept / "poster.jpg").is_file()
    print("Cleanup removed deleted items and old previews and renamed a retitled folder", flush=True)


def eviction(server, cache, movie, alice, images):
    a, b, c = images.values()
    limit = max(len(a) + len(b), len(a) + len(c), len(b) + len(c))
    server.env.update(HEYA_DATA_DIR=str(cache), HEYA_ARTWORK_CACHE_BYTES=str(limit))
    with server.run("serve") as url:
        user = API(url)
        user.login(alice)
        path = f"{url}/v1/items/{movie}/artwork/poster?w="
        for width in (160, 240, 160, 320):
            assert check(path + str(width), auth=user.auth)[0] == images[width]
        item = folder(cache / "artwork/movies", movie)
        files = list((item / "sizes").iterdir())
        assert len(files) == 2 and sum(file.stat().st_size for file in files) <= limit
        assert {file.read_bytes() for file in files} == {a, c}
        assert (item / "poster.jpg").read_bytes() == PHOTO
    print(f"Disk LRU retained the recently accessed sizes within {limit} bytes", flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, postgres() as (base, sql):
        directory = Path(tmp)
        with provider(directory) as (settings, calls):
            server = Service("heya", base + "/postgres", HEYA_DATA_DIR=str(directory / "data"), **settings)
            server.cli("migrate")
            ids, alice, bob = setup(server, sql, directory)
            images = verify(server, sql, directory / "data/artwork", ids, alice, bob, calls)
            cleanup(server, sql, directory / "data/artwork", ids[0])
            eviction(server, directory / "bounded", ids[0], alice, images)

"""Verify server-selected reading positions with generated media and two devices."""
from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import subprocess
import tempfile
from zipfile import ZipFile

from artwork import png
from client import API, account
from library import Service, call, postgres


LONG_BOOK = 213


def audio(path, length, *, title=None, manifest=None):
    args = ["ffmpeg", "-v", "error", "-nostdin", "-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono"]
    if manifest:
        args += ["-f", "ffmetadata", "-i", manifest, "-map_chapters", "1"]
    if title:
        args += ["-metadata", f"title={title}"]
    subprocess.run(args + ["-t", str(length), "-c:a", "aac", path], check=True)


def make_audio(root):
    long = root / "Long Story"
    long.mkdir(parents=True)
    tags = root.parent / "chapters.txt"
    tags.write_text(";FFMETADATA1\n" + "".join(
        f"[CHAPTER]\nTIMEBASE=1/1000\nSTART={n*1000}\nEND={(n+1)*1000}\ntitle=Section {n+1}\n"
        for n in range(LONG_BOOK)
    ))
    audio(long / "Long Story.m4b", LONG_BOOK, manifest=tags)
    multipart = root / "Separately Spoken"
    multipart.mkdir()
    audio(multipart / "Chapter 01.m4a", 3, title="Part One")
    audio(multipart / "Chapter 02.m4a", 4, title="Part Two")


def make_pdf(path):
    objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 500] >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 500] >>",
    ]
    data = b"%PDF-1.7\n"
    offsets = []
    for index, content in enumerate(objects, 1):
        offsets.append(len(data))
        data += f"{index} 0 obj\n{content}\nendobj\n".encode()
    xref = len(data)
    data += b"xref\n0 5\n0000000000 65535 f \n"
    data += "".join(f"{offset:010d} 00000 n \n" for offset in offsets).encode()
    data += f"trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    path.write_bytes(data)


def make_documents(root):
    root.mkdir()
    make_pdf(root / "Printed.pdf")
    with ZipFile(root / "Graphic.cbz", "w") as archive:
        for page in range(1, 4):
            archive.writestr(f"{page:03}.png", png(32, 48))
    with ZipFile(root / "Letters.epub", "w") as archive:
        archive.writestr("META-INF/container.xml", '<container><rootfile full-path="OPS/package.opf"/></container>')
        archive.writestr("OPS/package.opf", '<package><manifest>'
            '<item id="a" media-type="application/xhtml+xml" href="First%20Page.xhtml"/>'
            '<item id="b" media-type="application/xhtml+xml" href="Next.xhtml"/>'
            '</manifest><spine><itemref idref="a"/><itemref idref="b"/></spine></package>')
        archive.writestr("OPS/First Page.xhtml", "<html><body>First</body></html>")
        archive.writestr("OPS/Next.xhtml", "<html><body>Longer text for the remaining section.</body></html>")


def route(item):
    return f"/v1/items/{item}"


def detail(api, item):
    return api.fetch(route(item))["item"]


def shelf(api):
    return api.fetch("/v1/browse?view=home")["shelves"]["continuing"]


def observe(api, item, position, unit, **fields):
    return api.fetch(route(item) + "/progress?return_item=true", "PUT",
                     dict(position=position, unit=unit, **fields))


def chapters(api, book, query=""):
    return api.fetch(route(book) + "/chapters" + query)


def watched(api, book, finished, **fields):
    return api.fetch(route(book) + "/watched?return_item=true", "PUT", dict(finished=finished, **fields))


def undo(api, book, receipt, code=200):
    return api.fetch(route(book) + "/watched/undo", "POST", {"undo": receipt}, code=code)


def audiobook(sql, player, remote, other, long, standalone):
    first = chapters(remote, long)
    assert first["total"] == LONG_BOOK and first["next_offset"] == 50
    c1, c2 = first["items"][:2]
    assert c1["number"] == 1 and c1["title"] == "Section 1" and c1["start_ms"] == 0
    assert c2["file_id"] == c1["file_id"] != c1["id"] and c2["id"] != c1["id"]
    assert c2["start_ms"] == c2["duration_ms"] == 1000
    assert detail(remote, long)["next"]["id"] == c1["id"]
    beyond = chapters(remote, long, "?offset=200&limit=2")
    c201, c202 = beyond["items"]
    assert c201["number"] == 201 and beyond["next_offset"] == 202
    assert chapters(remote, long, "?offset=213") == dict(items=[], total=LONG_BOOK, next_offset=None)
    assert len(chapters(remote, long, "?limit=999")["items"]) == 200
    first_file, second_file = chapters(remote, standalone)["items"]
    assert first_file["id"] == first_file["file_id"] and first_file["title"] == "Part One"
    assert second_file["id"] == second_file["file_id"] and second_file["start_ms"] == 0
    # Empty JSON is the migration default for accounts with a pre-existing position.
    sql(f"""INSERT INTO media_progress(account_id,item_id,position,unit,finished,updated_at)
           SELECT id,'{standalone}',1200,'ms',false,'2020-01-01' FROM account WHERE username='reader'""")
    assert chapters(remote, standalone)["items"][0]["resume_position"] == 1200
    assert detail(remote, standalone)["next"]["position"] == 1200
    assert observe(player, standalone, 3500, "ms")["next"]["id"] == second_file["id"]
    assert detail(remote, standalone)["next"]["position"] == 500
    assert observe(player, standalone, 3500, "ms", finished=True)["finished"]
    assert detail(remote, standalone)["next"]["id"] == first_file["id"]

    played = observe(player, long, 800, "ms", chapter_id=c1["id"])
    assert played["next"]["position"] == played["position"] == 800
    assert played["started_count"] == 1 and played["watched_count"] == 0
    assert abs(played["progress_fraction"] - 0.8 / LONG_BOOK) < 1e-8
    assert detail(other, long)["next"]["position"] == 0
    assert long in shelf(remote) and long not in shelf(other)
    stale = observe(remote, long, 350, "ms", chapter_id=c1["id"], observed_at="2020-01-01T00:00:00Z")
    assert stale["next"]["position"] == 800
    sql(f"""UPDATE library_file SET probe=jsonb_set(jsonb_set(probe,'{{chapters,0,start_time}}',
           '"0.100"'),'{{chapters,0,tags,title}}','"Retagged"') WHERE id='{c1["file_id"]}'""")
    retagged = chapters(remote, long, "?limit=1")["items"][0]
    assert (retagged["id"], retagged["title"], retagged["resume_position"]) == (c1["id"], "Retagged", 700)
    assert detail(remote, long)["next"]["start_ms"] == 100

    # A missing chapter source cannot be written through another audiobook.
    player.fetch(route(standalone) + "/progress", "PUT",
                 dict(position=10, unit="ms", chapter_id=c1["id"]), code=404)
    step = observe(player, long, 900, "ms", chapter_id=c1["id"], finished=True)
    assert step["watched_count"] == 1 and not step["finished"] and step["next"]["id"] == c2["id"]
    step = observe(remote, long, 1000, "ms", chapter_id=c201["id"], finished=True)
    assert step["next"]["id"] == c202["id"] and step["position"] == 200900
    assert next(item for item in remote.fetch(f"/v1/browse?view=detail&id={long}")["items"]
                if item["id"] == long)["next"] == step["next"]
    assert long in shelf(remote)
    remote.fetch(route(long) + "/continue", "PUT", {"hidden": True}, code=204)
    assert long not in shelf(player) and detail(remote, long)["next"]["id"] == c202["id"]
    row = observe(player, long, 450, "ms", chapter_id=c202["id"])
    assert row["next"]["position"] == 450 and long in shelf(remote)

    # A queue saved on another device can mix books and refer to chapters
    # outside the first page. Only the requested chapters travel over the wire.
    requested = [c202["id"], second_file["id"], c201["id"], c202["id"]]
    restored = remote.fetch("/v1/browse/resolve", "POST", {"ids": requested})
    assert restored["shelves"]["results"] == requested
    assert {item["id"] for item in restored["items"]} == {long, standalone}
    assert all("files" not in item for item in restored["items"])
    records = {chapter["id"]: chapter for chapter in restored["chapters"]}
    assert len(restored["chapters"]) == 3 and set(records) == set(requested)
    resumed = records[c202["id"]]
    assert resumed == dict(c202, kind="chapter", parent_id=long, resume_position=450, progress_fraction=0.45)
    assert records[c201["id"]]["finished"] and records[second_file["id"]]["parent_id"] == standalone
    isolated = other.fetch("/v1/browse/resolve", "POST", {"ids": [c202["id"]]})
    assert isolated["chapters"][0]["resume_position"] == 0
    remote.fetch("/v1/browse/resolve", "POST", {"ids": [c1["id"]] * 101}, code=400)

    targeted = watched(player, long, True, chapter_id=c202["id"])
    assert targeted["changed"] == 1 and targeted["next"]["number"] == 203
    assert undo(other, long, targeted["undo"]) == {"restored": 0, "skipped": 0}
    assert undo(remote, long, targeted["undo"]) == {"restored": 1, "skipped": 0}
    assert detail(player, long)["next"]["position"] == 450
    bulk = watched(player, long, True)
    assert bulk["changed"] == LONG_BOOK - 2 and bulk["finished"]
    assert bulk["next"]["id"] == c1["id"] and bulk["next"]["position"] == 0
    assert long not in shelf(remote)
    observe(remote, long, 610, "ms", chapter_id=c202["id"])
    assert undo(player, long, bulk["undo"]) == {"restored": LONG_BOOK - 3, "skipped": 1}
    assert undo(player, long, bulk["undo"]) == {"restored": 0, "skipped": 0}
    resumed = detail(remote, long)
    assert resumed["next"]["id"] == c202["id"] and resumed["next"]["position"] == 610
    assert resumed["watched_count"] == 2 and not resumed["finished"]
    assert detail(other, long)["watched_count"] == 0
    return watched(player, long, False)["undo"]


def documents(sql, player, remote, other, ids, files):
    epub, pdf, cbz = (ids[title] for title in ("Letters", "Printed", "Graphic"))
    epub_file = files["Letters.epub"]["id"]
    pdf_file = files["Printed.pdf"]["id"]
    locator = {"href": "OPS/First Page.xhtml", "progression": 0.4}
    fresh = detail(remote, epub)
    assert fresh["reader"] == {"file_id": epub_file, "format": "epub"}
    assert fresh.get("locator") is None
    first = observe(player, epub, 0, "chapter", locator=locator)
    assert first["position"] == 0 and first["locator"] == locator and first["watch_state"] == "in_progress"
    weights = [section["chars"] for section in files["Letters.epub"]["probe"]["spine"]]
    assert abs(first["progress_fraction"] - weights[0] * 0.4 / sum(weights)) < 1e-8
    assert detail(remote, epub)["locator"] == locator and detail(other, epub).get("locator") is None
    assert epub in shelf(remote) and epub not in shelf(other)
    assert [row["id"] for row in remote.fetch("/v1/items?kind=book&continuing=true")] == [epub]
    page = remote.fetch("/v1/browse?view=library&group=books&filter=in_progress&sort=progress")
    assert page["shelves"]["results"] == [epub]
    assert page["items"][0]["locator"] == locator and "spine" not in json.dumps(page)
    remote.fetch(route(epub) + "/continue", "PUT", {"hidden": True}, code=204)
    assert epub not in shelf(player) and detail(player, epub)["locator"] == locator
    stale = observe(remote, epub, 0, "chapter", locator={**locator, "progression": 0.1},
                    observed_at=(datetime.now(timezone.utc) - timedelta(days=1)).isoformat())
    assert stale["locator"] == locator and stale["continue_hidden"]
    for position, unit, bad in [
        (0, "chapter", {"href": "OPS/First%20Page.xhtml", "progression": 0.5}),
        (0, "chapter", {"href": "../First Page.xhtml", "progression": 0.5}),
        (0, "chapter", {**locator, "progression": 1.1}),
        (1, "chapter", locator),
        (0, "page", None),
        (2, "chapter", None),
    ]:
        player.fetch(route(epub) + "/progress", "PUT", dict(position=position, unit=unit, locator=bad), code=400)
    second = observe(remote, epub, 1, "chapter", locator={"href": "OPS/Next.xhtml", "progression": 0.25})
    assert abs(second["progress_fraction"] - (weights[0] + weights[1] * 0.25) / sum(weights)) < 1e-8
    assert epub in shelf(player)

    sql(f"INSERT INTO media_source VALUES ('{epub}','{pdf_file}',99)")
    sql(f"UPDATE library_file SET retired=true WHERE id='{epub_file}'")
    fallback = detail(player, epub)
    assert fallback["reader"] == {"file_id": pdf_file, "format": "pdf"}
    assert fallback.get("locator") is None and fallback["position"] == 0
    player.fetch(route(epub) + "/progress", "PUT", dict(position=1, unit="chapter", file_id=epub_file,
                 locator=second["locator"]), code=404)
    sql(f"UPDATE library_file SET retired=false WHERE id='{epub_file}'")
    assert detail(remote, epub)["locator"] == second["locator"]

    for item, name, total in ((pdf, "pdf", 2), (cbz, "cbz", 3)):
        assert detail(remote, item)["reader"]["format"] == name
        assert detail(remote, item)["position"] == 0 and detail(remote, item)["pages"] == total
        opened = observe(player, item, 1, "page")
        assert opened["progress_fraction"] == 1 / total and detail(remote, item)["position"] == 1
        player.fetch(route(item) + "/progress", "PUT", dict(position=total + 1, unit="page"), code=400)
        assert observe(remote, item, total, "page", finished=True)["finished"]
        assert item not in shelf(player) and detail(player, item)["resume_position"] == 0


def exercise(server, sql, folder):
    spoken, reading = folder / "spoken", folder / "reading"
    make_audio(spoken)
    make_documents(reading)
    for root, kind in ((spoken, "audiobooks"), (reading, "books")):
        call(server, "add", root.name, kind, root)
        scan = call(server, "scan", root.name)
        assert scan["invalid_media"] == 0, scan
    ids = dict(line.split("|") for line in sql("SELECT title,id FROM media_item").splitlines())
    files = {f["path"]: f for f in call(server, "files", "reading")}
    credentials = account(server, "reader", "spoken")
    server.cli("user", "grant", "reader", "reading")
    stranger = account(server, "other-reader", "spoken")
    server.cli("user", "grant", "other-reader", "reading")
    with server.run("serve") as url:
        player, remote, other = API(url), API(url), API(url)
        player.login(credentials)
        remote.login(credentials)
        other.login(stranger)
        long, standalone = ids["Long Story"], ids["Separately Spoken"]
        receipt = audiobook(sql, player, remote, other, long, standalone)
        documents(sql, player, remote, other, ids, files)
        server.cli("user", "revoke", "reader", "spoken")
        remote.fetch(route(long) + "/chapters", code=404)
        remote.fetch(route(long) + "/progress", "PUT", dict(position=0, unit="ms"), code=404)
        remote.fetch(route(long) + "/watched", "PUT", dict(finished=True), code=404)
        undo(remote, long, receipt, code=404)
        server.cli("user", "revoke", "reader", "reading")
        remote.fetch(route(ids["Letters"]), code=404)
        remote.fetch(route(ids["Letters"]) + "/progress", "PUT", dict(position=0, unit="chapter"), code=404)
        assert not shelf(remote)
    print("Reading · embedded and standalone chapters, long pages, Undo, two devices, EPUB, PDF, CBZ and grants passed")


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as folder:
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        exercise(server, sql, Path(folder))

"""Exercise dashboard scoping, recommendations and UUID-based navigation."""
from pathlib import Path
import tempfile
from urllib.parse import urlencode

from client import API, account
from library import Service, call, postgres
from reading import make_audio, make_documents, observe


def read(api, query, code=200):
    return api.fetch("/v1/browse?" + urlencode({k: v for k, v in query.items() if v is not None}), code=code)


def dashboard(api, group, library=None):
    page = read(api, dict(view="dashboard", group=group, library_id=library))
    data = page["dashboard"]
    assert data["group"] == group and data["library_id"] == library
    visible = {i["id"] for i in page["items"]}
    for row in data["sections"]:
        members = page["shelves"][row["shelf"]]
        assert members and len(members) <= min(24, row["total"]) and set(members) <= visible
        if row["more"]:
            results = read(api, row["more"])
            assert results["total"] == row["total"], (row, results["total"])
            assert results["shelves"]["results"][:len(members)] == members
    return page


def run(server, sql, folder):
    make_audio(folder / "spoken")
    make_documents(folder / "books")
    kinds = {"Library": "movies", "Foreign": "movies", "hidden": "movies", "Anime": "anime",
             "TV": "tv", "spoken": "audiobooks", "books": "books"}
    ids = {}
    for name, kind in kinds.items():
        path = folder / name
        path.mkdir(exist_ok=True)
        call(server, "add", name, kind, path)
        if name in ("books", "spoken"):
            call(server, "scan", name)
        ids[name] = sql(f"SELECT id FROM library WHERE name='{name}'")
    owner = account(server, "first", "Library")
    guest = account(server, "second", "Foreign")
    for name in kinds:
        if name not in ("hidden", "Library"):
            server.cli("user", "grant", "first", name)
    sql(f"""INSERT INTO media_item(id,library_id,key,title,kind,ids)
        SELECT md5('film'||n)::uuid,'{ids["Library"]}','film'||n,'Film '||n,'movie','{{}}'
          FROM generate_series(1,35) n;
        INSERT INTO media_item(id,library_id,key,title,kind,ids)
        VALUES (md5('more')::uuid,'{ids["Foreign"]}','more','One more','movie','{{}}'),
               (md5('private')::uuid,'{ids["hidden"]}','private','Private','movie','{{}}'),
               (md5('anime')::uuid,'{ids["Anime"]}','anime','Animation','anime','{{}}'),
               (md5('tv')::uuid,'{ids["TV"]}','tv','Drama','tv','{{}}');
        INSERT INTO media_item(id,library_id,key,title,kind,parent_id,number,ids)
        VALUES (md5('s')::uuid,'{ids["TV"]}','s','Season 1','season',md5('tv')::uuid,1,'{{}}'),
               (md5('e1')::uuid,'{ids["TV"]}','e1','Episode 1','episode',md5('s')::uuid,1,'{{}}'),
               (md5('e2')::uuid,'{ids["TV"]}','e2','Episode 2','episode',md5('s')::uuid,2,'{{}}'),
               (md5('sp')::uuid,'{ids["Anime"]}','sp','Specials','season',md5('anime')::uuid,0,'{{}}'),
               (md5('special')::uuid,'{ids["Anime"]}','special','Special','episode',md5('sp')::uuid,1,'{{}}');
        UPDATE browse_item SET collection_id='set-1',collection_name='One set',genres=ARRAY['Drama'],rating=8.5
          WHERE id IN (md5('more')::uuid,md5('film1')::uuid,md5('private')::uuid);
        INSERT INTO media_progress(account_id,item_id,position,unit,finished,updated_at)
        SELECT a.id,i.id,3000,'ms',i.key='e1',now()-CASE WHEN i.kind='episode' THEN interval '2 days' ELSE interval '1 minute' END
          FROM media_item i CROSS JOIN account a WHERE a.username='first'
          AND (i.library_id='{ids["Library"]}' OR i.key='e1');""")
    keys = dict(r.split("|") for r in sql("SELECT key,id FROM media_item").splitlines())
    with server.run("serve") as url:
        api, other = API(url), API(url)
        read(api, dict(view="dashboard", group="movies"), 401)
        api.login(owner)
        other.login(guest)
        read(api, dict(view="dashboard", group="music"), 400)
        for lib in ("hidden", "Anime"):
            read(api, dict(view="dashboard", group="movies", library_id=ids[lib]), 404)
        assert dashboard(other, "tv")["dashboard"]["empty"] == "no_grants"
        assert not dashboard(other, "movies")["dashboard"]["summary"]["in_progress"]
        home = api.fetch("/v1/browse?view=home")
        assert len(home["shelves"]["continuing"]) == 24 and keys["e2"] not in home["shelves"]["continuing"]
        films = dashboard(api, "movies")
        assert films["dashboard"]["summary"]["titles"] == 36
        assert films["dashboard"]["summary"]["in_progress"] == 35
        assert films["shelves"]["suggested"] == [keys["more"]]
        assert len(films["shelves"]["recent"]) == 16 and len(films["shelves"][ids["Library"]]) == 12
        assert films["shelves"][ids["Foreign"]] == [keys["more"]]
        assert keys["private"] not in {i["id"] for i in films["items"]}
        assert read(api, films["dashboard"]["roulette"])["shelves"]["results"] == [keys["more"]]
        assert dashboard(api, "movies", ids["Library"])["dashboard"]["roulette"] is None
        collection, = films["dashboard"]["collections"]
        assert collection["count"] == 2 and collection["name"] == "One set"
        assert collection["cover_item_id"] in films["shelves"]["collections"]
        assert set(read(api, collection["more"])["shelves"]["results"]) == {keys["film1"], keys["more"]}
        before = films["revision"]
        api.fetch("/v1/profile/saved", "PATCH", dict(revision="0", set={keys["more"]: True}))
        saved = dashboard(api, "movies")
        assert saved["revision"]["content"] != before["content"]
        assert saved["shelves"]["saved"] == [keys["more"]]
        tv = dashboard(api, "tv")
        assert tv["dashboard"]["summary"]["titles"] == 2 and tv["dashboard"]["summary"]["episodes"] == 3
        assert tv["shelves"]["watching"] == [keys["e2"]]
        assert {keys["tv"], keys["s"], keys["e2"]} <= {i["id"] for i in tv["items"]}
        assert read(api, tv["dashboard"]["roulette"])["shelves"]["results"] == [keys["anime"]]
        sql("INSERT INTO media_progress(account_id,item_id,position,unit,finished) "
            "SELECT id,md5('special')::uuid,1,'ms',false FROM account WHERE username='first'")
        assert dashboard(api, "tv")["dashboard"]["roulette"] is None
        assert read(api, tv["dashboard"]["roulette"])["shelves"]["results"] == []
        books = dashboard(api, "books")
        assert books["dashboard"]["summary"]["titles"] == 3
        assert books["dashboard"]["summary"]["audiobooks"] == 2
        book = next(i["id"] for i in books["items"] if i["title"] == "Printed")
        audio = books["shelves"]["audiobooks"][0]
        observe(api, book, 1, "page")
        observe(api, audio, 300, "ms")
        ongoing = dashboard(api, "books")
        assert ongoing["shelves"]["reading"] == [book] and ongoing["shelves"]["listening"] == [audio]
        assert ongoing["dashboard"]["summary"]["in_progress"] == 2
        server.cli("user", "revoke", "first", "Foreign")
        after = dashboard(api, "movies")
        assert keys["more"] not in {i["id"] for i in after["items"]}
        assert after["dashboard"]["summary"]["saved"] == 0
        assert after["dashboard"]["collections"][0]["count"] == 1
        read(api, dict(view="dashboard", group="movies", library_id=ids["Foreign"]), 404)
    print("Dashboard scope, independent Continue, library links, collections, history, Roulette and revocation passed")


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as root:
        service = Service("heya", base + "/postgres")
        service.cli("migrate")
        run(service, sql, Path(root))

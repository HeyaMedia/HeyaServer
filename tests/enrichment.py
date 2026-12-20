"""Exercise scan-to-metadata handoff with both binaries and only local HTTP providers."""
import json
from pathlib import Path
import tempfile

from library import call
from catalog import Api, Stub, Service, postgres, eventually


def exchange(server, metadata, api, stub, db, upstream, root):
    (root/"First (2020)").mkdir()
    first = root/"First (2020)"/"First (2020) - S01E01.mkv"
    first.touch()
    nfo = first.parent / "tvshow.nfo"
    nfo.write_text("<tvshow><tvmazeid>299</tvmazeid></tvshow>")
    stub.routes["/shows/299"] = {"id": 299, "name": "First published"}
    call(server, "add", "shows", "tv", root)
    server.cli("library","configure","shows","--enrich","true")
    call(server,"scan","shows")
    # An ID alone does not establish that the NFO belongs to this series.
    assert db("SELECT count(*) FROM media_item WHERE ids ? 'tvmaze'") == "0"
    assert db("SELECT count(*) FROM metadata_item WHERE original#>'{evidence,ids}' ? 'tvmaze'") == "0"
    nfo.write_text("<tvshow><title>First</title><year>2020</year><tvmazeid>299</tvmazeid></tvshow>")
    call(server,"scan","shows")
    items = call(server,"items","shows")
    series = next(e["id"] for e in items if e["kind"]=="tv")
    def cached():
        return json.loads(server.cli("metadata","cached",series))
    def sync():
        return json.loads(server.cli("metadata","sync"))

    assert cached()["state"]=="queued"
    assert str(root) not in db("SELECT payload FROM metadata_item")
    assert db("SELECT count(*) FROM metadata_item")=="1"
    server.cli("metadata","edit",series,'{"title":"Local override"}')
    assert sync()["submitted"]==1
    assert cached()["state"]=="pending"
    with metadata.run("worker"):
        def ready():
            sync()
            return cached()["snapshot"]
        edition=eventually(ready)
        assert edition["record"]["title"]=="First published", edition
        stub.routes["/shows/299"]={"id":299,"name":"New edition"}
        upstream("UPDATE source_record SET fresh_until=now() WHERE provider='tvmaze' AND external='299'")
        api.wait(api.post("/v1/catalog/"+cached()["entity_id"]+"/ensure",code=202))
        sync()
        assert cached()["snapshot"]["record"]["title"]=="New edition"
        prior=cached()["intent"]
        assert db("SELECT checked_at IS NOT NULL FROM metadata_snapshot")=="t"
        def refresh():
            return json.loads(server.cli("metadata","refresh","shows"))["queued"]
        assert refresh()==1 and refresh()==0
        assert sync()["reads"]==1 and not cached()["refresh_pending"]
        assert cached()["snapshot"]["record"]["title"]=="New edition"
        server.cli("library","configure","shows","--refresh-metadata","true")
        def scheduled():
            server.cli("cron","run","metadata_refresh")
            with server.run("worker"):
                def finished():
                    return db("SELECT outcome FROM task_run WHERE name='metadata_refresh' ORDER BY job_id DESC LIMIT 1")=="completed"
                eventually(finished)
            return db("SELECT affected FROM task_run WHERE name='metadata_refresh' ORDER BY job_id DESC LIMIT 1")
        assert scheduled()=="0"
        db("UPDATE metadata_snapshot SET checked_at=now()-interval '8 days'")
        assert scheduled()=="1"
        assert not cached()["refresh_pending"] or sync()["reads"]==1
        assert scheduled()=="0"
        db("UPDATE metadata_snapshot SET wanted=true,due=now()+interval '1 hour',attempts=4")
        assert refresh()==0 and db("SELECT due>now() AND attempts=4 FROM metadata_snapshot")=="t"
        db("UPDATE metadata_snapshot SET wanted=false,error_code='unknown',checked_at=NULL")
        assert scheduled()=="0" and refresh()==1
        assert sync()["reads"]==1
        server.cli("library","configure","shows","--enrich","false")
        server.cli("metadata","refresh","shows",success=False)
        db("UPDATE metadata_snapshot SET wanted=true")
        assert sync()["reads"]==0 and cached()["refresh_pending"]
        server.cli("library","configure","shows","--enrich","true")
        assert sync()["reads"]==1
        print("Metadata · conditional refresh, queue coalescing, schedule, disabled libraries and backoff passed")
        (root/"First (2020)"/"First (2020) - S01E02.mkv").touch()
        call(server,"scan","shows")
        assert cached()["intent"]==prior and cached()["local_edits"]=={"title":"Local override"}
        assert sync()["submitted"]==0
    from client import API, account
    credentials = account(server, "viewer", "shows")
    with server.run("serve") as url:
        viewer = API(url)
        viewer.login(credentials)
        cards = viewer.fetch("/v1/items?flat=true&limit=200")
        card = next(row for row in cards if row["id"] == series)
        assert card["title"] == "Local override" and card["metadata_state"] == "ready"
        assert sum(row["kind"] == "episode" for row in cards) == 2
        assert not any("snapshot" in row or "evidence" in row for row in cards)
    server.cli("metadata","enqueue",series,'{"kind":"tv","ids":{"tvmaze":"321"}}',"--retry")
    corrected=cached()["intent"]
    (first.parent/"First (2020) - S01E03.mkv").touch()
    call(server,"scan","shows")
    assert cached()["intent"]==corrected
    nfo.write_text("<tvshow><title>First</title><year>2020</year><tvmazeid>300</tvmazeid></tvshow>")
    call(server,"scan","shows")
    assert cached()["intent"]!=corrected
    print("Scan · private receipt, catalogue update feed, stable binding and preserved local override passed")


if __name__ == "__main__":
    stub=Stub()
    with postgres() as (base, sql), stub.serve() as origin, tempfile.TemporaryDirectory() as folder:
        sql("CREATE DATABASE metadata")
        service = Service("heya-metadata",base+"/metadata",HEYA_METADATA_FIXTURE_ORIGIN=origin)
        service.cli("migrate")
        token=service.cli("client","add","scanner").strip()
        with service.run("serve") as url:
            server = Service("heya",base+"/postgres",HEYA_METADATA_URL=url,HEYA_METADATA_TOKEN=token)
            server.cli("migrate")
            exchange(server,service,Api(url,token),stub,sql,lambda s:sql(s,"metadata"),Path(folder))

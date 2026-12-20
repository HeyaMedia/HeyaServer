"""Exercise the same account on two devices against a disposable catalog."""
from pathlib import Path
import tempfile

from client import API, account
from library import call
from acceptance import Service, postgres


def exercise(server, sql, folder):
    call(server, "add", "shows", "tv", folder)
    first = account(server, "viewer", "shows")
    second = account(server, "other", "shows")
    lib = sql("SELECT id FROM library WHERE name='shows'")
    sql(f"""
        INSERT INTO media_item(id,library_id,key,title,kind,number,parent_id,ids)
        VALUES (md5('show')::uuid,'{lib}','show','The Show','tv',NULL,NULL,'{{}}'),
          (md5('specials')::uuid,'{lib}','specials','Specials','season',0,md5('show')::uuid,'{{}}'),
          (md5('special')::uuid,'{lib}','special','Special','episode',1,md5('specials')::uuid,'{{}}'),
          (md5('one')::uuid,'{lib}','one','Season One','season',1,md5('show')::uuid,'{{}}'),
          (md5('two')::uuid,'{lib}','two','Season Two','season',2,md5('show')::uuid,'{{}}');
        INSERT INTO media_item(id,library_id,key,title,kind,number,parent_id,ids)
          SELECT md5(n::text)::uuid,'{lib}',n::text,'Part '||n,'episode',
              CASE WHEN n<=201 THEN n ELSE n-201 END,
              md5(CASE WHEN n<=201 THEN 'one' ELSE 'two' END)::uuid,'{{}}'
          FROM generate_series(1,203) n;
        INSERT INTO library_file(id,library_id,path,class,size_bytes,modified_ns,stamp,revision,probe)
          SELECT id,'{lib}',key||'.mkv','primary',123,1,key,'',
             '{{"format":{{"duration":"100.000"}},"streams":[{{"codec_type":"video"}}]}}'
          FROM media_item WHERE kind='episode';
        INSERT INTO media_source SELECT id,id,0 FROM media_item WHERE kind='episode';
        UPDATE library_file SET probe=probe||'{{"chapters":[{{"tags":{{"title":"End Credits"}},
             "start_time":"80","end_time":"100"}}]}}'::jsonb WHERE path='202.mkv';
        UPDATE media_item SET available=false WHERE key='203';
    """)
    ids = dict(line.split("|") for line in sql("SELECT key,id FROM media_item").splitlines())
    with server.run("serve") as url:
        viewer, other, device = API(url), API(url), API(url)
        viewer.login(first)
        device.login(first)
        other.login(second)

        def route(key):
            return "/v1/items/" + ids[str(key)]

        def get(key, api=device):
            return api.fetch(route(key))["item"]

        def update(key, pos, **fields):
            return viewer.fetch(route(key)+"/progress?return_item=true", "PUT",
                                dict(position=pos, unit="ms", **fields))

        def toggle(key, finished):
            return viewer.fetch(route(key)+"/watched?return_item=true", "PUT", dict(finished=finished))

        def home():
            data = device.fetch("/v1/browse?view=home")
            return data["shelves"]["continuing"], data["totals"].get("in_progress_tv", 0)

        def detail(key, api=device):
            return api.fetch("/v1/browse?view=detail&id=" + ids[str(key)])["detail"]

        assert detail("show")["primary"] == dict(action="play", item_id=ids["1"], position_ms=0, season=1, number=1)
        assert detail("show")["sections"][0]["layout"] == "seasons"
        assert detail("specials")["next_id"] == ids["one"]
        assert detail("two")["previous_id"] == ids["one"] and detail("two")["next_id"] is None
        assert detail(201)["next_id"] == ids["202"]
        assert detail("two")["sections"][0]["total"] == 1
        assert get("show")["next"]["id"] == ids["1"]
        assert get("show")["playable"] and get("one")["next"]["playable"]
        assert get(201)["previous_id"] == ids["200"] and get(201)["next_id"] == ids["202"]
        assert not get(1).get("previous_id") and not get(202).get("next_id")
        # Skipping the first episode should leave the next one on deck.
        toggle(2, True)
        assert get("show")["next"]["id"] == ids["3"] and home() == ([ids["3"]], 1)
        toggle(2, False)
        assert get("show")["total_count"] == 202
        assert get("specials")["next"]["id"] == ids["special"]
        assert get(1)["season"] == 1
        assert update(201, 500)["resume_position"] == 0 and home() == ([], 0)
        played = update(201, 50000)
        assert played["progress_fraction"] == 0.5 and played["resume_position"] == 50000
        assert update(201, 50000)["progress_at"] == played["progress_at"]
        assert update(201, 12000, observed_at="2000-01-01T00:00:00Z")["position"] == 50000
        viewer.fetch(route(201)+"/progress", "PUT", dict(position=90000, unit="ms", file_id=ids["2"]), code=404)
        assert home() == ([ids["201"]], 1)
        assert get("show")["next"]["id"] == ids["201"]
        assert get("show", other)["watch_state"] == "unwatched"
        season = device.fetch("/v1/browse?view=detail&id="+ids["one"])
        assert ids["201"] not in season["shelves"]["children"]
        plan = season["detail"]
        assert plan["previous_id"] == ids["specials"] and plan["next_id"] == ids["two"]
        assert plan["primary"] == dict(action="resume", item_id=ids["201"], position_ms=50000, season=1, number=201)
        assert detail("show")["primary"] == plan["primary"] == detail(201)["primary"]
        assert detail("one", other)["primary"]["item_id"] == ids["1"]
        episodes, = plan["sections"]
        assert episodes["total"] == 201 and episodes["shelf"] == "children"
        assert episodes["more"] == dict(view="detail", id=ids["one"], offset=200, library_id=None)
        tail = device.fetch("/v1/browse?view=detail&id=" + ids["one"] + "&offset=200")
        assert tail["shelves"]["children"] == [ids["201"]] and tail["detail"]["sections"][0]["more"] is None
        row = next(r for r in season["items"] if r["id"] == ids["one"])
        assert row["next"]["number"] == 201 and row["next"]["position"] == 50000
        assert row["started_count"] == 1 and abs(row["progress_fraction"] - 0.5 / 201) < 1e-8
        assert update(201, 95000)["finished"]
        bulk = toggle("one", True)
        assert bulk["watch_state"]=="watched" and bulk["changed"]==200
        undo = {"undo":bulk["undo"]}
        restore = route("one")+"/watched/undo"
        assert other.fetch(restore, "POST", undo)=={"restored":0,"skipped":0}
        assert device.fetch(route("two")+"/watched/undo", "POST", undo)["restored"]==0
        update(2, 17000)
        assert device.fetch(restore, "POST", undo)=={"restored":199,"skipped":1}
        assert device.fetch(restore, "POST", undo)=={"restored":0,"skipped":0}
        assert get(2)["resume_position"]==17000 and get("one")["watched_count"]==1
        assert toggle("one", True)["watched_count"]==201
        show = get("show")
        assert show["watched_count"] == 201 and show["total_count"] == 202
        assert show["next"]["id"] == ids["202"] and show["next"]["season"] == 2
        assert home() == ([ids["202"]], 1)
        viewer.fetch(route(202)+"/continue", "PUT", {"hidden": True}, code=204)
        assert home() == ([], 0) and get("show")["continue_hidden"]
        assert not update(202, 79000)["finished"]
        assert home() == ([ids["202"]], 1)
        assert update(202, 80000)["finished"]
        assert get("show")["finished"] and not get("special")["finished"]
        assert detail("show")["primary"] == dict(action="replay", item_id=ids["1"], position_ms=0, season=1, number=1)
        assert home() == ([], 0)
        assert toggle("show", False)["watch_state"] == "unwatched"
        assert toggle("show", True)["progress_fraction"] == 1
        assert get(1)["resume_position"] == 0
        assert sql("SELECT count(*) FROM media_progress WHERE item_id=md5('203')::uuid") == "0"
        assert get("show", other)["watched_count"] == 0
        sql("UPDATE media_item SET available=false WHERE key IN ('specials','two')")
        long_show = device.fetch("/v1/browse?view=detail&id=" + ids["show"])
        assert long_show["detail"]["sections"][0]["layout"] == "seasons"
        assert long_show["shelves"]["previews"] == [ids["1"]]
        assert detail("one")["previous_id"] is None and detail("one")["next_id"] is None
        server.cli("user", "revoke", "viewer", "shows")
        device.fetch("/v1/browse?view=detail&id=" + ids["one"], code=404)
        device.fetch(route("show"), code=404)
        device.fetch(route("one")+"/watched", "PUT", {"finished": False}, code=404)
        assert home() == ([], 0)
    print("Progress · two devices, account isolation, stale writes, 201-episode season, specials, credits, Continue and grants passed")


if __name__ == "__main__":
    with postgres() as (base, sql), tempfile.TemporaryDirectory() as folder:
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        exercise(server, sql, Path(folder))

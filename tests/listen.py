"""Verify private radio and podcast routes against disposable PostgreSQL."""
import secrets
import subprocess
from uuid import uuid4

from client import API
from library import Service, postgres


def account(server, name):
    password = secrets.token_urlsafe(24)
    subprocess.run(
        [server.binary, "user", "add", name, "--password-stdin"],
        input=password + "\n", text=True, env=server.env, check=True, timeout=15,
    )
    return {"username": name, "password": password}


def radio(alice, bob, sql):
    empty = {"items": [], "next_offset": None}
    assert alice.fetch("/v1/radio") == empty
    inputs = {"title": "Station", "stream_url": "https://8.8.8.8/radio.mp3", "genre": "Talk"}
    # Literal IPs exercise the validation and persistence path without any DNS or HTTP call.
    station = alice.fetch("/v1/radio", "POST", inputs)
    id = station["id"]
    path = "/v1/radio/" + id
    assert station["stream_url"] == inputs["stream_url"] and not station["favorite"]
    assert bob.fetch("/v1/radio") == empty
    assert bob.fetch(path + "/favorite", "PUT", {"favorite": True}, code=404) == {"code": "not_found"}
    bob.fetch(path, "DELETE", code=404)
    assert alice.fetch(path + "/favorite", "PUT", {"favorite": True})["favorite"]
    assert alice.fetch("/v1/radio", "POST", inputs)["favorite"]
    assert alice.fetch("/v1/radio", "POST", inputs)["id"] == id
    assert bob.fetch("/v1/radio", "POST", inputs)["id"] != id
    for rejected in ("http://8.8.8.8/radio", "https://127.0.0.1/radio", "https://[::1]/radio"):
        assert alice.fetch("/v1/radio", "POST", {**inputs, "stream_url": rejected}, code=400) == {
            "code": "invalid_source_url",
        }
    sql("""
        INSERT INTO listen_radio(account_id,stream_url,title)
        SELECT id,'https://8.8.8.8/radio/'||n,'Station '||n
        FROM account CROSS JOIN generate_series(1,127) n WHERE username='alice'
    """)
    first = alice.fetch("/v1/radio?limit=1")
    assert first["items"][0]["id"] == id and first["next_offset"] == 1
    assert alice.fetch("/v1/radio?limit=0", code=400)["code"] == "invalid_page"
    assert alice.fetch("/v1/radio", "POST", {**inputs, "stream_url": "https://8.8.8.8/new.mp3"},
                       code=409)["code"] == "source_limit"
    assert alice.fetch("/v1/radio", "POST", inputs)["id"] == id
    alice.fetch(path, "DELETE", code=204)
    alice.fetch(path, "DELETE", code=404)


def podcast(alice, bob, sql):
    show, other = (str(uuid4()) for _ in range(2))
    newest, oldest, private_episode = (str(uuid4()) for _ in range(3))
    sql(f"""
        INSERT INTO listen_podcast(id,account_id,feed_url,title,publisher,summary)
        SELECT '{show}'::uuid,id,'https://8.8.8.8/feed.xml','Alice Feed','Fixture','A show'
        FROM account WHERE username='alice'
        UNION ALL
        SELECT '{other}'::uuid,id,'https://8.8.8.8/feed.xml','Bob Feed','Fixture','Another show'
        FROM account WHERE username='bob'
    """)
    sql(f"""
        INSERT INTO listen_episode(id,podcast_id,source_key,title,summary,published_at,duration_seconds,audio_url,ordinal)
        VALUES ('{newest}','{show}','new','Newest','Notes','2026-07-12T12:00Z',300,'https://8.8.8.8/new.mp3',0),
               ('{oldest}','{show}','old','Oldest','','2026-07-11T12:00Z',60,'https://8.8.8.8/old.mp3',1),
               ('{private_episode}','{other}','private','Private','','2026-07-10T12:00Z',80,'https://8.8.8.8/private.mp3',0)
    """)
    path = f"/v1/podcasts/{show}"
    assert [row["id"] for row in alice.fetch("/v1/podcasts")["items"]] == [show]
    assert [row["id"] for row in bob.fetch("/v1/podcasts")["items"]] == [other]
    for method, suffix, data in [
        ("GET", "/episodes", None), ("POST", "/refresh", None), ("DELETE", "", None),
        ("PUT", "/subscription", {"subscribed": False}),
        ("PUT", f"/episodes/{newest}/progress", {"position_ms": 1, "finished": False}),
    ]:
        assert bob.fetch(path + suffix, method, data, code=404)["code"] == "not_found"
    assert alice.fetch(path + "/episodes?offset=501", code=400)["code"] == "invalid_page"
    page = alice.fetch(path + "/episodes?limit=1")
    assert page["next_offset"] == 1 and page["items"][0]["id"] == newest
    assert page["items"][0]["progress"] is None
    bob.fetch(path,code=404)
    assert alice.fetch(path)["next_episode"] == page["items"][0]
    last = alice.fetch(path + "/episodes?limit=1&offset=1")
    assert last["next_offset"] is None and last["items"][0]["id"] == oldest
    play = path + f"/episodes/{newest}/progress"
    assert alice.fetch(play, "PUT", {"position_ms": -1, "finished": False}, code=400)["code"] == "invalid_progress"
    saved = alice.fetch(play, "PUT", {"position_ms": 125000, "finished": True})
    assert saved["position_ms"] == 125000 and saved["finished"] is True and saved["updated_at"]
    assert alice.fetch(path + "/episodes")["items"][0]["progress"] == saved
    alice.fetch(path + f"/episodes/{private_episode}/progress", "PUT", {"position_ms": 1, "finished": False}, code=404)
    # Include more than one page. Undo cannot overwrite a later position.
    sql(f"""INSERT INTO listen_episode(podcast_id,source_key,title,summary,audio_url,ordinal)
             SELECT '{show}',n::text,n::text,'','https://8.8.8.8/music.mp3',n+5 FROM generate_series(1,111) n""")
    bulk = path + "/played"
    bob.fetch(bulk, "PUT", {"finished":True}, code=404)
    result = alice.fetch(bulk+"?return_item=true", "PUT", {"finished":True})
    assert result["changed"] == 112 and result["total_count"] == 113
    assert result["watch_state"]=="watched" and result["watched_count"]==113 and result["next"] is None
    assert result["next_episode"] is None
    assert alice.fetch(path) == {k:v for k,v in result.items() if k not in ("changed","undo")}
    token = {"undo":result["undo"]}
    assert token["undo"]
    bob.fetch(bulk+"/undo", "POST", token, code=404)
    assert alice.fetch(bulk, "PUT", {"finished":True})=={"changed":0,"undo":None}
    alice.fetch(path+f"/episodes/{oldest}/progress","PUT",dict(position_ms=11000,finished=False))
    assert alice.fetch(bulk+"/undo","POST",token)=={"restored":111,"skipped":1}
    assert alice.fetch(bulk+"/undo","POST",token)=={"restored":0,"skipped":0}
    assert sql(f"SELECT position_ms FROM listen_episode WHERE id='{oldest}'")=="11000"
    result = alice.fetch(bulk+"?return_item=true","PUT",{"finished":False})
    assert result["changed"]==2 and result["watch_state"]=="unwatched"
    assert result["next"]==newest
    assert alice.fetch(bulk+"/undo","POST",{"undo":result["undo"]})["restored"]==2
    assert alice.fetch(path+"/episodes")["items"][0]["progress"]==saved
    deep=alice.fetch(path+"/episodes?offset=102&limit=1")["items"][0]
    later=path+"/episodes/"+deep["id"]+"/progress"
    deep["progress"]=alice.fetch(later,"PUT",dict(position_ms=21000,finished=False))
    state=alice.fetch(path)
    assert state["next_episode"]==deep and state["next"]==deep["id"]
    assert state["started_count"]==2 and state["watched_count"]==1
    assert state["watch_state"]=="in_progress"
    assert not alice.fetch(path + "/subscription", "PUT", {"subscribed": False})["subscribed"]
    existing = alice.fetch("/v1/podcasts", "POST", {"feed_url": "https://8.8.8.8/feed.xml"})
    assert existing["id"] == show and not existing["subscribed"]
    assert alice.fetch(path + "/refresh", "POST", code=429)["code"] == "feed_recently_fetched"
    assert alice.fetch("/v1/podcasts", "POST", {"feed_url": "https://localhost/feed"}, code=400)["code"] == "invalid_source_url"
    sql("""INSERT INTO listen_outbound(account_id,next_at)
           SELECT id,now()+interval '1 minute' FROM account WHERE username='alice'""")
    assert alice.fetch("/v1/podcasts", "POST", {"feed_url": "https://8.8.8.8/another-feed"},
                       code=429)["code"] == "feed_rate_limited"
    alice.fetch(path, "DELETE", code=204)
    alice.fetch(path + "/episodes", code=404)
    assert sql(f"SELECT count(*) FROM listen_episode WHERE podcast_id='{show}'") == "0"
    assert bob.fetch(f"/v1/podcasts/{other}/episodes")["items"][0]["id"] == private_episode


if __name__ == "__main__":
    with postgres() as (base, sql):
        server = Service("heya", base + "/postgres")
        server.cli("migrate")
        alice_credentials = account(server, "alice")
        bob_credentials = account(server, "bob")
        with server.run("serve") as url:
            guest, alice, bob = API(url), API(url), API(url)
            guest.fetch("/v1/radio", code=401)
            guest.fetch("/v1/podcasts", code=401)
            alice.login(alice_credentials)
            bob.login(bob_credentials)
            radio(alice, bob, sql)
            podcast(alice, bob, sql)
    print("Listen · session privacy, limits, paging, favorites, subscriptions, progress and deletion passed")

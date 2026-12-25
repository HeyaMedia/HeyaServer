#!/usr/bin/env python3
"""Check that the age limit of an account holds in every Jellyfin route. Run it through heya_server.py."""

import json
import os
import urllib.error
import urllib.parse
import urllib.request

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
APP = 'MediaBrowser Client="Infuse", Device="TV", DeviceId="1", Version="8"'
failed, token = [], None


def ask(path, body=None, method=None, **query):
    url = URL + path + ("?" + urllib.parse.urlencode(query) if query else "")
    headers = {"Authorization": APP + f', Token="{token}"'} if token else {}
    if body is not None and token is None and "Authenticate" in path:
        headers = {"Authorization": APP}
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(url, data, headers, method=method)
    try:
        answer = urllib.request.urlopen(request, timeout=30)
    except urllib.error.HTTPError as error:
        answer = error
    with answer:
        data = answer.read()
        text = data and "json" in (answer.headers.get("Content-Type") or "")
        return answer.status, json.loads(data) if text else data


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


def page(path="/Items", **query):
    answer = ask(path, **query)[1]
    return [item["Id"] for item in answer["Items"]], answer["TotalRecordCount"]


def children():
    return {view["Id"]: view["ChildCount"] for view in ask("/UserViews")[1]["Items"]}


token = ask("/Users/AuthenticateByName", {"Username": os.environ["JELLYFIN_USER"],
                                          "Pw": os.environ["JELLYFIN_PASSWORD"]})[1]["AccessToken"]
views = {view["CollectionType"]: view["Id"] for view in ask("/UserViews")[1]["Items"]}
films, shows = views["movies"], views["tvshows"]
every = page(parentId=films)[0]
film = ask("/Items", parentId=films, searchTerm="blue", recursive="true")[1]["Items"][0]["Id"]
other = next(one for one in every if one != film)
show = page(parentId=shows)[0][0]
season = ask(f"/Shows/{show}/Seasons")[1]["Items"][1]["Id"]
episode = page(parentId=season)[0][0]
sources = {one: ask(f"/Items/{one}/PlaybackInfo", {})[1]["MediaSources"][0] for one in (film, episode)}
sql(BOX, "INSERT INTO people(id,name) VALUES('00000000-0000-4000-8000-000000000001','Only There')")
sql(BOX, "INSERT INTO credits(entity_id,person_id,role) "
         f"VALUES('{film}','00000000-0000-4000-8000-000000000001','cast')")
people = [one["Id"] for one in ask(f"/Items/{film}")[1]["People"]]
expect("the person of the film", "00000000000040008000000000000001" in people, True)
expect("is found", page("/Persons", searchTerm="only there")[1], 1)
hidden = {film, show, season, episode}

# Names that only the closed titles have, and an episode that airs today.
for one, key, value in ((film, "genre", "Western"), (film, "studio", "Only Studio"),
                        (show, "network", "Only Network"), (film, "content_rating", "Only-18")):
    sql(BOX, "INSERT INTO entities_details(entity_id,key,ordinal,value) "
             f"VALUES('{one}','{key}',90,'{value}')")
sql(BOX, f"UPDATE entities SET year=1901 WHERE id='{film}'")
sql(BOX, f"UPDATE entities SET release_date=current_date WHERE id='{episode}'")
OWN = {"Western", "Only Studio", "Only Network", "Only-18", 1901}


def words():
    legacy, names = ask("/Items/Filters")[1], ask("/Items/Filters2")[1]["Genres"]
    found = set(legacy["Genres"]) | set(legacy["OfficialRatings"]) | set(legacy["Years"])
    for path in ("/Genres", "/Studios"):
        names = names + ask(path)[1]["Items"]
    return found | {one["Name"] for one in names}


expect("all names before the limit", OWN - words(), set())
expect("airs today", page("/Shows/Upcoming"), ([episode], 1))
expect("like another film", film in page(f"/Items/{other}/Similar")[0], True)

# Something to continue, before the limit. The first twentieth of a title does not count.
for one in (film, episode):
    report = {"ItemId": one, "PositionTicks": 200_000_000}
    expect("a report", ask("/Sessions/Playing/Stopped", report)[0], 204)
expect("both can go on", len(hidden & set(page("/UserItems/Resume")[0])), 2)

LISTS = {
    "films": dict(parentId=films),
    "all": dict(recursive="true"),
    "by ID": dict(ids=f"{film},{show},{season},{episode}"),
    "search": dict(searchTerm="blue", recursive="true"),
    "not watched": dict(isPlayed="false", recursive="true"),
    "episodes": dict(recursive="true", includeItemTypes="Episode"),
    "going on": dict(filters="IsResumable", recursive="true"),
}
SHUT = [f"/Items/{one}" for one in hidden] + [f"/Items/{one}/Images/Primary" for one in hidden] + [
    f"/Items?parentId={show}", f"/Items?parentId={season}", f"/Shows/{show}/Seasons",
    f"/Shows/{show}/Episodes", f"/MediaSegments/{film}", f"/Items/{film}/SpecialFeatures", f"/Videos/{film}/AdditionalParts",
    f"/Items/{film}/Similar", f"/Items/{episode}/Ancestors", f"/Items/{film}/Collections",
    f"/Items/{film}/ThemeSongs", f"/Items/{film}/ThemeMedia",
    f"/UserItems/{film}/UserData", f"/Videos/{film}/stream?static=true", f"/Items/{film}/Download",
    f"/Videos/{film}/stream?static=true&mediaSourceId={sources[film]['Id']}",
]


def closed(what):
    for name, query in LISTS.items():
        found, total = page(**query)
        expect(f"{what}: {name}", (hidden & set(found), total), (set(), len(found)))
    for path in SHUT:
        expect(f"{what}: {path}", ask(path)[0], 404)
    for path, body, method in ((f"/UserPlayedItems/{film}", {}, "POST"),
                               (f"/UserPlayedItems/{show}", {}, "POST"),
                               (f"/UserPlayedItems/{film}", None, "DELETE"),
                               (f"/UserFavoriteItems/{film}", {}, "POST"),
                               (f"/UserItems/{film}/UserData", {"Played": True}, "POST"),
                               (f"/Items/{film}/PlaybackInfo", {}, "POST"),
                               ("/Sessions/Playing", {"ItemId": film}, "POST"),
                               ("/Sessions/Playing/Progress",
                                {"ItemId": film, "PositionTicks": 30_000_000}, "POST")):
        expect(f"{what}: {method} {path}", ask(path, body, method)[0], 404)
    expect(f"{what}: names of genres, studios, ratings and years", OWN & words(), set())
    for path in ("/UserItems/Resume", "/Shows/NextUp", "/Shows/Upcoming", "/Items/Suggestions",
                 f"/Items/{other}/Similar"):
        found, total = page(path)
        expect(f"{what}: {path}", (hidden & set(found), total), (set(), len(found)))
    expect(f"{what}: latest", hidden & {one["Id"] for one in ask("/Items/Latest")[1]}, set())
    expect(f"{what}: number of titles", children(), {films: len(every) - 1, shows: 0, views["music"]: 1})
    expect(f"{what}: people", page("/Persons", searchTerm="only there")[1], 0)
    for one in people:
        expect(f"{what}: a person of a closed film", ask(f"/Items/{one}")[0], 404)
    global token
    kept, token = token, None
    for one, source in sources.items():
        address = f"/Videos/{one}/stream?static=true&mediaSourceId={source['Id']}"
        expect(f"{what}: the ID of the file alone", ask(address)[0], 404)
        for stream in source["MediaStreams"]:
            if url := stream.get("DeliveryUrl"):
                expect(f"{what}: subtitle", ask(url)[0], 404)
    token = kept
    expect(f"{what}: an open film", ask(f"/Items/{other}")[0], 200)
    expect(f"{what}: an open file", ask(f"/Videos/{other}/stream?static=true")[0], 200)


sql(BOX, "UPDATE accounts SET is_admin=false")
marks = sql(BOX, "SELECT string_agg(entity_id||finished::text||position,',' ORDER BY entity_id) FROM entity_progress")
sql(BOX, "UPDATE entities SET min_age=0")
sql(BOX, f"UPDATE entities SET min_age=16 WHERE id='{film}' OR kind IN ('series','season','episode')")
expect("no limit", children(), {films: len(every), shows: 1, views["music"]: 1})
expect("a film without a limit", ask(f"/Items/{film}")[0], 200)
sql(BOX, "UPDATE accounts SET max_age=12")
closed("above the limit")
sql(BOX, "UPDATE entities SET min_age=NULL WHERE min_age=16")
closed("no rating")
expect("marks are as before", sql(BOX, "SELECT string_agg(entity_id||finished::text||position,','"
                                       " ORDER BY entity_id) FROM entity_progress"), marks)
sql(BOX, "UPDATE accounts SET show_unrated=true")
expect("no rating, allowed", ask(f"/Items/{film}")[0], 200)
expect("episodes without a rating, allowed", len(page(parentId=season)[0]) > 0, True)
sql(BOX, "UPDATE accounts SET max_age=16,show_unrated=false")
sql(BOX, "UPDATE entities SET min_age=16 WHERE min_age IS NULL")
expect("at the limit", (ask(f"/Items/{film}")[0], children()), (200, {films: len(every), shows: 1, views["music"]: 1}))

# One file with two titles is open only when both are.
sql(BOX, "UPDATE accounts SET max_age=12")
address = f"/Videos/{other}/stream?static=true"
expect("a file with an open title", ask(address)[0], 200)
sql(BOX, "INSERT INTO entity_files(entity_id,file_id,library_id,part_number) SELECT "
         f"'{film}',file_id,library_id,9 FROM entity_files WHERE entity_id='{other}'")
expect("a file with a closed title too", ask(address)[0], 404)

print(f"failed: {len(failed)}")
raise SystemExit(bool(failed))

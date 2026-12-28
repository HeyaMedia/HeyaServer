#!/usr/bin/env python3
"""Check lists, titles and pictures, and the rights to them. Run it through heya_server.py."""

import json
import os
import urllib.error
import urllib.parse
import urllib.request

from heya_server import sql

URL, BOX = os.environ["JELLYFIN_URL"], os.environ["HEYA_TEST_DATABASE"]
APP = 'MediaBrowser Client="Infuse", Device="TV", DeviceId="1", Version="8"'
failed, token = [], None


def ask(path, body=None, headers=None, **query):
    url = URL + path + ("?" + urllib.parse.urlencode(query) if query else "")
    headers = {"Authorization": APP + (f', Token="{token}"' if token else ""), **(headers or {})}
    request = urllib.request.Request(url, json.dumps(body).encode() if body else None, headers)
    try:
        answer = urllib.request.urlopen(request, timeout=30)
    except urllib.error.HTTPError as error:
        answer = error
    with answer:
        data = answer.read()
        text = data and "json" in (answer.headers.get("Content-Type") or "")
        return answer.status, json.loads(data) if text else data, answer.headers


def expect(what, got, wanted):
    if got != wanted:
        failed.append(what)
        print(f"FAILED {what}: {got!r}, not {wanted!r}")


def names(path="/Items", **query):
    return [item["Name"] for item in ask(path, **query)[1]["Items"]]


token = ask("/Users/AuthenticateByName", {"Username": os.environ["JELLYFIN_USER"],
                                          "Pw": os.environ["JELLYFIN_PASSWORD"]})[1]["AccessToken"]
me = ask("/Users/Me")[1]["Id"]
views = {view["CollectionType"]: view["Id"] for view in ask("/UserViews")[1]["Items"]}
films, shows = views["movies"], views["tvshows"]

# Pages, order and filters.
every = names(parentId=films)
expect("films by title", every, sorted(every, key=str.lower))
expect("from the end", names(parentId=films, sortOrder="Descending"), every[::-1])
expect("second page", names(parentId=films, startIndex=1, limit=2), every[1:3])
expect("total of a page", ask("/Items", parentId=films, limit=1)[1]["TotalRecordCount"], len(every))
expect("names have no case", names("/items", PARENTID=films, LIMIT=1), every[:1])
expect("old address", names(f"/Users/{me}/Items", parentId=films), every)
expect("search", names(searchTerm="blue", recursive="true", includeItemTypes="Movie"), ["Blue Card"])
expect("nothing by year", names(parentId=films, years="1900"), [])
expect("favourites", names(parentId=films, filters="IsFavorite"), [])
expect("no music among films", names(parentId=films, includeItemTypes="Audio", recursive="true"), [])
film = ask("/Items", parentId=films, searchTerm="blue", recursive="true")[1]["Items"][0]
show = ask("/Items", parentId=shows)[1]["Items"][0]["Id"]
expect("by ID", names(ids=f"{show},{film['Id']}")[1], "Blue Card")
for order in ("DateCreated", "PremiereDate", "ProductionYear", "CommunityRating", "CriticRating",
              "Runtime", "DatePlayed", "Random", "ParentIndexNumber,IndexNumber"):
    for way in ("Ascending", "Descending"):
        found = names(parentId=films, sortBy=order, sortOrder=way)
        expect(f"{order} {way}", sorted(found), sorted(every))
for filters in ({"isPlayed": "true"}, {"isPlayed": "false"}, {"filters": "IsResumable"},
                {"genres": "A|B"}, {"genreIds": "0" * 32}, {"studioIds": "0" * 32},
                {"personIds": "0" * 32}, {"officialRatings": "PG"}, {"nameStartsWith": "b"},
                {"nameLessThan": "c"}, {"nameStartsWithOrGreater": "c"},
                {"excludeItemIds": film["Id"]}, {"mediaTypes": "Video"}):
    code, page, _ = ask("/Items", parentId=films, **filters)
    expect(f"total with {filters}", (code, page["TotalRecordCount"]), (200, len(page["Items"])))
unplayed = {"isPlayed": "false", "includeItemTypes": "Movie,Series", "recursive": "true"}
expect("nothing watched", len(names(**unplayed)), len(every) + 1)

season = ask(f"/Shows/{show}/Seasons")[1]["Items"][1]["Id"]
episodes = ask(f"/Shows/{show}/Episodes", seasonId=season)[1]["Items"]
beside = ask(f"/Shows/{show}/Episodes", adjacentTo=episodes[1]["Id"])[1]["Items"]
expect("neighbours", [e["Id"] for e in beside], [e["Id"] for e in episodes[:3]])
expect("episodes of a season", names(parentId=season), [e["Name"] for e in episodes])

# What is around the titles.
drama = ask("/Genres", parentId=films)[1]["Items"]
expect("genres", [(g["Name"], g["Type"]) for g in drama], [("Test", "Genre")])
expect("titles of a genre", names(parentId=films, genreIds=drama[0]["Id"]), every)
expect("no genre", ask("/Genres", searchTerm="nothing like it")[1]["TotalRecordCount"], 0)
sql(BOX, f"INSERT INTO entities_details(entity_id,key,ordinal,value) VALUES('{show}','network',0,'Card One')")
studio = ask("/Studios", searchTerm="card")[1]["Items"]
expect("a network is a studio", [s["Name"] for s in studio], ["Card One"])
expect("titles of a network", [i["Id"] for i in ask("/Items", studioIds=studio[0]["Id"], recursive="true",
                               includeItemTypes="Movie,Series")[1]["Items"]], [show])
expect("years", bool(ask("/Items/Filters", parentId=films)[1]["Years"]), True)
near = [i["Id"] for i in ask(f"/Items/{film['Id']}/Similar")[1]["Items"]]
expect("films like a film", (len(near), film["Id"] in near, show in near), (len(every) - 1, False, False))
expect("suggestions", {i["Type"] for i in ask("/Items/Suggestions", type="Movie", limit=2)[1]["Items"]}, {"Movie"})
expect("the page of suggestions", len(ask("/Items/Suggestions", limit=2)[1]["Items"]), 2)
expect("no song is suggested", ask("/Items/Suggestions", type="Audio")[1]["Items"], [])
expect("where an episode is", [i["Id"] for i in ask(f"/Items/{episodes[0]['Id']}/Ancestors")[1]], [season, show, shows])
expect("where a film is", [i["Id"] for i in ask(f"/Items/{film['Id']}/Ancestors")[1]], [films])
own = ask("/Sessions")[1]
expect("only its own sign-in", ([s["UserId"] for s in own], "LastPlaybackCheckIn" in own[0]), ([me], True))

# What an app keeps on the server.
place = f"/DisplayPreferences/{films}"
usual = ask(place, client="tv")[1]
expect("usual settings", (usual["SortBy"], usual["CustomPrefs"]), ("SortName", {}))
kept = {**usual, "SortBy": "DateCreated", "CustomPrefs": {"PosterSize": "MED", "empty": None}}
expect("settings are kept", ask(place, kept, client="tv")[0], 204)
expect("and come back", ask(place, client="tv")[1], {**kept, "CustomPrefs": {"PosterSize": "MED"}})
expect("not for another app", ask(place, client="web")[1]["CustomPrefs"], {})
expect("not for another page", ask(f"/DisplayPreferences/{shows}", client="tv")[1]["CustomPrefs"], {})
expect("a second time", ask(place, {**kept, "CustomPrefs": {"rows": "3"}}, client="tv")[0], 204)
expect("the last one stands", ask(place, client="tv")[1]["CustomPrefs"], {"rows": "3"})
expect("not for another account", ask(place, kept, client="tv", userId="0" * 31 + "1")[0], 403)
expect("too many values", ask(place, {"CustomPrefs": {str(n): "" for n in range(201)}}, client="tv")[0], 400)
page = {"CustomPrefs": {str(n): "" for n in range(200)}}
expect("pages fill up", [ask(f"/DisplayPreferences/{n}", page, client="tv")[0] for n in range(11)],
       [204] * 9 + [400] * 2)
expect("a full account keeps what it had", ask(place, client="tv")[1]["CustomPrefs"], {"rows": "3"})

# Pictures.
poster = f"/Items/{film['Id']}/Images/Primary"
code, data, headers = ask(poster, maxWidth=100)
expect("an older format", (code, data[:2], headers["Content-Type"]), (200, b"\xff\xd8", "image/jpeg"))
expect("known picture", ask(poster, headers={"If-None-Match": headers["ETag"]}, maxWidth=100)[0], 304)
code, data, headers = ask(poster, headers={"Accept": "image/webp"})
expect("WebP", (code, data[:4], headers["Content-Type"]), (200, b"RIFF", "image/webp"))
expect("no second poster", ask(poster + "/1")[0], 404)

# Without a sign-in, for another account, and without a right to the library.
other = "0" * 31 + "1"
expect("another account", ask("/Items", userId=other)[0], 403)
expect("another account in the path", ask(f"/Users/{other}/Items")[0], 403)
expect("a bad account", ask("/Items", userId="x")[0], 400)
expect("a bad limit", ask("/Items", limit="x")[0], 400)
kept, token = token, None
# A picture opens where an app is signed in: see check_pictures.py.
for path in (place, "/Items", "/UserViews", f"/Items/{film['Id']}", "/Persons", "/Genres", "/Studios",
             "/Items/Filters", "/Items/Suggestions", "/Shows/Upcoming", "/Sessions", f"/Items/{film['Id']}/Similar"):
    expect(f"{path} without a sign-in", ask(path)[0], 401)
token = kept
expect("no further parts", ask(f"/Videos/{film['Id']}/AdditionalParts")[1]["Items"], [])
sql(BOX, f"UPDATE entity_files SET part_number=2 WHERE entity_id='{film['Id']}'")
expect("years", {int(y["Name"]) for y in ask("/Years")[1]["Items"]}, set(ask("/Items/Filters")[1]["Years"]))
expect("no recommendations", ask("/Movies/Recommendations")[:2], (200, []))
expect("further parts are not played", ask(f"/Videos/{film['Id']}/AdditionalParts")[0], 501)
sql(BOX, f"UPDATE entity_files SET part_number=1 WHERE entity_id='{film['Id']}'")
sql(BOX, "UPDATE accounts SET is_admin=false")
sql(BOX, "DELETE FROM library_access WHERE library_id IN (SELECT id FROM libraries WHERE kind='movies')")
expect("without the films", [v["CollectionType"] for v in ask("/UserViews")[1]["Items"]], ["music", "tvshows"])
for path in (poster, f"/Items/{film['Id']}", f"/Items/{films}", f"/MediaSegments/{film['Id']}",
             f"/Items/{film['Id']}/SpecialFeatures"):
    expect(f"hidden {path}", ask(path)[0], 404)
for path in ("/Genres", "/Studios", "/Items/Filters", "/Items/Suggestions"):
    expect(f"hidden library in {path}", ask(path, parentId=films)[0], 404)
expect("hidden library as parent", ask("/Items", parentId=films)[0], 404)
expect("hidden by ID", names(ids=film["Id"]), [])
expect("hidden parts", ask(f"/Videos/{film['Id']}/AdditionalParts")[0], 404)
expect("hidden in search", names(searchTerm="blue", recursive="true"), [])
expect("hidden among the latest", [i["Type"] for i in ask("/Items/Latest")[1]], ["Series"])
expect("hidden folders", len(ask("/Library/VirtualFolders")[1]), 2)
expect("folders of an account", films in ask("/Users/Me")[1]["Policy"]["EnabledFolders"], False)

print(f"failed: {len(failed)}")
raise SystemExit(bool(failed))

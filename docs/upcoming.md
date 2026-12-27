# Upcoming and missing titles

Heya knows which episodes come next, and which episodes and films of your collection are not on the server. This page is for client developers.

The answers use the [season lists](enrichment.md#season-lists) that the server saved.

## Coming episodes

`GET /v1/upcoming` lists the episodes that the [calendar](#episode-calendar) knows, of series that have not ended.
`coming` lists the next episode of each series, soonest first, up to a year ahead. A series without a listed episode can still have a date.
`missing` lists episodes from the last 14 days that are not on the server. An episode counts as present when its number matches or its release date is at most one day away.
Each list holds up to 100 entries. `date` is the day where the episode is first shown. `airs_at` is set when the exact time is known.
`started` is true when the account has progress in the series. Resolve `series_id` with `POST /v1/browse/resolve` for artwork.

## Episode calendar

`GET /v1/upcoming/calendar?from=YYYY-MM-DD&to=YYYY-MM-DD` lists the episodes of a date window. The window includes both days and holds at most 93 days. Add `library_id` for one library and `specials=true` for season 0.

The server lists each episode on the server that has a release date in the window. It adds the episodes of the saved [season lists](enrichment.md#season-lists), and the previous and next broadcast of each series when the metadata names them. The last and the next listed episode stand for those that it does not name. Until a list is saved, the calendar omits the other episodes of that series.

`episodes` is in date order. Each entry has `series_id`, `library_id`, `title`, `started`, `season`, `number`, `name`, `date`, `airs_at`, `channel`, `episode_id`, `on_server` and `milestone`. `milestone` is `series_premiere`, `season_premiere`, `season_finale`, `series_finale` or `null`. An answer holds at most 2,000 entries, and `truncated` is true when the window has more.

## Missing episodes

`GET /v1/series/{id}/missing` lists the aired episodes of a series that are not on the server. `GET /v1/libraries/{id}/missing` lists the series of a library that miss episodes, in title order. It accepts `offset` and a `limit` of up to 100. Pass `next_offset` as `offset` until it is `null`. One page reads at most 200 series, so a page can hold fewer entries than `limit`.

| Field | Value |
| --- | --- |
| `state` | `ready` or `unavailable` |
| `parts` | Episodes with a known air date: `season`, `number`, `name`, `date` and `airs_at` |
| `gaps` | For a season without a saved list: aired episodes by number |
| `absent_seasons` | Aired seasons without a local episode and without a saved list |
| `unavailable_seasons` | Seasons whose files follow another order than the saved list |

The server omits specials. An episode in a file with several episodes counts as present. So does an episode in another copy of the series that the account can see, or a special with the same title.

The state is `unavailable` for anime, for another episode order, without series metadata, and when local season numbers fit neither the lists nor the provider's season count. A season follows another order when a local number is not in its list, or a local title belongs to another entry. The server then also omits seasons without a local episode.

Without a list, the server skips a season without an episode count, or with local numbers above that count.

## Missing collection films

`GET /v1/collections/{key}/missing` lists the films of a collection that are not in the account's libraries. `key` is the collection ID that browsing returns.

The server returns `404` when the account can see no film of the collection. A film in a library that the account cannot open counts as missing. The server excludes each film that the account can see in any library. It matches films by TMDB ID and by metadata record ID.

| Field | Value |
| --- | --- |
| `state` | `ready`, `pending` or `unavailable` |
| `overview` | Collection description, or `null` |
| `poster`, `backdrop` | Paths of the collection's own pictures, or `null`. An account whose age limit keeps back one of the films gets none |
| `total` | Number of films in the collection, including the films in the library |
| `parts` | Missing films by release date, with undated films last |

Each part has `title`, `date`, `year`, `tmdb_id`, `released` and `image`. `released` is true when `date` is today or earlier in UTC. `date` and `year` can be `null`. `image` is a poster preview path, or `null`.

`GET /v1/collections/{key}/missing/{tmdb_id}/poster` serves that poster with the same access rule. It takes the `w` and `v` parameters of other artwork paths. The server reads only the image that a held collection answer names, and returns `404` for any other film. After a restart, read the list again before the posters. The server keeps no original of these posters, and `HEYA_ARTWORK_CACHE_BYTES` limits their sizes.

`pending` means that the metadata service is fetching the collection. Ask again after a few seconds. In the `pending` and `unavailable` states, `total` is `0` and `parts` is empty.

The state is `unavailable` in these conditions:

- The collection has no TMDB ID, such as a collection that a person made.
- No visible film in the collection has a metadata match in a library with metadata lookups on.
- The metadata service fails, or does not answer within 5 seconds.

The server keeps a `ready` answer from the metadata service in memory for 1 hour, for each collection and language. It holds at most 128 entries. It reads the account's libraries on each request.

## Source

- [Coming episodes](../src/http/upcoming.rs), [calendar and missing titles](../src/http/upcoming/)

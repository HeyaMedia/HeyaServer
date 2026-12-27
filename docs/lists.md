# Lists and smart lists

A list holds titles that a person chose. A smart list or smart playlist holds rules, and finds its titles again each time. This page explains both for client developers. To change a list, use the [profile operations](profile.md#operations).

## Contents

- [My list and named lists](#my-list-and-named-lists)
- [Smart lists](#smart-lists) of songs, and [playlists that change on chosen days](#playlists-that-change-on-chosen-days)
- [Smart lists of movies and series](#smart-lists-of-movies-and-series)

## My list and named lists

Use `view=lists` for the list directory. Each entry has `id`, `title`, `total`, `cover_item_id` and `more`.
For a [smart list](#smart-lists-of-movies-and-series), `more` opens `view=smart`. `view=saved` does not open it.
My list has a null ID. Empty lists have no cover. Use `next_offset` to read more lists.
Send the fields in `more` to open the list. Include `library_id` to restrict the directory and its links to one library.

The first saved page includes `saved.filters`, `saved.sorts` and `saved.sections` in display order.
Use the filter's `more` query when switching groups. It retains the list, scope, facets, direction and random seed.
Use the section's `shelf` for the grid and the page's `total` for its count.
The mixed grid includes books and audiobooks. `series` selects TV alone. `tv` includes anime. `anime` selects anime alone.
A saved season or episode counts with its series in these groups and in `type=shows`.
`items` includes the parents of each result: the season and series of an episode, and the series of a season.
Read `number` on the season and episode rows for the season and episode numbers. Read the title and poster from the series row.
In the list directory and in `saved.filters`, `cover_item_id` names the series of a season or an episode.
A saved season matches the watch filters through its episodes. It is `watched` when the account finished all of them.
The TV dashboard's `saved` section also holds saved seasons and episodes.
The server counts each visible ID once. It returns `404` for another account's list or a lost library grant.

Named list links request `sort=manual`. This preserves the first position of each visible title in the profile.
An omitted sort retains descending year order. `added` refers to the catalog addition date.
The `saved.empty` values are `empty`, `no_matches`, `no_grants` and null.
Continue to send edits and Undo through the profile operations. Refresh the page when the profile changes.

## Smart lists

Use `view=smart` for songs, or movies and series, that rules pick on each read. Send one of these:

- `list`: an automatic list, `recently_added`, `recently_played` or `fresh`, or the ID of a smart playlist or smart list.
- `rules`: a JSON object with `match` (`all` or `any`), up to 20 `rules`, a `sort` and a `limit` of up to 500 songs.

`fresh` holds favorites the account has not heard for 30 days, in an order that changes daily.
A favorite is loved, has a thumbs up, or was played at least five times.
The first page of a song list gives its `duration_ms`. Every page gives its `total` and the rules it used in `smart`.
Rules without `media` pick songs, as follows.

| `field` | Values | Picks |
| --- | --- | --- |
| `added`, `played` | `days` | Songs added or last played within the days |
| `plays`, `year`, `length` | `from`, `to` or both | Play count, release year, or minutes |
| `loved`, `liked`, `favorite` | none | Songs the account marked, or favorites |
| `genre`, `text` | `text` | A genre, or words of the title, album or artist |
| `describe` | `text` | A [local music query](mixes.md#local-music-queries) |
| `similar` | `id` | Up to 200 songs that sound like a track, album or artist |
| `mood` | `text` | Songs with one [analyzed mood](music.md#moods-and-tempo) |
| `tempo` | `from`, `to` | Songs whose tagged [tempo](music.md#moods-and-tempo) is in the range, in BPM |

Add `"not": true` to a rule to pick the other songs. Disliked songs never appear.
Without a `sort`, a list with a sound rule puts the closest songs first. Other lists start with the newest.
A smart playlist stores its rules. Change them with a [profile operation](profile.md#operations).

### Playlists that change on chosen days

Add `mix` to song rules to draw the songs from several sources and keep them until a chosen day:

```json
{"limit": 50, "rules": [{"field": "genre", "text": "Jazz"}],
 "mix": {"shares": {"favorites": 40, "never_played": 60}, "days": [1]}}
```

| `shares` | Songs |
| --- | --- |
| `favorites` | Loved, with a thumbs up, or played at least five times |
| `not_heard_lately` | Played at least twice, but not in the last 60 days |
| `never_played` | Not played yet |
| `near_taste` | Not played yet, and similar in sound to what the account plays |
| `new_in_library` | Added in the last 60 days |

Shares go from 0 to 100 and count as parts of their sum. A source with too few songs leaves its places to the others.
`days` lists the days on which the songs change, from 1 for Monday to 7 for Sunday, at midnight UTC.
The `rules` say which songs may take part. A `sort` is not allowed.
A saved playlist keeps its songs until the day comes or its rules change. The songs of the last round rest and return only when there are too few others. An artist has at most three songs while there are enough others.

## Smart lists of movies and series

Add `media` to the rules to pick movies and series. A smart list is a named list that stores such rules.

| `media` | Picks |
| --- | --- |
| `movies` | Movies |
| `shows` | Series that are not anime |
| `anime` | Anime series |
| `video` | All three |

The response has the library grid's items in `shelves.results`, with `total` and `next_offset`.
It has no seasons or episodes. `q` searches inside the list.
`match`, `rules`, `not` and the 20-rule maximum work as for songs.

| `field` | Values | Picks | Choices from |
| --- | --- | --- | --- |
| `genre`, `country`, `studio`, `network`, `content_rating`, `collection`, `status` | `text` | Titles with that value | The facet of the same name |
| `decade` | `text`, such as `1990` | Titles of the decade | The `decade` facet |
| `resolution`, `hdr`, `video_codec`, `audio_codec`, `audio_language`, `subtitle_language` | `text` | Titles with such a file | The facet of the same name |
| `person` | `id` | Titles that credit the person | The `actor`, `director`, `writer` or `producer` facet |
| `director`, `actor`, `writer`, `producer` | `text`: a person's ID | Titles that credit the person this way | The facet of the same name |
| `watched` | `text`: `unwatched`, `in_progress` or `watched` | The account's watch state | Fixed |
| `keyword` | `text` | A keyword, without regard to case | Free text |
| `text` | `text` | Words of the title | Free text |
| `year` | `from`, `to` or both | Release year | |
| `rating` | `from`, `to` or both, 0 to 100 | Primary rating, on the scale of `min_rating` | |
| `length` | `from`, `to` or both | Minutes. Series have no length. | |
| `added` | `days` | Added within the days. A show counts by its newest episode. | |
| `played` | `days` | Watched or marked within the days | |
| `saved` | none | Titles in My list | |

The fields with a facet, and `watched`, also take several values: use `any` with a list in place of `text`.
A title needs one of them.

Read the choices with `view=facets&group=…&field=…`. Use the group `movies`, `series`, `anime` or `video`.
A title without a value does not match a rule, so `not` picks it.
`year`, `rating` and `length` use the catalog values. Titles have no thumbs, so there is no `liked` field.

`sort` is `added` (the default), `year`, `title`, `rating`, `random` (a new order each day), `played` or `length`.
A list has no limit unless `limit` sets one of 1 to 500.
Copies of a title in several libraries appear once. As in a library view, the title matches when one copy passes every filter.

## Source

- [Browse](../src/http/client/browse/)

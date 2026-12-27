# Browse the catalog

Browse accessible media without loading the complete catalog.
Send the bearer token from [a client session](client.md) with each request.

## Contract

### Views

| Request | What to render |
| --- | --- |
| `GET /v1/browse?view=home` | Granted libraries, catalog counts, featured titles, ratings, progress and recent shelves |
| `GET /v1/browse?view=dashboard&group=tv` | Ordered TV and anime sections, recent activity and library destinations |
| `GET /v1/browse?view=library&group=movies&sort=added` | Recent films across libraries |
| `GET /v1/browse?view=library&group=tv&library_id=UUID` | One granted TV or anime library |
| `GET /v1/browse?view=search&q=dr%20peacock` | A [search overview](#search) with a preview and count for each group |
| `GET /v1/browse?view=search&q=dr%20peacock&group=albums` | One page of matching albums |
| `GET /v1/browse?view=detail&id=UUID` | A local item, its children and available cached relationships |
| `GET /v1/browse?view=person&person=PERSON_ID` | Titles in the user's libraries that credit this person |
| `GET /v1/browse?view=saved` | The account's saved titles |
| `GET /v1/browse?view=lists` | My list and named lists with visible totals, cover IDs and destinations |
| `GET /v1/browse?view=saved&list=KEY` | Accessible titles from one named list, with the same filters and sorts |
| `GET /v1/browse?view=music` | Music totals, available actions, ordered shelves and sidebar artists |
| `GET /v1/browse?view=facets&group=movies&field=director` | Director choices with title counts for the selected group |
| `GET /v1/browse?view=playlist&list=loved` | Loved tracks, most recent first. Supply a playlist ID for a saved playlist. |
| `GET /v1/browse?view=shuffle&group=songs` | A bounded selection of tracks |

Each key in `shelves` holds an ordered array of local item IDs.
Look up their display records in `items`. A returned track can have an album and artist in that array.
Only the members of the selected shelf belong in its row.
Use `results` for library pages, the specified shelf for each search section, and `children` for item details.
Read `people` for credited names, photos and accessible title counts.
Use `sidebar_artists` on Home for recently played artists followed by new additions. The server removes duplicates.
The Continue shelf has one entry per active series, plus unfinished films, books, and audiobooks.
After an episode finishes, its series stays on the shelf with the next regular episode.
The server orders entries by latest qualifying activity and returns up to 24. [Section pages](#section-pages) return the rest.
An unfinished video qualifies after one second. A completed series leaves the shelf.
Hiding an episode hides the series without losing its position. The next changed playback position restores it.
Read the [progress contract](client.md#progress-and-next-episode) before drawing progress or choosing Play.
Use the [audiobook chapter](client.md#audiobook-chapters-and-progress) and [reader](client.md#reader-progress) fields for reading.

Use `group` to select `movies`, `tv`, `series`, `anime`, `music`, `albums`, `songs`, `books`, or `audiobooks`.
The `tv` group includes anime. Use `series` for television alone.
Use `library_id` to select one granted library.
For an artist's tracks, use `group=songs&sort=sequence&id=UUID`.
Use the album ID in the same query to play one album in sequence.
The server sets `album_playback` on tracks in this sequence and on direct children of an album detail request.
This flag selects album gain and preserves album transitions. A track in a mix can have a parent album without this flag.
The first page of a playlist gives its whole length in `duration_ms`. Add `q` to match song titles, albums and artists.
Use `sort=shuffle` on a playlist, or `view=shuffle` for an artist or the whole library.
Add a `seed` from 0 to 9007199254740991 to page through the same random order with `offset`.
Without a seed, a playlist or whole-library shuffle is a single selection of up to 100 tracks.
To let the queue continue a shuffle, send its `song_page` with `view` set to `playlist` or `library` and `sort` set to `shuffle:<seed>`.

### Song lists

Use `view=library&group=songs` for the library and add `genre` for tracks in one genre.
The genre can match the track, its album, or its album artist.
Add `mood`, `bpm_from` and `bpm_to` to either song view, or to `view=shuffle&group=songs`.
They take the values of [moods and tempo](#moods-and-tempo). A queue cursor in `song_page` keeps them.
Use `view=playlist&list=loved` for the account's loved tracks.
Both views apply the sort before paging. Send the same sort, order, and filters with each `next_offset`.

| `sort` | Value | Default order |
| --- | --- | --- |
| `title` | Track title | `asc` |
| `artist` | Artist shown below the track title | `asc` |
| `album` | Album title | `asc` |
| `year` | Album year | `desc` |
| `duration` | Track length in milliseconds | `desc` |
| `added` | Date the track entered the library | `desc` |

Use `order=asc` or `order=desc` to set the direction. Missing values follow known values in both directions.
Without a sort, the library uses title order and Loved tracks use the order the account loved them.
Saved playlists keep their manual order. Album detail keeps disc and track order.

### Smart lists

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
| `describe` | `text` | A [local music query](sonic.md#local-music-queries) |
| `similar` | `id` | Up to 200 songs that sound like a track, album or artist |
| `mood` | `text` | Songs with one [analyzed mood](#moods-and-tempo) |
| `tempo` | `from`, `to` | Songs whose tagged [tempo](#moods-and-tempo) is in the range, in BPM |

Add `"not": true` to a rule to pick the other songs. Disliked songs never appear.
Without a `sort`, a list with a sound rule puts the closest songs first. Other lists start with the newest.
A smart playlist stores its rules. Change them with a [profile operation](profile.md#operations).

#### Playlists that change on chosen days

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

### Smart lists of movies and series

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

### Moods and tempo

Use these requests to offer songs by mood or tempo.

| Request | Response |
| --- | --- |
| `GET /v1/browse?view=facets&group=songs&field=mood` | Moods with song counts |
| `GET /v1/browse?view=facets&group=songs&field=tempo` | Tempo bands with song counts |

`values` omits empty entries. `songs` counts the songs in scope, and `measured` counts those with a value.
Add `library_id` for one library. Disliked songs are not counted.

The mood IDs are `relaxed`, `happy`, `sad`, `aggressive`, `party`, `acoustic`, `electronic` and `instrumental`.
A song has a mood when its [sound analysis](sonic.md) scores it 0.5 or higher.
`instrumental` is a voice score below 0.5.

A tempo ID is a range such as `120-139`. Use its two numbers as `from` and `to`.
The tempo is the `BPM` tag of the file, from 30 to 300 and rounded to a whole number.
The estimated tempo from sound analysis is often half or two thirds of the tagged one, so these requests ignore it.
A copy of a song in another library counts for the song.

For the song list or a smart playlist, send the value as a [smart rule](#smart-lists).
To play a mood other than `instrumental`, send `{"seed":{"kind":"mood","value":"relaxed"}}` to `POST /v1/music/mix`.
To play a tempo band, shuffle `view=shuffle&group=songs&bpm_from=120&bpm_to=139`.

### Mix builder

A generated queue has each song once. The server knows a song by its performer and its title without the name of the mix, so a remix or the copy on a compilation counts as the same song.
A smart playlist that draws its songs keeps other mixes when a `text` rule names them, such as `remix` or `live`.

Send `POST /v1/music/mix/preview` to get an ordered list of songs from one to ten seeds. The server stores nothing.

```json
{
  "seeds": [{"kind": "track", "id": "UUID"}, {"kind": "genre", "value": "jazz"}],
  "songs": 30,
  "exclude": {"artists": ["UUID"], "genres": ["pop"]},
  "shuffle_seed": 7
}
```

| Request field | Rule |
| --- | --- |
| `seeds` | `track`, `album` or `artist` with `id`, or `genre` with `value`. The kinds may differ. |
| `songs` | 1 to 500 songs. The default is 50. |
| `minutes` | 1 to 1,440 minutes, instead of `songs`. The list stops at 500 songs. |
| `exclude` | Optional `tracks`, `albums` and `artists` IDs, and `genres` names. |
| `shuffle_seed` | A 32-bit number. The default is 0. |

The same request gives the same list while the library and the account's marks are unchanged.
Disliked songs never appear. Each recording appears once.

| Response field | Meaning |
| --- | --- |
| `songs` | IDs in playing order, each with `duration_ms` and `reason` |
| `items` | [Item fields](#item-fields) of the songs, their albums and their artists |
| `duration_ms` | Total length of the list |
| `complete` | False when the library ran out before the requested length |
| `analysis` | `sound`, `partial` or `metadata`: how many seeds had sonic analysis |
| `seeds` | For each seed, `sound` and the number of `songs` it brought |

`reason.seed` is the position of the seed in the request, from zero.

| `reason.match` | The song |
| --- | --- |
| `seed` | Is the seed song |
| `seed_album`, `seed_artist` | Is from the seed album or artist |
| `sound` | Sounds like the seed |
| `same_artist` | Is by the artist of the seed song or album |
| `related_artist` | Is by an artist who shares a performer credit with the seed's artist |
| `genre` | Has the seed genre, or a main genre of the seed |

#### Order

Sound similarity leads for songs, albums and artists. A genre seed starts with songs of that genre.
Metadata adds songs when a seed has no analysis or too few close songs.
The seeds take turns. A song near several seeds counts for the seed that ranks it best.
A list takes one song from each seed song. Seed albums and artists share about a quarter of the list.
They give more when nothing else is left.
An artist plays at most twice in a row. Songs under 1 minute or over 20 minutes are left out, except seed songs.
A `minutes` list ends at the song that lands closest to the length.

#### Save and play

Use the song IDs in their order with these [profile operations](profile.md). Both take up to 500 IDs.

| Task | Request | Body |
| --- | --- | --- |
| Save a playlist | `POST /v1/profile/playlists/ops` | `{"op":"create","op_id":…,"name":…,"items":[…]}` |
| Play now | `POST /v1/profile/queue/ops` | `{"op":"replace","op_id":…,"expected_revision":…,"items":[…],"index":0}` |
| Play next | `POST /v1/profile/queue/ops` | `{"op":"insert_next","op_id":…,"expected_current":…,"items":[…]}` |
| Add to the queue | `POST /v1/profile/queue/ops` | `{"op":"append","op_id":…,"items":[…]}` |

### Search

Send `view=search` and the search text in `q`. An empty query or punctuation alone returns no matches.
Each word must match part of the indexed text: titles, other titles, and the names of the artist or series.
A song or album is also found by its names in another script: `heavy rotation`, `hebi rotation` and `ヘビーローテーション` find the same song. Such a name ranks like the title.
Case and accents do not affect a match. The characters `- . ' ’ / ‐ : , ! ? *` are ignored,
so `bjork` finds `Björk`, `spiderman` finds `Spider-Man` and `acdc` finds `AC/DC`.
A word of one or two Latin letters must start a word. When the whole query is that short,
it matches titles only. In people, such a word must be a whole word of the name.
An album match also returns the artist in the Artists group.

The default sort, `newest`, ranks each group by how well a result fits, then newest first:

1. The title is the query. A leading "the" and spaces do not count.
2. The title starts with the query.
3. The title holds every word.
4. The other indexed text holds the words.
5. The result is a close spelling.

With another sort, exact titles come first, close spellings come last, and the chosen sort orders the rest.

The server looks for close spellings when fewer than three titles and people have words that start
as the query's words do. The count covers the whole search, so every group and page agrees.
A word of four or five letters can have one letter wrong, and a longer word two.
Swapped neighbouring letters count as one. Shorter words must match as typed.
Results that hold every word always rank before close spellings in their group.
Playlists and collections match words as typed.

A song or album whose title is in another script than the language of its library can have `known_as`: the name in that language, or else in Latin letters.
A source gives the name. Heya never makes one up. Show it on a second line. The field is absent when no source has one. Every list and detail has it, not only search.

When nothing holds the words and every result is a close spelling, `search.close_only` is true.
The field is absent otherwise.

Songs filtered by text in a playlist or smart playlist also ignore punctuation.
They do not look for close spellings.

Omit `group` or send `all` for the overview. Use `music_all` for songs, albums, artists, and playlists.
Render `search.filters` and `search.sections` in the order supplied.
Each nonempty media group has a section. Playlist results have their own field.
Each preview contains up to 12 results, independent of the other groups.
Use `section.title`, `section.layout` and `section.total` for presentation.
Use `search.total` for the combined count. A matching artist, album, or playlist each counts once.
The `items` array also contains parents for navigation.

| Group | Layout | Results |
| --- | --- | --- |
| `movies`, `series`, `anime`, `books` | `posters` | Movies, TV series, anime or books |
| `episodes` | `episodes` | TV and anime episodes |
| `music` | `artists` | Artists |
| `albums` | `albums` | Albums |
| `songs` | `tracks` | Tracks |
| `playlists` | — | The current account's playlists in `search.playlists` |
| `audiobooks` | `audiobooks` | Audiobooks |
| `people` | `people` | People with credits in accessible titles |
| `collections` | `collections` | Collection names, visible membership counts and library destinations |

For people, read the `people` array. The shelf is null.
For collections, read `search.collections`. Use `cover_item_id` for artwork and `more` to open the full collection.
Each collection appears once per destination group. TV includes anime.
The query matches a visible collection name. The count includes all visible members of that collection in the destination.
For playlists, read `search.playlists.items` and `search.playlists.total`.
Each hit has an `id`, `name`, visible track `count`, and optional `cover_item_id`.
Use `search.playlists.more` for the full group when the preview has more results.
Open a playlist with `view=playlist&list=ID`. Only playlists owned by the current account match.
A library-scoped search requires a visible track from that library in the playlist.
Playlist results rank exact names first, then sort by name. `sort=added` sorts by latest update after exact matches.
For other layouts, look up each ID from `shelves[section.shelf]` in `items`.
When `section.more` has a value, send its fields to the browse route to open the full group.
This request preserves the query, library scope and sort.
Use the returned `next_offset` to request the next page of this group.
The overview does not accept a nonzero offset.

Sort by `newest`, `oldest`, `title`, `added` or `rating`. The default is `newest`.
For people, `title` sorts by name. Other sorts use their latest, earliest, most recently added or highest rated matching credit.
After a grant change, discard old results and request the overview again.

### My list and named lists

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

### Music and reading

Use `music.sections` in order. Each section supplies a shelf, a count and a scoped library query in `more`.
The album shelves below show up to 16 available albums each.

| Shelf | Order |
| --- | --- |
| `latest_releases` | Release date, then year, newest first. Albums without a release date follow the dated albums. |
| `releases` | Recently added albums, newest first. |
| `recently_played` | The account's latest playback time for any available track on the album, newest first. Each album appears once. |

The `artists` shelf holds the account's most played artists. Before the account plays music, it holds the newest artists.
Use [section pages](#section-pages) for more of any shelf in `music.sections`.
The `more` query opens the same order in the album or artist library.
Read `music.artists`, `music.albums` and `music.songs` for totals. Read `sidebar_artists` for up to four artist links.
Offer Shuffle when `music.shuffle` is true. Use `music.radio_seed` for My Radio when present.
The music service still selects mixes and queues.

Book and audiobook detail pages include `reading`. Use `reading.primary` with the item's `reader` or `next` chapter.
The actions are `read`, `continue`, `play`, `resume` and `replay`. Null means unavailable.
Use `reading.restart` for restart availability. `reading.sections` excludes the open title and returns up to 12 other titles per shelf.

### Music collections

A collection is a series of albums, such as "Night Trains Vol. 1" to "Vol. 12".
`GET /v1/music/collections` lists those with an album that the account can see, the largest first. `GET /v1/music/collections/{id}` adds the volumes in `shelves`: `main` in the order of the series, `special` for "Best of" and other editions without a number.

- Albums that are the same volume take one entry. `album_id` is the one with the most songs, and `editions` names the others.
- `total` is null when no source tells how many volumes there are. Offer "88 of 95" only with a `total`.
- A volume that no library has is an entry with a null `album_id`. A volume that is only closed to this account is left out.
- `id` stays the same when albums go and come back.

The live connection names `/v1/music/collections` in `changed` when an album of a series comes, goes or changes.

The server finds a series by the titles: at least three volumes with more than one song, by one artist or by several, with the same words before a number. Years are not numbers of a volume. A number without a word such as "Vol." counts when two follow each other or when there are five.

MusicBrainz tells the full series for albums with a MusicBrainz ID. It gives `total`, the volumes that are missing and series by several artists. The number in the title of an album counts more than its record at MusicBrainz. The server asks for new albums once an hour and for all of them once a week.

### Coming episodes

`GET /v1/upcoming` lists the episodes that the [calendar](#episode-calendar) knows, of series that have not ended.
`coming` lists the next episode of each series, soonest first, up to a year ahead. A series without a listed episode can still have a date.
`missing` lists episodes from the last 14 days that are not on the server. An episode counts as present when its number matches or its release date is at most one day away.
Each list holds up to 100 entries. `date` is the day where the episode is first shown. `airs_at` is set when the exact time is known.
`started` is true when the account has progress in the series. Resolve `series_id` with `POST /v1/browse/resolve` for artwork.

### Episode calendar

`GET /v1/upcoming/calendar?from=YYYY-MM-DD&to=YYYY-MM-DD` lists the episodes of a date window. The window includes both days and holds at most 93 days. Add `library_id` for one library and `specials=true` for season 0.

The server lists each episode on the server that has a release date in the window. It adds the episodes of the saved [season lists](enrichment.md#season-lists), and the previous and next broadcast of each series when the metadata names them. The last and the next listed episode stand for those that it does not name. Until a list is saved, the calendar omits the other episodes of that series.

`episodes` is in date order. Each entry has `series_id`, `library_id`, `title`, `started`, `season`, `number`, `name`, `date`, `airs_at`, `channel`, `episode_id`, `on_server` and `milestone`. `milestone` is `series_premiere`, `season_premiere`, `season_finale`, `series_finale` or `null`. An answer holds at most 2,000 entries, and `truncated` is true when the window has more.

### Missing episodes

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

### Missing collection films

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
- The server has no metadata token.
- The metadata service fails, or does not answer within 5 seconds.

The server keeps a `ready` answer from the metadata service in memory for 1 hour, for each collection and language. It holds at most 128 entries. It reads the account's libraries on each request.

### People

`GET /v1/people/{id}` describes an actor or crew member. Credits return the ID.
The account must have access to a title that credits the person. Otherwise the answer is `404`.

| Field | Content |
| --- | --- |
| `state` | `ready`, `pending` or `unavailable` |
| `language` | The language of the biography and titles |
| `name`, `photo`, `department` | The name, portrait and main line of work |
| `biography`, `born`, `died`, `birthplace` | Facts from Heya Metadata. Each can be null |
| `photo_credit` | `label` and `url` of the source to name beside `photo`, as a link. Null when none is asked for |
| `photos` | Paths of every photo of the person, at most 40. `photo` stays the main one |
| `also_known_as` | Other names |
| `links` | `kind`, `label` and `url` for IMDb, TMDB, Wikidata and the person's website |
| `known_for` | Up to 20 titles, best known first, with those outside the libraries |

Each `known_for` entry has a `title`, `year`, `kind` (`movie` or `series`), `role` (`cast` or `crew`), `character` or `job`, and `tmdb_id`.
`item_id` is set when the title is in a library that the account can open. `image` is the path of its poster preview.

The server reads Heya Metadata in the background when the page is opened. The request does not wait.
While `state` is `pending`, ask again after a few seconds.
Saved details are read again after seven days, or one day if `known_for` is empty.

Send `?language=` with the reader's language, such as `da-DK`. Without it, the language is the metadata language of most of the person's titles. A missing biography uses English.
A person is sent to the service only if a title is in a library with metadata lookups on.

### Music by contributor and work

These routes read the credits of available albums and tracks in granted libraries. A contributor does not need a local artist.

Credits come from file tags, and from Heya Metadata for the recording and release IDs.
The metadata worker reads one album at a time, in libraries with metadata lookups on.
It saves these rows with the source `provider`, and reads each album again after one day.
A tag or user credit for the same person and role takes its place.
Works from tags replace the provider's works for a track.

| Request | Answer |
| --- | --- |
| `GET /v1/music/credits` | `roles` with a `role` and `people` count, and the number of titled `works` |
| `GET /v1/music/people?role=composer` | `people` with a role, plus `total` and `next` |
| `GET /v1/music/person?key=KEY` | Name, `roles`, `album_ids`, one page of `track_ids` and `next` |
| `GET /v1/music/works` | `works`, plus `total` and `next` |
| `GET /v1/music/work?key=KEY` | Title, `composers` and the tracks of each album in `recordings` |

A person `key` is `mbid:ID` with a MusicBrainz ID, or else `name:` with the lowercase name.
The role counts, the people lists and the works are lists that the server builds. It looks for changes every
five minutes and builds them at most every 30 minutes, so they can be 30 minutes old. An edit by hand builds them
right away. The page of one person or work reads the credits themselves.

A name without an ID counts under an ID when the visible credits give that name exactly one.
A key with such a name returns the `mbid:` key. Two different IDs never merge.
A credit without an ID also takes an ID from the other credits of its album artist, or of its compilation album,
in the same library. They must give the name one ID only. The album artist's own name means the album artist.
One word that two people bear needs two songs or albums. The worker rebuilds this at most every 10 minutes.
A work without an ID is identified by its title and its composers. Treat a work key as opaque.
Send each key as a percent-encoded query value.

`people` accepts `q` for part of a name, `sort=name` or `sort=tracks`, `limit` and `offset`.
`works` accepts `q` for part of a title, a person key in `composer`, `limit` and `offset`.
`person` accepts `role`, which limits `album_ids` and `track_ids`. Its `roles` list stays complete.
Pages default to 60 entries and accept up to 200.

`album_ids` starts with the newest release and holds at most 500 albums.
`track_ids` follows that album order, then disc and track.
Work tracks follow the movement number, then disc and track.
`works` omits works that have no title. `artist_id` is set only for a local artist that the account can see.
A malformed key returns `400`. An unknown or inaccessible key returns `404`.
Resolve album and track IDs with `POST /v1/browse/resolve`.

### Artist popular songs and releases

`GET /v1/music/artists/{id}/catalog` matches an artist's published chart and releases to the account's songs.
Copies of the artist in other granted libraries count, when they share a metadata match.
Songs that credit the artist as a performer on another album also count.

| Field | Content |
| --- | --- |
| `top_tracks` | Up to 20 popular songs in chart order: `rank`, `title`, `track_id`, `album_id` |
| `played` | Up to 20 songs that the account played most: `track_id`, `album_id`, `plays` |
| `discography` | One group for each release type: `type`, `total`, `owned`, `items` |

Each item in `discography` has `id`, `title`, `date`, `cover` and `album_id`.
`track_id` and `album_id` are null when the account does not have the song or release.
Resolve local IDs with `POST /v1/browse/resolve`.

A title match ignores case, punctuation, guest notes and remaster notes.
Live versions, remixes and other versions stay distinct.
A release matches by metadata ID, or else by title and release type.

The metadata service sends up to 12 releases of each type, newest first. `total` counts all of them.
`owned` counts only the listed items. One title and date appear once.
An artist without a metadata match has an empty chart and discography.
An unknown or inaccessible artist returns `404`.

### New releases

`GET /v1/music/releases` lists releases of the artists that the account plays or loves, whether the library has them or not.
`recent` has those of the last 90 days, newest first. `coming` has those after today, the next one first. Each list has up to 200 entries.
Send `singles=true` for singles too. Otherwise only albums and EPs are listed.

An artist counts when the account has played five of its songs, or loves the artist, an album or a song. An artist that the account dislikes is left out.
`album_id` is null when the account does not have the release. `cover` is an address of this server or null.
A release without a full date is left out, because nobody can tell whether it is new.

The server takes the releases from the metadata that it has saved for each artist, and looks once an hour for artists whose metadata changed. The live connection names `/v1/music/releases` in `changed`.

### Band members and music videos

| Request | Result |
| --- | --- |
| `GET /v1/music/artists/{id}/members` | `kind`, then `members` of a band and `groups` of a person, with `instruments`, `began`, `ended`, `current` and `owned`, the library artist |
| `GET /v1/music/artists/{id}/videos` | Official YouTube videos as `{id,title,kind,thumb,featured}`, up to 48 |

Both ask the metadata service on first use and keep the answer in memory for 12 hours. While `state` is `pending`, send the request again after a few seconds. A library with metadata lookups off and an artist without a match return empty lists. HTTP 503 `metadata_unavailable` means the service failed.

Videos come from MusicBrainz video recordings, so coverage differs between artists.

### Podcasts and radio

Add `browse=true` to the first page of `GET /v1/podcasts` or `GET /v1/radio`.
The existing `items` and `next_offset` fields keep their paging rules.
The account can store 64 shows and 128 stations.

Read `podcasts.subscriptions` for show IDs and `podcasts.in_progress` and `podcasts.unplayed` for counts across subscriptions.
Each preview includes `podcast_id` and an `episode` with progress.
`continuing` returns up to 12 started episodes. `latest` returns up to six unfinished episodes.
The show detail supplies `primary`, `next_episode` and `unplayed_count`. The primary action is `play`, `resume` or null.
Use `filter=all`, `played`, `unplayed` or `in_progress` on `GET /v1/podcasts/{id}/episodes`. The server filters before paging.

Read `radio.total`, `radio.favorites` and `radio.genres` for the station count and ordered groups.
Each entry in `radio.actions` supplies the station ID, stream availability in `listen` and up to 12 related station IDs.

### Home

For `view=home`, render `home.hero` in order and use `home.sections` for the rows below it.
The server applies the account's `homeRows` preference.
It omits hidden and empty shelves and appends any new rows missing from an older preference.
The Books preference also controls the Audiobooks row.
The albums preference also controls the two [history shelves](#shelves-from-listening-history).
A change to these settings changes the content revision for this account.

Each section has an `id`, a `title`, a `layout` and a full `total`.
Use `shelves[section.shelf]` for the visible items in a `continue`, `posters`, `squares` or `ranked` row.
The server sends the first page of each row. Read later items with [section pages](#section-pages).
For a non-null `more`, open the library view with the supplied `group` and `sort`.
For a `summary` row, use `home.summary`. The series count includes anime. The next episode uses `up_next_id`.

| `home.empty` | Action |
| --- | --- |
| `no_grants` | Request library access. |
| `no_titles` | Check the library scan. |
| `all_hidden` | Open the Home row settings. |
| `null` | Show the returned content. |

### Pinned lists

Every [pinned list](profile.md#pins-and-covers) with a title has a Home section after For you, in pinned order.
The layout is `posters`. The `id` and `shelf` are the list ID, and `title` is its name. The shelf holds 16 titles.

`more` names the view that opens the list: `{"view":"smart","list":"list-…","group":"all","sort":"rating"}`.
An ordinary list has `"view":"saved"` and `"sort":"manual"`. Other sections have no `view` or `list` in `more`.
To continue the row, use `view=home&section=list-…`.

Stream rules on shows, such as `resolution`, read the files of every episode. Such a pinned list can slow Home.

### Shelves from listening history

Home and Music each have two album shelves for the current account.

| Shelf | Title | Albums | Order |
| --- | --- | --- | --- |
| `on_this_day` | On this day | Played on today's date in an earlier year | Current month first, then most plays |
| `not_lately` | You haven't played in a while | Three or more track plays, none in the last 30 days | Most plays |

If fewer than four albums were played on this date in earlier years, `on_this_day` also takes the same day of earlier months.
The server reads dates in UTC from play events and from the last play of each track.
A shelf with fewer than four albums stays off both pages.

On Music, each shelf is an entry in `music.sections`, in the same shape as the other album shelves.
Open its `more` view with `view=library&group=albums&sort=on_this_day` or `sort=not_lately`.
On Home, the sections are `on-this-day` and `not-lately`, with the layout `squares` and the shelf keys above.

### Shelves about one subject

Home and Music also have four album shelves about what the account plays.

| Shelf | Title | Albums |
| --- | --- | --- |
| `most_played` | Most played in December (the month) | Most plays in the last calendar month. The current month if the last one has fewer than four albums. |
| `more_by` | More by *artist* | Albums of one of your ten most played artists, newest first |
| `more_in_genre` | More in *genre* | Albums of one of your five top genres, on the album or its artist |
| `more_from_label` | More from *label* | Albums of a record label among your most played, newest first |

The artist, genre and label stay the same for one UTC day. Each shelf needs four albums and holds at most 100.
They have the same shape as the history shelves. Take the title from the response.
On Home, the sections are `most-played`, `more-by`, `more-in-genre` and `more-from-label`.
A label comes from the file tags. The server reads it once a day. On the first visit that day,
`more_from_label` can be absent until a later request.

### Playlist files

| Request | Result |
| --- | --- |
| `GET /v1/music/playlists/{id}/m3u8` | The playlist as an M3U8 file |
| `POST /v1/music/playlists/import` | A new playlist from the text of an M3U or M3U8 file |

The `{id}` is `playlist-<uuid>` or the bare UUID. Only the owner of a playlist can export it.

Each entry has `#EXTINF` with the length in seconds, then `Artist - Title`.
The path is relative to the library folder. It never gives a location on the server.
If all folders of a library have the same parent, each path starts with the folder name.
A smart playlist exports the songs that its rules find at that moment, at most 500.
Tracks that the account cannot play are left out.

Send an import as JSON:

```json
{"op_id":"<uuid>","name":"Evening","content":"#EXTM3U\n..."}
```

Send a new `op_id` for each import. A retry with the same `op_id` makes no second playlist.
The body limit is 1 MiB. A file can have at most 500 entries.
The server compares the text of each path. It opens no file from the upload.

1. Match the end of the path against files in libraries that the account can see. The folder and the file name must agree. An entry that is only a file name must fit one track.
2. Else match the artist and title from `#EXTINF`. Lengths must agree within three seconds when both are known.
3. Without an artist, the length is required and only one track can fit.

| Field | Meaning |
| --- | --- |
| `playlist_id` | The new playlist, or `null` if no entry matched |
| `entries` | Entries in the file |
| `matched_by_path`, `matched_by_tags` | Entries that each step matched |
| `unmatched` | `line`, `path`, `title` and `seconds` of each other entry, as the file gives them |

The playlist holds one copy of each track, in the order of the file.

| Status and `code` | Cause |
| --- | --- |
| 400 `too_many_entries` | The file has more than 500 entries. |
| 400 `invalid_input` | The file has no entry, or the name is not valid. |
| 409 | The `op_id` was used for another change. |
| 413 | The body is larger than 1 MiB. |

### Section dashboards

Request `view=dashboard` with `group=movies`, `tv` or `books`. Set `library_id` for a single library.
Use library IDs for navigation and names for display. The response includes all granted libraries in the group.
The TV group includes anime. The Books group includes audiobooks.

Render the root IDs in `dashboard.hero` and the counts in `dashboard.summary`.
The count in `titles` excludes audiobooks. The separate `audiobooks` count includes them.
Read `dashboard.empty` for `no_grants` and `no_titles`.
Use the returned `dashboard.sections` order and each section's `layout`, `title`, `total` and `shelf`.
Send the fields in `more` to the browse route for a complete list. Omit null fields.

Each Continue row has its own limit of 24. A TV entry identifies the next episode and includes its season and series in `items`.
Suggestions match genres from recent activity. Without a match, the server shows rated titles that the account has not started.
The `movies` and `tv` dashboards also have [recommendation rows](#recommendation-rows).
For multiple libraries of the same type, the server includes up to 24 individual rows of 12 titles.

The Collections row uses `dashboard.collections`. Each entry includes the collection ID, name, visible count and a `more` query.
Look up `cover_item_id` in `items` for artwork.
Each row holds its first page. Read later items with [section pages](#section-pages).

### What is new in a show

The library sorted by `added` uses the same order. An artist without an album comes last.
Shows on Home and on the `tv` dashboard's Recently added rows are ordered by their newest episode.
There, an item can carry `recently_added`. Episodes added less than 12 hours apart count as one addition.

| `kind` | Meaning | Open |
| --- | --- | --- |
| `series` | The whole show is new | The show |
| `season` | A season is new | `season_id` |
| `episodes` | An existing season has several more | `season_id` |
| `episode` | An existing season has one more | `episode_id` |

### Recommendation rows

The `movies` and `tv` dashboards add these `posters` rows after Recently added. The TV rows include anime.
The `books` dashboard has none of them.

| Section `id` | Title | Titles | Order |
| --- | --- | --- | --- |
| `recently-released` | Recently released | Every title with a release date of today or earlier, watched or not. A series uses its first release. | Newest release |
| `because-ID` | Because you watched … | Unstarted titles like the finished title `ID` | See below |
| `top-unwatched` | Top unwatched | Unstarted titles with a primary rating of 70 or more | Highest rating |
| `starring-PERSON_ID` | Starring … | Unstarted titles with a person in a top-billed role | Highest rating |
| `directed-PERSON_ID` | Directed by … | Unstarted movies of a director | Highest rating |
| `created-PERSON_ID` | Created by … | Unstarted series of a creator | Highest rating |
| `genre-NAME` | More … | Unstarted titles in a favorite genre | Highest rating |

An unstarted title has no progress on any of its episodes, and the account does not dislike it.
A title counts as finished when the account finished it, or finished one of its episodes.

The server takes up to two Because you watched rows from the 10 latest finished titles. The first choice moves each day.
The list starts with the provider's recommendations that the account can see.
Titles with shared genres, directors, creators or top-billed actors follow. The list holds at most 48 titles.

A favorite genre or a frequent person appears in at least two finished titles.
The page has at most two genre rows, one Starring row, and one Directed by or Created by row.
Top unwatched appears only beside Suggested for you, because Top rated already holds those titles.

A row needs at least six titles that no row above it shows. The first 16 of them make the row.
A section page reads the complete list, so it can repeat a title of a row above.

### Section pages

A section page continues one Home, dashboard or Music row past its first page.
Send the request for that page again, and add `section` with the section `id` and an `offset`.
For a dashboard, keep its `group` and `library_id`. For Music, use the shelf key as `section` and keep `library_id`.

| Request | Result |
| --- | --- |
| `GET /v1/browse?view=home&section=movies&offset=16` | Recently added movies after Home's first 16 |
| `GET /v1/browse?view=dashboard&group=tv&section=recent&offset=16` | Recently added TV after the dashboard's first 16 |
| `GET /v1/browse?view=dashboard&group=movies&section=library-UUID&offset=12` | One library's row after its first 12 |
| `GET /v1/browse?view=dashboard&group=movies&section=collections&sort=title` | All collections by title. `sort` takes `count` (the default), `title`, `added` for the newest title in it, or `year` for its first title. `order` takes `asc` or `desc` |
| `GET /v1/browse?view=music&section=latest_releases&offset=16` | Latest releases after Music's first 16 |
| `GET /v1/browse?view=music&section=recently_played&offset=16` | Recently played albums after Music's first 16 |
| `GET /v1/browse?view=music&section=artists&offset=16` | More of Music's artist shelf after its first 16 |

Read the IDs in `shelves.results` and their records in `items`.
The response also has `total`, `next_offset` and `revision`. It has no `home`, `dashboard`, `music` or `libraries` content.
A Collections page adds `collections`, with the cards whose covers are in `results`.
A page has 24 entries by default and accepts up to 100.

Each page uses the order of the row's first page. Ties end on the item ID, or the collection ID for collections.
While the catalog stays the same, consecutive pages do not repeat or skip an item.
Start at the number of IDs in the row. An item that the account cannot see makes the row shorter, so the next page can repeat an ID.
Show a repeated ID once.

| Section | Order |
| --- | --- |
| `watching`, `reading`, `listening` | Latest qualifying activity |
| Home `movies`, `albums`, `books`, `audiobooks` | Newest addition, then newest year |
| Home `series`, `anime` | Newest episode |
| Home `artists` | Newest album |
| Home `top-rated` | Highest rating |
| Dashboard `recent`, `audiobooks`, `saved`, `saved-audiobooks`, `library-UUID` | Newest addition, with descending IDs |
| Dashboard `suggested` or `top-rated` | Highest rating, then newest addition |
| `collections` | Most titles, then name |
| [Recommendation rows](#recommendation-rows) | As the recommendation table states |

Compare `revision.content` with the page that listed the row.
A different value means the catalog changed. Discard the section page, read Home or the dashboard again, and continue from the new row.
A `library-UUID` row needs a library of the group inside the request's scope.

For Roulette, send the fields in `dashboard.roulette` to the browse route.
The server excludes started and completed titles. Any episode activity, including specials, excludes its series.
Set `limit` up to 30 to draw several titles in random order, for example to fill a spinning reel.
To narrow the draw, add `genre`, `keyword`, `decade`, `min_rating` (the primary rating, 0 to 100) or `max_minutes`.
`max_minutes` leaves out movies longer than that and movies with no known runtime. It never leaves out series.
Set `filter` to `unwatched_everyone` to draw only titles that no account on the server has started.
If the field is null, hide the action. If access or progress changes before selection, the result can be empty.

### Video details

Request `GET /v1/browse?view=detail&id=UUID` for a movie, TV series, anime, season or episode.
Set `library_id` to restrict the page and its links to one library.
Use `detail.item_id` to find the requested record in `items`.
The server can return a play target outside the current page of episodes.

Use `detail.primary.action` for the Play, Resume or Replay button. Hide the button when `primary` is null.
The target has an `item_id`, a `position_ms` and optional episode fields `season` and `number`.
Omit the time label if `position_ms` is null. A movie can resume in a later part without a known total position.
Send the requested record to [video playback intent](client.md#video-playback-intent) so the server checks the latest progress and access.
Use `start` for Replay and `resume` for Play or Resume.

Render `detail.sections` in order. Each section has a title, layout, total, shelf and optional `more` query.
Send that query to the browse route without null fields. For another page of episodes, append the returned shelf in order.
Use `detail.previous_id` and `detail.next_id` to navigate between seasons or between episodes.

| Layout | Data |
| --- | --- |
| `seasons` | Read season IDs from `shelves.children`. Open a season to read its episodes. |
| `episodes` | Read `shelves[section.shelf]`. A single season with up to 200 episodes uses `previews` on the series page. |
| `cast` | Read `details.cast` on the requested item. |
| `extras` | Read `details.clips` on the requested item. |
| `posters` | Read `shelves[section.shelf]` for collection members, other directing or creator credits, or related titles. |

Collection members appear in release year order. The director row links to the person's complete visible credits.
The related row preserves the order of local matches from Heya Metadata and removes duplicates.
If there are no local matches, the server ranks other titles by shared genres and rating.
Each poster row contains at most 16 titles.

### Restore a queue

Send up to 100 queue IDs or [music mix](sonic.md) tracks to `POST /v1/browse/resolve` as `{"ids":["UUID"]}`.
Read `shelves.results` for the requested order, including repeated IDs. The server omits inaccessible entries.
The `items` array includes display records and parents, such as a track's album and artist or an episode's season and series.
For audiobook chapters, look up each ID in the optional `chapters` array. Each record contains the usual
[chapter fields](client.md#audiobook-chapters-and-progress), `kind: "chapter"` and the book UUID in `parent_id`.
The book is in `items`. Only the requested chapters appear, even for books with hundreds of chapters.
Get a fresh playback session for the selected file.

### Library and saved filters

The server returns rows that satisfy every supplied filter.
Use the identifiers from the `options` and facet responses.

| Parameter | Values and source |
| --- | --- |
| `filter` | One quick filter from `options.filters` |
| `genre`, `country`, `studio` | One indexed genre, country code, or studio from enrichment |
| `keyword` | One movie or series keyword, compared without case. No filter list offers keywords. Take one from the `keywords` of an item. |
| `year`, `decade` | One year or decade start such as `1990`. The library and enrichment supply years. |
| `content_rating` | One certification from enrichment or a local override |
| `collection` | One collection ID from enrichment |
| `person` with `role` | A person ID and one role from `director`, `actor`, `writer`, or `producer` |
| `q` | A title or search term |
| `type` | A root row type from `options.types` |
| `filters` | [Combined filters](#combined-filters) as a JSON object |

These single parameters and `filters` apply together.

| Quick filter | Matches |
| --- | --- |
| `unwatched`, `in_progress`, `watched` | The current account's watch state. A series is watched when all available episodes are finished. |
| `uhd` | A video stream at least 3,840 pixels wide or 2,160 pixels tall |
| `hdr`, `dolby_vision`, `hdr10_plus` | Probe evidence for high dynamic range (HDR) and its formats |
| `atmos` | An audio stream with an Atmos profile |
| `unmatched` | An enrichment result that found no match or needs a selection |
| `duplicates` | Multiple active source files at the same item position |

### Combined filters

Set `filters` to a JSON object to choose several values at once. A title must satisfy every field.
It satisfies a field with several values when it matches any one of them.
Omit a field, or send an empty list, to leave it unfiltered.

```json
{"genre":["Drama","Crime"],"year_from":1990,"resolution":["2160p","1080p"],"audio_language":["eng"],"watched":["unwatched"]}
```

| Field | Value |
| --- | --- |
| `genre`, `country`, `studio`, `network`, `status` | List of facet `id` strings |
| `content_rating`, `collection`, `year`, `decade` | List of facet `id` strings |
| `director`, `actor`, `writer`, `producer` | List of person IDs |
| `year_from`, `year_to` | Numbers. Both years are included. |
| `min_rating` | Lowest primary rating, from 0 to 100 |
| `max_minutes` | Longest movie in minutes |
| `watched` | List of `unwatched`, `in_progress` and `watched` |
| `resolution` | List of `2160p`, `1080p`, `720p` and `sd` |
| `hdr` | List of `dolby_vision`, `hdr`, `hdr10`, `hdr10_plus`, `hlg` and `sdr` |
| `video_codec`, `audio_codec` | List of facet `id` strings, such as `hevc` or `dts_hd` |
| `audio_language`, `subtitle_language` | List of language codes. The server accepts `en`, `eng` and `en-US` as `eng`. |

`max_minutes` omits movies that are longer or have no known runtime. It never omits series.
A series matches a stream field when one of its episodes matches.
Different stream fields can match different files of a title.
Subtitles include embedded, separate and downloaded tracks.
`hdr10` matches every picture with a PQ transfer, including HDR10+.

Each list holds up to 50 values, and the parameter holds up to 8,192 characters.
The first page returns the object in `filters`. A client can save it and send it again.
The server does not store library filters.

`view=library` accepts `filters` for movies, series, anime and music, not for books.
For `group=music` (artists), `albums` and `songs` these fields count. Any other field returns `400`.

| Field | For music |
| --- | --- |
| `genre` | As the single parameter: a song also has the genres of its album and artist |
| `year`, `decade`, `year_from`, `year_to` | The year of the album, also for its songs. Artists have none. |
| `audio_codec` | An album or artist matches when one of its songs has such a file |
| `played` | `true` or `false`: whether this account played the song, or a song of the album or artist |

Song views also take [mood and tempo parameters](#song-lists).
`view=saved` accepts it for any group. A title without the property of a field does not match.
Other views return `400`.

### Library and saved sorts

Set `sort` to one of the following fields.
Set `order` to `asc` or `desc`.
The server puts missing values last and breaks ties by item ID in the selected direction.

| Sort | Source |
| --- | --- |
| `title` | The metadata sort title or the display title with a leading “The,” “A,” or “An” removed |
| `artist` | Artist sort title, then album sort title. Only available for `view=library&group=albums`. |
| `year`, `release` | The indexed year and enrichment release date |
| `rating`, `critic_rating`, `audience_rating` | Enrichment ratings on a common scale. IMDb takes precedence for the general rating. |
| `content_rating` | The certification label |
| `duration` | Probe duration or enrichment runtime |
| `resolution`, `bitrate` | Highest available resolution and container bitrate from probes. A library's songs have neither. |
| `added` | The date when the server added the title to the browse index |
| `progress`, `viewed` | The current account's completion fraction and latest progress timestamp |
| `random` | A stable order for the integer `seed`. Reuse the seed across pages. |
| `plays` | Number of qualifying plays by this account. Albums and artists include all their visible tracks. |

`newest` and `oldest` are aliases for `year` with descending and ascending defaults.

### First page and facets

Read `total` on the first library or saved page for the count after all filters.
When sorted by title, `letters` contains `{letter, offset}` in result order.
The offset is the zero-based row where that letter starts.
The title index folds accents and groups digit and symbol titles under `#`.

A count of many titles takes longer than one page of them. Send `later=true` with the first library page to get the titles at once.
If the answer then has `totals_pending`, it has no `total`, `letters` or `options`. Send the same request with `part=totals` instead of `later=true` to read them without titles.
Until they arrive, read further pages with `next_offset`. An answer without `totals_pending` is complete.

`options` describes the granted group or library before active filters and list membership.
Its `filters` contains `{id, count}` entries with positive counts.
Its `fields` and `sorts` contain identifiers with data.
Its `types` contains `{id, label}` entries for the available root view.

Use `view=facets` with the same `group` and `library_id` to list values for a field.
Use `field` with `genre`, `year`, `decade`, `content_rating`, `collection`, `director`, `actor`, `writer`, `producer`, `country`, `studio`, `network`, or `status`.
For music, `audio_codec` works for artists, albums and songs.
For movies, series and anime, also use `resolution`, `hdr`, `video_codec`, `audio_codec`, `audio_language`, or `subtitle_language`.
Optional `q` narrows labels with case and accents folded.
The response contains `values` with `{id, label, count}` entries and a `next_offset`.
Labels sort alphabetically. Years and decades sort newest first. Resolutions sort largest first.
People sort by descending title count, then by name.
Counts cover the granted group or library and ignore active filters. A series counts once.

### Item fields

| Fields in `items` | Meaning |
| --- | --- |
| `added_at`, `viewed_at` | Index addition time and the current account's latest progress time in ISO 8601 format |
| `content_rating` | The enrichment certification or local override |
| `duration_ms`, `runtime_minutes` | Source duration or known runtime, and enrichment runtime in minutes |
| `resolution` | A video size label such as `2160p` |
| `hdr`, `dolby_vision`, `hdr10_plus`, `atmos` | True when the active probes contain evidence for the format |
| `watch_state`, `position`, `unit`, `finished` | The current account's watch state and saved position |
| `next` | The selected episode or audiobook chapter and its resume position |
| `reader`, `locator` | The selected document source and the account's saved EPUB position |
| `rating`, `ratings` | The general numeric rating and the available provider ratings |

## Defaults

The library opens in ascending title order.
Saved titles open in descending year order.
Title, artist, and content rating default to ascending. Other sorts default to descending.
The default random seed is zero.

Start at offset zero. Pass `next_offset` as `offset` in the next request.
A null value means the end. Library, saved, search, and facet pages default to 60 entries and accept up to 100.
Section pages default to 24 entries.
Artist details page through 100 releases. Other detail pages return up to 200 children at once.
A series preview can include one representative episode per season. Open a season for its episodes.

## Failure modes

A request for an inaccessible library returns `404`.
An invalid filter, facet, sort, or section returns `400`.

Compare the revision on Home with `GET /v1/browse/revision`.
A changed `content` value indicates different library content. Reload the selected shelves.
When `grants` changes, discard protected history and local image references and request a fresh catalog.
Requests recheck grants independently. A revision is never an access token.

## Source

The index updates in the same transaction as inventory, probe, and metadata changes.
The [database schema](../migrations/0001_heya.sql) defines the index and its update triggers.
Existing film bundles can gain collection links on their next enrichment pass.
The browse index uses the PostgreSQL `pg_trgm` and `unaccent` extensions.

Run `make backend-test` for the regular disposable integration tests.
Run `make backend-scale` for browse tests with 400,000 tracks and 50,000 films, plus enrichment and sonic search tests.
These tests use generated data in disposable PostgreSQL containers.

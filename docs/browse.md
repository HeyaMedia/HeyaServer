# Browse and search

This page is for developers who build pages of titles: Home, a library, a search, a film or a show. One request returns the titles and what surrounds them. The server applies the account's access, so a client never sees a title that the account may not open.

Send the token of the [sign-in](client.md#sign-in) with each request.

## Contents

- [Views](#views): all pages in one table
- [Home](#home), [pinned lists](#pinned-lists), [dashboards](#section-dashboards), [recommendation rows](#recommendation-rows), [more of a row](#section-pages)
- [Video details](#video-details) and [people](#people)
- [Search](#search)
- [Filters](#library-and-saved-filters), [combined filters](#combined-filters), [sorts](#library-and-saved-sorts), [totals and facets](#first-page-and-facets)
- [Books](#books), [podcasts and radio](#podcasts-and-radio)
- [Restore a queue](#restore-a-queue)
- [Item fields](#item-fields), [defaults](#defaults), [failure modes](#failure-modes)

Pages of their own: [music](music.md), [lists and smart lists](lists.md), [upcoming and missing titles](upcoming.md).

## Views

| Request | What to render |
| --- | --- |
| `GET /v1/browse?view=home` | Granted libraries, catalog counts, featured titles, ratings, progress and recent shelves. At least two of the five featured titles have a local trailer, if the next good ones offer it. The two titles watched last keep their place, and no kind leaves the banner for it |
| `GET /v1/browse?view=dashboard&group=tv` | Ordered TV and anime sections, recent activity and library destinations |
| `GET /v1/browse?view=library&group=movies&sort=added` | Recent films across libraries |
| `GET /v1/browse?view=library&group=tv&library_id=UUID` | One granted TV or anime library |
| `GET /v1/browse?view=search&q=night%20ferry` | A [search overview](#search) with a preview and count for each group |
| `GET /v1/browse?view=search&q=night%20ferry&group=albums` | One page of matching albums |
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

## Home

For `view=home`, render `home.hero` in order and use `home.sections` for the rows below it.
The server applies the account's `homeRows` preference.
It omits hidden and empty shelves and appends any new rows missing from an older preference.
The Books preference also controls the Audiobooks row.
The albums preference also controls the two [history shelves](music.md#shelves-from-listening-history).
A change to these settings changes the content revision for this account.

Each section has an `id`, a `title`, a `layout` and a full `total`.
Use `shelves[section.shelf]` for the visible items in a `continue`, `posters`, `squares` or `ranked` row.
The server sends the first page of each row. Read later items with [section pages](#section-pages).
For a non-null `more`, open the library view with the supplied `group` and `sort`.

| `home.empty` | Action |
| --- | --- |
| `no_grants` | Request library access. |
| `no_titles` | Check the library scan. |
| `all_hidden` | Open the Home row settings. |
| `null` | Show the returned content. |

## Pinned lists

Every [pinned list](profile.md#pins-and-covers) with a title has a Home section after For you, in pinned order.
The layout is `posters`. The `id` and `shelf` are the list ID, and `title` is its name. The shelf holds 16 titles.

`more` names the view that opens the list: `{"view":"smart","list":"list-…","group":"all","sort":"rating"}`.
An ordinary list has `"view":"saved"` and `"sort":"manual"`. Other sections have no `view` or `list` in `more`.
To continue the row, use `view=home&section=list-…`.

Stream rules on shows, such as `resolution`, read the files of every episode. Such a pinned list can slow Home.

## Section dashboards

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

## What is new in a show

The library sorted by `added` uses the same order. An artist without an album comes last.
Shows on Home and on the `tv` dashboard's Recently added rows are ordered by their newest episode.
There, an item can carry `recently_added`. Episodes added less than 12 hours apart count as one addition.

| `kind` | Meaning | Open |
| --- | --- | --- |
| `series` | The whole show is new | The show |
| `season` | A season is new | `season_id` |
| `episodes` | An existing season has several more | `season_id` |
| `episode` | An existing season has one more | `episode_id` |

## Recommendation rows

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

## Section pages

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

## Video details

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

## People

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

## Search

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

## Library and saved filters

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

## Combined filters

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

Song views also take [mood and tempo parameters](music.md#song-lists).
`view=saved` accepts it for any group. A title without the property of a field does not match.
Other views return `400`.

## Library and saved sorts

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

## First page and facets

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

## Books

Book and audiobook detail pages include `reading`. Use `reading.primary` with the item's `reader` or `next` chapter.
The actions are `read`, `continue`, `play`, `resume` and `replay`. Null means unavailable.
Use `reading.restart` for restart availability. `reading.sections` excludes the open title and returns up to 12 other titles per shelf.

## Podcasts and radio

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

## Restore a queue

Send up to 100 queue IDs or [music mix](sonic.md) tracks to `POST /v1/browse/resolve` as `{"ids":["UUID"]}`.
Read `shelves.results` for the requested order, including repeated IDs. The server omits inaccessible entries.
The `items` array includes display records and parents, such as a track's album and artist or an episode's season and series.
For audiobook chapters, look up each ID in the optional `chapters` array. Each record contains the usual
[chapter fields](client.md#audiobook-chapters-and-progress), `kind: "chapter"` and the book UUID in `parent_id`.
The book is in `items`. Only the requested chapters appear, even for books with hundreds of chapters.
Get a fresh playback session for the selected file.

## Item fields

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

- [Browse](../src/http/client/browse/)
- [Tests](../tests/service/browse.rs)

## Find films and series by their story

With the default sort, a search of three or more words can find a film or series by its description.
This also works for anime. Use a sentence in Danish or English, for example “a lighthouse keeper stranded in a storm”.
A title or literal word match ranks above a description. Other sort orders keep their usual matches.
Shared words count more when they occur in fewer of the titles you can see.
The server checks library access, age limits and search filters before it compares descriptions. It checks them again when it reads the page.

This feature needs the PostgreSQL `vector` extension (pgvector) and the Heya worker.
The worker uses the title, overview, tagline, genres, keywords and themes that are already in the library.
It encodes the plot separately from genres, keywords and themes, then combines them into one vector. A long plot can no longer crowd out its keywords. Titles and taglines still count for shared words.
It checks for changes every 15 minutes. Existing vectors remain available during the refresh.
When a film or show has no related titles from the catalog, **More like this** compares these vectors within the same kind. If it finds none, it compares genres and ratings.
Each vector has 384 numbers. As with music, PostgreSQL stores the numbers in an array and pgvector compares them by cosine distance.

The worker downloads [Multilingual MiniLM](https://huggingface.co/sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2) and its tokenizer, about 479 MB in total.
The model uses the Apache 2.0 license. Both processes need access to the same `models/video` folder under `HEYA_DATA_DIR`.
Heya checks both files against their SHA-256 checksums. Search text and library descriptions stay on the server.
ONNX Runtime uses a graphics chip when it gives comparable results faster than the processor.
If the model, extension or index is unavailable, title search still works.

## Facts about a title or a person

Use `GET /v1/items/{id}/facts` for a film, series or album. Use `GET /v1/people/{id}/facts` for a person.
Show the page while these requests run. When `state` is `pending`, wait `retry_after` seconds before trying again. Limit retries to a few attempts.

MusicBrainz links soundtrack albums to films and series in both directions.
Wikidata supplies awards, nominations, source works, filming locations, story settings and series order.
The nomination count includes wins. A series position comes from an explicit number. Gaps in the catalog do not imply an ending.

Show each group's `sources` with its license. Empty groups are absent.
Open a link's `item` only when present. Heya checks library access and age limits before it supplies an ID.
A book can match an edition by its Open Library work ID.

# Correct matches and details

Heya matches most titles by itself and leaves the doubtful ones to an administrator. This page explains the review list, corrections by hand and their API routes.

[How Heya matches titles](enrichment.md) explains the rules behind the matches.

## Contents

- [In the client](#in-the-client)
- [Edit details and pictures](#edit-details-and-pictures)
- [Read the review list](#read-the-review-list), [approve in bulk](#approve-in-bulk), [fix what is certain](#fix-what-is-certain)
- [Assign files by hand](#assign-files-by-hand)
- [Season numbering](#season-numbering)
- [Short songs](#short-songs)
- [Lookup state and retries](#lookup-state-and-retries)

## In the client

Open **Settings** → **Matches**. **Needs you** lists the files that wait for an answer, and **All matches** lists every file.

1. Choose a title in the review list.
2. Compare its files, names and IDs with the suggestions.
3. Choose the right suggestion, or search for another record.
4. If no record exists, dismiss the title.

A dismissed title stays away until its files or its record change.
The server refuses a decision when the title changed in the meantime. Look at the new state and decide again.

A match by hand wins over every automatic rule. For 30 days, you can take back matches that the server accepted.

## Edit details and pictures

An edit wins over the values of the provider, of NFO files and of tags until you reset it. A refresh or a scan keeps it.

| Route | Purpose |
| --- | --- |
| `GET /v1/admin/metadata/{id}/fields` | Read each field, its source and its reset value |
| `PATCH /v1/admin/metadata/{id}/fields` | Save fields, or reset them with `null` |
| `GET /v1/admin/metadata/{id}/artwork` | List the known pictures and the current choices |
| `PUT /v1/admin/metadata/{id}/artwork/{slot}` | Choose a listed picture with `{"picture":"<id>"}` |
| `POST /v1/admin/metadata/{id}/artwork/{slot}/upload` | Upload a picture as the request body |
| `DELETE /v1/admin/metadata/{id}/artwork/{slot}` | Remove the chosen or uploaded picture |

`GET /v1/admin/libraries/{id}/metadata/tree` walks a library. Without `parent` it lists the top, and with it the items below one.
`GET /v1/admin/metadata/{id}/path` names an item and the items above it.

`GET /v1/admin/libraries/{id}/metadata/search` finds items of every level by a part of the name in `q`, by `state`, `edited` and `missing_picture`.
With `count=true` the answer has `total`, unless counting takes too long.

Save fields with a body like this example:

```json
{"fields":{"sort_title":"Harbor 1","genres":["Action"],"tagline":null}}
```

The answer is the same as the field read:

```json
{"id":"…","kind":"movie","revision":"2026-12-22T08:27:31Z","fields":[
  {"name":"genres","value":["Action"],"edited":true,"source":"edit","provider":null,"reset_value":["Drama"]}
]}
```

`source` is `edit`, `provider`, `nfo`, `file` or `none`.

| Kind | Fields |
| --- | --- |
| Movie, series | `title`, `sort_title`, `original_title`, `original_language`, `year`, `release_date`, `overview`, `tagline`, `content_rating`, `genres`, `keywords` |
| Season | `title`, `sort_title`, `year`, `release_date`, `overview` |
| Episode | `title`, `sort_title`, `original_title`, `release_date`, `overview`, `content_rating` |
| Artist | `title`, `sort_title`, `overview`, `genres` |
| Album | `title`, `sort_title`, `year`, `release_date`, `overview`, `genres`, `album_type`, `label` |
| Track | `title`, `sort_title`, `genres` |

`album_type` accepts `Album`, `Single`, `EP`, `Broadcast` or `Other`. `release_date` uses `YYYY-MM-DD`.

The artwork list has this form:

```json
{"slots":[{"slot":"poster","state":"upload","url":"/v1/items/…/artwork/poster?w=480&v=578e4f5ee505"}],
 "pictures":[{"id":"a1","slot":"poster","source":"tmdb","language":"en","width":1000,"height":1500,
   "preview":"https://image.tmdb.org/t/p/w342/abc.jpg","selected":false}]}
```

Slots are `poster`, `backdrop` and `logo` for movies, series and artists. Seasons, albums and tracks have `poster`.
Episodes have `still`. Album covers and artist pictures use `poster`.

An upload accepts JPEG, PNG or WebP, up to 15 MiB, 8000 pixels per side and 40 million pixels.
The server decodes the picture, writes it again as WebP without metadata and keeps it in `HEYA_DATA_DIR/uploads`.
It never writes beside the media files.

## Read the review list

`GET /v1/admin/libraries/{id}/review` lists the titles of a library with their files and suggestions.

| Parameter | Effect |
| --- | --- |
| `q` | Search by title, series, artist or item ID |
| `kind` | `artist`, `album`, `track`, `movie`, `series`, `season`, `episode`, `book` or `audiobook` |
| `group` | One of the groups below |
| `later=true` | Return the rows at once. If `counts_pending` is true, send the request again with `part=counts`. |
| `songs=true` | Add the songs of the nearest edition to each album candidate |
| `accepted=automatic` | List what the server accepted by itself, with `batch` to take it back |

| Group | Meaning |
| --- | --- |
| `clear` | One candidate that agrees. Approval accepts exactly these |
| `one` | One candidate, but something differs |
| `same_name` | Several candidates with the item's title |
| `several` | Several other candidates |
| `none` | No candidates |
| `unread` | The server has not read the candidates yet |

The numbers in `counts` follow the same filters. The server sorts waiting items in the background and never accepts one because of its group.

| Field | Content |
| --- | --- |
| `path` | The file, for an item with one file |
| `folder`, `files` | The folder that holds the files of the item, and their number |
| `file_id` | The first of these files, to make a sample of it |
| `parsed` | `title`, `year`, `season`, `episodes`, `absolute`, `disc`, `track` |
| `reason_text` | The reason in words. Show it as it is. |
| `candidates` | The choices, the best one first. `why` lists what agrees and what does not. |
| `candidates_pending` | The server still reads the candidates. Ask again after a few seconds. |
| `conflict` | What the file, folder, tags, NFO file and Heya say, when they disagree |

```json
{"choice":"…","provider_id":"…","kind":"movie","title":"The Lighthouse Keepers","year":2004,"artist":null,"note":null,
 "poster":"https://image.tmdb.org/t/p/w342/abc.jpg","runtime_minutes":77,"sure":false,"details_pending":false,
 "why":["The title is the same.","There is no year to compare.",
        "The runtime agrees: 77 minutes.","3 candidates have this title."]}
```

- `note` tells candidates of one name apart, such as the type or the country of a release.
- `details_pending` means that a candidate still misses details.
- A song candidate has its first `album`, and `duration_ms` beside `duration_here_ms`.
- The `poster` of a music candidate can answer 404 when nobody has the cover.

| Route | Purpose |
| --- | --- |
| `POST /v1/admin/metadata/{id}/select` | Accept a candidate with `{"choice":"…"}` |
| `POST /v1/admin/libraries/{id}/review/select` | Accept candidates of up to 200 items. Each result is `selected`, `review_changed` or `not_found`. |
| `POST /v1/admin/libraries/{id}/review/approve` | [Accept every clear item](#approve-in-bulk) |
| `POST /v1/admin/libraries/{id}/review/undo` | Take back a `batch` or a run |
| `GET /v1/admin/metadata/{id}/match` | Confidence, reasons and the item that needs review |
| `GET /v1/admin/metadata/{id}/matches` | Search for other records with `q`. Episodes and seasons stay within their series. |
| `GET /v1/admin/metadata/{id}/review` | The state and the `version` of one item |
| `POST /v1/admin/metadata/{id}/review` | Decide with that `version`: `keep`, `reject` or `reopen` |
| `POST /v1/admin/files/{id}/sample` | Make a sample of 30 seconds to listen to |

`keep` says that the matched record is right, until its files or record change. `reject` leaves the item without a match. `reopen` takes back either.

A sample returns a `url` that works for 10 minutes without a sign-in. It begins about a third into the file, sends AAC and counts as no play. A file without sound returns 409 with `no_sound`.

An NFO file that names another title is no conflict when one of its IDs belongs to the matched record.

## Approve in bulk

An item is accepted when it has one candidate and that candidate agrees:

- The titles agree. Case, punctuation, width and accents are ignored. Bracketed remix and edition words must agree.
- For albums and songs, the artist agrees when both sides name one. Other scripts that the service lists as aliases count.
- For movies and series, the years differ by one at most.

All fields are optional. Use `dry_run` to see the count before you accept.

```json
{"kind":"movie","ids":["…"],"dry_run":true,"limit":100,"after":"…"}
```

One request examines at most 200 items. Send `next` as `after` while `remaining` is more than zero.
Dismissed items are not examined.

```json
{"dry_run":true,
 "accepted":[{"id":"…","title":"The Paper Moon Hotel","artist":null,"year":2008,
              "candidate":"The Paper Moon Hotel","candidate_year":2008,"candidate_artist":null}],
 "skipped":[{"id":"…","title":"Harbor","reason":"several_candidates"}],
 "remaining":0,"next":null}
```

The reasons are `no_candidates`, `several_candidates`, `kind_mismatch`, `title_differs`, `artist_differs`, `year_differs`, `candidates_unavailable` and `review_changed`.

## Fix what is certain

| Route | Purpose |
| --- | --- |
| `POST /v1/admin/libraries/{id}/review/fix` | Look at what could be fixed, or fix it |
| `GET /v1/admin/libraries/{id}/review/fix` | Read the newest run |
| `PATCH /v1/admin/libraries/{id}/review/fix` | `pause`, `resume` or `cancel` a `run`, or let a model look at what is left with `ask` and `stop_asking` |

A run looks at every open item of a library and shows what it could match. Nothing changes until you confirm.

1. Send `{"dry_run":true}`, with a `kind` if you want only albums or songs. This changes nothing. The run goes on after the answer.
2. Read the run until its `state` is `found`. `rules` and `left` have a count for each reason and kind, with up to 20 examples.
3. Show that to the person. Then send `{"dry_run":false,"run":"…"}`. The run takes only what it showed, and leaves out what changed since.
4. Send the `run` as `undo` to the library's `review/undo` to take it back. This works for 30 days. Repeat the call while `remaining` is above zero.

For an album or song, title and artist must agree, or no rule but `only` takes it. The year decides only between equals.

| Rule | What speaks for the record |
| --- | --- |
| `songs` | Every file is a song of one edition, by title and length |
| `length` | The song has the same length. The nearest one is taken. |
| `most_songs` | More than half of the files are songs of one edition, by title and length |
| `song_count` | An edition has as many songs as the album here, and more than one |
| `edition` | The album is matched already and has the title of the record. Only the lengths fit no edition. It keeps its record. |
| `only` | It is the only candidate, and what is known agrees. `review/approve` accepts the same ones. |
| `model` | The AI provider is sure, and the title or the artist agrees |
| `model_likely` | The AI provider finds it likely, or is sure while neither title nor artist agrees |

### Let a model look at what is left

This needs the [AI provider](admin.md#ai-provider) with its task `tidy` turned on. It suggests matches. It does not rename a file, and it makes up no titles.

1. When the run is `found`, send `ask`. `to_ask` says how many titles are still to be looked at, and `asked` how many are done. `asking` is true until it ends.
2. `stop_asking` ends it. What was suggested stays. It also ends when the administrator who asked turns AI off or is no administrator any more, and after three answers in a row that nobody can use. When it ends before it is done, `asking` is false and `ai_trouble` has the [code](assistant.md#ask-a-question).
3. Suggestions are in `rules` as `model` and `model_likely`, with up to 200 examples. `why` is what the model says about one.
4. Send the start again with `"dry_run":false`, the `run`, and what to take: `rules` for whole groups, `items` for single titles. Without either, everything is taken except what a model suggested.

A run with suggestions that nobody took goes back to `found`. `undo` takes them back like the others.

The model picks one of the records that the search found, or none. It looks only at titles left with `title_differs`, `artist_differs`, `year_differs`, `several_candidates` or `songs_differ`. A song whose length does not fit is never suggested.
The provider gets the title, artist, year, length and songs, the name of one file without its folders, and the candidates.

A run never touches a title that a person chose, rejected or took back, or an album with a file that a person assigned. It does not look at titles that no provider knows. A title that changed while the run looked is left alone as `changed`.
Only one run at a time goes on in a library. It gives way to the normal matching.

## Assign files by hand

Use this for a file that Heya cannot recognize, or that it put in the wrong place. It works for movies, series, anime and music.

- The choice stays with the file through scans, moves and new names. It wins over the name, the tags and NFO files.
- A new file at the same place does not inherit it.
- After you undo it, Heya reads the file by its name again.

| Route | Purpose |
| --- | --- |
| `GET /v1/admin/libraries/{id}/files` | List unrecognized or assigned files |
| `GET /v1/admin/libraries/{id}/files/matches?q=` | Search movies, series or albums |
| `GET /v1/admin/libraries/{id}/files/matches/{record}/parts` | List seasons, episodes, editions or songs |
| `POST /v1/admin/libraries/{id}/files/assign` | Assign files |
| `POST /v1/admin/libraries/{id}/files/unassign` | Undo assignments |

1. List the files with `?state=unrecognized`, which is the default. `assigned` and `all` also work, with `q` for a part of the path.
   To correct a recognized file, use `?state=all&item_id=ITEM`.
2. Choose the target. Use `item_id` for a movie, series or album that the library has.
   For any other, search with `?q=`, with `year` or `artist` to narrow it, and use `provider_id`.
3. Send the assignment. Episodes need `season` and `episodes`. Songs need `track`, and `disc` when it is not 1.

A file row and a search result look like these examples:

```json
{"total":1,"files":[{"file_id":"…","path":"stuff/pilot.mkv","folder":"stuff","size_bytes":19413,
  "duration_ms":630000,"reason":"unrecognized_name",
  "reason_text":"Heya could not tell what this file is from its name or tags.","assigned":false,
  "parsed":{"title":null,"year":null,"season":null,"episodes":[],"absolute":null,"disc":null,"track":null},
  "items":[{"id":"…","kind":"episode","label":"Night Ferry · S1 E1 · Pilot"}]}]}
```

```json
[{"provider_id":"…","kind":"tv","title":"Night Ferry","year":2008,"artist":null,
  "poster":"https://image.tmdb.org/t/p/w342/abc.jpg","runtime_minutes":null,"item_id":null}]
```

A search answers within five seconds with what it has by then. The list can be empty or short.

The parts of a series are its seasons, and the parts of a season are its episodes. An album has editions, and an edition has songs.

```json
[{"kind":"episode","provider_id":"…","title":"Pilot","season":1,"disc":null,"number":1,
  "date":"2008-09-09","duration_ms":4920000}]
```

Send at most 200 files. `target.artist` replaces the album artist of a new album.
`title`, `track_artist` and `part` are optional for each file.

```json
{"target":{"provider_id":"…"},"files":[{"file_id":"…","season":1,"episodes":[1]}]}
```

```json
{"files":[{"file_id":"…","item_id":"…"}],"match_queued":true}
```

`match_queued` shows that the server queued the picked record for an item that did not have it.
The request returns `409` with `file_unavailable`, `wrong_record_kind` or `record_pending`. Retry `record_pending` after a moment.

Unassign takes `{"file_ids":["…"]}` and returns the files that had an assignment in the same form.
Watch state follows the catalog rules for files that move between items.

### Choose the artist

The first artist in the credit of the chosen record decides the artist. An artist of the library with that record, or one of that name without a match, takes the album. Otherwise Heya makes a new artist.

To choose the artist yourself, send one of these in `target`:

- `item_id` of an artist: Each file keeps its album and numbers, and the album moves to that artist.
- `provider_id` with `artist_id`, an artist of the library
- `provider_id` with `artist_record_id`, an artist record

An album of the library moves only if the files are all that it holds, or if you choose the artist. Albums and songs keep their IDs, so plays, ratings and playlists stay.

## Season numbering

A file can sit on the wrong episode although its name has an episode number. These routes show such seasons and move the files. Nothing moves until you send a move.

| Route | Purpose |
| --- | --- |
| `GET /v1/admin/libraries/{id}/seasons/review?offset=&limit=` | List the seasons with doubtful files, in TV and anime libraries |
| `GET /v1/admin/seasons/{season_id}/numbering` | Compare each file of a season with the evidence |
| `POST /v1/admin/seasons/{season_id}/numbering` | Move files to other episodes |
| `POST /v1/admin/seasons/{season_id}/numbering/undo` | Undo the latest move made from the season |
| `POST /v1/admin/seasons/{season_id}/numbering/keep` | Keep the numbering until the files change |

### Evidence

A title inside the video that names the current episode clears the file. The title in the NFO file is information only. It can be a copy of our own record.

| `evidence` | Meaning |
| --- | --- |
| `both` | The title inside the video and an NFO ID name the same other episode |
| `video_title` | Only the title inside the video names another episode |
| `id` | Only an NFO ID names another episode |

Only `both` is certain enough to select in advance.
Files that a person assigned are not doubted.

### Seasons with doubtful files

The list orders seasons by their number of `both` files, then `video_title`, then `id`.
The server compares a library only when an administrator opens its list, one library at a time.
`pending` means that the comparison still runs. The counts can be empty, old or incomplete. Ask again after a few seconds.
The list and the season views count the same files.

```json
{"pending":false,"total":80,"seasons":[{"series_id":"…","series_title":"Night Ferry","season_id":"…",
  "season_number":1,"season_title":"Season 1","poster":"…","disagreeing":10,"both_files":9,
  "video_title_files":0,"id_files":1,"files":12,
  "reason":"10 of 12 files disagree. For example: The title in the video and the ID both say that …"}]}
```

### One season

Each file has its current episodes, the proposed episodes, and the titles from the video and the NFO file.
`proposed` is empty when the evidence does not point to one place.
A proposed episode without `id` has no entry in the library yet.
`pending` means that the metadata service had not answered everything. Ask again.

```json
{"season_id":"…","series_title":"Night Ferry","season_number":3,"pending":false,"kept":false,
 "undo_files":null,
 "files":[{"file_id":"…","file_name":"….mkv","duration_ms":4903968,"assigned":false,"disagrees":true,
   "reason":"The title in the video says that episode 8 is episode 7, \"The Quiet Pier\". The ID does not confirm it.",
   "evidence":"video_title","video_title":"Night Ferry (2016) S03E08 The Quiet Pier","nfo_title":"…",
   "ids":{"tvdb":"…"},
   "current":[{"id":"…","season":3,"number":8,"title":"Low Tide","overview":"…",
               "still":"…","duration_ms":4903968,"numbering":null}],
   "proposed":[{"id":"…","season":3,"number":7,"title":"The Quiet Pier"}]}],
 "episodes":[]}
```

### Move files

Send every file that moves in one request. Swaps and chains are safe. Two files on one episode become versions.

```json
{"dry_run":true,"files":[{"file_id":"…","season":3,"episodes":[9]},{"file_id":"…","season":3,"episodes":[7]}]}
```

```json
{"dry_run":true,
 "files":[{"file_id":"…","from":{"season":3,"episodes":[7]},"to":{"season":3,"episodes":[9]}}],
 "carried":{"progress":1,"plays":0,"list_items":2,"edits":2}}
```

A move is a manual assignment, so a scan keeps it.
Watched state, progress, play history, list entries and hand edits follow the file.
When an episode receives a file but also keeps one, both keep their state together.
A move ends the playback sessions of the moved files.

The request returns `409` with `file_not_in_season`, `nothing_to_move`, `destination_unsupported` or `slot_conflict`.
Undo returns the same form. It returns `409` with `nothing_to_undo`, or `changed_since` when a file has moved again.
Undo of a shared episode restores the progress from before the move.
Keep returns `{"files":14}`.

### Episode order of a series

`/v1/admin/series/{series_id}/episode-order` shows and changes the order of a series: season order or absolute order.
In absolute order, each episode needs its own absolute number. The choice places episodes without a match. Matches, numbers in files and progress stay.

## Short songs

The list shows songs whose file is much shorter than the matched record: at least 15% and 20 seconds. A song whose title or version differs from the record is left out. The server only lists. It changes no media file.

| Route | Purpose |
| --- | --- |
| `GET /v1/admin/libraries/{id}/short-songs?group=&hidden=&offset=&limit=` | List the songs of a library |
| `PUT /v1/admin/libraries/{id}/short-songs/{file_id}/hidden` | Hide one song |
| `DELETE /v1/admin/libraries/{id}/short-songs/{file_id}/hidden` | Show it again |

A background task reads the last 30 seconds of each listed file, once for each file version. `group` is `ends_early` when the last 200 milliseconds are still loud, `shorter` when the sound fades or falls silent, and null before the file is read. Filter with `ends_early`, `shorter` or `unchecked`. A song that runs into the next one, or that ends hard on purpose, is also `ends_early`.

The answer has `total` for the filter, `counts` for each group and for hidden songs, and `songs`. `limit` defaults to 50 and is at most 200. Hidden songs are left out unless `hidden` is true. A replaced file is listed and read again.

## Lookup state and retries

These routes show the state of each title at the [metadata service](enrichment.md).

| Request | Result |
| --- | --- |
| `GET /v1/admin/metadata` | Titles with their state. Filters are `library_id` and `state`: `pending`, `queued`, `needs_selection`, `no_match`, `failed` or `blocked`. |
| `GET /v1/admin/metadata/{id}` | The match, candidates, attempts, next attempt and refresh state of one title |
| `POST /v1/admin/metadata/{id}/retry` | Ask again with the evidence of the files |
| `POST /v1/admin/metadata/{id}/refresh` | Check the matched record for changes |

`blocked` lists titles that have no lookup yet. Successful actions return 202, so read the title again for the result.
409 means that lookups are off for the library, that the choice is invalid, or that a retry is not possible.

On the command line, `heya metadata cached ITEM_ID` shows the same state, and `heya metadata select ITEM_ID CHOICE_ID` accepts a candidate.

| `error_code` | What to do |
| --- | --- |
| `enrichment_disabled` | Turn on metadata lookups for the library. |
| `missing_lookup_evidence`, `missing_track_position` | Correct the name or the tags of the file. |
| `parent_unmatched`, `parent_failed`, `parent_selection_required` | Settle the series, artist or album first. |
| `parent_pending`, `parent_refresh_pending` | Wait. The server works on the parent. |
| `parent_refresh_failed` | Refresh the parent. |
| `parent_reconciliation_required` | Compare numbers, credits and edition, and correct them. Then retry. |
| `binding_conflict` | Another title of the library already has this record. |
| `identity_conflict` | The IDs of the files contradict the record. |
| `rate_limited`, `expired`, `receipt_timeout` | Wait. The server tries again. |
| `retry_exhausted_…` | The server gave up after several attempts. Retry by hand. |

## Source

- [Routes](../crates/admin/src/http/admin/metadata.rs)

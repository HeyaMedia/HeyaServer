# Music catalog

This page is for developers who build music pages: songs, moods, mixes, contributors, album series and playlist files. [Browse](browse.md) explains the requests that all kinds of titles share. [Sonic analysis](sonic.md) explains how Heya finds music that sounds alike.

## Contents

- [Music page](#music-page), [shelves from listening history](#shelves-from-listening-history), [shelves about one subject](#shelves-about-one-subject)
- [Song lists](#song-lists), [moods and tempo](#moods-and-tempo)
- [Mix builder](#mix-builder)
- [Music collections](#music-collections)
- [Contributors and works](#music-by-contributor-and-work)
- [Popular songs and releases](#artist-popular-songs-and-releases), [new releases](#new-releases), [band members and videos](#band-members-and-music-videos)
- [Playlist files](#playlist-files)

## Music page

Use `music.sections` in order. Each section supplies a shelf, a count and a scoped library query in `more`.
The album shelves below show up to 16 available albums each.

| Shelf | Order |
| --- | --- |
| `latest_releases` | Release date, then year, newest first. Albums without a release date follow the dated albums. |
| `releases` | Recently added albums, newest first. |
| `recently_played` | The account's latest playback time for any available track on the album, newest first. Each album appears once. |

The `artists` shelf holds the account's most played artists. Before the account plays music, it holds the newest artists.
Use [section pages](browse.md#section-pages) for more of any shelf in `music.sections`.
The `more` query opens the same order in the album or artist library.
Read `music.artists`, `music.albums` and `music.songs` for totals. Read `sidebar_artists` for up to four artist links.
Offer Shuffle when `music.shuffle` is true. Use `music.radio_seed` for My Radio when present.
The music service still selects mixes and queues.

## Shelves from listening history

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

## Shelves about one subject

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

## Song lists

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

## Moods and tempo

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

For the song list or a smart playlist, send the value as a [smart rule](lists.md#smart-lists).
To play a mood other than `instrumental`, send `{"seed":{"kind":"mood","value":"relaxed"}}` to `POST /v1/music/mix`.
To play a tempo band, shuffle `view=shuffle&group=songs&bpm_from=120&bpm_to=139`.

## Mix builder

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
| `items` | [Item fields](browse.md#item-fields) of the songs, their albums and their artists |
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

### Order

Sound similarity leads for songs, albums and artists. A genre seed starts with songs of that genre.
Metadata adds songs when a seed has no analysis or too few close songs.
The seeds take turns. A song near several seeds counts for the seed that ranks it best.
A list takes one song from each seed song. Seed albums and artists share about a quarter of the list.
They give more when nothing else is left.
An artist plays at most twice in a row. Songs under 1 minute or over 20 minutes are left out, except seed songs.
A `minutes` list ends at the song that lands closest to the length.

### Save and play

Use the song IDs in their order with these [profile operations](profile.md). Both take up to 500 IDs.

| Task | Request | Body |
| --- | --- | --- |
| Save a playlist | `POST /v1/profile/playlists/ops` | `{"op":"create","op_id":…,"name":…,"items":[…]}` |
| Play now | `POST /v1/profile/queue/ops` | `{"op":"replace","op_id":…,"expected_revision":…,"items":[…],"index":0}` |
| Play next | `POST /v1/profile/queue/ops` | `{"op":"insert_next","op_id":…,"expected_current":…,"items":[…]}` |
| Add to the queue | `POST /v1/profile/queue/ops` | `{"op":"append","op_id":…,"items":[…]}` |

## Music collections

A collection is a series of albums, such as "Night Trains Vol. 1" to "Vol. 12".
`GET /v1/music/collections` lists those with an album that the account can see, the largest first. `GET /v1/music/collections/{id}` adds the volumes in `shelves`: `main` in the order of the series, `special` for "Best of" and other editions without a number.

- Albums that are the same volume take one entry. `album_id` is the one with the most songs, and `editions` names the others.
- `total` is null when no source tells how many volumes there are. Offer "88 of 95" only with a `total`.
- A volume that no library has is an entry with a null `album_id`. A volume that is only closed to this account is left out.
- `id` stays the same when albums go and come back.

The live connection names `/v1/music/collections` in `changed` when an album of a series comes, goes or changes.

The server finds a series by the titles: at least three volumes with more than one song, by one artist or by several, with the same words before a number. Years are not numbers of a volume. A number without a word such as "Vol." counts when two follow each other or when there are five.

MusicBrainz tells the full series for albums with a MusicBrainz ID. It gives `total`, the volumes that are missing and series by several artists. The number in the title of an album counts more than its record at MusicBrainz. The server asks for new albums once an hour and for all of them once a week.

## Music by contributor and work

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

## Facts about songs, albums and artists

`GET /v1/items/{id}/facts` returns the facts of an item that the account can open.
The response leaves out empty groups. Each group names its sources.
If `state` is `pending`, wait `retry_after` seconds and send the request again.
The response can include facts while an external lookup runs.

| Item | Facts |
| --- | --- |
| Song | Credits and instruments, places, first recordings, covers, other versions, samples, remixes and mashups |
| Album | Credits and places on the album and its songs, and labels of the release |
| Artist | Members and other bands, with dates and instruments when known |

A fact link with `item` opens an item in the account's library.
For a link with `held` greater than zero and a `key`, send `GET /v1/items?fact=<kind>:<key>`.

| Filter | Results |
| --- | --- |
| `person:<MusicBrainz ID>:<role>` | Songs or albums with that contributor in that role |
| `place:<MusicBrainz ID>` | Songs or albums recorded or made in that place |
| `label:<MusicBrainz ID>` | Albums released by that label |
| `covers:owned` | Marked covers of works that a different artist performs in the account's library |

Use the same filter as `fact` in `GET /v1/music/queue?mix=radio` to play a radio from the list.
Send `fact` by itself as the seed. The queue starts on a matching song when one can play.
The radio uses several examples from the list when they are available.

## Artist popular songs and releases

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

## New releases

`GET /v1/music/releases` lists releases of the artists that the account plays or loves, whether the library has them or not.
`recent` has those of the last 90 days, newest first. `coming` has those after today, the next one first. Each list has up to 200 entries.
Send `singles=true` for singles too. Otherwise only albums and EPs are listed.

An artist counts when the account has played five of its songs, or loves the artist, an album or a song. An artist that the account dislikes is left out.
`album_id` is null when the account does not have the release. `cover` is an address of this server or null.
A release without a full date is left out, because nobody can tell whether it is new.

The server takes the releases from the metadata that it has saved for each artist, and looks once an hour for artists whose metadata changed. The live connection names `/v1/music/releases` in `changed`.

## Band members and music videos

| Request | Result |
| --- | --- |
| `GET /v1/music/artists/{id}/members` | `kind`, then `members` of a band and `groups` of a person, with `instruments`, `began`, `ended`, `current` and `owned`, the library artist |
| `GET /v1/music/artists/{id}/videos` | Official YouTube videos as `{id,title,kind,thumb,featured}`, up to 48 |

Both ask the metadata service on first use and keep the answer in memory for 12 hours. While `state` is `pending`, send the request again after a few seconds. A library with metadata lookups off and an artist without a match return empty lists. HTTP 503 `metadata_unavailable` means the service failed.

Videos come from MusicBrainz video recordings, so coverage differs between artists.

## Playlist files

| Request | Result |
| --- | --- |
| `GET /v1/music/playlists/{id}/m3u8` | The playlist as an M3U8 file |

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

## Source

- [Browse](../src/http/client/browse/)
- [Contributors](../src/http/client/music_people/)

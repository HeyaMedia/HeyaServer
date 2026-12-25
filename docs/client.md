# Heya client API

The client API provides account sessions, library browsing, playback, and reading progress.
The [local API reference](http://127.0.0.1:3070/docs) lists the request and response types.

## Contract

Accounts start without library access.
Use the command line on the server to create an account and grant access to existing libraries.
These examples use the local development database after `make backend-fixtures`.

```sh
make cli ARGS='user add reader'
make cli ARGS='user grant reader books'
make cli ARGS='user grant reader movies'
make cli ARGS='user list'
```

For a local desktop connection, choose **Use local server** on the sign-in screen.
Sign in at `http://127.0.0.1:3070`.
From fixtures, choose **Settings** → **Server** → **Use server**.
Browse your shared libraries under **Movies**, **TV**, **Music**, and **Books**.
TV includes anime libraries. Books includes audiobooks.
The [playback API](playback.md) supplies the player with a temporary stream URL and skip markers.

The password prompt hides input.
New passwords must contain 12 to 1024 bytes in UTF-8.
Each ASCII character takes one byte. Some characters take more than one.
For automated setup, `user add NAME --password-stdin` reads one line.
Keep passwords and tokens out of command arguments and logs.

| Request | Result |
| --- | --- |
| `POST /v1/sessions` | Accepts `username`, `password`, and optional `client_name` up to 80 characters. Returns a bearer token. |
| `GET /v1/sessions/current` | Returns the account ID, username, and `admin` flag. Use this flag to show [server administration](admin.md). |
| `DELETE /v1/sessions/current` | Ends this session and invalidates its tickets. |
| `GET /v1/libraries` | Lists allowed libraries and the number of root items. |
| `GET /v1/browse` | Select bounded [shelves, title details or search results](browse.md). |
| `GET /v1/browse/revision` | Check whether grants or catalog data changed. |
| `POST /v1/browse/resolve` | Read a queue of up to 100 selected item IDs and their ancestors. |
| `GET /v1/profile/{section}` | Read [saved account data](profile.md) with its revision. |
| `PATCH /v1/profile/{section}` | Change selected keys at the supplied revision. |
| `GET /v1/items` | Lists root items. Filters include `library_id`, `parent_id`, `kind`, `q`, and `continuing`. |
| `GET /v1/items?flat=true` | Pages through all accessible levels and includes compact source information for videos and books. |
| `GET /v1/items/{id}` | Returns an item, its sources, shared metadata, and local edits. |
| `GET /v1/items/{id}/artwork/{role}` | Returns a sized, authenticated [WebP preview](artwork.md). |
| `GET /v1/items/{id}/lyrics` | Reads lyrics for a granted track with `has_lyrics: true`. |
| `GET /v1/items/{id}/chapters` | Lists available audiobook chapters in playback order, with this account's progress. |
| `PUT /v1/items/{id}/watched` | Set completion or clear progress on a video, audiobook, or audiobook chapter. |
| `PUT /v1/items/{id}/continue` | Hide an existing position from Continue with `{"hidden":true}`. Restore it with `{"hidden":false}`. |
| `PUT /v1/items/{id}/progress` | Stores `position`, `unit`, and `finished` for the current user. |
| `POST /v1/play` | Start a video from a catalog item and the player's capabilities. |
| `POST /v1/play/audio` | Start or preload a track or audiobook chapter. Send `preload: true` for a song that starts later: the server then waits up to 5 seconds for its volume instead of 0.3. |
| `POST /v1/songs/analyze` | Send up to 20 songs that are about to play, as `{items: [{id, file_id?}]}` in playing order. The answer gives `loudness` and `audible` as they are known, and `pending` for songs with more to come. The event `song_measured` on `/v1/events/ws` names `item_id` and `file_id`. A new loudness applies from the next start of a song. |
| `POST /v1/play/audio/order` | Read the current member and neighbors without a ticket. |
| `GET /v1/languages` | List audio and subtitle preference choices. |
| `POST /v1/play/{id}/next` | Open the next part or episode in the current playback session. |
| `POST /v1/play/{id}/tracks` | Select audio or subtitles while playing. |
| `POST /v1/play/{id}/renew` | Replace a playback session before its ticket expires. |
| `POST /v1/files/{id}/ticket` | Issues a temporary relative URL for one source. |
| `GET /v1/files/{id}/artwork` | Reads a granted artwork file with a valid JPEG, PNG, GIF or WebP signature. |
| `GET /v1/files/{id}/content` | Returns the original file. Supports `HEAD` and one byte range. |

List and detail results include the latest local metadata snapshot's display fields when available.
Local title, description and genre edits take precedence.
`runtime_minutes` describes the work. `duration_ms` describes the playable file.
`progress_at` records when this account last saved progress.
The `continue_hidden` flag affects the account's Continue shelf. It preserves the saved position, timestamp and completion state.
Use a local movie, series, episode, book or audiobook ID to hide or restore a shelf entry.
Browsing does not submit new metadata requests.

For a track, read `sources[].probe.music` from the item detail response.
Each key in `tags` has an array of text values, including repeated credits.
The server uses lower-case Vorbis names across containers.
For example, `albumartist` identifies the album credit and `artist` identifies the track credit.
`musicbrainz_trackid` identifies the recording. `musicbrainz_releasetrackid` identifies a track on a specific release.
Read `formats` for the tag formats that the scanner recognized. If the array is empty, the scanner can still return FFprobe tags.
If `truncated` is true, the scanner reached a limit or skipped an invalid text value.
Read sample rate, channel layout and source bit depth from the audio stream.

The server supplies `quality` separately on tracks and albums.
For example, `FLAC 24/96` means 24 bits per sample at 96 kHz. `MP3 320` means 320 kilobits per second.
An album shows its best available file. Use each track's own label in track lists.
On a track, the server puts the preferred source first. A player can still require a different compatible format.

For lyrics, place a UTF-8 `.lrc` file beside the audio file with the same base name.
Without that file, the server reads embedded text lyrics from the audio file on demand.
The lyrics endpoint checks the library grant and file identity. Item details omit the lyrics text.
Run a library scan. Heya accepts files up to 256 KiB and returns up to 4,096 lines.
Each line has `text` and `at_ms`. Plain lyrics have a null time.
The server applies the LRC offset, expands repeated timestamps and orders the lines.
After a file change, HTTP 409 indicates that the library needs another scan.

### Lyrics from online

Heya can ask [Unison](https://unison.betterlyrics.org) and [LRCLIB](https://lrclib.net) for lyrics.
It asks only when somebody opens the lyrics of a song, and only when the library's metadata lookup setting is on.
A service learns the artist, title, album, length and ISRC of the song. It learns nothing about the server or the listener.
The server keeps the answer in its database. It never writes to a library folder.

What shows first:

1. What the account chose for this song
2. Online lyrics with a time for each word, if the song's own lyrics have none
3. The song's own lyrics: the file beside it, then the ones inside it
4. The online lyrics with the best timing

An administrator chooses the services, their order and whether rule 2 applies at `/v1/admin/lyrics`.

Read the lyrics at `GET /v1/items/{id}/lyrics/sheet`. Add `?others=true` to ask the services even if the song has its own lyrics.
Change the choice at `PUT /v1/items/{id}/lyrics/choice` with `show`, `hide`, `shift_ms` or `reset`.
Add `?romanize=true` to either route for Japanese lines in Latin letters.
Show the `credit` with its links below the last line. The licence of Unison requires it.
Show the text as plain text, never as markup.

`GET /v1/items/{id}/lyrics` gives only the lines. Its last line holds the credit, if a service asks for one.
Its `lyrics-source` header is `sidecar`, `embedded`, `catalog`, `unison`, `lrclib` or `none`.

| Answer | Meaning |
| --- | --- |
| `missing` or `[]` | No service has the song. The server asks again after 14 days, or when the tags or the length change. |
| `pending` is `true` | The server still asks. Better lyrics can be there after two seconds. |
| 503 `lyrics_pending` | The same, and the song has nothing to show yet. |
| 503 `lyrics_unavailable` | A service did not answer, and nothing else is there. |

Lyrics that were found are checked again after 30 days.

### Japanese lyrics in Latin letters

`language` on the sheet is `ja` when the lyrics have kana, and `ko` when they have Korean letters.
With `?romanize=true`, Japanese lines and the voices behind them have `romanized`:

| Field | Content |
| --- | --- |
| `text` | The line in Latin letters, such as `ugokenaku natte` |
| `words` | One entry for each entry in `words` of the line, with the same times. An entry can be empty when the one before it has the reading of both. |

If the lyrics bring their own spelling, that one is used. Otherwise the server makes it with a dictionary. Nothing is sent to a service.
The first use downloads the dictionary (11 MB) from GitHub into `models/lyrics` in the data directory. Until it is there, `pending` is `true` and `romanized` is missing.
If the download fails, the server tries again after ten minutes.
Readings in songs are often special, so some words are wrong.
`has_lyrics` is also `true` for a track that the server can still look up.

### Translated lyrics

With `?translate=en`, each line of the sheet has `translation` in that language. Use a code such as `en`, `da` or `pt-BR`.

1. A translation that comes with the lyrics is used first.
2. Otherwise the server uses one that it made before.
3. Otherwise it asks a translator, DeepL or Google. The translator gets the lines of the song, but no title, account or server name.

A line has no `translation` if it has no words or is the same in both languages.

| Field | Meaning |
| --- | --- |
| `translation` | Who made it, in `maker` and `name`. Show the name with the lines |
| `translators` | The translators that this account can use now |
| `untranslated` | Why there is none: `same_language`, `limit`, `not_allowed` or `unavailable` |
| `pending` | `true` while the translator works. Ask again after two seconds |

An administrator stores the keys and limits at `/v1/admin/translation`. Without a key, nothing is sent.
Each translator gets at most 450,000 characters in a month, and each account can use 20,000 in a day. Both can be changed.
The keys are stored encrypted. The server never returns them.

`artwork` maps each role of an item, such as `poster` or `backdrop`, to a sized address on your Heya server.
An answer never names a provider's address. A role without a picture is absent.
Send your session header with the address. See [artwork previews](artwork.md) for widths and caching.

List and detail results include `parent_title` and the episode field `series_title` when available.
Episodes include `absolute_number`, their position across all regular seasons, when one is known.
Audio and video items include `duration_ms` from the first usable source when available.
The `playable` field indicates that the server found a source that passed inspection.
Use the playback plan to check compatibility with a specific player.
Album lists for an artist put the latest year first. Tracks follow disc and track numbers.

Send the session token in the `Authorization: Bearer TOKEN` header.
A player that cannot send headers can use a file ticket instead.
Resolve the returned URL against the server origin.
Pass the complete URL to the player or reader.
Treat that URL as a secret.

### Keep songs on the client's disk

`POST /v1/play/audio/prepare` describes up to 20 songs without opening a playback session.
It answers with the levels that are stored and measures nothing. Send the songs to `POST /v1/songs/analyze` to have them measured.
Send `items`, each with `item_id` and optionally the chosen `file_id` and `album: true`, and the same `profile` as for `POST /v1/play/audio`.

Each entry in `items` has a `status`:

| Status | Meaning |
| --- | --- |
| `ready` | Download `url` with the account token. `version`, `size_bytes`, `kbps`, `duration_ms`, `loudness`, `gapless` and `audible` describe it |
| `preparing` | A smaller copy is being made. Ask again in a few seconds |
| `unavailable` | See `code`. `needs_conversion` means that this device cannot play the file as it is |

Both kinds of `url` answer range requests and send `ETag`, which is `"` + `version` + `"`.
To continue a download, send `Range` with `If-Range`. If the file changed, the answer is 200 with the whole new file.

The server chooses the file as for playback. It makes one smaller copy at a time for these requests.
It can remove an old copy to save space. Ask to prepare it again when its address answers 404.

### Plays reported later

`PUT /v1/listens` takes up to 100 plays of songs as `listens`. Send it for plays made while the server did not answer, or for every play.

| Field | Meaning |
| --- | --- |
| `id` | A UUIDv7 that the client makes for the play. Sending it again changes nothing |
| `item_id`, `file_id` | The song and the file that was played |
| `started_at`, `observed_at` | When the play began, and when the values below were true |
| `position_ms`, `listened_ms`, `finished` | The position, the time really played without pauses and seeks, and whether it ended |

The response has one entry in `results` for each play: `id`, `accepted` and, when refused, `code`.
Remove accepted plays. `not_found`, `too_old`, `invalid` and `conflict` stay refused. Send `in_future` again after the client's clock is right.

The server counts at most the time between `started_at` and `observed_at`, and at most the length of the file.
A song counts as played once, after half its length or four minutes. Plays under five seconds keep no history.
The server accepts plays that started in the last 30 days, and a clock that is up to five minutes ahead.
An older play doesn't change a newer position.
Don't also send `playback_id` with the progress of a song that you report here, or one play counts twice.

### Waveform for the seek bar

`POST /v1/play/audio` states where a track is audible in `audible.start_ms` and
`audible.end_ms`, for a player that crossfades. The end is the last part within
34 dB of the loudest part. Neither value leaves out more than 15 seconds. The
values come from sonic analysis, or else from a stored waveform. A value is null
when neither has read that part, and for audiobook chapters.

`GET /v1/items/{id}/waveform` returns the loudness shape of a track.

| Field | Content |
| --- | --- |
| `ready` | `false` while the server reads the song |
| `peaks` | Values from 0 to 255, from start to end. The loudest is 255. |

The array has up to 256 values from sonic analysis, or up to 800 values that the server computes.
Draw it to the width of the bar. HTTP 202 has `ready: false` and `Retry-After: 2`; ask again.
The server computes one song at a time and keeps the result in `HEYA_DATA_DIR/waveforms`.
HTTP 404 `no_waveform` means the song did not decode. The server tries again after ten minutes.

### Browse and play

Use the [video detail response](browse.md#video-details) for the Play button, ordered sections and episode navigation.
Use `parent_id` for children of a series, season, artist, or album.
Use `q` for a title or creator search across accessible levels.
Use `continuing=true` to resume unfinished items, most recent first.

For playback, send the item and device capabilities to the server.
For a file download, use the source ID for ticket and content requests.
A multipart film or audiobook can have several sources in position order.
The `probe` field contains [inspection results](library.md#media-inspection).
For books, open `item.reader.file_id` using `item.reader.format` (`epub`, `cbz`, or `pdf`).
Browse and detail responses select the first inspected, unencrypted, supported source up to 256 MiB in source order.
If `reader` is absent, the native app cannot open any of the sources. The client can still show the book details.
For video, use `probe.format`, `probe.streams`, and `probe.chapters` to inspect the actual container and tracks.
Use the content route for the original bytes.
Use the [playback API](playback.md) to plan playback, request converted streams, display previews, and close playback sessions.

For an analyzed track, `GET /v1/items/{id}/sonic` returns the waveform, features, and predicted styles.
For a track, album, or artist, `GET /v1/items/{id}/similar` returns ranked matches from accessible libraries.
See [sonic analysis](sonic.md) for coverage and scoring.

### Music and audiobook playback

Send `POST /v1/play/audio` with the signed-in session.
Use `start` to play from the beginning or `resume` to use the account's saved position.

```json
{
  "item": "535fc90f-a5cf-45e0-8d01-97061b671711",
  "intent": "resume",
  "repeat": "off",
  "profile": { "preset": "native", "hls": false, "max_opus_channels": 2 }
}
```

| Selection | `item` | `member` | `context` |
| --- | --- | --- | --- |
| Single song | Track ID | Omit | Omit |
| Album | Album ID | Optional track ID | Omit |
| Audiobook | Book ID | Optional chapter ID | Omit |
| Saved queue | Track or book ID | Queue entry ID, including a chapter ID | `queue` |

Use the [queue operations](profile.md) to save a playlist, mix or other ordered selection first.
The response includes the visible queue revision, purpose, zero-based index, total, `previous_id` and `next_id`.
Repeat mode `one` returns the selected member in both directions. Mode `all` wraps at each end.
With repeat off, a null neighbor marks the end of the sequence.

After an edit or repeat change, send the selection to `POST /v1/play/audio/order`. Omit `profile`.
The response includes `member`, `previous_id`, `next_id`, `context`, `index` and `total`.
Check `context.revision` against the saved queue before advancing.
This request does not open a file, issue a ticket, select a queue member or change progress.

An album uses disc and track order. Resume selects the most recently played track or its successor after completion.
An audiobook uses the same chapter order and progress as the chapter list.
Use `file_position_ms` to seek within the file. Report `position_ms` relative to the selected track or chapter.
Both positions use milliseconds.

Each successful request creates a four-hour ticket. Preloading leaves the queue and progress unchanged.
Keep the current ticket until its deck stops playing.
Wait for its final progress write before you send `DELETE /v1/playback/{id}`.

#### Album editions

`music.editions` on an album lists each edition with its `tracks`, as `track_id` and `file_id` pairs.
To play an edition, send its `file_id` values as `files` in a [queue operation](profile.md#chosen-files).
Then play each track with `context` set to `queue`.

The server plays a queued track from its chosen file.
If that file is missing or cannot play, the server picks a file as if the queue had chosen none.
A chosen file in the queue wins over the [file picked for the song](#song-files).

Without a chosen or picked file, the [best quality](#song-files) plays, whichever edition it is in.
Between equal files, the edition with `preferred` set to true wins.

Loudness and gapless data describe the file in `file_id`.

#### Song files

A song can have several files: different formats, album editions or libraries.
Each account can pick the file that plays.

| Route | Effect |
| --- | --- |
| `GET /v1/music/tracks/{id}/files` | List the files, the default and the pick |
| `PUT /v1/music/tracks/{id}/file` | Pick a file with `{"file_id": "…"}`. Returns `204` |
| `DELETE /v1/music/tracks/{id}/file` | Remove the pick. Returns `204` |

The list holds the track's own files and the files of tracks with the same metadata match.
It includes only libraries that the account can see.
A track without a match lists only its own files.

`default_file_id` is the file that plays without a pick: lossless first, then bit depth, sample rate and bitrate.
A copy can be the default only if its length is within three seconds of the track's own file. Other copies play only when picked.
`default_reason` is `only_file` or `best_quality`.
The default assumes a player that needs no audio conversion. A player with fewer formats can get another file.
`chosen_file_id` is the pick, or null when there is none or its file is gone.

A pick applies to every copy of the song.
It applies to each later play, including queue, album, next-song, radio and mix playback.
If the picked file is gone or cannot play, the server plays the default.
`file_id` in the playback response names the file that plays.
`item` and progress reports keep the requested track.

An unknown or inaccessible track returns `404` with `not_found`.
A file that is not in the list returns `400` with `invalid_input`.

#### Audio quality

Declare supported containers, codecs, channels, `max_sample_rate` in hertz and `max_bit_depth` in bits.
Use `max_opus_channels` for a separate Opus decoder limit.
Set `hls` to false if the player requires a seekable file.
Set `bit_perfect` to true to reject audio conversion and disable server gain adjustments.
The `exclusive` capability describes the client. The server cannot verify the output device or mixer.

Use `quality.source` and `quality.delivered` for format labels.
Read `playback.plan.action` and `playback.plan.reasons` for the server decision.
The `original_audio` flag indicates that the server copied the encoded audio.
The catalog label can refer to a different source.

The server selects album gain for album playback and falls back to track gain.
It checks ReplayGain before R128 and limits gain when a peak value is available.
If neither tag supplies gain, Heya can use the [measured original mix](sonic.md#audio-features).
If normalization is enabled, apply `loudness.gain_db` once. A null value means no adjustment.
The `gapless` object reports source delay and padding in samples. Unknown values are null.
If the decoder trims samples, do not trim them again.

#### Listening progress

For a track, send `PUT /v1/items/{id}/progress` with `unit` set to `ms`, `position`, `finished` and these fields.

| Field | Value |
| --- | --- |
| `file_id` | File from the response |
| `playback_id` | The current deck's `playback.id` |
| `observed_at` | Observation time in UTC |
| `listened_ms` | Cumulative audible milliseconds on this deck. Exclude seeks, pauses, stalls and preloading. |

The server counts one play per ticket after half the track or four minutes, whichever comes first.
It requires delivered bytes and limits reported time to the ticket age. For an unknown duration, the threshold is four minutes.
Track items and `GET /v1/profile/history` include `play_count` and the most recent `last_played_at` when available.
Position-only writes keep their previous behavior and add no plays.
For a book, use [audiobook chapter progress](#audiobook-chapters-and-progress).

### Video playback intent

Send the catalog selection to `POST /v1/play` with the signed-in session.
Use the selected episode as `item` for a specific episode. Omit `context` for a movie.

```json
{
  "item": "535fc90f-a5cf-45e0-8d01-97061b671711",
  "intent": "episode",
  "context": { "kind": "series", "id": "fd7b4e23-3199-4b79-bc82-e9087065f671" },
  "profile": { "preset": "native", "hdr": false, "max_channels": 8, "hls": true }
}
```

- `resume` uses the saved position. For a series or season, it selects the same episode as Continue.
- `start` begins at zero or at the first episode. `episode` resumes a specific episode.
- `random` shuffles the series or season and starts at the first episode of that order. See [episode order](#episode-order).
- A `season` context stops at the end of that season. A `series` context can continue across seasons.
- Send `file_id` for an explicit version. Send integer `audio_track` and `subtitle_track` IDs for explicit tracks.
  Use `subtitle_track: -1` for Off. Omitted choices use the account preferences.
- Use the [playback profile](playback.md) for codec, container, channel, resolution, HDR and HLS capabilities.
  `passthrough` lists audio codecs the device can pass to its receiver. Use FFmpeg names such as `ac3` or `dts`.
  `subtitle_codecs` lists subtitle codecs the player can render directly.
  Use an empty list for WebVTT or set `subtitle_delivery` to `cues` for [plain text cues](playback.md#text-subtitles).
- A web player without HLS can send `"hls": false, "fragmented_mp4": true`. Include `mp4` in the
  accepted containers. The server still serves the original file when compatible.

The response is HTTP 201. Use these fields on the current player.

| Field | Meaning |
| --- | --- |
| `item`, `file_id` | Selected movie or episode display record and its current source |
| `playback` | Existing playback session with `id`, `plan`, `url`, `subtitle_url`, `markers` and `expires_in_seconds` |
| `position_ms`, `duration_ms` | Whole work position and duration. Unknown durations are null. |
| `part_index`, `part_position_ms` | Zero-based part index and the seek position within the current file |
| `parts` | Ordered entries with `index`, `file_id`, `start_ms` and `duration_ms` |
| `versions` | Alternative files with `file_id`, `part_index`, `selected`, `size_bytes`, `width`, `height`, `hdr` and optional `cut` |
| `audio_tracks`, `subtitle_tracks` | Entries with `id`, `language`, `label`, `codec`, `default`, `forced`, `commentary`, `external` and `selected` |
| `languages` | Available language choices in `audio` and `subtitles`. Each has `code` and `label`. |
| `summary` | Optional `video`, `audio` and `hdr` display strings. Check `plan.tone_map` for server conversion and `plan.client_tone_mapping` for local conversion. |
| `up_next` | Transition and autoplay policy |
| `context` | Sequence of an episode: `kind`, `id` and, when shuffled, `shuffle`. Absent for a movie |
| `previous` | Display record of the previous episode. Absent at the start of the sequence and for a movie |

Use `GET /v1/languages` for the settings menu. Store language codes in `audioLanguage` and `subtitles`.
Previous display names remain valid. Embedded track IDs are FFprobe stream indices.
For direct playback, apply changes to `plan.audio` and `plan.subtitle` in the player.
When the server supplies a separate `subtitle_url`, use the format in `playback.plan.subtitle_delivery`.
The default is `webvtt`. A `cues` response uses JSON and absolute file times.

For `playback.plan.output.container == "fmp4"`, open the returned `stream.mp4` URL at zero.
The stream starts at `playback.plan.stream_start_ms` in the file. Add this offset to the player's clock
for markers, progress, track changes and renewal. The server has already adjusted the WebVTT cues.
Use the server's duration for the timeline. To seek, renew at the desired `part_position_ms` and
open the returned stream and subtitles. See [browser playback](playback.md#browser-playback).

`up_next.action` is `next_part`, `next_episode` or `none`. Use `up_next.item` for the display record.
The next file has no ticket until the player requests the transition. Times in markers and `up_next.show_at_ms`
are relative to the playing file. Display the card even when `up_next.autoplay` is false.
The policy includes `countdown_seconds`, `consecutive`, `still_watching_after` and `requires_confirmation`.
Continue a multipart movie at the file boundary. Offer the next episode at closing credits or near the end.
After three consecutive automatic episode changes, ask whether the viewer wants to continue.
Send `automatic: false` after the viewer confirms. A new part of the same movie does not count as another episode.

Use the playback session ID in these routes. An accepted transition or renewal replaces the old ticket.

| Request | Result |
| --- | --- |
| `POST /v1/play/{id}/next` with `{"automatic":false}` | HTTP 201 with the next play response. Set `automatic` to true only for automatic transitions. |
| `POST /v1/play/{id}/previous` without a body | HTTP 201 with the previous episode from its start. HTTP 409 `no_previous` when `previous` is absent. |
| `POST /v1/play/{id}/renew` with `{"part_position_ms":12000}` | HTTP 201 with a replacement play response at the current position. Renew before expiration. |
| `POST /v1/play/{id}/tracks` with `{"audio_track":1,"subtitle_track":-1,"part_position_ms":12000}` | HTTP 200 with `reused`, `plan`, `audio_tracks`, `subtitle_tracks`, `languages`, `summary` and `replacement`. Keep the old URL when `reused` is true. Otherwise open the new play response in `replacement`. |

Send `playback_id`, `file_id`, `observed_at`, `unit: "ms"` and the file-relative `position`
to the existing item progress route. The server checks the login, converts to whole-work progress and determines completion.
Keep the existing playback heartbeat and DELETE routes. Never save a playback URL in the profile.
An expired or closed session must not create another ticket. If renewal fails, start again with `resume`.
Unavailable or ungranted IDs return 404. A changed file returns 409 with `rescan_required`.
When an automatic transition returns 409, check for `autoplay_disabled`, `confirmation_required`,
`sequence_changed` or `no_next`.
`/previous` can return `sequence_changed` or `no_previous`. A retained expired ticket returns 410 with `playback_expired`.
An unsupported profile or source returns 422. For example, `no_compatible_output` means the
requested capabilities cannot play this source. If conversion requires a missing FFmpeg executable,
the server returns 503 with `transcoder_unavailable`. Direct playback can still work.

#### Episode order

A series plays by season and episode number. A `random` request shuffles that list instead.
The server returns the seed of the order in `context.shuffle`, an unsigned 32-bit number.
`/next`, `/previous`, preparation and `up_next` follow this order in the same session.
The server stores no list. The same seed gives the same order.

To continue the order in a new session, send the returned `context` with `"intent":"episode"` and the episode.
To start the same order again, send `context` with `shuffle` and `"intent":"random"` or `"start"`.
A `random` request without `context.shuffle` makes a new order.

The order holds each available episode once and stops after the last one.
A file with several episodes plays once, under its first episode.
A series leaves out season zero when a regular season has episodes. A season context on season zero shuffles the specials.
An episode that a later scan adds can fall before the current position. It then waits for a new order.

### Progress and next episode

Use `watch_state` for the label and `progress_fraction` for the bar.
A fraction ranges from 0 to 1. A null fraction means the total is unknown.
`position` stores the latest observation. `resume_position` is zero for a finished item or a video below one second.
`unit` is `ms` for video and audio. See [reader progress](#reader-progress) for books.
An item without observations can have a null unit and position.
Episodes include `season` and `number` as separate fields. Episode details supply `previous_id`
and `next_id` when adjacent episodes exist.

Read `next` on a series or season, even when the episode falls outside the current page.
It includes `id`, `kind`, `title`, `season`, `number`, `position`, `unit`, `duration_ms` and `playable`.
The position in `next` is the resume point.
The most recently started unfinished episode takes priority after one second.
Otherwise, Play selects the episode after the most recently finished one if it is unwatched.
The fallback is the first unwatched episode in season and episode order.
Play restarts the first episode after completion. Empty seasons have no next episode.

Series counts and Play exclude season zero when a regular season has episodes. Opening season zero includes its specials.
`total_count` includes available episodes. `watched_count` counts finished episodes. `started_count` counts unfinished episodes with progress.
The fraction averages all included episodes. Each finished episode contributes one, and partial episodes contribute their known fractions.
The state changes from `unwatched` to `in_progress` on activity and to `watched` when all included episodes finish.

Send `PUT /v1/items/{id}/progress?return_item=true` to save a position and receive the current item.
For example, send `{"unit":"ms","position":14000,"observed_at":"2026-01-21T18:09:10Z"}`.
Send the original observation time when retrying a delayed request. The server ignores older writes and clamps future timestamps to receipt time.
For video, repeated positions with the same unit and completion state preserve the activity timestamp.
For a video, include the playing `file_id` when an item has multiple files.
The server finishes a video at 95 percent of its measured duration or at final credits that reach the end.
Credits that only a preview follows also count.
The player can report `finished: true` at the end of playback.
When a file with several episodes finishes, the server marks each of those episodes as watched.

Use `PUT /v1/items/{id}/watched?return_item=true` with `{"finished":false}` to clear watched state and position.
Use `true` to mark watched. A season or series write covers all available episodes in that scope, including specials.
Both write routes return HTTP 204 without `return_item=true`.

The watched response with `return_item=true` adds `changed` and `undo` to the item.
`changed` counts changed episodes or films. `undo` is a UUID, or null when nothing changed.
To restore the previous positions, send `POST /v1/items/{id}/watched/undo` with `{"undo":"<UUID>"}`.
The server retains the latest change per account and target for ten minutes.
Undo returns `restored` and `skipped` counts. For video, a later playback update or visibility change takes precedence.
Reusing a consumed token or sending an expired token returns zero for both counts.
The server checks library grants again before restoring any positions.

### Audiobook chapters and progress

Read `GET /v1/items/{id}/chapters?offset=0&limit=50` for the chapter page.
The response contains `items`, `total`, and `next_offset`.
Pass `next_offset` as the next offset. A null value means the end.
The default limit is 50. The server bounds the limit from 1 to 200.

Each chapter has `id`, `file_id`, `title`, `number`, `start_ms`, and `duration_ms`.
Chapter numbers start at one. File offsets start at zero. An unknown duration is null.
The response also includes `resume_position`, `finished`, and `progress_fraction` for the account.
The resume position is relative to the chapter start.
Standalone chapters use their file IDs. Embedded chapters use stable IDs derived from the file and chapter identity.

Use the audiobook ID in the progress path and send the chapter ID in the body.
For example, send `{"chapter_id":"<UUID>","unit":"ms","position":14000,"finished":false}`.
Send `observed_at` on delayed observations and keep it when retrying.
The server keeps the chapter and the position in it. When a chapter becomes shorter, the position moves to its end.
Older clients can omit the chapter ID to send a book-wide offset or mark the book complete.

Browse, item detail, and progress responses include `next` when the audiobook has a playable chapter.
Its fields include `id`, `file_id`, `kind: "chapter"`, `title`, `position`, `unit`, `number`, `start_ms`, and `duration_ms`.
Add `next.start_ms` and `next.position` to seek within the selected file.
At the audiobook level, `position` uses the full chapter sequence.
`total_count` counts available chapters. `watched_count` counts finished chapters.
An audiobook has one saved position. The chapters before it are finished.
`started_count` counts unfinished chapters with a saved position past the start.
`progress_fraction` measures played duration across chapters when durations are known.
The server advances from a finished chapter to the next unfinished one in sequence.
When all chapters finish, Play restarts the first chapter at zero.

Send `{"finished":true}` to the watched route to mark the whole audiobook complete.
Supply `chapter_id` in the same body to mark one chapter.
Send `finished: false` to clear the selected progress.
Use `return_item=true` to receive the updated item, number of changed chapters, and an undo token.
Undo restores each edited chapter that still has the watched edit's state.
Newer plays and visibility changes remain in effect.

### Reader progress

Save progress against the book ID. The server uses the same source as `item.reader`.
If the reader sends a `file_id`, that ID must match the selected source.

For EPUB, send `unit: "chapter"` and the zero-based spine index as `position`.
Send `locator` as `{"href":"OPS/Chapter One.xhtml","progression":0.4}`.
Use the decoded, archive-relative path for the section at that index.
`progression` ranges from 0 to 1 within the section.
Read `item.locator` to resume at the same section and position on another device.
The server weights total progress by the spine's text lengths.
A partial position in the first section qualifies for Continue and the in-progress filter.

For PDF and CBZ, send `unit: "page"` and a one-based page number. Use zero for an unopened file.
Omit `locator` for these formats. The server uses the page count to calculate the total progress.
The server still accepts legacy character positions without a locator.
Set `finished: true` to remove a completed book from Continue.


## Defaults

The local server listens on `127.0.0.1:3070`.
Use HTTPS before sending credentials across a network.
Sessions expire after 30 days.
Tickets expire after four hours or when the session ends, whichever comes first.
Item lists default to 50 results and accept `limit` up to 200 and a zero-based `offset`.

## Failure modes

An incorrect sign-in returns HTTP 401 with `invalid_credentials`.
An expired session returns HTTP 401 with `invalid_session`.
If sign-in returns HTTP 429 with `busy`, retry after a short delay.
An inaccessible item or file returns HTTP 404.
An invalid reading unit, page number, or EPUB locator returns HTTP 400.
A changed file returns HTTP 409 until a successful rescan.
An invalid range returns HTTP 416.
Request a new ticket when a player needs to reopen an expired URL.

Use `heya user revoke NAME LIBRARY` to remove a grant and invalidate existing tickets for that library.
Use `heya user disable NAME` to revoke all sessions and prevent sign-in.
These controls apply to subsequent requests.
They cannot recall bytes already delivered to a client.

## Source

- [Account commands](../src/account.rs)
- [Session and catalog routes](../src/http/client.rs)
- [Audiobook chapter and reader progress](../src/http/client/reading.rs)
- [File delivery](../src/http/files.rs)
- [Integration tests](../tests/service/client.rs)

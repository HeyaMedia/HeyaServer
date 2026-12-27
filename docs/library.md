# Library scanning and backend checklist

The scanner records files through the library's [storage](#storage) before it reads media or sidecar contents.
River processes the saved changes and publishes the local catalog.
Each library can opt into shared metadata lookups, filesystem notifications, and scheduled scans.

## Contract

Run these commands from the Heya project root.
The development commands use the local `heya` database.
Paths in `make cli` resolve from the Heya project root.
Use absolute paths for other libraries.

| Command | Result |
| --- | --- |
| `make backend-test` | Runs the server and scanner tests in isolation |
| `make backend-fixtures` | Applies local migrations and scans all eight fixture directories |
| `make cli ARGS='library add Foreign movies /media/Foreign'` | Registers an existing directory under a unique name |
| `make cli ARGS='library add TV tv smb://nas/storage/TV'` | Registers a directory in a [saved SMB share](smb-servers.md) |
| `make cli ARGS='library scan movies'` | Publishes the inventory and finishes processing this library before returning |
| `make cli ARGS='library scan movies --queue'` | Returns the River inventory job ID |
| `make cli ARGS='library scan movies --verify'` | Checks a short sample from each distinct audio or video source with FFmpeg |
| `make cli ARGS='library items movies'` | Shows the local item hierarchy and stable IDs |
| `make cli ARGS='library list'` | Shows registered paths and the last successful report |
| `make cli ARGS='library files movies --review'` | Lists unresolved names, unreadable media, and sidecars that need review |
| `make cli ARGS='library files movies --missing'` | Includes missing files in the inventory |
| `make cli ARGS='library remove Foreign'` | Asks for the name, then [removes the library](#remove-a-library). Media files stay on disk |

Use the [status endpoint](http://127.0.0.1:3070/stats) to verify totals without exposing local paths.

## Defaults

Each library has one root and one kind.
Several libraries can share a kind.
Directory links never participate in traversal.
File links must resolve inside the library or its explicit `--link-root` directory.
Set the link root when you add the library. Moving that path to another folder clears it.
The [fixture library](../testdata/library) uses relative links to [shared media](../testdata/media).

On Unix, the scanner tracks each file by its device, inode, and birth time when available.
It recognizes an unambiguous move with matching size and modification time.
Ambiguous hard links retain their path identities.
An atomic replacement at an occupied path receives a new file ID.
On other platforms, file identity follows the path.
The scanner checks size, modification time and, on Unix, the target device, inode and change time. On a mounted network share (SMB, NFS, AFP or WebDAV), it checks only the inode, size and modification time, because the server can change the other two without changing the file. If such a mount ignores case but lists two names that differ only in case, the scanner keeps the saved record for them, and opening either name serves the file that the mount returns. A file or folder that a network mount lists but cannot open, such as a folder whose name ends in a dot or a space on macOS SMB, is skipped. The scan report counts it in `unopenable_names`, a warning names it, and nothing under it is marked missing.
It reuses probe results for unchanged targets, including failed media probes.
Use `--reprobe` to refresh these results.
Inventory collects filenames, relative paths, types, file identities, sizes, and timestamps.
Queued scans save verified additions before the full walk ends.
Network storage scans verify a subtree at a time. Local scans verify batches against the first walk.
Unchanged files keep their saved observations and inspection results.
Moves, replacements, restorations, and missing files use the complete verified inventory.

### From discovery to playback

`library_scan` records file information without reading media contents.
A graceful worker shutdown returns unfinished work to River. An administrator can cancel a scan to stop it.
PostgreSQL stores pending files, their inventory generation and retry state.
Two workers share the `library_processing` queue.

| Job | Work |
| --- | --- |
| `library_process` | Reads sidecar hints first. Inspects up to 64 files per batch, with up to three concurrent reads when idle database connections are available. |
| `library_identify` | Publishes up to 128 movies, TV or anime files per batch using paths and saved hints. Waits for each file’s pending sidecars. |
| `library_probe` | Runs an explicitly requested batch of media probes with a file limit. |

A video can appear in the catalog before inspection finishes. Starting playback can trigger a probe for that file.
The playback probe stores its results at once. The worker then publishes them to the catalog and clears the pending state.
Music and books wait for inspection because embedded tags can change the match.
For video and audio, one `ffprobe` call reads streams, tags and chapters together.
The worker checks the source before and after each read.
It applies results only to the same committed file identity and generation.

A completed scan reports inventory success.
The library administration response shows current `processing_pending` and `processing_failed` counts.
The scan report records those counts at publication and includes `inventory_ms`.
The synchronous command includes `processing_ms` and the number of completed probes.
The catalog publishes processed entries while the scan and remaining file work continue.
Entries with identity hints can wait until the worker has those hints.
The client refreshes affected pages through [live events](subtitles-and-events.md#live-events).
Synchronous and explicitly limited scans keep the complete inventory before processing.

### Prepare playback and artwork

The worker prepares media in small batches after inspection. Playback can also compute missing results when a queue is paused.

| Task | River job | Queue | Result |
| --- | --- | --- | --- |
| `keyframes` | `video_keyframes` | `video_preparation` | Seek boundaries for video that the server can copy |
| `trickplay` | `video_trickplay` | `video_preparation` | [Pictures for the seek bar](#pictures-for-the-seek-bar), ten seconds apart |
| `loudness` | `track_loudness` | `audio_preparation` | Original mix loudness and true peak for a music file |
| `fingerprint` | `track_fingerprint` | `audio_preparation` | Local Chromaprint fingerprint of up to 120 seconds of audio |
| `artwork` | `artwork_warm` | `artwork` | The [artwork](artwork.md) sizes used by cards and detail pages |

Use `heya library prepare NAME TASK --limit 16` to queue a batch from a library.
Pass `--after UUID` with the returned `after` value to continue. A batch contains at most 128 items.
Use `--item UUID` for one file. For artwork, use the catalog entity UUID.
Add `--now` with `--item` to run the task immediately. The CLI and worker must share the same `HEYA_DATA_DIR`.

The automatic dispatcher checks for work every 15 seconds. Each queue has one worker per process.
The dispatcher submits up to eight items per task per pass and stops when the queue has 32 outstanding jobs.
Music measurements run independently of Sonic model inference. Fingerprints stay on the media server.
Artwork uses the same provider restrictions and local fallbacks as the authenticated artwork endpoint.

By default, the worker prepares a video when somebody plays it. This is the same for local folders and SMB shares.
Set `HEYA_VIDEO_PREPARE=all` on the worker to prepare every video library ahead of time.
Both video tasks can read the entire source. Use `--item` or `--limit` to prepare a smaller batch first.
`HEYA_VIDEO_CACHE_BYTES` limits generated seek indexes and seek-bar pictures under `HEYA_DATA_DIR/video`. The default is 5 GiB.
When space runs out for a video that somebody plays, Heya removes the oldest generated files. Work ahead stops instead, so it never removes what it has just made. Library files stay untouched.
`HEYA_DATA_DIR/subtitles` holds [downloaded subtitles](subtitles-and-events.md#stored-subtitles). Include it in backups.

### Pictures for the seek bar

Heya uses ready-made pictures beside a video, in the form that Jellyfin saves:

- `Name.trickplay/320 - 10x10/0.jpg`, `1.jpg` and so on, for `Name.mkv`
- `Name.mkv.trickplay/320 - 10x10/0.jpg` and so on

`320` is the width of a picture and `10x10` the number of pictures in a sheet. The files do not say how much time lies between two pictures. Heya works it out from the length of the video and the pictures in the last sheet, and prefers ten seconds. It does not use a set that is incomplete, does not fit the length, or is older than the video.

When there is no set, the worker makes one in the same form, 320 pixels wide and ten seconds apart. About 2.3 MB for each video is a good estimate for `HEYA_VIDEO_CACHE_BYTES`.

### Storage

Each library reads its files through one storage volume. The `storage` column selects it.

| Storage | Root |
| --- | --- |
| `local` | A directory on this host |
| `smb` | A directory in a saved SMB share, read through the Heya client |
| `mount` | A library from the removed mount support. Heya never reads it. See [SMB libraries](smb.md). |

A share that you mount yourself is local storage. Heya does not check the mount.

A volume lists directories, reads file attributes, opens files and reports a root identity.
Each file read checks the scanned stamp first. A changed file returns `rescan_required`.
Background inspection tries a file that seems changed four times before it waits for a scan.

A song whose tags name a store record stays unmatched when that record disagrees. The review reason is `store_length_differs`, `store_code_differs`, `store_title_differs` or `store_artist_differs`.
The length may differ by 2.5 seconds, or by 10 seconds when the title and recording code (ISRC) agree. Guest names in a title are ignored.
An unreachable network root returns `service_unavailable`. A scan retries it with backoff.
A missing file is a change, not an outage.

Local libraries keep the native walk, link roots and file identities described above.
Network libraries are listed one directory at a time. Their scans skip symbolic links and names that differ only by letter case.
A folder library on a mount that ignores case, such as a macOS SMB mount, can list two spellings of a name that open one folder. Its scans take the first spelling.
The mount can show either folder under that name, so rename one of them on the server.
Network storage defines its own stamps from attributes that the server keeps, such as the file ID, size and modification time.

FFmpeg and FFprobe read local files by path.
They read network files from a private HTTP server on `127.0.0.1` with a random port.
Each URL names one checked file under a random token. The token stops working when the FFmpeg run that uses it ends.
The server supports byte ranges and limits concurrent transfers. It has no sessions, credentials or public routes.
Set `HEYA_LIBRARY_TEST_REMOTE=1` only in tests. It reads local libraries as network storage.

### Add an SMB library

An SMB library reads a directory in a share that an administrator saved.

1. Save the share as an [SMB server](smb-servers.md).
2. Register the directory by URL: `make cli ARGS='library add TV tv smb://nas/storage/TV'`.
3. Enable scheduled scans: `make cli ARGS='library configure TV --scheduled true'`.

The administration API accepts the same URL in `root_path`.
Heya matches the URL to a saved server by host, port and share name. Share names compare without case.
The path must be a directory, not a link. Heya checks it through the scan connection before it saves the library.
The library stores the canonical URL in `root_path`. Encoded and plain spellings of one directory give the same URL.

SMB libraries have no link root. They can be watched only through a [local folder](#automation).
Scans and deferred processing use the scan connection of the share.
File delivery, playback, loopback input and Sonic analysis use the playback connection.
Stamps use the file ID, size and modification time. Heya does not use the change time.
The root identity is the host, share, volume serial number and file ID of the library directory.
Deferred processing stops when that identity differs from the identity of the last published scan.
RAR, 7z and tar comic archives need a local path. On SMB storage they get an inspection error.

### Resume a network inventory

A scan of network storage saves one top folder at a time, with its files. The scanner reads up to four folders at once.
`--batch-size` is accepted for network libraries only.
A restarted scan skips the folders it has already saved.

```sh
heya library scan Foreign --batch-size 128 --probe-limit 0
```

A scan that the server runs goes on by itself after a restart. A scan run by hand starts over.
A folder that changes or cannot be read is tried up to four times, then left as it was and reported.
During an outage, the scanner retries with backoff and waits up to one hour. The scan then continues later.

### Missing files

A scan notes the files that it does not find. Once the new files are read, Heya looks at the storage again and decides:

| What happened | What Heya does |
| --- | --- |
| Another file has the same path, or another readable file has the same title | It removes the old row at once. |
| The file is gone, and the rest of the library is there | It hides the title at once and removes the row after 30 days. |
| Much is gone at once, or a folder shows nothing | It changes nothing and asks an administrator. |

"Much" is more than 5 % of the titles of a library and more than 50, more than 500 in any library, or more than half of a small one. Losses of one day count together.
Heya also asks about a folder that is there, shows nothing and held 10 titles or more.
It counts titles that have no file left, so better versions of many episodes are never a question.

Plays, marks, ratings and playlists belong to the title. They keep it, hidden, when its row is gone, and it has them again when a file with the same tags or name returns.
A row stays as long as a bookmark points into its file.
Days on which the folder did not answer do not count towards the 30. Set the number with `PATCH /v1/admin/clean-up`; 0 keeps the rows for ever.

`GET /v1/admin/clean-up/questions` lists what waits for an answer. `look_again` starts a scan, and `gone` hides the titles after one more look.
When the storage does not answer, nothing is hidden and the route answers 409 `library_folder_unavailable`.
At the server, use the [commands](operations.md#work-at-the-server) instead.

Confirm the root before you restart after a root replacement. The restart option discards the saved checkpoints and keeps the published inventory.

```sh
heya library scan Foreign --batch-size 128 --restart-bootstrap
```

The worker checks the saved root identity before processing and publication.
Run `make database-test` to check [scan resume](../src/library/scan/folders.rs) with a synthetic tree and disposable PostgreSQL.

### Trash

An administrator can move unwanted files into the folder `.heya-trash` of their library folder.
Each removal has a folder of its own there, with the old paths inside: `.heya-trash/<removal>/<old path>`.
The files stay on the same file system, so a removal copies nothing. It frees room only when you delete it from the trash.

Subtitles, lyrics and extras go with their file. The pictures and details that Heya knows in a folder go when no media file stays in it.
Files that Heya does not know stay. Folders that are empty afterwards are removed.
A file that changed since the last scan does not move.

The titles leave the library. Their plays, marks and playlists stay, and they work again when the files are back.
A file goes back only if nothing is at its old place.
After 30 days the list calls a removal old. Heya deletes nothing from the trash by itself, also not then.

An administrator can delete single removals for good, or all that are older than a number of days.
Heya shows the files and their size first. A file that was changed in the trash stays.
The plays and marks of the titles stay. The files then count as [missing](#missing-files).

The scan and the watching pass over the trash, like over every name that starts with a dot.
The folder must be writable for Heya. A share needs a [local path](admin.md#a-local-path-for-a-share) for this.

### Recover a scan

1. Open **Libraries** and select the library.
2. Compare **Scan history** with the last successful inventory.
3. If the root is unreachable, restore the registered folder or network share.
4. If files changed during the scan, wait for the transfer to finish.
5. If the attempt stopped, scan again after you confirm the root.
6. Check the pending, retrying and failed file counts separately.
7. Open **Issues** to filter relative paths across all pages.

A stopped worker leaves generation-specific work in PostgreSQL. The dispatcher restores missing deliveries.
An unavailable root stops processing before the worker records file failures.
Correct the source of a failed inspection before scanning again. The scanner retries failed work even when its stamp has not changed.
A missing path with a different file identity receives a new file ID when it returns.

### Artists with one name

One artist folder can hold several artists with the same name. Heya tells them apart by the MusicBrainz album artist ID in the tags.
It counts albums, not files. The ID on most albums keeps the name, if it has at least twice the albums of the next ID.
An album that names only another ID goes to its own artist with the same name.
Albums without an ID, and albums whose tags name several IDs, stay with the first artist.
If no ID leads, Heya keeps one artist and gives it no ID from the tags.
Placeholder IDs, Various Artists and files that list several album artist IDs do not count.
An album stays with the first artist if only its album artist tag names the other ID: its track artist tags name the first one, and no file gives the other ID as track artist.
A part of a joint credit without an ID goes to the artist that keeps the name. With an ID it goes to the artist that has it.
An `artist.nfo` does not apply to a joint album credit in its folder.

#### Performers on compilations

Some files name only "Various Artists" as the artist of the song. If the tags name somebody else as well, that is the performer.
If not, Heya takes the artists that the matched record credits. It uses the artist that the library has, by its ID or by a name that means only one artist, and adds one that is missing.
A song stays without a performer if a name could mean several artists.
The performers go when the song gets another match. They are no evidence for a match. Names in the tags replace them.
The server looks every 10 minutes. It asks again after a day for a song whose record names nobody.

#### A wrong artist ID in the tags

A tag can name another artist of the same name. After matching, Heya compares each matched artist with the artist credits of its matched albums.
The artist moves to the credited artist only if all of these are true:

- No matched album credits the artist that the tag chose.
- The albums that credit an artist of this name agree on one other MusicBrainz ID.
- At least two albums say so, or one album that was matched by its own MusicBrainz ID in the tags.
- No album of the artist is still waiting for a match.

Heya keeps the wrong ID as `musicbrainz_rejected`, so a later scan does not restore it. An artist that an administrator chose never changes.

A tagged ID can also belong to an artist with a wholly other name, such as a guest's ID on the album artist.
Heya compares the name with the record's title, original title and aliases. Accents, punctuation and one letter do not count.
A name in another script decides nothing.
If one name only holds all words of the other one, a matched album or song must be by that record.
The record must credit it, or list it in its discography.
If no name is alike, or that support is missing, Heya rejects the ID. The files go to the artist that keeps the name, or that artist is matched by name.
Heya takes another tagged ID from its files only if that record spells the name.
If another entry of this name has that ID, the albums move to that entry.
A split of a joint credit pairs each ID with the name that its record spells, whatever the tag order.

#### Two artists in one entry

One entry can hold the albums of two artists with the same name. The bound artist and the other artist must both be on MusicBrainz, under different IDs.
An album moves to the other artist only if all of these are true:

- Its matched record credits one main artist, with the same name or a known alias. Featured artists do not count.
- The record credits the other artist's MusicBrainz ID, or at least two albums of the credited record are in the discography of one MusicBrainz artist of that name.
- No album of the credited record is in the discography of the bound artist.

The other artist gets its own entry. The albums and songs keep their IDs, so plays, ratings and playlists stay.
Albums with several main artists, unmatched albums and albums that an administrator placed stay. So do entries that an administrator chose.
Heya keeps the choice as `namesake_artist` on the album, so a later scan does not move it back.
If every album of an entry belongs to the other artist, the whole entry moves to that artist instead.

Guests without albums of their own stay as they are.

#### Names in the credits

A tag entry such as "A, B" is read as two people only when each is a known person, and a name that a sign joins stays whole until MusicBrainz was asked whether it is one artist. A credit that names a person without an ID takes one only when the whole library has exactly one MusicBrainz ID for that name and that ID stands with the same role on the same song or album. Heya never picks an ID by looking a name up alone, because several artists can bear it.

#### Artists that only their albums identify

An artist without a match is bound to the record that its matched albums credit. Every matched album must credit that one main artist, and its title or an alias must be the artist's name.
An artist with two such records, a joint credit or another name stays in review. A tagged ID that the record does not have also keeps it there.

These checks run beside the metadata consumer. Heya keeps the credits of an album record as `artist_credits` and reads them once.

#### A wrong release ID in the tags

When an album first binds, Heya reads the tracks of its record. It leaves the album for review with `album_tracks_differ` if no song agrees with any track.
A song agrees by its title, or by a length within five seconds. An unknown length counts as agreement.
Titles in two scripts and songs marked as bonus tracks decide nothing.

#### Songs settled from the album's track list

A song without a tagged recording ID can be matched from the track list of its matched album.
Heya reads the tagged edition, or at most eight editions.

- One lookup candidate is on the list: the song gets it, if the lengths are within two seconds and both titles name the same version.
- No lookup candidate is on the list, or the lookup had none: the song gets the one recording on the list with its title and length. Featured artists do not count.
- "(Original Mix)" equals the bare title only if no other version of the song has that length. A store's copy of the same song is not another version.

- Several candidates are on the list at the song's length: a file that says explicit or clean gets the recording of that kind.
  Otherwise the song gets the recording on the most editions.
  In a tie, entries with the same notes on separate editions are one song. Any other tie stays in review.

A file says it in the `itunesadvisory` tag, or in brackets in its title or name.
A recording whose version note says more than the file does, such as "live", is not chosen.
A version word from the album's own title does not count.
Heya keeps the rule as `recording_choice` on the song: `album_track`, `most_editions`, `advisory`, `same_song` or `only_candidate`.
The last one means that the list does not hold the song, and one candidate of its artist has its title and length. When the list does not settle a song, the reason is kept as `album_list_reason`.
Songs without a length stay in review.
The album must have a tag for its record, or at least half of its songs on the list.
A new song without a store ID or ISRC is compared before its lookup.
A song or album that gets no answer waits a minute, then longer each time, up to an hour.

#### An album known by its songs

The title and year do not settle every album without tagged IDs. Heya then searches under readings of its title.
The record must be by your artist, and its songs must agree by title and length.
All songs must agree. Two thirds are enough for eight songs or more, if no other record holds half of them.

A reading can leave out the source mark of a rip, notes in brackets, or a catalog number.
`ABC123 Artist - Title` reads as `Title` only when `Artist` is the album artist.
Releases numbered `ASOT`, from A State of Trance, read so whatever the artist tag says.

#### Names and release folders

A track artist such as `Name Sound System (N.S. System)`, on an album by `Name Sound System`, is the album artist. The initials must spell the name.
When a folder gives the album title, a source mark at its end is removed: `-WEB`, `-CD`, `-CDM` or `-CDS`, in capitals, also after `_`.
A title from a file tag stays as it is.

#### Habits of tools and release groups

Heya reads some naming habits that many libraries share.

- A public download tool writes Deezer numbers in the form of MusicBrainz IDs. Heya reads the number. Title and length must still agree with the record.
- Release groups end a title with a source mark, such as `WEB` or `CDM`. Heya also tries the title without it, and the songs must prove it.
- Download managers name a folder `Artist - Album - 2020 - Title`, and release groups use their own form. Heya reads them only when tags do not name the song.
- A folder below one of those, whatever its name, is part of that album unless it is named as an album itself. In a box set this joins subfolders such as `CD 2 - Live` to the box. An album name in the tags still comes first.

#### Choose the artist when you assign

The credit of the picked record decides the artist. The first credited artist counts, not a featured one.
An artist that already has that artist record takes the album. An artist of that name without a match takes it and gets the match. Otherwise a new artist with the same name is made.
An album that the library has moves only if the assigned files are all that it holds, or if you choose the artist.
To choose the artist in `POST /v1/admin/libraries/{id}/files/assign`, send one of these in `target`:

- `item_id` of an artist: each file keeps its album title and numbers, and its album moves to that artist.
- `provider_id` with `artist_id`, an artist of the library.
- `provider_id` with `artist_record_id`, an artist record.

A move keeps the album and song IDs, so plays, ratings, playlists and lyric edits stay with them. Unassign returns the files to their own artist.

#### Two entries of one record

Every 10 minutes the server joins artist entries of one library that hold the same accepted record, when their names prove it too:

- The record lists both names. It lists its title, aliases and translations, without MusicBrainz search hints.
- Or they are one name, apart from case, accents, punctuation, `&` for `and` and a leading `The`.

Every entry also needs proof that its match does not rest on the name. Its files carry the artist's ID, or a provider credit on one of its albums or songs does, or a provider credit of the entry itself names the record. An entry with none of these stays apart. A new folder joins the artist that is there by the same rule.

A match made by hand stays, then the entry with the most songs. A song under inspection makes the entries wait. What the join removed is kept for 90 days in `artist-joins` in the data directory.

### Review matches

Run `heya migrate` to apply metadata recovery and library review in dependency order.
The original lookup list remains available without the review schema.

1. Open **Metadata** and select one library, or select **Issues** in the library details.
2. Choose a review filter.
3. Select **Review** to compare local evidence, proposed identity, sidecar fields and the last operation.
4. For an ambiguous lookup, compare candidates before selecting a match.
5. For an expired suggestion, request a fresh search with the original evidence.
6. To change a known match, supply its Heya Metadata catalog UUID.
7. To correct a display title, save a local title or reset that field.

The queue counts all pending, matched, rejected, retryable and blocked records in the library.
A dismissal applies to the current evidence. Reopen it from **Rejected**. A dismissal does not cancel a running lookup.
A possible duplicate is a comparison between separate local IDs. No review operation merges records or transfers user progress.
For new standalone movies without provider IDs, matching title and year alone cannot combine two files.
Numbered parts and existing source groups keep their associations.
The server preserves the original lookup, previous edits and prior entity with each decision.
A stale decision returns a conflict. Close the dialog and compare the refreshed evidence before trying again.

To accept many items at once, approve every item that has exactly one candidate. See [matching by hand](admin.md#matching-by-hand).

#### Movies without a year

A movie file needs no year in its name. An ID such as `{tmdb-603}` matches directly.
Without an ID, Heya looks up the title. It accepts a match by itself only when both statements are true:

- One film alone has exactly that title among the records that the metadata service returns.
- The runtime of that film is within two minutes of the file.

Otherwise the item waits in the review list with its candidates.
Heya still rejects samples, trailers, extras, disc structure files and a generic name such as `Movie` in an unnamed folder.
A generic name in a named folder takes the folder name.

#### Files assigned by hand

An administrator can assign a file to a movie, to episodes or to a song. Use this for a file that Heya cannot recognize, or that it put in the wrong place.
The choice stays with the file through rescans, moves and renames, and wins over the name, tags and sidecars.
A file that is replaced by a new file loses the choice. Undo the assignment to read the file by its name again.
See [matching by hand](admin.md#matching-by-hand).

For a numbered season, choose season order or absolute order. Each episode needs a distinct positive absolute position for absolute order.
The worker uses published placements for unmatched episodes. Existing matches, file numbers and progress stay in place.
The metadata service does not provide an arbitrary alternate order or a complete missing-file inventory.

### Schedule metadata checks

Use **Settings** in the library details. The four choices default to off and save independently of general library settings.
Each choice requires metadata lookups and a run of the existing `metadata_refresh` task.
The task advances one library by up to 256 available items per run. It stores the cursor with the queued work.
Artwork becomes eligible after seven days, cast after 14 days and ratings after one day.
The metadata service returns a complete edition. All three choices share its conditional read and last check time.
They cannot force a new provider fetch for one section.
Missing episode checks reopen eligible season scopes for local unmatched episodes. They never add media files.

### Write details and pictures beside the media

`heya library save-beside NAME ITEM_UUID` lists the NFO files, pictures and seek-bar pictures that Heya would write for one title. It changes nothing.
The title can be a movie, series, season, album or artist. Seasons and episodes of a series, and albums of an artist, are included.
Without `ITEM_UUID` it counts the files for the whole library instead.
Add `--write` to write the files of one title. The server needs write access to the folder. For an SMB library, set its local folder first.

| `action` | Meaning |
| --- | --- |
| `create` | No file is there yet. |
| `replace` | Heya wrote the file, and its details have changed. |
| `add` | Another program wrote the file. Heya adds missing fields. It changes a value only after an edit or a match that a person confirmed. |
| `nothing` | The file is complete. |
| `leave` | The file stays as it is. `reason` says why. |

An NFO file holds the details, the IDs, the first 30 of the cast, the directors and the writers.
A comment at its end names the fields that were edited in Heya and says whether a person confirmed the match.
Heya writes a picture only where none of that kind exists, and replaces only its own.
It uses originals that it has stored and downloads nothing for this command.
Seek-bar pictures go beside a video in the form of Jellyfin, once Heya has made them.

`adds` holds the lines of an NFO file that are not there yet.

Heya can also do this by itself. Turn it on for each library:

- `save_pictures`: save pictures and seek-bar pictures beside the media. Off unless turned on.
- `save_nfo`: save details in NFO files beside the media. Off unless turned on.

The queue `beside` then looks at each title once, and again when something changes, at most once a day. An edit in Heya counts at once.

A file that Heya wrote ends with a comment that names the fields a person changed. An empty database takes these values over as edits, once for each title, while the file is as Heya wrote it. In an NFO of another program the values are there, but nothing says who changed them. The provider IDs in the file give the title the same match again. Saved pictures and seek-bar pictures are used as they are. Edits of a sort title, a language or a release type are not in the file.

When a video gets another name or folder, Heya saves the files at the new place and removes its own at the old one. Seek-bar pictures move along and are not drawn again. Heya never removes a file that somebody else wrote or changed.
`left_out` lists titles without a file, such as a season without its own folder.
Before the first change to a file of another program, Heya keeps a copy in `replaced` in its data directory.

### Remove a library

`heya library remove NAME` and `DELETE /v1/admin/libraries/{id}` use the same removal.
The command asks you to type the library name. Scripts pass `--yes`.
Both refuse while a scan or inventory holds the library. The API returns `409` with `scan_active`.

One transaction deletes the library row and every local record about its media:

- Files, items, the browse index, progress, markers, file tickets, review state, scan history and grants.
- Profile entries anchored to its items, such as saved titles, reactions and bookmarks. Each changed section gets a new revision, so devices sync.
- Metadata bindings, and snapshots that no other binding uses.
- Sonic profiles of files that no other library contains, and their search rows.
- Queued scan, processing, marker and Sonic jobs, and recent progress undo records.

After the commit, Heya deletes the artwork folders of the library's top-level items.
The hourly cleanup removes any folder that a request recreated.
Item IDs inside playlists, named lists and the play queue stay. Reads hide members that no longer resolve.
The command prints the counts as JSON. The audit log records the removal without an actor.

### Episode names

The scanner reads episode numbers from TV and anime filenames. A name that matches no rule stays `unrecognized_name`.

| Name | Where it counts | Result |
| --- | --- | --- |
| `S01E05`, `S01 E05`, `1x05`, `S01E05v2` | Any TV or anime library | Season and episode |
| `Show Season 1 Episode 3` | Any TV or anime library | Season and episode |
| `Title - 05` | Anime library without a season folder, or in `Season 1` | Absolute number |
| `Title - 05` | `Season 0` or `Season 00` folder in an anime library | Special |
| `Title S2 - 05`, `Title 2nd Season - 05`, `Title Season 2 - 05` | Anime library | Season 2, episode 5 |
| `137`, `137v2` | Anime library, directly in the series folder | Absolute number |
| `Title - 05` | `Season N` folder in a TV library | Season and episode |
| `Show E05`, `Episode 5` | `Season N` folder | Season and episode |
| `Show E05`, `Episode 5` | Anime library without a season folder | Absolute number |
| `Show 05` | `Season N` folder in a TV library | Season and episode |
| `05`, `05 - Title`, `05. Title` | `Season N` folder | Season and episode |
| `[Group] Title 05`, `[Group]_Title_-_05` | Anime library without a season folder, or in `Season 1` | Absolute number |
| `Show - 2024-03-15 - Title`, `show.2024.03.15` | TV library, in the series folder | [Air date](#episodes-named-by-date) |

Bare numbers follow stricter rules than marked numbers:

- A number after only a space needs a leading zero, such as `05`. Otherwise the series folder must match the preceding words.
- In a `Season N` folder of a TV library, a bare number has at most two digits.
- The scanner rejects `264`, `265`, `266`, `480`, `576`, `720`, years, and dates.
- It rejects names that mark specials, trailers, samples, parts, or volumes.

The scanner does not read `103` as season 1, episode 3.

A file with only an absolute number goes to season 1 under that number. Season 0 holds specials only.
It gets a match in one of these cases:

- The series has one regular season.
- A [published episode order](enrichment.md#series-episode-order) places the number. The episode then moves to that season.

Otherwise the episode stays unmatched and appears in [match review](#review-matches).

Some anime names stay `unrecognized_name`:

- A dash number in a `Season 2` or later folder, without a season in the name. It can count from either start.
- A later season in the name that disagrees with the `Season N` folder.
- `Title OVA - 02` and similar names outside a `Season 0` folder.

A file named only by a number needs a name of two to four digits without tags.

An episode NFO can identify a file that matches no rule. It needs a season, an episode number, and a series folder.
Its season must agree with a `Season N` folder. Its show title must agree with the series folder.

#### Episodes named by date

A talk show or news file can name its air date in place of a number. The date has the order year, month, day.
The words before the date must be empty or match the series folder. Movie and anime libraries do not use air dates.

Heya looks up the date in the saved episode lists of the matched series. A `Season N` folder limits the search to that season.
A regular episode wins over a special of the same day.

The file stays in review with `unmatched_air_date` in these conditions:

- The series is not in the catalog, has no confirmed match, or has no saved episode lists.
- No episode has the date.
- Several episodes have the date.

Heya tries these files again when the episode lists of a series in the library change.
A series needs one numbered episode, or an episode NFO, before its dated files can resolve.

### Adjacent files

The inventory includes lyrics, images, NFO documents, Plex match files, subtitles, and video indexes.
Subtitle associations retain language and forced labels and include both files of a VobSub pair.
Matching BIF files and supported files inside a `.trickplay` directory appear as index assets.
The file report lists the associated paths in `companions`.
Adding, changing, or removing an associated file invalidates its dependents.
An unchanged media source can reuse its inspection when its sidecar changes.

The worker uses a bounded read for NFO and Plex match documents.
A title or provider ID needs corroboration from the filename, folder, and relevant identity fields.
An original title can corroborate a localized display title.
An episode NFO needs matching episode numbers and cannot assign a series provider identity.
An album NFO is checked against the album and artist evidence.
A verified movie, series, season or episode NFO also supplies its plot as a description.
Movie and series NFOs supply their genres. A rating counts only when the NFO names it as IMDb.
These NFO values are a fallback, because a media manager can write them and they age.
For each of description, genres and rating, an item shows the NFO value only while no downloaded value exists.
An edit in Heya wins over both. Heya reads a season plot only from the folder of that season.
Heya stores NFO values from ordinal 5000 in `entities_details`, below the downloaded values from 10000.
A metadata write removes the NFO rows of each key that it supplies.
If a refresh later drops a downloaded value, the NFO value returns at the next reprobe.
Run `library scan NAME --reprobe` to read these fields from unchanged NFO files.
It also inspects every media file again.
Conflicts and weak evidence produce `sidecar_conflict` or `sidecar_unverified` in the file report.

The `library_entry` table holds local observations for each identified primary file.
One file can have several episode numbers.
Numbered film parts and audiobook chapters retain their own paths.
Files retain their original numbering even when an external catalog uses a different episode order.

The `media_item` table holds the hierarchy.
The `media_source` table maps items to files and preserves part order.
A split film or audiobook can have several sources.
Multiple episodes can point to the same file.
Each library owns its item IDs, even if another library has the same titles.

### Media inspection

Use `--probe-limit N` to schedule probes for up to `N` pending paths.
With `--probe-limit 0`, the synchronous command finishes name and sidecar processing and leaves media probes pending.
Use `library probe NAME` or a later full scan to resume those probes.

FFprobe reads the container, streams, language tags, audio layout, color information, frame rates, and chapters.
The container can differ from the filename extension.
The optional FFmpeg check decodes up to 250 milliseconds from the first audio and video streams.
A successful sample cannot rule out damage later in the file.
Use `--reprobe --verify` to repeat both checks.

For existing music libraries, use `library scan NAME --reprobe` to read additional tags from unchanged files.
The scanner combines FFprobe fields with ID3, Vorbis, MP4, APE, RIFF and AIFF tags when available.
It keeps repeated credits, sort names, work and movement fields, dates, label and release identifiers, ReplayGain and R128 values.
The scanner limits tag reads to 32 MiB per file. It skips cover decoding during this step.
It accepts up to 512 values, 4 KiB per value and 64 KiB of combined keys and values.
It excludes private account data, comments, arbitrary custom tags, binary frames and audio fingerprints from the tag map.
It reads artwork and lyrics separately. See the [item response](client.md) for field names.

| Document | Inspection |
| --- | --- |
| PDF | Page count, first page dimensions in points, document properties, and encryption status |
| EPUB | Package title, author, language, identifiers, layout, direction, and number of spine entries |
| CBZ | Image count, formats, sampled pixel dimensions, and ComicInfo metadata |
| CBR, CB7, CBT | Image count from the archive directory |
| FB2 | Title, author, language, and section count |
| MOBI, AZW3 | Header title, version, text size, and encryption flag |
| Plain text | UTF-8 character and line counts |

Use the document's `probe.reader` to choose a native reader.
A null reader indicates that the current client needs another format.
EPUB sections do not imply a fixed page count. For each readable section, `probe.spine`
stores its archive path in `href` and an estimate of its text length in `chars`.
The estimate counts Unicode characters and a space per word, as the native reader does.
The scanner reads at most 4 MiB per section and 32 MiB for all sections together.
A section with no usable estimate has a null weight.
The scanner limits PDF input to 256 MiB and text or FB2 input to 16 MiB.
It reads at most 4 MiB per archive metadata document.

### Automation

The worker checks watch settings every five seconds.
It waits for two quiet seconds after filesystem events before queuing a scan.
For the local folder of a share it waits for ten quiet seconds, but at most five minutes, and scans only the top folders that changed.
A scan of the whole library follows when the system lost notifications.
Files that Heya saved beside the media start no scan.
New rights and owners of files start none either.
A new watch on a share starts no scan either. A scheduled scan covers what changed while nothing was watched.
An SMB library without a local folder has no filesystem watch. Use scheduled or manual scans for it.
Only libraries with `scheduled` enabled participate in the `library_scan` schedule.
The default schedule runs at minute 37 of each hour in UTC after you resume it.

```sh
make cli ARGS='library configure movies --watch true --scheduled true'
make cli ARGS='cron resume library_scan'
```

### Metadata

Enable `--enrich true` only for libraries whose title and provider evidence you want to send to Heya Metadata.
Set `HEYA_METADATA_TOKEN` on the worker to process queued requests.
The worker uses the existing completion and catalog feeds.
Known IDs and titles without a saved match cause provider lookups.
A film, series or album binds by name only when exactly one result has the same title and year, and for an album the same artist. Other results go to review.
A [movie without a year](#movies-without-a-year) binds by title only when its runtime also agrees.
Books and audiobooks use the shared service's reviewed edition catalog. They never start a provider search.
The scanner sends only bibliographic fields and supported edition identifiers. It keeps reading positions, chapter IDs, paths and artwork local.
The scanner compares all files for one book before it queues a lookup. Conflicting tags require review even when an identifier matches.
An ISBN, Open Library edition key or ASIN can identify an edition. A work key alone cannot identify one.
An audiobook cannot bind to a printed or electronic book. Confirm ambiguous results with the existing selection action.
The item keeps local properties when no match exists. `details.document_format` identifies the file format.
The native reader supports EPUB, PDF and CBZ. Check `details.reader_unavailable` for unsupported, encrypted, oversized or invalid documents.
For a series with only an AniDB ID, title search can resolve a missing series match.
Album lookups use a MusicBrainz release group when one is known. An Apple Music album ID alone identifies a release.
The scanner skips episode and season lookups without a supported order identifier.

```sh
make cli ARGS='library configure movies --enrich true'
make cli ARGS='library scan movies'
make cli ARGS='library items movies'
```

Use `heya metadata cached ITEM_ID` to see an item's status and candidate list.
Use `heya metadata select ITEM_ID CHOICE_ID` to confirm a candidate.
Use `heya metadata edit ITEM_ID '{"title":"Local title"}'` to replace local overrides.
When you supply a corrected identity with `metadata enqueue`, the server keeps the original scanner evidence for comparison.
Rescans preserve selections for unchanged evidence and keep local edits when upstream data changes.

The catalog feed remains the main update mechanism.
Use `make cli ARGS='metadata refresh movies'` to check existing matches now.
The worker uses saved entity IDs, languages, and conditional requests.
This preserves provider selections and local edits.
The queue combines repeated checks of the same record and language.

For periodic checks, enable `--refresh-metadata true` on an enriched library.
Run `make cli ARGS='cron resume metadata_refresh'` to enable the schedule.
At minute 23 each hour, the scheduler requests up to 500 records with no successful check in seven days.
The task skips pending reads, unavailable items, disabled libraries, and parked errors.
A manual check can retry a parked error.
The worker uses the normal retry delay for temporary failures.

### Fixture checks

| Directory | Indexed files | Identified primary files | Names for review |
| --- | ---: | ---: | ---: |
| movies | 110 | 26 | 4 |
| tv | 214 | 75 | 4 |
| anime | 196 | 104 | 3 |
| anime-absolute | 64 | 58 | 0 |
| music | 190 | 94 | 6 |
| musicidv3 | 4 | 4 | 0 |
| books | 6 | 6 | 0 |
| audiobooks | 9 | 9 | 0 |
| Total | 793 | 376 | 17 |

The original tree has 799 files.
The scanner skips six system, text, theme, or hidden files.
The 26 film files represent 25 films because one film has two parts.
The 75 television files contain 79 episode numbers.
The fixture includes 269 eight-byte video placeholders and six malformed sidecars.
These counts can overlap with recognized names.

## Local data and collections

Two library settings of `PATCH /v1/admin/libraries/{id}` are on unless turned off.

- `use_local_data`: read NFO and `.plexmatch` files, and show the pictures beside the media. Turned off, the pictures are hidden at once. NFO values are dropped as their titles are scanned again.
- `on_screen`: look [who of the cast is on screen](playback.md#who-is-on-screen) when somebody starts a title. For films and shows, on by default.
- `auto_collections`: add matched titles to provider collections. Turned off, existing collections stay and nothing is added.

## Failure modes

A failed or interrupted walk keeps the previous catalog and any verified additions already published.
A partial walk cannot mark absent paths as missing.
If files change during the walk, retry after the transfer finishes.
Processing failures preserve the committed inventory.
A worker backs off between transient failures and records a file issue after the fourth attempt.
A source that changed after inventory needs a fresh observation.
The scheduler and filesystem watch can supply that observation.
A synchronous inspector failure returns an error after inventory publication and leaves the work queued.
A worker restart resumes saved processing through River.
If no primary media remains, check the library root before using `--allow-empty`.
A successful scan marks absent files as missing.
A file that returns at the same path recovers its ID.
A move across filesystems or an ambiguous rename can appear as a missing file and a new file.

## Measure inventory and processing

Run `make backend-inventory` from the Heya project root to create 8,000 empty movie files in a temporary directory.
The [benchmark](../tests/service/inventory_scale.rs) runs against disposable PostgreSQL.
It pauses processing and measures initial inventory, an unchanged scan, then an edit, move, removal and addition.
All three scans share one pending processing job. The benchmark then resumes the worker and measures publication.
It also checks an unchanged scan and one addition after the queue drains.

Use `make backend-inventory SCAN_FILES=400000` for a large inventory.
Above 20,000 files the test stops before processing. These measurements cover local paths and database work.
Real file inspection and network storage have separate costs.

## Library and direct playback checklist

The [backend roadmap](roadmap.md) tracks the remaining server work.

- [x] Copy the legacy library and verify every file link against the V3 test data.
- [x] Classify primary media, extras, artwork, subtitles, lyrics, NFO files, and Plex match files.
- [x] Parse film parts, episode ranges, absolute anime numbers, music tags, books, and audiobook chapters.
- [x] Run scans directly or through River with one active scan per library.
- [x] Test repeated scans, partial failures, concurrency, missing files, and recovery in disposable PostgreSQL.
- [x] Preserve identity across confirmed moves and distinguish replacements from renames.
- [x] Group files into films, series, episodes, artists, albums, tracks, and books with stable item IDs.
- [x] Connect supported items to metadata requests, selection, and update feeds. Preserve local edits.
- [x] Add users, sessions, and library permissions before exposing file details to clients.
- [x] Provide [authenticated browsing, search, progress, and direct playback](client.md) for the native client.
- [x] Test incremental scans, filesystem notifications, scheduled scans, and recovery on a 5,000-file NFS share.

## Source

- [Scanner commands and worker](../src/library/mod.rs)
- [Library storage and the loopback input](../src/library/volume.rs)
- [SMB storage](../src/library/volume/share.rs)
- [Storage migration](../migrations/0005_library_storage.sql)
- [Storage tests](../tests/service/storage.rs)
- [Inventory and catalog schema](../migrations/0001_heya.sql)
- [River processing and retries](../src/library/deferred.rs)
- [Fixture and recovery tests](../tests/library.py)
- [Scanner pipeline tests](../tests/scanner.py)
- [Client tests](../tests/service/client.rs)
- Run `make backend-enrichment` from the Heya project root to test the scanner handoff between both services.
- [Network share test](../tests/service/share.rs) · `make backend-share` from the Heya project root on macOS with OrbStack

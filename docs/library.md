# Libraries and scans

This guide explains how to add your media, how to name files, and what Heya does with them. It is for the person who runs a server.

Heya reads media files and does not change them. It writes to a media folder only after you turn that on, or when you use the trash.

## Contents

- [Add a library](#add-a-library)
- [Name your files](#name-your-files): films, series, anime, music, books
- [Scans](#scans), [automatic scans](#automatic-scans) and [problems](#recover-a-scan)
- [Metadata](#metadata)
- [NFO files, pictures and subtitles beside the media](#nfo-files-pictures-and-subtitles-beside-the-media)
- [Save details and pictures beside the media](#save-details-and-pictures-beside-the-media)
- [Missing files](#missing-files) and [trash](#trash)
- [Prepare playback and artwork](#prepare-playback-and-artwork)
- [Media inspection](#media-inspection)
- [Storage](#storage)
- [Remove a library](#remove-a-library)
- [Commands](#commands)

## Add a library

A library holds one kind of media: `movies`, `tv`, `anime`, `music`, `books` or `audiobooks`. It can have several folders, on local disks and on [network shares](smb.md).

1. Open **Settings** → **Libraries** → **Settings** in the client.
2. Press **Add library**. Enter a name, a kind and a folder. Heya scans the new library by itself.
3. Open **Settings** → **Users** and give each account access to the library.

The same on the command line:

```sh
heya library add "Films" movies /media/films
heya library scan "Films" --queue
heya user grant alex "Films"
```

In a container, use the path inside the container.

A folder can be in one library only. The same holds for a folder above it or inside it.
Links to folders are not followed. A link to a file must stay inside the library, or inside the folder that you name with `--link-root` when you add it.

## Name your files

Heya reads names, folders and tags. It looks for the title, the year and the numbers. An ID in the name always helps: `{tmdb-603}`, `[imdb-tt0133093]`, `{tvdb-…}`, `{tvmaze-…}` or `{anidb-…}`.

### Films

```text
Harbor (2019)/Harbor (2019).mkv
Harbor (2019) {tmdb-12345}/Harbor.mkv
```

A film needs no year. Without a year and an ID, Heya accepts a match only when both statements are true:

- One film alone has exactly that title.
- Its runtime is within two minutes of the file.

Otherwise the film waits for a [decision](matching.md). Heya ignores samples. Trailers and other extras belong to their film or series.
A file with a general name, such as `Movie.mkv`, takes the name of its folder.

### Series

```text
Night Ferry (2016)/Season 01/Night Ferry S01E05.mkv
Night Ferry (2016)/Season 00/Night Ferry S00E01.mkv
```

Season 0 holds specials. A name that matches no rule stays `unrecognized_name`.

A file can hold several episodes: `S01E01E02E03`, `S01E01-E03`, `S01E01-03` or `1x01-02`. It plays once and marks all of them as watched.

TVDB can count a double episode as two where Heya shows one. Then the files after it stand one episode too far. Choose the right episodes on the season page, or give a list to `heya library place-episodes`:

```sh
heya library place-episodes < places.tsv
heya library place-episodes --apply < places.tsv
```

Each line has the file ID, the season and the episodes, such as `1,2`. A fourth field gives the part for an episode in several files. Tabs separate the fields. The first command only shows the changes. Watch marks go with the files, and scans keep the new places. Add `--undo` to take back the latest move of the seasons that the listed files came from.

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

A number without a mark follows stricter rules:

- A number after a space needs a leading zero, such as `05`, or the folder must match the words before it.
- In a season folder of a TV library, it has at most two digits. `103` is not season 1, episode 3.
- Picture sizes, codec names, years and dates do not count as numbers.

A file with only an absolute number belongs to season 1 under that number. When the metadata service has the [order of the series](enrichment.md#series-episode-order), the episode moves to its season.

These anime names stay `unrecognized_name`:

- A dash and a number in a `Season 2` folder or later, without a season in the name
- A season in the name that disagrees with the folder
- `Title OVA - 02` and similar names outside a `Season 0` folder

An NFO file with a season and an episode number can name a file that no rule fits.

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
The series needs one numbered episode, or an episode with an NFO file, before this works.

### Music

```text
Artist/Album (2008)/01 - Song.flac
Artist/Album (2008)/CD 2/01 - Song.flac
```

Tags come first, and names help when tags are missing. IDs from MusicBrainz in the tags give the best results.
[Music matching](music-matching.md) explains artists of one name, compilations and editions.

### Books and audiobooks

```text
Author/Title (2010).epub
Author/Title (2010)/01 - Chapter.mp3
```

The server indexes EPUB, PDF, CBZ, CBR, CB7, CBT, FB2, MOBI, AZW3 and plain text. The client can open EPUB, PDF and CBZ. An item says in `details.reader_unavailable` why it cannot be opened.

### Files that Heya gets wrong

An administrator can [assign a file](matching.md#assign-files-by-hand) to a film, an episode or a song. The choice stays with the file through scans and new names.

## Scans

A scan runs in two steps. It first records the names, sizes and times of all files. Then workers read what is new or changed.

- Films and series can appear before Heya has read the files. Starting one reads it at once.
- Music and books appear after Heya has read their tags.
- A file that did not change is not read again.
- Clients update their pages by [live events](events.md#live-events) while the scan runs.

A file keeps its ID when you move or rename it within a folder of the library. Progress, ratings and playlists belong to the title and stay as well. If the new name gives an episode another number, the watch marks and the chosen title go with the file. If Heya cannot tell which file it is, the marks stay at the episode.
A new file with an old name gets a new ID.

When you copy files during a scan, the scan can miss some. Start another one after the copy ends.

### Automatic scans

- **Schedule:** Turn on scheduled scans for the library, and the schedule `library_scan` for the server. By default it runs at minute 37 of each hour.
- **Watch:** Heya scans soon after a change in a local folder. It waits until no file changed for two seconds, or ten seconds for the local path of a share.

A network share without a [local path](smb.md#give-a-share-a-local-path) cannot report changes. Use the schedule for it.

```sh
heya library configure "Films" --scheduled true
heya cron resume library_scan
```

### Recover a scan

1. Open the library and look at the last scan and its issues.
2. If the folder does not answer, restore the disk or the share.
3. If files changed during the scan, wait until the transfer ends.
4. Start the scan again.

- A scan that a worker runs continues after a restart of the server. A scan in the terminal starts over.
- On a share, a scan saves each top folder when it is done. A folder that changes or cannot be read is tried up to four times, and then stays as it was.
- An unreadable or damaged file does not stop a scan. It appears in the issues. The next scan tries it again.
- If the folder shows no media at all, Heya keeps the last state. Check the folder before you use `--allow-empty`.

## Metadata

A new library asks the [metadata service](enrichment.md) about its titles. Heya sends titles, years, numbers, IDs and similar facts. It never sends paths, progress or your edits.

- To keep a library to itself, turn metadata lookups off, or run `heya library configure NAME --enrich false`.
- Choose a [language](admin.md#metadata-language) for each library.
- Changes at the service arrive by themselves. To ask again by time as well, set an interval of 30, 60 or 90 days with `--metadata-refresh-days`.
- `heya metadata refresh NAME` checks all matched titles now.

Doubtful matches wait under [**Settings** → **Matches** → **Needs you**](matching.md).

## NFO files, pictures and subtitles beside the media

Heya uses files that other programs saved beside the media:

- NFO files in the form of Kodi and Jellyfin, and `.plexmatch` files
- Pictures, such as `poster.jpg`
- Subtitles, with their language and the mark `forced`
- Lyrics
- Seek-bar pictures in a `.trickplay` folder, and BIF files

An ID in an NFO file helps the match. Heya compares it with the names and folders first, because NFO files can be wrong. A conflict shows as `sidecar_conflict`, and an ID without support as `sidecar_unverified`.
Descriptions, genres and ratings from NFO files show only while the metadata service has none.

To ignore NFO files and pictures, turn off `use_local_data` for the library. Heya hides the pictures at once, and drops the values from NFO files when it reads the titles again.
To read more fields from unchanged files, run `heya library scan NAME --reprobe`. It reads every media file again.

## Save details and pictures beside the media

Heya can also write such files, so that other programs and a new installation can use them. Both settings are off at first:

- `save_pictures` saves pictures and seek-bar pictures.
- `save_nfo` saves details in NFO files.

Heya needs write access to the folder. A share needs a [local path](smb.md#give-a-share-a-local-path).

An NFO file holds the details, the IDs, up to 30 of the cast, the directors and the writers. A comment at its end names the fields that a person edited.

- Heya writes a picture only where none of that kind exists, and replaces only its own.
- In an NFO file of another program, it adds missing fields. It changes a value only after an edit or a match that a person confirmed.
- Before the first change to a file of another program, it keeps a copy in the folder `replaced` of its data directory.
- When a video moves, the files that Heya wrote move with it. It never removes a file that somebody else wrote or changed.
- It looks at a title again after a change, at most once a day. An edit in Heya counts at once.

A new Heya server takes the saved edits and IDs over, once for each title. Edits of a sort title, a language or a release type are not in the files.

To see what Heya would write for one title, run `heya library save-beside NAME ITEM_ID`. Without an ID, it counts the files for the whole library. Add `--write` to write the files of that title.

| `action` | Meaning |
| --- | --- |
| `create` | No file is there yet. |
| `replace` | Heya wrote the file, and its details have changed. |
| `add` | Another program wrote the file. `adds` lists the new lines. |
| `nothing` | The file is complete. |
| `leave` | The file stays as it is. `reason` says why. |

## Missing files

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
Days on which the folder did not answer do not count towards the 30. Set the number with `PATCH /v1/admin/clean-up`; 0 keeps the rows forever.

`GET /v1/admin/clean-up/questions` lists what waits for an answer. `look_again` starts a scan, and `gone` hides the titles after one more look.
When the storage does not answer, nothing is hidden and the route answers 409 `library_folder_unavailable`.
At the server, use the [commands](operations.md#work-at-the-server) instead.

## Trash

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
The folder must be writable for Heya. A share needs a [local path](smb.md#give-a-share-a-local-path) for this.

## Prepare playback and artwork

Workers prepare media in the background, so that playback starts and seeks quickly. When a queue is paused, playback computes what it needs.

| Task | Queue | Result |
| --- | --- | --- |
| `keyframes` | `video_preparation` | Seek points for video that the server can copy |
| `trickplay` | `video_preparation` | [Pictures for the seek bar](#pictures-for-the-seek-bar) |
| `loudness` | `audio_preparation` | Loudness and peak of a song |
| `fingerprint` | `audio_preparation` | A fingerprint of up to 120 seconds of a song |
| `artwork` | `artwork` | The usual [sizes of pictures](artwork.md) |
| `on-screen` | `on_screen` | [Who of the cast is on screen](playback.md#who-is-on-screen) |

A video is prepared when somebody plays it. To prepare every video ahead of time, set `HEYA_VIDEO_PREPARE=all` or choose it under **Settings** → **Films and TV** → **Timeline pictures**. This reads every video file as a whole.

`HEYA_VIDEO_CACHE_BYTES` limits the seek indexes and seek-bar pictures that Heya makes. The default is 5 GiB. When space runs out for a video that somebody plays, the oldest files go. Work ahead of time stops instead.

To prepare a part of a library, run `heya library prepare NAME TASK --limit 16`. Pass the returned `after` with `--after` to continue. With `--item ID --now`, the task runs for one file in the terminal.

### Pictures for the seek bar

Heya uses the pictures that Jellyfin saves beside a video, in one of these folders:

- `Name.trickplay/320 - 10x10/`
- `Name.mkv.trickplay/320 - 10x10/`

`320` is the width of a picture, and `10x10` the number of pictures in a sheet. Heya does not use a set that is incomplete, does not fit the length or is older than the video.
Without a set, Heya makes one in the same form, with a picture every ten seconds. One video needs about 2.3 MB.

## Media inspection

Heya reads the container, streams, languages, color, frame rate and chapters of video and audio with FFprobe. For music, it also reads the tags, up to 32 MiB for each file.
The container can differ from the file extension.

| Document | What Heya reads |
| --- | --- |
| PDF | Page count, first page dimensions in points, document properties, and encryption status |
| EPUB | Package title, author, language, identifiers, layout, direction, and number of spine entries |
| CBZ | Image count, formats, sampled pixel dimensions, and ComicInfo metadata |
| CBR, CB7, CBT | Image count from the archive directory |
| FB2 | Title, author, language, and section count |
| MOBI, AZW3 | Header title, version, text size, and encryption flag |
| Plain text | UTF-8 character and line counts |

`probe.reader` in the [item](client.md) names the reader for a document. For an EPUB, `probe.spine` lists the sections with an estimate of their length in `chars`.
Heya reads PDF files up to 256 MiB, and text and FB2 files up to 16 MiB.

`heya library scan NAME --verify` also decodes a short sample of each audio and video file. A good sample does not rule out damage later in the file.

## Storage

Every folder of a library is `local` or `smb`.

| Storage | Folder |
| --- | --- |
| `local` | A folder on this computer, also one that the system mounts from elsewhere |
| `smb` | A folder in a [network share](smb.md), which Heya reads by itself |

Heya knows a file by its place, size and time and, on Unix, its file number. Before each read, it compares them. A file that changed since the scan returns `rescan_required`.

On a mounted network share, some file servers cause special cases:

- If the share ignores case and shows two names that differ only in case, Heya keeps one of them. Rename the other one on the server.
- A name that the share lists but cannot open is skipped. The scan counts it in `unopenable_names`, and nothing under it counts as missing.

FFmpeg opens local files by path.

## Remove a library

Use the client, or run `heya library remove NAME`. The command asks for the name. Scripts pass `--yes`.

Nobody can open the library from then on. A worker then deletes its files, titles, progress and access from the database. Playlists drop its titles.
Media files stay.

## Commands

| Command | Result |
| --- | --- |
| `heya library list` | Libraries and their last scan |
| `heya library scan NAME` | Scan in the terminal. `--queue` gives the work to the server. |
| `heya library scan-status` | The latest scan of each library |
| `heya library items NAME` | Titles with their IDs |
| `heya library files NAME --review` | Files with unknown names, damage or doubtful NFO files |
| `heya library files NAME --missing` | Also list missing files |
| `heya library paths NAME` | Folders with their IDs |
| `heya library add-path NAME FOLDER` | Add a folder |
| `heya library probe NAME` | Read files that still wait |

`heya library --help` lists all commands. See also the [work at the server](operations.md#work-at-the-server).

## Source

- [Libraries and scans](../src/library/mod.rs)
- [Names](../src/library/parse/)
- [Storage](../crates/media/src/library/volume.rs)
- [Tests](../tests/service/scanner.rs)

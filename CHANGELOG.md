# Changelog

What changed in Heya Server, newest first. Put new entries under **Unreleased**.
A release moves them under its version, and its GitHub release shows that section.

## Unreleased

### Added

- The server can look after your domain at Cloudflare: it follows your public address and proves the domain for the certificate, so no port has to be open for that. It changes only its own records. `home.<domain>` can lead to the server inside your home. See `/v1/admin/network/domain/cloudflare`.
- The check from outside can try your domain too: whether it leads to you, and whether the certificate is valid. It needs metadata service 0.1.29.
- The server gets a certificate from Let's Encrypt for your own domain, and renews it. Set it under `/v1/admin/network/domain`; port 443 of the name must lead to the server.
- A song or album whose title is Japanese, Korean or in another script is found by its other names, such as `heavy rotation` for ヘビーローテーション, and how kana and Hangul sound. `known_as` holds the name to show below the title, where a source gives one. After the update, the names of the whole library come in the background.
- A film or episode that is paused for longer than an administrator allows can end by itself, and the app says why. Off unless you set it. Music never ends this way.
- An administrator can limit players outside the home networks: how many of an account play at once, and the best quality of video and music. The limits are for the server, and an account can have its own. At home nothing changes. `/v1/admin/stream-limits`
- The server can speak HTTPS with your own certificate, at the same port as HTTP. An administrator sends the files under `/v1/admin/network/certificate`, and a new certificate counts without a restart.
- An administrator can require HTTPS from everybody outside the home. At home, HTTP always works.
- The server can ask the router to open a port (PCP, NAT-PMP or UPnP). It does so only when HTTPS is required outside and no administrator has a password that anybody would guess. The router closes the port within an hour when the server is gone.
- Jellyfin apps find the server on the home network by themselves while they may use it. In a container, the server announces the address for home that you added.

### Changed

- Each title knows whether it has Dolby Vision, HDR10+ or Dolby Atmos, as it does for 4K and HDR. Every list asked all files for it when it opened.
- The question for skip marks on the internet no longer comes before the other steps of a start. It runs beside them, and a start waits for it at most 0.3 seconds from the moment when it was asked.
- The search for seasons that still need skip marks asks the database about an eighth as often. It waits until half of the 16 places are free, not one.
- Lists of songs, albums and artists by plays start from what was played, not from the whole library. With 374,000 songs, a page takes about 20 ms, not 540. The albums of a decade are found by an index in 10 ms, not 170.
- **More in** a genre, the start page of the search, the review of matches and the admin overview read less. The genre row draws at most three albums of an artist before it takes more of them.
- The log names a statement as slow from 5 seconds on, not from 1.
- The database does less work in the background and in lists. The search for songs without a fingerprint, the sums of genres and letters, and the checks of matches run only when they are needed. A scan that loses a file looks at the files beside it, not at the whole share. Plays of artists and albums are added up from their albums, not from every song.
- Home, the TV page and the lists of shows by watch state read much less. Each watched episode knows its season, and each season knows how many episodes it has and when the newest came. Triggers keep both up to date.
- The music analysis reads each song from a share once, two songs at a time, and measures its loudness in the same decode as its sound. On a NAS this took 19 % less processor time for the decoding of six songs. The results are the same. A song counts toward the memory limit with its whole file, and a file larger than a quarter of the limit is read in place.
- All background work runs at a lower priority than playback: skip marks, loudness, fingerprints, the reading of new files and previews. Before, only the FFmpeg programs of the music analysis did. It also gives way: two programs at most while somebody plays, and fewer while the disks or the processor are busy, also with the work of other programs.
- `/v1/admin/playback` lists only what plays or is paused, and says `paused` for every app.
- Background work no longer waits for the disk after everything that it saves. Thousands of such waits held up what people save and play. A crash of PostgreSQL can lose its last second, which the next run makes again. What people save, and the notes about files beside the media, still wait.

### Removed

- The addresses `/v1/admin/libraries/{id}/missing` and `/missing/held`. The clean-up does their work since 0.1.13. The app before 0.1.6 shows these pages empty.

### Fixed

- **Play** on a show with many episodes answers at once. The Simpsons, with 812 episodes, took more than 20 seconds and now takes 44 ms. The cards of the current, next and previous episode are read side by side.
- A video starts after 0.3 seconds when the online skip marks do not answer, not after 1.5. A later answer is kept for the next time.
- The Dashboard shows only what really plays. A song or video whose app has said nothing for 30 seconds goes away by itself, and comes back when the app does. Before, it stayed for up to 4 hours. A device shows one title at a time, and songs that are loaded ahead do not show. The number of streams, the stream limit and the nightly clean-up go by the same rule. A paused app of ours stays while it is connected, and a paused Jellyfin app for 5 minutes.
- An NFO file has the description that a person wrote in Heya. It had the provider's.
- An undo of a match puts back the year that the folder named. A year that a person wrote stays. Matches accepted before this version keep the new year.
- An empty database reads back what a person changed in Heya from the NFO files that Heya wrote: title, year, date, overview, original title, tagline, age rating, genres and keywords. The mark was in the files, but nothing read it.
- A song or video starts at once while a scan, the music analysis or the search for skip marks writes. Each start waited for all of them, and for every other start, up to 10 seconds on a busy server. A start that still takes longer than a second is in the log with the time of its steps.
- An answer to a question of the clean-up may take 55 seconds instead of 10. It looks for every file once more, which a large folder did not finish.

## 0.1.13 - 2026-12-27

### Added

- A client that was away learns whether it missed anything: the socket gives marks for the titles, the profile, the own settings, podcasts, jobs and the administration, and only what differs has to be read again. An open client also hears what another device of the account changed, what the command line, the night and an import did, and when a right to a running playback ends.
- The music analysis has two limits: songs at the same time, up to 32, and the memory that they may hold together. Whichever is reached first keeps new songs waiting, in their order. A song that somebody plays does not wait. Without a setting, Heya takes one song for each processor core and a quarter of the free memory, up to 4 GB.
- Heya cleans up every night. It removes the entries of files that are gone for 30 days, counts data that nothing needs and optimizes the database. An administrator sees what each part did last and can start it, under `/v1/admin/clean-up`.

### Changed

- The music analysis takes the songs that somebody played or loves first, the latest before the others, so that mixes and similar songs are useful long before a large library is through.
- Heya finds the true peak of a song itself, without the resampling to 192 kHz that FFmpeg does for it. The peak can differ by 0.1 or 0.2 dB from an earlier one.
- Files that are gone no longer wait for a confirmation. A file that was replaced leaves no entry behind, and a title without a file is hidden at once. Heya asks only when much is gone at once or a folder shows nothing, because a disk may be away. Plays, marks and playlists stay and are there again when the file returns.
- Two searches that run in the background all the time read much less of the database: the next titles for the picture queue (0.2 seconds to 3 ms) and the next seasons for skip marks (10 seconds to 1).
- The music analysis takes the songs of a folder together, after those that somebody played or loves. A disk reads them much faster than songs from all over the library.
- A scan no longer waits for the disk after each folder. On a busy server it spent most of its time with that. The next scan finds again what a crash loses of the last second.

### Fixed

- The analysis of a library that somebody asked for runs with low processor priority again and does not pause between its groups of songs.
- An update or restart of the server no longer ends the analysis of a music library or the rebuild of an index. It goes on afterwards. Only an administrator's cancel ends it.
- A nightly task that a stop of the server interrupts goes on after the start. Before, it waited for the next night.
- The rebuild of an index first removes the half-made ones that earlier rebuilds left when they were cut off.
- A file that was deleted before the server had read it no longer keeps other missing files of its folder visible for up to a day.

## 0.1.12 - 2026-12-27

### Added

- The match review, season numbering, local folders of shares, scans, failed jobs and the watch orders of collections give the parts of their English sentences as codes and values, for clients in other languages.
- The match review finds the files of its rows without reading the links of all files, about 0.2 seconds less.
- An administrator can add the addresses of the server, under `/v1/admin/network/addresses`. Clients get the list after they sign in, and the server proves at each address that it is the same one.
- A search for music by its sound says the parts of its reason one by one in `reason_say`, for clients in other languages.
- The credit of lyrics, the name of a listening party and the playback summary say the name or number inside them on its own, for clients in other languages.
- A mix says what its English title and description are about, in `title_say` and `description_say`, so that a client in another language can write them itself. Mixes from before say it once they are made anew.
- An administrator can try from outside whether a port leads to this server, under `/v1/admin/network/reach`. heya.media tells the public address and calls the port there. It stores neither.

### Changed

- "Continue watching" on Home and TV, and "Next up" in Jellyfin apps, take about half the time for an account with a long history.
- The rows of recently added series and anime, the sidebar and the TV page open faster. Finding out what is new in each show compared every episode with every show.
- The list of shows by last watched, and with only watched, begun or unwatched shows, opens faster again.
- Films, TV and their recommendations open a little faster for an account with a long history.

### Fixed

- Details and pictures that are written anew beside the media keep their entry. Before, each of them left an old one behind among the missing files.
- Titles have the day on which their file came to the storage. 0.1.11 took the oldest time that a network share names, which is often the day of airing, so an old episode that arrived today did not count as new. The next scan of each library sets the days. Where the storage does not know the day, it is the one on which Heya found the title.
- "Recently added" puts shows in the order of their newest file. Since titles have the day of their file, some shows had the day of another episode.
- Watching passes over new rights and owners of files. A server that sets them for all files each hour started a scan of whole libraries each time.
- A server that is told to stop no longer ends with an error because a job did not finish in time. The job goes back to its queue, as before.
- The analysis of a large music library no longer stands still between groups of 64 songs. Finding the next ones took more than a minute there, and it began only when the last song had ended.

## 0.1.11 - 2026-12-26

### Added

- An administrator can name the home networks and the trusted proxies of the server, under `/v1/admin/network`. Behind a trusted proxy the server knows each client by its own address, so one wrong password no longer slows down everybody.
- A television can sign in to the API for Jellyfin apps with a code of six digits ("Quick Connect"). Somebody who is signed in to Heya types the code and allows the device.
- A client can also look at scans, task runs, the overview, hardware, the video cache, sign-ins, log counts and the file lists of a library over its open WebSocket.
- An app for Jellyfin can send its log after a failure. Heya keeps the newest 20 in `app-reports` in its data directory.
- An administrator can move unwanted files into a trash and put them back, under `/v1/admin/trash`. A preview shows the files, their size, and the plays, marks and playlists of each title. What lies there can be deleted for good, one removal or all older than some days, after a list with the size. Heya never does that by itself.

### Changed

- `X-Forwarded-Proto` counts only from a trusted proxy. If Jellyfin apps reach the server over https through a reverse proxy, name the proxy's address as trusted. Until then they are told an http address.
- "Recently added" goes by the day on which a file came to the storage. Before, it was the day of the scan, so a whole library had the same day. Titles that are here already get their day with the next scan of their library.
- A season whose name only repeats its series is called by its number, such as "Season 2".

### Fixed

- A scan of a share that was cut off goes on when the server reads the local folder of the share meanwhile. In 0.1.10 every later scan of that library stopped at once.
- The server in a container keeps less freed memory. It could hold more than 6 GB after work on pictures and sound. Set `MALLOC_ARENA_MAX` to choose another limit than 4.

## 0.1.10 - 2026-12-26

### Added

- The rows of Home, films, TV, books, Music and a title's page say what stands inside their English titles, such as the artist or the genre, in `title_say`. A client in another language can then make the title itself.

### Changed

- A share with a proven local path is no longer asked over the network where the disk shows the same numbers as the share. The local path then also tells what is new, changed or gone.
- The list of shows opens faster by last watched, and when only watched or unwatched shows are asked for.
- "Next up" in Jellyfin apps leaves out begun episodes, because the apps show them under "Continue watching" already.
- A client can use its open WebSocket in place of many requests. It names the administration pages that it shows and gets a new answer only when something changed. It can report the player, the progress and the plays in one message. Administrators' clients hear at once what another administrator changed.
- A player that is idle or paused stays in the list of players while its client is connected, without a report every 15 seconds.
- The server log no longer has a line for each request that went well. It keeps those that were refused, failed or took a second or longer. The level `debug` shows all of them.

### Fixed

- Loudness, fingerprints and waveforms of songs read the local path of a share. Before, they always read the music over the network.
- Files that Heya writes beside the media no longer start a scan of the whole library when they are many.
- Series no longer have a joined genre beside its parts, such as "Action" and "Action & Adventure". Heya reads the genres of all series again once. This needs Heya Metadata 0.1.28.
- When the metadata service restarts, the reading of new genres goes on after a minute instead of 15.
- An ID in a details file of another program keeps its attributes when its value is right.
- The search for seasons without intro marks takes seconds again. With thousands of new seasons it ran for a quarter of an hour and longer, on two processor cores.
- A database query ends within ten seconds after the server that asked was stopped.

## 0.1.9 - 2026-12-26

### Changed

- The server log has a line for each request of a Jellyfin app: the route, the names of the parameters, the answer and the program. It holds no titles, names or tokens. This shows what an app needs that Heya does not have.
- Home, the TV page and the list of series find the next episode of each show faster.

### Fixed

- Home opens fast again for an account with many watched episodes. After an import of 15,000 plays it took up to ten seconds.
- Jellyfin apps learn whether the account may download. Before, Heya always said no, and Infuse probably plays nothing then.
- A Jellyfin app that asks for an address Heya does not have gets the answer "not found". Before, some addresses gave it the page of the browser client.
- A film, an episode or a song that plays goes on when the server is restarted or updated. Before, the player had to start it anew, and Jellyfin apps stopped.

## 0.1.8 - 2026-12-26

### Added

- A library on a share can be watched for changes when its folder has a local path on the server. Heya then scans only the folders that changed.

### Changed

- An administrator can turn on the API for Jellyfin apps, with a plain switch like the one for Subsonic.
- A long list of songs with filters can show its first titles before it has counted them all. A client asks for this with `later=true` and reads the count, the letters and the options afterwards.
- The review of matches can show its rows before it has counted everything that waits. A client asks for this with `later=true` and reads the counts afterwards with `part=counts`.
- One choice decides for all libraries when trickplay pictures are made: when somebody plays the video, or ahead of time. Local folders were always prepared ahead before.
- Titles matched before metadata 0.1.23 lose genres that are none, such as "interview" or the name of a chart. Heya reads only the genres again, once, in the background.
- A library asks online services for intros and credits first, and makes only what they do not have. Episodes and movies that somebody added or played last come first. When the day's requests are used up, the job goes on the next day.
- New servers look up intros and credits online from the start. TheIntroDB and AniSkip then see the titles of the whole library, in time, and the server's address, but no account. Servers from before keep their setting. See [skip markers](docs/playback.md#skip-markers).
- New installations use PostgreSQL 19. An installation on 18 keeps working. See [the move from 18 to 19](docs/install.md#move-an-installation-from-postgresql-18-to-19).

### Fixed

- The page of trickplay pictures counts the videos that have pictures beside them, also when nobody has played them yet. It says how many are beside the media, made by Heya and missing, and Heya makes only the missing ones.
- The page of libraries says at once whether a folder is read from its local path. Before, it said "not checked yet" until somebody opened the folder.
- The queue keeps the place in a song until its last ten seconds. Before, it lost the place once the song counted as played.
- Seek-bar pictures that get ready while Heya saves a title are saved beside the video a minute later. Before, they could wait a month.
- Heya adds its lines to an NFO file again when another program has written the file anew, at most once a day. Radarr does this to most films every day.

### Removed

- Heya no longer asks SkipMeDB for markers. Its makers offer it only to their own plugin.

## 0.1.7 - 2026-12-26

### Added

- Heya can save pictures, seek-bar pictures and NFO files beside the media by itself. Each library has a setting for pictures (`save_pictures`) and one for NFO files (`save_nfo`). Both are off until you turn them on.

### Changed

- An album whose songs have other lengths than every edition of its record is no longer in the review of matches when the record is right and has all its songs. The title or the ID must agree, or every song has its match when the title is in another script. The edition stays open.
- The review of matches says so when an album has more songs than its record.
- An album and a song are of the year of their first release, also when the tags of the files name the year of a later edition. A year that a person set stays.
- Lists of songs, albums and artists open faster for an account with a long listening history.
- Songs with several filters at once, such as a genre, an audio format and years, answer in a second or less. Some took more than twenty seconds.
- The next episode of each show is found faster, on Home, on the TV page and in the list of series.

## 0.1.6 - 2026-12-26

### Added

- Heya can fix the open matches of a library as best it can. It first shows what it would do and why, with examples. An administrator then starts it, and can take the whole run back for 30 days.
- An administrator can listen to 30 seconds of a file while matching it. It counts as no play.
- Music candidates in the review of matches have a cover, and the songs of the album with their lengths. A mark shows which of them are here.
- The seek bar uses ready-made pictures beside a video, such as those that Jellyfin saved. Heya makes only those that are missing, in the same form.
- `heya library save-beside` lists the NFO files, pictures and seek-bar pictures that Heya would write beside the media of one title, and writes them with `--write`. It replaces `export-sidecar`.
- Artists, albums and songs take several filters at once: genres, years, audio format, and played or not.

### Changed

- An NFO file whose ID matches the ID in the path or in the tags counts, even when its title is spelled differently or its year differs. An episode may name its series as the accepted `tvshow.nfo` does.
- Work ahead on seek-bar pictures stops when the video cache is full. It no longer removes older ones.
- The admin pages for matches and the overview answer sooner. They no longer wait for suggestions that are still being read; `candidates_pending` marks those, now also in `/v1/admin/metadata`.
- The songs of a library can no longer be sorted by `bitrate`, which took longer than a request may. Films and shows keep it.
- Lists open sooner: their filters no longer look through the whole listening history or the titles of other kinds. Long lists read their total and letters from a kept count. The first start after the update makes these counts, which can take about 10 seconds.
- The server starts on a database that a newer version has updated, and names what it does not know in its log. Until now it refused.

### Fixed

- An artist no longer keeps a wrong lossless mark after two copies of a song are joined, and one without any song left is no longer listed.
- The review of matches no longer asks about titles whose NFO file and record have the same ID. A real contradiction shows both sides, and `keep` says that the match is right.

## 0.1.5 - 2026-12-26

### Changed

- Lists and other text travel compressed (Zstandard, Brotli or gzip), whichever the client reads. Films, songs, pictures and streams stay as they are.
- Small answers are sent at once instead of waiting for the client to confirm the one before.

### Fixed

- A film with very many tracks starts sooner and keeps up. FFmpeg reads the parts of a film straight from the folder when the share also lies on the server.
- A guest in the credit of a song, such as "N, X", is linked to the right artist when several have that name and only one of them shares a credit with N elsewhere.

## 0.1.4 - 2026-12-26

### Changed

- A film starts sooner. The server measures the graphics card's paths only until one keeps up, and holds the result for a day instead of half an hour.

### Fixed

- A film in Dolby Vision profile 5 is converted on the graphics card, also with picture subtitles. It needs a VA-API card with OpenCL.

## 0.1.3 - 2026-12-26

### Added

- A client can ask for the main colors of up to 100 pictures in one request.
- The event socket tells a client when a playback of its sign-in was stopped, expired or was withdrawn.
- `heya library album-artists` lists albums that their folder and tags give to one artist, and `--apply` puts them together.

### Changed

- The main colors of a picture are kept, and no longer worked out for each request.

### Fixed

- A film in Dolby Vision with an HDR10 picture is converted on the graphics card, as 0.1.2 already promised.
- A picture subtitle no longer makes the server convert up to 12 extra seconds of film for each segment.
- A graphics card that runs out of time once under load is not left out for three minutes.
- An album whose songs name no album artist, only different guests, is one album of the artist that its folder and tags name.
- A credit such as "Artist, Guest, Writer" on an album by that artist is no longer an artist of its own. A guest is linked when the name can only mean one artist, and an unproven name is looked at again later.

## 0.1.2 - 2026-12-26

### Added

- Songs and audiobook chapters that a browser cannot read, such as ALAC or WMA, arrive as an AAC copy.

### Changed

- Video conversions use the path that asks the least of the processor, not the fastest one. Between equals CUDA comes first, then Quick Sync, then VA-API. A path must still keep up with playback.
- Quick Sync under Linux converts HDR and places picture subtitles without the processor.

### Fixed

- The list of playing streams leaves out songs that a client only loaded ahead, and the number of streams counts what plays.
- HDR video converted on an Intel or AMD graphics card was much too dark.
- Video with burned-in picture subtitles stalled, above all in HDR. Intel and AMD graphics cards under Linux now do all of it.
- Dolby Vision video with an HDR10 layer is converted on the graphics card too, when it has an OpenCL driver.
- Burned-in Blu-ray subtitles are no longer stretched in films without black bars.
- The load of the server, repeated background checks and the place of a playing song no longer wait for a busy disk.
- The load of the server shows disk traffic in a container too.

## 0.1.1 - 2026-12-26

### Fixed

- Convert HDR and 10-bit video on Intel and AMD graphics cards under Linux. Both fell back to the processor.
- Keep video pieces and status notes from waiting for a busy disk.

## 0.1.0 - 2026-12-26

The first public version of the new Heya Server.

### Libraries

- Movies, series, anime, music, books and comics, from local folders and SMB shares. Files are only read.
- Scans that resume after a stop, optional folder watching, and NAS files that stay the same when names or times shift.
- Local trailers, extras, NFO files and artwork beside movies and episodes.
- A folder on an SMB share can also have a local path, and a folder belongs to one library.
- Editing of details and artwork, files assigned by hand, and mixed-up seasons found and moved.

### Matching

- Titles, seasons and episodes matched through Heya Metadata, including absolute anime numbering and double episodes.
- Songs matched by tags, album track lists, store IDs and AcoustID fingerprints. Unsure matches wait for review.
- Separate artists for shared names, joint credits split, and wrong tags corrected.
- Viewing orders for series, and collections of related anime.

### Playback

- Direct play, copying and conversion with hardware acceleration, HDR tone mapping and quality choices.
- Styled and picture subtitles, subtitle search and download, and intro, recap and credits markers.
- Loudness, waveforms, crossfade points and lyrics for songs.

### Listening and browsing

- Shared queues, playlists, smart lists, mixes, radio, moods and tempo, and search that forgives typos.
- Sonic analysis for similar songs, journeys and search by description.
- Play history, statistics, and ListenBrainz and Last.fm connections.
- Imports of listening history from ListenBrainz and Last.fm, which go on after a restart.
- Sign-in with Plex, linked Plex playlists, and an import of what was watched and heard there, with a preview and an undo.

### Installation

- Container images for AMD64 and ARM64 with jellyfin-ffmpeg, plus NVIDIA CUDA and Intel OpenVINO variants.
- The server serves the browser client from `HEYA_WEB_DIR`.

### Apps of others

- APIs for Jellyfin and Subsonic apps. Both are off until an administrator turns them on.

### Administration

- Limits per account for age ratings, streaming quality, streams at once, downloads and editing.
- Accounts with access per library, API tokens, work windows, job names, logs, storage and a support file.

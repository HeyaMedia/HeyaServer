# Changelog

What changed in Heya Server, newest first. Put new entries under **Unreleased**.
A release moves them under its version, and its GitHub release shows that section.

## Unreleased

## 0.1.61 (2027-01-02)

- Add a Music videos library to browse, search and play local videos. Name files `Artist/Title [upload ID].mkv` or `Artist - Title.mp4`. The upload ID is optional. The artist page shows local videos when one artist matches the name and you can open both libraries.
- Changing the router port, the addresses of the server or the Last.fm key now takes an administrator who signed in. An API token can still read them.
- The server asks the metadata service for the credits of each album once a month instead of every day. A new match still asks at once.
- The log names the app behind a request, the item that it is about and how long it took. Changes show up at the normal level, and so do slow and failed requests. Names, addresses, searches and keys stay out of it.
- New guides explain the first steps, moving from Plex or Jellyfin, sharing with others and what to do when something fails.

## 0.1.60 (2027-01-02)

- Artist pages also show confirmed videos from IMVDb and TheAudioDB. Different cuts can appear separately, and each upload appears once.

- When the catalogue knows a recording’s LRCLIB ID, the server can check it directly when you open lyrics. It still checks the song against your file and falls back to the usual search.

## 0.1.59 (2027-01-01)

- The browser client lets you choose the keys of every shortcut, under **Settings > This device > Keyboard**.
- Covers show sooner in the browser client when you go back to a page.
- Search for party guests also finds songs on a disk that is slow to answer.

## 0.1.57 (2027-01-01)

- The list of signed-in devices says when each one was last active.
- Party guests can browse artists and albums and hear a short preview before adding a song.
- You can protect your account with an authenticator app and use recovery codes if you lose it.
- You can change your username while your devices stay signed in.

## 0.1.56 (2027-01-01)

- Guests can scan a party QR code and add songs to the host's queue without an account.

## 0.1.54 (2027-01-01)

- The server asks the metadata service once an hour what has changed, instead of every minute. While new titles are being matched, and for 30 minutes after, it asks every minute.

## 0.1.53 (2026-12-31)

- The database has 135 tables instead of 186, in its own schema `heya_server`, and most pages read it faster.
- Moving an existing installation requires a stop. Finish migration 0217 and the file step fill, keep a backup, stop every server and database client, run the new image with `transfer`, then run `migrate` and start it. Back up the `heya_server` schema. Returning to the old version loses new writes.
- After a restart, video previews go on within minutes instead of about an hour.

## 0.1.52 (2026-12-30)

- Making video previews no longer keeps the database busy with a slow query, or fills the log with warnings about it.
- The browser client has the live additions of the app 0.1.34: new titles appear on an open page by themselves.

## 0.1.51 (2026-12-29)

- Changing the queue right before the next song on a Chromecast no longer plays the song that you replaced.

## 0.1.50 (2026-12-29)

- Subsonic and Jellyfin apps count and name only the songs and genres that the account may open.

## 0.1.49 (2026-12-29)

- The browser client has the dashboards for libraries, films and streaming of the app 0.1.33.
- Music Analysis shows the last 24 hours faster after a large import.
- When music analysis switches to the CPU after an error, the log names the model and gives the input dimensions.

## 0.1.48 (2026-12-29)

- The browser client has the limits for the background picture of the app 0.1.32.
- File names are read by the public library `heya-names`, which other programs of Heya use too. The results are the same.

## 0.1.47 (2026-12-29)

- The browser client has the fixes of the app 0.1.31: Undo in the queue, the remembered sort order and the filter menu.
- The server is a workspace of crates, one for each area. A change in one of them builds in seconds. [Source layout](docs/develop.md#source-layout) says what belongs where.

## 0.1.46 (2026-12-29)

- The browser client has the new settings pages and the artist page with details on demand.
- A lookup that finishes at once is no longer read twice from the metadata service.
- The database, storage and network code is a crate of its own, so that it builds and tests without the rest of the server.

## 0.1.45 (2026-12-29)

### Added

- Music analysis reports how many songs are in progress and how many finished a step each hour in the last day.
- **Which movie was it?** finds films and series in your library even without a language model. Tonight, the assistant and connected AI apps can search by story too.
- Story search gives keywords room alongside a long plot. **More like this** uses the same descriptions when the catalog has no recommendations.
- Ask Heya about the scene you are watching, with local cast and book answers and optional dialogue sharing that stops at your place.

## 0.1.44 (2026-12-29)

### Changed

- The images carry jellyfin-ffmpeg 8.1.4-1. Burning in picture subtitles no longer stalls in some cases, and jumping by key frames works on more HEVC files.

## 0.1.43 (2026-12-29)

### Changed

- Metadata lookups no longer identify your server. Heya collects answers by receipt and repeats missing questions after a restart.

### Fixed

- Failed sign-ins still slow down when many different names are tried.
- Jellyfin apps have stricter picture access and keep at most 32 active sign-ins per account.
- New Quick Connect requests can replace the oldest unapproved codes.
- Sharing a title and changing playlist artwork now check current access.
- Changing network settings, devices and library paths requires an administrator signed in to Heya.
- A single network address can no longer occupy every connection.
- Browsers block framing of Heya and remember when secure connections are required.
- Picture links for requests now check the whole signature before accepting it.

## 0.1.42 (2026-12-29)

### Added

- The device picker can show when your receivers were last seen and which casting protocols they accept.
- **What was done to each song** is one list now: loudness, key and tempo, fingerprint, genres and moods, search by description, beginning and end, beats, and AcoustID. `GET /v1/admin/music-analysis` has it in `steps`, with done, missing, old, unfit and failed songs, the pace and the time left. `GET /v1/admin/music-analysis/steps/{step}/songs` lists the songs behind a number. The server fills the list once in the background, and no song is analyzed again for it. See [Music analysis](docs/sonic.md#what-was-done-to-each-song).
- Play films and episodes on AirPlay receivers that accept video by URL without pairing. Tested with a stand-in receiver.

### Changed

- **Finding the beats** of songs goes on until all songs have them, and no longer stops for the next hourly run. New songs get their beats with their analysis.

### Fixed

- Reporting nearby Chromecasts and AirPlay speakers is now accepted only from the home network, with standard device ports and non-link-local, non-loopback addresses. Devices always fetch media from an address chosen by the server itself, and AirPlay speakers read media locally.

## 0.1.41 (2026-12-28)

### Added

- Find films and series by describing the story in Danish or English. Exact titles still come first.
- Music facts show credits, studios, labels, band members and related recordings. Open the songs and albums in your library from those facts.
- Start a radio from a songwriter, producer, label, studio, or the covers of songs you own.

### Fixed

- The release waits for its checks when none has passed yet. It stopped before, so 0.1.40 has no images. This version includes it.

## 0.1.40 (2026-12-28)

### Added

- Open the book behind a film or series by its Open Library work ID. See adjacent titles when the franchise gives their positions.

- `GET /v1/items/{id}/facts` gives what links an item to others: the **soundtracks** of a film or a series and the films of an album, from MusicBrainz, and its **prizes**, the **book** or game behind it and its **places**, from Wikidata. `GET /v1/people/{id}/facts` gives a person's prizes. A link opens the item when it is in the library.

- **AirPlay speakers with a screen** show the title, artist, album, cover and place of the song that is heard. It has been tried with stand-ins only.

### Changed

- **Finding the beats** of songs takes as many songs at once as the music analysis (`sonic_tracks`), and no longer two. The graphics chip then works all the time. While somebody plays something, it still gives way.
- The page of an **artist** shows `cutout`, `clearart`, `banner` and `landscape` pictures from its own folder, before those of others. **Films and series** have `clearart` and `banner` too, from their folder or the catalog. All names are those of Kodi, and no scan is needed.

### Fixed

- Moving titles to the trash or back at the end of a scan waits a moment and no longer fails with `scan_active`.

## 0.1.39 (2026-12-28)

### Added

- **Music on speakers with AirPlay 2**, without an Apple device: queue, mixing, volume and history work as on a Chromecast. It has been tried with software speakers only. It needs `heya clock` in the home network and `HEYA_CLOCK`; without them nothing changes. See [AirPlay speakers](docs/operations.md#airplay-speakers).
- `GET /v1/music/artists/{id}/concerts` gives an artist's **coming concerts**, and **what was played** at past ones with your own songs of these titles. It is empty until heya.media may ask Ticketmaster and setlist.fm.
- `GET /v1/music/artists/{id}/biography` gives the **biography in the reader's language**, when there is one. What you wrote yourself or have in your files always stays.
- `GET /v1/music/artists/{id}/news` gives the titles of **music news** about an artist, with the paper and the link.
- **Edit > Artwork** of an artist knows `cutout`, `clearart`, `banner` and `wide`: choose, upload, or back to automatic. Several backdrops can be chosen in an order with `pictures`, and `chosen` lists them.
- `GET /v1/admin/libraries/{id}/unmeasured-songs` lists songs whose **file is damaged**, with the reason and how much of the song can be read, so that they can be replaced. [Songs that cannot be measured](docs/sonic.md#songs-that-cannot-be-measured)
- **Fladder** and other Jellyfin apps that ask for pictures without saying who they are now get them, when a Jellyfin app is signed in at the same network address. All accounts that use one there must be allowed to see the title. [Jellyfin apps](docs/jellyfin-apps.md#pictures)
- Jellyfin apps get an index of the pictures over the seek bar, which Fladder needs, and the years of a library.
- An administrator can say what a **device** can and cannot play: AV1, HEVC, 10-bit video, HDR, DTS, TrueHD and the largest picture. Heya then converts for it, whatever its app says, in Heya's own apps, Jellyfin apps and on Chromecasts. `PUT /v1/admin/sessions/{id}/abilities`

### Changed

- The **moods** of an artist, such as Angry or Dreamy, play songs that sound like them, up to 100 and others each time. Until now they also played comedy skits and very short tracks, and seldom more than 30.
- What plays in a Jellyfin app now shows why it is converted, and no longer that its container differs.
- Jellyfin apps get **AV1** as it is only when they name it among what they play. For all others Heya converts it to H.264, because it stutters on televisions without a decoder for it. An app that takes no converted stream still gets the file.

### Fixed

- A biography from **Wikipedia** names it, with its license.
- The sound of **converted films and episodes** no longer drops for a moment every four seconds, in all apps and browsers. Recordings in `.ts` files no longer lose pictures at these places when they are converted.
- **Edit > Artwork** now lists the pictures in the item's own folder too, such as `fanart.jpg` and `backdrop1.jpg` of an artist, and one of them can be chosen. Until now it said that there was no picture, although the page showed them.
- A backdrop that somebody chose comes first among those that change softly.
- **MP3 songs inside a WAV file** can be measured and converted. FFmpeg gave up on them.
- **Songs of silence and very short ones** no longer count as failed. Neither they nor damaged songs are tried again until their file changes.
- The activity list has **one entry for all damaged songs** of a library instead of one for each job.
- **Find out who is on screen** no longer fails for a file whose title was taken away while it played.

## 0.1.37 (2026-12-28)

### Added

- The page of an **artist** can show more: `artwork` has a `cutout`, `clearart` and a `banner`, `details.moods` the moods of its music, and `overview_language` the language of the biography. `artwork_sources`, `overview_source` and `sources` of `/v1/items/{id}/backdrops` say whom to name beside them. They come from TheAudioDB once heya.media has them. A picture of it fills a gap and replaces none.
- `GET /v1/items/{id}/share` also gives the public address of a film, a series, a season and an episode. Its `links` name what the item belongs to: a song its album and each of its artists, an episode its season and its series.
- **Jellyfin apps** show the small pictures over the seek bar, and one app can control another of the same account, for example the television from the phone. Nobody sees the apps of another account. [Jellyfin apps](docs/jellyfin-apps.md)
- `GET /v1/admin/disks` lists library folders whose **disks do not answer**, since when, and for a day also those that are well again.

### Changed

- When the disks of a library folder hang, Heya no longer waits for ever. After 30 seconds, playing says `disks_do_not_answer`, and work on this folder waits without using up a try. Heya asks again every minute and goes on by itself. All pages stay open, and the server starts and stops as usual.
- The **banner on Home** shows at least two titles with a trailer, if equally good ones have one. The two you watched last keep their place.
- A **series in the banner on Home** plays its trailer too. Until now only movies and episodes did.

## 0.1.35 (2026-12-28)

### Added

- A container can **start without a person**: an empty server takes its first administrator, its name and its libraries from the environment, passwords also from files. [Start without a browser](docs/install.md#start-without-a-browser)
- When a start fails, the log says what is missing: the database, its password, the data folder, or a media folder that cannot be read. Heya waits up to 30 seconds for a database that is still starting.
- `GET /v1/items/{id}/share` gives the public address of a song, an album or an artist at heya.media. It is null for one without a match. The address says nothing about this server or its accounts.

## 0.1.34 (2026-12-28)

### Added

- Podcast episodes have their **chapters**: `GET /v1/podcasts/{id}/episodes/{episode_id}/chapters`.
- An account with an **age limit** below 18 no longer gets explicit songs: not in lists, search, radios or mixes, and not in Subsonic and Jellyfin apps. Heya learns from Deezer and Apple which songs these are. It needs heya.media 0.1.48. Songs that nobody calls explicit stay visible.

### Changed

- Background work asks less of the database: pictures are prepared for eight titles in one job, and the search for known jobs is over ten times faster.
- After a sudden stop, the preparation of artwork goes on where it was. It began again before.

### Fixed

- A video file that goes to **another show** takes what was watched along, also when several files move at once.
- Films in very many blocks on a network share can be read: Heya no longer gives up on them after 15 seconds.

## 0.1.33 (2026-12-28)

This version also brings what stands under 0.1.32, which got no release.

### Added

- When a requested title has arrived in HeyArr, Heya scans for it by itself within about two minutes, and the request shows it: see [Requests](docs/requests.md).

## 0.1.32 (2026-12-28)

### Added

- **Who is on screen** shows a first, rough list soon after the start, from the seek-bar pictures. While you watch an episode, the server already looks at the next one.
- With the right to edit, you can say who somebody on screen really is. It goes for the whole film or show, and stays when you replace a file.
- Accounts can request films, series, seasons and albums that the libraries lack. An administrator connects HeyArr once and gives `may_request` to the accounts that may: see [Requests](docs/requests.md).
- **Administration** warns when the last good backup is older than two days, and shows its date under **Storage**. Your backup script tells Heya about each good copy: see [Back up](docs/operations.md#back-up).

### Changed

- **Who is on screen** finds more people: a face from the side gets the name of the same person seen from the front. The work can run on the graphics chip.

### Fixed

- When you rename episodes to other numbers, their watch marks and chosen titles go with the files, also when two files change places.
- A film whose file you rename or replace by another keeps its watch marks.

## 0.1.31 (2026-12-28)

### Added

- `heya library place-episodes --undo` takes back the latest move of the seasons that the listed files came from.

### Removed

- Four API routes that nothing used: `/v1/admin/runtime-limits`, `/v1/admin/jobs/waiting/{kind}`, `/v1/podcasts/categories` and `/v1/music/playlists/import`. Playlist files are imported under **Settings** as before.

### Fixed

- **Undo** of moved episode numbers keeps every watch mark. Before, one could be lost when the move had joined two episodes that were both watched.

## 0.1.30 (2026-12-28)

### Fixed

- A Chromecast on a television that still wakes up now starts at the first press. The server tries again for up to 20 seconds, and more presses do not start it twice.

## 0.1.29 (2026-12-28)

### Added

- `heya library place-episodes` puts video files at the episodes that a list names, also as part of an episode in several files. Watch marks go along, a scan keeps it, and the season page can undo it.

### Fixed

- After the connection to a network share broke and came back, a folder could stay unreadable until the server restarted.
- On a phone, the browser client has larger chips, straight headings, and links that are easy to read on a dark book page.

## 0.1.28 (2026-12-28)

### Changed

- The browser client has its own layout on a phone, with a menu from the left, a full-screen player and sheets from below. Add it to the home screen, and it opens like an app.
- A search for songs by a description looks in the results of the analysis first, such as style, mood and tempo, and then by sound. In the background, the server builds an index for the sound once. This needs pgvector 0.8 or newer.
- An update of the container image fetches only the program and the browser client, about 85 MB in place of 660 MB. The image itself is about 160 MB smaller. The first update to this version still fetches all of it.

### Fixed

- When the connection breaks during a copy onto a network share, no hidden half file stays behind.
- The reader of ZIP files, which opens books and uploads, is a newer one without the known holes of the old one.
- `heya library credit-names --apply` can run twice in one second. Before, the second one stopped with "File exists".

## 0.1.27 (2026-12-27)

### Added

- An artist whose name is in another script, such as a Japanese or Korean one, is found by the names in Latin letters that releases use.
- Songs go to a Chromecast as one stream that the server mixes like the app: an album has no gap, other songs follow your crossfade setting or MixRamp, and with DJ mixing the beats of two songs meet. Volume leveling can also make a quiet song louder there. An account with a limit for music still gets one song after the other.

### Fixed

- When the folder of a watched library goes away, the reason shows at once. For a moment it could say that the watcher did not run.

## 0.1.26 (2026-12-27)

### Added

- Music analysis shows how far the beats and the tempo of your songs are: how many have them, how many are left and the pace. The two files of the model that finds beats are one entry in its list.
- A program such as HeyArr can read a whole library, page by page, with `GET /v1/admin/inventory`.

### Changed

- A new song gets its beats and its tempo right behind its analysis when no other song waits. Before, it waited for the next hourly run.
- The page of Music analysis opens at once in a large library. Its counts can be a minute old there.
- Pausing Music analysis also pauses the search for beats in older songs.
- The tempo of a song comes from its beats where they are steady, then from its tags, and last from the music analysis. This holds for the song information, the filters and lists by tempo, the statistics and Ask Heya.

### Fixed

- On a Chromecast, a film that you pause stays paused when you choose other tracks right after it.

## 0.1.25 (2026-12-27)

Versions 0.1.22 to 0.1.24 were not published. Their changes are here.

### Added

- Play on a Chromecast: the queue, movies and episodes, with pause, seek, volume, next and previous. The server steers the device, so it plays on when you close the app. The app has to find the device first and needs a version that can do that.
- On a Chromecast you can choose the audio track and the subtitles, and repeat a song or the queue. Songs follow your setting for volume leveling, as far as the device can turn them down.
- An administrator can add a Chromecast by its address, and choose which accounts may use each one.
- A speaker group goes on when it moves to another of its devices.
- `PUT /v1/admin/network/casting` sets the address that a Chromecast fetches from. Without it the server chooses an IP address at home.
- The server finds the beats at the start and end of each song, so that a player can lay the next one over it as a DJ does. It works through the library by itself, once an hour for up to 55 minutes: loved and often played songs first, then all others. It waits while music analysis has work, and does less while something plays. The model that finds beats is a download of 11 MB.

### Changed

- Ask Heya and AI apps see the tempo and the key of most songs. The tempo comes from the tags of the file, or from the music analysis where the tags have none.
- A playlist that they make keeps its course, such as calmer towards the end. Songs of about the same energy change places so that a player can mix them.

### Fixed

- Covers load even when the Cover Art Archive is slow. The background work that fetches pictures ahead gave up after four seconds. Now it waits up to 45.

## 0.1.21 (2026-12-27)

### Added

- Connect AcoustID under **Administration > Metadata**, and Heya finds songs without a match by their sound. The server asks AcoustID itself, with the key that you approve there. It only looks songs up and submits nothing. Without a connection this is off. Songs that waited since the service lost its access are looked up as soon as you connect.
- The list of voices for the radio host says how each one sounds, feminine or masculine, and which accent it has.

### Changed

- The mixes at the top of Music come in an order that a player can mix, as radios do: the tempo fits first, then the key. Their last songs are chosen a little for it, the others by taste as before. A mix gets the new order when it is next drawn.
- The radio host no longer says that it is an AI voice. The app still shows it. Samples of voices are made anew.

## 0.1.20 (2026-12-27)

### Fixed

- The first administrator of a new server may open all libraries. Until now a library that they added stayed closed to them until they granted it to themselves.

## 0.1.19 (2026-12-27)

### Changed

- Radios and guest DJs put songs that a player can mix behind each other: first by tempo, then by key. The choice of songs stays the same. Albums, playlists, journeys and trips through the years keep their order.

### Fixed

- The mix for the first decade of the last century is called "1900s mix", not "0s mix".

## 0.1.18 (2026-12-27)

### Added

- Titles, texts and pictures come without any setting. The server uses `https://heya.media` by itself and makes its own random identity for lookups. `HEYA_METADATA_TOKEN` goes on working, and an empty one counts as not set. Set `HEYA_METADATA_URL` to `off` to ask no metadata service.

### Changed

- The server stays below the speed limit of the metadata service. When the service says that it was too much, all lookups wait together and go on afterwards. None of them counts as failed.
- The pages of composers and other people in music cost the database less. Their full recount runs once a week at night. Changes still show within moments.

### Fixed

- A person keeps all songs on their page when some of their credits name them without an ID.

## 0.1.17 (2026-12-27)

### Added

- Every voice can be chosen for the radio host, also one that Heya does not know, such as a new or a custom voice of the provider. An administrator sets one for each character, and each person can choose another. When the provider refuses a voice, the suggested one speaks.
- The server measures how every song begins and ends: its silence, its own fade and the loudness of the first and last minute. A player gets this as `edges` with the song that it prepares, and can let the next one begin at the right moment. New songs get it with their analysis. The new task `song_edges` reads two minutes of each song from before, once an hour, after the analysis and behind playback. Songs that are about to play come first.

### Changed

- The radio host performs live: it laughs, whispers and holds back. A second step writes how an actor would play the words. A break costs about 2 cents in place of 3. Servers with the old voice `marin` or the old model `gpt-audio-1.5` move to the new ones. Somebody who chose one of the two on purpose has to choose it again. Every other choice stays.

### Fixed

- A season gets its intros and credits also when the sound of one episode is damaged. The episode is read as far as it decodes. Before, it failed the whole season.

## 0.1.16 (2026-12-27)

### Added

- The radio host talks like a person. It tells a short story in up to 20 seconds, such as how a band met, a new album that is coming or what two songs have in common. It does not repeat itself within ten breaks. There are five characters: Easy-going, Cheeky, Late night, Big energy and Just the facts.
- The radio host can mention the weather of a town that the person picks, at most once an hour. It comes from Open-Meteo, which gets what is typed in the search for a town, and the rough place. No town is chosen at first.
- Each voice of the radio host can be heard in each character, also before the host is turned on. The server keeps every sample, so each is paid for once.
- The server lists the AI models that the key can use, with their prices, and says when the provider shuts one down. Each feature has a test that tells what it cost.

### Changed

- The radio host uses two models now, one that writes (`host_words`) and one that speaks (`host`). A break costs about 3 cents, and an hour of music about 6.

### Fixed

- A radio plays a song once. The copy on a compilation and the other mixes of a song by the same artist no longer follow it in the same queue. This holds for every radio, mix, guest DJ and changing playlist, and for the songs that are added at the end of a queue. Of two copies the whole song in the better file is played. A thumbs down is still for one mix only.
- Songs on compilations have their performers in place of "Various Artists", also when only the record that they are matched to names them. Radios, the radio host, the play history, lyrics searches, exported playlists and loved songs on Last.fm use them. The names go away again when the match changes.
- The performers of a song stand in the credited order, and each song lists them with their IDs (`performers`).

## 0.1.15 - 2026-12-27

### Added

- Music has collections: series of albums, such as "Vol. 1" to "Vol. 95" of one name. The server finds them by the titles of the albums. Editions of a volume take one place, and special editions have a shelf of their own. MusicBrainz adds the volumes that are missing and series by several artists. A collection plays as a radio, as a trip through its years or volume by volume.
- Playlists for several people: the owner adds accounts of the server, to listen or also to change. Each song shows who added it. Everyone sees only the songs of their own libraries, and how many are hidden.
- Two accounts can share a daily mix of what both play, once both have agreed. Each song says whose it is.
- An assistant answers questions about the own library, such as "a calm playlist for half an hour". It shows titles that are really there and proposes playlists, which are saved only when the person wants it.
- "What was that film with …?" finds films and shows from a vague description, first those in the library.
- "What are we watching tonight?" suggests films and shows for one or two accounts, for the time that is left and a wish in own words. Only titles that both can open.
- "Previously on …" tells what happened in a show up to the last watched episode, and nothing of what comes later.
- A radio host can speak a few sentences between two songs, every 5 to 8 songs, in a voice made by AI. It is off until the person turns it on, and uses only what Heya knows about the songs.
- The AI provider can paint a cover for a playlist from its name, its genres and a wish. The picture is seen first, and kept only when the person wants it.
- **Fix matches** can ask the AI provider about the titles that its rules leave. It suggests matches, and an administrator takes them or not. It never renames a file.
- These AI features need an AI provider. An administrator enters its key, a monthly limit in dollars and a model for each feature, and can turn off each one. AI is off at first. Each account needs a permission and has a switch of its own.
- AI apps such as Claude can use Heya through MCP: find music, films and shows, read your playlists and statistics, make and change playlists, and play songs in a running Heya app. It is off until an administrator turns it on. Each account can turn it off for itself, and an administrator can turn it off for an account. See [AI apps](docs/ai-apps.md).
- A personal token can be read only. The server then refuses every change with it.
- The server can say which of the cast is on screen, for the title that somebody started. It compares faces with the photos of that title's cast, on the server itself, and leaves out everybody it is not sure of. Each library has a switch. The first use fetches two models of 39 MB together.
- A list of new and coming releases of the artists that an account plays or loves, for the last 90 days and ahead.
- Playlists come from a file: the account data of Spotify, a Google Takeout with YouTube Music, CSV and M3U. A preview shows what was found, and missing songs take their places when they arrive.
- A smart playlist can draw from several sources in shares, such as favorites and songs never played, and keep its songs until a chosen day.
- Each song of a mix says why it is there, such as a song that it sounds like or the year in which it was last played.
- A mix for the time of the day, from the genre that the account often plays then. It appears only with such a habit.
- "Do not learn from this" for a song or a playlist: its plays stay in the history but no longer shape the mixes and the suggested albums.

### Fixed

- A picture or a playlist file that takes longer than ten seconds to arrive, such as from outside the home, is no longer cut off.
- The page of a film or an episode, and Play, no longer wait up to 0.3 seconds for PostgreSQL to plan the question for skip marks.
- Mood and style mixes, Library radio, Deep cuts, Time travel and random albums draw from the whole library. They took the same songs from the start of the alphabet.
- Radio, similar music and the Echo, Flow and Voyage DJs work for a song without music analysis. The songs of its album, its artist or its genres stand in.
- Time travel picks a decade that has enough songs.
- A style mix accepts the name the analysis uses, such as `Electronic---Trance`.
- The search for songs that sound alike reads a few hundred songs instead of all analyzed ones, twice. With 50,000 of them it took 84 ms instead of 1.2 seconds. A sonic journey does it three times.

### Changed

- The log names a damaged audio file only when a part of the song is lost. An old name tag behind the music no longer counts.
- Background work also gives way while somebody looks through the libraries, not only during playback. On a NAS with six cores, Home took 201 ms instead of 313 while the music analysis gave way. The analysis runs slower during that time.
- The server measures the peak of a song at low priority, away from the threads that answer the apps.
- The upcoming episodes find the shows that the account began from its watched seasons, not from every episode.
- The cards of shows read only the season that holds the next episode, and count the others from what is kept.
- Music by date added, music by plays for people with few plays, and the search for one or two letters read far less of the library.
- Pages with shows read how far the account is beside the other facts of the titles, not before them.

## 0.1.14 - 2026-12-27

### Before you update

- **People outside your home:** nothing changes until you choose it. The domain, the certificate, required HTTPS, the port at the router and the limits are all off. The app shows them under Administration › Network › From outside.
- **Your own domain:** port 443 of the name must lead to the server. With a token from Cloudflare, no port has to be open for the certificate.
- **Log:** a database statement counts as slow from 5 seconds on, not from 1. Fewer warnings do not mean that anything got faster.
- **After a crash of PostgreSQL**, the last second of background work can be missing. The next run makes it again. What people save is safe.
- **Names of songs in other scripts** come in the background after the update. They need metadata service 0.1.29, and so does the check of your domain from outside.
- **Containers:** the search of Jellyfin apps and the port at the router mostly need the network of the host. See [Start a new installation](docs/operations.md#start-a-new-installation).

### Added

- The server speaks HTTPS with your own certificate, at the same port as HTTP. A new certificate counts without a restart. See [HTTPS](docs/admin.md#https).
- The server gets a certificate from Let's Encrypt for your own domain, and renews it. A valid certificate of your own goes first.
- From 14 days before the certificate in use ends, the dashboard says that it was not renewed.
- The server can look after your domain at Cloudflare. It follows your public address and changes only its own records, unless you let it replace others. `home.<domain>` can lead to the server inside your home.
- You can require HTTPS from everybody outside. At home, HTTP always works.
- The server can ask the router to open a port, with PCP, NAT-PMP or UPnP. It does so only when HTTPS is required outside and no administrator has a password that anybody would guess. When the server is gone, the router closes the port within an hour.
- The check from outside can try your domain too: whether it leads to you, and whether the certificate is valid.
- You can limit players outside the home networks: how many of an account play at once, and the quality of video and music. An account can have its own limits. See [Limits outside the home networks](docs/admin.md#limits-outside-the-home-networks).
- A film or episode that stays paused can end after a time that you set, and the app says why. Music never ends this way.
- Jellyfin apps find the server on the home network by themselves, while they may use it. In a container, the server gives the home address that you added.
- A song or album with a title in another script is found by its other names and by its sound: `heavy rotation` finds ヘビーローテーション. `known_as` holds the name to show below the title.

### Changed

- A list of films or books no longer looks up every episode that the account has watched.
- All background work runs at a lower priority than playback. At most two of its programs run while somebody plays, and fewer than usual while the disks or the processor are busy.
- The music analysis reads each song from a share once and decodes it once. In a test on a NAS, decoding took 19 % less processor time, with the same results.
- Background work no longer waits for the disk after everything that it saves. Those waits held up what people save and play.
- Home, the TV page and the lists of shows by watch state read much less.
- Lists of songs, albums and artists by plays open faster: about 20 ms for a page with 374,000 songs, not 540. The albums of a decade take 10 ms, not 170.
- Lists know which titles have Dolby Vision, HDR10+ or Dolby Atmos without reading their files.
- Lists of shows with a filter for resolution, HDR, format or language no longer read the files of every episode. That took 1.4 seconds with 73,000 episodes.
- The count of songs in a common sound format takes about half the time.
- **More in** a genre, the start page of the search, the review of matches and the admin overview read less.
- The database does less work while nobody uses the server.
- **On this day** opens faster, and ranks an album by its plays on this date alone.
- A connection without a complete request ends after 75 seconds. A request whose body stands still for 30 seconds is refused. Slow uploads and long answers go on.
- `/v1/admin/playback` lists only what plays or is paused, and says `paused` for every app.

### Removed

- The addresses `/v1/admin/libraries/{id}/missing` and `/missing/held`. The clean-up does their work since 0.1.13. Apps before 0.1.6 show these pages empty.

### Fixed

- An update that is cut off while it builds an index builds it again at the next start. The half-made index counted as done, and the lists that need it stayed slow.
- A song or video starts at once while a scan, the music analysis or the search for skip marks writes. On a busy server, a start waited up to 10 seconds.
- **Play** on a show with many episodes answers at once. With 812 episodes it took more than 20 seconds, and now 44 ms.
- A video waits at most 0.3 seconds for the online skip marks, not 1.5. A later answer is kept for the next time.
- The Dashboard shows only what plays. A title goes away when its app has said nothing for 30 seconds. Before, it stayed for up to 4 hours. The stream limit and the nightly clean-up follow the same rule.
- An empty database takes back what a person changed in Heya, from the NFO files that Heya wrote. A sort title, a language and a release type are not in these files.
- An NFO file has the description that a person wrote in Heya, not the one of the provider.
- An undo of a match puts back the year that the folder named. Matches accepted before this version keep the new year.
- An answer to a question of the clean-up may take 55 seconds, not 10. A large folder did not finish in that time.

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
- New installations use PostgreSQL 19. An installation on 18 keeps working. See [the move from 18 to 19](docs/install.md#move-from-postgresql-18-to-19).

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

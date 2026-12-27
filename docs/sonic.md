# Sonic analysis

Use sonic analysis to inspect track features, find similar music, and build mixes or seed radio queues.
The worker processes local audio.
It downloads missing or invalid models from Essentia and Hugging Face.
The server compares descriptions with audio using Contrastive Language-Audio Pretraining (CLAP).
Tracks, filenames, fingerprints and search text stay local.

## Contract

Run these commands from the Heya project root.

| Command | Result |
| --- | --- |
| `make cli ARGS='sonic models'` | Fetch and verify the model set without a database |
| `make cli ARGS='sonic analyze backend/testdata/media/audio/sine.flac'` | Analyze one file and print features and runtime measurements |
| `make cli ARGS='sonic queue music'` | Queue missing profiles for the music library named `music` |
| `make cli ARGS='sonic queue music --scheduled true'` | Queue missing profiles and include this library in future scheduled runs |
| `make cli ARGS='cron resume sonic_analysis'` | Enable the hourly task for participating libraries |
| `make cli ARGS='sonic status'` | Report coverage, failed jobs, timings, and the most recent provider |
| `make cli ARGS='sonic queue music --retry'` | Include cancelled and failed profiles |
| `make backend-sonic` | Test real model inference, rescans, restarts, grants, and ranking in a disposable database |

The HTTP process and worker can run separately.
The worker needs access to the same files at the same paths.
Install FFmpeg on the worker.

| Request | Result |
| --- | --- |
| `GET /v1/admin/sonic` | Report per-library coverage and measurements |
| `POST /v1/admin/libraries/{id}/sonic` | Start a run with `{}`. Optional fields are `scheduled` and `retry`. |
| `GET /v1/admin/jobs?queue=sonic` | View individual attempts and error codes |
| `GET /v1/items/{id}/sonic` | Return the current track's waveform, estimated features, and tags |
| `GET /v1/items/{id}/similar` | Return up to 20 similar tracks, albums, or artists of the same kind |
| `GET /v1/music/mixes` | Return the fixed and made-for-you mixes, their availability, and album cover references |
| `GET /v1/music/mixes/{id}` | Return one mix with its songs, in the order in which they play |
| `GET /v1/music/queue` | Return an ordered array of track identifiers |
| `GET /v1/music/stations/queue` | Start a station from granted music libraries |
| `POST /v1/music/mix` | Build a queue from a catalog item, a label, or two tracks for a Sonic journey |
| `GET /v1/music/seeds` | Suggest genre, mood, or style labels for a mix |
| `POST /v1/music/query` | Find songs by sound and filter them by measured features |
| `GET /v1/items/{id}/music-credits` | Return local artists credited on the album or the artist's releases |

Client requests require library access.
The similar items route returns `id`, `title`, `score`, `reason`, and `approximate` for each result.
An exact search covers all indexed stamps in scope. It does not certify that two recordings are identical.
Album and artist results use samples. The server marks them as approximate.

Credits use the album's local parent and MusicBrainz artist identifiers in file tags.
The server reads up to 512 source rows and returns up to 24 artists in accessible libraries.
It omits unresolved guests. A shared display name cannot establish a relationship.
The client shows credits separately from sound matches.
It excludes the selected item.
The score measures cosine similarity between track embeddings or sampled album and artist centroids.
Sonic matches require a cosine score of at least 0.25.

### Mixes and radio

The mixes route returns objects with `id`, `mix`, `kind`, `title`, `description`, `available`, `songs`, `expires_at`, and `covers`.
The four fixed mixes come first, followed by the [mixes made for the account](#mixes-made-for-you).
Availability indicates that the account has eligible input for a mix.
`covers` contains up to four distinct album references in seed rank order.
Each reference has an `id` and `role` set to `cover` for `GET /v1/items/{id}/artwork/{role}`.
The server looks for catalog artwork, embedded cover flags, and common cover files beside the seed tracks.
Use a placeholder when no cover is listed or the artwork request fails.

`GET /v1/music/mixes/{id}` returns `id`, `mix`, `kind`, `title`, `description`, `artist`, `made_at`, `total`, `duration_ms`, `revision`, `items`, `shelves` and `reasons`. `items` has the songs with their albums and artists, as `POST /v1/browse/resolve` gives them, and `shelves.results` has the songs in the order in which they play. The four fixed mixes are drawn when first opened or played. A list stays until the day ends or the account asks for new mixes, and `revision` grows each time it is drawn anew. `GET /v1/music/queue` for a listed mix returns exactly the songs of its page, whatever `limit` says. Songs that the account may no longer see are left out. An unknown ID returns HTTP 404.

`reasons` says for each song, by its ID, why it is in the mix: a `code` and its `values`. The client says it in its own language. A song without an entry was drawn by chance, or before the server kept reasons.

| Code | Values | Meaning |
| --- | --- | --- |
| `song_loved`, `song_liked` | | The account loves the song, or gave it a thumbs up |
| `song_backed` | | Its album or artist has a thumbs up |
| `song_played_often` | | Five plays or more |
| `song_played` | | Played before |
| `song_this_time` | | Often played at this time of the day |
| `song_last_played` | `year` | Not played for half a year or longer, last in that year |
| `song_not_heard_lately` | | Not played for a while, last in this year |
| `song_like` | `song`, `artist` | Sounds like this song that the account plays |
| `song_like_artist` | `artist` | Sounds like the music of this artist |
| `song_by_artist` | `artist` | A song of the artist that the mix is about |
| `song_missed` | `artist` | Never played, by an artist that the account plays |
| `song_just_added` | | New in the library |
| `song_genre`, `song_mood`, `song_style` | `genre`, `mood` or `style` | What the mix is about |
| `song_decade` | `decade` | The first year of the decade, as a number |
| `song_both_play` | `person` | In a [shared mix](#mixes-of-two-accounts): both play it |
| `song_you_play` | | In a shared mix: this account plays it |
| `song_from_person` | `person` | In a shared mix: the other account plays it |

`GET /v1/music/mixes?utc_offset=60` begins with a mix for this time of the day, with the ID `moment`. `utc_offset` is the number of minutes that the listener's clock is ahead of UTC. The mix takes the genre that the account finished on at least four days of the last 90 in the same part of the day: night from 0, morning from 5, afternoon from 12 or evening from 17 o'clock. Without such a habit there is no mix. It stays until that part of the day ends. `POST /v1/music/mixes/refresh` takes `utc_offset` too.

#### Mixes of two accounts

Two accounts can share a mix of what they both play. It shows each of them what the other plays, so there is none until both have agreed.

- `GET /v1/music/blends` lists the shared mixes in `blends`, each with `id`, `with`, `mix_id` and `state`: `asked`, `waiting` for this account's answer, or `agreed`. `people` lists the accounts that can be asked. An account that takes no invitations to parties is not among them.
- `POST /v1/music/blends` with `account_id` asks. If the other account has asked before, it agrees.
- `POST /v1/music/blends/{id}/agree` says yes. Only the account that was asked can do so.
- `DELETE /v1/music/blends/{id}` declines, takes the question back or ends the mix. It is gone for both at once.

All four answer with the same list, and both accounts hear of a change over the websocket.
The mix is in the list of mixes with the kind `blend` and changes daily. Songs that both play come first, then songs of each side in turn, with at most three songs of one artist. Recent plays count more, and songs marked "Do not learn from this" do not count.
The library access and the age limit of the listener decide which songs appear. There is no mix while one side has fewer than five such songs.

Plays of songs and playlists marked with ["Do not learn from this"](profile.md#operations) do not shape these mixes. The mark counts when a mix is next drawn.

| `mix` | Queue content |
| --- | --- |
| `daily` | Tracks from listening history or positive feedback, plus sonic neighbors when a taste profile is available |
| `favorites` | Loved tracks and tracks with a thumbs-up reaction |
| `rediscover` | Tracks whose latest listening progress dates back at least 30 days |
| `discovery` | Sonic neighbors with no listening progress or positive feedback from this account |
| `radio` | Sonic neighbors of a granted track, album, or artist |
| `made` | The songs of one listed mix, named by `mix_id` |

Set `mix=radio&seed_id=<uuid>` to start radio.
For one radio from up to eight seeds, set `seed_ids` to a comma-separated list instead.
The seeds take turns, so a varied playlist gets songs near each of its parts.
Use the media item's universally unique identifier (UUID) for the seed.
Radio excludes an explicit seed track from the queue.
Use `mix=<id>` for a personal mix.
Each queue request accepts a `limit` from 1 to 100 and defaults to 50.

Personal mixes use the account's latest playback progress and profile feedback.
A thumbs-down reaction excludes a track from generated queues.

### Thumbs on albums and artists

A thumbs down on an album or artist keeps their songs out of everything that picks music by itself: mixes, radio, stations, queue continuation, DJs, similar music, smart playlists, shuffle and the Music page suggestions. An artist covers their albums and every song that names them as performer or guest. The mark also covers the copies in other libraries.

Playing by hand works. Albums, playlists, search and the library lists show the songs, and shuffling a turned-down artist or album plays it. Recently added, Latest releases and Recently played keep it too. A radio that starts from a turned-down item plays other music.

A thumbs up counts like a liked song, with a smaller weight for each song.

Queues alternate artists where possible, spread tracks across albums, and use one track per file stamp.
Queue IDs refer to currently playable tracks in granted libraries.
Send the array as `ids` to `POST /v1/browse/resolve` to get display and playback details.

### Mixes made for you

Play one with `GET /v1/music/queue?mix=made&mix_id=<id>`. An ended or unknown `id` returns HTTP 404.

| `kind` | `id` | Lasts | Content |
| --- | --- | --- | --- |
| `sound` | `sound-1` to `sound-3` | week | Groups of similar sound in what the account plays, or in a sample of the library |
| `genre` | `genre-<name>` | day | Up to four genres, the two most played first |
| `artist` | `artist-<uuid>` | week | Two artists, each with songs that sound close or share a genre |
| `mood` | `mood-<name>` | day | Two moods from the sound classifier |
| `decade` | `decade-<year>` | week | Two decades |
| `unplayed` | `unplayed` | day | Unheard songs by played artists |
| `fresh` | `fresh` | week | Additions of the last 30 days, while they are under half the library |
| `surprise` | `surprise` | day | A draw from the whole library, when fewer than three other mixes fit |

A day ends at 00:00 UTC and a week ends on Monday at 00:00 UTC.
A mix has 15 to 50 songs from at least three artists, one song per recording and title, and no artist twice in a row.
Loved, liked and often played songs come up more often. A song played within a day comes up less often.
Genre comes from the song's tags, or else the first three of its album or artist.
Sound and mood mixes need [analyzed tracks](#contract).

`POST /v1/music/mixes/refresh` asks for a new set, the weekly mixes too, and answers at once with the list as it is. The set is drawn after the answer; while it is on its way every mix of `GET /v1/music/mixes` has `drawing: true`. One draw runs at a time per account, and at most one request a minute. The other requests return HTTP 429 with `busy` or `too_soon`.

An ended set is also drawn outside the request: the list answers with the mixes it has, and the new ones replace them. Shortly after midnight UTC the server draws the sets of accounts that listened in the last three days.

The server keeps each account's lists in the database.
A reload or restart shows the same songs. Every read checks grants, files and thumbs down again.
A mix with fewer than ten songs left is hidden. A change to the granted libraries makes new mixes.
The first request of a day builds the set. With 50,000 tracks a debug build took about 2.5 seconds, and later requests 0.2 seconds.

### Library stations

Set `station` on `GET /v1/music/stations/queue` to choose a station.
The response is an ordered array of track identifiers.
The optional `limit` defaults to 50 and accepts 1 to 100.

| `station` | Queue content |
| --- | --- |
| `library` | Random tracks from the granted music libraries |
| `deep_cuts` | Random tracks played at most twice, with never-played tracks first |
| `time_travel` | Tracks from one decade, using the track's year or the album's year when the track has none |
| `random_album` | Randomly selected whole albums in disc and track order |

For Time Travel, set `decade` to a decade start such as `1980` or let the server choose a decade with enough songs.
Random Album skips an album if its tracks cannot all play or fit within the requested limit.
The server returns fewer tracks or an empty array when too little music is eligible.
It draws from random places in the whole catalog and checks current grants and file availability when it builds each queue.

### Build a Mix

Send `{"seed":{"kind":"artist","id":"<uuid>"},"limit":50}` to `POST /v1/music/mix`.
The item kinds are `artist`, `album`, and `track`. Find their identifiers through catalog search.
For `genre`, `mood`, and `style`, send a `value` in place of `id`, for example `{"seed":{"kind":"genre","value":"Jazz"}}`.
The response is an ordered array of up to 100 track identifiers, with a default limit of 50.

Item seeds use sonic neighbors. A seed without analysis borrows the sound of its album, then of its artist, then of songs of the same genres.
The last case also adds random songs of those genres. A seed without genres gets random songs.
The same order applies to `mix=radio`, similar items and the guest DJs. When neighbors leave space in the queue, the server uses tracks that share metadata tags or belong to the seed's artist or album.
Track-seeded mixes exclude the seed recording.
Mood and style seeds draw from every analyzed song in which the analysis found the label, the surest first. Genre seeds draw from the catalog.
File tags and sonic neighbors fill up a queue that is still short.
A style can be written `Electronic / Trance` or `Electronic---Trance`.
An inaccessible seed item or an item of a different kind returns HTTP 404. A valid seed with no playable matches returns an empty array.

A `collection` seed plays a series of albums. `id` comes from `GET /v1/music/collections`, and `limit` goes up to 500.
`from_year` and `to_year` keep the volumes of those years, both ends included.

| `order` | Queue |
| --- | --- |
| `radio` | Random songs of the whole series. The default |
| `trip` | One song of each volume, in order. A smaller `limit` spreads the volumes evenly |
| `series` | Whole volumes one after another |

For a Sonic journey, choose two distinct, playable tracks with completed analysis.
Send `{"seed":{"kind":"journey","from":"<first-track-uuid>","to":"<last-track-uuid>"},"limit":12}` to `POST /v1/music/mix`.
Request 3 to 30 tracks including the endpoints.
The server orders the intermediate tracks by how their sound changes from the first song to the last.
Keep the returned order when resolving the queue.

Use `GET /v1/music/seeds?kind=genre&q=jaz` to suggest label values.
The `kind` is required. `q` matches without regard to case and can be omitted to browse labels.
The response contains strings suitable for `value`. The `limit` defaults to 20 and accepts 1 to 50.
Suggestions come from a fixed random sample of playable tracks in granted libraries, so uncommon labels can be absent.

### Guest DJs

Send `{"dj":"echo"}` to `PUT /v1/queue/dj` to turn a DJ on, or `{"dj":null}` to turn it off.
The DJ belongs to the account's queue, so every signed-in client sees it. It stays on for later queues.
The queue section names it in `dj` and lists the songs it added in `dj_songs`.
After each queue operation the server adds the DJ's next songs behind the current one, in a new revision.
A change of DJ removes its upcoming songs. A song the listener queues again no longer belongs to the DJ.

Echo, Spotlight and Timewarp keep two songs ahead. Flow adds two songs and Encore one, then the listener's next song plays.
Voyage adds three on the way to the listener's next song. After the listener's last song every DJ keeps going.

| `dj` | Picks |
| --- | --- |
| `echo` | The closest sound by another artist |
| `flow` | Similar songs weighted by the listener's reactions and recent plays |
| `voyage` | Even steps in sound toward the next song, or toward a relaxed song when none follows |
| `encore` | More from the same artist, favorites and frequent plays first |
| `spotlight` | The same artist's songs closest in sound |
| `timewarp` | Songs released within two years of the seed, closest in sound first |

Songs in the queue and songs removed from it are left out.
Picks last between one and 20 minutes when the length is known. Dislikes and duplicate recordings are left out.
Echo, Timewarp and Voyage also leave out songs heard within a day, then use Flow for the places they cannot fill.
Encore and Spotlight can return fewer songs or none.

### Queue pages

The active profile queue can hold up to 500 entries, including hidden entries.
A `replace` operation can include `song_page` from the last library or playlist page.
It contains the song view, sort, scope, limit and next offset.
The server keeps this cursor private. The queue response includes `has_more_songs` while another page fits.

Send `continue_queue` with `expected_revision` and `expected_current` to load a page.
The server runs the saved browse query with current grants. It checks the queue revision again before appending.
The operation keeps the current index, skips removed tracks and shuffles only the new page when shuffle is active.
Unshuffle restores the original order of each addition. A full queue stops paging.
Changes to the source playlist can shift later offsets.

When `can_extend_music` is true, send `extend_music` with the same guards.
Album queues and queues with pending browse pages keep their original sequence.
Set `source` to `similar` for the current song or `history` for listening history and positive reactions.
Each request adds up to ten songs. The server excludes dislikes, queued recordings, explicit removals and songs heard within one day.
It checks file stamps, MusicBrainz recording identifiers and matching audio fingerprints when available.
A small library can return fewer songs or none.

The queue response includes `continuation.source`, `continuation.approximate` and `continuation.available`.
The native player requests `continue` near the end with repeat off. Each opt-in allows up to 100 generated songs.
Use `stop` to keep queued tracks and prevent further additions. Clearing upcoming tracks or replacing the queue cancels continuation.
The server keeps up to 500 removed identifiers. At that limit it stops adding pages until the queue changes through replacement.

### Local music queries

Send `{"text":"rainy night drive"}` or `{"text":"epic cinematic battle music"}` to `POST /v1/music/query`.
Use up to 200 bytes of text. The response includes up to 30 ordered `ids`, a `reason` and `approximate`.
Use the IDs to start a mix. The `describe` smart playlist rule uses the same search.
Choose `closest` to put the best matches first.
The server excludes disliked songs and checks current library grants and file availability on each search.

Add filters such as `instrumental jazz under 100 BPM in A minor`.
Tempo uses beats per minute (BPM). A single target allows five BPM on either side.
Use `between 90 and 110 BPM` for a range. A missing measurement cannot satisfy a requested filter.
The server checks named styles against the five leading labels. It applies mood and voice thresholds to cached classifier predictions.
Requests with only tempo, key, mood or voice filters use the measured features directly.

The server loads the text encoder and its tokenizer on the first description. It runs inference on a separate thread.
It compares the normalized text vector with each eligible CLAP audio vector by cosine similarity.
It reads missing vectors in batches of 1,024 and caches up to 100,000 vectors by file and row revision.
The cache holds about 195 MiB of vector data at that limit. The server releases the encoder and cache after two idle minutes.
The search keeps at most 512 matches for queue selection or playlist rules.

A semantic match needs a cosine of at least 0.13 and must fall within 0.02 of the best eligible score.
The limits were set on 200 songs and 18 genre words, and keep about as many songs for a word as the first model did.
The floor is where the same share of song and word pairs lies above it as above 0.18 with that model.
The window is its 0.08, scaled by how far the scores of the two models spread.
Only vectors of the current model are compared. A song with a value of an older model gets a new one when it is about to play.
No measurement shows that they reject unrelated prompts.

When the encoder is unavailable, the server matches words against the analyzed style labels.
Files without CLAP vectors can still match by label during backfill.
Run `make cli ARGS='sonic queue music'` to update an existing library named `music`.
The worker fills the missing vector without recomputing Discogs, tempo, key or fingerprints.

A damaged audio file is analyzed as far as it decodes, when that is at least 30 seconds or about the whole file.
The server writes a warning to its log and does not change the file. A file that gives less fails and is not queued again while its job is kept.

### Songs that are played

A played or loaded-ahead song, and each song sent to `POST /v1/songs/analyze`, gets what it lacks without waiting for the background run.
The queue `sonic_levels` measures the loudness of every waiting song first, then the audible part, tempo, key and the shape. It needs no model.
The queue `sonic_now` then runs EffNet and CLAP. Each queue has one worker, which a setting raises to two, and each can be paused like any queue.
The song that plays now goes first, then the newest request. An account has at most 60 songs waiting for their levels.
Playback never waits for these queues. If a model is missing, it is downloaded once in the background.

### Indexed search

The server scores all eligible files when the account can play up to 512 analyzed files.
For larger libraries, [migration 0011](../migrations/0011_sonic_neighbors.sql) adds a cosine HNSW index when PostgreSQL has the `vector` extension and `halfvec` type.
Only the index uses half precision. The original 1,280 values stay at full precision.

Every candidate must pass the library grant, file availability and dislike checks.
If the index is absent or fewer than 128 candidates qualify, it also searches the [projection bands](../migrations/0001_heya.sql).
It first checks the 8,192 best band matches. If they hold too few eligible files, it ranks every eligible match.
It fills sparse results from the eligible sample and ranks up to two tracks per shortlisted file by full-precision cosine similarity.
Album and artist matches rerank the best 32 candidates using samples of up to 12 embeddings each.
Large-catalog retrieval is approximate.
The HTTP process runs up to eight queue and similarity searches at a time.

## Defaults

Scheduling starts paused.
The default expression is `43 * * * *` in Coordinated Universal Time.
Use `sonic queue NAME --scheduled false` for one run and exclusion from later scheduled analyses.
The worker checks for pending batches every ten seconds.
River holds up to 64 active analyses across libraries.
Each worker processes one at a time.
Use the [queue controls](admin.md#background-work) to pause, resume, or cancel jobs.

The worker stores a profile for each library file. It checks the file stamp and model version before publication.
A changed file loses its previous analysis when the scanner updates its stamp.

### Audio features

The worker decodes up to ten minutes of mono audio at 16 kHz.
It calculates an amplitude envelope, audible boundaries, integrated loudness, true peak, and estimates of tempo and musical key.
These measurements describe the analysis sample.
Do not apply mono loudness values as playback gain for the original mix.
Low-confidence tempo and key results can be null.
Chromaprint uses up to the first two minutes.

The worker also measures the full original mix with the FFmpeg `ebur128` filter, unless the song already has a measurement.
One decode gives the samples and this measurement. If FFmpeg cannot do both, the worker makes each of them separately.
The `mix` object records integrated loudness in loudness units relative to full scale (LUFS) and true peak in decibels.
For untagged tracks with one audio stream, playback targets −18 LUFS and limits gain to the available peak headroom.
See [song and album loudness](playback.md#song-and-album-loudness).
The player applies gain once when normalization is enabled.
The server leaves the original audio file unchanged.

### Playback details

In Music, open **Audio details** while a native track plays.
The source and delivery records include codec, bit depth, sample rate, channel count, layout and bitrate when known.
The player distinguishes original audio from server conversion. An original encoded stream does not establish bit-perfect output.

The native engine mixes stereo samples in 32-bit floating point. It downmixes multichannel sources.
The status shows decoder format, gain, rate changes and the open device stream's format, channel count and sample rate.
The system mixer and hardware can apply further changes.

Album playback prefers tagged album gain. Other playback uses track gain.
`gain_source` distinguishes ReplayGain, R128 and original mix measurements. `peak_limited` reports a gain reduction for peak headroom.
The output clamps samples after processing. Equalization, bass, volume and playback speed can change the signal.
Zero crossfade selects gapless playback. Album playback preserves boundaries within the same album when crossfade is on.

Run `sonic queue NAME` to measure older profiles.
The worker keeps existing embeddings, fingerprints and predictions.
It limits each measurement to 90 seconds of processing time.
If the measurement fails or the source is silent, `mix` is null.
Use `sonic queue NAME --retry` to retry missing results.

CLAP uses ten-second mono windows centered at 20%, 50% and 80% of the track.
The worker decodes each distinct window at 32 kHz and computes 128 mel bands from 50 to 16,000 Hz.
It cuts them into 504 patches of 16 bands by 16 frames. A short track is repeated up to ten seconds.
It normalizes each window vector, averages the vectors and normalizes the result.
The `clap_embedding` column stores the 512 values separately from Discogs. The CLI prints them under the same name.

Discogs EffNet analyzes eight time windows.
It produces a normalized 1,280-value embedding and five leading style predictions.
Nine classifier heads estimate voice, danceability, and moods.
Treat predictions as suggestions.
The client API excludes embeddings, fingerprints, and device timings.

### Hardware and models

The worker compares ONNX Runtime providers against a CPU reference on the first track.
Each provider gets a warmup and five timed batches.
The fastest median wins if each test input reaches 0.995 cosine similarity to the reference.
Discogs uses eight windows for this check. CLAP tests its first window separately.
The worker falls back to CPU if the selected provider fails.
It releases models after 15 minutes without use, so that a playing queue keeps them.
The analysis of songs that are not playing gives way to playback. See [background work](admin.md#background-work).

### Reading files

For songs that nobody waits for, the worker reads each file from a share into memory once. It reads two files at a time.
FFmpeg then works from memory. The file counts toward the memory limit of the analysis.
A file that is larger than a quarter of this limit stays on the share, and FFmpeg reads it from there.

| System | Candidate providers |
| --- | --- |
| Apple silicon | Core ML with automatic, GPU, and Neural Engine compute settings |
| Windows | DirectML adapters |
| Linux x86-64 | WebGPU adapters; CUDA or OpenVINO devices in [those images](install.md) |
| Linux ARM64 | CUDA devices |

Provider availability depends on the runtime, drivers, and device access.
A provider can assign some operations to the CPU.
The small classifier heads use CPU.
On Apple silicon the CLAP2 audio encoder also uses CPU. Core ML needs more than a minute to build it at each start.

The worker keeps the models in `models/sonic/v1` under `HEYA_DATA_DIR`, `.data` in the working directory by default.
When the server and worker use separate storage, run `sonic models` on the server too.
The HTTP process reads verified files from disk. It never downloads models during search.
The CLAP model is [CLAP2 small](https://huggingface.co/laion/clap2-small-audioxl-s1B) from LAION, converted to half precision.
The server downloads the converted files from [HeyaModels](https://github.com/HeyaMedia/HeyaModels), with the other models.
That repository also holds the script that converts them.
Each vector is stored with the name of its model in `clap_version`.
Search by words reads only vectors of the present model, and a song with an older one counts as not analyzed.
The next run then makes its CLAP vector again, and nothing else.
The tokenizer adds special tokens. The encoder reads up to 256 tokens.
The worker checks SHA-256 digests before loading the versioned model set.
The manifest pins the downloaded files.
Review the [Essentia models](https://essentia.upf.edu/models.html) and their license terms before distributing weights.

## Failure modes

A missing source or failed model check prevents publication.
After a decode error, the analyzer retries once with FFmpeg's maximum error rate set to 0.1%.
It accepts the result only if the decoded audio is within 100 milliseconds of the expected sample length.
The stored profile marks that result with `recovered_audio`. The source file stays unchanged.
The worker checks the source stamp before and after processing.
It allows three attempts for transient errors.
Silent audio stops after one attempt.
Resolve the reported problem before retrying.
A library scan excludes media with failed probes from the eligible count.

| Request condition | Response |
| --- | --- |
| Unknown or inaccessible media item | HTTP 404 |
| Similar items seed with no analysis of it, its album, its artist or its genres | Empty list |
| Granted radio seed with no usable analysis | Songs of the same genres, or random songs |
| Personal mix with insufficient history, feedback, or sonic matches | Empty or shorter queue |
| Invalid mix, limit, or seed combination | HTTP 400 |
| All search slots are busy | HTTP 429 |

## Source

- [Pinned model digests](../src/sonic/manifest.json)
- [Audio features](../src/sonic/dsp.rs)
- [Inference and hardware checks](../src/sonic/inference.rs)
- [CLAP audio windows](../src/sonic/semantic.rs)
- [Text inference and ranking](../src/sonic/text.rs)
- [CLAP storage](../migrations/0008_sonic_clap.sql) and [its version](../migrations/0107_clap_version.sql)
- [Queue and recovery](../src/sonic/queue.rs)
- [Authenticated music routes](../src/http/sonic.rs)
- [Made-for-you mixes](../src/http/sonic/made.rs)
- [Album loudness](../src/sonic/album.rs)
- [Search index schema](../migrations/0001_heya.sql)
- [Acceptance tests](../tests/service/sonic.rs)
- [Recommendation tests](../tests/service/sonic_recommendations.rs)

Run the recommendation tests from the Heya project root to check ranking, grants, feedback, and index updates with synthetic data.
The test starts a disposable PostgreSQL container and a server on loopback.

```sh
cargo build --locked -p heya
cargo test --locked -p heya --test service ranked_music_queues_and_grants -- --ignored
```

Add `--scale` to exercise the index with 400,000 additional stamp keys and 3.2 million bucket entries.
The scale test uses a three-gigabyte temporary database volume.

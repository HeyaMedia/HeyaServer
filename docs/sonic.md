# Sonic analysis

Heya can listen to your music. It finds songs that sound alike, tells tempo, key and mood, and understands a description such as "rainy night drive". This page explains how to start the analysis, what it measures and which models it uses. It is for administrators and contributors.

Everything runs on your server. Songs, file names and search text stay there. The server downloads the models once.

[Mixes, radio and DJs](mixes.md) explains what Heya makes from the analysis.

## Contents

- [Analyze a library](#analyze-a-library)
- [What it measures](#audio-features)
- [Songs that are played](#songs-that-are-played)
- [Playback details](#playback-details)
- [Songs that cannot be measured](#songs-that-cannot-be-measured)
- [Hardware](#hardware) and [models](#models)
- [Indexed search](#indexed-search)
- [Defaults](#defaults) and [failure modes](#failure-modes)

## Analyze a library

An administrator starts the analysis under **Administration** → **Music analysis**, or at the command line:

| Command | Result |
| --- | --- |
| `heya sonic queue music` | Analyze what is missing in the library named `music` |
| `heya sonic queue music --scheduled true` | The same, and include the library in the schedule |
| `heya sonic queue music --retry` | Also try again what failed or was cancelled |
| `heya cron resume sonic_analysis` | Turn the hourly schedule on |
| `heya sonic status` | Show coverage, failures, times and the device |
| `heya sonic models` | Download and check the models. This needs no database. |
| `heya sonic analyze FILE` | Analyze one file and print the result |

A worker does the work. It needs FFmpeg, and the same files at the same paths.

| Request | Result |
| --- | --- |
| `GET /v1/admin/sonic` | Report per-library coverage and measurements |
| `POST /v1/admin/libraries/{id}/sonic` | Start a run with `{}`. Optional fields are `scheduled` and `retry`. |
| `GET /v1/admin/jobs?queue=sonic` | View individual attempts and error codes |
| `GET /v1/items/{id}/sonic` | Return the current track's waveform, estimated features, and tags |

## Audio features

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
See [song and album loudness](music-playback.md#song-and-album-loudness).
The player applies gain once when normalization is enabled.
The server leaves the original audio file unchanged.

### Loudness of older songs

Run `heya sonic queue NAME` to measure older profiles.
The worker keeps existing embeddings, fingerprints and predictions.
It limits each measurement to 90 seconds of processing time.
If the measurement fails or the source is silent, `mix` is null.
Use `heya sonic queue NAME --retry` to retry missing results.

### Embeddings and predictions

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

## What was done to each song

The table `file_steps` has one row for a file and a step. It alone says what a song still needs.

| Step | What it finds | It reads |
| --- | --- | --- |
| `loudness` | Loudness, true peak and gating blocks | The whole song |
| `levels` | Audible part, key, tempo and waveform | The whole song |
| `fingerprint` | The Chromaprint fingerprint | The whole song |
| `styles` | Genres and moods (EffNet) | The whole song |
| `clap` | Search by description (CLAP2) | The whole song |
| `edges` | How the song begins and ends | Both ends |
| `beats` | Steady beats at both ends | Both ends |
| `acoustid` | The answer of AcoustID, only for songs without a match | Nothing |

`version` is that of the model or the rule. Another version, or a file with other content, needs the step again.
A step is `done`, found `nothing`, or is `unfit`: too short, silent or damaged. One that `failed` is tried again after an hour, and then twice as long each time, up to a week. `waiting` means that AcoustID has not answered yet.

The analysis does all steps of a song from one reading. The other songs get `edges` and `beats` from a pass that reads only the ends, loved and often played songs first.
It runs as long as a song lacks one. Then it waits for the task `song_edges`, which looks for new songs each hour. It stops while the queue `sonic` is paused or has work, and while the task is off.

After the update that brings the table, the server fills it once from its older tables, in the background. Until then a song that is not in it counts as `unknown`, and only songs that are played are analyzed.

`GET /v1/admin/music-analysis` counts the songs of each step in `steps`. The counts are up to a minute old.
While `unknown` is positive, the first count is incomplete.
The 24 entries of `hours` count distinct songs and the steps they finished in each hour. A song can finish steps in several hours.
The totals `songs_last_day` and `failed_songs` count a song only once, even if several measurements finished or failed.
The first hour starts 24 hours ago. The last hour ends now.
The current `batch` counts distinct files with running analysis jobs. Its pause flag applies to the library queue. `GET /v1/admin/music-analysis/steps/{step}/songs?state=` lists the songs behind a number.

### Add a model or a new version

Add an entry to [the list of steps](../crates/analysis/src/sonic/steps.rs). Write its result and call `steps::note` in one transaction. A step that reads both ends belongs in `ends.rs`, one that reads the whole song in `queue.rs`.

For most steps, raise the version. Each song uses its new result at once.
The vectors of `styles` and `clap` are compared between songs, so two versions must not mix. Give the new vectors a place of their own before you raise the version. The server takes them into use when 98 of 100 songs have them. `version_in_use` shows which one that is.

## Songs that are played

A played or loaded-ahead song, and each song sent to `POST /v1/songs/analyze`, gets what it lacks without waiting for the background run.
The queue `sonic_levels` measures the loudness of every waiting song first, then the audible part, tempo, key and the shape. It needs no model.
The queue `sonic_now` then runs EffNet and CLAP. Each queue has one worker, which a setting raises to two, and each can be paused like any queue.
The song that plays now goes first, then the newest request. An account has at most 60 songs waiting for their levels.
Playback never waits for these queues. If a model is missing, it is downloaded once in the background.

## Playback details

In Music, open **Audio details** while a song plays in the native app. It shows codec, bit depth, sample rate, channels and bitrate of the source and of what the server sent, and what the player changes.

An original file does not prove bit-perfect output. The mixer of the system and the hardware can change the signal further.

## Songs that cannot be measured

A song can be silent, too short, or damaged. The first job that gets nothing from it looks once why, and keeps the answer with the content of the file. No job tries it again until the file changes.

| Result | Meaning |
| --- | --- |
| `silent` | The song is too quiet to measure. It gets no gain. |
| `short` | The song has less than three seconds. |
| `partly` | FFmpeg reports damage, but most of the song or at least 30 seconds of it can be read. |
| `unreadable` | Less than that can be read. No other measurement tries the file. |

`GET /v1/admin/libraries/{id}/unmeasured-songs?offset=&limit=` lists the songs with `partly` and `unreadable`, for replacing them. `reason` has the words of FFmpeg, and `decoded_ms` how much of the first ten minutes can be read. The server changes no file. A fault of the storage is never taken for a fault of a song.

## Hardware

The worker compares ONNX Runtime providers against a CPU reference on the first track.
Each provider gets a warmup and five timed batches.
The fastest median wins if each test input reaches 0.995 cosine similarity to the reference.
Discogs uses eight windows for this check. CLAP tests its first window separately.
The worker falls back to CPU if the selected provider fails.
It releases models after 15 minutes without use, so that a playing queue keeps them.
The analysis of songs that are not playing gives way to playback. See [background work](admin.md#background-work).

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

## Models

The worker keeps the models in `models/sonic/v1` under `HEYA_DATA_DIR`, `.data` in the working directory by default.
When the server and worker use separate storage, run `heya sonic models` on the server too.
The HTTP process reads verified files from disk. It never downloads models during search.
The CLAP model is [CLAP2 small](https://huggingface.co/laion/clap2-small-audioxl-s1B) from LAION, converted to half precision.
The server downloads the converted files from [HeyaModels](https://github.com/HeyaMedia/HeyaModels), with the other models.
That repository also holds the script that converts them.
The step `clap` names the model that made the vector of a song.
The limits for a search by words were set with 200 songs and 18 genre words, so they are estimates.
The tempo that people see is that of steady beats, then that of the tags, and last the estimate of the analysis. The filters and lists by tempo leave the estimate out.
The beats come from the small model of [Beat This!](https://github.com/CPJKU/beat_this).
The tokenizer adds special tokens. The encoder reads up to 256 tokens.
The worker checks SHA-256 digests before loading the versioned model set.
The manifest pins the downloaded files.
Review the [Essentia models](https://essentia.upf.edu/models.html) and their license terms before distributing weights.

### Reading files

For songs that nobody waits for, the worker reads each file from a share into memory once. It reads two files at a time.
FFmpeg then works from memory. The file counts toward the memory limit of the analysis.
A file that is larger than a quarter of this limit stays on the share, and FFmpeg reads it from there.

## Indexed search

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

A description such as "calm jazz under 100 BPM" is searched in two steps. The analysis alone says which songs fit the style, mood, tempo and key. Only those are looked up in the library.
The name of a mood alone, such as `angry`, is asked in another way. The eleven moods of heya.media each have three descriptions of their music. Their mean, less what is near to speech, finds the nearest 2,000 songs. The mood scores of the analysis then have a say, speech, tracks under a minute and, outside December, songs with a Christmas genre are left out, and chance moves the order a little. The answer has up to 100 songs. See `src/http/sonic/moods.rs`.

Up to 5,000 songs that fit are all compared with the text. Of more, a second HNSW index finds the nearest 800. It needs pgvector 0.8 or newer.
The server builds this index in the background after a start. Until it is there, every song that fits is compared.

## Defaults

Scheduling starts paused.
The default expression is `43 * * * *` in Coordinated Universal Time.
Use `heya sonic queue NAME --scheduled false` for one run and exclusion from later scheduled analyses.
The worker checks for pending batches every ten seconds.
River holds up to 64 active analyses across libraries.
Each worker processes one at a time.
Use the [queue controls](admin.md#background-work) to pause, resume, or cancel jobs.

The worker stores a profile for each library file. It checks the file stamp and model version before publication.
A changed file loses its previous analysis when the scanner updates its stamp.

## Failure modes

A missing source or failed model check prevents publication.
The worker checks the source stamp before and after processing.
It allows three attempts for transient errors.
Silent audio stops after one attempt.
Resolve the reported problem before retrying.
A library scan excludes media with failed probes from the eligible count.

A damaged audio file is analyzed as far as it decodes, when that is at least 30 seconds or about the whole file.
The server writes a warning to its log and does not change the file. A file that gives less fails and is not queued again while its job is kept.

## Source

- [Pinned model digests](../crates/analysis/src/sonic/manifest.json)
- [Audio features](../crates/analysis/src/sonic/dsp.rs)
- [Inference and hardware checks](../crates/analysis/src/sonic/inference.rs)
- [CLAP audio windows](../crates/analysis/src/sonic/semantic.rs)
- [Text inference and ranking](../crates/analysis/src/sonic/text.rs)
- [CLAP storage](../migrations/0008_sonic_clap.sql) and [its version](../migrations/0107_clap_version.sql)
- [The list of steps](../crates/analysis/src/sonic/steps.rs)
- [Queue and recovery](../crates/analysis/src/sonic/queue.rs)
- [Acceptance tests](../tests/service/sonic.rs)
- [Recommendation tests](../tests/service/sonic_recommendations.rs)

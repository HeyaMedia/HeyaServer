# Song playback

This page explains what Heya measures about a song, so that all songs sound equally loud and one can fade into the next, and how it makes smaller copies. It is for developers of clients.

[Play music and audiobooks](client.md#play-music-and-audiobooks) explains how to start a song.

## Contents

- [Song and album loudness](#song-and-album-loudness)
- [How a song begins and ends](#how-a-song-begins-and-ends)
- [Music streaming quality](#music-streaming-quality), also for [songs that a browser cannot read](#songs-that-a-browser-cannot-read)

## Song and album loudness

The `audio_preparation` queue measures every music file in one FFmpeg `ebur128` pass.
The same pass writes the fingerprint input, so whichever of the two jobs runs first decodes the file once.
Each song keeps its integrated loudness, true peak and a histogram of its 400 ms gating blocks.

Album loudness is EBU R128 over the histograms of all songs of the album together.
Gating ignores order, so this equals one pass over the album in playing order.
The album true peak is the highest song peak.
The server stores a key over the album's files and computes the value again when they change.
It updates an album when a song is measured, and checks all albums every ten minutes without reading media.
A song that failed to measure does not hold back the rest of its album.

The `loudness` object of `POST /v1/play/audio` carries `track` and `album` levels.
Each has `replay_gain_db`, `r128_gain_db`, `peak` and `source`, which is `tag` or `measured`.
A measured level is written as a ReplayGain value against -18 LUFS.
The server keeps a tag unless it differs from the measurement by more than 10 dB.
`measured` and `measured_album` give the raw loudness in LUFS and true peak in dBTP.
Album playback takes the album level. `gain_source` is `replay_gain`, `r128` or `original_mix` for a measurement.

If a song has no tag and no measurement, playback can start one and wait for it for a moment. A slower measurement ends in the background and changes nothing for the song that plays.

## How a song begins and ends

`edges` describes the first and the last minute of a song, so that a player can let the next one begin while it fades.
The answers of `POST /v1/play/audio`, `POST /v1/play/audio/prepare` and `POST /v1/songs/analyze` have it. It is left out until it is measured, and for files with several audio streams.

All times are milliseconds from the first sample.

| Field | Value |
| --- | --- |
| `length_ms` | Length of the decoded sound |
| `sound_start_ms`, `sound_end_ms` | First and last sound above -60 dBFS. Null for silence |
| `fade_in_end_ms`, `fade_out_start_ms` | The recording's own fade. Null without one |
| `opening` | Loudness of each tenth of a second, at most 600 numbers from 0 to 255. Half of a number, less 70, is the level in LUFS |
| `ending` | The same for the last minute |
| `ending_start_ms` | Where `ending` begins |

The analysis measures new songs. A pass in the background reads only the two ends of songs from before, except for MP3 files, which it reads whole.
It waits while music analysis has work. It measures as many songs at once as the analysis, or two while something plays.

## The beats of a song

`beats` stands beside `edges`. It lets a player lay the next song over this one on the beat, as a DJ does.
`start` and `end` describe the first and the last 75 seconds. A side without a steady beat is left out, and so is `beats` when neither has one.
Songs under 90 seconds have no beats.

| Field | Value |
| --- | --- |
| `beat_ms` | Time between two beats |
| `bar_ms` | Where the first whole bar of this side begins. The others follow every four beats |
| `low` | Loudness of the bass in each bar, at most 64 numbers from 0 to 255. Half of a number, less 70, is the level in dB |
| `all` | The same for all of the sound |
| `loud_ms` | First moment of the start that is loud enough for a mix, or last moment of the end |

The pass measures the beats too, from the same reading: loved and often played songs first, then all others.
A song that a client prepares is measured at once, for the next answer.
The server downloads the [model](sonic.md#models) that finds beats before its first use. Without it, only `edges` is measured.

## Music streaming quality

A client can ask `POST /v1/play/audio` for a smaller copy of a song: a native
profile with `hls` false, no fragmented MP4, and `max_kbps` of 320, 256, 192 or
128. Without it, the server sends the original file.

The server sends the original file when:

- The song is already lossy at or below that bitrate.
- The profile asks for bit-perfect or exclusive output.
- The item is an audiobook chapter.
- The player needs a stream converted for another reason.
- The copy is not ready within two seconds.

The copy is the whole song as AAC-LC in M4A, with the `moov` box first and no
edit list. Mono stays mono; more than two channels become stereo. Rates above
48 kHz become 44.1 or 48 kHz. The reply's `gapless` values are the samples to
drop from the start and the end of the decoded file. `url` is
`/v1/playback/{id}/audio.m4a`, which takes the same ticket checks as the
original file and serves byte ranges.

### Songs that a browser cannot read

A player gets such a copy instead of a refusal when its profile:

- has `hls` false and no fragmented MP4,
- names its `containers` and `audio_codecs`, with `mp4` and `aac` among them,
- does not ask for bit-perfect or exclusive output.

A file that the player reads itself comes first, unless the listener picked another. The copy has 320 kbps, or the next step within `max_kbps` and the account's music limit.
Chapters get one too: the whole file is converted, and `file_position_ms` holds.
`POST /v1/play/audio/prepare` follows the same rules.

The reply waits until the copy is complete, so seeking works at once. These refusals can follow:

| Code | Status | What the client does |
| --- | --- | --- |
| `busy` | 429 | Ask again. After 60 seconds the server stops waiting, but goes on converting. |
| `too_long_to_convert` | 422 | Give up. The decoded sound would exceed 2 GiB: about 100 minutes in stereo at 48 kHz. |
| `copy_failed` | 422 | Give up. The file could not be converted. |

### How copies are kept

Each play also starts the copy of the song that follows. At most two copies are
encoded at once, and each takes one of the conversion places. Copies are kept in
`HEYA_DATA_DIR/music-quality`, up to 4 GiB. The least recently used are removed
first, except copies that a session is reading.

## Source

- [Album loudness](../crates/analysis/src/sonic/album.rs)
- [Smaller copies](../src/http/playback/encoded.rs)

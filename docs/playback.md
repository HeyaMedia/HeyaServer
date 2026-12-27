# Playback and automatic hardware selection

Use the playback API to start a player with a compatible source.
The server uses the source streams and the player's capabilities to select a playback method.

## Contract

Use an [account session](client.md) for all requests except ticketed URLs.
For catalog video, use the [video playback intent](client.md#video-playback-intent) to select a version, part and tracks.
For direct requests against a specific file, use the following routes.

| Request | Result |
| --- | --- |
| `POST /v1/files/{id}/plan` | Predict the playback method and explain each constraint |
| `POST /v1/files/{id}/playback` | Return HTTP 201 with `id`, final `plan`, `url`, optional `subtitle_url`, and `expires_in_seconds` |
| `GET /v1/files/{id}/preview?at_ms=6000` | Return one JPEG frame up to 480 pixels wide |
| `GET /v1/playback/{id}` | Return HTTP 204 while this login can play the source |
| `DELETE /v1/playback/{id}` | Close a session that the current login started |

Send the same profile to both POST routes.
This request uses the native player preset and a 1080p bandwidth target.

```json
{
  "preset": "native",
  "max_width": 1920,
  "max_height": 1080,
  "max_kbps": 6000,
  "hdr": false,
  "adaptive": true
}
```

Use `preset: "native"` for libmpv. It enables common containers and codecs, 10-bit video, and up to eight audio channels.
Use `preset: "portable"` for MP4 or MP3, H.264, stereo AAC or MP3, and HLS fallback.
Supply `containers`, `video_codecs`, `audio_codecs`, `max_channels`, `ten_bit`, or `hls` to override a preset.
The three arrays replace the preset lists.

Set `video_limits` to state the highest level and bit depth that each video codec decodes.
The server applies an entry to direct play and copies. The entry replaces `ten_bit` for that codec.
Levels use FFprobe numbers: 153 is HEVC 5.1, 13 is AV1 5.1, and 51 is VP9 5.1.

Set `keyframe_start` to accept a restarted MP4 stream that starts before the requested position.
The stream then starts at the previous keyframe, so the server can copy the video.
`plan.stream_start_ms` reports that keyframe. Seek forward inside the stream by the difference.

```json
{"video_limits": [{"codec": "hevc", "max_level": 153, "bit_depth": 10}]}
```

Set `hdr` only when the player and current display can present HDR10 and hybrid log-gamma (HLG).
For a native renderer that can map HDR to standard dynamic range (SDR), keep `hdr` false and set `client_tone_mapping` true.
The server can send an original PQ or HLG file and set `plan.client_tone_mapping` true.
It prefers a direct SDR version if available unless the user selected or resumed another version.
Leave this capability off for renderers without verified tone mapping.
Set `dolby_vision` with `hdr` only if the player and display also accept the source's Dolby Vision format.
Transcoded HDR10 and HLG use tone mapping to SDR in BT.709. Copied HEVC, AV1 and VP9 keep their range.
The same conversion applies to Dolby Vision profiles 7 and 8 with a usable PQ or HLG base layer.
Profiles 7 and 8.1 with an HDR10 base layer also play directly in the `native` preset, without `dolby_vision`.
libmpv ignores the Dolby Vision data and draws the HDR10 picture. The plan reports an `hdr10` output.
Read `plan.source_dynamic_range` for the source and `plan.output.dynamic_range` for the delivered stream.
Video range values are `sdr`, `hdr10`, `hlg`, `dolby_vision`, and `unknown`. Audio-only plans use `null`.
A direct HDR stream keeps its source range when `plan.client_tone_mapping` is true. The native player maps those frames for the display.
The server rejects conversion when HDR metadata has no recognized transfer function.
The native client checks OpenGL availability and libmpv tone mapping options before it requests this path.
If OpenGL symbols are missing, the client uses the software renderer and requests server conversion for HDR.

Set `audio_stream` and `subtitle_stream` to absolute FFprobe stream indices to select tracks.
The server selects default audio when `audio_stream` is absent.
Set `forced_subtitles` to select a flagged subtitle when `subtitle_stream` is absent.
The server prefers a forced track that matches the selected audio language.
Without an explicit track, the server follows the `audioLanguage` and `subtitles` preferences of the account.
A series or a library can have its own languages. The series comes first, then the library, then the account.
See [library and series rules](#library-and-series-rules).
With `subtitlesForeignOnly`, audio in the subtitle language shows only forced subtitles.
`subtitleFormat` decides between several subtitles in the same language. It is
`any`, or up to three kinds (`styled`, `text`, `image`) separated by commas, best
first, such as `styled,text`. Kinds that are not listed come last.
The server picks a commentary audio track only for a `commentary` rule, or when the file has no other audio.
It picks commentary subtitles only with commentary audio. A track is a commentary when its title says so.

A subtitle counts as forced when it has the forced flag, or its title says that it holds only signs, songs,
karaoke or foreign parts, such as `Signs & Songs`. A title that names the whole track wins over both, such as
`Full Subtitles + Signs & Songs`, `Dialogue & Signs` or `SDH`. So a language preference picks the full dialogue,
and `subtitlesForeignOnly` picks the signs track for audio in that language.
An explicit `subtitle_stream` or track choice always applies.
Resolve returned URLs against the server origin.
Keep tickets out of logs, diagnostics, and persistent state.

| Action | Player behavior |
| --- | --- |
| `direct` | Open the original file and select the requested streams in the player |
| `remux` | Open the HTTP Live Streaming (HLS) playlist with copied streams |
| `convert_audio` | Open HLS with converted AAC audio and any copied video |
| `transcode` | Open HLS with H.264 video and compatible audio |

### Library, series and film rules

A rule replaces the account preferences for one library, series or film. Read the rules with `GET /v1/languages/rules`.
Send all fields to `PUT /v1/languages/rules/{id}` with a library, series or film ID. A null or absent field removes that value.

When you switch tracks with `POST /v1/play/{id}/tracks`, the server saves the change as the rule for the film or series.
It does not save a switch to a commentary track.

```json
{"audio":"jpn","subtitles":"eng","subtitles_foreign_only":true,"commentary":null}
```

| Subtitle mode | `subtitles` | `subtitles_foreign_only` |
| --- | --- | --- |
| Off | `off` | null |
| Forced only | `forced` | null |
| Always, in one language | Language code | `false` |
| Only when the audio is in another language | Language code | `true` |

A null `subtitles_foreign_only` follows the library, then the account.

### Copied video

The server copies video when the player decodes it and no other rule requires conversion.
The `native` preset receives copies in fragmented MP4. Other players receive H.264 in MPEG transport stream segments.
HEVC, AV1 and VP9 copies always use fragmented MP4.

| Source and player | Video result |
| --- | --- |
| H.264, 8-bit 4:2:0, SDR | Copy |
| HEVC, AV1 or VP9, 4:2:0, 8-bit or 10-bit, `native` preset | Copy |
| The same source, `portable` preset with a matching `video_limits` entry | Copy |
| Codec, level, bit depth or resolution outside the profile | Convert |
| HDR10 or HLG with `hdr` false | Convert with tone mapping |
| Quality preset, rate limit, bitmap subtitle burn or deinterlacing | Convert |
| Restarted MP4 stream at a nonzero offset, with `keyframe_start` | Copy from the previous keyframe |
| The same stream without `keyframe_start`, or without a keyframe in 12 seconds | Convert |
| Dolby Vision profile 7 or 8.1, `portable` preset with `hdr` | Copy the HDR10 base layer |
| Dolby Vision profile 7 or 8.1, `native` preset with `hdr` or `client_tone_mapping` | Play the original file |
| Other Dolby Vision, without `dolby_vision` | Convert. Profile 5 needs [a second FFmpeg](#dolby-vision-profile-5) |

A copy in fragmented MP4 also requires an MP4, Matroska, WebM or MPEG transport stream source.
H.264 transport stream segments from these sources come from the same MP4 cut, so no frame repeats.
Copied HEVC has the `hvc1` tag. A `portable` player receives a remux for MP4 sources with another HEVC tag.

The server removes Dolby Vision data with the FFmpeg `dovi_rpu` and `filter_units` filters.
The plan reports `dolby_vision_removed` and an `hdr10` output. Without these filters, the server converts the video.
The `native` preset uses the same filters when it receives a copy of profile 7 or 8.1.

For fragmented MP4 HLS, `plan.output.container` is `mp4`. The master playlist declares `CODECS`, `VIDEO-RANGE` and `RESOLUTION`.
Its media playlist refers to `init.mp4` and numbered `.m4s` segments. Each copied segment starts at a source keyframe.
One copied segment can use up to 128 MiB. The server converts a file whose segments can exceed this size.
The plan then reports `segment_size`.

The desktop client checks the playback session every 10 seconds, including while paused.
HTTP 401 means the login ended.
HTTP 404 means the playback session is unavailable to this login.
Either response closes the player even if it already buffered the entire file.
A network interruption alone does not close the player.

A restart of the server does not end a session. The next server reads its plan from the database and goes on with the same ID, tickets and segments.
An application keeps its session and asks again while the server is away.

### Preparing the next video

The current ticket stays active during preparation. Preparation issues no ticket and writes no progress.
Only prepare an automatic transition that the server offered. Keep the confirmation prompt for consecutive episodes.

| Request | Result |
| --- | --- |
| `POST /v1/play/{id}/prepare` | Warm the next file or first HLS segment. Return HTTP 204 when ready |
| `DELETE /v1/play/{id}/prepare?preparation=7` | Cancel a matching request or release its result |
| `POST /v1/play/{id}/next` | Recheck the transition and replace the old ticket once |

Send a new unsigned 32-bit `preparation` number and the current `part_position_ms` in the preparation request.
For manual quality, send `preferred_height` in pixels to warm the corresponding rendition.
Use the final 45 seconds of the current file or the closing credits.
The server allows two concurrent preparations and four total entries per process. Each playback can hold one entry.
Work stops after 12 seconds. Entries expire 35 seconds after the request starts.
Direct and fragmented sources warm up to 512 KiB of file data. HLS can retain one segment up to 32 MiB.

On a prepared switch, include `automatic: true`, the preparation number and the updated file position in `/next`.
The server checks the current login, grants, file stamps, part order, episode sequence, tracks and autoplay settings again.
A prepared multipart switch requires the last second of the current part.
The client saves that part's progress before advancing. Only the last part can finish the title.
The server carries matching embedded tracks across discs and honors an explicit subtitle choice of Off.
Changed sources or plans cannot reuse the prepared segment.
Preparation does not retain a copied segment larger than 32 MiB.
Expired or missing entries use the normal transition, including requests that reach another process.
The original `/next` request still works without preparation.

Cancel preparation on pause, seek, failure, manual changes or close.
After a concurrent position or track update, HTTP 409 with `playback_changed` means the old transition cannot commit.

### Browser playback

For browsers that can play fragmented MP4 but have no HLS player, send the following profile to
[`POST /v1/play`](client.md#video-playback-intent). List the formats the browser actually supports.

```json
{
  "preset": "portable",
  "hls": false,
  "fragmented_mp4": true,
  "containers": ["mp4", "webm"],
  "video_codecs": ["h264", "vp9"],
  "audio_codecs": ["aac", "mp3", "opus"],
  "subtitle_codecs": [],
  "max_channels": 2
}
```

The web client probes HEVC, AV1 and VP9 levels with `canPlayType` and sends the confirmed `video_limits`.
It claims at most level 5.1. It sets `hdr` only for a high dynamic range display with a 10-bit decoder.
Without an entry, the server does not copy that codec into the fragmented MP4 stream.

For a compatible file, the player receives the original range-capable URL.
When the host exposes `canPlayType`, the browser sends supported combinations in `direct_formats`.
Each entry uses the form `mp4/h264/aac`. For silent video, leave the last field empty.
For conversion, `plan.output.container` is `fmp4`. The response has one ticketed
`/v1/playback/{id}/stream.mp4` URL and no adaptive renditions. `GET` streams MP4 fragments with
HTTP 200 and `Accept-Ranges: none`. `HEAD` checks the ticket without starting a converter.
The stream uses bounded memory and creates no temporary movie file.

The browser starts its clock at zero for each new stream. For a seek or renewal, send the offset in
milliseconds relative to the current file. `plan.stream_start_ms` reports the start of the stream.
Add it to the player's clock for displayed time and progress reports.
A client with `keyframe_start` can receive a copy that starts at the previous keyframe. It then seeks forward inside the stream.
If the browser refuses that seek, playback starts a few seconds early with correct times.
Without `keyframe_start`, the server encodes from the exact offset.
For WebVTT the server trims cues before the stream start and retains the visible portion of a cue crossing it.
Bitmap subtitles can be burned into video. The server stops the stream when the ticket expires,
the session ends, access changes or the client disconnects.

For direct play, select `plan.audio` and `plan.subtitle` in the player by FFmpeg stream index.
For HLS, read `subtitle_url` separately when present.
HLS burns selected PGS, DVD, and DVB bitmap subtitles into the video when `plan.burn_subtitle` is true.
An HLS ticket permits access to that playback session only.
FFmpeg opens the source again for each segment. For a source on a network share, the server keeps the blocks it
read recently in memory: up to 192 MiB from the start and end of files, where the indexes are, and 64 MiB of other data.
Use the final plan from the playback response.
If the file lacks suitable keyframes, the server can change a copy plan to `transcode` during startup.
The server checks the saved index for that file version, stream and duration first.
A cache miss starts an immediate keyframe scan with a 15-second budget.
The preview endpoint reads the saved frame for the requested interval or renders a frame on demand.

Music playback prefers the track or album gain supplied by tags. Bit-perfect playback bypasses normalization.
For a single-stream track, Heya fills each missing level from its own measurement. See [loudness](#song-and-album-loudness).
If a song has no tag and no measurement, playback can start one and wait up to five seconds.
A slower measurement can finish in the background without changing gain during playback.
See [background preparation](library.md#prepare-playback-and-artwork) for the corresponding queues and CLI commands.
Save progress through the [client API](client.md).

### Song and album loudness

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

### How a song begins and ends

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

The analysis measures new songs. The task `song_edges` reads only the two minutes of songs from before, except for MP3 files, which it reads whole.
It waits while music analysis has work. It measures two songs at once, or one while something plays.

### Text subtitles

The default `subtitle_delivery` value is `webvtt`.
For a host without a text track API, request `subtitle_delivery: "cues"` in the profile.
Open the returned `subtitle_url` when present. Its ticket uses the same grant and file checks as video playback.
After a replacement, discard the previous cues and request the new URL.

`GET /v1/playback/{id}/subtitles.json` returns an array of `{start_ms, end_ms, text}` objects in start order.
The times refer to the current file, including after a seek.
For restarted MP4 streams, add `plan.stream_start_ms` to the player's elapsed milliseconds.
Show all cues where `start_ms <= file_time_ms < end_ms`.

Render the text as plain text with line breaks.
The server removes styling, voice annotations and position settings.
The selected track retains its `forced` flag. Bitmap overlays remain part of the converted video.

#### Styled subtitles

For an ASS or SSA track, the response also contains `styled_subtitle_url` and `subtitle_fonts_url`.
A player that includes libass can draw these instead of the plain text.
Both URLs use the playback ticket and the same checks as `subtitle_url`.

`GET /v1/playback/{id}/subtitles.ass` returns the track with its styles. Its times refer to the file.
`GET /v1/playback/{id}/fonts.json` returns `{name, url}` for each font attached to the file.
The server sends at most 64 fonts, 32 MiB each and 128 MiB in total.

The server keeps extracted tracks and fonts in `styled-subtitles` under `HEYA_DATA_DIR`, up to 1 GiB.
The first request for an embedded track reads the whole file, so it can take some time.
Downloaded subtitles have no styled form.

### Video quality

Set `profile.quality` on `POST /v1/play`. For the file planning and playback routes, set `quality` in the profile body.
Read `playback.plan.quality` for the effective selection and `playback.plan.quality_options` for the available choices.
Each option contains `id`, `label`, `max_kbps`, and an estimated `output`. Use the final `playback.plan.output` after a switch.
The server derives the choices from the source dimensions, range, selected tracks, and playback profile.

| Quality | Max dimensions | Bandwidth target (kbps) |
| --- | --- | --- |
| `auto` (default) | Profile limits | Profile limit |
| `original` | Source dimensions | Source rate |
| `2160p` | 3840 × 2160 | 20,000 |
| `1440p` | 2560 × 1440 | 14,000 |
| `1080p` | 1920 × 1080 | 8,000 |
| `720p` | 1280 × 720 | 4,000 |
| `480p` | 854 × 480 | 2,500 |
| `360p` | 640 × 360 | 1,400 |
| `240p` | 426 × 240 | 700 |

Automatic uses the existing profile limits and the least expensive compatible delivery path.
Original bypasses the quality limits when the source qualifies for direct playback with the supplied capabilities.
An incompatible original request returns HTTP 422 with `quality_unavailable`.
A manual preset uses its own dimensions and bandwidth, and encodes a single H.264 rendition.
The encoder preserves aspect ratio and fits the preset without upscaling. The dimensions swap for portrait video.
Tone mapping uses at most 1920 by 1080, with the dimensions swapped for portrait presets.
Manual choices require known dimensions and a compatible conversion path.

To stage a quality change, send `POST /v1/play/{id}/quality` with `{ "quality": "720p", "part_position_ms": 45000 }`.
The position is relative to the current file. The response is HTTP 201 with the same body as `POST /v1/play`.
The server keeps the current file, audio track, and subtitle choice, including Off.
The current ticket remains valid while the player opens the candidate.
Close the old ticket with `DELETE /v1/playback/{id}` after accepting the candidate. Close the candidate if opening fails.

For direct and HLS delivery, seek to the returned `part_position_ms`. For fragmented MP4, add `plan.stream_start_ms` to the new stream clock.
Read the `selected` flags in `audio_tracks` and `subtitle_tracks` after the switch.
Direct playback selects the returned streams by source index. Converted playback carries the selected audio and supplies separate text subtitles or a burned bitmap.
Track changes and renewals retain the quality choice. If that choice becomes incompatible, the plan can fall back to `auto` and report `quality_fallback`.
Advancing to another file also preserves the requested quality when compatible.

### Music streaming quality

The desktop app can ask `/v1/play/audio` for a smaller copy of a song: a native
profile with `hls` false, no fragmented MP4, and `max_kbps` of 320, 256, 192 or
128. The client setting is per device. The default is the original file.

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
original file and serves byte ranges. This route is not in the OpenAPI document.

#### Songs that a browser cannot read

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

#### How copies are kept

Each play also starts the copy of the song that follows. At most two copies are
encoded at once, and each takes one of the conversion places. Copies are kept in
`HEYA_DATA_DIR/music-quality`, up to 4 GiB. The least recently used are removed
first, except copies that a session is reading.

### Quality limits

`max_width` and `max_height` describe the display dimensions in pixels for automatic quality.
Video conversion preserves display aspect ratio and fits the requested dimensions.
Automatic conversion uses at most 3840 pixels wide and 2160 pixels high.
Automatic tone mapping uses at most 1920 by 1080. Direct files keep their original resolution.
`max_kbps` is a bandwidth target in kilobits per second.
The server uses the probed average rate for direct play and copies.
The server sets an encoder rate below the requested limit to allow for HLS transport overhead.
Short peaks and copied source rates can vary.

Set `adaptive` to request up to three video renditions when the plan needs to transcode.
The ticketed URL is an HLS master playlist when `plan.renditions` contains multiple entries.
Pass the master URL to the HLS player for quality selection.
All renditions use the same timeline and generate segments on demand.
For tone-mapped video at 720p or higher, a one-second initial segment reduces startup time.
The server retains one media playlist for copy plans and conversions with one viable rendition.
Rendition rates and `plan.output` describe encoded media. For adaptive HLS, `plan.output` describes the highest rendition.

The native player measures bytes per elapsed second or uses the demuxer's timed input rate.
The statistics overlay shows this transfer rate separately from the video bitrate and rendition target.
Transfer speed includes server delays. It cannot establish the maximum network speed.
The player lowers quality for persistent stalls or a draining buffer with insufficient input.
An increase requires eight buffered seconds, three samples with headroom and 20 seconds since the last change.

After an interruption the client requests renewal at the last file position.
It limits automatic recovery to two attempts until playback advances 30 seconds or the file changes.
For a repeated direct playback failure, `decoder_failed: true` on `/renew` requests compatible server conversion for that file.
The server also accepts it for any plan that copies video.
An early end preserves the position and does not advance to the next part.

### Who is on screen

`GET /v1/items/{id}/on-screen` says when the cast of a film or an episode is in the picture. `file_id` names the file that plays.

- `state` is `ready`, `working` while the server still looks, or `none`. With `none`, show the cast as usual. With `working`, `people` holds what was found so far.
- `people` is in the order of the cast. Each has `person_id`, `name`, `character`, `photo`, `seen` and `scenes`.
- `seen` lists `[from, to, x]`: two times in milliseconds, and the middle of the face from 0 at the left edge to 1000. The times can be off by some seconds, because the server looks at key frames only.
- `scenes` lists `[from, to]` and joins times when the person is gone for up to 30 seconds.

The server looks at a file about 20 seconds after somebody first starts it, at low priority, and begins with the part being watched. It never looks ahead. The result stays until the file changes and is the same for everybody.
Faces are compared only with the photos of the title's own cast, on the server itself. Somebody who is not sure enough is left out, and so are people seen from behind.
For a show, the server keeps up to 20 sure faces of each person, so that other episodes know them in other light. Only a match with the cast photo can add one. They never leave the server, and they are deleted with the show or the person.
Animated titles and libraries of the kind `anime` are left out. The library setting `on_screen` turns it off. `state` is then `none` for every title, and what was found comes back with the setting.
If the file cannot be read or no photo of the cast shows a face, the server tries again at a start three days later.

### Skip markers

Read `markers` from the playback response or each video source on the item.
Each marker contains `kind`, `start_ms`, `end_ms`, and `origin`.
The kinds are `intro`, `recap`, `credits` and `preview`.
The account preference `skipIntros` covers intros and recaps. `skipPreviews` covers previews.
The player performs the skip. Credits have no skip preference.
Offer a skip action only while the position falls inside that interval.
Seek to `end_ms` so viewers can still watch later scenes.

The server recognizes explicit intro, recap, credit and preview chapters during playback planning and item reads.
A preview chapter counts only in the second half of the file.
Credits that only a preview follows are closing credits. Stored credits end where a preview chapter starts.
Previews come from chapters only. Episode detection finds intros and credits.
The online services supply intros, credits, recaps and previews.
An online preview also counts only in the second half of the file.
Use `make cli ARGS='library markers tv'` to compare episode audio in the library named `tv`.
The `markers` queue processes one library at a time per worker.
It compares the beginning and end of episodes with up to two nearby episodes in the same season.
It skips clips shorter than 90 seconds and files containing several episodes.
Detected matches supplement named chapters.
The marker origin is `chapter`, `chromaprint`, `online` or `blackframe`.

For a movie library the same job reads credits from the picture.
It looks for the longest nearly black stretch of one minute or more in the last quarter of the file, at most 15 minutes.
It decodes key frames only.
It skips files whose chapters name the credits and files with online credits.
Online credits that arrive later replace the guess.
Movie libraries are read on request only: `make cli ARGS='library markers movies'`.
Add `--file <id>` to read one file at once, without the queue.
Credits over a bright picture are found late or not at all.
Audio matching is an estimate.

The server can also look markers up at TheIntroDB and AniSkip. New servers start with this on. Servers from before keep their setting.
**These services see the titles and the server's address, but no account.** A run over a library asks for each episode or movie in it, so in time they see the titles of the whole library.
Turn lookups off in Administration, under Skip intro/credits, or send `{"online_markers":false}` with `PUT /v1/admin/markers`. `GET` reads the setting, and for each library how many videos have times and from where.

- **When a file plays:** a lookup holds up playback for at most 0.3 seconds. A late result is kept for the next time.
- **When a library finds markers:** the job asks for each file whose chapters do not name both intro and credits. Then it makes only what is missing. It does not read a season that has everything.
- **Order:** series and movies that somebody added or played last come first.
- **Limits:** a job asks each service one question at a time. TheIntroDB allows 5,000 requests a day, and jobs leave the last tenth to playback.
- **When the day's requests are used up:** the job waits and goes on when the service answers again. It does not make those markers itself meanwhile. If a service is down, the job goes on without it.

The server keeps results for 30 days, asks again after 7 days when nothing was found, and after an hour when a lookup failed.
Chapters and local detection take precedence. The server ignores times for a cut of another length.

Read `marker_processed`, `marker_reused` and `marker_failed` on the job. `marker_online` counts markers from the services, and `marker_detected` those made here.
The worker caches fingerprints and checks the file stamp before reuse.
Run detection again after adding episodes, or set [automatic detection](admin.md#automatic-skip-markers) for the library.
Removing or replacing a reference file invalidates its matches on rescan.

## Dolby Vision profile 5

Profile 5 has no HDR10 or SDR base layer. A plain tone map gives green and purple pictures, so conversion
has to apply the Dolby Vision data of each frame. Common FFmpeg builds cannot do this.
Heya uses the `tonemapx` filter of [jellyfin-ffmpeg](https://github.com/jellyfin/jellyfin-ffmpeg/releases)
(GPL version 3), and `tonemap_videotoolbox` on macOS. Heya runs it as a separate program, for these files and for HDR10 on Metal.
The result is SDR in BT.709, at most 1920 by 1080. HDR players get the same SDR conversion.
The `native` preset converts profile 5 too, because libmpv draws it with wrong colors in the app.

The server looks for the program in this order:

1. The path in `HEYA_DOVI_FFMPEG`. If set, the server checks no other location.
2. `ffmpeg` on `PATH`.
3. `tools/jellyfin-ffmpeg/ffmpeg` under `HEYA_DATA_DIR`.
4. `/usr/lib/jellyfin-ffmpeg/ffmpeg`, where the Linux packages install it.

To add it on macOS, unpack the `portable_macarm64-gpl` or `portable_mac64-gpl` release into
`tools/jellyfin-ffmpeg` under `HEYA_DATA_DIR`. The server finds it within a minute.

Preview frames and seek thumbnails use the same program. Without it, profile 5 has wrong colors there.
Thumbnails that already exist keep their colors until the server makes them again.
Burning a bitmap subtitle into profile 5 reshapes the full source frame on the processor and can fall
behind playback.

## Defaults

An empty object selects the portable preset with SDR output and a single rendition.
The server creates segments on demand and keeps up to 128 MiB or 256 segments in memory per process.
A converted or MPEG transport stream segment can use up to 32 MiB. A copied MP4 segment can use 128 MiB.
Stopping playback invalidates the ticket and clears that session's cached segments.
A ticket expires after four hours or when its login ends.

### Device selection

Run `make cli ARGS=hardware` to list FFmpeg candidates.
The server checks VideoToolbox on macOS, NVIDIA devices, Linux render nodes, and Windows display adapters where available.
A listing alone cannot confirm that a driver, codec, or filter works.

On the first conversion, Heya times short FFmpeg runs on the requested source.
Each run converts two seconds. The time counts from when FFmpeg has opened the source, so a slow open does not fail a path.
For a source on a network share, the server first reads that part of the file once.
It tests software, same-device processing, mixed software and hardware, and transfers between adapters.
For compatible PQ sources, Heya can measure hardware tone mapping on a Video Acceleration API (VAAPI) device.
Quick Sync under Linux uses the same filters and differs only in the encoder.
It uses OpenCL there when the card's OpenCL driver and `tonemap_opencl` of jellyfin-ffmpeg are present, as in the OpenVINO image.
Otherwise it uses `tonemap_vaapi`, whose shadows are a little darker.
On macOS, with [jellyfin-ffmpeg](#dolby-vision-profile-5) installed, the VideoToolbox path for an HDR10 source
tone maps with Metal. Without the program, that path tone maps on the processor.
The HDR10 base layer of a Dolby Vision source is tone mapped with OpenCL or on the processor.
The processor uses `tonemapx` when FFmpeg has it.
Other routes can use software tone mapping with hardware decoding or encoding.
VAAPI and Linux Quick Sync devices also place bitmap subtitles. Other devices use software composition, and can still decode and encode.
Blu-ray subtitles keep their shape when the file leaves out the black bars.
The measurements include scaling and any required video filters.
The server can continue a long calibration on later segments.
Workloads separate the input format, frame rate, filters, audio, output size, target bitrate and transport.
The process keeps successful measurements for 30 minutes. Failed paths shorten the measurement lifetime to three minutes.
If all samples fail, measurement resumes after 30 seconds. Hardware cooldowns still apply.
Device discovery refreshes after five minutes, or 30 seconds for an incomplete listing or a software-only host.

The server uses the path that asks the least of the processor. A path has up to three steps there: decoding, filters and encoding.
Between equals it prefers CUDA, then Quick Sync, then VA-API, then others, and one device for the whole path.
The sample must show that a path keeps up: two seconds of video in at most 1.5 seconds, multiplied by one plus the active work on its busiest device.
A path that does not keep up gives way to the next one. When none does, the fastest is used.
It tries up to three paths if conversion fails or produces invalid output. The last attempt favors software.
After two failed paths of one card, its other paths rest too, so the next segment does not wait for them.
It can try a software segment after a software benchmark times out.
A failed hardware path enters a three-minute cooldown for that workload. A failed software conversion waits 15 seconds.
Preview jobs measure decoding separately.
Processes under the same service account share six video or preview slots in the local user cache.
File locks protect each slot. Closing a stream or losing its process releases the lock, so stale records carry no load.
The cache stores device identifiers and expiring failure hashes. It contains no media paths, tickets or login data.
Use a local cache that supports file locking. With no writable cache, each process uses its own six slots and cooldowns.
Separate hosts or service accounts have independent capacity. Each process also has four copy, subtitle or keyframe slots.

### Administration

Use `GET /v1/admin/hardware` for local timings and device candidates, shared load and cooldown counts.
In `benchmarks`, `processor_steps` counts the steps on the processor. `chosen` marks the path of an idle server and says why.
Its values are `on_card`, `least_processor`, `fastest` and `processor`.
Quick Sync and VAAPI on one render node share that load.
Use `GET /v1/admin/playback` for current sessions, playback plans, segment positions, seeks, bytes, errors, decoders, and encoders.
A song that a client requested with `preload` is listed once the client plays it.
The server sees that from the client's player reports, or from the first progress of that playback.
`position_ms` follows the player while it is connected.
A client that plays a song from its own storage reads nothing, so `delivered_bytes` can stay 0.
The plan's top-level codec and container names describe the source.
Use `plan.output` for the delivered format and target rate.
After a successful retry, the administration plan includes `pipeline_failover` and the session reports the final decoder and encoder.
For HLS, `last_segment_kbps` measures segment size over media duration, including transport overhead.
It does not measure network speed.
Direct reads report bytes in batches.
A stopped transfer can leave a partial batch unreported.
Use `DELETE /v1/admin/playback/{id}` to stop a session.
Clients can still play data they already buffered.

## Failure modes

A missing grant or expired ticket prevents new reads.
If the file changed, rescan the library and request a new plan.
HTTP 422 indicates an invalid profile, invalid stream, unknown duration, unsupported subtitle, or incompatible output.
Without [an FFmpeg that converts it](#dolby-vision-profile-5), a profile 5 request that needs conversion
returns HTTP 422 with `dolby_vision_profile_5`.
Video conversion uses FFmpeg with `libx264` or a working hardware encoder.
Tone mapping requires FFmpeg with `tonemap` and either `zscale` or color transfer conversion in `scale`.
DVD and DVB overlays use reference scaling where FFmpeg supports it.
Bitmap cues that started more than 12 seconds before a segment can disappear after a seek.
HTTP 503 with `conversion_failed` means the server could not deliver a segment.
Check the measured routes, installed FFmpeg codecs, device access, and source file.

### Hardware readiness

Driver discovery cannot confirm sustained throughput, HDR color accuracy or recovery from device loss.
Those results remain unverified on Apple, Intel, AMD and NVIDIA hardware.
Copied HEVC, AV1, VP9 and HDR playback remain unverified in browsers and the native player.
Dolby Vision removal and native direct play remain unverified with a Dolby Vision source.
DVD and DVB timing after a seek also depends on the source's bitmap events and FFmpeg build.
Preparation reduces server startup work. The native player still opens the next decoder after the switch, so a short gap can remain.

## Source

- [Decision rules](../src/http/playback/plan.rs)
- [Device selection](../src/accelerator.rs)
- [Rendering and cache](../src/http/playback/render.rs)
- [Copied MP4 segments](../src/http/playback/mp4.rs)
- [Next video preparation](../src/http/playback/intent/warm.rs)
- [Skip marker detection](../src/library/markers/mod.rs)
- [Generated episode tests](../tests/service/markers.rs)
- [Playback tests](../tests/playback.py)
- [Native playback test](../../tests/native_video.py)

# Hardware conversion

When a player cannot read a video, the server converts it with FFmpeg. A graphics card does this much faster than the processor. Heya finds the card, measures what works and chooses by itself. This page is for administrators.

The [images](install.md) for CPU, CUDA and OpenVINO differ in the drivers that they hold. [Playback](playback.md) explains when a video is converted at all.

## Contents

- [Supported devices](#supported-devices)
- [Device selection](#device-selection)
- [See what the server uses](#administration)
- [Dolby Vision profile 5](#dolby-vision-profile-5)
- [Failure modes](#failure-modes)

## Supported devices

| Device | System |
| --- | --- |
| NVIDIA (NVENC, CUDA) | Linux and Windows |
| Intel Quick Sync | Linux and Windows |
| VA-API, for Intel and AMD | Linux |
| VideoToolbox | macOS |
| AMD AMF | Windows |

Without a card, or when a card fails, the processor converts.

## Device selection

Run `heya hardware` to list the devices that FFmpeg finds.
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

## Administration

Open **Settings** → **Streaming** → **Hardware**, or use these requests.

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

## Failure modes

- **`conversion_failed`, HTTP 503:** The server could not deliver a part of the video. Read `GET /v1/admin/hardware`, and check the access to the device and the source file.
- **A video that is converted stops often:** The device is too slow for this source. Choose a lower quality, or enable another device.

Video conversion uses FFmpeg with `libx264` or a working hardware encoder.
Tone mapping requires FFmpeg with `tonemap` and either `zscale` or color transfer conversion in `scale`.
DVD and DVB overlays use reference scaling where FFmpeg supports it.
Bitmap cues that started more than 12 seconds before a segment can disappear after a seek.

A device that the server found can still fail with a certain format. The measurement before the first conversion shows whether it works.

## Source

- [Device selection](../crates/media/src/accelerator.rs)
- [Conversion](../src/http/playback/render.rs)

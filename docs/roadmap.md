# Heya backend roadmap

The Rust backend can inventory libraries, group files, serve original media, and report operational state.
The [administration API](admin.md) supplies the first server settings screens.
The [client API](client.md) supplies browsing, [playback](playback.md), and [music similarity](sonic.md).
The remaining work below tracks capabilities of the original Go server.

## Contract

Use real backend data for each connected screen.
Expose the control, state, failure reason, and recovery action for each new background task.
Replace client data fixtures with the [local server test harness](../../tests/README.md) as each screen moves to server responses.

### First client connection

- [x] Show the user's server role and enforce it on every administration request.
- [x] Report separate HTTP, worker, scheduler, and metadata synchronization status.
- [x] Inspect libraries, scan attempts, file issues, queued work, sessions, and administrative activity.
- [x] Manage user access, library settings, queue states, job recovery, schedules, and metadata selections.
- [x] Connect the native client to sign-in, the dashboard, library setup, and scan progress.
- [x] Use the same screens for offline samples and server-selected shelves, search results and pages.
- [x] Check profile revisions and restore preferences, favorites, bookmarks, playlists and a saved music queue after sign-in.
- [x] Keep named lists, sessions and Continue Watching visibility with the user's account.
- [x] Store radio stations, podcast subscriptions and episode progress separately for each account.
- [x] Check grants before serving artwork and discard cached views after access changes.
- [x] Open shared EPUB, PDF, and comic files and save reading progress.
- [x] Stream supported audio files, queue albums, and show sonic matches for tracks.
- [x] Verify permission changes and session expiration with the macOS player open.
- [x] Surface support diagnostics, recent errors, and resource trends without exposing tokens or paths in exported reports.

### Playback and transcoding

- [x] Choose direct play, remux, audio conversion, or full transcoding from source streams and client capabilities.
- [x] Explain the decision and unsupported codecs to the client.
- [x] Manage FFmpeg processes, hardware acceleration, software fallback, concurrency, and cancellation.
- [x] Serve seekable playlists and segments with bounded storage and cleanup after interruption.
- [x] Expose playback sessions, text subtitles, segment seeks, bitrate targets, and per-device activity.
- [x] Report the measured bitrate of the latest transport stream segment.
- [ ] Measure device utilization across processes.
- [ ] Test simultaneous streams on physical mixed-vendor Linux and Windows hosts.
- [x] Generate preview thumbnails and read chapter boundaries from media files.
- [x] Detect intros and credits across episodes with chapter and audio evidence.
- [x] Browse granted movie, TV, and anime libraries and play files in the native client.
- [x] Show skip controls during marked intros, recaps, and credits.
- [ ] Store preview times from online services.
- [x] Save watch progress and resume from the server on the next play.
- [x] Switch between automatic and fixed HLS quality, convert HDR for SDR displays and support forced subtitles.
- [ ] Test DVD and DVB subtitle sources and long sessions across network interruptions.

### Library enrichment

- [x] Resume the initial network inventory and keep the last published inventory during an outage.
- [x] Read every library file through one storage volume. Remove the SMB mount support.
- [ ] Add native SMB storage through the Heya client.
- [x] Inspect pending files in bounded background batches or on the first playback request.
- [x] Bind child metadata from verified series, artists and release relationships.
- [x] Index cast and crew for accessible titles and serve cached artwork at display sizes.
- [ ] Validate an entire large network library, including subsequent incremental changes and recovery after a reconnect.
- [x] Recheck existing metadata by item or library and schedule conditional refreshes.
- [ ] Schedule artwork, people, ratings, and missing episode discovery by library.
- [ ] Support guarded sidecar publishing and prevent generated files from triggering repeated work.
- [ ] Add persistent matching review, season order alternatives, duplicate resolution, and manual reassignment.
- [ ] Extend the shared lookup service to books and audiobooks.

### Music intelligence

- [x] Analyze loudness, fingerprints, tempo, musical key, and track boundaries.
- [x] Manage model downloads, versions, resource limits, and resumable analysis.
- [x] Store track embeddings and derive similar tracks, albums, and artists.
- [x] Report coverage, failed analyses, processing speed, and provider measurements.
- [x] Benchmark search, browsing, shuffle and indexed similarity on 400,000 synthetic tracks.
- [x] Generate personal mixes and radio from feedback, listening history and sonic similarity.
- [x] Play adjacent album tracks without a gap and crossfade between albums on the native audio engine.
- [x] Choose the track, chapter, source, gain and next item on the server.
- [x] Measure the original mix and preserve album gain when tags supply it.
- [x] Count qualifying listens per account and sort tracks, albums and artists by that account's plays.
- [x] Read local timed and plain lyrics and seek to a selected line.
- [ ] Evaluate recommendation quality against a reviewed music library.
- [ ] Suggest additions to an existing queue and preserve multi-page continuation across devices.
- [ ] Compare additional embeddings and natural language search with the current Discogs model.

### Operations and compatibility

- [ ] Add guided setup and command-line equivalents for dashboard, job, diagnostic, and recovery workflows.
- [ ] Add storage capacity checks, backup and restore verification, and database maintenance.
- [ ] Implement remote access configuration, network discovery, and trusted proxy settings.
- [ ] Add live device handoff, casting and external music service sync.
- [ ] Assess Jellyfin and Subsonic compatibility against client needs.

## Defaults

The server selects compatible playback automatically from a player profile.
Music analysis starts on request.
Automatic analysis requires an enabled schedule and a participating library.

## Failure modes

A running HTTP process does not guarantee that background work is progressing.
Use process heartbeats, scan history, sync timestamps, and job states independently.
Test new work with offline storage, unavailable providers, cancellation, and process restarts.

## Source

- [Scanner and direct playback checklist](library.md)
- [Server command definitions](../src/cli.rs)
- [Worker registration](../src/jobs.rs)
- [Administration handlers](../src/http/admin/mod.rs)
- Legacy reference directories under `../OldHeya` from the workspace root include `Heya/internal/server`, `Heya/internal/worker`, `Heya/internal/transcoder`, `Heya/internal/sonicanalysis`, and `Heya/cmd/heya/cmd`.

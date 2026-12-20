# Subtitle lookup and live library events

This reference describes two optional features for connected Heya clients. Fixture playback uses its existing tracks and makes no requests.

## Contract

Both endpoints require the current Heya session in the `Authorization` bearer header. Keep tokens out of URLs.

### Subtitle lookup

`POST /v1/play/{id}/subtitles` accepts a JSON object for an active video playback. The server checks its session, account, library grant, item, source and file stamp.

| `action` | Additional fields | Successful result |
| --- | --- | --- |
| `status` | None | `ready` with `languages` and `preferred`. This checks configuration without contacting the provider. |
| `search` | `language` from `languages[].code`, `hearing_impaired` and `forced` booleans | `matches` with up to 12 `candidates`. An empty array indicates no match. |
| `acquire` | `choice` from one candidate | `acquired` with `track` and the provider's `remaining` allowance, when known. |

The player opens lookup from **Subtitles**. A search sends the title identifier, language, flags and available file fingerprint to Heya Metadata.
The server uses a movie identifier or a series identifier with season and episode numbers.
It prefers The Movie Database (TMDB) and accepts Internet Movie Database (IMDb) identifiers when TMDB identifiers are missing.
It excludes ambiguous episodes, multi-file subtitle sets and results that disagree with the requested flags.
A forced subtitle contains only the foreign-language parts. Both flags require an exact match.

Each choice includes a release label, download count, trusted flag and confidence reason.
`file` also matches the fingerprint from the file size and two 64 KiB windows.
`movie` and `episode` identify the title without confirming the cut or timing.

Only an explicit selection requests a download link. Use the returned track with `POST /v1/play/{id}/tracks` at the current position.
The existing playback contract controls ticket replacement, WebVTT delivery and cue delivery. Embedded and local tracks keep their default selection rules.

### Live events

`GET /v1/events` returns `text/event-stream`. Each `revision` event contains one JSON snapshot.

| Marker | Read after a change |
| --- | --- |
| `library` | Compare `GET /v1/browse/revision` with the current page. Discard protected data if grants changed. |
| `profile` | Use `GET /v1/profile/changes` with the last accepted `since` cursor. Keep pending local edits in the profile store. |
| `jobs` | Refresh visible administrator job and scan panels. |
| `admin` | Refresh visible administrator status panels. |

Markers are opaque. Compare them for equality only. The last two markers are `null` for ordinary accounts.
The server checks session expiry, grants, account status and administrator access with every snapshot.
It sends no paths, stream tickets, credentials, titles, profile values, job arguments or logs.

Add `?catalog=true` to receive `items_added` on revision events that include recent catalog additions.
Each item gives its `id`, `library_id`, `parent_id`, `kind`, and `added_at`.
The server includes up to 24 recent items and their available parents and grandparents, with a limit of 72 entries.
Kinds include `artist`, `movie`, `tv`, `anime`, `season`, and `episode`.
The `tv` and `anime` kinds identify series. The client reads item details through the browse API.

The first event establishes a baseline. Each reconnect supplies a complete revision snapshot for comparison with the previous one.
The additions are a bounded notification, so large batches can coalesce. Profile cursors and browse revisions remain authoritative.

## Defaults

Subtitle lookup is off until both services have configuration. The media server uses `HEYA_METADATA_URL` and `HEYA_METADATA_TOKEN`.
The metadata service accepts `POST /v1/subtitles` only from the authorized installation for provider work.
Set the following values in its private service environment.

| Metadata setting | Meaning |
| --- | --- |
| `HEYA_OPENSUBTITLES_INSTALLATION` | Client UUID of the single Heya installation allowed to use the account. |
| `HEYA_OPENSUBTITLES_API_KEY` | Registered OpenSubtitles application key. |
| `HEYA_OPENSUBTITLES_USERNAME` | OpenSubtitles account name. |
| `HEYA_OPENSUBTITLES_PASSWORD` | Account password. |

Use a protected connection between services. Restart Heya Metadata after changing these values. The client never receives provider secrets or temporary URLs.

The service serializes provider requests and bounds the provider operation to nine seconds. The media server allows four concurrent discovery requests.
Choices expire after 285 seconds or a new search on that playback. Each choice can be used once.
The provider charges the shared account when it issues a download link. A later transfer or conversion failure can still consume quota.

The service accepts one UTF-8 SubRip file up to 512 KiB. It rejects redirects, archives and unapproved download hosts.
FFmpeg reads a pipe with the SubRip demuxer. The server stores up to 64 converted WebVTT tracks of at most 1 MiB each in memory.
Each track belongs to one account and file version. Tracks expire after eight hours without delivery or on server restart.
No process writes a sidecar, changes a watched directory or updates the library schema. Use the same server process for lookup and playback.

The event endpoint allows four streams per account and 64 per process. It samples every two seconds and retains one snapshot per stream.
Keepalive comments arrive every 15 seconds. The server closes each stream after 15 minutes. Disable response buffering on reverse proxies.
The foreground client shares one stream, bounds incoming frames and reconnects with randomized exponential backoff.
Existing polling continues for the catalog, profile and administrator panels. Manual forms stay under user control.

## Failure modes

| Result | Action |
| --- | --- |
| `disabled` | Check `not_configured`, `credentials_rejected` or `missing_identity`. Correct the service configuration or match the title first. |
| `limited` | Wait `retry_seconds`. `quota` distinguishes an exhausted download allowance from a request limit. No automatic download retry occurs. |
| `failed` | Search again for `expired`. Choose another release for `invalid_subtitle`. Wait for cache expiry for `cache_full`. Check service availability for `unavailable`. |
| HTTP 401 or 404 | Sign in again or reopen the authorized playback. Older servers may lack these endpoints. |
| HTTP 409 | The file changed. Reopen playback after the library reflects the current file. |
| HTTP 429 | The server has no free slots. Retain the current tracks or continue polling. |
| Expired profile cursor | Discard the cursor after HTTP 410 and read the complete profile in the current scope. |
| Stream loss or invalid frame | Keep polling. Compare the next snapshot after reconnect. Clear the old stream and markers on a session change. |

## Source

- [Playback intent](client.md#video-playback-intent)
- [OpenSubtitles API reference](https://ai.opensubtitles.com/api-docs)
- [Playback discovery](../src/http/playback/tracks/discovery.rs)
- [Event stream](../src/http/events.rs)

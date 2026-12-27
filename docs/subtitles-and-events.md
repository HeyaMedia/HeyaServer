# Subtitle lookup and live library events

This reference describes two optional features for connected Heya clients. Fixture playback uses its existing tracks and makes no requests.

## Contract

These endpoints require a current Heya session. Use the `Authorization` bearer header unless the WebSocket client requires subprotocol authentication. Keep tokens out of URLs.

### Subtitle lookup

`POST /v1/play/{id}/subtitles` accepts a JSON object for an active video playback. The server checks its session, account, library grant, item, source and file stamp.

| `action` | Additional fields | Successful result |
| --- | --- | --- |
| `status` | None | `ready` with `languages` and `preferred`. This checks configuration without contacting the provider. |
| `search` | `language` from `languages[].code`, `hearing_impaired` and `forced` booleans | `matches` with up to 12 `candidates`. An empty array indicates no match. |
| `acquire` | `choice` from one candidate | `acquired` with `track`, the stored `subtitle` ID and the provider's `remaining` allowance, when known. |

The player opens lookup from **Subtitles**. A search sends the title identifier, language, flags and available file fingerprint to OpenSubtitles. It sends no file name.
The server uses a movie identifier or a series identifier with season and episode numbers.
It prefers The Movie Database (TMDB) and accepts Internet Movie Database (IMDb) identifiers when TMDB identifiers are missing.
It excludes ambiguous episodes, multi-file subtitle sets and results that disagree with the requested flags.
A forced subtitle contains only the foreign-language parts. Both flags require an exact match.

Each choice includes a release label, download count, trusted flag and confidence reason.
`file` also matches the fingerprint from the file size and two 64 KiB windows.
`movie` and `episode` identify the title without confirming the cut or timing.

Only an explicit selection requests a download link. Use the returned track with `POST /v1/play/{id}/tracks` at the current position.
The existing playback contract controls ticket replacement, WebVTT delivery and cue delivery.

### Lookup before playback

A film's or an episode's page can use the same lookup without a playback session. It needs the same library access as the player.

`GET /v1/items/{id}/subtitles` returns `file_id` and `subtitles` for one file of the item. The entries have the shape of `subtitle_tracks`.
A `downloaded` object marks a download. Other entries with `external: true` are files beside the video. The rest are embedded tracks.
A file that was never played or inspected is inspected first.

`POST /v1/items/{id}/subtitles` takes the `status`, `search` and `acquire` actions and returns the same results as the player's lookup.
A `choice` works only for the sign-in, item and file that searched for it.

Both requests accept `?file={file}`. Without it, the server uses the saved version, else the first part in its highest resolution.
An item or file that the account cannot see returns HTTP 404. HTTP 422 gives `missing_source`, `encrypted`, `not_playable` or `invalid_language`.

A download appears in the player for that file. Remove it with the request below.

### Stored subtitles

The server keeps each download for its media file. Every account that can see the file gets the track, like a sidecar.
The language preference can select it. An embedded track or a sidecar wins between equal choices.

A downloaded entry in `subtitle_tracks` has `external: true` and a `downloaded` object.

| `downloaded` field | Meaning |
| --- | --- |
| `id` | Stored subtitle ID |
| `provider` | `opensubtitles` |
| `release` | Release name from the provider, or `null` |
| `hearing_impaired` | The search asked for this flag. The track's `forced` field gives the other flag. |
| `removable` | This account can delete it |

`DELETE /v1/files/{file}/subtitles/{id}` removes a downloaded subtitle and returns HTTP 204.
An administrator or the account that downloaded it can delete it. Others get HTTP 403 with `not_permitted`.
Playback of a stream that shows the deleted track stays valid. An open video response can end once.
The next request continues. A later request for that track turns subtitles off.

The WebVTT file is in `HEYA_DATA_DIR/subtitles`, named by its content. The server writes nothing to library paths.
The same text for the same media file stays one track. A media file keeps up to 32 downloads.
A rescan keeps them, also after the media file changes. Delete a track that no longer fits.
A missing subtitle file hides its track. Removal of the media file or library removes the stored file.
The `cleanup` task removes files that remain.

### WebSocket events

`GET /v1/events/ws` opens a WebSocket. A browser offers `heya.events.v1` and `heya.bearer.<session-token>` as subprotocols. The server selects only `heya.events.v1`. Native clients can also send the session in the `Authorization` bearer header.

Each text frame contains one JSON object. Use its `type` field to select the message.

| `type` | Fields | Client action |
| --- | --- | --- |
| `resync` | `reason` is `connected`, `gap`, or `scope_changed`. With `connected`, `tells` lists what lets a client ask less often: `playback_ended`, `changed`, and the messages `look` and `tell` that it can send. With `gap`, `only` can hold `catalog`: more titles changed than the messages can name, as in a scan. It comes at most every 10 seconds. | Refresh authorized resources. With `only`, refresh just the lists of titles. On `scope_changed`, clear activity and refresh the current session and grants. |
| `catalog` | `changes` is an array of catalog entries. | Refresh affected sections and both parents of a moved item. |
| `watch` | `changes` contains the account's progress. `up_next` contains the affected series decisions. | Refresh the account's watch state and apply the series decisions. |
| `activity` | `active` and `recent` are replacement arrays. Only administrators receive these messages. | Replace both activity lists. |
| `queue` | — | Read the profile's queue section again. |
| `profile` | `sections` and `edit_revision` say [what changed](profile.md#change-feed). Sent after `connected`, then after each change. While something plays, a change of progress and history alone comes at most every 10 seconds. | Use `GET /v1/profile/changes` with the last accepted `since` cursor. |
| `players` | `players` lists the account's players: `id`, `name`, `this`, `item`, `position_ms`, `duration_ms`, `paused` and `volume`. | Replace the list. Advance the position of a playing entry locally. |
| `assistant` | One part of an [answer](assistant.md): `answer_id`, `conversation_id`, `number` and `part`. Sent to the sign-in that asked |
| `playback_ended` | `playback_id`, and `reason`: `stopped` by an administrator, `paused_too_long`, `expired`, or `revoked` because the sign-in or the right to play ended. Sent to the sign-in that plays, within about five seconds. Not sent when the client itself ends or replaces a playback. | Stop this playback. |
| `command` | `command` names the action, with its value. | Apply it to this session's player. |
| `changed` | `of` lists the addresses under `/v1/admin` that an administrator changed. Only administrators receive these messages. | Read an open page again when its address starts with one of these, or one of these starts with its address. |
| `state` | `of`, `status` and `value`: the answer for an address that the client [looks at](#messages-from-the-client). | Replace what the page shows. |
| `told` | `id` of the client's message, and `answers` with `status` and `value` for each call. | Treat each one as the answer to its request. |

A catalog entry includes `op`, `id`, `library_id`, `parent_id`, `previous_parent_id`, `kind`, and `sections`. The operation is `add`, `update`, or `remove`. The parent fields are UUIDs or `null`. Kinds are `movie`, `series`, `season`, `episode`, `artist`, `album`, `track`, `book`, and `audiobook`. Sections are `home`, `movies`, `tv`, `anime`, `music`, `books`, and `audiobooks`.

A watch change includes `id`, `library_id`, `kind`, `position`, `finished`, and `continue_hidden`. Positions use the item's progress unit. An unknown position is `null`. Each `up_next` entry has `series_id` and `episode_id`. An `episode_id` of `null` removes the series from Up Next.

An activity entry includes `id`, `kind`, `category`, `state`, `library_id`, `started_at`, `finished_at`, `counts`, and `error_code`. `id` is a string. `category` is `scan`, `matching`, `audio`, `intro`, or `job`. The active states are `queued` and `running`. The terminal states are `completed`, `failed`, `cancelled`, and `interrupted`.

The `metadata_matching` entry includes `pending`, the number of eligible metadata lookups and refreshes due now. Display `10001` as “10,000+” because the server caps this count during large imports.

Running work adds progress fields when its worker reports them. `phase` is `listing`, `verifying`, `publishing`, `inspecting`, `reading`, `matching`, `fetching`, `analyzing`, `detecting`, or `waiting`. Clients should show an unknown phase as running work. `current` and `detail` name what the job is working on, such as `Wings (1990)` and `Season 06`. The server builds them from folder names inside the library and leaves out extras folders. They never contain a path separator, host, or absolute path. `done` and `total` count `unit`, which is `folders`, `files`, `items`, `tracks`, or `seasons`. Work without a River job, such as the metadata consumer, appears as a running entry while it reports. A scan that is listing folders also reports `files_seen`. Library processing counts media files only and adds `catalog_items`. After a minute of progress, `remaining_seconds` and `rate_per_minute` describe the last ten minutes. A queued scan behind another library's scan has `phase` set to `waiting` and `waiting_for` set to that library ID.

The `counts` object reports `added`, `changed`, `missing`, `failed`, `processed`, `reused`, and `detected` when the task has recorded counters. A `null` count object means no counters are available. These counters have no common total. The `error_code` is `job_failed` or `null`. The activity feed omits paths, credentials, raw errors, and job arguments. Only `current` carries folder names.

Every connection starts with `resync` and reason `connected`. Administrators then receive an activity snapshot. The server sends another snapshot when either activity list changes. It checks the session, grants, and administrator role before each sample. Reconnect and refresh to recover after disconnect. The stream has no replay cursor.

#### Messages from the client

A client sends these when `tells` in the first `resync` names them. The server ignores a message that it does not know. A message has at most 80 KiB.

`{"type":"look","at":["/v1/admin/work","/v1/admin/jobs?limit=20"]}` names what the client shows now. It replaces the last list. Send an empty list when nothing is visible.
The server answers each new address at once with a `state` message, and later when the answer differs. The value is the same as with `GET`.
At most 16 addresses count. A status of 401, 403 or 404 ends that address.

| Address under `/v1/admin` | Read again |
| --- | --- |
| `scans` | After a change, at most every 2 seconds. Without a known change every 30 seconds. |
| `work`, `queues`, `jobs`, `libraries`, `runs` | After a change, at most every 5 seconds. Without a known change every 30 seconds. |
| `traffic`, `load`, `resources`, `conversions`, `playback`, `logs`, `logs/summary` | Every 5 seconds |
| `overview`, `hardware`, `video-cache`, `sessions` | After a change, at most every 10 seconds. Without a known change every 30 seconds. |
| `libraries/{id}/unread` | After a change, at most every 10 seconds. Without a known change every minute. |
| `previews`, `markers`, `library-cards`, `sonic`, `music-analysis` | After a change, at most every 30 seconds. Without a known change every 2 minutes. |

`{"type":"tell","id":7,"calls":[{"path":"/v1/players/current","body":{}}]}` reports up to eight things in one message. The server applies them in this order, as with `PUT`.
The paths are `/v1/players/current`, `/v1/listens` and `/v1/items/{id}/progress`, which can carry a query. Another path gets status 404.
The `told` message has the same `id`. Send the calls over HTTP when it does not come within five seconds or the socket closes. The same report twice changes nothing.

### Players and remote control

Each client that can play sends `PUT /v1/players/current` when its playback changes and every 15 seconds while it plays. An idle player leaves `item` out.
The server keeps players in memory and drops one after 45 seconds without a report or when its WebSocket closes. A player that makes no sound stays without reports while its WebSocket is open. `GET /v1/players` returns the current list.
A player that starts to play pauses the others. Send a command to another player of the same account with `POST /v1/players/{id}/commands`.

| `command` | Value |
| --- | --- |
| `play`, `pause`, `next`, `previous`, `stop` | — |
| `seek` | `position_ms` |
| `volume` | `level`, from 0 to 1 |
| `select` | `item`, a song of the account's queue |
| `start` | Optional `position_ms`. Plays the account's queue on that player |

The server delivers commands to open WebSockets only and does not store them.

#### Administrator commands

An administrator can control the player of a playback session with `POST /v1/admin/playback/{id}/commands`.
The route accepts `{"command":"pause"}`, `{"command":"play"}`, or `{"command":"message","text":"…"}`, and answers HTTP 202.
The server trims `text`. It then requires 1 to 300 characters, with no control characters except newline.

The player receives a message as `{"type":"command","command":"message","text":"…","from":"NAME"}`.
`from` is the administrator's username. `POST /v1/players/{id}/commands` does not accept `message`.

Invalid input returns HTTP 400 with `invalid_input`. An unknown or ended session returns HTTP 404.
A player that is not connected returns HTTP 409 with `player_unreachable`.
`GET /v1/admin/playback` gives each session a `player` object with `paused`.
`player` is `null` when the player is not connected or has nothing open.

`DELETE /v1/admin/playback/{id}` also sends `stop` when the player has the title of that session open.
The audit log records the account and title of each command. It never records the message text.

### Server-sent events

`GET /v1/events` returns `text/event-stream`. Each `revision` event contains one JSON snapshot.

| Marker | Read after a change |
| --- | --- |
| `library` | Compare `GET /v1/browse/revision` with the current page. Discard protected data if grants changed. |
| `profile` | Use `GET /v1/profile/changes` with the last accepted `since` cursor. Keep pending local edits in the profile store. `sections` and `edit_revision` say [what changed](profile.md#change-feed). |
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

Subtitle lookup is off until an administrator stores an OpenSubtitles account. It needs an application key, a user name and a password.

| Request | Purpose |
| --- | --- |
| `GET /v1/admin/subtitles` | Tells whether an account is stored, and the downloads that each account of the server has in a day |
| `PUT /v1/admin/subtitles` | Stores `api_key`, `username` and `password` together |
| `PATCH /v1/admin/subtitles` | Changes `downloads_per_account_and_day`. The default is 5 |
| `DELETE /v1/admin/subtitles` | Removes the account |
| `GET /v1/admin/subtitles/account` | Signs in and tells the downloads that are left |

The three values are stored encrypted and never returned. They go to OpenSubtitles only. The temporary link for a download gets none of them.
An API token cannot change the account.

All accounts of the server share the allowance of the OpenSubtitles account. Each has its own part of a day (UTC).
A download counts before the request. It is given back when OpenSubtitles surely did not count it.
A subtitle that the media file already has is not downloaded again and costs nothing. With a share of 0, nobody can look up subtitles.
When OpenSubtitles refuses the account, the server waits an hour, or six hours after a refused sign-in. A newly stored account is tried at once.

The server sends one request at a time to OpenSubtitles and waits nine seconds at most. It allows four concurrent discovery requests.
Choices expire after 285 seconds or a new search on that playback. Each choice can be used once.
The provider charges the shared account when it issues a download link. A later transfer or conversion failure can still consume quota.

The service accepts one UTF-8 SubRip file up to 512 KiB. It rejects redirects, archives and unapproved download hosts.
FFmpeg reads a pipe with the SubRip demuxer. A stored WebVTT file has the sidecar limit of 4 MiB.
Search results stay in memory, so use the same server process for a search and its download.

The event endpoints share a limit of eight streams per account and 64 per process. The WebSocket samples every two seconds and sends a control ping every 15 seconds. It sends `resync` when a change batch exceeds the stream limit. Activity includes up to 32 active entries and 24 recent entries.

The server-sent event feed samples every two seconds and sends keepalive comments every 15 seconds. The server closes each of these streams after 15 minutes. Disable response buffering for this endpoint on reverse proxies.

## Failure modes

| Result | Action |
| --- | --- |
| `disabled` | `not_allowed`: the account lacks `may_fetch_subtitles`. Otherwise check `not_configured`, `credentials_rejected` or `missing_identity`. Correct the service configuration or match the title first. |
| `limited` | Wait `retry_seconds`. `quota` means that the server's allowance is used up. `share` means that this account used up its own part of the day. No automatic download retry occurs. |
| `failed` | Search again for `expired`. Choose another release for `invalid_subtitle`. Delete a download for `cache_full`. Check service availability for `unavailable`. |
| HTTP 401 or 404 | Sign in again or reopen the authorized playback. Older servers may lack these endpoints. |
| HTTP 409 | The file changed. Reopen playback after the library reflects the current file. |
| HTTP 429 | The server has no free slots. Retain the current tracks or continue polling. |
| Stream loss or invalid frame | Reconnect and refresh authorized resources. Clear the old stream and markers on a session change. |

## Source

- [Playback intent](client.md#video-playback-intent)
- [OpenSubtitles API reference](https://ai.opensubtitles.com/api-docs)
- [Playback discovery](../src/http/playback/tracks/discovery.rs)
- [Item subtitles](../src/http/playback/tracks/item.rs)
- [Event stream](../src/http/events.rs)

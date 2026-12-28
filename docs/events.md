# Live events and remote control

A client learns about changes from the server over a WebSocket. The same connection carries commands from one player to another. This reference is for client developers.

## Contents

- [Live events](#live-events): how to use them
- [WebSocket events](#websocket-events) and [messages from the client](#messages-from-the-client)
- [Players and remote control](#players-and-remote-control), [administrator commands](#administrator-commands)
- [Server-sent events](#server-sent-events)
- [Limits](#limits) and [failure modes](#failure-modes)

## Live events

1. Open the WebSocket after sign-in.
2. When `resync` arrives, read again what the page shows.
3. On each later message, read the part that changed.
4. When the connection ends, open it again. The stream does not repeat old messages.

A client that cannot use a WebSocket can read [server-sent events](#server-sent-events).

Events contain no paths, tickets, credentials or raw errors.

## WebSocket events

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
| `players` | `players` lists the account's players: `id`, `name`, `this`, `item`, `position_ms`, `duration_ms`, `paused`, `volume` and `kind`. A [Chromecast](#chromecasts) also has `model`, `video` and `state`. | Replace the list. Advance the position of a playing entry locally. |
| `assistant` | One part of an [answer](assistant.md): `answer_id`, `conversation_id`, `number` and `part`. Sent to the sign-in that asked. | Add the part to the answer. |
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

### Messages from the client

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

## Players and remote control

Each client that can play sends `PUT /v1/players/current` when its playback changes and every 15 seconds while it plays. An idle player leaves `item` out.
The server keeps players in memory and drops one after 45 seconds without a report or when its WebSocket closes. A player that makes no sound stays without reports while its WebSocket is open. `GET /v1/players` returns the current list.
A player that starts to play pauses the others. Send a command to another player of the same account with `POST /v1/players/{id}/commands`.

| `command` | Value |
| --- | --- |
| `play`, `pause`, `next`, `previous`, `stop` | — |
| `seek` | `position_ms` |
| `volume` | `level`, from 0 to 1 |
| `select` | `item`, a song of the account's queue |
| `start` | Optional `position_ms`. Plays the account's queue on that player. For a Chromecast also optional `repeat` and `dj_mixing` |
| `open` | `item`, a movie or an episode, and optional `position_ms`, `file_id`, `audio_track` and `subtitle_track`. Only for a Chromecast with `video` |
| `tracks` | `audio_track`, `subtitle_track` or both. `-1` turns subtitles off. Only for a Chromecast with `video` |
| `repeat` | `repeat`: `off`, `one` or `all`. Only for a Chromecast |
| `mixing` | `dj_mixing`: `true` or `false`. Only for a Chromecast |

The server delivers commands to open WebSockets only and does not store them. It carries out the commands for a Chromecast itself.

### Chromecasts

The server steers a Chromecast and sends it the title, so playback goes on when the app closes and after a restart of the server.
The app finds the devices, because the search often does not reach the server's network.

1. Search for `_googlecast._tcp` with mDNS.
2. Send what you find with `PUT /v1/players/nearby`. The list replaces the last one of this sign-in.
3. Send it again when it changes, when the WebSocket opens and every five minutes, also when it is empty. The server forgets a device 15 minutes after the last report.

```json
{"server":"http://192.168.1.2:3070","devices":[{"kind":"cast","key":"ID","name":"Living room","model":"Chromecast","address":"192.168.1.9","port":8009,"video":true}]}
```

`key` is the `id` in the announcement. The app still sends `server` for compatibility. The server chooses the address that a receiver fetches from. At most 50 devices are allowed.
An address outside the home networks returns HTTP 400 with `not_a_private_address`. An API token cannot report devices.

For AirPlay receivers, search for `_airplay._tcp` and send them with `kind` set to `airplay`. `key` is their `deviceid`.
Report a receiver when its `features` contain both bits 0 and 4 for video with HLS, or both bits 41 and 48 for audio. Set `video` for the first pair. Leave out receivers whose flags or `pw` ask for a PIN or password.
The server needs [a clock](operations.md#airplay-speakers) to send music. A receiver that can fetch video is available without one.

An app at home also gets the devices that an administrator [added by hand](admin.md#chromecasts). Devices that the account may not use are left out.

A reported device is a player of that account with `kind` set to `cast`. `video` says whether it has a screen.

`cast_protocol` is `chromecast` or `airplay`. If both are available for the same network device, `cast_alternate` is the other player ID.

A home report from an open picker may set `check_known`. The server checks standard ports for recent receivers the account knows on the request's subnet.

`GET /v1/players?cast_history=true` also returns up to 20 known devices with their names and times. The devices must be ones the signed-in account has seen or used and may still use.

| `state` | Meaning |
| --- | --- |
| `ready` | It waits for a title, or plays the one in `item` |
| `connecting` | The server opens a title or looks for the device again. `item` and `position_ms` are set already |
| `unreachable` | It did not answer. The next command or report clears this |

`start` and `open` make a sign-in for the device with its name. The rights, limits and history are those of the account. If someone ends the sign-in, playback stops.
`stop` saves the place and closes the page on the device. Heya also lets go when somebody opens another app there.

The entry also has `repeat` and `dj_mixing`. While a film plays, it has `file_id`, `audio_track` and `subtitle_track`, which is `null` without subtitles. `GET /v1/items/{id}/tracks` gives the names for these IDs.
`tracks` loads the film again at its place, because the page on the device cannot change them. The choice is kept as in the app.

The server mixes the songs itself and sends them as one FLAC stream, by the rules of the app: an album in its order has no gap, and other songs follow the account's `crossfade`, or MixRamp when that is 0.
With `dj_mixing` the server lays the beats of two songs over each other where they fit. The app keeps this setting on each computer, so send it with `start` and when it changes.
Songs follow `normalize`, `loudnessMode` and `loudnessTarget` of the account.
The stream is made about 20 seconds ahead. After a seek, a skip or a change of the queue that concerns those seconds, the device gets a new one.
The page on the device cannot change its text within a stream. It shows the album, or only “Heya” for other queues.

A device that does not take the stream gets one address for each song, with a short gap. So does an account with a limit for music. The device can then play a song quieter, but never louder than it is.
A speaker group is a device of its own with another port. An administrator can set [the address it fetches from](admin.md#address-for-chromecasts).

An AirPlay speaker gets the same mix as sound with exact times, and never an address. A command is heard about two seconds later, but a pause at once.
It begins as loud as it says that it is. When somebody else plays on it, Heya lets go.

### Administrator commands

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

## Server-sent events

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

Disable response buffering for this address on a reverse proxy. The server sends a comment every 15 seconds and closes the stream after 15 minutes.

## Limits

- An account can have 8 open streams, and a process 64.
- The server looks for changes every two seconds.
- Activity lists up to 32 active entries and 24 recent ones.

## Failure modes

| Result | Action |
| --- | --- |
| HTTP 401 | Sign in again. |
| HTTP 429 | No stream is free. Read the pages at intervals instead. |
| The stream ends, or a message is invalid | Connect again and refresh. After a change of account, clear everything from the old stream. |

## Source

- [WebSocket](../src/http/events/live.rs)
- [Server-sent events](../src/http/events.rs)
- [Players](../src/http/players.rs)
- [Chromecasts](../src/http/cast/mod.rs)

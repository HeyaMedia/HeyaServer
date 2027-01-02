# Administration API

This reference is for developers of clients and tools that manage a server. [Administer Heya Server](admin.md) explains what the settings do.

The [OpenAPI document](client.md#api-reference) defines every request and response type. This page adds the behavior that types do not show.

## Contents

- [Rules for all routes](#rules-for-all-routes)
- [Dashboard](#dashboard), [traffic](#traffic) and [processes](#processes)
- [Libraries and scans](#libraries-and-scans), [folders of a library](#folders-of-a-library), [folder picker](#folder-picker), [trash and clean-up](#trash-and-clean-up)
- [Queues, jobs and schedules](#queues-jobs-and-schedules), [work windows](#work-windows), [engine settings](#engine-settings)
- [Accounts and sessions](#accounts-and-sessions)
- [Network](#network)
- [Keys and AI](#keys-and-ai)
- [Database, logs and support](#database-logs-and-support)
- [Failure modes](#failure-modes)

The routes for matches, corrections and season numbering are on their [own page](matching.md).

## Rules for all routes

- All routes start with `/v1/admin`. The tables leave that part out.
- Sign in through the [client API](client.md). Use the same bearer token when `admin` is true in `GET /v1/sessions/current`.
- The server checks the role on every request.
- Times use RFC 3339 in UTC.
- OpenAPI lists the error codes of a response as `x-error-codes`. Handle an unknown code too.
- Lists accept `limit`, with 50 as default and 200 as maximum, and `offset`.
- Activity, jobs, runs and scans also accept `before` with an ID. Use it to read older rows while new ones arrive. Do not combine it with an offset.
- `include_total=true` returns the count of all rows in the header `X-Total-Count`.

The API never returns job arguments, credentials or stack traces.

## Dashboard

| Request | Result |
| --- | --- |
| `GET /overview` | Traffic, processes, database, library totals, queues, schedules, metadata and recent activity |
| `GET /playback` | What plays now or is paused, with streams, conversion, device and errors |
| `POST /playback/{id}/commands` | [Pause, resume or send a message](events.md#administrator-commands) |
| `DELETE /playback/{id}` | Stop a [playback session](playback.md) and revoke its ticket |
| `GET /activity` | Earlier actions, scans and scheduled work. Show `subject_name` when present. |
| `GET /history` | The load of the server over an hour, a day, a week or a month |
| `GET /resources` | Up to one hour of processor, memory and video job samples of each process |
| `GET /load` | The load of the computer over the last hour |
| `GET /system` | What the server runs on, and for how long |
| `GET /storage` | Disk use of the libraries, the server data and the database |
| `GET /hardware` | Conversion devices, measured times and pauses after errors |
| `GET /sonic` | How much of the music is analyzed |
| `GET /diagnostics` | A report of the health and tools of the server |

Read the overview every five seconds while the dashboard is visible, and stop when it is hidden. Keep the last answer visible with its `observed_at` when the connection fails.

A playback is in the list while its app was heard in the last 30 seconds. For a paused app, an open WebSocket is enough. A paused Jellyfin app stays for five minutes. A device shows only the title that it opened last. An app that wakes up later plays on, because its ticket stays valid.

## Traffic

`GET /traffic` describes the HTTP process that answers. The counts start again with the process.

- `requests.minutes` holds the last hour. `requests.routes` groups requests by route pattern and never holds an address.
- Times end when the server sends the response headers. They are grouped in steps of about 41 percent.
- `listeners` counts the open event streams of each account.
- `sign_ins.recent` lists the last 50 refusals. `username` is null when no account has the typed name.
- An active transfer means that the server reads a response body. A player can go on from its buffer after that.

## Processes

A process can be the HTTP server, a worker, a scheduler or all of them. Each sends a heartbeat every five seconds. `online` becomes false after 20 seconds without one. A clean shutdown removes the row.

`resources[].instance_id` names a process of the overview. A process keeps up to 120 samples, one every 30 seconds. The first processor sample is null. A value of 100 is one logical processor.
The samples do not include FFmpeg processes.

`POST /restart` stops running work and starts the serving process again. It returns 202 first. Separate worker and scheduler processes keep running.

## Libraries and scans

| Request | Behavior |
| --- | --- |
| `GET /libraries` | Lists libraries with `paths`, settings, `watch_status`, `last_scan` and `scanned_at` |
| `GET /library-cards` | Numbers, pictures and disks of all libraries |
| `POST /libraries` | Creates a library from `name`, `kind` and `paths`. Returns its ID. |
| `PATCH /libraries/{id}` | Changes the settings that you send |
| `DELETE /libraries/{id}` | [Removes the library](library.md#remove-a-library). Media files stay. |
| `POST /libraries/{id}/scans` | Queues a scan. Accepts `reprobe` and `verify`. Returns `job_id`. |
| `POST /scans` | Queues a scan of every library |
| `DELETE /scans` | Cancels all waiting and running scans |
| `GET /scans` | Lists scans. Filters are `library_id`, `job_id` and `active`. |
| `GET /libraries/{id}/unread` | Lists what the last scan could not read |
| `GET /libraries/{id}/issues` | Lists missing files, unknown names and inspection errors. `scope` is `all`, `missing`, `inspection` or `unresolved`. |
| `GET /inventory` | Reads all files of `library_id` with their titles, for a program that keeps its own list. Pages of up to 2000: pass `next` as `after`. Missing files are left out. |
| `POST /libraries/{id}/probes` | Queues the inspection of files that wait for it |
| `POST /libraries/{id}/markers` | Queues the [detection of intros and credits](playback.md#skip-markers) |
| `POST /libraries/{id}/sonic` | Queues missing [music analyses](sonic.md). Accepts `scheduled` and `retry`. |
| `POST /libraries/{id}/previews` | Makes the missing seek-bar pictures |
| `POST /libraries/{id}/metadata/refresh` | Checks the matched titles again. Returns `queued`. |

The kinds are `movies`, `tv`, `anime`, `music`, `books` and `audiobooks`.

| Setting | Default | Meaning |
| --- | --- | --- |
| `scheduled` | Off | The `library_scan` schedule includes the library. |
| `watch` | Off | Scan soon after a change in a local folder, or in the local path of a share |
| `enrich` | On | Ask the metadata service about titles |
| `metadata_refresh_days` | 0 | Ask again after 30, 60 or 90 days. 0 never asks again by time. |
| `metadata_language` | `en-US` | [Language](admin.md#metadata-language) of titles, texts and artwork |
| `detect_markers` | Off | [Find intros and credits](admin.md#automatic-skip-markers) in new episodes |
| `use_local_data` | On | Read NFO files and pictures beside the media |
| `auto_collections` | On | Add matched titles to collections of the provider |
| `on_screen` | On for `movies` and `tv` | Find [who is on screen](playback.md#who-is-on-screen) |
| `save_pictures`, `save_nfo` | Off | [Save files beside the media](library.md#save-details-and-pictures-beside-the-media) |

A scan in `last_scan` or `GET /scans` has `started_at`, `finished_at`, `outcome` and counts of added, changed, missing and failed files.
`waiting` means that no process holds the scan now. It goes on by itself. For a share, `folders_done` and `folders_total` show the progress.
A queued scan is not in the list before a worker starts it.

## Folders of a library

A library has one or more folders. A folder can be in one library only.

| Request | Behavior |
| --- | --- |
| `GET /libraries/{id}/paths` | Lists the folders |
| `POST /libraries/{id}/paths` | Adds a folder and returns its ID |
| `GET /libraries/{id}/paths/{path_id}` | Reads one folder |
| `PATCH /libraries/{id}/paths/{path_id}` | Moves an empty folder, or changes the login or the local path of a share |
| `DELETE /libraries/{id}/paths/{path_id}` | Removes an empty folder. The last one stays. |

```json
{"storage":"local","path":"/media/films"}
```

```json
{"storage":"smb","host":"files.example","port":445,"share":"media","path":"Series",
 "username":"reader","password":"…","local_path":"/mnt/media/Series"}
```

- `path` of a share is relative to the share. An empty text is its root.
- `port` is optional. `guest: true` removes the login.
- Leave out `username` and `password` to keep the saved login. Leave out `local_path` to keep it, and send an empty text to remove it.
- The answer has `has_credentials` and never the login.
- `local` says whether the [local path](smb.md#give-a-share-a-local-path) is in use, when that was checked and why not.

| Code | Status | Cause |
| --- | --- | --- |
| `root_not_allowed` | 403 | The folder is outside `HEYA_LIBRARY_ROOTS`. |
| `scan_active` | 409 | A scan of the library runs. |
| `folder_in_use` | 409 | Another library has this folder, one above it or one in it. |
| `library_path_exists` | 409 | The library has this folder already. |
| `library_path_in_use` | 409 | The folder has indexed files, so it cannot move or go. |
| `library_last_path` | 409 | A library needs one folder. |
| `network_watch_unsupported` | 409 | `watch` needs a local folder or a local path. |
| `smb_unreachable`, `smb_denied`, `smb_not_found`, `smb_failed` | 502 | See [network shares](smb.md#recovery). |

`HEYA_LIBRARY_ROOTS` limits the local folders that an administrator can add. It holds absolute folders, separated as in `PATH`. `GET /roots` returns them. An empty list allows every folder.
A separate worker must reach the same folders.

## Folder picker

`GET /folders` lists folder names on the server or in an SMB share. It never returns file names or contents.

| Query | Result |
| --- | --- |
| None | Starting points: the home folder, `/`, mounted volumes and the parents of local library paths |
| `path=/srv/media` | The folders in an absolute local path |
| `connection=ID` | The disk shares on the server of a library's SMB path |
| `connection=ID&share=media` | The folders at the share root |
| `connection=ID&share=media&path=TV` | The folders in `TV` |

`connection` is the `id` of an SMB path from `GET /libraries`. Heya uses its host, port and saved login.
The response never contains the login.

```json
{"path":"/srv/media","parent":"/srv","share":null,"truncated":false,
 "folders":[{"name":"Movies","path":"/srv/media/Movies","readable":true,"source":null}]}
```

Send `path` and `share` from the response in the next request.
In a share list, each `name` is a share. Send it as `share` without a `path`.
`parent` is null at `/`, at a share root and at an allowed root. An empty `parent` is the share root.

Folders are sorted by name without case. Add `hidden=true` to include names that start with a dot.
The default `limit` is 500 and the maximum is 2000. `truncated` is true when more folders exist.

For local folders, `readable` tells whether the server can open the folder. It is null for SMB folders, and for a starting point that does not answer.
Starting points carry a `source`: `home`, `filesystem`, `volume`, `library` or `allowed`.
When `HEYA_LIBRARY_ROOTS` is set, local listings stay within those folders.
Symbolic links to folders are listed. Links within SMB shares are not.

A listing stops after 15 seconds, and the check of a starting point after three. A dead mount can hold a call for longer. The server allows 16 such calls at a time.

| Problem code | Status | Cause |
| --- | --- | --- |
| `invalid_input` | 400 | The path is relative, or the query values do not fit together. |
| `root_not_allowed` | 403 | The path is outside `HEYA_LIBRARY_ROOTS`. |
| `folder_denied` | 403 | The server has no permission to open the folder. |
| `folder_not_found` | 404 | No folder exists at this path. |
| `not_found` | 404 | No SMB library path has this `connection` ID. |
| `busy` | 429 | Too many filesystem calls are still blocked. Try again later. |
| `folder_failed` | 502 | Another filesystem error. |
| `smb_unreachable`, `smb_denied`, `smb_not_found`, `smb_failed` | 502 | The SMB server did not answer or refused. |
| `folder_timeout` | 504 | The folder or share did not answer in time. |

## Trash and clean-up

| Request | Behavior |
| --- | --- |
| `POST /trash/preview` | Shows which files a removal would move, with `items`, `files` or both. Tells the plays, marks and playlists of each title. Changes nothing. |
| `POST /trash` | Moves the files into the [trash](library.md#trash). Needs `count` and `size_bytes` of the preview. Other numbers return HTTP 409 with `list_changed`. |
| `GET /trash` | Lists the removals with their folders, newest first. Accepts `limit` and `offset`. |
| `POST /trash/delete/preview` | Shows what would be deleted for good. Accepts `removals` or `older_than_days`. Changes nothing. |
| `POST /trash/delete` | Deletes the files of `removals` from the trash for good. Needs `count` and `size_bytes` of the preview. Other numbers give `list_changed`. |
| `POST /trash/{id}/restore` | Moves the files of a removal back and scans their folders. Files whose place is taken stay and are listed in `failed`. |
| `GET /clean-up` | The state and settings of the [clean-up](operations.md#clean-up) |
| `POST /clean-up` | Starts all parts or one of them |
| `PATCH /clean-up` | Sets after how many days the rows of missing files go. 0 keeps them. |
| `GET /clean-up/questions` | Lists [missing files](library.md#missing-files) that wait for an answer |
| `POST /clean-up/questions/{id}` | Answers `look_again` or `gone` |

`gone` looks at the storage once more. When the storage does not answer, nothing changes and the answer is 409 with `library_folder_unavailable`.

## Queues, jobs and schedules

| Request | Behavior |
| --- | --- |
| `GET /queues` | Counts, pause state and the age of the oldest due job |
| `PUT /queues/{name}` | `{"paused":true}` or `{"paused":false}`. Running jobs finish. |
| `GET /jobs` | Lists jobs. Filters are `queue`, `kind` and `state`. |
| `GET /jobs/{id}` | One job, or 404 when its history has ended |
| `POST /jobs/{id}` | `{"action":"cancel"}` or `{"action":"retry"}` |
| `POST /jobs/retries` | Retries all failed jobs |
| `GET /history/jobs` | Finished jobs by hour and queue |
| `GET /schedules` | [Schedules](admin.md#schedules) with their last result and next time |
| `PUT /schedules/{name}` | Sets `enabled`, `expression` or both |
| `POST /schedules/{name}/runs` | Starts a task now. Its next regular time stays. |
| `GET /runs` | The history of tasks |

A cancelled job gets a request to stop. Read its state again before you report the result.
For a scheduled library scan, follow the scans after the task itself ends.

Metadata lookups run outside these queues. An empty queue does not show that they work. Use `metadata_configured`, `last_sync_at` and `last_error_at` in the overview.

## Work windows

[Work windows](admin.md#work-windows) lists the kinds.

| Request | Behavior |
| --- | --- |
| `GET /work-windows` | Returns `now`, `utc_offset_minutes` and one entry in `kinds` per kind of work |
| `PUT /work-windows/{kind}` | Accepts `{"start":"01:00","end":"02:00"}`. Returns the same object as the read. |
| `DELETE /work-windows/{kind}` | Removes the window. Returns the same object as the read. |

Times are `HH:MM` in the local time of the server. The window includes `start` and excludes `end`. An earlier `end` crosses midnight.
When the clock shows a time twice, the first one counts. When it skips a time, the window moves forward by the skipped span.

Each kind has `window`, which can be null, `open`, `opens_at` and `closes_at` in UTC, and the `paused`, `waiting` and `running` state of its queue.
Equal or malformed times return 400 with `invalid_input`. The scheduler must run, or held jobs do not start at the opening.

## Engine settings

| Request | Behavior |
| --- | --- |
| `GET`, `PATCH /workers` | The number of workers of each queue |
| `GET`, `PATCH /conversions` | How many videos convert at once, and the preferred device |
| `GET`, `PUT /video-cache` | The size limit of the video cache |
| `DELETE /video-cache` | Removes cached video that nobody plays |
| `GET`, `PUT /previews` | When Heya makes seek-bar pictures |
| `GET`, `PUT /music-analysis` | How many songs are analyzed at once, and how far each [step](sonic.md#what-was-done-to-each-song) is |
| `GET /music-analysis/steps/{step}/songs?state=` | The songs behind a number of a step |
| `POST /music-analysis/models` | Downloads the missing models |
| `GET`, `PUT /age-ratings` | The country of the age ratings |
| `GET`, `PUT /markers`, `/lyrics` | Which online services give skip times and lyrics |

A change takes effect within seconds and needs no restart.

## Accounts and sessions

[Accounts](admin.md#accounts) explains the permissions and limits.

| Request | Behavior |
| --- | --- |
| `GET /users` | Accounts with role, access, limits and sign-ins. `two_step` shows if two-step sign-in is on. |
| `POST /users` | Creates an account from `username` and `password`. It has no libraries. |
| `PATCH /users/{id}` | Changes `username`, `admin`, `enabled`, `password`, `library_ids`, `all_libraries`, `streaming`, `outside`, `permissions`, `age` and `clears_limits` |
| `DELETE /users/{id}` | Deletes another account with its sign-ins and progress |
| `DELETE /users/{id}/two-step` | Turns off two-step sign-in. Returns HTTP 204. |
| `GET /sessions` | Sign-ins and API tokens. `api_token` marks a token. |
| `DELETE /sessions/{id}` | Ends one sign-in or token |
| `PUT /sessions/{id}/abilities` | What the device can play: `av1`, `hevc`, `ten_bit`, `hdr`, `dts`, `truehd` and `max_height`. Null leaves it to the app. A device keeps this when it signs in again. |
| `GET`, `PUT /stream-limits` | Limits [outside the home networks](admin.md#limits-outside-the-home-networks), and `pause_minutes` |

These routes need an interactive sign-in. Resetting a password keeps the two-step setting.

- Changing `username` keeps the account and its sign-ins. The [username rule](profile.md#change-your-username) applies.
- `library_ids` replaces all grants and turns `all_libraries` off.
- `permissions`, `age` and `streaming` each replace the whole group. In `permissions`, a left out `may_share_playing`, `may_use_ai`, `may_use_mcp` or `may_request` stays as it is.
- `age` is `{"max_age":12,"show_unrated":false}`. A null `max_age` removes the limit.
- In `streaming` and `/stream-limits`, null means no limit. In `outside`, null means the value of the server and 0 means no limit.

| Code | Meaning |
| --- | --- |
| `username_taken` | Another account has that username. |
| `invalid_username` | The username breaks the name rule. |
| `admin_limit` | An administrator cannot have limits. |
| `clears_limits` | The new administrator has limits. Send `clears_limits: true` to remove them. |
| `age_excludes_editing` | An age limit and `may_edit_metadata` exclude each other. |
| `download_not_allowed`, `edit_not_allowed`, `activity_not_allowed` | The account lacks this permission. |
| `quality_not_allowed` | The file is over a limit, and no permitted copy exists. |
| `conversion_not_allowed` | The file needs a conversion that the account may not have. |
| `stream_limit` | Too many other sign-ins play. |

A film that was paused for too long ends with `playback_ended` and the reason `paused_too_long`.

## Network

[Network](admin.md#network) explains the settings.

| Request | Behavior |
| --- | --- |
| `GET`, `PUT /network` | `home` and `proxies` as whole lists, with the `revision` of the last answer. `you` shows your own request. |
| `GET`, `PUT /network/addresses` | The addresses of the server, each with the `place` `home` or `outside`. A change needs a sign-in. |
| `POST /network/reach` | Asks heya.media whether `port` of your public address leads here |
| `PUT`, `DELETE /network/certificate` | Your own certificate and its key as PEM text |
| `PUT`, `DELETE /network/domain` | A certificate from Let's Encrypt. `ready`, `problem` and `detail` tell how it went. |
| `PUT`, `DELETE /network/domain/cloudflare` | The Cloudflare token, `home_address` and `proxied` |
| `GET`, `PUT /network/secure` | The HTTPS rule. `possible` and `you` say whether `required` can work. |
| `GET`, `PUT /network/router` | `enabled`, `outside_port`, `inside_address` and `inside_port`. A change needs a sign-in. |
| `GET`, `PUT /discovery` | Whether the server announces itself |
| `GET`, `PUT /apps/jellyfin`, `/apps/subsonic`, `/apps/mcp` | Whether these apps can use the server |

| Code | Meaning |
| --- | --- |
| `https_missing` | `required` needs a certificate or a trusted proxy. |
| `you_use_http` | Your own request would not pass the new rule. |
| `https_required` | A request over HTTP from outside, while the rule is `required` |
| `not_ready` | A condition for the router port is not met. `missing` names it. |
| `name_taken` | Cloudflare has other records of this name. `take_over` deletes them. |
| `key_lost` | The key in the data directory is gone, so the certificate cannot be read. |

`outside_port` is 443 or from 1024 to 65535. The work at the router runs in the background. Read again until `open` or `problem` is set.

## Keys and AI

| Request | Behavior |
| --- | --- |
| `GET`, `PUT`, `DELETE /lastfm` | Whether there is a key. `PUT` takes `api_key` and `secret`. A change needs a sign-in. |
| `GET /ai` | Address, state, limit, use, and the model and prices of each task |
| `PUT /ai` | `on`, `address`, `cents_per_month`, `tasks` and `host_voices` |
| `PUT`, `DELETE /ai/key` | Stores or forgets the key |
| `GET /ai/models` | The models for each task. `again=true` asks the provider again, at most every ten seconds. |
| `POST /ai/test` | Asks one short question, with `task`, `model` and `prices` as options. Returns `result` and `cents`. |
| `GET`, `PUT /translation` | The translators for [lyrics](lyrics.md#translated-lyrics) |
| `PUT`, `DELETE /translation/{translator}/key` | The key of one translator |
| `GET`, `PUT /subtitles` | The account for [subtitles from online](subtitles.md#subtitle-lookup) |
| `GET /subtitles/account` | Checks that account and its remaining downloads |
| `GET /metadata/providers` | Metadata providers that are not asked at the moment |

The server seals every key and never returns it.

In the list of AI models, `group` is `fits` for a model that Heya knows to do the task well, and `other` for the rest. `mark` is `recommended`, `best` or `cheapest`.
`gone` means that the provider no longer lists the chosen model. `ends_on` is the day on which it ends. `listed` is false when the provider names no models.
`no_tools` in a test means that the model answers but cannot use the tools of the assistant.

The tasks are `assistant`, `titles`, `tonight`, `recap`, `covers`, `host`, `host_words` and `tidy`. [Assistant](assistant.md) describes them. `tidy` [suggests matches](matching.md#let-a-model-look-at-what-is-left).
The radio host needs `host` for its voice and `host_words` for its words. A model must make what the task `needs`: `text`, `pictures` or `speech`.
A model that speaks live has a price for a minute, `minute_cents`. Other prices are in cents for a million tokens.

`host_voices` holds the voice of each character of the radio host. Null goes back to the `suggested` one, and characters that you leave out stay.

Each account has its own switch at `GET` and `PUT /v1/account/ai`, with `on` and `may_use_history`. An API token cannot change it.

### AcoustID

`/v1/admin/metadata/acoustid` holds the connection for [songs found by their sound](enrichment.md#automatic-fingerprint-matching). All three methods answer with `state`, `link`, `code`, `expires_at` and `connected_at`. The key is in no answer.

| Request | Effect |
| --- | --- |
| `GET` | Reads the state: `none`, `waiting`, `connected` or `refused`. While it waits, this also asks AcoustID for the approval. Ask again every few seconds. |
| `POST` | Gets a link for the approval. A link that is still open is given again. `503 acoustid_unavailable` means that AcoustID did not answer. |
| `DELETE` | Removes the key, or stops waiting. |

A link that was declined or ran out leads back to `none`. `refused` means that AcoustID does not take the key any more.
**Identify with AcoustID** answers `409 acoustid_not_connected` without a connection.

## Database, logs and support

| Request | Behavior |
| --- | --- |
| `GET /database` | Size, connections, largest tables and slow statements |
| `GET /database/indexes` | Indexes with their size and last rebuild |
| `POST /database/vacuum` | Runs `VACUUM (ANALYZE)` in the background |
| `POST /database/reindex` | Rebuilds one index without blocking writes |
| `POST /database/statements/reset` | Resets the statement statistics |
| `GET /logs` | Recent log lines of the serving process |
| `GET /logs/summary` | Those lines counted by time, level, part and message |
| `GET`, `PUT /log-level` | `level` and `overridden`. `{"level":null}` returns to the configured level. |
| `GET /support-bundle` | A zip file for a support request |

The log level covers Heya's own modules in the process that answers. A `RUST_LOG` entry for one module still applies.

| File in the bundle | Content |
| --- | --- |
| `README.txt` | The list of files and the limits of the redaction |
| `report.json` | Version, system, the diagnostic report and the processes |
| `settings.json` | Settings, schedules, work windows, and the names of the `HEYA_*` variables that are set |
| `libraries.json` | ID, name, kind, settings and counts of each library |
| `jobs.json` | Queues, job counts and task results |
| `database.json` | Size, cache hit rate, largest tables and last vacuum |
| `log.txt` | Up to 2,000 recent log lines, oldest first |

## Failure modes

| Status and code | Cause |
| --- | --- |
| 401 | Sign in again. `invalid_credentials` covers an unknown account, a wrong password and a disabled account. |
| 403 | The account is no administrator, or a folder is not allowed. |
| 400 `music_library_required`, `episode_library_required`, `video_library_required` | The setting or task does not fit this kind of library. |
| 409 | The record changed, or the action conflicts with another one. Read the record again. |
| 429 `too_many_attempts` | Too many [failed sign-ins](admin.md#failed-sign-ins) |
| 429 `busy` | The server is busy with passwords or folders. Try again after a moment. |

## Source

- [Routes](../src/http/admin/mod.rs)
- [Processes](../src/runtime.rs)
- [Tests](../tests/service/admin.rs)

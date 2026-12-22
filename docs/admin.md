# Server administration

Use the administration API to monitor the server and manage libraries, work queues, metadata, accounts, and sessions.
The [OpenAPI document](http://127.0.0.1:3070/openapi.json) defines the request and response types.

## Contract

Create the first administrator from the Heya project root.

```sh
make cli ARGS='user add owner --admin'
```

The password prompt hides input.
To promote an existing account, run `make cli ARGS='user promote NAME'`.
Promotion revokes previous sessions.
An administrator needs a separate library grant for media playback.

Sign in through [the client API](client.md).
Read `GET /v1/sessions/current` before showing server settings.
If `admin` is true, use the same bearer token for administration.
The server checks the current role on every request.

All routes in the tables below start with `/v1/admin`.
Timestamps use RFC 3339 in UTC.
Each documented error response includes `x-error-codes` in OpenAPI.
Clients should also handle unrecognized codes.

### Dashboard

| Request | What to show |
| --- | --- |
| `GET /overview` | HTTP traffic, process health, database size and connections, library totals, sessions, queue counts, schedules, metadata, and recent activity |
| `GET /resources` | Up to one hour of CPU, memory, and video job samples for online processes |
| `GET /diagnostics` | A support report with aggregate health and local media tool checks |
| `GET /hardware` | FFmpeg devices, measured times per workload, active operations, and cooldowns |
| `GET /playback` | Sessions, chosen streams, conversion decisions, devices, bytes, seeks, and errors |
| `POST /playback/{id}/commands` | [Pause, resume, or message](subtitles-and-events.md#administrator-commands) the player of a session |
| `DELETE /playback/{id}` | Stop a [playback session](playback.md), revoke its ticket, and stop a player that has its title open |
| `GET /sonic` | Music library coverage, processing time, and the last worker's measured inference providers |
| `GET /activity?before=ID&limit=50` | Earlier actions, scans, and scheduled work. Show `subject_name` when present. Keep `subject` as the identifier. |
| `GET /scans?active=true` | Current stage, file count, and processed count per running scan |
| `GET /jobs?state=running` | Current River jobs, attempts, queue names, and related libraries or tasks |

Poll the overview every five seconds while the dashboard is visible.
Poll active scans once a second while the scan panel is visible.
Stop polling hidden panels.
Keep the last successful response visible with its `observed_at` timestamp during a connection failure.

A process can own HTTP, worker, and scheduler roles together.
Each process sends a heartbeat every five seconds.
A heartbeat older than 20 seconds sets `online` to false.
A clean shutdown removes the process row.
A registered queue can have zero online workers.

Traffic counters apply to the HTTP process that returned the response.
They reset at process startup.
An active transfer means the server is reading a response body.
Players can continue from their buffers after a transfer ends.
Playback position comes from the client progress API.

### Traffic

`GET /traffic` describes the HTTP process that answers. Every count starts again with the server.
`requests.minutes` holds the last hour. `requests.routes` groups requests by route pattern and never holds a URL. Requests that match no route share one row.
Times end when the server sends the response headers. They are grouped in steps of about 41 percent, so read them as approximate.
`listeners` counts the open event streams of each account.
`sign_ins.recent` lists the last 50 refusals with the peer address and the device name. `username` is null when no account has the typed name.
The server does not read forwarding headers. Behind a proxy every address is the proxy's.

### Diagnostics

Join `resources[].instance_id` to an overview process ID.
Each process samples itself every 30 seconds.
The server stores up to 120 samples per process and removes them on clean shutdown.
The first CPU sample is null.
A CPU value of 100 represents one logical processor.
Resident memory covers the server process.
Total and available memory describe its host.
An external FFmpeg process uses additional resources.

Use `make cli ARGS=doctor` for the same report as `GET /v1/admin/diagnostics`.
Media tool checks run on the machine that generates the report.
The report excludes account names, library paths, tokens, titles, and raw error messages.
Use the report for troubleshooting.
Use the overview for live activity.

### Libraries

| Request | Behavior |
| --- | --- |
| `GET /roots` | Returns the directories approved for remote registration |
| `GET /libraries` | Lists registered paths, `storage`, `smb_server_id`, settings, last successful reports, latest attempts, item counts, missing files, and indexed bytes |
| `POST /libraries` | Registers a directory using `name`, `kind`, and `root_path`. The root is an absolute directory or an SMB URL. |
| `PATCH /libraries/{id}` | Changes the supplied `name`, `scheduled`, `enrich`, and `metadata_refresh_days` fields |
| `DELETE /libraries/{id}` | Removes the local library index, grants, item edits, playback links, and progress. Files stay on disk. |
| `POST /libraries/{id}/markers` | Queues [intro and credit detection](playback.md#skip-markers) for TV or anime |
| `POST /libraries/{id}/metadata/refresh` | Queues conditional checks of matched records in this library |
| `POST /libraries/{id}/scans` | Accepts `{}` or optional `reprobe` and `verify` booleans. Returns a River job ID. |
| `POST /libraries/{id}/sonic` | Queue missing [audio analyses](sonic.md). Send `{}` or optional `scheduled` and `retry` booleans. |
| `GET /libraries/{id}/issues` | Lists relative paths with missing files, unresolved names, or inspection errors. Accepts `limit` and `offset`. |
| `GET /scans` | Lists scan attempts. Filters include `library_id`, `job_id`, `active`, `before`, and `limit`. |

Set `metadata_refresh_days` to `30`, `60`, or `90` for periodic checks after the last successful metadata read.
The default value `0` disables periodic checks. Omit the field to keep its current value.
With `enrich` enabled, new items, manual requests, and changes from Heya Metadata still trigger lookups.
The first library that enables periodic checks starts the `metadata_refresh` schedule.
Each run queues up to 500 due records across libraries.
To set the interval from the command line, run `heya library configure "Movies" --metadata-refresh-days 30`.

Administrators can add any absolute local folder on the server.
To restrict registration to certain folders, set `HEYA_LIBRARY_ROOTS` on the HTTP process to canonical absolute directories separated by the operating system's path separator.
For example, on macOS or Linux, use `HEYA_LIBRARY_ROOTS=/media:/srv/books make backend`.
`GET /roots` returns that list. An empty list means every folder is allowed.
Existing libraries remain manageable.
A separate worker must see the same paths.

An SMB `root_path` is `smb://HOST[:PORT]/SHARE[/PATH]` in a [saved SMB share](smb-servers.md).
The server must be saved first. Otherwise the request returns HTTP 400 with `smb_server_unknown`.
Heya opens the directory through the scan connection before it saves the library.
The response is HTTP 502 with `smb_unreachable`, `smb_denied`, `smb_not_found` or `smb_failed` when that fails.
The library stores the canonical URL, `storage` set to `smb`, and the `smb_server_id`.
SMB libraries cannot use `watch`. A request to enable it returns HTTP 409 with `network_watch_unsupported`.
A library with `storage` set to `mount` cannot be read. Remove it and add the share again.

A changed `root_path` must pass the same checks as a new library.
The server keeps the grants and clears the extra symlink directory.
It revokes playback links and hides existing sources until a queued scan inspects the new root.
Progress survives when the scan preserves the item identity.
Changing or removing a library during a scan returns HTTP 409 with `scan_active`.

Use `last_attempt_id`, `last_stage`, and `last_error_code` to show scan status on the library card.
The `last_report` field always describes a successful scan.
The `ScanReport` schema lists path counts by class, identified files, review cases, errors, probes, decode checks, and changes.

Track a submitted job through `GET /scans?job_id=ID`.
A queued job has no attempt until a worker starts it.
The normal sequence is `walking`, `inspecting`, `publishing`, and `completed`.
Leave progress indeterminate until the scanner knows the total.
Use `progress_unit` with `processed` and `total`. During a batched network storage walk, `entries` counts top-level files and folders.
Inspection and publication count individual files.
A failed or cancelled scan preserves the last good library report.
The [scanner reference](library.md) covers file inspection and the effects of each setting.

### Metadata language

Each library has a language for titles, descriptions and artwork. The default is `en-US`, the server's language.

Set `metadata_language` with `PATCH /libraries/{id}`, or use the command line:

```sh
heya library configure "Movies" --metadata-language de-DE
```

Use `default` to return to the server's language. A language such as `de` selects `de-DE`.
`GET /libraries` returns the current `metadata_language`.

After a change, the server reads matched items again, about three each second, parents first.
Hand edits still win over the new values. Provider values still win over NFO values.

### Background work

| Request | Behavior |
| --- | --- |
| `GET /queues` | Returns retained job counts, pause state, and oldest due job age |
| `PUT /queues/{name}` | Accepts `{"paused":true}` or `{"paused":false}`. Running jobs can finish. |
| `GET /jobs` | Filters by `queue`, `kind`, `state`, `before`, and `limit` |
| `GET /jobs/{id}` | Reads the retained job or returns HTTP 404 when its history has expired |
| `POST /jobs/{id}` | Accepts `{"action":"cancel"}` or `{"action":"retry"}` |
| `GET /schedules` | Returns five-field UTC schedules with the last result and next dispatch |
| `PUT /schedules/{name}` | Accepts `enabled`, `expression`, or both. An expression-only edit preserves the pause state. |
| `POST /schedules/{name}/runs` | Returns the job ID and River state. A manual run preserves the next scheduled dispatch. |
| `GET /runs` | Returns task history. Use the oldest returned job ID as `before` for the next page. |
| `GET /metadata` | Lists available items with lookup state, candidates, attempts, and snapshot errors. Filters include `library_id`, `state`, `limit`, and `offset`. |
| `GET /metadata/{id}` | Returns the current lookup and choices for one available item |
| `POST /metadata/{id}/refresh` | Checks the current match without resubmitting its evidence |
| `POST /metadata/{id}/retry` | Resubmits the original evidence for a failed or unresolved item in an enabled library |
| `POST /metadata/{id}/select` | Accepts `{"choice":"UUID"}` from the current candidate list for that item |

### Work hours

Work hours limit heavy background work to a daily window. Outside the window, the server holds the covered queues.
Work hours are off by default.

| Request | Behavior |
| --- | --- |
| `GET /work-hours` | Returns `enabled`, `start`, `end`, `queues`, `open`, `held`, and `next_change` |
| `PUT /work-hours` | Accepts `enabled`, `start`, `end`, and `queues`. Applies them, then returns the same object. |

`start` and `end` are minutes after midnight UTC, from 0 to 1439. They must differ.
The window includes `start` and excludes `end`. If `end` is earlier than `start`, the window crosses midnight.
`queues` lists at least one of `sonic`, `markers`, `audio_preparation`, and `video_preparation`.
The defaults are `start` 60, `end` 420, and all four queues.
Invalid values return HTTP 400 with `invalid_input`.
`open` is true inside the window and while work hours are off. `next_change` is null while they are off.

The scheduler checks the window every 10 seconds, so run it with `--cron` or the `cron` role.
At closing, it pauses each covered queue that is not paused, and lists it in `held`.
It resumes only the held queues: at opening, when work hours are turned off, or when a queue is no longer covered.
A queue that you paused stays paused. A queue that you resume outside the window runs until the next closing.
A pause or resume through `PUT /queues/{name}` removes the queue from `held`.
Running jobs finish. A job that a person requests waits in its queue until the window opens.

The server keeps these values in `config` rows without an account:
`work_hours_enabled`, `work_hours_start`, `work_hours_end`, `work_hours_queues`, `work_hours_held`, and `work_hours_applied`.

For a metadata choice, use `candidate` if present.
This private provider token expires after 15 minutes.
When `candidate` is null, use the catalog `id`.
Disable selection if both values are null.
After HTTP 409, read the specific lookup again.

A [metadata refresh](library.md#metadata) returns HTTP 202 and the number of newly queued records in `queued`.
Pending requests retain their retry times.
The lookup reports `checked_at`, `refresh_pending`, and `refresh_error`.

Running jobs receive a cancellation request.
Read the final state before reporting cancellation.
For a failed maintenance job, use the schedule's run endpoint.
For a scheduled library scan, follow the individual scan jobs after the dispatch task completes.

Metadata synchronization runs in the worker independently of River.
Check `metadata_configured`, `last_sync_at`, `last_error_at`, lookup counts, and pending snapshots.
The worker publishes a successful idle synchronization time at most once per minute.
An empty queue alone cannot establish successful synchronization.

### Accounts

| Request | Behavior |
| --- | --- |
| `GET /users` | Lists users, roles, enabled flags, library grants, and active sign-in counts |
| `POST /users` | Creates a standard account with `username` and `password`. It starts with no grants. |
| `PATCH /users/{id}` | Accepts `admin`, `enabled`, `password`, and `library_ids`. An explicit list replaces all grants. |
| `DELETE /users/{id}` | Deletes another account, grants, sessions, tickets and saved progress |
| `GET /sessions` | Lists unexpired sign-ins and API tokens. `api_token` marks a token. |
| `DELETE /sessions/{id}` | Revokes one sign-in or API token and its file tickets |

A role change, password reset, or account disablement revokes existing sessions and [API tokens](profile.md#api-tokens).
These routes require a password sign-in.
An administrator cannot delete, disable, or demote their own account through HTTP.

### Item editing

An administrator can correct an item by hand. An edit wins over provider, NFO and tag values until the administrator resets it.
A refresh or rescan keeps the edit. Every change updates the item revision and writes to the audit log.

| Route | Purpose |
| --- | --- |
| `GET /v1/admin/metadata/{id}/fields` | Read each field, its source and its reset value |
| `PATCH /v1/admin/metadata/{id}/fields` | Save fields, or reset them with `null` |
| `GET /v1/admin/metadata/{id}/artwork` | List the known pictures and the current choices |
| `PUT /v1/admin/metadata/{id}/artwork/{slot}` | Choose a listed picture with `{"picture":"<id>"}` |
| `POST /v1/admin/metadata/{id}/artwork/{slot}/upload` | Upload a picture as the request body |
| `DELETE /v1/admin/metadata/{id}/artwork/{slot}` | Remove the chosen or uploaded picture |

Save fields with a body like this example:

```json
{"fields":{"sort_title":"Matrix 1","genres":["Action"],"tagline":null}}
```

The answer is the same as the field read:

```json
{"id":"…","kind":"movie","revision":"2026-12-22T08:27:31Z","fields":[
  {"name":"genres","value":["Action"],"edited":true,"source":"edit","provider":null,"reset_value":["Drama"]}
]}
```

`source` is `edit`, `provider`, `nfo`, `file` or `none`.

| Kind | Fields |
| --- | --- |
| Movie, series | `title`, `sort_title`, `original_title`, `original_language`, `year`, `release_date`, `overview`, `tagline`, `content_rating`, `genres`, `keywords` |
| Season | `title`, `sort_title`, `year`, `release_date`, `overview` |
| Episode | `title`, `sort_title`, `original_title`, `release_date`, `overview`, `content_rating` |
| Artist | `title`, `sort_title`, `overview`, `genres` |
| Album | `title`, `sort_title`, `year`, `release_date`, `overview`, `genres`, `album_type`, `label` |
| Track | `title`, `sort_title`, `genres` |

`album_type` accepts `Album`, `Single`, `EP`, `Broadcast` or `Other`. `release_date` uses `YYYY-MM-DD`.

The artwork list has this form:

```json
{"slots":[{"slot":"poster","state":"upload","url":"/v1/items/…/artwork/poster?w=480&v=578e4f5ee505"}],
 "pictures":[{"id":"a1","slot":"poster","source":"tmdb","language":"en","width":1000,"height":1500,
   "preview":"https://image.tmdb.org/t/p/w342/abc.jpg","selected":false}]}
```

Slots are `poster`, `backdrop` and `logo` for movies, series and artists. Seasons, albums and tracks have `poster`.
Episodes have `still`. Album covers and artist pictures use `poster`.

An upload accepts JPEG, PNG or WebP, up to 15 MiB, 8000 pixels per side and 40 million pixels.
The server decodes the picture, writes it again as WebP without metadata and keeps it in `HEYA_DATA_DIR/uploads`.
It never writes beside the media files.

The server keeps edits in `entity_overrides`. It moves the replaced detail rows to `<key>_source` in `entities_details`, so a reset restores them.

## Defaults

Activity, jobs, runs, scans, metadata, and issues accept `offset` and `limit`.
The default limit is 50 and the maximum is 200.
For activity, jobs, runs, and scans, use `before` to read older records during ongoing writes.
Do not combine a positive offset with a cursor.
Set `include_total=true` to receive the filtered count before paging in `X-Total-Count`.
Counts and page contents can change between reads.
The activity and scan history retention period is 30 days.
River manages its own job retention.
The server does not expose raw job arguments, credentials, or stack traces in the administration API.

## Failure modes

HTTP 401 on a protected route requires sign-in.
Sign-in failures use `invalid_credentials` for an unknown account, wrong password, or disabled account.
HTTP 403 indicates insufficient privileges or a directory outside the allowed roots.
HTTP 400 with `music_library_required` or `episode_library_required` means the library cannot run this analysis.
HTTP 400 with `smb_server_unknown` means no saved SMB server matches the library URL.
HTTP 502 with an `smb_` code means the SMB server refused or did not answer. See [SMB servers](smb-servers.md#failure-modes).
Failed sign-ins count per account and per address. After 10 for an account or 20 for an address, sign-in answers HTTP 429 with `too_many_attempts`.
One failure stops counting every 30 seconds for an account and every 15 seconds for an address. A correct password clears the account's count.
HTTP 429 with `busy` can occur during sign-in, user creation, or password reset.
Retry after a short delay.
HTTP 409 indicates a conflicting action, such as a duplicate task or an outdated candidate selection.
Refresh the affected record before retrying.
A library scan with `root_offline` requires the storage path to become available first.

## Source

- [Admin routes](../src/http/admin/mod.rs)
- [Process heartbeats](../src/runtime.rs)
- [Administration schema](../migrations/0001_heya.sql)
- [End-to-end tests](../tests/service/admin.rs)

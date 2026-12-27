# Server administration

Use the administration API to monitor the server and manage libraries, work queues, metadata, accounts, and sessions.
The [OpenAPI document](http://127.0.0.1:3070/openapi.json) defines the request and response types.

## Contract

Create the first administrator from the Heya project root.

```sh
make cli ARGS='user add owner --admin'
```

The password prompt hides input.
A name has 1 to 100 characters, no spaces at the ends and no control characters. The audit list shows account commands as done at the command line.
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
| `GET /playback` | What plays now or is paused: chosen streams, conversion decisions, devices, bytes, seeks, and errors |
| `POST /playback/{id}/commands` | [Pause, resume, or message](subtitles-and-events.md#administrator-commands) the player of a session |
| `DELETE /playback/{id}` | Stop a [playback session](playback.md), revoke its ticket, and stop a player that has its title open |
| `GET /sonic` | Music library coverage, processing time, and the last worker's measured inference providers |
| `GET /activity?before=ID&limit=50` | Earlier actions, scans, and scheduled work. Show `subject_name` when present. Keep `subject` as the identifier. |
| `GET /scans?active=true` | Current stage, file count, and processed count per running scan |
| `GET /jobs?state=running` | Current River jobs, attempts, queue names, and related libraries or tasks |

A playback is in `GET /playback` while its app was heard in the last 30 seconds. An app of ours reports every 10 to 15 seconds. When it is paused, its open WebSocket is enough. A paused Jellyfin app stays for 5 minutes, and an app that reports nothing counts while it reads. A device shows only the title that it opened last. The ticket stays valid after that, so an app that wakes up plays on and is in the list again.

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
`sign_ins.recent` lists the last 50 refusals with the address and the device name. `username` is null when no account has the typed name.
Behind a proxy that is not [trusted](#home-networks-and-trusted-proxies) every address is the proxy's.

### Home networks and trusted proxies

`GET /network` shows which networks are home and which proxies the server believes. `PUT /network` sets both lists whole, with the `revision` of the last answer.

- `home` empty means the private ranges, `100.64.0.0/10` as Tailscale uses it, and the IPv6 networks of the server itself.
- `proxies` empty means that no forwarding header counts. Name your reverse proxy here, or everybody behind it shares one address and one limit on failed sign-ins.
- The server reads `X-Forwarded-For` from the right and stops at the first address that is no trusted proxy.
- A request with forwarding headers from another address does not count as home. `ignored_proxy` names the last such sender.
- `you` shows how the server sees your own request. Check it after a change.

Trust only addresses that a client cannot use itself. Whoever sends from one can name any address.

### Addresses of the server

`GET /network/addresses` shows the addresses that the server finds itself, and your own ones. `PUT /network/addresses` sets your own ones whole.

- Each address has a `place`. Use `home` for one that only the home networks reach, and `outside` for the others.
- Clients get the list after they sign in, with the best address for where they are first.
- In a container the server finds no address that others can use. `container` is then true. Add the address that you type in the client.
- A client moves to another address only after the server there proves that it is the same one.
- `POST /network/reach` with a `port` asks heya.media whether that port of your public address leads to this server. heya.media learns the address and the port, and stores neither.
- The ID and the key of the server come from `keys` in `HEYA_DATA_DIR`. Back it up. With a new key, clients see another server.

### HTTPS

`PUT /network/certificate` takes your certificate and its key as PEM text. The server then answers HTTPS and HTTP at the same port.

- Send the whole chain, your own certificate first.
- A new certificate counts from the next connection on. A restart is not needed.
- The server does not renew this certificate. Send the new files before `until`.
- The key is stored encrypted with the key in `HEYA_DATA_DIR`. `problem` is `key_lost` when that one is missing.

`PUT /network/domain` gets the certificate from Let's Encrypt instead, and renews it.

- Port 443 of the name must lead to the port of this server.
- The order runs in the background. `ready` or `problem` tells how it went, and `detail` has the words of Let's Encrypt.
- After a failure the server tries again after 15 minutes, one hour, six hours, and then once a day.
- Your own certificate goes before this one for as long as it is valid. From 14 days before the certificate in use ends, the dashboard says so.

`PUT /network/domain/cloudflare` lets the server look after the domain at Cloudflare. No port has to be open for the certificate then.

- The token needs **Zone Read** and **DNS Edit** for one zone. The server refuses a token that opens more.
- The domain follows your public address, which the server checks every five minutes.
- The server changes only its own records. `name_taken` names the other ones, and `take_over` deletes them.
- `home_address` makes `home.<domain>` lead to the server inside your home. Some routers drop such answers.
- Leave `proxied` off for films and series: the terms of Cloudflare do not allow video through its free proxy.

#### Require HTTPS

`PUT /network/secure` takes `secure`, the rule for everybody outside the home networks. At home, HTTP always works.

| Value | Effect |
| --- | --- |
| `off` | HTTP works from everywhere. This is the default. |
| `preferred` | A browser moves to the `https` address of the same name, when an administrator added one. |
| `required` | A browser moves in the same way. Every other request over HTTP gets `403` with `https_required`. |

- `required` needs a certificate or a trusted proxy (`https_missing`).
- Your own request must get through with the new rule (`you_use_http`).
- In the answer of `GET`, `possible` says whether the server has a certificate or a trusted proxy. `you` says whether your request would get through.

#### Port at the router

`PUT /network/router` takes `enabled` and `outside_port`, which is 443 or from 1024 to 65535. The server then asks the router with PCP, NAT-PMP or UPnP.

- It needs a certificate, `required` as the rule above, and administrator passwords that nobody would guess. `missing` names what is not right, and the answer to a change is then `not_ready`.
- `inside_address` and `inside_port` say where the router sends the connections. Null means the address and port that the server finds.
- The work runs in the background. Read again until `open` or `problem` is set.
- When something in `missing` stops being right later, the server closes the port.

### Restart

`POST /v1/admin/restart` stops running work and starts the serving process again with the same arguments. It returns HTTP `202` before the process stops.
Open requests get up to 10 seconds to finish. On Unix the process keeps its ID, so a service manager or container sees no exit.
Separate worker and cron processes keep running.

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

### Log level

An administrator can change how much Heya logs while the server runs. Nothing is stored.
The log names a database statement as slow, at the level `warn`, when it takes 5 seconds or longer.

| Request | Result |
| --- | --- |
| `GET /v1/admin/log-level` | Returns `level` and `overridden` |
| `PUT /v1/admin/log-level` | With `{"level":"debug"}`, changes the level. With `{"level":null}`, returns to the configured level. |

The levels are `error`, `warn`, `info`, `debug` and `trace`. `level` is `null` when the configuration turns logging off.
`overridden` is `true` after an administrator chooses a level. The change appears in the activity list as `logging.configured`.

The level applies to Heya's own modules. Libraries keep their configured levels.
A `RUST_LOG` entry for one Heya module, such as `heya::scrobble=trace`, still applies.

The change covers the process that answers the request. With `serve --worker --cron`, that includes the worker and the scheduler.
Separate `worker` and `cron` processes keep their configured level. A restart returns to the configured level.

### Support bundle

`GET /v1/admin/support-bundle` returns a zip file for a support request.

| File | Content |
| --- | --- |
| `README.txt` | List of the files and the privacy limits |
| `report.json` | Version, build profile, system, the [diagnostics](#diagnostics) report and up to 100 server processes |
| `settings.json` | Server and engine settings, schedules, work windows, log level, whether Last.fm has a key |
| `libraries.json` | Library ID, name, kind, settings, and counts of folders, files, bytes and items |
| `jobs.json` | Queues, job counts by queue, kind and state, and scheduled task results |
| `database.json` | Database size, cache hit rate, largest tables and the last vacuum |
| `log.txt` | Up to 2,000 recent log lines of the serving process, oldest first |

`settings.json` also names which of the main `HEYA_*` variables and `RUST_LOG` are set, without values.
Job arguments, job errors, accounts, sessions and library folders are not included.

The server redacts `log.txt` and library names. It removes these values:

- Values of environment variables that name a token, secret, password, API key or database URL
- Database URLs, user names and passwords in other URLs, and URL query strings
- Values of fields such as `token`, `password`, `ticket`, `session` and `authorization`
- Email addresses and long words that look like keys

Redaction matches patterns, so it can miss an unusual secret. The log can contain file paths, media titles,
host and share names and account names. Read the bundle before you share it.

A separate worker or scheduler process keeps its own log, which the bundle does not include.

### Libraries

| Request | Behavior |
| --- | --- |
| `GET /roots` | Returns the directories approved for remote registration |
| `GET /folders` | Lists folders to [choose a library path](#folder-picker) |
| `GET /libraries` | Lists registered paths, `storage`, `smb_server_id`, settings, last successful reports, latest attempts, item counts, missing files, and indexed bytes |
| `POST /libraries` | Registers a directory using `name`, `kind`, and `root_path`. The root is an absolute directory or an SMB URL. |
| `PATCH /libraries/{id}` | Changes the supplied `name`, `scheduled`, `enrich`, `metadata_refresh_days`, and `detect_markers` fields |
| `DELETE /libraries/{id}` | Removes the local library index, grants, item edits, playback links, and progress. Files stay on disk. |
| `POST /libraries/{id}/markers` | Queues [intro and credit detection](playback.md#skip-markers) for TV or anime |
| `POST /libraries/{id}/metadata/refresh` | Queues conditional checks of matched records in this library |
| `POST /libraries/{id}/scans` | Accepts `{}` or optional `reprobe` and `verify` booleans. Returns a River job ID. |
| `POST /libraries/{id}/sonic` | Queue missing [audio analyses](sonic.md). Send `{}` or optional `scheduled` and `retry` booleans. |
| `GET /libraries/{id}/issues` | Lists relative paths with missing files, unresolved names, or inspection errors. Accepts `limit` and `offset`. |
| `POST /trash/preview` | Shows which files a removal would move, with `items`, `files` or both. Tells the plays, marks and playlists of each title. Changes nothing. |
| `POST /trash` | Moves the files into the [trash](library.md#trash). Needs `count` and `size_bytes` of the preview. Other numbers return HTTP 409 with `list_changed`. |
| `GET /trash` | Lists the removals with their folders, newest first. Accepts `limit` and `offset`. |
| `POST /trash/delete/preview` | Shows what would be deleted for good. Accepts `removals` or `older_than_days`. Changes nothing. |
| `POST /trash/delete` | Deletes the files of `removals` from the trash for good. Needs `count` and `size_bytes` of the preview. Other numbers give `list_changed`. |
| `POST /trash/{id}/restore` | Moves the files of a removal back and scans their folders. Files whose place is taken stay and are listed in `failed`. |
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
A share does not report changes, so an SMB library can use `watch` only when one of its folders has a `local_path`.
Otherwise the request returns HTTP 409 with `network_watch_unsupported`.
Heya watches the local folder while it is proven to be the scanned one. When the proof fails, the watch stops and its status is `failed` with the reason `local_not_used`.
A change in a share scans only the top folders that changed. Files that Heya saved beside the media start no scan.
Scheduled scans find what changed while nothing was watched.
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

### Folder picker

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

### A local path for a share

A folder on a share can also have a local path, where this computer reaches the same files, for example through a mount. The share address stays the identity of the folder. Heya lists and reads the local path only when it finds saved files there unchanged, at the same place and with the same file number, size and time. Otherwise it reads the share and says why in the folder's settings. It checks again at the start and end of a scan and every five minutes. When the disk also shows the very numbers that the share gave for those files, it answers for everything: a file that is new or changed is read there, and one that it lacks is gone. This is so for Samba on the same computer. On other mounts the share is asked for what is new, changed or missing. Links are always asked at the share. Empty the field to read the share again. With `HEYA_LIBRARY_ROOTS` set, the local path must be inside those folders too.

A local listing stops after 15 seconds and a starting point check after three.
A call to a sleeping network mount can stay blocked after the response. Heya allows 16 such calls at a time.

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

### Automatic skip markers

Set `detect_markers` with `PATCH /libraries/{id}` for a TV or anime library. It is off by default.
Another kind of library returns HTTP 400 with `episode_library_required`. `GET /libraries` returns the value.

The worker checks every 30 seconds for seasons with a new or changed episode.
It queues one job per season, and at most 16 such jobs at a time.
A season needs two episodes. The server records each file that detection has read, so it is not read again.
A failed season is queued again after River removes the failed job, or when its files change.
Turning the setting off removes the jobs that wait.
The `skip_markers` [work window](#work-windows) applies to these jobs.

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

Background work runs at a lower priority than playback. This applies to the programs that it starts, such as FFmpeg, and to its own calculations.

The server also limits how many of these programs run at once. The limit starts at the number of processor cores.

- While somebody plays, two programs run.
- For 15 seconds after somebody opened a view, a list or a search, two programs run. Pictures and the reports of players do not count.
- While the disks or the processor are busy, the limit falls by one every three seconds, to two at least. When they are calm, it rises again. Only Linux reports this load. It includes other programs, so the server also gives way to them.

A program that already runs continues. After playback or a visit, the limit returns to what it was.

### Work windows

A work window limits one kind of background work to a daily time span. No kind has a window by default.

| Request | Behavior |
| --- | --- |
| `GET /work-windows` | Returns `now`, `utc_offset_minutes` and one entry in `kinds` per kind of work |
| `PUT /work-windows/{kind}` | Accepts `{"start":"01:00","end":"02:00"}`. Returns the same object as the read. |
| `DELETE /work-windows/{kind}` | Removes the window. Returns the same object as the read. |

| Kind | Queue | Work that waits outside the window |
| --- | --- | --- |
| `library_scans` | `library` | Scheduled scans and scans after a folder change |
| `maintenance` | `maintenance` | Scheduled tasks |
| `music_analysis` | `sonic` | Scheduled audio analysis |
| `skip_markers` | `markers` | Automatic intro and credit detection |
| `audio_preparation` | `audio_preparation` | Loudness and fingerprints |
| `video_preparation` | `video_preparation` | Seek indexes and previews |
| `artwork` | `artwork` | Artwork warming |
| `saving` | `beside` | Saving pictures and NFO files beside the media |

Times are the server's local time as `HH:MM`. The window includes `start` and excludes `end`.
If `end` is earlier than `start`, the window crosses midnight.
If the clock shows a time twice, the server uses the first one.
If the clock skips a time, the server moves it forward by the skipped span.
Equal or malformed times return HTTP 400 with `invalid_input`. An unknown kind returns HTTP 404.

Each entry has these fields:

- `kind` and `queue`.
- `window`, which is null without a window.
- `open`, `opens_at` and `closes_at`. Both times are the next ones after `now`, in UTC.
- `paused`, `waiting` and `running`. These count the whole queue.

Outside its window, a job stays queued. A running job finishes, and no new one starts.
A scan that started inside its window also inspects its files after the window closes.

Work that a person asks for never waits. This includes these cases:

- A file that someone plays.
- A scan, analysis, detection or preview request from the administration API or command line.
- A scheduled task that you run by hand, and the work that it queues.
- A retry of a job.

Metadata lookups take no window.

A worker checks the window when it takes a job. Held jobs start within about 10 seconds of an opening.
Run the scheduler with `--cron` or the `cron` role for this.
A queue that you paused stays paused inside its window.

The server keeps each window in a `config` row without an account, such as `window_artwork` with `01:00-02:00`.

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
| `PATCH /users/{id}` | Accepts `admin`, `enabled`, `password`, `library_ids`, `all_libraries`, `streaming`, `permissions`, `age` and `clears_limits`. An explicit list replaces all grants. |
| `DELETE /users/{id}` | Deletes another account, grants, sessions, tickets and saved progress |
| `GET /sessions` | Lists unexpired sign-ins and API tokens. `api_token` marks a token. |
| `DELETE /sessions/{id}` | Revokes one sign-in or API token and its file tickets |

A role change, password reset, or account disablement revokes existing sessions and [API tokens](profile.md#api-tokens).
These routes require a password sign-in.
An administrator cannot delete, disable, or demote their own account through HTTP.

#### Libraries

Set `all_libraries` to `true` to grant every library, including libraries that you add later.
Sending `library_ids` turns it off.

#### Permissions

`permissions` replaces all of them. An administrator has all of them, and `may_download` cannot be turned off for one.

| Field | Default | What it allows |
| --- | --- | --- |
| `may_download` | On | Download files and keep songs on a device. Reading a book is not a download |
| `may_edit_metadata` | Off | Correct the fields and pictures of items in libraries that the account can open |
| `may_see_activity` | Off | See what plays now from those libraries, and pick from titles that nobody has started |
| `may_translate` | On | Have lyrics translated. See [translated lyrics](client.md#translated-lyrics) |
| `may_fetch_subtitles` | On | Download [subtitles from online](subtitles-and-events.md#subtitle-lookup) |
| `may_share_playing` | On without an age limit | Show others outside this server what it plays, as in Discord. A new age limit turns it off until an administrator turns it on. Left out of `permissions`, it stays as it is |
| `may_use_ai` | Off | Use the features that ask an [AI provider](#ai-provider), which cost money. Left out of `permissions`, it stays as it is |
| `may_use_mcp` | On | Let [AI apps](ai-apps.md) use the server as this account. Left out of `permissions`, it stays as it is |

The server has no connection to Discord. It reports `may_share_playing`, and the client keeps to it.

| Error | Meaning |
| --- | --- |
| `download_not_allowed` | The account may not download |
| `edit_not_allowed` | The account may not edit metadata |
| `activity_not_allowed` | The account may not see what others play or have started |

Matching by hand, review queues and playback commands stay with administrators.

#### Age limit

`age` replaces the limit of an account: `{"max_age": 12, "show_unrated": false}`.
`max_age` is 0 to 21. Null removes the limit. `show_unrated` also lets through titles without a known rating.

The limit applies to films, shows, seasons and episodes. Music and books carry no rating.
A title above the limit is left out of every list and count, and asking for it gives the same 404 as a title that does not exist.
Heya knows no rating for titles that are not in a library.
With `show_unrated` on, such a title can be named in related titles, a person's known work and a collection; with it off, it is left out.
A title in a library that the account cannot open counts with its rating, and the highest rating of its copies counts.
A related title is matched by its catalog record, and also by its TMDB, IMDb, TVDB and similar numbers.
Details saved before 24 December 2026 hold the record only, until the title's details are written again. There is no latest date for that, because scheduled refresh is off unless a library sets it.
Files that belong to no title of their own, such as trailers, follow the titles of their folder.

The age of a title comes from a hand edit, then from the rating of the country chosen at `/v1/admin/age-ratings`, then from the strictest known rating of any country.

| Error | Meaning |
| --- | --- |
| `admin_limit` | An administrator cannot have a limit |
| `age_excludes_editing` | A limit and `may_edit_metadata` exclude each other, because editing shows every title |

A stricter limit ends the running streams of the account.

#### Streaming limits

`streaming` replaces all five limits of an account. A null value means no limit.

| Field | Limit |
| --- | --- |
| `max_video_height` | Picture height, 144 to 8640 |
| `max_video_kbps` | Video bitrate, 500 to 200000 |
| `max_music_kbps` | Music bitrate, 128 to 10000 |
| `may_convert_video` | Whether the server may convert video for the account |
| `max_streams` | Sign-ins that can play at the same time, 1 to 100 |

The server picks a permitted version or converts the file. If neither is possible, it refuses the request.

| Error | Meaning |
| --- | --- |
| `quality_not_allowed` | The file is over a limit and no permitted copy exists |
| `conversion_not_allowed` | The file needs a video conversion that the account cannot have |
| `stream_limit` | Too many other sign-ins are playing |

- A stricter limit ends the running streams of the account. A raised limit does not.
- A sign-in never counts against itself. A stream that reads nothing for 60 seconds stops counting.
- Books are not limited.
- An administrator cannot have limits (`admin_limit`). To make an account with limits an administrator, send `clears_limits: true`. Without it, the request is refused with `clears_limits`.
- On the command line, `heya user promote NAME --clear-limits` does the same.

#### Limits outside the home networks

`GET` and `PUT /v1/admin/stream-limits` hold the limits of the server for players outside the [home networks](#home-networks-and-trusted-proxies), and for long pauses.

| Field | Content |
| --- | --- |
| `outside.max_streams` | Players of one account at the same time, 1 to 100 |
| `outside.max_video_height`, `max_video_kbps`, `max_music_kbps` | The best quality, with the ranges of `streaming` |
| `pause_minutes` | End a film or episode that has been paused for this long, 5 to 1440. Music never ends |

Null is no limit, and that is the default of each.

`outside` in the change of an account replaces its own four values. Null is what the server has, and 0 is no limit.
The limits in `streaming` hold everywhere. Outside, the stricter one counts. Administrators have no limits (`admin_limit`).

- A player at home does not count against the players outside, but against `max_streams` in `streaming`.
- A stricter limit ends what plays outside, unless the account has its own value. What plays at home goes on.
- A player that leaves home keeps its quality until its next title.
- The refusals are the same as for the streaming limits.
- A video that was paused too long ends with `playback_ended` and the reason `paused_too_long`.

### Last.fm API key

Last.fm needs an API key and secret for each server. Create an API account at Last.fm and enter both values.

| Request | Behavior |
| --- | --- |
| `GET /v1/admin/lastfm` | Returns `{"configured": true}` or `false` |
| `PUT /v1/admin/lastfm` | Stores `api_key` and `secret` |
| `DELETE /v1/admin/lastfm` | Forgets both. Returns HTTP 204. |

The server seals both values and never returns them. The audit log records the change without them.
Accounts then [connect their own profiles](profile.md#lastfm). Without the key, their listens wait.

### AI provider

Some features ask OpenAI, or another provider with the same Responses interface. They are off until an administrator turns them on.

| Request | Behavior |
| --- | --- |
| `GET /v1/admin/ai` | Returns the address, the state, the limit, what was used, and the model and prices of each task |
| `PUT /v1/admin/ai` | Sets `on`, `address`, `cents_per_month` and `tasks`. A task has `name`, `model` and `on` |
| `PUT /v1/admin/ai/key` | Stores `key` |
| `DELETE /v1/admin/ai/key` | Forgets the key. Returns HTTP 204 |
| `GET /v1/admin/ai/models` | Returns the models that can be chosen for each task. `?again=true` asks the provider again, at most every ten seconds |
| `POST /v1/admin/ai/test` | Asks one short question. With `task`, the model of that task makes something small. `model` and `prices` try another one before it is saved |

The server seals the key and never returns it. The key belongs to its address: another address forgets it.
The address needs HTTPS. A machine of the home network can use HTTP, and needs no key.

`cents_per_month` is a limit for all accounts together, 500 at first. 0 allows nothing. A month begins on the first day in UTC.
The server counts the most that a request can cost before it sends it, and takes off afterwards what it did not cost.
A request that broke off stays counted in full, because the provider does not say what it charges.
When a person stops an answer, the server reads it to its end without showing it, so that the real cost is counted.
A model that speaks live is paid by the time: `minute_cents` is its price for a minute. When it breaks off, the time until then counts.
A model whose prices Heya doesn't know needs them, in cents for a million tokens, or as `minute_cents`. Without them no limit holds, and the server answers HTTP 400.

The list of models comes from the provider and is kept for a day, or until the address or the key changes. It costs nothing.
Each task gets the models that can do it. `group` is `fits` for those that Heya knows to do it well, and `other` for the rest. `mark` is `recommended`, `best` or `cheapest`.
`gone` says that the provider doesn't list the chosen model. The server keeps asking for it. `ends_on` is the day on which the provider shuts a model down.
`listed` is false when the provider names no models. `problem` says why it didn't answer, and the last list stays.

`host_voices` holds the voice of the radio host for each character: `voice`, or null, and `suggested`, which speaks then. `PUT` takes any name that the provider knows, null goes back to the suggestion, and characters that are left out stay.
`voice_list` of `GET /v1/admin/ai/models` holds the voices that Heya knows for the model of the host, with those of the key first. A person can choose another one in [the radio host](assistant.md#the-radio-host).

A test returns `result` and what it cost in `cents`. It counts for the limit. `no_tools` means that the model answers, but doesn't use the tools that the assistant needs.

An administrator allows it for each account with `may_use_ai`. The account has a switch of its own:

| Request | Behavior |
| --- | --- |
| `GET /v1/account/ai` | Returns `on`, `may_use_history`, the state: `ready` or why not, and `tasks`: what the server can be asked for |
| `PUT /v1/account/ai` | Sets `on` and `may_use_history`. A personal token cannot do that |

`may_use_history` is off at first. Without it nothing that the account played or watched is sent.

The tasks are `assistant`, `titles`, `tonight`, `recap`, `covers`, `host`, `host_words` and `tidy`. The radio host needs both of its tasks: `host` is its voice and `host_words` writes what it says. [Assistant](assistant.md) describes them, but `tidy`, which [suggests matches](#let-a-model-look-at-what-is-left) to administrators. Each one can be turned off by itself.
`needs` of a task and `makes` of a listed model are `text`, `pictures` or `speech`. They have to be the same, or the server answers HTTP 400.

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

The editor walks a library with `GET /v1/admin/libraries/{id}/metadata/tree`:
the top without `parent`, then the items below one, a page at a time. Seasons,
episodes and songs come by their numbers, specials last, and albums by year and
title. `GET /v1/admin/metadata/{id}/path` names an item and the items above it,
and gives its row as the tree shows it.

`GET /v1/admin/libraries/{id}/metadata/search` finds items of every level: by
`q`, a part of the name, by `state`, `edited` and `missing_picture`, or by both.
Each row names the items above it. With `count=true` the answer has `total`,
left out when counting takes more than 200 ms.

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

### Matching by hand

| Route | Purpose |
| --- | --- |
| `GET /v1/admin/libraries/{id}/review` | List the review items with their files and candidates |
| `POST /v1/admin/libraries/{id}/review/approve` | Accept the items that have one candidate |
| `POST /v1/admin/libraries/{id}/review/select` | Accept the chosen candidates of up to 200 items |
| `POST /v1/admin/files/{id}/sample` | Make 30 seconds of a file to listen to |
| `GET /v1/admin/libraries/{id}/files` | List unrecognized or assigned files |
| `GET /v1/admin/libraries/{id}/files/matches?q=` | Search movies, series or albums |
| `GET /v1/admin/libraries/{id}/files/matches/{record}/parts` | List seasons, episodes, editions or songs |
| `POST /v1/admin/libraries/{id}/files/assign` | Assign files |
| `POST /v1/admin/libraries/{id}/files/unassign` | Undo assignments |

Assigning works in movie, TV, anime and music libraries.

A sample begins about a third into the file, and works for a file without a title too.
The answer has a `url` that a player can open for 10 minutes without another sign-in. It sends AAC.
Listening to it is no playback: it leaves no session or history and counts as no play.
A file without sound returns `409` with `no_sound`.

#### Review rows

Each row also has these fields:

| Field | Content |
| --- | --- |
| `path` | The file, for an item with one file |
| `folder`, `files` | The folder that holds the files of the item, and their number |
| `file_id` | The first of these files, to make a sample of it |
| `parsed` | `title`, `year`, `season`, `episodes`, `absolute`, `disc`, `track` |
| `reason_text` | The reason in words |
| `candidates` | The choices of an item that waits for a selection |
| `candidates_pending` | The candidates are still being read. Ask again. |

```json
{"choice":"…","provider_id":"…","kind":"movie","title":"Primer","year":2004,"artist":null,"note":null,
 "poster":"https://image.tmdb.org/t/p/w342/abc.jpg","runtime_minutes":77,"sure":false,"details_pending":false,
 "why":["The title is the same.","There is no year to compare.",
        "The runtime agrees: 77 minutes.","3 candidates have this title."]}
```

Send `choice` to `POST /v1/admin/metadata/{id}/select`.
Poster, year, runtime and `note` come from the record. `note` tells candidates of one name apart, such as the type, country and disambiguation. Artists have no year.
The list does not wait for candidates that are still being read. A candidate with `details_pending` still misses details, and a row with `candidates_pending` misses its candidates. Ask again after a few seconds.
A song candidate has the first album that it is on as `album`, and `duration_ms` beside `duration_here_ms`.
The `poster` of a music candidate is an address that answers 404 when nobody has the cover.
With `songs=true`, an album candidate has an `edition`: the one nearest to the files here, with the title and length of each song. `here` marks a song that a file has with this title and length.
Like the other details, the songs follow in a later answer.

#### Approve in bulk

An item is accepted when it has one candidate and that candidate agrees:

- The titles agree. Case, punctuation, width and accents are ignored. Bracketed remix and edition words must agree.
- For albums and songs, the artist agrees when both sides name one. Other scripts that the service lists as aliases count.
- For movies and series, the years differ by one at most.

All fields are optional. Use `dry_run` to see the count before you accept.

```json
{"kind":"movie","ids":["…"],"dry_run":true,"limit":100,"after":"…"}
```

One request examines at most 200 items. Send `next` as `after` while `remaining` is more than zero.
Dismissed items are not examined.

```json
{"dry_run":true,
 "accepted":[{"id":"…","title":"Synecdoche, New York","artist":null,"year":2008,
              "candidate":"Synecdoche, New York","candidate_year":2008,"candidate_artist":null}],
 "skipped":[{"id":"…","title":"Heat","reason":"several_candidates"}],
 "remaining":0,"next":null}
```

The reasons are `no_candidates`, `several_candidates`, `kind_mismatch`, `title_differs`, `artist_differs`, `year_differs`, `candidates_unavailable` and `review_changed`.

#### Assign files

1. List the files with `?state=unrecognized`, which is the default. `assigned` and `all` also work, with `q` for a part of the path.
   To correct a recognized file, use `?state=all&item_id=ITEM`.
2. Choose the target. Use `item_id` for a movie, series or album that the library has.
   For any other, search with `?q=`, with `year` or `artist` to narrow it, and use `provider_id`.
3. Send the assignment. Episodes need `season` and `episodes`. Songs need `track`, and `disc` when it is not 1.

A file row and a search result look like these examples:

```json
{"total":1,"files":[{"file_id":"…","path":"stuff/pilot.mkv","folder":"stuff","size_bytes":19413,
  "duration_ms":630000,"reason":"unrecognized_name",
  "reason_text":"Heya could not tell what this file is from its name or tags.","assigned":false,
  "parsed":{"title":null,"year":null,"season":null,"episodes":[],"absolute":null,"disc":null,"track":null},
  "items":[{"id":"…","kind":"episode","label":"Fringe · S1 E1 · Pilot"}]}]}
```

```json
[{"provider_id":"…","kind":"tv","title":"Fringe","year":2008,"artist":null,
  "poster":"https://image.tmdb.org/t/p/w342/abc.jpg","runtime_minutes":null,"item_id":null}]
```

A search answers within five seconds with what it has by then. The list can be empty or short.

The parts of a series are its seasons, and the parts of a season are its episodes. An album has editions, and an edition has songs.

```json
[{"kind":"episode","provider_id":"…","title":"Pilot","season":1,"disc":null,"number":1,
  "date":"2008-09-09","duration_ms":4920000}]
```

Send at most 200 files. `target.artist` replaces the album artist of a new album.
`title`, `track_artist` and `part` are optional for each file.

```json
{"target":{"provider_id":"…"},"files":[{"file_id":"…","season":1,"episodes":[1]}]}
```

```json
{"files":[{"file_id":"…","item_id":"…"}],"match_queued":true}
```

`match_queued` shows that the server queued the picked record for an item that did not have it.
The request returns `409` with `file_unavailable`, `wrong_record_kind` or `record_pending`. Retry `record_pending` after a moment.

Unassign takes `{"file_ids":["…"]}` and returns the files that had an assignment in the same form.
Watch state follows the catalog rules for files that move between items.

### Season numbering

A file can sit on the wrong episode although its name has an episode number. These routes show such seasons and move the files. Nothing moves until you send a move.

| Route | Purpose |
| --- | --- |
| `GET /v1/admin/libraries/{id}/seasons/review?offset=&limit=` | List the seasons with doubtful files, in TV and anime libraries |
| `GET /v1/admin/seasons/{season_id}/numbering` | Compare each file of a season with the evidence |
| `POST /v1/admin/seasons/{season_id}/numbering` | Move files to other episodes |
| `POST /v1/admin/seasons/{season_id}/numbering/undo` | Undo the latest move made from the season |
| `POST /v1/admin/seasons/{season_id}/numbering/keep` | Keep the numbering until the files change |

#### Evidence

A title inside the video that names the current episode clears the file. The title in the NFO file is information only. It can be a copy of our own record.

| `evidence` | Meaning |
| --- | --- |
| `both` | The title inside the video and an NFO ID name the same other episode |
| `video_title` | Only the title inside the video names another episode |
| `id` | Only an NFO ID names another episode |

Only `both` is certain enough to select in advance.
Files that a person assigned are not doubted.

#### Review list

The list orders seasons by their number of `both` files, then `video_title`, then `id`.
The server compares a library only when an administrator opens its list, one library at a time.
It keeps the answer in memory until the files or episodes of the library change, and reads at most every 30 seconds.
`pending` means that the comparison still runs. The counts can be empty, old or incomplete. Ask again after a few seconds.
The list and the season views count the same files.

An NFO TVDB ID that no stored episode holds is read from the TVDB list of the provider, by its title.
The list reads these only for the seasons that stored data doubts.

```json
{"pending":false,"total":80,"seasons":[{"series_id":"…","series_title":"The Ren & Stimpy Show","season_id":"…",
  "season_number":1,"season_title":"Season 1","poster":"…","disagreeing":10,"both_files":9,
  "video_title_files":0,"id_files":1,"files":12,
  "reason":"10 of 12 files disagree. For example: The title in the video and the ID both say that …"}]}
```

#### One season

Each file has its current episodes, the proposed episodes, and the titles from the video and the NFO file.
`proposed` is empty when the evidence does not point to one place.
A proposed episode without `id` has no entry in the library yet.
`pending` means that the metadata service had not answered everything. Ask again.

```json
{"season_id":"…","series_title":"The Grand Tour","season_number":3,"pending":false,"kept":false,
 "undo_files":null,
 "files":[{"file_id":"…","file_name":"….mkv","duration_ms":4903968,"assigned":false,"disagrees":true,
   "reason":"The title in the video says that episode 8 is episode 7, \"Well Aged Scotch\". The ID does not confirm it.",
   "evidence":"video_title","video_title":"The Grand Tour (2016) S03E08 Well-Aged Scotch","nfo_title":"…",
   "ids":{"tvdb":"…"},
   "current":[{"id":"…","season":3,"number":8,"title":"International Buffoons' Vacation","overview":"…",
               "still":"…","duration_ms":4903968,"numbering":null}],
   "proposed":[{"id":"…","season":3,"number":7,"title":"Well Aged Scotch"}]}],
 "episodes":[]}
```

#### Move

Send every file that moves in one request. Swaps and chains are safe. Two files on one episode become versions.

```json
{"dry_run":true,"files":[{"file_id":"…","season":3,"episodes":[9]},{"file_id":"…","season":3,"episodes":[7]}]}
```

```json
{"dry_run":true,
 "files":[{"file_id":"…","from":{"season":3,"episodes":[7]},"to":{"season":3,"episodes":[9]}}],
 "carried":{"progress":1,"plays":0,"list_items":2,"edits":2}}
```

A move is a manual assignment, so a scan keeps it.
Watched state, progress, play history, list entries and hand edits follow the file.
When an episode receives a file but also keeps one, both keep their state together.
A move ends the playback sessions of the moved files.

The request returns `409` with `file_not_in_season`, `nothing_to_move`, `destination_unsupported` or `slot_conflict`.
Undo returns the same form. It returns `409` with `nothing_to_undo`, or `changed_since` when a file has moved again.
Undo of a shared episode restores the progress from before the move.
Keep returns `{"files":14}`.

### Filter and count a review

`GET /v1/admin/libraries/{id}/review` takes `kind` (artist, album, track, movie, series, season, episode, book or audiobook) and `group`.
Each row that waits for a selection has a `group`:

| Group | Meaning |
| --- | --- |
| `clear` | One candidate that agrees. Approval accepts exactly these |
| `one` | One candidate, but something differs |
| `same_name` | Several candidates with the item's title |
| `several` | Several other candidates |
| `none` | No candidates |
| `unread` | The server has not read the candidates yet |

The counts take longer than a page of rows. Send `later=true` to get the rows at once.
If the answer then has `counts_pending`, its `counts` is null. Send the same request with `part=counts` instead of `later=true` to read the counts without rows.
A page that isn't full always has its counts.

`reason_text` says in plain words why the item waits, for example that its matched album lists no song of this length. Show it to the person as it is.
The first entry of `candidates` is the best one, and its `why` lists what agrees and what doesn't.

An NFO file that names another title or year than the file is no question when one of its IDs is that of the matched record. For an episode without such an ID, the same season and episode number is enough.
What remains has a `conflict`: `about` says what differs (movie, series, season, episode, album or artist), and `sides` lists what the file, folder, tags, NFO and Heya say, with title, year, numbers and IDs.
`POST /v1/admin/metadata/{id}/review` takes the decision with the row's `version`. `keep` says that the matched record is right: the row is `matched` with `kept`, until its files or record change. `reject` leaves an item without a match. `reopen` takes back either.

`counts.kinds` counts the rows of the scope and group by kind. `counts.groups` counts the rows of the scope and kind by group. `counts.total` follows the scope, kind and group.
The server sorts waiting items in the background, only while matching leaves the metadata service free places. It never accepts an item by itself.

`POST .../review/select` takes `choices`, each with an item `id` and a candidate's `choice`.
Each entry in `results` has `selected`, `review_changed` or `not_found`. One item that fails doesn't stop the others.

#### Fix it as best you can

| Route | Purpose |
| --- | --- |
| `POST /v1/admin/libraries/{id}/review/fix` | Look at what could be fixed, or fix it |
| `GET /v1/admin/libraries/{id}/review/fix` | Read the newest run |
| `PATCH /v1/admin/libraries/{id}/review/fix` | `pause`, `resume` or `cancel` a `run`, or let a model look at what is left with `ask` and `stop_asking` |

1. Send `{"dry_run":true}`, with a `kind` if you want only albums or songs. This changes nothing. The run goes on after the answer.
2. Read the run until its `state` is `found`. `rules` and `left` have a count for each reason and kind, with up to 20 examples.
3. Show that to the person. Then send `{"dry_run":false,"run":"…"}`. The run takes only what it showed, and leaves out what changed since.
4. Send the `run` as `undo` to the library's `review/undo` to take it back. This works for 30 days. Repeat the call while `remaining` is above zero.

For an album or song, title and artist must agree, or no rule but `only` takes it. The year decides only between equals.

| Rule | What speaks for the record |
| --- | --- |
| `songs` | Every file is a song of one edition, by title and length |
| `length` | The song has the same length. The nearest one is taken. |
| `most_songs` | More than half of the files are songs of one edition, by title and length |
| `song_count` | An edition has as many songs as the album here, and more than one |
| `edition` | The album is matched already and has the title of the record. Only the lengths fit no edition. It keeps its record. |
| `only` | It is the only candidate, and what is known agrees. `review/approve` accepts the same ones. |

| `model` | The AI provider is sure, and the title or the artist agrees |
| `model_likely` | The AI provider finds it likely, or is sure while neither title nor artist agrees |

##### Let a model look at what is left

This needs the [AI provider](#ai-provider) with its task `tidy` turned on. It suggests matches. It doesn't rename a file, and it makes up no titles.

1. When the run is `found`, send `ask`. `to_ask` says how many titles are still to be looked at, and `asked` how many are done. `asking` is true until it ends.
2. `stop_asking` ends it. What was suggested stays. It also ends when the administrator who asked turns AI off or is no administrator any more, and after three answers in a row that nobody can use. When it ends before it is done, `asking` is false and `ai_trouble` has the [code](assistant.md#ask-a-question).
3. Suggestions are in `rules` as `model` and `model_likely`, with up to 200 examples. `why` is what the model says about one.
4. Send the start again with `"dry_run":false`, the `run`, and what to take: `rules` for whole groups, `items` for single titles. Without either, everything is taken except what a model suggested.

A run with suggestions that nobody took goes back to `found`. `undo` takes them back like the others.

The model picks one of the records that the search found, or none. It looks only at titles left with `title_differs`, `artist_differs`, `year_differs`, `several_candidates` or `songs_differ`. A song whose length doesn't fit is never suggested.
The provider gets the title, artist, year, length and songs, the name of one file without its folders, and the candidates.

A run never touches a title that a person chose, rejected or took back, or an album with a file that a person assigned. It doesn't look at titles that no provider knows. A title that changed while the run looked is left alone as `changed`.
Only one run at a time goes on in a library. It gives way to the normal matching.

## Short songs

The list shows songs whose file is much shorter than the matched record: at least 15% and 20 seconds. A song whose title or version differs from the record is left out. The server only lists. It changes no media file.

| Route | Purpose |
| --- | --- |
| `GET /v1/admin/libraries/{id}/short-songs?group=&hidden=&offset=&limit=` | List the songs of a library |
| `PUT /v1/admin/libraries/{id}/short-songs/{file_id}/hidden` | Hide one song |
| `DELETE /v1/admin/libraries/{id}/short-songs/{file_id}/hidden` | Show it again |

A background task reads the last 30 seconds of each listed file, once for each file version. `group` is `ends_early` when the last 200 milliseconds are still loud, `shorter` when the sound fades or falls silent, and null before the file is read. Filter with `ends_early`, `shorter` or `unchecked`. A song that runs into the next one, or that ends hard on purpose, is also `ends_early`.

The answer has `total` for the filter, `counts` for each group and for hidden songs, and `songs`. `limit` defaults to 50 and is at most 200. Hidden songs are left out unless `hidden` is true. A replaced file is listed and read again.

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

# Heya Server

Heya Server scans local media libraries and runs the HTTP API, River worker, and scheduler.
The worker can also submit metadata requests and update cached records.

## Contract

Use stable Rust, Python 3.10 or later, Make, and Docker Compose.
Install FFmpeg with `ffprobe` on the HTTP and worker hosts.
Install `bsdtar` for RAR, 7z, or tar comic archives.
A standalone checkout includes its own Cargo lockfile and the metadata client source. It needs no metadata service checkout.
Use [first-run setup](docs/operations.md) for a new installation. Run `make backend` inside the server repository only after migration and setup.
Use `make image` to prepare a local Linux AMD64 image. See [repository safeguards](docs/repository.md) for dependency updates.

The following commands use the combined development workspace. Run them from the Heya project root.

| Command | Result |
| --- | --- |
| `make backend` | Starts local PostgreSQL, applies server migrations, and runs all three roles with automatic reload |
| `make cli ARGS='--help'` | Lists server commands |
| `make backend-test` | Checks formatting, runs Clippy, and tests the backend with disposable PostgreSQL |
| `make backend-scale` | Exercises browsing, lookup limits, and sonic retrieval with 400,000 synthetic tracks |
| `make backend-enrichment` | Tests the media server and metadata service together against local providers |
| `make backend-native` | Signs in through the native client and tests scans, relocation, schedules, and account deletion against a disposable server |
| `make backend-native-video` | Tests direct playback and HTTP Live Streaming (HLS) in the native macOS client with libmpv and a disposable server |
| `make backend-native-music` | Checks native album playback, seek, resume, reading progress, and offline mode on macOS |
| `make backend-sonic` | Tests local model inference with generated music samples |
| `make cli ARGS=doctor` | Prints a support report with service, media tool, queue, and resource checks |
| `make cli ARGS=hardware` | Lists local FFmpeg devices without a database connection |
| `make cli ARGS='sonic status'` | Reports sonic analysis coverage and processing times |
| `make backend-fixtures` | Registers and scans the eight bundled libraries in local PostgreSQL |
| `make cli ARGS='library list'` | Lists library roots and the last successful scans |
| `make cli ARGS='library items movies'` | Lists local films and their item IDs |
| `make cli ARGS='user add reader'` | Prompts for a password and creates an account |
| `make cli ARGS='user add owner --admin'` | Creates the first administrator with a password prompt |
| `make cli ARGS='user grant reader books'` | Gives the account access to the books library |
| `make cli ARGS=stats` | Shows library totals, queue counts and schedules |
| `make cli ARGS=queue-ping` | Sends a probe to the worker |
| `make cli ARGS='cron list'` | Shows each schedule and its latest result |
| `make cli ARGS='cron history'` | Shows the last 50 dispatches |
| `make cli ARGS='cron run cleanup'` | Queues one cleanup without changing the schedule |

Open the [API reference](http://127.0.0.1:3070/docs) or check [readiness](http://127.0.0.1:3070/health/ready). `GET /stats` needs an administrator's token.
The command `make cli ARGS=openapi` exports the same contract as [openapi.json](http://127.0.0.1:3070/openapi.json).

## Defaults

The development server listens on `127.0.0.1:3070`.
It uses the local `heya` database on port 5470.
The scheduler queues `cleanup` at startup if due, then at minute 17 of each hour in Coordinated Universal Time (UTC).
Each run removes up to 5,000 history records for jobs that ended more than 30 days ago.
After downtime, the scheduler queues at most one job per task.

For separate processes, run `make backend-setup` from the Heya project root.
Start `make dev-backend`, `make dev-backend-worker`, and `make backend-cron` in separate terminals.
The standalone scheduler runs without a watcher.

For direct binary use, set `HEYA_DATABASE_URL` and run `heya migrate`.
Use `heya serve --worker --cron` for all roles or run `heya serve`, `heya worker`, and `heya cron` separately.
To enable metadata synchronization, set `HEYA_METADATA_TOKEN` in the worker environment.
The client uses `HEYA_METADATA_URL` or `http://127.0.0.1:3071` by default.
The development watcher can read the installation token from `~/.config/heya/metadata-local.token` with permissions `0600`.
It only reads this file for the local `heya` database on `127.0.0.1:5470` and the default metadata address.
An explicit environment token takes precedence.
[Enable lookups](docs/library.md#metadata) for each library you want to enrich. The local metadata service can use production data.

## Failure modes

A failed build leaves the current process running.
If the watcher reports pending migrations, run `make cli ARGS=migrate` in another terminal.
The watcher retries the database check every five seconds.
Press Ctrl-C to stop the watcher and drain active requests and jobs.

Run `make backend-acceptance` from the Heya project root to check all three roles against a disposable PostgreSQL database.

## Source

- [Install with containers](docs/install.md)
- [Server commands](src/cli.rs)
- [Library scanning and backend checklist](docs/library.md)
- [Client API, sessions, and media delivery](docs/client.md)
- [Music apps through the Subsonic API](docs/music-apps.md)
- [AI apps through MCP](docs/ai-apps.md)
- [Assistant](docs/assistant.md)
- [Jellyfin apps](docs/jellyfin-apps.md)
- [Subtitle lookup and live library events](docs/subtitles-and-events.md)
- [Server-owned browsing and search](docs/browse.md)
- [Artwork previews and cache limits](docs/artwork.md)
- [User preferences and playback across devices](docs/profile.md)
- [Rooms: playing together](docs/rooms.md)
- [Internet radio and podcasts](docs/listen.md)
- [Library storage and resumable network inventory](docs/library.md#storage)
- [SMB libraries](docs/smb.md)
- [Series and music metadata matching](docs/enrichment.md)
- [Playback and hardware selection](docs/playback.md)
- [Sonic analysis and music similarity](docs/sonic.md)
- [Server administration](docs/admin.md)
- [Backend roadmap](docs/roadmap.md)
- [Schedule commands](src/scheduler/mod.rs)
- [First-run setup, operations and database recovery](docs/operations.md)
- [Release readiness and device requirements](docs/readiness.md)
- [Repository setup and Git safeguards](docs/repository.md)
- [Contribution instructions](AGENTS.md)
- [Documentation style](docs/STYLE.md)

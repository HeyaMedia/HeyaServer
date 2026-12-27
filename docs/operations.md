# Operate Heya Server

Set up a dedicated server, protect its database and recover into a separate installation. Keep Heya Metadata on its own database and release schedule.

## Prerequisites

- Use a dedicated PostgreSQL database and role. Keep the database URL in a private service environment as `HEYA_DATABASE_URL`.
- The server holds up to 56 database connections for its work and 24 more for pages. `HEYA_DB_MAX_CONNS` and `HEYA_DB_PAGE_CONNS` change the limits, from 8 to 200. PostgreSQL must allow their sum.
- Give only the service account write access to `HEYA_DATA_DIR`. Its default is `.data` under the working directory.
- Mount media read-only. Keep the data directory separate from the media and backup volumes.
- Install FFmpeg, `ffprobe` and `bsdtar` on hosts that process media. Keep provider credentials on the metadata service.
- Use the same server revision for HTTP, worker and scheduler processes. Reserve up to twelve PostgreSQL connections per process plus maintenance capacity.

## Procedure

### Start a new installation

1. Select an empty database. Recheck the host and database name without displaying credentials.
2. For standalone local development, set `HEYA_DB_PASSWORD_FILE` to an owner-only file outside the repository.
3. Run `make db` for that optional database. It uses `127.0.0.1:15470`, user `heya`, database `heya` and a dedicated volume.
4. Configure `HEYA_DATABASE_URL` for the selected database through the service manager.
5. Run `heya migrate` once. In a source checkout, use `make cli ARGS=migrate`.
6. Run `heya setup` or `make setup` at a private terminal.
7. Enter the administrator name and confirm the hidden password. Setup refuses a populated account table.
8. Run `heya serve --worker --cron` or `make backend` from the standalone checkout.
9. Sign in at the local server address. The default is `127.0.0.1:3070`.
10. Register a library in Administration. Grant access separately, including for administrators.

Instead of step 6, a client can create the first administrator with `POST /v1/setup`.
While no account exists, the server logs a new one-time code at each start.
The request needs that code. After five wrong codes in a minute, wrong codes are refused for the rest of it. The address answers 404 once an account exists.

`PUT /v1/admin/discovery` announces the server on the local network as `_heya._tcp`. It is off by default.
The announcement holds the computer's name, its addresses and the port. A server that listens on `127.0.0.1` is never announced.

While Jellyfin apps may use the server, it also answers their search on UDP port 7359. Only an app on a home network gets an answer.

In a container, the server announces the first `http` address for home that an administrator added, because its own address reaches nobody. Most container networks keep both searches out. They work with the network of the host, such as `network_mode: host`. Otherwise people type the address.

To let devices outside your home in, turn on **Reach this server from outside** under Administration › Network. The server then asks the router for a port with PCP, NAT-PMP or UPnP. It needs a certificate, **Secure connections** set to **Required**, and administrator passwords that are neither `admin` nor the username. The router forwards for one hour at a time and the server renews it, so a server that is gone leaves no open port. In a container, the router mostly does not hear the server. Then open the port by hand in the settings of the router.

The combined V3 commands retain their existing watcher, database and working directory. Do not mix the standalone development database with that environment.
The server image starts HTTP only and serves the browser client. See [Install with containers](install.md).
Mount `/var/lib/heya` with write access for user 10001. Publish the port only on an authorized interface.
Run `worker` and `cron` separately or pass `serve --worker --cron`. Disable the image HTTP health check for non-HTTP roles.
Use one scheduler. Give every worker the same read-only media paths and access to required shared data.

### Update without a gap

The old server can answer until the new one is ready. Both then run for a moment on one database and one data directory.

1. Run `heya migrate` of the new version while the old server serves. It accepts a database that is newer than itself.
2. Start the new server. Send it requests once `/health/ready` answers 200.
3. Stop the old server with SIGTERM. It hands back its jobs and ends within 20 seconds. Clients connect again.

- **Connections:** PostgreSQL must allow those of both servers together, 160 with the default limits.
- **Migrations:** a migration must leave the version before it working. Add tables and columns first. Remove or rename what the old version uses one version later.
- **Jobs and schedules:** locks in the database keep two workers and two schedulers from doing the same work.
- **Rooms:** everyone in a room shows as away until they are connected to the new server.

Never run two PostgreSQL servers on one data directory. In containers, `postmaster.pid` does not prevent it, because PostgreSQL is process 1 in each.

### Work at the server

These commands need the database and no sign-in. Each change appears in the activity list as `command line`, with no account.

| Command | Effect |
| --- | --- |
| `heya library scan NAME --queue` | Ask a worker to scan one library. Add `--reprobe` to run ffprobe again. Without `--queue`, the command scans by itself. |
| `heya library scan-status` | Show the latest scan of each library. |
| `heya library scan-stop NAME` | Cancel the waiting and running scans of one library. |
| `heya library missing list NAME` | Show the files that wait for a confirmation. |
| `heya library missing confirm NAME COUNT --as-of TIME` | Mark those files missing. |
| `heya queues list` | Show each queue with its job counts and whether it is paused. |

Use `total` and `as_of` from `missing list`. Files held after that time stay held.
The command reads the storage again and marks only the files that are not there.
It changes nothing when the count differs, a scan is running, or a folder does not answer.
With more than one folder, the folders before the failed one stay confirmed.
No command pauses or resumes a queue.

### Manage access and capacity

| Command or setting | Effect |
| --- | --- |
| `heya user list` | Show local accounts and grants. Keep the output private. |
| `heya user grant NAME LIBRARY` | Allow one account to read a library. |
| `heya user revoke NAME LIBRARY` | Remove access and outstanding tickets for that library. |
| `heya session list NAME` | Show active session and API token IDs, names and dates. Treat this as private account data. |
| `heya session revoke ID` | End one sign-in and its linked tickets. |
| `heya session revoke-all NAME` | End existing sign-ins. Use `heya user disable NAME` to prevent new ones. |
| `heya user password NAME` | Change the password privately and revoke existing sessions. |
| `heya cron list` and `heya cron history` | Inspect recurring work and recent results. |
| `heya doctor` | Export allowlisted service counts, tool availability and resource details. Review the report before sharing. |
| `HEYA_WEB_DIR` | Serve the browser client from this folder. Off when unset or empty. Same as `serve --web-dir`. |
| `HEYA_OFFLINE` | `true` lets the server connect to this computer only. It asks no metadata, lyrics, artwork, feed or other service elsewhere. Files on an SMB share of another computer do not open, and the server is not announced on the network. Off by default. |
| `HEYA_DEVELOPMENT` | `true` runs a second server on the database of a running one. It answers requests only. It refuses a worker or scheduler, starts no work of its own, writes to no other service and refuses uploads. Off by default. |
| `HEYA_MIN_FREE_MIB` | Require free space on the data volume. Disabled when unset or zero. The server image reserves 1024 MiB. |
| `HEYA_LISTENBRAINZ_URL` | Base address of the [ListenBrainz API](profile.md#listenbrainz). Set it for the server and the worker. The default is `https://api.listenbrainz.org`. |

Create the data directory before enabling the reserve. Unix uses `df -Pk`. Windows uses PowerShell and the drive containing the directory.
Every configured process checks at startup and every 30 seconds. A failed check rejects startup or signals running roles to drain and exit.
Configure restart backoff. Restore space or resolve the probe failure before restarting. No media or cached files are deleted.
Monitor PostgreSQL, temporary storage and archive space independently. The data volume check cannot measure those other volumes.

The hourly `cleanup` schedule needs a worker. It expires tickets and sessions and removes old administrative events and completed scans after 30 days.
It also removes unused sonic profiles after 30 days and processes at most 5,000 old task records per run.
Use `heya cron run cleanup` for an authorized additional run. Keep PostgreSQL autovacuum enabled. Review dead rows, long transactions, locks and write-ahead log growth.

### Clean up

The nightly `clean_up` schedule runs three parts, one after the other. An administrator can start each of them, or all, under `/v1/admin/clean-up`.

| Part | What it does |
| --- | --- |
| `missing_files` | Removes the rows of files that are [gone](library.md#missing-files) for 30 days. Started alone, it also takes the younger ones. |
| `unused_data` | Counts seek previews, loudness curves and converted subtitles of files that no library has. Only an administrator deletes them. |
| `optimize_database` | Runs `VACUUM (ANALYZE)`. It waits up to two hours for scans and playback to end, and then for the next night. |

No part touches a media file, a file beside the media or the trash.
Use `heya cron run clean_up` at the server, and `heya cron set clean_up` for another time in UTC.

Schedule ordinary `VACUUM (ANALYZE)` when needed. Reserve operations that rewrite tables for a maintenance window with enough free space.

### Back up the database

1. Select a trusted POSIX administration host with Python 3.10 or later and compatible PostgreSQL command-line tools.
2. Set `PGHOST`, `PGPORT`, `PGUSER` and `PGDATABASE` explicitly. Use an owner-only `PGPASSFILE` for authentication.
3. Clear conflicting libpq service settings. The archive command ignores `HEYA_DATABASE_URL`.
4. Create an encrypted, owner-only directory outside all checkouts. Set `ARCHIVES` to its absolute path.
5. Run `python3 scripts/database.py "$ARCHIVES" backup`.
6. Record the archive filename, application revision, PostgreSQL version and a private checksum separately.
7. Protect a second copy off-host. Back up configuration, managed keys and nonregenerable data separately.
8. Review `python3 scripts/database.py "$ARCHIVES" prune --days 30` before applying retention.
9. Add `--apply` only after confirming the independent recovery copy.

The command checks service identity and reserves the database size plus one GiB before writing. It creates a private PostgreSQL custom archive.
It reads the archive directory with `pg_restore --list` before exposing the final filename. Only a separate restore can establish recoverability.
Pruning uses modification time, accepts only generated archive names and keeps at least the two newest archives. It skips unfinished files.

## Verification

- Use `/health/live` for process liveness and `/health/ready` for service identity and SQLx and River migration readiness.
- Run `heya ready --worker --cron` to require both heartbeats within 20 seconds. Omit unneeded roles. This checks the configured data volume locally.
- Inspect `heya stats` and recent queue completions. A heartbeat alone cannot establish job completion.
- Keep terminal logs, account listings, file paths and connection details private. Share only reviewed diagnostic fields.
- Follow the [release readiness record](readiness.md) before approving distribution.

## Recovery

### Restore to a new database

1. Use an isolated PostgreSQL cluster with no application traffic, scheduled tasks or provider access.
2. Check the trusted archive against the independent checksum. Never restore an untrusted dump.
3. Configure the recovery role with permission to create databases on that cluster.
4. Run `python3 scripts/database.py "$ARCHIVES" restore-new ARCHIVE_FILENAME`.
5. Record the new `heya_restore_…` name. The command accepts no target database and never cleans an existing database.
6. Run `vacuumdb --analyze --jobs 3` on the new database. Without it, long lists open slowly after a restore.
7. Point an isolated copy of the original binary at that database. Keep workers and the scheduler stopped.
8. Run `heya ready`. Inspect accounts, grants, library definitions and representative progress privately.
9. Revoke restored sign-ins before reconnecting clients. Review restored jobs, secrets, mount identities and schedules.
10. Obtain separate cutover approval. Stop writers and reconcile changes since the backup before switching any service configuration.

A failed restore leaves its new database isolated for review. Repeat with a fresh name after correcting the cause.
The archive omits role ownership and access-control lists. Reapply the intended database privileges separately.

### Upgrade or roll back

1. Record the previous image digest, schema revision and configuration. Confirm the last private archive can restore.
2. Rehearse the upgrade on a new isolated restore with the candidate binary.
3. Run `heya migrate` before starting the service. Put schema changes in a new file under `migrations/` and keep applied files unchanged. A server also runs on a database with newer migrations and names them in its log. Update it soon.
4. Check `heya ready` and preserved account, grant and playback state.
5. Schedule downtime. Drain writes and stop all old roles before taking a final consistent backup.
6. Repeat the approved upgrade on a new restore of that backup. Keep the original database intact.
7. Switch configuration only after approval. Start HTTP first, then workers and one scheduler.
8. Recheck HTTP readiness, required heartbeats and queue progress before reopening access.

If validation fails before writes resume, restore the previous binary and original database configuration.
After new writes, isolate both databases and reconcile the changes before rollback. Never run an older binary against an incompatible schema.

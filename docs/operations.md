# Operate Heya Server

This guide is for the person who keeps a server running. It explains the setup without containers, backups, updates, settings and what to check when something is wrong.

[Install with containers](install.md) is the usual way to start. [Administer Heya Server](admin.md) explains accounts, network and background work.

## Contents

- [Start a new installation](#start-a-new-installation)
- [Let devices find the server](#let-devices-find-the-server)
- [Back up](#back-up) and [restore](#restore)
- [Update](#update), [without a gap](#update-without-a-gap), and [go back](#go-back)
- [Clean up](#clean-up)
- [Work at the server](#work-at-the-server)
- [Settings](#settings) and [data directory](#data-directory)
- [Check the server](#check-the-server)

## Start a new installation

These steps are for a server without containers.

You need PostgreSQL with a database of its own, FFmpeg with `ffprobe`, and `bsdtar`. PostgreSQL 19 is the tested version.

1. Create an empty database and a role that owns it.
2. Set `HEYA_DATABASE_URL` to its address, such as `postgres://heya:PASSWORD@127.0.0.1:5432/heya`.
3. Set `HEYA_DATA_DIR` to a folder that only the account of the server can write to.
4. Run `heya migrate`.
5. Run `heya serve --worker --cron`.
6. Open the address of the server in the client or in a browser with the client.
7. Enter the setup code from the log, and a name and a password for the administrator.
8. Add a [library](library.md#add-a-library).

The server logs a new code at each start while no account exists. It answers five wrong codes in a minute and refuses further ones. The right code always works.
You can also create the administrator at a terminal with `heya setup`, before step 6. It works only while no account exists.

The server listens on `127.0.0.1:3070`. Set `HEYA_LISTEN` to `0.0.0.0:3070` to let other devices in.

### Separate processes

`heya serve`, `heya worker` and `heya cron` can also run as separate processes, also on several computers.

- Use the same version for all of them.
- Run one scheduler. More than one does no harm, because locks in the database let only one work.
- Give each worker the same paths to the media, and the same data directory.

The image starts `serve`. `HEYA_WORKER` and `HEYA_CRON` add the other two roles. For a container with another role, turn off its health check.

## Let devices find the server

Turn on **Let devices find this server** under **Settings** → **Network** → **At home**. The server then announces itself as `_heya._tcp`. This is off at first.
The announcement holds the name of the computer, its addresses and the port. A server that listens on `127.0.0.1` is never announced.

While Jellyfin apps may use the server, it also answers their search on UDP port 7359, for apps on a home network only.

In a container, the server announces the first `http` address for home that you [added](admin.md#addresses-of-the-server). Most container networks keep such searches out. They work with the network of the host (`network_mode: host`). Otherwise, type the address in the app.

## Back up

Back up two things: the database and the data directory. Your media needs its own backup.

- **Database:** accounts, history, playlists, edits and the catalog. It cannot be made again.
- **Data directory:** The folders `keys`, `uploads`, `subtitles` and `replaced` cannot be made again. Heya makes most of the rest again. See [Data directory](#data-directory).

Keep a copy on another computer. A backup holds account data and history, so protect it.

With the Compose file of the [installation guide](install.md):

```sh
docker compose exec -T db pg_dump -U heya -Fc heya > heya.dump
docker compose exec -T db pg_restore --list < heya.dump
```

The second command checks that the file can be read. This command saves the data directory, without the folders that Heya can make again:

```sh
docker compose exec -T heya tar -C /var/lib/heya --exclude=./models --exclude=./video --exclude=./artwork -cf - . > heya-data.tar
```

Keep `.env` and `compose.yaml` with these two files. `heya-data.tar` holds the key for saved passwords, so let nobody else read it.

Then tell Heya that the backup is good:

```sh
docker compose exec -T db psql -U heya -c 'INSERT INTO backups DEFAULT VALUES' heya
```

**Settings** → **Maintenance** → **Storage** shows the date of the last good backup. The dashboard warns when it is older than two days. Heya cannot look into your backup folder, so let your own backup script run this command after each copy that it checked.

### Scheduled archives

`scripts/database.py` in the source repository makes and prunes archives on a computer with Python 3.10 and the PostgreSQL tools.

1. Set `PGHOST`, `PGPORT`, `PGUSER` and `PGDATABASE`, and `PGPASSFILE` for the password.
2. Create a folder that only you can open.
3. Run `python3 scripts/database.py FOLDER backup`.
4. Run `python3 scripts/database.py FOLDER prune --days 30` to list old archives.
5. Add `--apply` to delete them.

The script checks the free space first and gives an archive its final name only after it could read it. Pruning keeps the two newest archives. It also tells Heya about each good archive.

## Restore

Restore into a new, empty database. Never restore a file from somebody you do not trust.

### Restore with Docker Compose

Put `compose.yaml`, `.env`, `heya.dump` and `heya-data.tar` into one folder. On a new computer, run `docker compose up -d` once first. Use the version of Heya that made the backup, or a newer one.

1. Run `docker compose stop heya`.
2. Run `docker compose exec -T db createdb -U heya heya_restored`.
3. Run `docker compose exec -T db pg_restore -U heya -d heya_restored --no-owner --exit-on-error < heya.dump`.
4. Run `docker compose exec -T db vacuumdb -U heya -d heya_restored --analyze-only`. Without it, long lists open slowly.
5. Give the two databases their new names:

   ```sh
   docker compose exec -T db psql -U heya -d postgres \
     -c 'ALTER DATABASE heya RENAME TO heya_before' \
     -c 'ALTER DATABASE heya_restored RENAME TO heya'
   ```

6. Run `docker compose up -d`. If the backup is older than the server, `migrate` updates the database.
7. Run `docker compose exec -T heya tar -C /var/lib/heya -xf - < heya-data.tar`.
8. Run `docker compose restart heya`, so that it reads the restored keys.

**Verification:** Sign in with an old account and open its history.

**Recovery:** The database from before is still there as `heya_before`. To go back, stop Heya and change the names in the other direction. When all is well, delete it with `docker compose exec -T db dropdb -U heya heya_before`.

### Restore without containers

1. Stop the server.
2. Create an empty database.
3. Run `pg_restore --no-owner --exit-on-error -d DATABASE heya.dump`.
4. Run `vacuumdb --analyze-only DATABASE`. Without it, long lists open slowly.
5. Restore the data directory.
6. Point `HEYA_DATABASE_URL` at the new database.
7. Run `heya ready`.
8. Start the server and sign in.

`python3 scripts/database.py FOLDER restore-new ARCHIVE` does steps 2 and 3. It never touches an existing database and prints the new name.

## Update

1. Read the [changelog](../CHANGELOG.md).
2. Back up the database.
3. Stop the server.
4. Run `heya migrate` of the new version.
5. Start the new version.
6. Run `heya ready --worker --cron`.

With Compose, `docker compose pull` and `docker compose up -d` do steps 3 to 5.

### Update without a gap

The old server can answer until the new one is ready. Both then run for a moment on one database and one data directory.

1. Run `heya migrate` of the new version while the old server runs. The old one accepts a newer database.
2. Start the new server. Send it requests when `/health/ready` answers 200.
3. Stop the old server with SIGTERM. It ends within 20 seconds, and clients connect again.

PostgreSQL must allow the connections of both servers together, 160 with the default limits. Locks in the database keep them from doing the same work twice.
Everyone in a [room](rooms.md) shows as away until they are connected to the new server.

Never run two PostgreSQL servers on one data directory. In containers, the lock file does not prevent it.

### Go back

The version before the last migration also runs on the newer database. To go back one version, start its binary or image again.
To go back further, restore the backup from before the update. You lose what was added since.

## Clean up

Each night the server cleans up in three parts. An administrator can start one of them or all.

| Part | What it does |
| --- | --- |
| `missing_files` | Removes the records of files that are [gone](library.md#missing-files) for 30 days. Started alone, it also takes the younger ones. |
| `unused_data` | Counts seek-bar pictures, loudness curves and converted subtitles that no library needs. Only an administrator deletes them. |
| `optimize_database` | Runs `VACUUM (ANALYZE)` in PostgreSQL. It waits up to two hours for scans and playback to end. |

No part touches a media file, a file beside the media or the trash.
Use `heya cron run clean_up` to start it, and `heya cron set clean_up` for another time in UTC.

The hourly `cleanup` removes expired sign-ins, and activity and scans older than 30 days.

## Work at the server

These commands need the database and no sign-in. The activity list shows each change as `command line`.

| Command | Effect |
| --- | --- |
| `heya user list` | Accounts and their access |
| `heya user grant NAME LIBRARY`, `heya user revoke NAME LIBRARY` | Give or remove access to a library |
| `heya user password NAME` | Change a password and end the sign-ins of the account |
| `heya user disable NAME`, `heya user enable NAME` | Lock an account, or open it again |
| `heya session list NAME` | Sign-ins and API tokens |
| `heya session revoke ID`, `heya session revoke-all NAME` | End one sign-in or all of them |
| `heya library scan NAME --queue` | Ask a worker to scan a library |
| `heya library scan-status`, `heya library scan-stop NAME` | Show the latest scans, or cancel those of a library |
| `heya library missing list NAME` | Files that wait for a confirmation |
| `heya library missing confirm NAME COUNT --as-of TIME` | Confirm that they are gone |
| `heya queues list` | Queues with their jobs |
| `heya cron list`, `heya cron history` | Schedules and their last results |
| `heya stats` | Totals, queues and schedules |

For `missing confirm`, use `total` and `as_of` from `missing list`. The command looks at the storage again and marks only files that are still not there.
It changes nothing when the count differs, a scan runs or a folder does not answer.

When the disks of a folder hang, `GET /v1/admin/disks` names the folder and says since when. Work on its files waits and uses up no try. Heya asks the disks again every minute and goes on by itself, so you do not need to restart it.

In a container, put `docker compose exec heya` before each command.

## Settings

Most settings are in the client. These environment variables are for the start of the server.

| Variable | Default | Effect |
| --- | --- | --- |
| `HEYA_DATABASE_URL` | None | The address of the PostgreSQL database |
| `HEYA_DATA_DIR` | `.data` in the working directory | The [data directory](#data-directory) |
| `HEYA_LISTEN` | `127.0.0.1:3070` | The address and port of the server |
| `HEYA_WORKER`, `HEYA_CRON` | Off | `true` adds the worker and the scheduler to `heya serve` |
| `HEYA_WEB_DIR` | Off | Serve the browser client from this folder |
| `HEYA_METADATA_URL` | `https://heya.media` | The [metadata service](enrichment.md#the-metadata-service). `off` asks none. A development build asks none unless you set this |
| `HEYA_SERVER_NAME` | The name of the computer | The name that apps and other servers show |
| `HEYA_CLOCK` | Off | Host and port of the [clock for AirPlay speakers](#airplay-speakers). Required to play music on them |
| `HEYA_ADMIN_NAME`, `HEYA_ADMIN_PASSWORD`, `HEYA_LIBRARIES` | None | The first administrator and libraries of an [empty server](install.md#start-without-a-browser) |
| `HEYA_DATABASE_URL_FILE`, `HEYA_ADMIN_PASSWORD_FILE` | None | A file with the value, in place of the variable without `_FILE` |
| `HEYA_OFFLINE` | Off | `true` lets the server connect to its own computer only. It asks no metadata, lyrics, artwork or feeds. Network shares do not open, and nothing announces the server. |
| `HEYA_LIBRARY_ROOTS` | Any folder | The only folders in which an administrator can add a library |
| `HEYA_MIN_FREE_MIB` | Off, 1024 in the image | The free space that the data volume must have. With less, the server does not start, or stops. |
| `HEYA_DB_MAX_CONNS`, `HEYA_DB_PAGE_CONNS` | 56, 24 | Database connections for work and for pages, from 8 to 200 each. PostgreSQL must allow their sum. |
| `HEYA_ARTWORK_CACHE_BYTES` | 8 GiB | The limit for resized [pictures](artwork.md#defaults) |
| `HEYA_VIDEO_CACHE_BYTES` | 5 GiB | The limit for [seek indexes and seek-bar pictures](library.md#prepare-playback-and-artwork) |
| `HEYA_VIDEO_PREPARE` | On play | `all` prepares every video ahead of time |
| `HEYA_LOG_JSON` | Off | Write the log as JSON |
| `RUST_LOG` | | Filter the log |
| `HEYA_LISTENBRAINZ_URL` | `https://api.listenbrainz.org` | Another service with the ListenBrainz API |
| `HEYA_DEVELOPMENT` | Off | Run a second server on the database of a running one, for development. It answers requests and starts no work. |

Set the same values for the server, the worker and the scheduler when they run apart.

## AirPlay speakers

Heya sends music to speakers with AirPlay 2 that take sound from everybody at home. Speakers that ask for a PIN or a password are left out.

Such speakers follow an exact clock, which needs UDP ports 319 and 320 in the home network. Another program can hold them already, so the clock is a command of its own:

```sh
heya clock
```

1. Run it on a computer in the home network. In a container it needs the network of the host, and the right to open ports below 1024. It needs no database and no files.
2. Set `HEYA_CLOCK` of the server to its address, such as `192.168.1.2:3073`.

| Variable | Default | Meaning |
| --- | --- | --- |
| `HEYA_CLOCK_LISTEN` | `0.0.0.0:3073` | Where the server asks for the time (UDP) |
| `HEYA_CLOCK_ADDRESS` | The address that the server uses | The address at which speakers see this computer |

A speaker with a screen shows the title, artist, album, cover and place of the song that is heard, when it says that it can.

The server connects to the speaker at the port that it announces, usually TCP 7000, and sends sound to UDP ports that the speaker names.
A speaker can ask for a lost packet again, but the question does not reach a server behind address translation.

## AirPlay video

The desktop app finds AirPlay receivers that offer video and HLS on the home network. Choose one in the player while a film or episode is open. The receiver needs to accept HTTP video commands without pairing and reach the server address used for casting.

The receiver fetches its own playback URL. You can play, pause, seek and stop from Heya. Set volume on the receiver. Subtitles that need a separate text track may be unavailable. Heya saves your position in the library, so open the film again to resume after a server restart.

## Data directory

Heya keeps everything of its own in `HEYA_DATA_DIR`.

| Folder | Contents | Back it up |
| --- | --- | --- |
| `keys` | The identity of the server, and the key for saved passwords and tokens | Yes |
| `uploads` | Pictures that people uploaded | Yes |
| `subtitles` | Downloaded subtitles | Yes |
| `replaced` | Copies of NFO files that Heya changed beside the media | Yes |
| `metadata` | Saved records of the metadata service | Useful |
| `artwork` | Original and resized pictures | Useful |
| `models` | Models for music analysis, faces and lyrics | No |
| `video`, `markers`, `waveforms`, `styled-subtitles`, `music-quality` | Prepared media | No |

Without `keys`, clients see another server, and you must enter each saved password and token again.

Keep this folder apart from your media and your backups.

## Check the server

| Check | What it shows |
| --- | --- |
| `/health/live` | The HTTP server answers. |
| `/health/ready` | The database answers and has the right migrations. |
| `heya ready --worker --cron` | The worker and the scheduler gave a sign of life in the last 20 seconds, and the disk has enough space. |
| `heya stats` | Queues move, and jobs do not fail. |
| `heya hardware` | FFmpeg finds the graphics hardware. |
| `heya doctor` | A report for a support request, without names, paths and titles |

- **The server does not start:** Read the log. A missing migration, a full disk and an unreachable database each have a message.
- **The server stops when the disk is full:** Make space, then start it again. Heya deletes no media and no cached files for this.
- **Long lists are slow after a restore:** Run `vacuumdb --analyze-only`.
- **PostgreSQL refuses connections:** Raise `max_connections`, or lower the two limits above.

Keep account lists, logs and paths private when you ask for help.

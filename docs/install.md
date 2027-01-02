# Install with containers

This guide starts Heya Server with Docker Compose. At the end you sign in with a browser and see your first library.

Two containers run: Heya and its PostgreSQL database. The browser client is part of the Heya image, so it needs no container of its own.

## Prerequisites

- A computer with [Docker Engine](https://docs.docker.com/engine/install/) and Compose, with an AMD64 or ARM64 processor.
- A folder with films, series, music or books. The container reads it as user `10001`, so [other users must be able to read it](#let-heya-read-your-folders).
- An SSD for the database, if you can choose. The media can stay on hard disks.

## Procedure

1. Make an empty folder and open a terminal in it.
2. Download the two files:

   ```sh
   curl -O https://raw.githubusercontent.com/HeyaMedia/HeyaServer/main/compose.yaml
   curl -o .env https://raw.githubusercontent.com/HeyaMedia/HeyaServer/main/.env.example
   ```

3. Open `.env` in an editor.
4. Set `POSTGRES_PASSWORD` to a new long password. `openssl rand -hex 24` prints one.
5. Set `MEDIA` to the folder with your media.
6. Run `docker compose up -d`.
7. Run `docker compose logs heya` and copy the one-time code.
8. Open `http://localhost:3070`. From another computer, use the name or address of the server.
9. Enter the code, and choose a name and a password for the administrator.
10. Add a library. Its folder is `/media`, or a folder below it such as `/media/Films`.

Heya now scans the library. Titles, texts and pictures come from [heya.media](https://heya.media), which needs no account. [Metadata](enrichment.md) says what the server sends there.

A new server also asks TheIntroDB and AniSkip for the times of intros and credits. They see the titles in your video libraries and the address of the server. You can [turn this off](playback.md#skip-markers) before you add a library.

## Verification

- `docker compose ps` shows `heya` and `db` as healthy.
- The library shows its titles, and a film plays.

[First steps](start.md) explains folders, accounts and apps. Do you come from Plex or Jellyfin? See [what you can bring along](move.md).

![The page Libraries in the administration, with four libraries, their sizes and their last scans](images/admin.webp)

## Install on a NAS

Heya runs on a NAS that runs Docker Compose. Synology calls its program Container Manager, and QNAP calls it Container Station. TrueNAS and Unraid have containers too. These steps use the command line. Many such systems also accept the two files in their web page.

1. Make a folder for Heya on the NAS, such as `docker/heya`. Use an SSD if the NAS has one.
2. Sign in to the NAS with SSH and open that folder.
3. Follow the [procedure](#procedure) above. Set `MEDIA` to the full path of your media, such as `/volume1/media`.
4. Open `http://NAS:3070`, with the name or address of the NAS in place of `NAS`.

On some systems, only the administrator may use Docker. Put `sudo` before each `docker` command there.
If your films and your music lie in different shared folders, add a line for each below `volumes` in `compose.yaml`, such as `- /volume2/music:/music:ro`. The library then has the folder `/music`.

## Let Heya read your folders

Heya runs as user `10001`, not as an administrator. A folder that only its owner may open stays closed for it.

1. Run `docker compose exec heya ls /media`. If it lists your folders, no change is necessary.
2. If it says `Permission denied`, run `sudo chmod -R o+rX /path/to/media` on the computer with the media. This lets every user of that computer read the folder.

Some NAS systems use access lists in place of these permissions. There, open the permissions of the shared folder in the web page of the NAS and give **Everyone** the right to read.

## Start without a browser

An empty server can take its first administrator and its libraries from `.env`:

```sh
HEYA_ADMIN_NAME=anna
HEYA_ADMIN_PASSWORD=<password>
HEYA_LIBRARIES=Films=movies:/media/Films;Series=tv:/media/Series;Music=music:/media/Music
```

- Set these before the first start. The server then has no one-time code, scans the libraries at once, and watches their folders for new files.
- `HEYA_LIBRARIES` has `NAME=KIND:FOLDER` for each library, with `;` between them. The kinds are `movies`, `tv`, `anime`, `music`, `books` and `audiobooks`. The same name twice gives one library two folders.
- Heya makes all of it or nothing. If a folder is missing, the log names it and the server does not start.
- A server with an account or a library ignores all three. A new password in `.env` changes nothing.

After the first sign-in, remove the password from `.env`.

To keep the password out of the environment, put it in a file and set `HEYA_ADMIN_PASSWORD_FILE` to its path in the container. User `10001` must be able to read it. `HEYA_DATABASE_URL_FILE` works in the same way. Add this file as `compose.override.yaml`:

```yaml
services:
  heya:
    environment:
      HEYA_ADMIN_PASSWORD_FILE: /run/secrets/admin_password
    secrets:
      - admin_password
secrets:
  admin_password:
    file: ./admin_password.txt
```

## Choose an image

Set `HEYA_VERSION` in `.env`.

| `HEYA_VERSION` | Processor | Use |
| --- | --- | --- |
| `latest` | AMD64, ARM64 | Every computer. Converts video with Intel or AMD graphics when you pass them on. |
| `latest-cuda` | AMD64 | NVIDIA graphics, for video and music analysis |
| `latest-openvino` | AMD64 | Intel graphics, for video and music analysis |

A number such as `0.1.17`, `0.1.17-cuda` or `0.1.17-openvino` stays on that version.

## Use Intel or AMD graphics

1. Run `stat -c %g /dev/dri/renderD128` on the server.
2. Set `RENDER_GID` in `.env` to that number.
3. In `compose.yaml`, remove the `#` before `devices`, `group_add` and the line below each.
4. Run `docker compose up -d`.
5. Run `docker compose exec heya heya hardware`. It lists the devices that Heya can use. If only `CPU` is there, check the number in `RENDER_GID`.

For music analysis on Intel graphics, also set `HEYA_VERSION=latest-openvino`.

## Use NVIDIA graphics

1. Install NVIDIA driver 580 or later and the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html).
2. Set `HEYA_VERSION=latest-cuda` in `.env`.
3. In `compose.yaml`, remove the `#` before `deploy` and the lines below it.
4. Run `docker compose up -d`.
5. Run `docker compose exec heya heya hardware`. It lists the devices that Heya can use.

## Let Heya write beside your media

`compose.yaml` passes the media folder read-only. Heya then cannot change anything in it, and plays everything.

Two features need write access: [saving pictures and NFO files](library.md#save-details-and-pictures-beside-the-media) beside your media, and the [trash](library.md#trash). To allow them:

1. Remove `:ro` from the line with `/media` in `compose.yaml`.
2. Give user `10001` write access to the folder.
3. Run `docker compose up -d`.

## Update

1. Read the [changes](../CHANGELOG.md).
2. [Back up](operations.md#back-up) the database.
3. Run `docker compose pull`.
4. Run `docker compose up -d`. The container `migrate` updates the database first.

## Recovery

- If the server does not start, run `docker compose logs migrate heya`. The last line says what is missing:

  | The log says | Do this |
  | --- | --- |
  | PostgreSQL does not answer | Run `docker compose ps`. If `db` is not healthy, run `docker compose logs db`. |
  | PostgreSQL refuses the user | Set `POSTGRES_PASSWORD` to the password of the first start. The database keeps that one. |
  | The data folder cannot be written | Give user `10001` the folder that you use for `/var/lib/heya`. |
  | The folder of a library cannot be read | Check `MEDIA` and `HEYA_LIBRARIES`. User `10001` must be able to read and enter the folder. |
- If you missed the code, run `docker compose logs heya` again. Each start prints a new one while no account exists.
- To create the administrator in the terminal instead, run `docker compose exec heya heya setup`.
- If Heya cannot read a folder, run `docker compose exec heya ls /media`.
- `docker compose down` stops Heya and keeps its data. With `-v` it also deletes accounts, history and playlists.

## Connect from outside

Do not open port 3070 to the internet without HTTPS. [Share with family and friends](sharing.md#reach-heya-from-outside) explains how to use your own domain, a reverse proxy or a private network.
Jellyfin and Subsonic apps send their sign-in in some addresses, so keep full addresses out of the proxy's log.

## Move from PostgreSQL 18 to 19

New installations start with PostgreSQL 19. An installation on 18 keeps working, so leave its `image` line as it is until you move.
PostgreSQL 19 does not read the files of 18. If you change only the image, it starts with an empty database beside the old one.

1. Run `docker compose stop heya`.
2. Run `docker compose exec -T db pg_dump -U heya -Fc heya > heya.dump`.
3. Run `docker compose exec -T db pg_restore --list < heya.dump` and check that it lists the tables.
4. Change the `db` image in `compose.yaml` to `pgvector/pgvector:0.8.7-pg19-trixie`.
5. Run `docker compose up -d --wait db`.
6. Run `docker compose exec -T db pg_restore -U heya -d heya --no-owner --exit-on-error < heya.dump`.
7. Run `docker compose exec db vacuumdb -U heya -d heya --analyze-only`. Without it, long lists open slowly.
8. Run `docker compose up -d` and sign in.

The volume keeps the files of 18 in the folder `18/docker`. To go back, restore the old `image` line and run `docker compose up -d`.
Going back loses what was added after the move. Delete the folder and `heya.dump` when you no longer need them.

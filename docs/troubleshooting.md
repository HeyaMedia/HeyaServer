# When something does not work

Find what you see, and do what stands beside it. This page is for the person who runs the server. Commands begin with `docker compose`, and you run them in the folder of your `compose.yaml`.

## Contents

- [Start here](#start-here)
- [The server does not start](#the-server-does-not-start)
- [Nobody can sign in](#nobody-can-sign-in)
- [Titles are missing or wrong](#titles-are-missing-or-wrong)
- [A video does not play well](#a-video-does-not-play-well)
- [Apps do not find the server](#apps-do-not-find-the-server)
- [It is slow](#it-is-slow)
- [Ask for help](#ask-for-help)

## Start here

1. Run `docker compose ps`. `heya` and `db` must be healthy. `migrate` ends after its work, which is right.
2. Run `docker compose logs --tail 50 heya`.
3. Open **Settings** → **Maintenance**. The dashboard names what needs attention, and **Logs** shows the messages of the server.

## The server does not start

Run `docker compose logs migrate heya`. The last line names the cause. [Install](install.md#recovery) explains each message.

| What you see | What to do |
| --- | --- |
| `Set POSTGRES_PASSWORD` or `Set MEDIA` | Fill in the line in `.env`. The file must lie beside `compose.yaml`. |
| The port is in use | Set `HEYA_PORT` in `.env` to another number, such as `3080`, and open that one. |
| PostgreSQL refuses the user | Set `POSTGRES_PASSWORD` to the password of the first start. The database keeps that one. |
| It stops when the disk is full | Free some space and start it again. The server needs 1 GiB. |
| `/dev/dri` is not there | The computer has no driver for the graphics card. Put the `#` back before the lines for graphics in `compose.yaml`. |

## Nobody can sign in

| What you see | What to do |
| --- | --- |
| Heya asks for a code from the log | No account exists yet. Run `docker compose logs heya`. The newest code is the right one. |
| You forgot the password of the administrator | Run `docker compose exec heya heya user password NAME`. |
| You forgot the name | Run `docker compose exec heya heya user list`. |
| Too many attempts | Wait some minutes. One failure stops counting every 30 seconds. |
| The authenticator is lost | Use a recovery code, or run `docker compose exec heya heya user disable-two-step NAME`. |

## Titles are missing or wrong

| What you see | What to do |
| --- | --- |
| A library is empty for one person | Give the account access under **Settings** → **Users**. Administrators need it too. |
| A library is empty for everybody | Run `docker compose exec heya ls /media`. If the list is empty, check `MEDIA`. If it is refused, see [permissions](install.md#let-heya-read-your-folders). |
| New files do not appear | Press **Scan all** under **Settings** → **Libraries** → **Settings**. To avoid this, turn on **Watch folders** or **Scheduled scans**. |
| Some files do not appear | Look at **Settings** → **Matches** → **Needs you**, and check [the names](library.md#name-your-files). |
| A title is wrong | [Fix the match](matching.md#in-the-client). |
| There are no pictures and descriptions | Check that `HEYA_METADATA_URL` is not `off`, and that the server reaches `https://heya.media`. |
| Every scan fails with `library changed during scan`, and nobody changes files | See [a folder that looks like another one](#a-folder-that-looks-like-another-one). |
| Titles vanished after a disk was away | Connect the disk and scan again. [Plays and lists come back](library.md#missing-files) with the files. |

### A folder that looks like another one

Heya remembers which folder a library had, so that an empty or wrong disk never replaces it. It knows the folder by the numbers of its file system.
Docker on a Mac can give a shared folder new numbers. Heya then refuses each scan, although the files are the same. Your titles and your progress stay. A file [may refuse to play](library.md#storage) until a scan works again.

No command repairs this yet. Run a server that you want to keep on Linux. If it happens there, [open an issue](#ask-for-help) and say which file system you use.

## A video does not play well

Press I in the desktop app during a film. It shows the format of the file and what the server sends.

| What you see | What to do |
| --- | --- |
| It stops and loads again and again | Choose a lower quality. If the server converts, check that it uses [your graphics card](hardware.md). |
| The server converts every film | Use the desktop app. A browser can play fewer formats. |
| The processor is busy, and the graphics card is not | Run `docker compose exec heya heya hardware`. If it lists only `CPU`, repeat the steps for [Intel and AMD](install.md#use-intel-or-amd-graphics) or [NVIDIA](install.md#use-nvidia-graphics). |
| The picture is green or purple | The film is in Dolby Vision profile 5. See [what it needs](hardware.md#dolby-vision-profile-5). |
| A Jellyfin app shows black or has no sound | Under **Settings** → **Users** → **Signed-in devices**, press **Can play** at the device and choose what it cannot play. |
| A skip button is wrong or missing | Online sources and the comparison of episodes do not know every title. [Skip markers](playback.md#skip-markers) explains both. |

## Apps do not find the server

| What you see | What to do |
| --- | --- |
| The list of servers is empty | Type the address, such as `http://192.168.1.2:3070`. A container rarely hears the search of an app. |
| A Jellyfin app says that there is no server | Turn on **Let Jellyfin apps use this server** under **Settings** → **Network** → **At home**. |
| A music app refuses the password | It needs a [password of its own](music-apps.md#connect-an-app). |
| A Chromecast does not appear | Allow the Heya app to find devices on your network. An administrator can also [add the device](admin.md#chromecasts). |
| It works at home, but not outside | See [Reach Heya from outside](sharing.md#reach-heya-from-outside). |

## It is slow

- **After the installation:** Heya reads your media for the first time. This can take hours for a large library. **Settings** → **Overview** → **Activity** shows the work, and you can pause each kind.
- **While somebody watches:** Heya slows its own work down. To keep work to the night, set a [work window](admin.md#work-windows).
- **After you restored a backup:** Run `docker compose exec db vacuumdb -U heya -d heya --analyze-only`.
- **All the time:** **Settings** → **Maintenance** → **Traffic** names slow answers. Keep the database on an SSD. The media can stay on hard disks.

## Ask for help

1. Look for the same problem in the [issues of the server](https://github.com/HeyaMedia/HeyaServer/issues) or of the [client](https://github.com/HeyaMedia/HeyaClient/issues).
2. Open **Settings** → **Maintenance** → **Support report** and copy the report. It holds no names, paths or titles.
3. Open an issue. Say what you did, what you expected and what happened.

Read a log before you share it. It can name files, addresses and people.

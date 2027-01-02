# Move from Plex or Jellyfin

This guide explains how to come to Heya from another media server, and what you can bring along. It is for administrators, and for everybody who wants to keep their own history.

You do not have to stop the other server. Heya uses its own port and its own database, and the [Compose file](install.md) passes it your media read-only. Run both until you are sure.

## Contents

- [What comes along](#what-comes-along)
- [Move from Plex](#move-from-plex)
- [Move from Jellyfin](#move-from-jellyfin)
- [Names that differ](#names-that-differ)

## What comes along

| What | From Plex | From Jellyfin |
| --- | --- | --- |
| Films, series, music and books | Yes. Heya reads the same folders. | Yes. Heya reads the same folders. |
| What you watched, and where you stopped | Yes, each person for themselves | No |
| How often and when you played something | Yes | Only music, through [ListenBrainz or Last.fm](listening-services.md#import-your-history) |
| Playlists | Yes, also those that follow rules, as they are on that day | Only as [M3U files](import.md#playlists-from-a-file) |
| Matches | IDs in names and `.plexmatch` files | IDs in names and NFO files |
| Your own posters and corrected details | Only pictures beside the media, such as `poster.jpg` | Pictures and NFO files beside the media |
| Subtitles | Files beside the media | Files beside the media |
| Small pictures for the seek bar | No. Heya makes its own. | Yes, when they lie [beside the media](library.md#pictures-for-the-seek-bar) |
| Times of intros and credits | No. Heya [finds its own](playback.md#skip-markers). | No. Heya finds its own. |
| Ratings that you gave | No | No |
| Accounts, passwords and libraries | No. Create them in Heya. | No. Create them in Heya. |
| Live TV and recordings | No. Heya has no live TV. | No. Heya has no live TV. |

## Move from Plex

### Prerequisites

- A Heya server with its [libraries](start.md#add-your-libraries). The scans must be finished, because Heya can only mark titles that it knows.
- A Heya account for each person who wants to bring their history.
- A Plex server that runs, and that Heya can reach.

### Procedure

The administrator goes first, because their choice adds the Plex server to Heya. Then everybody else does the same in their own account.

1. Open **Settings** → **Import and export**.
2. Under **Plex**, choose **Sign in with Plex** and allow Heya on the page of Plex.
3. Choose your Plex server.
4. At **Import watch state**, press **Import…** and then **Preview**. Heya reads Plex and shows the numbers.
5. Choose movies, episodes or songs, and press **Import**.
6. At **Import playlists**, press **Import…** and choose the playlists.
7. Look at the preview and import them.

Heya changes nothing in Plex. It looks at an imported playlist every hour and takes over what changed in Plex.

### Verification

1. Open **Settings** → **History** and compare it with Plex.
2. Open a series and check the next episode.

### Recovery

- **Many titles are missing in the preview:** Their files are not in a library of this account, or the scan is not finished. Repeat the import later. Nothing arrives twice.
- **The import was a mistake:** Press **Undo import**. Titles that you played in Heya since keep their state.
- **Plex does not list the server:** An administrator can [add it by its address](import.md#connect-plex).

[Import playlists and history](import.md) explains every rule.

## Move from Jellyfin

Heya cannot read the history of Jellyfin yet. It uses what Jellyfin saved beside your media.

### Prerequisites

- A Jellyfin server that may write to the media folders.
- A Heya server. Do not add the libraries yet.

### Procedure

1. In Jellyfin, open the settings of each library.
2. Turn on the NFO metadata saver, and the option that saves artwork into the media folders.
3. For films and series, turn on the option that saves trickplay images beside the media.
4. Let Jellyfin refresh the library, so that it writes the files.
5. In Heya, [add the libraries](start.md#add-your-libraries).
6. To keep using an app for Jellyfin, open **Settings** → **Network** → **At home**.
7. Turn on **Let Jellyfin apps use this server**.
8. In that app, add the address of Heya and sign in with the Heya account.

For music, connect Jellyfin to ListenBrainz or Last.fm before you move. Each person can then [bring those plays to Heya](listening-services.md#import-your-history).

### Verification

Open some films and albums, and compare the titles and pictures. **Settings** → **Matches** shows what Heya was not sure about.

### Recovery

An NFO file can hold a wrong ID. Heya compares it with the name of the file and shows a conflict under **Matches**. Choose the right title there.

## Names that differ

| Plex | Jellyfin | Heya |
| --- | --- | --- |
| Managed user, Plex Home | User | Account |
| Restriction profile | Parental control | Age limit |
| Remote Access | Networking | **Settings** → **Network** → **From outside** |
| Transcoding | Transcoding | Conversion |
| Video preview thumbnails | Trickplay | Timeline pictures |
| Fix Match | Identify | **Settings** → **Matches** |
| Watch Together | SyncPlay | [Party](rooms.md) |
| Sonic Analysis | | [Music analysis](sonic.md) |
| Dashboard | Dashboard | **Settings** → **Overview** |

Nobody needs an account at a central service. Heya checks the name and password itself, also without an internet connection.

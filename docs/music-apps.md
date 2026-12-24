# Music apps

Apps that know the Subsonic or OpenSubsonic API can play the music in Heya.
An administrator turns this on. It is off after installation.

## Connect an app

1. As an administrator, turn on **Subsonic** on the **Network** page of the server settings.
2. In Heya, open **Settings** → **Server** → **Music apps** and add an app. Give it a name, such as `Phone`.
3. Copy the password. Heya shows it once.
4. In the app, enter the address of the server, such as `http://192.168.1.10:3070`, your Heya name and that password.

Do not enter your Heya password in the app. It does not work there.
An app that asks for an API key takes the same password as the key.
Use HTTPS when the app connects over the internet.

Each app has its own password, which ends after 365 days.
Remove the app in Heya to end its access at once.
The password opens music only. It does not open Heya, films or the settings.

## What works

- Browse artists, albums, genres and folders, and search
- Copy the whole library into the app, page by page
- Play and seek, and keep songs on the device if the account may download
- Covers and pictures of artists
- Love songs, albums and artists
- Make, change and delete playlists of up to 500 songs. A song is in a playlist once
- Report plays. They appear in the history of Heya
- A lower bitrate. The app gets a copy as AAC in an M4A file, at 128, 192, 256 or 320 kbps

Smart playlists appear too. An app cannot change their songs.
The app follows the rights of the account: its libraries, its music limit, its streams at once and downloads.

## What does not work

- Lyrics, the saved play queue, ratings with stars, radio, podcasts, shares and jukebox
- A scan from the app. Heya answers with its state and starts nothing
- MP3 or Opus as the format of a smaller copy
- Shared playlists

Heya answers `Heya does not support this call` when an app asks for one of the missing calls.

## Apps that were tried

| App | Result |
| --- | --- |
| [stmps](https://github.com/spezifisch/stmps), for a terminal | Browsing, search, playing, loved songs, playlists and plays work |

No phone app was tried yet.

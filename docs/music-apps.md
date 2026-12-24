# Music apps

Apps that know the Subsonic or OpenSubsonic API can play the music in Heya.
An administrator turns this on. It is off after installation.

## Connect an app

1. As an administrator, open **Settings** → **Network** and turn on **Let Subsonic apps use this server** under **Other apps**.
2. Open **Settings** → **Server** → **Music apps** and choose **Add app**.
3. Name the app and the device, and choose **Create password**. Heya shows the password once.
4. Copy the server address, the username and the password into the app.

Do not enter your Heya password in the app. It does not work there.
An app that asks for an API key takes the same password as the key.
Use HTTPS when the app connects over the internet.

Each app has its own password, which ends after 365 days.
Choose **Remove** for the app in Heya to end its access at once.
The password opens music only. It does not open Heya, films or the settings.

## Large libraries

Some apps copy the names of all songs, albums and artists at the first start. Music files are not part of this copy.
Amperfy, substreamer, Supersonic and Tempus can copy page by page. According to its documentation, Symfonium does so too.
DSub, Tempo and Ultrasonic copy nothing and ask as you browse.

With 374,000 songs on 85,000 albums, a script needed about 5 minutes for this copy next to the server.
It read about 80 MB, because Heya compresses long lists for apps that can read that. Without compression it was 445 MB.
Over the internet, expect 5 to 10 minutes on a line with 5 to 20 Mbit/s. This is calculated, not measured.
An app that asks for each album by itself sends 85,000 requests. Over the internet that can take hours.

An app can take much longer, because it also has to store what it reads. No phone app was measured yet.

For the first start with a large library:

- Use Wi-Fi, connect the phone to power and keep the app open.
- Let the app load covers when you open an album, if it has that setting. In this example all covers together are 1 to 2 GB.
- To copy less, choose a single library in the app, if it offers this.

## What works

- Browse artists, albums, genres and folders, and search
- Copy the whole library into the app, page by page
- Play and seek, and keep songs on the device if the account may download
- Covers and pictures of artists
- Love songs, albums and artists
- Make, change and delete playlists of up to 500 songs. A song is in a playlist once
- Read lyrics, with their times when Heya has them
- Report plays. They appear in the history of Heya
- A lower bitrate. The app gets a copy as AAC in an M4A file, at 128, 192, 256 or 320 kbps

Smart playlists appear too. An app cannot change their songs.
The app follows the rights of the account: its libraries, its music limit, its streams at once and downloads.

## What does not work

- Saving the play queue of an app. Heya keeps one queue for an account, and an app would overwrite it
- Ratings with stars, radio, podcasts, shares and jukebox
- A scan from the app. Heya answers with its state and starts nothing
- MP3 or Opus as the format of a smaller copy
- Shared playlists

Heya answers `Heya does not support this call` when an app asks for one of the missing calls.

## Apps that were tried

| App | Result |
| --- | --- |
| [stmps](https://github.com/spezifisch/stmps), for a terminal | Browsing, search, playing, loved songs, playlists and plays work |

No phone app was tried yet.

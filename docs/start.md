# First steps

This guide takes you from a new server to a library that plays on your devices. It is for the person who installed Heya and knows Plex or Jellyfin, or neither.

Do you have no server yet? [Install it](install.md) first. Do you come from another media server? Read [Move from Plex or Jellyfin](move.md) after this page.

## Contents

- [Sign in for the first time](#sign-in-for-the-first-time)
- [Sort your folders](#sort-your-folders)
- [Add your libraries](#add-your-libraries)
- [Look after the matches](#look-after-the-matches)
- [Give everybody an account](#give-everybody-an-account)
- [Get the apps](#get-the-apps)
- [What to set up next](#what-to-set-up-next)

## Sign in for the first time

1. Open the address of the server in a browser, such as `http://192.168.1.2:3070`.
2. Enter the one-time code from the log of the server.
3. Choose a name and a password for the administrator.
4. Choose **Create administrator**.

`docker compose logs heya` shows the code. Each start of the server prints a new one until the first account exists.

## Sort your folders

Heya reads names, folders and tags. A library holds one kind of media, so keep each kind in a folder of its own:

```text
media/
  Films/
    Harbor (2019)/
      Harbor (2019).mkv
      Harbor (2019).en.srt
  Series/
    Night Ferry (2016)/
      Season 01/
        Night Ferry S01E01.mkv
        Night Ferry S01E02.mkv
  Music/
    Artist/
      Album (2008)/
        01 - Song.flac
  Books/
    Author/
      Title (2010).epub
```

- Folders that work in Plex or Jellyfin work in Heya too. You do not have to rename anything.
- The year in the name of a film or a series avoids most wrong matches.
- Anime can have a library of its own. Heya then also reads absolute episode numbers, such as `Title - 137`.
- Audiobooks need a library of their own, apart from books.

[Name your files](library.md#name-your-files) lists every form that Heya reads.

## Add your libraries

1. Open **Settings** → **Libraries** → **Settings**.
2. Press **Add library**.
3. Enter a name and choose the kind.
4. Press **Browse** and choose the folder. With the Compose file, your media folder is `/media`.
5. Press **Add library**.
6. Repeat this for each kind of media.

Heya scans a new library by itself. Films and series appear within minutes. Music and books appear after Heya has read their tags, which takes longer.

To find new files later, turn on **Watch folders** or **Scheduled scans** for the library. A network share cannot report changes, so it needs scheduled scans.

The files can also lie on another computer. Heya opens [network shares](smb.md) without a mount.

### Verification

1. Open **Home** and choose a title.
2. Press **Play**.

## Look after the matches

Heya asks [heya.media](https://heya.media) what each title is. When the answer is doubtful, it waits for you.

1. Open **Settings** → **Matches** → **Needs you**.
2. Compare the suggestions with your file.
3. Choose the right one, or search for another.

Is a title wrong that Heya was sure about? Find it under **All matches**. [Fix matches](matching.md) explains more.

## Give everybody an account

Each person gets their own account, with their own history, lists and place in every film. A new account opens no library until you choose one.

1. Open **Settings** → **Users**.
2. Press **Create account**.
3. Enter a name and a password.
4. Choose the libraries of the account in the window that opens.

An administrator also needs access to each library. [Share with family and friends](sharing.md) covers children, limits and people outside your home.

## Get the apps

| Where | App |
| --- | --- |
| A Mac, Windows or Linux computer | [Heya Client](https://github.com/HeyaMedia/HeyaClient#download). It plays the most formats. |
| Any browser | Nothing to install. Open the address of the server. |
| A phone or tablet | The browser, or an app for Jellyfin or Subsonic |
| A television | An app for Jellyfin, or a Chromecast |

Apps for Jellyfin and Subsonic work only after you allow them:

1. Open **Settings** → **Network** → **At home**.
2. Turn on **Let Jellyfin apps use this server** for films, series and music.
3. Turn on **Let Subsonic apps use this server** for music.

[Jellyfin apps](jellyfin-apps.md#apps-that-were-tried) lists the apps that somebody tried. A [Subsonic app](music-apps.md) needs a password of its own.

## What to set up next

| Task | Guide |
| --- | --- |
| Use your graphics card to convert video | [Install](install.md#use-intel-or-amd-graphics) |
| Save your accounts and history | [Back up](operations.md#back-up) |
| Let Heya listen to your music, for mixes and similar songs | [Sonic analysis](sonic.md#analyze-a-library) |
| Get missing subtitles | [Subtitles from online](subtitles.md) |
| Watch away from home | [Share with family and friends](sharing.md#reach-heya-from-outside) |

Something does not work? See [When something does not work](troubleshooting.md).

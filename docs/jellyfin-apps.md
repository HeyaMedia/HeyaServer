# Jellyfin apps

Apps made for Jellyfin can show and play the films, series and music in Heya.
An administrator turns on **Let Jellyfin apps use this server** under **Settings** → **Network** → **At home**. It is off after installation.
Then sign in from the app with the address of the server and a Heya account.

Not every app was tried. See [the apps that were](#apps-that-were-tried).

On a television you can sign in without typing the password. Choose "Quick Connect" in the app. It shows six digits.
In Heya, open your profile on a phone or computer, type the digits and allow the device. The code works for five minutes.
Only allow a device that stands in front of you: it can then use your account.

## What works

- Sign in with the name and the password of the Heya account.
- If the account uses [two-step sign-in](profile.md#two-step-sign-in), choose **Quick Connect** when the app offers it.
- For an app that asks for a password, type your password followed immediately by the six-digit authenticator code. For example, type `secret123456` for password `secret` and code `123456`. Use a fresh code if the app asks again.
- Browse films, series and collections, and search
- Play the original file, seek, and resume where another device stopped
- A stream that Heya converts while you watch, when the app cannot play the file or you choose a lower quality
- Another audio track, and subtitles in the file and beside it
- Mark as watched and as a favorite
- Small pictures over the seek bar, for films and episodes that have them in Heya
- Control one app from another, when both are signed in to the same account and the app offers it. Nobody sees or controls the apps of another account
- Music: artists, albums, songs, genres, playlists, lyrics and mixes. A favorite song gets a thumb up

The app follows the rights of the account: its libraries, its age limit, its quality, its streams at once and downloads.
An account that may not convert video gets only the files that the app can play.

## Converted streams

Heya converts nothing in advance. It works only while the app reads the stream.

- The app has to take HLS. Nearly all do.
- AV1 is converted to H.264 unless the app names AV1 among what it plays. Many televisions have no decoder for it, and then it stutters.
  An app that takes no stream gets the file as it is.
- An administrator can say what a device can and cannot play, under **Settings** → **Users** → **Signed-in devices**. That wins over what the app says.
- A subtitle that is a picture, as on a Blu-ray, is drawn into the video.
- The first text subtitle from inside a large file can take minutes, because Heya has to read the whole file.
- A film that stays paused for four hours ends. Start it again to resume.
- Devices with the same app and the same device name count as one device for the streams at once.
  One sign-in has at most eight converted streams, or fewer when the account has a lower limit. The oldest ends.

## What does not work

A film that lies in several files does not play to its end in these apps.
Live TV and watching together are missing.

## Apps that were tried

| App | Result |
| --- | --- |
| [jftui](https://github.com/Aanok/jftui) 0.7.7, for a terminal | Films and series: signing in, browsing, search, playing, seeking, a subtitle file, resuming, marks and the next episode work |
| [Jellyfin Web](https://github.com/jellyfin/jellyfin-web) 12.4, in Chrome | Films and shows work: signing in, the home page, search, watched marks, favorites, playing a file as it is and a converted one, seeking, resuming, the next episode, another audio track, both kinds of subtitle and a lower quality. Three people with different rights played at once. Pictures show, and music does not appear |
| [Feishin](https://github.com/jeffvli/feishin) 1.17.0, its web version | Music works: signing in, browsing, search, playing, seeking, the next song, lyrics, favorites and playlists. Some covers are missing. Its desktop version was not tried |
| [Infuse](https://firecore.com/infuse) 8.5.13, on a Mac and an Apple TV | Shows work: signing in, browsing, pictures, playing an episode as the file is, and skipping the intro that Heya knows. An episode stopped on the Mac went on at the same place on the Apple TV. Films and subtitles were not looked at |
| [Wholphin](https://github.com/damontecres/Wholphin) 1.1.2, on Android TV | Shows work: signing in, the home page, browsing, playing an AV1 episode as a converted stream, and its subtitles. Resuming was not looked at. Films were not looked at |
| [CrustyFin](https://github.com/denindavis01/CrustyFin) 1.0.1, for a computer | Its window was not tried. The part of it that talks to the server was, with invented films: signing in, the home page, films, series, music lists, playing a file as it is, subtitles, the pictures over the seek bar, marks, and controlling one device from another work. Its pages for administrators stay hidden, and it shows no chapters |

Feishin plays songs through the address for downloads. So the account needs the right to download.
The browser stops web apps that run on another address, such as Feishin's web version. Apps for a computer or a phone are not affected.

After a change from a text subtitle to a picture subtitle, Jellyfin Web can show the old line once more.
No app for a phone was tried yet, and for a television only Infuse and Wholphin.
Dolby Vision, and HEVC video that an app gets without conversion of the picture, were not tried with an app either.
Text subtitles from inside a file were tried with a slow source, and not with a large film.

## When an app fails

Some apps, such as Wholphin, can send their own log to the server. Heya keeps the newest 20 as files in `app-reports` in its data directory, with up to 1 MB each.
Such a log can name titles, addresses and accounts. Read it before you pass it on.

## Pictures

Many apps ask for a picture without saying who is signed in.
So Heya gives each picture a tag with a secret code, and the app sends the tag back.
Some apps drop the tag, such as Fladder, Kodi, Feishin and Finamp.
For those apps, Heya checks for an active Jellyfin sign-in at the same network address within the last hour. Each signed request renews that hour.
Every account seen there must have access to the library. If any of those accounts has an age limit, the app must send a tag or a token. The same applies to titles rated 16 or higher.

Behind a [proxy](admin.md#home-networks-and-trusted-proxies) that Heya does not trust, these apps get no pictures, because Heya cannot tell who is behind it.

Whoever gets such an address from somebody can see the pictures of that one title or person, and nothing else.
The address works for one to two weeks.
To end it at once, sign the app out.
It also ends when the account is disabled, its password changes, or it may no longer see the title.

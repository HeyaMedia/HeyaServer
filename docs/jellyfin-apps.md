# Jellyfin apps

Apps made for Jellyfin can show and play the films and series in Heya.
This is not ready. Heya does not let an administrator turn it on yet.

## What works

- Sign in with the name and the password of the Heya account
- Browse films, series and collections, and search
- Play the original file, seek, and resume where another device stopped
- Subtitles in the file and beside it
- Mark as watched and as a favorite

The app follows the rights of the account: its libraries, its age limit, its streams at once and downloads.

## What does not work

Jellyfin apps get the original file. An app that cannot play it shows an error.
Heya does not make a smaller copy for these apps, so choosing another quality in the app has no effect.
A film that lies in several files does not play to its end in these apps.
Music, live TV, and watching together are missing.

## Apps that were tried

| App | Result |
| --- | --- |
| [jftui](https://github.com/Aanok/jftui) 0.7.7, for a terminal | Films and series: signing in, browsing, search, playing, seeking, a subtitle file, resuming, marks and the next episode work |

jftui never asks for another quality.
No app for a phone or a television was tried yet.

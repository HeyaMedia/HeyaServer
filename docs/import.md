# Import playlists and history

People can bring playlists from Plex, Spotify, YouTube Music and playlist files into Heya. They can also take over what they watched and played in Plex.

For ListenBrainz and Last.fm, see [their own page](listening-services.md).

## Contents

- [Connect Plex](#connect-plex)
- [Import and follow playlists](#import-and-follow-playlists)
- [Write to Plex](#write-to-plex)
- [Take over the history from Plex](#take-over-the-history-from-plex)
- [Playlists from a file](#playlists-from-a-file)
- [Recovery](#recovery)

## Connect Plex

1. Open **Settings** → **Import and export**.
2. Choose **Sign in with Plex** and allow Heya on the Plex website.
3. Choose your Plex server.
4. Look at the preview of a playlist, and import it.

An administrator's choice adds the Plex server to Heya. Other people can choose only a server that is already there.

Heya keeps the token of that one server, encrypted, and forgets the token of the Plex account. It sends no token before the chosen server has proved its identity.

An administrator can also add a Plex server by its address, with port 32400. This needs a sign-in with a password. An address outside the home network must use HTTPS.

## Import and follow playlists

Songs become a playlist. Films and episodes become a list. Heya finds each entry by the first of these that fits:

1. The end of its path and the size of the file
2. An ID, such as one from MusicBrainz or IMDb
3. Title, artist or show, and length. Several fits are `unsure`.

- An entry without a file here takes its place after a scan has added the file.
- If Plex names a library folder in another way, an administrator can enter that name.
- Heya reads a linked playlist again every hour when it changed in Plex.
- A removal of more than 20 entries, or of more than a quarter, waits for the owner.

The number of entries in the overview is approximate, because Plex also counts entries whose file is gone.

## Write to Plex

The server can write changes of a playlist back to Plex. The client does not offer this yet, because nobody has tried it with a real Plex server.

Writing is off for every playlist. To turn it on, the owner looks at a preview of the changes in Plex and confirms it.
Heya never writes to a playlist that follows rules, or that the account may not change in Plex.

- **Before the first change:** Heya keeps what the playlist held. The owner can put it back, which also turns writing off.
- **Removals:** A title goes in Plex only when the owner removed it in Heya. A missing, hidden or deleted title stays in Plex.
- **Additions:** Heya adds a title only when Plex has the same file or the same ID.
- **Order:** When both sides changed it, the order in Heya wins.
- **Large removals:** More than 20 entries, or more than a quarter, wait for the owner. A refusal turns writing off.

A write continues when the app closes.

## Take over the history from Plex

Heya can read what a person watched and played in Plex: watched marks, positions, play counts and dated plays. It only reads Plex for this.

The preview runs the whole import and takes it back, so its numbers are exact.

- The import never makes a title less watched, and never moves a position back.
- A newer mark in Heya stays.
- The same play counts once. Two plays are the same when they lie within the length of the title and one minute.
- A count without dates raises the play count and adds nothing to the history.

One undo takes back what imports brought, as long as the titles did not change since.
An account with an age limit, or without access to every library, sees only numbers for titles that were not found.

## Playlists from a file

No account at the other service is necessary. Heya shows a preview first and makes only the playlists that you choose.

| File | What Heya reads |
| --- | --- |
| The account data of Spotify, as a ZIP or one of its files | `Playlist1.json` and the files after it, and the liked songs in `YourLibrary.json` |
| Google Takeout with YouTube and YouTube Music, as a ZIP | The playlists |
| CSV with a heading and one song in each row | Title, artist, album, length in milliseconds and playlist |
| M3U and M3U8 | The path, and the names in `#EXTINF` |

- Google writes no titles into a playlist. Heya takes them from the music library and the watch history in the same ZIP. Export the history as JSON. Songs without a name count as `unnamed`.
- Heya also tries a title without words such as `- 2011 Remaster`, and with the first artist only. A live version or a remix never replaces the song.
- The whole path in an M3U file below the library folder must agree. Heya compares paths and never opens them.
- A missing song keeps its place until a scan adds it.
- Heya does not keep the file. After a restart of the server, choose it again. Finished playlists stay.

A file can have up to 64 MB and one million entries. A playlist can have 10,000 songs.

Clients send the file to `POST /v1/services/file/runs?name=FILE` and then call `POST /v1/services/file/runs/{run}/import`.

## Recovery

| Code | Meaning |
| --- | --- |
| `server_unreachable` | Plex did not answer. The list stays as it is. |
| `empty_answer` | A playlist that held titles came back empty. Heya changes nothing. |
| `storage_unavailable` | A library folder does not answer, or missing files wait for an answer. Heya writes nothing to Plex. |
| `write_unfinished` | A write stopped halfway. The next run finishes it. |
| `remote_changed` | The playlist changed in Plex during a write. Turn writing off, and on again after a look at it. |
| `file_too_large` | The file is over a limit. |

## Source

- [Services](../crates/imports/src/services.rs)
- [Plex](../crates/imports/src/services/plex.rs) and [playlist files](../crates/imports/src/services/files.rs)
- [Tests](../tests/service/plex_import.rs)

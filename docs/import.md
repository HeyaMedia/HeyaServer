# Import from Plex and from files

A person brings their Plex playlists into Heya and can keep them up to date.
Heya writes to a playlist in Plex only when its owner turns that on.

## Set up

1. A person presses Sign in with Plex and allows Heya on the Plex website.
2. Heya shows the servers that this Plex account can reach. The person chooses
   one. An administrator's choice adds it to Heya; another account can choose
   only a server that is added already.
3. Heya tries the addresses that plex.tv names, those at home first, and keeps
   the first one where the chosen machine answers. It sends no token before
   that. It keeps the token of that one server, encrypted, and forgets the token
   of the Plex account. Only an administrator's sign-in moves an added server to
   a new address.
4. The person previews or imports playlists. Songs make a playlist, movies and
   episodes make a list.

An administrator can also add a server by its address, such as
`http://192.168.1.2:32400`. This needs a password sign-in; an API token cannot do
it. Plain `http` is for addresses at home only. Elsewhere the address must use
`https`.

## Matching

An entry is matched by the first of these that fits, among the titles that the
account may see:

1. The end of its file path and the size of the file.
2. An outside ID, such as a MusicBrainz or IMDb ID.
3. Title, artist or show, and length. Several fits are `unsure`.

A missing entry takes its place in the list after a scan has added its file.
An administrator can enter how Plex names a library folder when the paths do
not show it.

## Following

Linked lists are read again every hour when they changed in Plex. A removal of
more than 20 entries, or more than a quarter of the list, waits for the person.

If Plex does not answer, the run reports `server_unreachable` and the list
stays as it is.

The number of entries in the list of playlists is approximate: Plex also counts
entries whose file is gone.

## Writing to Plex

Writing is off for every playlist. To turn it on, the owner reads a preview of
what is added, removed and moved in Plex, and confirms it. A playlist made by
rules, or one that the account may not change in Plex, is never written.

- Before the first write, Heya keeps what the playlist held in Plex. The owner
  can put it back. Writing is off afterwards.
- A title is removed in Plex only when the owner removed it in Heya. A title
  that is missing, hidden from the account or deleted stays in Plex.
- A title new in Heya is added in Plex only when Plex has the same file or the
  same outside ID. Else it stays in Heya.
- When both sides changed the order, the order in Heya wins.
- A removal of more than 20 entries, or more than a quarter, waits for the
  owner, who sees the titles in the preview. A no turns writing off.
- A playlist that held titles and answers with none is left alone
  (`empty_answer`).
- Nothing is written while a library of the account has held files or a folder
  that does not answer (`storage_unavailable`), or while Plex does not answer.
- Heya sends Plex one request at a time.
- A write goes on when the app that asked for it closes. One that stops
  halfway, with the server or by an error, is finished by the next run; until
  then a preview answers `write_unfinished`. If the playlist was changed in Plex
  meanwhile, nothing more is written: the link waits with `remote_changed`, and
  the owner turns writing off.

## Playlists from a file

A person can bring playlists from a file, without an account at the other
service. `POST /v1/services/file/runs?name=<file>` takes the bytes, up to 64 MB,
and answers with a preview. `POST …/runs/{run}/import` makes the playlists that
the person wants. Nothing is made before that. The server reads one file at a
time, and refuses more than a million objects, cells and lines in it
(`file_too_large`), since each takes much more memory than room in the file.

| File | What is read |
| --- | --- |
| The account data of Spotify, as a ZIP or one of its files | `Playlist1.json` and its siblings, and the liked songs of `YourLibrary.json` |
| Google Takeout with YouTube and YouTube Music, as a ZIP | The playlists. They name each video by a number only |
| CSV with a heading and one song in each row | Title, artist, album and length in milliseconds, and the playlist if there is a column for it |
| M3U and M3U8 | The path, and the names of `#EXTINF` |

- Google writes no titles into a playlist. Heya takes them from the music
  library and the watch history (as JSON) in the same ZIP. A song that neither
  names is counted as `unnamed` and is left out.
- Heya knows a file by what it holds, since Google translates its names.
- Shops add words to a title, such as `- 2011 Remaster`, and list all artists.
  When the full names find nothing, Heya tries without such words and with the
  first artist. A live version or a remix never stands in for the song.
- A path in an M3U file is compared with the paths in the libraries, never
  opened. The whole path below the library folder must agree.
- A missing song keeps its place, as with Plex, until a scan adds it. The file
  is not kept, so there is nothing to follow.
- A run is in memory only. After a restart of the server the person chooses the
  file again; finished playlists stay.
- An account keeps at most 50,000 rows of previews. A playlist holds 10,000.

## Tests

`cargo test -p heya --test service -- --ignored playlists_from_files` covers the
way from a file to a playlist.
`cargo test -p heya --test service -- --ignored plex_` runs the import against
an imitation of Plex. `HEYA_PLEX_TV_URL` points the sign-in at an imitation of
plex.tv and accepts an address on this computer only.

## What was watched and listened to

A person brings over, once and by hand, what their Plex user watched and
listened to: watched marks, resume points of films and episodes, play counts,
and the dated history where Plex shows that it is this user's. Heya only reads
Plex for it.

A preview runs the whole import and takes it back, so its numbers are those of
the import. The import never makes anything less watched and never sets a resume
point back. A mark that is newer in Heya stays. A play within its length and a
minute of a play in Heya is the same play. A count without dates stays a count:
it raises the play count to Plex's and adds nothing to the history.

One undo takes back what imports brought: their plays, and each title that is
still as the last import left it. An account with an age limit, or without every
library, gets numbers for the titles that were not found, without their names.

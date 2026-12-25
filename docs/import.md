# Import from Plex

A person brings their Plex playlists into Heya and can keep them up to date.
Heya only reads Plex.

## Set up

1. An administrator adds the Plex server by its address, such as
   `http://192.168.1.2:32400`. Heya asks the server who it is, without a token.
   This needs a password sign-in; an API token cannot do it. Plain `http` is for
   addresses at home only. Elsewhere the address must use `https`.
2. A person signs in with a PIN on the Plex website. Heya keeps the token of
   that one server, encrypted, and forgets the token of the Plex account.
3. The person previews or imports playlists. Songs make a playlist, movies and
   episodes make a list.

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

## Tests

`cargo test -p heya --test service -- --ignored plex_` runs the import against
an imitation of Plex. `HEYA_PLEX_TV_URL` points the sign-in at an imitation of
plex.tv and accepts an address on this computer only.

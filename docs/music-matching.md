# Music matching

This page explains how Heya sorts music into artists, albums and songs, and how it finds their records. Read it when an artist, an album or a song is in the wrong place.

[Metadata and matching](enrichment.md) explains the general rules. To correct a match, see [Correct matches and details](matching.md).

## Contents

- [Good tags](#good-tags)
- [Albums and songs](#albums-and-songs)
- [Artists with one name](#artists-with-one-name)
- [Compilations and credits](#compilations-and-credits)
- [Names that Heya reads in its own way](#names-that-heya-reads-in-its-own-way)
- [Two entries of one artist](#two-entries-of-one-artist)

## Good tags

These tags help most: artist, album artist, album, title, disc and track number, year, and the IDs from MusicBrainz. A tagger such as MusicBrainz Picard writes all of them.

| Tag | What it identifies |
| --- | --- |
| Release group ID | The album |
| Release ID | One edition of the album |
| Recording ID | The song |
| Recording code (ISRC) | The song, when title and length agree |
| Apple Music or Deezer number | The song or album in the store |

Tags can be wrong. Heya compares each ID with the names and lengths, and does not use one that the files contradict.

A song whose tags name a store record stays unmatched when that record disagrees. The reason is `store_length_differs`, `store_code_differs`, `store_title_differs` or `store_artist_differs`.
The length may differ by 2.5 seconds, or by 10 seconds when the title and the recording code agree.

After you change tags, scan the library again.

## Albums and songs

### An album

An album matches when a record of the matched artist has the same title and a compatible year. IDs in the tags come first.

When Heya first uses a record, it compares the songs. If no song agrees with any track, the album goes to review with `album_tracks_differ`.

If title and year do not settle an album, Heya compares the songs of possible records by title and length. All songs must agree. For eight songs or more, two thirds are enough when no other record holds half of them.

### A song

A song takes the recording at its place in the matched edition. Title, artist and disc must agree. A shared recording code and a length within 1.5 seconds also prove a translated title.

Without a tagged recording ID, Heya looks at the track lists of the album:

- **One candidate is on the list:** The song gets it, if the lengths are within two seconds and both titles name the same version.
- **No candidate is on the list:** The song gets the one recording with its title and length.
- **Several candidates fit:** A file that says explicit or clean gets that recording. Otherwise the recording on the most editions wins. A tie goes to review.

A version such as "live" or "instrumental" must agree. "(Original Mix)" equals the bare title, if no other version of the song has that length.
Songs without a length stay in review.

`recording_choice` on the song says which rule decided: `album_track`, `most_editions`, `advisory`, `same_song` or `only_candidate`.

### A single by several artists

A file may name one artist of a joint single. Heya accepts the record only when the ID of that artist is on the album and on the song, and when the single has one track in one edition. Year, title, number and length must agree too.

## Artists with one name

One artist folder can hold several artists with the same name. Heya tells them apart by the MusicBrainz ID of the album artist in the tags.

- The ID on most albums keeps the name, if it has at least twice the albums of the next one.
- An album that names only another ID goes to its own artist with the same name.
- Albums without an ID, or with several, stay with the first artist.
- If no ID leads, Heya keeps one artist without an ID.

### A wrong ID in the tags

A tag can name another artist of the same name. After matching, Heya compares each matched artist with the artist credits of its matched albums.
The artist moves to the credited artist only if all of these are true:

- No matched album credits the artist that the tag chose.
- The albums that credit an artist of this name agree on one other MusicBrainz ID.
- At least two albums say so, or one album that was matched by its own MusicBrainz ID in the tags.
- No album of the artist is still waiting for a match.

A later scan does not restore the wrong ID. An artist that an administrator chose never changes.

An ID can also belong to an artist with another name, for example a guest. If no name or alias of that record is like the name in the files, Heya does not use the ID. A name in another script decides nothing.

### Two artists in one entry

One entry can hold the albums of two artists with the same name. The bound artist and the other artist must both be on MusicBrainz, under different IDs.
An album moves to the other artist only if all of these are true:

- Its matched record credits one main artist, with the same name or a known alias. Featured artists do not count.
- The record credits the other artist's MusicBrainz ID, or at least two albums of the credited record are in the discography of one MusicBrainz artist of that name.
- No album of the credited record is in the discography of the bound artist.

The other artist gets its own entry. The albums and songs keep their IDs, so plays, ratings and playlists stay.
Albums with several main artists, unmatched albums and albums that an administrator placed stay. So do entries that an administrator chose.
A later scan does not move them back.
If every album of an entry belongs to the other artist, the whole entry moves to that artist instead.

Guests without albums of their own stay as they are.

### Artists that only their albums identify

An artist without a match takes the record that the matched albums credit. Every matched album must credit that one main artist, and the name must be its title or an alias.

## Compilations and credits

### Performers on compilations

Some files name only "Various Artists" as the artist of the song. If the tags name somebody else as well, that is the performer.
If not, Heya takes the artists that the matched record credits. It uses the artist that the library has, by its ID or by a name that means only one artist, and adds one that is missing.
A song stays without a performer if a name could mean several artists.
The performers go when the song gets another match. They are no evidence for a match. Names in the tags replace them.

### Names with several people

A tag such as "A, B" counts as two people only when each of them is known. A name that a sign joins, such as "A & B", stays whole until MusicBrainz was asked whether it is one artist.
Heya gives a credited name an ID only when the whole library has one ID for that name, and that ID has the same role on the same song or album.

## Names that Heya reads in its own way

Many libraries hold files from the same tools, so Heya knows their habits.

- A track artist such as `Name Sound System (N.S. System)`, on an album by `Name Sound System`, is the album artist. The initials must spell the name.
- A source mark at the end of a folder name does not count, such as `-WEB`, `-CD`, `-CDM` or `-CDS`. Heya also tries tagged album titles without such a mark, and the songs must prove the match.
- A catalog number before the title does not count: `ABC123 Artist - Title` reads as `Title` when `Artist` is the album artist.
- Some tools write Deezer numbers in the form of MusicBrainz IDs. Heya reads the number. Title and length must still agree.
- Folders such as `Artist - Album - 2020 - Title` count only when tags do not name the song.
- A folder such as `CD 2 - Live` below an album folder is a part of that album, unless its tags name another album.

## Two entries of one artist

Heya joins two artist entries of one library when both hold the same record and their names prove it:

- The record lists both names, as its title, an alias or a translation.
- Or the names are the same, apart from case, accents, punctuation, `&` for `and`, and a leading `The`.

Each entry also needs proof beside its name, such as an ID in its files or a credit on one of its albums. An entry without proof stays apart.
A match by hand stays, then the entry with the most songs. Heya keeps what a join removed for 90 days in `artist-joins` in its data directory.

## Source

- [Artists](../crates/matching/src/metadata/wrong_artists.rs) and [joint names](../crates/matching/src/metadata/joint_artists.rs)
- [Track lists](../crates/matching/src/metadata/listed.rs)
- [Performers](../crates/matching/src/metadata/performers.rs)
- [Editions](../crates/matching/src/metadata/album_editions.rs)

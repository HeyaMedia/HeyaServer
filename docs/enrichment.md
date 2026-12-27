# Metadata and matching

Heya gets titles, texts, pictures and credits from Heya Metadata, a service that many servers can share. This page explains what a server sends there and how it matches your files.

To correct a match, see [Correct matches and details](matching.md). Music has [more rules](music-matching.md).

## Contents

- [The metadata service](#the-metadata-service)
- [How a match works](#how-a-match-works)
- [Films and series](#films-and-series), [seasons and episodes](#seasons-and-episodes), [episode order](#series-episode-order)
- [Books](#books)
- [Automatic fingerprint matching](#automatic-fingerprint-matching)
- [Titles in search](#titles-in-search), [season lists](#season-lists), [age ratings](#age-ratings)
- [Updates and retries](#updates-and-retries)

## The metadata service

The images of Heya Server use `https://heya.media`. It is open to every server and needs no account, token or setting.

- **What Heya sends:** titles, years, numbers, artist names, lengths and IDs. For songs without a match it can also send an [audio fingerprint](#automatic-fingerprint-matching).
- **What stays here:** file paths, accounts, progress, playlists and your edits.
- **Identity:** For lookups the server sends a random number that it made itself, so that it finds its own answers again. The number says nothing about you or the server.
- **Pace:** The server stays below the speed limit of the service. When the service asks it to wait, lookups wait and go on by themselves.
- **Credentials:** The service holds the keys of the providers. This server needs none of them.
- **Turn it off:** Turn off metadata lookups for a library, set `HEYA_METADATA_URL` to `off`, or set [`HEYA_OFFLINE`](operations.md#settings) for the whole server.

To run a service of your own, see [Heya Metadata](https://github.com/HeyaMedia/HeyaMetadata). Set `HEYA_METADATA_URL` to its address, and `HEYA_METADATA_TOKEN` if its operator gave you a token.

Without the service, scans, playback and saved details keep working.

## How a match works

1. A scan collects evidence: tags, names of files and folders, and [NFO files](library.md#nfo-files-pictures-and-subtitles-beside-the-media).
2. Heya compares the sources. Claims that contradict each other are left out.
3. It asks for the record with an ID when there is one, and searches by title otherwise.
4. It accepts a record only when the evidence points to that one. Everything else goes to [review](matching.md).
5. It then matches the parts, such as seasons and episodes, or albums and songs.

- A scan with the same evidence does not start a new lookup.
- Edits by hand and matches by hand stay.
- A record replaces the saved one only when it arrived as a whole. Until then, the old details stay.

## Films and series

An ID from TMDB, IMDb, TVDB, TVmaze or AniDB identifies a title. Without one, exactly one record must have the same title and year. The title can also be an alias of the record.
A [film without a year](library.md#films) also needs the same runtime.

An AniDB ID can name one part of a series. Heya uses it together with the other IDs.

## Seasons and episodes

Heya matches the parts of a series after the series itself.

| Part | What must agree |
| --- | --- |
| Season | The season number. Season 0 holds specials. |
| Episode with a number | The number in the matched season, and the title when the file has one |
| Episode with an absolute number | A published absolute position in the series. An order that you choose comes first. |

If the evidence fits two records, the episode stays without a match.

## Series episode order

Some series have several ways to count their episodes. Files often use another order than the catalog, above all for anime. Heya keeps each episode, its files and its progress, and only changes where it belongs.

- **Absolute numbers:** The metadata service can publish where a season begins. A file with the number 12 can then become season 2, episode 1.
- **Episode IDs:** A TVDB ID in the NFO file of the episode names it. The ID counts more than a number.
- **Titles:** A file without an ID can be matched by its title, when only one episode of the series has it. Numbers and general titles such as `Pilot` do not count.
- **Several episodes in one file:** Heya counts on from the first one.
- **By hand:** A match or an assignment by hand always stays.

A conflict between the sources leaves the files where they are. [Season numbering](matching.md#season-numbering) lists seasons whose files seem to sit on the wrong episode.

To apply a new order to one series, run `heya metadata backfill --series SERIES_ID`.

## Books

Heya identifies an edition by its ISBN, Open Library edition or ASIN. All files of a book must agree. The number of a work alone is not enough.
An audiobook never takes the record of a printed or electronic book.

A book without a match keeps the details from its file.

## Automatic fingerprint matching

A song that did not match can be found by its sound. Heya computes a fingerprint from up to 120 seconds of audio and asks [AcoustID](https://acoustid.org). The sound itself never leaves the server.

This is off until an administrator connects AcoustID under **Administration > Metadata**. Heya shows a link and a short code. Sign in at AcoustID, approve Heya, and the lookups start. AcoustID wants to know who asks, so each server uses the key of its own owner.

- The server sends the length and the fingerprint of a song, the key of Heya and your key. It asks at most once a second.
- Heya only looks songs up. It submits nothing in your name.
- Your key is stored encrypted and never shown. To remove it, choose **Disconnect**, or withdraw it at AcoustID.
- AcoustID forgets a key that was not used for a year. Heya then asks you to connect again.

This starts only after the artist and the album had their lookup. Each version of a file is asked about once. A person can also start it with **Identify with AcoustID**.

A candidate must pass all these checks:

| Check | Rule |
| --- | --- |
| Score | At least 0.9. |
| Length | At most 3 seconds from the local track. |
| Title | Equal after normalization, without guest credits. With no title, or with a file name as title, the artist must agree. |
| Artist | Equal to one credit or to all credits, when both sides name an artist. |
| Version | Both sides name the same version. |
| Identifiers | The file's recording MBID and ISRC do not disagree. |
| Album | A bound album appears in the release groups of the recording, by ID or title. A recording without release groups passes this check. |

A version is a word such as `remix`, `live`, `instrumental`, `acoustic`, `demo` or `remastered`, or a year. It counts in brackets, after a dash, or at the end of a file name.

Several candidates of one song count as one. Heya takes the recording on the matched album, then the one with the closest length. Two different songs that pass all checks go to review.

## Titles in search

Search also finds the original title and up to 100 aliases of a title.
A song or album whose title is not in Latin letters gets its English and romanized names when the service knows them. Titles in kana or Hangul are also spelled out in Latin letters. Heya uses these spellings for search only.

## Season lists

The calendar and the list of missing episodes need every episode of a series, also those without a file. Heya saves the list of each season with its numbers, dates and titles.
It reads the lists of a running series again after a day, and those of an ended series after 30 days. Anime and series with another episode order have no such list.

## Age ratings

Films and series keep one age rating for each country. When a film has several releases in a country, the cinema rating comes first, then TV and digital, then premieres and discs.

An administrator chooses the country for the server. The default is the United States (`US`). `content_rating_country` names the country of the shown rating.

- A rating by hand comes first.
- A title without a rating of the chosen country shows its US rating.
- [Age limits](admin.md#age-limit) of accounts use these ratings.

## Updates and retries

Heya Metadata publishes which records changed, and the server reads those again. The schedule `metadata_refresh` can also ask [by time](library.md#metadata).

- When the service does not answer, Heya waits longer after each attempt.
- After several failed attempts it stops, and the title has an error. See [Lookup state and retries](matching.md#lookup-state-and-retries).
- What a person asks for goes before work in the background.

| Command | Effect |
| --- | --- |
| `heya metadata sync` | Do one round of lookups and updates now |
| `heya metadata refresh LIBRARY` | Check the matched titles of a library for changes |
| `heya metadata backfill --library LIBRARY` | Queue series, artists and albums whose parts have no lookup yet |
| `heya metadata cached ITEM_ID` | Show the state and the saved record of one title |

## Source

- [Lookups](../src/metadata/items.rs)
- [Parts of a title](../src/metadata/hierarchy.rs)
- [Saved records](../src/metadata/snapshots.rs)
- [Fingerprints](../src/metadata/acoustic.rs)

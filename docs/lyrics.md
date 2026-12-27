# Lyrics

Heya shows lyrics from files beside your music, from the tags of a song and from two online services. It can also translate them. This page explains the sources, the settings and the API.

## Contents

- [Your own lyrics](#your-own-lyrics)
- [Lyrics from online](#lyrics-from-online)
- [Japanese lyrics in Latin letters](#japanese-lyrics-in-latin-letters)
- [Translated lyrics](#translated-lyrics)

## Your own lyrics

Place a UTF-8 `.lrc` file beside the audio file with the same base name.
Without that file, the server reads embedded text lyrics from the audio file on demand.
The lyrics endpoint checks the library grant and file identity. Item details omit the lyrics text.
Then scan the library. Heya accepts files up to 256 KiB and returns up to 4,096 lines.
Each line has `text` and `at_ms`. Plain lyrics have a null time.
The server applies the LRC offset, expands repeated timestamps and orders the lines.
After a file change, HTTP 409 indicates that the library needs another scan.

## Lyrics from online

Heya can ask [Unison](https://unison.betterlyrics.org) and [LRCLIB](https://lrclib.net) for lyrics.
It asks only when somebody opens the lyrics of a song, and only when the library's metadata lookup setting is on.
A service learns the artist, title, album, length and ISRC of the song. It learns nothing about the server or the listener.
The server keeps the answer in its database. It never writes to a library folder.

What shows first:

1. What the account chose for this song
2. Online lyrics with a time for each word, if the song's own lyrics have none
3. The song's own lyrics: the file beside it, then the ones inside it
4. The online lyrics with the best timing

An administrator chooses the services, their order and whether rule 2 applies under **Administration** → **Metadata**, or at `/v1/admin/lyrics`.

Read the lyrics at `GET /v1/items/{id}/lyrics/sheet`. Add `?others=true` to ask the services even if the song has its own lyrics.
Change the choice at `PUT /v1/items/{id}/lyrics/choice` with `show`, `hide`, `shift_ms` or `reset`.
Add `?romanize=true` to either route for Japanese lines in Latin letters.
Show the `credit` with its links below the last line. The licence of Unison requires it.
Show the text as plain text, never as markup.

`GET /v1/items/{id}/lyrics` gives only the lines. Its last line holds the credit, if a service asks for one.
Its `lyrics-source` header is `sidecar`, `embedded`, `catalog`, `unison`, `lrclib` or `none`.

| Answer | Meaning |
| --- | --- |
| `missing` or `[]` | No service has the song. The server asks again after 14 days, or when the tags or the length change. |
| `pending` is `true` | The server still asks. Better lyrics can be there after two seconds. |
| 503 `lyrics_pending` | The same, and the song has nothing to show yet. |
| 503 `lyrics_unavailable` | A service did not answer, and nothing else is there. |

Lyrics that were found are checked again after 30 days.

## Japanese lyrics in Latin letters

`language` on the sheet is `ja` when the lyrics have kana, and `ko` when they have Korean letters.
With `?romanize=true`, Japanese lines and the voices behind them have `romanized`:

| Field | Content |
| --- | --- |
| `text` | The line in Latin letters, such as `ugokenaku natte` |
| `words` | One entry for each entry in `words` of the line, with the same times. An entry can be empty when the one before it has the reading of both. |

If the lyrics bring their own spelling, that one is used. Otherwise the server makes it with a dictionary. Nothing is sent to a service.
The first use downloads the dictionary (11 MB) from GitHub into `models/lyrics` in the data directory. Until it is there, `pending` is `true` and `romanized` is missing.
If the download fails, the server tries again after ten minutes.
Readings in songs are often special, so some words are wrong.
`has_lyrics` is also `true` for a track that the server can still look up.

## Translated lyrics

With `?translate=en`, each line of the sheet has `translation` in that language. Use a code such as `en`, `da` or `pt-BR`.

1. A translation that comes with the lyrics is used first.
2. Otherwise the server uses one that it made before.
3. Otherwise it asks a translator, DeepL or Google. The translator gets the lines of the song, but no title, account or server name.

A line has no `translation` if it has no words or is the same in both languages.

| Field | Meaning |
| --- | --- |
| `translation` | Who made it, in `maker` and `name`. Show the name with the lines |
| `translators` | The translators that this account can use now |
| `untranslated` | Why there is none: `same_language`, `limit`, `not_allowed` or `unavailable` |
| `pending` | `true` while the translator works. Ask again after two seconds |

An administrator stores the keys and limits at `/v1/admin/translation`. Without a key, nothing is sent.
Each translator gets at most 450,000 characters in a month, and each account can use 20,000 in a day. Both can be changed.
The keys are stored encrypted. The server never returns them.

## Source

- [Lyrics](../src/http/client/lyrics/)
- [LRCLIB](https://lrclib.net/docs)
- [Unison](https://unison.betterlyrics.org)

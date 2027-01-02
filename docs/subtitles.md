# Subtitles from online

People can look up subtitles at OpenSubtitles and keep them for everybody on the server. This page explains the setup for administrators and the API for client developers.

Subtitles inside a video or beside it need no setup. [Playback](playback.md#text-subtitles) explains how Heya shows them.

## Set up

1. Create an account at [OpenSubtitles](https://www.opensubtitles.com) and an application key in its profile.
2. In Heya, open **Settings** → **Online services** → **Films and TV** and store the key, the user name and the password.
3. Set how many downloads each account may have in a day. The default is 5.

Heya encrypts the three values, never shows them again and sends them to OpenSubtitles only.

All accounts share the allowance of the OpenSubtitles account. The day begins at midnight in UTC. An account without `may_fetch_subtitles` cannot look up subtitles.

- A search sends the ID of the title, the language, the wishes and a fingerprint of the file. It sends no file name.
- A subtitle that the file already has costs nothing.
- When OpenSubtitles refuses the account, the server waits an hour, or six hours after a refused sign-in. It tries a new account at once.

| Request | Purpose |
| --- | --- |
| `GET /v1/admin/subtitles` | Tells whether an account is stored, and the downloads that each account of the server has in a day |
| `PUT /v1/admin/subtitles` | Stores `api_key`, `username` and `password` together |
| `PATCH /v1/admin/subtitles` | Changes `downloads_per_account_and_day`. The default is 5 |
| `DELETE /v1/admin/subtitles` | Removes the account |
| `GET /v1/admin/subtitles/account` | Signs in and tells the downloads that are left |

An API token cannot change the account.

## Subtitle lookup

`POST /v1/play/{id}/subtitles` accepts a JSON object for an active video playback. The server checks its session, account, library grant, item, source and file stamp.

| `action` | Additional fields | Successful result |
| --- | --- | --- |
| `status` | None | `ready` with `languages` and `preferred`. This checks configuration without contacting the provider. |
| `search` | `language` from `languages[].code`, `hearing_impaired` and `forced` booleans | `matches` with up to 12 `candidates`. An empty array indicates no match. |
| `acquire` | `choice` from one candidate | `acquired` with `track`, the stored `subtitle` ID and the provider's `remaining` allowance, when known. |

The server uses a movie identifier or a series identifier with season and episode numbers.
It prefers The Movie Database (TMDB) and accepts Internet Movie Database (IMDb) identifiers when TMDB identifiers are missing.
It excludes ambiguous episodes, multi-file subtitle sets and results that disagree with the requested flags.
A forced subtitle contains only the foreign-language parts. Both flags require an exact match.

Each choice includes a release label, download count, trusted flag and confidence reason.
`file` also matches the fingerprint from the file size and two 64 KiB windows.
`movie` and `episode` identify the title without confirming the cut or timing.

Only an explicit selection requests a download link. Use the returned track with `POST /v1/play/{id}/tracks` at the current position.
The existing playback contract controls ticket replacement, WebVTT delivery and cue delivery.

- A choice expires after 285 seconds or with the next search, and works once.
- The server keeps search results in memory. Send the search and the download to the same process.
- The server accepts one SubRip file in UTF-8, up to 512 KiB. It refuses archives and redirects.

## Lookup before playback

A film's or an episode's page can use the same lookup without a playback session. It needs the same library access as the player.

`GET /v1/items/{id}/subtitles` returns `file_id` and `subtitles` for one file of the item. The entries have the shape of `subtitle_tracks`.
A `downloaded` object marks a download. Other entries with `external: true` are files beside the video. The rest are embedded tracks.
A file that was never played or inspected is inspected first.

`POST /v1/items/{id}/subtitles` takes the `status`, `search` and `acquire` actions and returns the same results as the player's lookup.
A `choice` works only for the sign-in, item and file that searched for it.

Both requests accept `?file={file}`. Without it, the server uses the saved version, else the first part in its highest resolution.
An item or file that the account cannot see returns HTTP 404. HTTP 422 gives `missing_source`, `encrypted`, `not_playable` or `invalid_language`.

A download appears in the player for that file. Remove it with the request below.

## Stored subtitles

The server keeps each download for its media file. Every account that can see the file gets the track, like a sidecar.
The language preference can select it. An embedded track or a sidecar wins between equal choices.

A downloaded entry in `subtitle_tracks` has `external: true` and a `downloaded` object.

| `downloaded` field | Meaning |
| --- | --- |
| `id` | Stored subtitle ID |
| `provider` | `opensubtitles` |
| `release` | Release name from the provider, or `null` |
| `hearing_impaired` | The search asked for this flag. The track's `forced` field gives the other flag. |
| `removable` | This account can delete it |

`DELETE /v1/files/{file}/subtitles/{id}` removes a downloaded subtitle and returns HTTP 204.
An administrator or the account that downloaded it can delete it. Others get HTTP 403 with `not_permitted`.
Playback of a stream that shows the deleted track stays valid. An open video response can end once.
The next request continues. A later request for that track turns subtitles off.

The WebVTT file is in `HEYA_DATA_DIR/subtitles`, named by its content. The server writes nothing to library paths.
The same text for the same media file stays one track. A media file keeps up to 32 downloads.
A rescan keeps them, also after the media file changes. Delete a track that no longer fits.
A missing subtitle file hides its track. Removal of the media file or library removes the stored file.
The `cleanup` task removes files that remain.

## Failure modes

| Result | Action |
| --- | --- |
| `disabled` | `not_allowed`: the account lacks `may_fetch_subtitles`. Otherwise check `not_configured`, `credentials_rejected` or `missing_identity`. Correct the service configuration or match the title first. |
| `limited` | Wait `retry_seconds`. `quota` means that the server's allowance is used up. `share` means that this account used up its own part of the day. No automatic download retry occurs. |
| `failed` | Search again for `expired`. Choose another release for `invalid_subtitle`. Delete a download for `cache_full`. Check service availability for `unavailable`. |
| HTTP 401 or 404 | Sign in again or reopen the authorized playback. |
| HTTP 409 | The file changed. Reopen playback after the library reflects the current file. |
| HTTP 429 | The server is busy. Keep the current tracks and try again. |

## Source

- [Lookup during playback](../src/http/playback/tracks/discovery.rs)
- [Lookup for an item](../src/http/playback/tracks/item.rs)
- [OpenSubtitles API](https://ai.opensubtitles.com/api-docs)

# Radio and podcasts

Heya plays internet radio and podcasts beside your own media. Each account has its own stations, subscriptions and episode progress. This reference is for client developers.

## Contract

Send a Heya session bearer token to each API route.
Open the returned `stream_url` or `audio_url` directly in the player with no Heya headers.
An account can only read or change its own sources.

| Method and path | Request | Result |
| --- | --- | --- |
| `GET /v1/radio` | `limit`, `offset` | Radio station page, favorites first |
| `POST /v1/radio` | `title`, `stream_url`, optional `genre`, `description`, `country`, `image_url`, `favorite` | Saved station |
| `GET /v1/radio/directory` | optional `q`, `tag`, `country`, `offset` | Public stations, most played first |
| `POST /v1/radio/plays` | `title`, `stream_url`, optional `image_url`, `station_id`, `station_uuid` | 204 |
| `GET /v1/radio/plays` | optional `limit` from 1 to 50 | Stations the account played, newest first. The default is 20 |
| `GET /v1/radio/directory/countries` | | Countries of the public directory with their station counts |
| `GET /v1/radio/now-playing` | `url` of a stream | `artist` and `title` that the stream names now, or `null` |
| `POST /v1/radio/directory/{stationuuid}/click` | | 204 |
| `PUT /v1/radio/{id}/favorite` | `favorite` boolean | Updated station |
| `DELETE /v1/radio/{id}` | | 204 |
| `GET /v1/podcasts` | `limit`, `offset` | Podcast page, subscriptions first |
| `GET /v1/podcasts/directory` | optional `q`, `category`, `country` | Public shows for a search, or the chart |
| `GET /v1/podcasts/preview` | `feed_url` | The show and its 20 latest episodes, without saving it |
| `POST /v1/podcasts` | `feed_url`, optional `subscribed` | Imported or existing podcast |
| `PUT /v1/podcasts/{id}/subscription` | `subscribed` boolean | Updated podcast |
| `POST /v1/podcasts/{id}/refresh` | | Updated podcast and locally saved episodes |
| `DELETE /v1/podcasts/{id}` | | 204 |
| `PUT /v1/podcasts/{id}/played` | `finished` boolean, optional query `return_item=true` | Changed episode count and undo token |
| `POST /v1/podcasts/{id}/played/undo` | `undo` UUID | Restored and skipped episode counts |
| `GET /v1/podcasts/{id}` | | Show summary, episode counts and the next episode |
| `GET /v1/podcasts/{id}/episodes` | `limit`, `offset` | Episode page, most recent publication first |
| `GET /v1/podcasts/{id}/episodes/{episode_id}/chapters` | | Chapters with `start_ms` and `title`, empty when there are none |
| `PUT /v1/podcasts/{id}/episodes/{episode_id}/progress` | `position_ms`, `finished` boolean | Saved progress |

Mark a whole podcast with one request. The server updates all saved episodes, including those outside the current page.
The response contains `changed` and `undo`. An unchanged operation returns zero and null.
With `return_item=true`, the response also includes the show fields, `total_count`, `watched_count`, `started_count`, `watch_state` and `next`.
`next` is the UUID of the most recently started unfinished episode, or the latest unplayed episode.
The summary includes the complete episode record in `next_episode`, even when the episode falls outside the current page.
When all episodes are finished, `next` and `next_episode` are null.
Heya reads the chapters of an episode when a client first asks: from the `podcast:chapters` file of the feed, from the tags of the audio file, or from a list of times in the notes that begins at 0:00. The first answer can take some seconds, so do not wait for it before playback.

After Undo or a playback change, use `GET /v1/podcasts/{id}` to refresh the summary.

Send `{"undo":"<UUID>"}` to the same show's undo route within ten minutes.
A newer bulk change replaces the token. Undo preserves any positions that changed after the original request.
The response counts `restored` and `skipped` episodes. An expired or reused token returns zero for both counts.
Refresh the visible pages after a change.

A page contains `items` and `next_offset`. The last page returns `next_offset: null`.
A station contains `id`, `title`, `stream_url`, `genre`, `description`, `country`, `image_url`, and `favorite`.
A podcast contains `id`, `title`, `feed_url`, `publisher`, `summary`, `image_url`, `language`, and `subscribed`.
An episode contains `id`, `title`, `summary`, `published_at`, `duration_seconds`, `audio_url`, and `progress`.
Progress contains `position_ms`, `finished`, and `updated_at`. An untouched episode has null progress.

The directory routes read radio-browser.info and Apple Podcasts. The server sends only the search text and filters, never the account.
They leave out stations and shows that Heya cannot open. `saved` holds the ID of the account's entry with the same address.
To add a result, post its details to `POST /v1/radio` or its `feed_url` to `POST /v1/podcasts`.

Call the recording route when a station starts to play, not when the listener selects it.
The server keeps one entry for each account and stream. Another play moves it first and updates its title and picture.
A removed saved station stays in the list with `station_id` null and still plays.

The now-playing route reads the stream's ICY metadata up to the first title and passes on no audio.
The answer is `null` for a stream without titles, such as HLS. The server keeps it for ten seconds for each address.
Ask again after about 20 seconds.
When a listener plays a directory result, send its `stationuuid` to the click route. radio-browser.info gets the ID and nothing about the account.
Saved stations do not keep this ID.
The directory skips a genre tag that only names the station's country.

A preview saves nothing in the database. The server keeps the feed for ten minutes, and `POST /v1/podcasts` uses that copy.
Episode IDs in a preview are the IDs the episodes have once the show is saved.

Adding the same station URL updates the existing account entry.
Adding the same feed URL returns the saved show and applies the supplied subscription setting.
Set `subscribed` to false to retain episode progress. Delete the podcast to remove its episodes and progress.
Refresh a saved show to import newer entries. Feed refresh preserves progress for retained episode identities.

## Defaults

Listing defaults to 50 entries. Use a limit from 1 to 100 and an offset from 0 to 500.
Each account can save 128 stations and 64 podcasts. Each podcast retains up to 500 episodes.
The importer accepts UTF-8 RSS and Atom and keeps up to 200 playable entries per refresh.
New entries and episodes with progress have priority when the retention limit is reached.
The server keeps directory answers for 15 minutes. Podcast charts default to the United States.
New podcasts default to subscribed. New stations default to unfavorited.

## Failure modes

A source outside the account returns 404. Exceeding the station or podcast limit returns 409.
Each account can attempt one feed import every ten seconds and read 20 previews a minute. A recently fetched show can refresh after one minute.
A directory that does not answer returns 502 with `directory_unavailable`.
The importer accepts public HTTPS on port 443 and validates all resolved addresses before connecting.
It pins the approved addresses for each request and validates up to three redirects.
The importer reads a feed as it arrives and stops after its first 200 episodes, or after eight seconds or 32 mebibytes. It rejects document type declarations and ignores unsupported enclosures.
The server validates radio and enclosure destinations for direct playback. The player retrieves the media.

## Source

- [Listen routes](../src/http/listen.rs)
- [Feed importer](../src/http/listen/feed.rs)
- [Feed preview](../crates/personal/src/http/listen/preview.rs)
- [Now playing](../crates/personal/src/http/listen/nowplaying.rs)
- [Recently played](../crates/personal/src/http/listen/plays.rs)
- [Destination validation](../src/http/listen/net.rs)
- [IANA IPv4 special-purpose registry](https://www.iana.org/assignments/iana-ipv4-special-registry/)
- [IANA IPv6 special-purpose registry](https://www.iana.org/assignments/iana-ipv6-special-registry/)

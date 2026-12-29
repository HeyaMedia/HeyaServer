# ListenBrainz and Last.fm

Heya can send the songs that you play to ListenBrainz and Last.fm, and bring your old listens from there. It can also sync playlists with ListenBrainz. This page explains what leaves the server, and the API.

Each person connects their own account under **Settings** → **Import and export**. Nothing is sent before that. Last.fm also needs an [API key](admin.md#lastfm-api-key) from the administrator.

## Contents

- [ListenBrainz](#listenbrainz): what the server sends, delivery and loved songs
- [Last.fm](#lastfm)
- [Import your history](#import-your-history)
- [Sync playlists with ListenBrainz](#sync-playlists-with-listenbrainz)

## ListenBrainz

Your user token is on your settings page at ListenBrainz.
These requests require a password sign-in.

| Request | Behavior |
| --- | --- |
| `GET /v1/account/scrobbling` | Returns `listenbrainz` and `lastfm`, each a connection or `null`, and `lastfm_available` |
| `PUT /v1/account/scrobbling/listenbrainz` | Checks `token` with ListenBrainz, stores it and returns the connection |
| `DELETE /v1/account/scrobbling/listenbrainz` | Forgets the token and state. Returns HTTP 204. |

The connection has the following fields.

| Field | Value |
| --- | --- |
| `user_name` | ListenBrainz user that owns the token |
| `since` | UTC timestamp of the connection |
| `last_sent_at` | UTC timestamp of the last accepted listen, or `null` |
| `waiting` | Completed songs that are not sent yet |
| `refused` | `true` when ListenBrainz refuses the token |

The server seals the token and never returns it.

### What the server sends

The server sends one listen for each completed song. The [listening progress](client.md#listening-progress) rule decides when a song is complete.
It sends songs that complete after you connect. It never sends earlier history, films, episodes or audiobooks.

| Field | Value |
| --- | --- |
| `listened_at` | Time when the song started |
| `track_name` | Track title |
| `artist_name` | Track artists, or the album artist when the track has none |
| `release_name` | Album title |
| `additional_info.media_player` | `Heya` |
| `additional_info.duration_ms` | File duration, when known |
| `additional_info.recording_mbid` | MusicBrainz recording ID, when known |
| `additional_info.release_mbid` | MusicBrainz release ID, when known |
| `additional_info.artist_mbids` | MusicBrainz artist IDs, when known |

The server sends nothing else about the song, you or your devices. It does not send device names, library names, file paths, the server address or your user name.
The request carries your token and the user agent `heya`. ListenBrainz also sees the public network address of the server.

### Delivery

A worker sends the listens, at most 100 in each request. Playback never waits for ListenBrainz.

- The worker retries after a network error, HTTP 429 or a server error. It follows the `X-RateLimit-Reset-In` header after HTTP 429.
- ListenBrainz can receive a listen twice. It removes copies with the same time and track.
- The server drops a listen that ListenBrainz rejects as invalid. It still sends the others.
- After HTTP 401, the server stops and sets `refused`. Listens wait until you store a new token.
- A new token of the same ListenBrainz user keeps the waiting listens. A token of another user starts a new connection and drops them, as `DELETE` does.

### Loved songs

The server sends each loved song as ListenBrainz feedback with score 1. Removing the love sends score 0.
It does not import loves. It skips a song without a MusicBrainz recording ID, and albums and artists.

A new connection sends loves.
Loves made before the connection are not sent.

Turn it on or off with `PATCH /v1/account/scrobbling/listenbrainz`:

```json
{"loves":false}
```

The answer is the connection, which includes `loves`. HTTP 409 `not_connected` means that no token is stored.

### Send songs you already love

A connection sends only later loves. To send the songs that you love now, ask once for each service:

| Request | Result |
| --- | --- |
| `POST /v1/account/scrobbling/listenbrainz/loves` | Queues every loved song for ListenBrainz |
| `POST /v1/account/scrobbling/lastfm/loves` | Queues every loved song for Last.fm |

The request has no body. The server never does this on its own. It answers HTTP 202:

```json
{"queued":120,"already_waiting":0,"skipped":3}
```

| Field | Songs |
| --- | --- |
| `queued` | Added to the queue by this request |
| `already_waiting` | Already in the queue. They are not sent twice. |
| `skipped` | ListenBrainz needs a recording ID, and Last.fm needs an artist and title |

The request includes the loved songs of libraries that you can read. It does not queue albums, artists or removed loves.
A song that was sent before is sent again. HTTP 409 `not_connected` means that the service is not connected.
HTTP 409 `loves_off` means that sending loves is off. ListenBrainz sends completed listens after the waiting loves.

## Last.fm

An administrator first enters the server's [Last.fm API key](admin.md#lastfm-api-key). `lastfm_available` then is `true`.

| Request | Behavior |
| --- | --- |
| `POST /v1/account/scrobbling/lastfm/authorize` | Returns `url` and `token`. Open `url` and allow the server. |
| `PUT /v1/account/scrobbling/lastfm` | With `{"token":"…"}`, stores the session and returns the connections |
| `PATCH /v1/account/scrobbling/lastfm` | With `{"loves":false}`, stops sending loves |
| `POST /v1/account/scrobbling/lastfm/loves` | [Queues the songs that you already love](#send-songs-you-already-love) |
| `DELETE /v1/account/scrobbling/lastfm` | Forgets the session and state. Returns HTTP 204. |
| `POST /v1/account/scrobbling/lastfm/import` | Starts the history import. Returns HTTP 202. |
| `GET /v1/account/scrobbling/lastfm/import` | Returns the import progress |

The `lastfm` connection has the same fields as the ListenBrainz connection.
Delivery, loved songs and the history import work as they do for ListenBrainz, with these differences.

- A request holds at most 50 listens.
- A listen carries `artist`, `track`, `timestamp`, `album`, `duration` and the recording `mbid`, and nothing else about you or the song.
- Last.fm identifies a loved song by artist and title, so a recording ID is not needed.
- When a song starts, the server also sends it as the current song. A failed call is not repeated.
- Last.fm removes old listens. A listen that it ignores still counts as sent.
- There is no playlist sync. The Last.fm API has no playlist methods.

The server seals the session key and never returns it.

## Import your history

A connected account can add its past listens to Heya. These requests are for ListenBrainz. [Last.fm](#lastfm) has the same ones.

| Request | Result |
| --- | --- |
| `POST /v1/account/scrobbling/listenbrainz/import` | Starts the import. Returns HTTP 202 and the progress. It also returns the progress if an import runs. |
| `GET /v1/account/scrobbling/listenbrainz/import` | Returns `import`, or `null` if none started since the server started |

| Field | Content |
| --- | --- |
| `state` | `running`, `done` or `failed` |
| `total` | Listens that ListenBrainz reports, or `null` |
| `read` | Listens read so far |
| `added` | Plays added |
| `already_here` | Listens of songs here that already had a play |
| `unmatched` | Listens of songs that are not in your libraries |
| `repeated` | Reports of a listen that another report told of already |
| `unreadable` | Listens without an artist, a title or a time that can be read |
| `error` | `token_refused`, `not_connected` or `service_unavailable` |

When the import is done, `read` is the sum of `added`, `already_here`, `unmatched`, `repeated` and `unreadable`.

Two programs can report one listen. Two reports of a song are one listen when the second comes within
15 seconds of the first, or at about half of the song. The same applies at the end of the song, when
another song begins there. The first report counts.
A song that you stop and begin again stays two listens.

The server matches a listen by recording ID. Otherwise it matches artist and title, and the lengths
must differ by 5 seconds or less when both are known.
A listen near a play of this server is that play. Near means within the song length plus one minute.
A listen of a song that is in none of your libraries stays in your history with its names only.
It becomes a play, with the same ID, when the song arrives. The server looks at songs an hour after
they are added, and at all songs when your libraries or your age limit change. It does not look again
at a song that was renamed later. Start the import again for that.

An imported play names its service in `source`. The server never sends it back.
It raises the play count and the time of the last play.
To continue after a failure or a restart, start the import again. It adds only what is missing.

## Sync playlists with ListenBrainz

A connected account can sync a playlist with ListenBrainz. Sync is off until you link the playlist.

| Request | Behavior |
| --- | --- |
| `GET /v1/playlists/{id}/sync` | Returns `{"sync": …}`, or `null` when the playlist is not linked |
| `PUT /v1/playlists/{id}/sync` | With `{}`, creates a private ListenBrainz playlist. With `{"remote_id":"…"}`, links one that you can edit. Then syncs. |
| `POST /v1/playlists/{id}/sync` | Syncs now |
| `DELETE /v1/playlists/{id}/sync` | Stops the sync. Both playlists stay. Returns HTTP 204. |
| `GET /v1/account/scrobbling/listenbrainz/playlists` | Returns `own` and `generated`, such as Weekly Jams |
| `POST /v1/account/scrobbling/listenbrainz/playlists` | With `remote_id` and `op_id`, creates a playlist here and returns `playlist_id` |

`{id}` is the playlist UUID without the `playlist-` prefix.
A listed remote playlist has `remote_id`, `name`, `series`, `date` and `playlist_id`, the playlist here that uses it.

The sync state has the following fields.

| Field | Value |
| --- | --- |
| `service` | `listenbrainz` |
| `mode` | `sync` changes both sides. `follow` only reads ListenBrainz. |
| `remote_id`, `url` | The ListenBrainz playlist |
| `synced_at` | UTC timestamp of the last successful sync, or `null` |
| `error` | Why the last attempt stopped, or `null` |
| `songs` | Songs of the last sync that are in your libraries |
| `missing` | Remote songs that are not in your libraries: `recording_mbid`, `title` and `artist` |
| `not_sent` | Songs without a recording ID. They stay here. |

An import of your own playlist syncs. An import of a generated playlist, or of another listener's, follows it.
A followed generated playlist moves to each new edition of its `series`. Songs that you add to it stay at the end.
Other changes to a followed playlist are replaced by the next edition or change.

The server syncs a linked playlist within a minute after a change here, and reads ListenBrainz every 15 minutes.
It matches a song by recording ID. Otherwise it matches artist and title, as the [history import](#import-your-history) does.

### Changes on both sides

The server keeps the songs of the last sync and compares each side with them.

- Only one side changed: the other side takes the change, including removals and the order.
- Both sides changed: the result has the songs of both, in the local order. Nothing is removed, so a removed song can come back.
- A song that your libraries do not have stays in the ListenBrainz playlist.
- A song without a recording ID stays in the local playlist.

The name and description follow the same rule. When both sides changed, the local value wins.
A new name from ListenBrainz is not used if another playlist here has it. Tags are not synced.

To change the remote songs, the server adds the new list and then removes the old one. A failure between the two
leaves repeated songs, never missing ones. The server changes nothing when ListenBrainz returns an empty playlist
that had songs. It reports `remote_emptied`. Unlink the playlist to keep your copy.

| `error` | Condition |
| --- | --- |
| `token_refused` | ListenBrainz does not accept the token |
| `remote_missing` | The ListenBrainz playlist is gone or hidden |
| `remote_forbidden` | You cannot edit the ListenBrainz playlist |
| `remote_emptied` | The ListenBrainz playlist has no songs but had some |
| `remote_rejected` | ListenBrainz rejects a change |
| `remote_too_long`, `remote_unreadable` | The playlist has more than 10,000 songs, or a song without a recording ID |
| `local_changed` | The playlist changed during the sync. The next sync includes the change. |
| `smart_playlist` | Rules pick the songs, so the playlist cannot sync |
| `service_unavailable`, `sync_failed` | ListenBrainz or the server did not finish the sync |

Deleting the playlist here does not delete the ListenBrainz playlist. Disconnecting ListenBrainz removes all links.

## Failure modes

| Status | Condition |
| --- | --- |
| 400 `token_refused` | The service does not accept the token |
| 403 `sign_in_required` | An API token made the request. Sign in with a password. |
| 409 `not_configured` | The server has no Last.fm API key |
| 409 `not_connected` | The account is not connected to the service |
| 503 `service_unavailable` | The service did not answer |

## Source

- [Sending, import and sync](../crates/imports/src/scrobble.rs)
- [ListenBrainz API](https://listenbrainz.readthedocs.io/)
- [Last.fm API](https://www.last.fm/api)

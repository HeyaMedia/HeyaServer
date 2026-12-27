# User profile

The profile API stores application preferences and personal library state for the signed-in account. Each device uses its own Heya session. The session API lists and revokes devices for that account.

## Contract

Send the session token in the `Authorization: Bearer` header. The server selects the account from the session and checks its library grants.

### Sessions

`GET /v1/sessions` returns the account's active sign-ins, newest first. It omits [API tokens](#api-tokens). Each row has the following fields.

| Field | Value |
| --- | --- |
| `id` | Session identifier |
| `client_name` | Device label or `null` |
| `current` | Whether the session authenticated this request |
| `created_at`, `expires_at` | UTC timestamps |
| `app` | `jellyfin` or `subsonic` for a session of such an app, null for Heya's own clients |
| `valid_tickets` | Count of unexpired file tickets attached to the session |

`DELETE /v1/sessions/{id}` revokes an owned session and its file tickets. It returns HTTP 204. Revoking the current session signs out the calling device.

`DELETE /v1/sessions/others` revokes every other sign-in. API tokens stay valid.

`PUT /v1/account/password` accepts `current_password`, `password`, and optional `revoke_api_tokens`.
It ends your other sign-ins. Set `revoke_api_tokens` to `true` to revoke your API tokens too. The default is `false`.
A wrong `current_password` returns HTTP 403 `wrong_password` and counts like a wrong sign-in. After too many, the request returns HTTP 429 `too_many_attempts`, and so does a sign-in to the account. Your sessions stay signed in. The right password clears the count. The audit list records each wrong password as `account.password_refused`.

### API tokens

A personal API token lets a script or tool use your account without your password.
Send it as a bearer token, like a session token. The server stores only its digest.

| Request | Behavior |
| --- | --- |
| `GET /v1/account/tokens` | Lists your live tokens, newest first |
| `POST /v1/account/tokens` | Creates a token from `name`, optional `days` and optional `read_only`. Returns HTTP 201. |
| `DELETE /v1/account/tokens/{id}` | Revokes a token and its file tickets. Returns HTTP 204. |

The server removes surrounding spaces from `name`. The name must have 1 to 80 characters.
Set `days` from 1 to 3650. If you omit `days` or send `null`, the token does not expire.
A read only token gets `403 read_only` for every request that changes something.
[AI apps](ai-apps.md) sign in with these tokens. `app` names the AI app that used a token last.

An account can have 50 live tokens.

Each token object has the following fields.

| Field | Value |
| --- | --- |
| `id` | Token identifier |
| `name` | Token name |
| `created_at` | UTC timestamp |
| `last_used_at` | UTC timestamp, or `null` before the first use. Updates occur at most once a minute. |
| `expires_at` | UTC timestamp, or `null` for a token without expiry |
| `read_only` | Whether the token can only read |
| `app` | What the last AI app with this token calls itself, or `null` |

The `POST` response also has `token`. No later request returns this secret.

A token has the library grants and administrator role of its account.
The following requests require a password sign-in and refuse a token with `403 sign_in_required`:

- All `/v1/account/tokens` and `/v1/account/scrobbling` requests, and `PUT /v1/account/password`
- `GET /v1/sessions` and every `DELETE` under `/v1/sessions`
- All `/v1/admin/users` and `/v1/admin/sessions` requests

A token ends when it expires or when someone revokes it.
An administrator password reset, role change, account disablement, or account deletion also ends it.
The `heya user password`, `promote`, and `disable` commands have the same effect.

### ListenBrainz

The server can send your completed songs to your ListenBrainz profile. It sends nothing until you store your user token.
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

#### What the server sends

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

#### Delivery

A worker sends the listens, at most 100 in each request. Playback never waits for ListenBrainz.

- The worker retries after a network error, HTTP 429 or a server error. It follows the `X-RateLimit-Reset-In` header after HTTP 429.
- ListenBrainz can receive a listen twice. It removes copies with the same time and track.
- The server drops a listen that ListenBrainz rejects as invalid. It still sends the others.
- After HTTP 401, the server stops and sets `refused`. Listens wait until you store a new token.
- A new token of the same ListenBrainz user keeps the waiting listens. A token of another user starts a new connection and drops them, as `DELETE` does.

#### Loved songs

The server sends each loved song as ListenBrainz feedback with score 1. Removing the love sends score 0.
It does not import loves. It skips a song without a MusicBrainz recording ID, and albums and artists.

A new connection sends loves. A connection made before this feature does not, until the account turns it on.
Loves made before the connection are not sent.

Turn it on or off with `PATCH /v1/account/scrobbling/listenbrainz`:

```json
{"loves":false}
```

The answer is the connection, which includes `loves`. HTTP 409 `not_connected` means that no token is stored.

#### Send songs you already love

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

### Pins and covers

Pinned playlists come first, in the order that the account chooses. Pinned lists get a [Home row](browse.md#pinned-lists).
Send these operations to `POST /v1/profile/playlists/ops` or `POST /v1/profile/lists/ops`:

```json
{"op_id":"<UUIDv7>","op":"pin","id":"playlist-…","before":"playlist-…"}
{"op_id":"<UUIDv7>","op":"unpin","id":"playlist-…"}
```

Playlists and lists have separate orders. `pin` also moves a pinned entry. Without `before`, the entry goes last.
If `before` is no longer pinned, the answer is HTTP 409 `target_changed`.

A list or playlist entry has `pinned`, its place from 0. A playlist entry also has `cover`, the address of its own picture:

```json
{"name":"Road","count":2,"tracks":["…"],"pinned":0,"cover":"/v1/playlists/playlist-…/cover?v=cac8d36827c4"}
```

Both fields are absent when they do not apply. A client then draws its own cover.

| Route | Purpose |
| --- | --- |
| `POST /v1/playlists/{id}/cover` | Stores the request body as the cover. Returns HTTP 204. |
| `GET /v1/playlists/{id}/cover?w=480` | Returns a WebP preview |
| `DELETE /v1/playlists/{id}/cover` | Removes the cover. Returns HTTP 204. |

Only the owner can use these routes. An upload has the same limits as [item artwork](admin.md#item-editing).

### ListenBrainz history import

A connected account can add its past listens to Heya.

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

### Playlist description and tags

A playlist, smart or not, can have a description and tags. Send them to `POST /v1/profile/playlists/ops`:

```json
{"op_id":"<UUIDv7>","op":"describe","id":"playlist-…","description":"For long drives","tags":["road","summer"]}
```

`create` also accepts `description` and `tags`. A field that you leave out stays as it is. `""` or `[]` clears it.
A description holds at most 2,000 characters. A playlist holds at most 20 tags of at most 40 characters each.
A tag cannot contain a comma or a control character. The server trims tags and removes repeats without regard to case.

A playlist entry has `description` and `tags` when they are set. `PATCH` changes to the section do not change them.
[Search](browse.md) finds a playlist by a tag as well as by its name.

### Playlists for several people

The owner of a playlist can add accounts of the server, to listen or also to change it. A smart playlist works as well:
its rules look in the libraries and at the plays of whoever opens it.

| Request | Effect |
| --- | --- |
| `GET /v1/playlists/{id}/people` | Returns `owner`, `mine` and `people` with `id`, `name` and `may_change` |
| `GET /v1/playlists/{id}/people/found?q=` | The owner finds accounts to add. Accounts that take no [party invitations](rooms.md) are left out. |
| `PUT /v1/playlists/{id}/people/{account}` | With `{"may_change":true}`, the owner adds an account or sets what it may do |
| `DELETE /v1/playlists/{id}/people/{account}` | The owner takes an account off, or an account leaves. Returns HTTP 204. |

The playlist then stands in the `playlists` section of each of them, with the same ID. Its entry has `shared`:

```json
{"owner":{"id":"…","name":"Ann"},"mine":false,"may_change":true,"people":2,"hidden":3,"added":{"<song>":"Ben"}}
```

`people` counts the accounts besides the owner. `added` names who added a song, when it was not the owner.
`hidden` counts the songs that this account cannot open. Nobody learns which ones, and a change keeps them.

Whoever may change the playlist adds, removes and sorts songs, and changes its name, cover, description and tags.
Others get HTTP 403 `playlist_listen_only`. Only the owner adds and removes people, others get HTTP 403 `playlist_not_yours`.
Each account pins the playlist for itself. `delete` by anyone but the owner only leaves the playlist.
If the owner deletes it, or the account of the owner is deleted, it is gone for all.
At most 50 accounts can have a playlist besides its owner. More return HTTP 409 `playlist_full`.
Only the owner can sync the playlist with another service.

### ListenBrainz playlist sync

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
It matches a song by recording ID. Otherwise it matches artist and title, as the [history import](#listenbrainz-history-import) does.

#### Changes on both sides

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

### Last.fm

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

### Sections

| Section | Key | Value |
| --- | --- | --- |
| `preferences` | Preference name | The typed value for that preference |
| `saved` | Title UUID | `true` |
| `loved` | Song reference | `true` |
| `loved_albums` | Album UUID | `true` |
| `loved_artists` | Artist UUID | `true` |
| `unlearned` | Song reference | `true`: its plays do not shape what Heya picks |
| `reactions` | Song reference, album UUID or artist UUID | `1` or `-1` |
| `playlists` | Playlist ID | `{"name":"Evening","tracks":["<song reference>"]}` |
| `lists` | Named list ID | `{"name":"Weekend","items":["<title UUID>"]}` |
| `book_bookmarks` | Book UUID | Array of `{"at":3.25,"label":"Chapter 4"}` |
| `audio_bookmarks` | Playable reference followed by `@` and whole seconds | `{"parent":"<UUID>","item":"<playable reference>","title":"Chapter 1","at":12}` |
| `subscriptions` | Podcast UUID | `true` |
| `queue` | `active` | `{"items":["<playable reference>"],"index":0}` |

A universally unique identifier (UUID) uses lowercase letters and hyphens. A song reference accepts the track UUID or `artist/album/track` UUIDs. A video episode accepts its UUID or `series/episode` UUIDs. A queue can also contain movie, audiobook and chapter UUIDs. Every composite reference must match the catalog hierarchy.

An audio bookmark binds the playable reference to its audiobook or podcast parent. A feed episode must belong to a podcast owned by the account.
Personal feed episodes support bookmarks and playback progress. The shared queue accepts catalog entries and audiobook chapters only.
Use [queue resolution](browse.md#restore-a-queue) to restore these entries on another device.
Book bookmark positions use the reader's page or chapter position. A fractional chapter position identifies a place within that chapter.
A profile `subscriptions` entry requires a podcast in the catalog.

The named list, playlist, and queue edit limit is 500 visible members. The server accepts up to 100 bookmarks per book.
Named list and playlist IDs accept up to 128 ASCII letters, digits, hyphens, or underscores. The queue index starts at zero.

A thumb on an album or artist covers their songs. See [thumbs on albums and artists](sonic.md#thumbs-on-albums-and-artists). Browse and item responses do not carry reactions. Read them from `GET /v1/profile/reactions`.

`saved` accepts movies, series, seasons, TV episodes, artists, books and audiobooks. Send the UUID of the title, also for a season or an episode.
Named lists accept the same title types as `saved`. Each list keeps its own ordered membership.
`loved` accepts songs only.

| Preference names | Accepted values |
| --- | --- |
| `ambient`, `bannerTrailer`, `compactGrid`, `autoplay`, `radioStreams`, `normalize`, `skipIntros`, `skipPreviews`, `subtitlesForeignOnly`, `lyricsRomaji`, `lyricsTranslation` | Boolean |
| `ambientStrength` | `soft`, `normal`, `strong`. `normal` when unset. |
| `bannerHeight` | `low`, `normal`, `tall`. `normal` when unset. |
| `accent` | `violet`, `blue`, `teal`, `green`, `amber`, `rose`, `red`, or a color such as `#5fb0e8` |
| `homeBanner` | `mixed`, `new`, `for-you`, `tonight`, `music`, `off`. `mixed` starts with what is in progress. `tonight` has up to four films and next episodes in progress. `music` has up to six albums, recently played and new in turn. |
| `surface` | `dark`, `midnight`, `dim` |
| `corners` | `rounded`, `square` |
| `motion` | `system`, `reduced` |
| `reduceTransparency` | Boolean |
| `audioLanguage`, `subtitles`, `preferredEdition` | Text |
| `textScale`, `crossfade`, `bass`, `textSize`, `leading` | Number |
| `loudnessMode` | `track`, `album`, `auto`; `normalize` turns loudness adjustment on or off |
| `loudnessTarget` | Number, -23 to -11 LUFS |
| `crossfeed` | Boolean |
| `subtitleSize` | `Small`, `Medium`, `Large` |
| `subtitleFormat` | `any`, or `text`, `styled` and `image` in order of preference, separated by commas |
| `subtitleStyle` | `None`, `Outline`, `Box` |
| `paperName` | `dark`, `light`, `sepia` |
| `typeface` | `serif`, `sans` |
| `flow` | `paged`, `scroll` |
| `fit` | `height`, `width` |
| `spread` | `single`, `double` |
| `homeRows` | Ordered array of `{"id":"movies","shown":true}` |
| `equalizer` | `{"on":false,"preset":"Flat","gains":[0,0,0,0,0,0,0,0,0,0]}` |

### Reads

`GET /v1/profile/{section}` returns a page with the section revision.

```json
{
  "revision": "4",
  "entries": { "compactGrid": true },
  "next": null
}
```

Treat `revision` as a decimal string. If `next` contains a cursor, send it as `after` with the same `revision` to read the next page. A continuation page can contain zero visible entries. Stop when `next` is null.

The server checks current grants on each page. It filters unavailable media, including individual tracks and queue items. It adjusts the queue index to the next visible item, or the last visible item if none follows. These reads return profile entries. Use catalog endpoints to resolve their media details.

`loved_albums` and `loved_artists` return canonical IDs in `order`, newest first, and the total visible `count`.
Their `entries` map each ID on the page to `true`. Use `limit` from 1 to 50. The default is 30.
To read album and artist card data, send those IDs to `POST /v1/browse/resolve`.

### Operations

Send one edit to `POST /v1/profile/{section}/ops`.
Use `lists`, `playlists`, `loved`, `loved_albums`, `loved_artists`, or `queue` as the section.
Each request has an `op` from the tables below and an `op_id` UUIDv7 generated by the client.
Send `expected_revision` as a decimal string when a revision guard is required. Other operations accept it as an optional field.

```json
{
  "op_id": "01a29292-6f40-7ba8-a5ff-6ec6980d481f",
  "op": "move",
  "id": "list-weekend",
  "item": "029a49bd-12aa-4713-b1d8-11dc5b6e9585",
  "before": null,
  "expected_revision": "4"
}
```

| Op for `lists` or `playlists` | Fields | Effect | Required guard |
| --- | --- | --- | --- |
| `create` | `name`, optional `items` | Create a collection with the supplied members | |
| `create` | `name`, `rules` | Create a smart playlist or smart list | |
| `set_rules` | `id`, `rules` | Change the rules of a smart playlist or list | |
| `pin` | `id`, optional `before` | Pin, or move a pinned entry | `before` must be pinned |
| `unpin` | `id` | Unpin | |
| `rename` | `id`, `name` | Rename the collection | |
| `delete` | `id` | Delete the collection and its members | `expected_revision` |
| `add` | `id`, `items`, optional `before` | Insert new members in request order | |
| `remove` | `id`, `item` | Remove the member | |
| `move` | `id`, `item`, optional `before` | Move the member | `item` and any `before` must remain visible members |

A smart playlist or list picks its members on each read. Its `tracks` or `items` stay empty, and its entry carries `rules`.
A playlist takes [song rules](browse.md#smart-lists). A list takes [rules with `media`](browse.md#smart-lists-of-movies-and-series).
The other kind returns `400 invalid_input`. So does adding, removing or moving a member.
Read the members with `GET /v1/browse?view=smart&list=<id>`.

Use the returned ID for later operations. Existing lists and playlists keep their IDs.
An omitted or null `before` places members at the end. Use a visible member ID to place them before that member.
The server skips duplicates on add. It preserves hidden members when it edits a list or playlist.
The 500-member limit counts visible members. A restored grant can bring a collection or queue above the limit.
Edits can reduce or reorder that membership. The server rejects additions that increase the visible count above the limit.

The server trims surrounding whitespace and compares names in lowercase within each section.
Names must be nonempty and contain no control characters.
Named list names have an 80-character limit and reserve `My list`.
Playlist names have a 120-character limit and reserve `Loved songs`.
Omit `name` on playlist creation to use the first available `New playlist N`, starting at 1.

| Op for `loved`, `loved_albums`, or `loved_artists` | Fields | Effect | Required guard |
| --- | --- | --- | --- |
| `add` | `items` | Love the items in the selected section | |
| `remove` | `item` | Remove the item from the selected section | |

Each loved section puts the newest batch first and keeps its items in request order.
An already loved item keeps its place. Use album and artist UUIDs in their respective sections.

`unlearned` takes `add` and `remove` in the same way, for "Do not learn from this". The plays of these songs stay in the history, in the statistics and at the listening services, but the mixes and the suggested albums pass over them. A thumbs up or a love for the song still counts. `{"op":"learn","id":"playlist-…","learn":false}` in `playlists` does the same for all songs of a playlist while they are in it, also for plays from elsewhere and from before. The playlist then has `unlearned: true`. A smart playlist refuses it with HTTP 400. A mix keeps its songs until the day turns or the person asks for new mixes, so the mark shows its effect then.

| Op for `queue` | Fields | Effect | Required guard |
| --- | --- | --- | --- |
| `insert_next` | `items`, optional `files` | Put items after the current item | `expected_current` |
| `append` | `items`, optional `files` | Add new items at the end | |
| `move` | `item`, optional `before` | Move an upcoming item within the upcoming items | `item` and any `before` must remain visible upcoming items |
| `remove` | `item` | Remove a queued item other than the current item | |
| `clear_upcoming` | | Remove visible items after the current item | `expected_current` |
| `replace` | `items`, `index`, optional `purpose` and `files` | Replace the queue and select the item at the supplied index | `expected_revision` |
| `select` | `item` | Make the visible queued item current | |
| `shuffle_upcoming` | Optional integer `seed` from 0 to 4,294,967,295 | Shuffle the upcoming items | `expected_current` |
| `unshuffle_upcoming` | | Restore the saved order of upcoming items | `expected_current` |

Each `shuffle_upcoming` records the queue order before that shuffle. `unshuffle_upcoming` restores the order of the original items that are still upcoming.
It places items added since the shuffle after the original ones, in the order they were added. Moving an item keeps its recorded order.
The current item, playback history, hidden members, and queue purpose are preserved. Removed items stay removed.
An unshuffle consumes the saved order. A `replace` or `clear_upcoming` also clears it.
Without a saved order or a change to the visible order, unshuffle returns `unchanged: true`.

Queue operations use the current item shown by the server. `insert_next` moves copies that already occur among upcoming items.
It skips the current item and items in the queue history. An append or insert into an empty queue selects the first item.
Send the current item's UUID as `expected_current`. Send `null` when the visible queue is empty.
When the current item becomes hidden, the visible index points to the next visible item, or the last visible item if none follows.
The visible index is zero if all items are hidden. A `select` makes the chosen item current, even if the server already shows it as the fallback.
The selection persists when hidden items become visible. Queue edits preserve hidden members. A `select` keeps hidden playback history before the newly selected item.
Writing playback progress within an item affects its progress record only.
For `replace`, `index` refers to the request array before deduplication. Use index zero for an empty queue.
`replace` discards the previous queue, including hidden members. It stores `purpose` when supplied and clears it when omitted.
Use `album_playback` to set the album playback purpose. The queue entry includes `purpose` when set.

Send catalog IDs in `item`, `items`, and `before`. The server also accepts valid composite references for songs and playable items.
It returns canonical UUIDs and keeps the first occurrence of each member. For legacy queue duplicates, the selected occurrence takes precedence.
For audiobook queues and bookmarks, use the chapter's `id`. A standalone chapter uses its file UUID.
Embedded chapters share a file and each has a separate ID. Use the book UUID as the bookmark's `parent`
and measure `at` in whole seconds from the chapter start.
Each operation accepts up to 500 input items. The server checks availability and grants before applying an edit.

#### Chosen files

Use `files` to play a chosen [album edition](client.md#album-editions). It is an array of up to 500 file UUIDs.
Each file must be a playable primary file of a track in the same operation's `items`.
The account must have access to its library. A track accepts one file.
The server returns `400` with `invalid_input` when a file breaks a rule.

The server keeps the choice with the queued track. Queue responses omit it.
It wins over the [file picked for the song](client.md#song-files).

- `replace` discards earlier choices.
- `insert_next` clears the choice of each item it names, unless `files` gives a new one.
- `append` keeps the choice of a track that is already queued, unless `files` gives a new one.
- Other operations keep the choice. Removing a track also removes its choice.
- The deprecated `PATCH` form sends no files, so a `PATCH` that writes the queue clears every choice.

The response contains the `section`, the first page in `state`, the `applied_revision` as a decimal string, and the boolean `unchanged`.
For a named list or playlist, `id` is the affected collection ID. Its current value is in `entry`, or `null` after deletion.
For loved sections and the queue, `id` and `entry` are `null`.

```json
{
  "section": "lists",
  "server_time": "2026-12-20T08:30:00Z",
  "applied_revision": "5",
  "unchanged": false,
  "id": "list-weekend",
  "entry": { "name": "Weekend", "items": ["029a49bd-12aa-4713-b1d8-11dc5b6e9585"], "count": 1 },
  "state": {
    "revision": "5",
    "entries": {
      "list-weekend": { "name": "Weekend", "items": ["029a49bd-12aa-4713-b1d8-11dc5b6e9585"], "count": 1 }
    },
    "next": null
  }
}
```

The server keeps no record of the operations it has applied. The `unchanged` field describes the effect on visible state.
Removing an absent or hidden member succeeds with `unchanged: true`. Replacing a queue can discard hidden members without changing its visible revision.
A repeated `create` finds its list by the ID that it made from `op_id`, returns `200` with `unchanged: true`, and creates nothing.
Any other operation is applied again. After a lost response, do not repeat `append` or `insert_next` without reading the section: the songs would be added twice.
Use an `op_id` for one `create` only. The list ID comes from it and is unique over all accounts, so a second account that sends the same `op_id` gets `404`.

Operation and feed responses include `server_time` in RFC 3339 format. Use it to correct the client clock when generating an operation ID.
Successful responses and `operation_expired` use the database clock. Other errors can use the server process clock.
The server accepts ID timestamps up to seven days old and five minutes ahead of its clock.
An ID that is not a UUIDv7 returns `410 operation_expired` with reason `legacy_id`.
An ID outside the time window returns `410 operation_expired` with reason `too_old` or `too_far_in_future`.

If the first attempt for a newly generated ID returns a clock error, use `server_time` to correct the clock.
Send the same edit once with a fresh ID only if the failed request is the only attempt ever sent for the original ID.
Keep the original ID after any timeout, lost response, or other outcome that could have applied the edit.
If such a retry returns `operation_expired`, refresh the section and review the result before preparing another operation.

A guard failure returns `409 conflict` with `reason`, `section`, `id`, `entry`, and the current `state`.
The reason is `revision_changed` for a stale revision or `target_changed` when an item or destination is no longer valid for the edit.
A queue selection returns `target_changed` when the item is absent or hidden. Removing the visible current queue item also returns `target_changed`.
For a missing collection, add, rename, and delete return `404 not_found`. A move returns `target_changed` and a remove returns `unchanged: true`.
Review the returned state before preparing a new request. An add, rename, or create can use the current revision when its intent still applies.
Review moves and deletions against the new state before trying again. Use a new `op_id` for a revised request.

### Change feed

Use `GET /v1/profile/changes` to read the account's profile, then send `GET /v1/profile/changes?since=<cursor>` to check for changes.
Without `since`, the answer holds the first page of every section. With the cursor of an answer, `sections` is empty
and the cursor is the same while nothing changed. After any change, the answer holds every section again.

```json
{
  "cursor": "040437e8-415e-466f-a10a-7ac51f37babc",
  "server_time": "2026-12-20T08:30:00Z",
  "sections": {
    "preferences": { "revision": "5", "entries": { "compactGrid": false }, "next": null }
  }
}
```

The `profile` event of [live events](subtitles-and-events.md#live-events) tells a client when to ask.
Its `sections` object holds one counter for each part of the profile: the sections of the feed, `progress`, `history`,
`podcasts`, and `radio`. A counter only grows. Read a part again when its counter differs from the one you hold.
A part that is missing never changed. `edit_revision` is the revision of the account's own edits, the same value as
`applied_revision` in the answer to an edit.

The server sends a change of the profile at once. A change of only `progress` and `history` while the account plays
something, and a change of only the library, can come up to 10 seconds later.

Replace the cached section after all its pages have loaded. Fetch remaining pages from `GET /v1/profile/{section}`.
Send `format=operations`, `after` from `next`, and the section's `revision` on each continuation request.
Use `format=operations` on a direct read to get the same format as the feed.

In this format, list entries contain `name`, `items`, and `count`. Playlist entries contain `name`, `tracks`, and `count`.
The queue entry contains `items`, `index`, and `count`. Counts include only visible members.
For loved sections, `order` contains the IDs on that page and `count` contains the full visible count.

Keep the cursor after applying the response. Treat it as opaque. It does not expire.

### Legacy updates

`PATCH /v1/profile/{section}` applies up to 100 operations at the supplied revision. It accepts a body of up to 512 KiB.
Use profile operations for new writes to lists, playlists, loved sections, and the queue. The PATCH form for these sections is deprecated.

```json
{
  "revision": "4",
  "set": { "ambient": false },
  "remove": ["compactGrid"]
}
```

Supply at least one key in `set` or `remove`. Use each key once. Setting a key replaces its visible value. Updating a named list or playlist preserves members hidden by grants or availability. Removing the list deletes all its members.
When a legacy update loves several tracks, the new batch appears in key order. Existing tracks keep their places.

The response contains the resulting revision, such as `{"revision":"5"}`. The server applies all operations in one transaction. An edit that leaves the stored values unchanged keeps the same revision. After a conflict, read the section again and apply the user's intended edit to the new state.

### Preferences on multiple devices

Read preferences through the change feed. If another device saved first, read the new revision and retry only the keys the user changed.
After a second conflict, keep the pending edit available. The TV layout stays on the device.

Run `make backend-native-sync` on macOS to test both directions and a client restart against a disposable server.

### Listening history

`GET /v1/profile/history` returns the latest progress for each visible audio item with a positive position or a finished flag. It orders entries by most recent update.

Track entries also contain the account's `play_count`.
After a qualifying listen, `last_played_at` records the latest qualifying observation.
See [listening progress](client.md#listening-progress) for timing and retry behavior.

```json
{
  "entries": [{
    "id": "09cdf862-8967-4a2d-b1ab-aef8234263be",
    "kind": "track",
    "position": 2500,
    "finished": false,
    "updated_at": "2026-12-20T01:00:00Z"
  }],
  "next": null
}
```

Send `next` as `before` to read older progress. Positions use milliseconds. Write progress through `PUT /v1/items/{id}/progress`. Each item has one progress record. The TypeScript adapter can poll the first page while the history view is open.

### Play statistics

`GET /v1/profile/stats` summarizes what the account played.
Set `days` to a number from 1 to 3650, or omit it for everything. Set `group` to count one kind of title.
Send `utc_offset` in minutes, so days and hours follow the reader's clock.

Set `year` in place of `days` for one year. `years` lists every year with plays. Listens of songs that
are not in your libraries count too: `plays_outside` says how many. An entry of `top` that is not in
a library has a null `id`, with `title` and, for an album or a song, `artist_title`.
Set `part` to `numbers` for all but the sound labels, or to `labels` for those alone.

### Play history

The play history has one entry for each play of the signed-in account.

| Request | Behavior |
| --- | --- |
| `GET /v1/profile/plays` | Lists plays, newest first |
| `GET /v1/profile/plays/months` | Counts plays by month and by source. It takes `kind`, `q`, `source` and `utc_offset`. |
| `DELETE /v1/profile/plays/{id}` | Removes one play. Returns HTTP 204. |
| `DELETE /v1/profile/plays` | Removes all plays, or those that started before `before`. Returns HTTP 204. |

`GET` accepts the following query parameters.

| Parameter | Value |
| --- | --- |
| `kind` | `video` for movies and episodes, `music` for songs, or `all`. The default is `all`. |
| `q` | Part of a title, series, artist or album name, ignoring case |
| `before` | The `next` value of the page before |
| `source` | `heya`, `listenbrainz`, `lastfm` or `plex`. Omit it for all. |
| `until` | Only plays that started before this UTC time, to begin at a month |
| `limit` | From 1 to 100. The default is 50. |

The response has `entries` and `next`. A `null` value of `next` marks the last page.
The list omits plays of items that the account cannot see.

Each entry has `id`, `item_id`, `kind`, `title`, `started_at`, `played_ms`, `duration_ms`, `completed`, `device` and `source`.
A listen of a song that is not in your libraries has a null `item_id` and text names only.
It also has `artwork`, like other browse answers.
For a song on a compilation, `artist_id` and `artist_title` are its performer, not the artist of the album.
A song uses album artwork that it lacks. An episode uses series artwork that it lacks.
The following fields appear when they apply.

| Kind | Fields |
| --- | --- |
| Episode | `series_id`, `series_title`, `season_id`, `season`, `number` |
| Song | `artist_id`, `artist_title`, `album_id`, `album_title`, `number`, `creator` |
| Book or audiobook | `creator` |

```json
{
  "entries": [{
    "id": "01a29d60-af77-723e-ae89-c43b8f1d42cb",
    "item_id": "01a29578-014f-77c8-beef-3e6f80fb822d",
    "kind": "track",
    "title": "adore u",
    "creator": "Fred Again, Obongjayar",
    "artist_id": "01a29578-014f-77c8-beef-3e118ffcafea",
    "artist_title": "Fred Again",
    "album_id": "01a29578-014f-77c8-beef-3e2e7e216ec7",
    "album_title": "Ten Days",
    "number": 2,
    "poster": null,
    "backdrop": null,
    "logo": null,
    "artwork": {
      "cover": "/v1/items/01a29578-014f-77c8-beef-3e6f80fb822d/artwork/cover?w=480&v=36c13709f2b1"
    },
    "started_at": "2026-12-22T09:51:29.012486Z",
    "played_ms": 180000,
    "duration_ms": 220653,
    "completed": true,
    "device": "Living room"
  }],
  "next": null
}
```

The `before` parameter of `DELETE` is a UTC timestamp, not a page cursor.

#### What removal changes

- Each removed play with `completed` set to `true` lowers the play count of its title by one.
- The last played time changes only when a removed play set it.
- It then moves to the newest remaining play, or becomes empty.
- Watched marks and resume positions stay.
- Listens that ListenBrainz or Last.fm already received stay there.
- A removed play that still waits for one of those services is not sent.
- A later history import can add a removed listen again.
- A title that is still playing starts a new play with its next report.

A removal raises the profile revision, so the event stream tells other devices.

## Defaults

- Each section starts empty at revision `"0"`. The client applies its defaults for missing preferences.
- Reads scan 30 entries per page. Use `limit` to request between 1 and 50.
- The account shares one active queue across its signed-in devices.

## Failure modes

| Status | Condition |
| --- | --- |
| `400 invalid_input` | Invalid key, value, limit, cursor, or operation list |
| `400 invalid_name` | A collection name is empty, reserved, contains a control character, or exceeds its limit |
| `400 token_refused` | ListenBrainz or Last.fm does not accept the token |
| `409 not_configured` | The server has no Last.fm API key |
| `409 not_connected` | The account is not connected to the service |
| `401 invalid_session` | Missing, expired, or revoked session |
| `403 sign_in_required` | An API token made a request that requires a password sign-in |
| `409 token_limit` | The account already has 50 live API tokens |
| `404 not_found` | A supplied media reference is unavailable, outside the user's grants, or unrelated to its parent |
| `404 not_found` | A session selected for revocation is absent or belongs to another account |
| `404 not_found` | A play selected for removal is absent or belongs to another account |
| `409 conflict` | The revision or an operation target changed. Review the current state before retrying. |
| `409 name_taken` | The account already has a collection with that name in this section |
| `410 operation_expired` | The operation ID is outside the accepted time window or is not a UUIDv7 |
| `413` | The request body exceeds 512 KiB |
| `503 service_unavailable` | ListenBrainz or Last.fm did not answer |

## Source

Operation and legacy writes use `READ COMMITTED`. They lock the account, the section revision, and the affected grants in that order.
Media validation reads catalog rows without locking them. Each response checks grants and availability again in its read snapshot.

See [profile routes](../src/http/profile.rs), [database schema](../migrations/0001_heya.sql), and [acceptance tests](../tests/profile.py).

Run these commands from the Heya project root to test against disposable PostgreSQL. Each test starts its own server on loopback.

```sh
cargo build --locked -p heya
HEYA_TEST_BACKEND="$PWD/target/debug/heya" python3 -u backend/tests/profile.py
HEYA_TEST_BACKEND="$PWD/target/debug/heya" python3 -u backend/tests/profile_visibility.py
```

The tests cover lost responses, simultaneous retries, feed reconnects, sleeping sessions, and cursor renewal.
They check unshuffle after additions, playback advances, and grant changes across two devices.
They cover queue selection through grant changes, loved-track ordering, and an exhausted connection pool.
They verify that logout rejects both routes with `401` and that each account has its own cursor and operation IDs.
The [visibility tests](../tests/profile_visibility.py) also check delayed publication, embedded chapter bookmarks,
queue restoration and podcast membership across devices.

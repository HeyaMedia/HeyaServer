# Profile API

The profile holds what belongs to an account: preferences, playlists, lists, loved songs, the queue and the play history. This reference is for client developers.

Send the token of the [sign-in](client.md#sign-in) with each request. The server selects the account from it and shows only titles that the account may see.

## Contents

- [Sessions](#sessions), [two-step sign-in](#two-step-sign-in) and [API tokens](#api-tokens)
- [Sections](#sections): what the profile holds
- [Read a section](#reads), [change it](#operations) and [follow changes](#change-feed)
- Playlists: [pins and covers](#pins-and-covers), [description and tags](#playlist-description-and-tags), [several people](#playlists-for-several-people)
- History: [progress](#listening-history), [statistics](#play-statistics), [plays](#play-history)
- [Defaults](#defaults) and [failure modes](#failure-modes)

[ListenBrainz and Last.fm](listening-services.md) and [imports](import.md) have their own pages.

## Sessions

`GET /v1/sessions` returns the account's active sign-ins, newest first. It omits [API tokens](#api-tokens). Each row has the following fields.

| Field | Value |
| --- | --- |
| `id` | Session identifier |
| `client_name` | Device label or `null` |
| `current` | Whether the session authenticated this request |
| `created_at`, `expires_at` | UTC timestamps |
| `last_seen_at` | When the device last asked the server for something, to the minute, or `null` |
| `app` | `jellyfin` or `subsonic` for a session of such an app, null for Heya's own clients |
| `valid_tickets` | Count of unexpired file tickets attached to the session |

`DELETE /v1/sessions/{id}` revokes an owned session and its file tickets. It returns HTTP 204. Revoking the current session signs out the calling device.

`DELETE /v1/sessions/others` revokes every other sign-in. API tokens stay valid.

`PUT /v1/account/password` accepts `current_password`, `password`, and optional `revoke_api_tokens`.
It ends your other sign-ins. Set `revoke_api_tokens` to `true` to revoke your API tokens too. The default is `false`.
A wrong `current_password` returns HTTP 403 `wrong_password` and counts like a wrong sign-in. After too many, the request returns HTTP 429 `too_many_attempts`, and so does a sign-in to the account. Your sessions stay signed in. The right password clears the count. The audit list records each wrong password as `account.password_refused`.

## Change your username

Send `username` and your current `password` to `PUT /v1/account/username` with an interactive sign-in.
Use 1 to 100 characters. Leave out control characters and spaces at either end.
The server returns HTTP 204 and keeps your sign-ins. Open clients read the new name from `GET /v1/sessions/current`.
Use the new name the next time you sign in.

| Status and code | Meaning |
| --- | --- |
| HTTP 403 `wrong_password` | The current password was wrong. |
| HTTP 409 `username_taken` | Another account has the name. |
| HTTP 422 `invalid_username` | The username breaks the name rule. |

## Two-step sign-in

Two-step sign-in is off until you set it up. It adds a code from an authenticator app to password sign-in.
Your current sign-ins, API tokens and music app passwords continue to work when you turn it on or off.

| Request | Behavior |
| --- | --- |
| `GET /v1/account/two-step` | Returns `enabled`, `since` and `recovery_codes_left`. `since` is null until setup completes. |
| `POST /v1/account/two-step` | Send `password`. Use the returned `uri` or `secret` to add Heya to your authenticator. |
| `POST /v1/account/two-step/confirm` | Send `code` from the authenticator. The server enables two-step sign-in and returns `recovery_codes`. |
| `POST /v1/account/two-step/recovery-codes` | Send `password` and `code`. The server returns new `recovery_codes` and retires the old ones. |
| `POST /v1/account/two-step/off` | Send `password` and `code`. The server turns two-step sign-in off and returns HTTP 204. |

Use an interactive sign-in for these requests. A pending setup ends after 15 minutes.
Starting setup again replaces the pending secret. If two-step sign-in is already on, the server returns HTTP 409 `two_step_on`.
Confirm returns HTTP 409 `setup_ended` for an expired or missing setup and HTTP 422 `two_step_code_wrong` for a refused code.
Other requests return HTTP 403 `wrong_password` or `two_step_code_wrong` when they refuse the current password or the code.

After setup, send the authenticator code in `code` with `username` and `password` to `POST /v1/sessions`.
If the password is right, HTTP 401 `code_required` asks for a code and `two_step_code_wrong` means the code was refused.
A wrong password returns HTTP 401 `invalid_credentials` with or without a code.
A code can be used once. Sign-in failures also use the [sign-in limits](admin.md#failed-sign-ins).

Save the ten recovery codes when Heya shows them. Each works once in place of an authenticator code after setup.
You can type a recovery code with or without spaces and dashes. Uppercase and lowercase both work.
If you lose all of them and cannot open your authenticator, ask an [administrator](admin.md#two-step-sign-in-recovery) for help.

## API tokens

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

## Sections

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

A thumb on an album or artist covers their songs. See [thumbs on albums and artists](mixes.md#thumbs-on-albums-and-artists). Browse and item responses do not carry reactions. Read them from `GET /v1/profile/reactions`.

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

## Reads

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

## Operations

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
A playlist takes [song rules](lists.md#smart-lists). A list takes [rules with `media`](lists.md#smart-lists-of-movies-and-series).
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
It returns canonical UUIDs and keeps the first occurrence of each member.
For audiobook queues and bookmarks, use the chapter's `id`. A standalone chapter uses its file UUID.
Embedded chapters share a file and each has a separate ID. Use the book UUID as the bookmark's `parent`
and measure `at` in whole seconds from the chapter start.
Each operation accepts up to 500 input items. The server checks availability and grants before applying an edit.

### Chosen files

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
- A `PATCH` of the queue clears every choice.

### Answers and retries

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

## Change feed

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

The `profile` event of [live events](events.md#live-events) tells a client when to ask.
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

## Change preferences and other keys

`PATCH /v1/profile/{section}` applies up to 100 operations at the supplied revision. It accepts a body of up to 512 KiB.
For lists, playlists, loved sections and the queue, use [operations](#operations). `PATCH` still accepts them, but is deprecated there.

```json
{
  "revision": "4",
  "set": { "ambient": false },
  "remove": ["compactGrid"]
}
```

Supply at least one key in `set` or `remove`. Use each key once. Setting a key replaces its visible value. Updating a named list or playlist preserves members hidden by grants or availability. Removing the list deletes all its members.

The response contains the resulting revision, such as `{"revision":"5"}`. The server applies all operations in one transaction. An edit that leaves the stored values unchanged keeps the same revision. After a conflict, read the section again and apply the user's intended edit to the new state.

If another device saved first, read the new revision and send only the keys that the person changed.

## Pins and covers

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

Only the owner can use these routes. An upload has the same limits as [item artwork](matching.md#edit-details-and-pictures).

## Playlist description and tags

A playlist, smart or not, can have a description and tags. Send them to `POST /v1/profile/playlists/ops`:

```json
{"op_id":"<UUIDv7>","op":"describe","id":"playlist-…","description":"For long drives","tags":["road","summer"]}
```

`create` also accepts `description` and `tags`. A field that you leave out stays as it is. `""` or `[]` clears it.
A description holds at most 2,000 characters. A playlist holds at most 20 tags of at most 40 characters each.
A tag cannot contain a comma or a control character. The server trims tags and removes repeats without regard to case.

A playlist entry has `description` and `tags` when they are set. `PATCH` changes to the section do not change them.
[Search](browse.md) finds a playlist by a tag as well as by its name.

## Playlists for several people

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

## Listening history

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

Send `next` as `before` to read older progress. Positions use milliseconds. Write progress through `PUT /v1/items/{id}/progress`. Each item has one progress record.

## Play statistics

`GET /v1/profile/stats` summarizes what the account played.
Set `days` to a number from 1 to 3650, or omit it for everything. Set `group` to count one kind of title.
Send `utc_offset` in minutes, so days and hours follow the reader's clock.

Set `year` in place of `days` for one year. `years` lists every year with plays. Listens of songs that
are not in your libraries count too: `plays_outside` says how many. An entry of `top` that is not in
a library has a null `id`, with `title` and, for an album or a song, `artist_title`.
Set `part` to `numbers` for all but the sound labels, or to `labels` for those alone.

## Play history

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
    "title": "First Song",
    "creator": "Example Artist, Second Singer",
    "artist_id": "01a29578-014f-77c8-beef-3e118ffcafea",
    "artist_title": "Example Artist",
    "album_id": "01a29578-014f-77c8-beef-3e2e7e216ec7",
    "album_title": "First Album",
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

### What removal changes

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

## Source

- [Profile routes](../src/http/profile.rs)
- [Tests](../tests/profile.py) and [visibility tests](../tests/profile_visibility.py)

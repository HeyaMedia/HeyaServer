# Rooms: watch and listen together

A room lets several accounts of one server play the same titles at the same time. The client calls it a party. This page explains how a room behaves and lists its routes.

To start one, open the party button in the client and invite people, or send them the link. A room holds up to 16 people and 500 titles.

## Time

The server holds the queue, the place and the clock. A state says which place holds at which time, in the server's time. That time can lie ahead, so that all start together. An app measures its clock against `GET /v1/time`.

- Songs follow each other without a gap. The next one starts when the one before ends.
- A film waits up to 15 seconds until everybody who can play it has it loaded. It waits up to 20 seconds when an app stalls.
- After two such waits for one member within five minutes, the film goes on without them for five minutes.
- A title whose length is not known cannot be queued, as the server could not tell when it ends.
- When nobody is left, the room stops. It ends ten minutes later. After a restart of the server, the ten minutes count anew.

## Rights

Each member plays with their own account. Every answer and event is made for the member who gets it, by the rights that hold then.

| `locked` | Meaning | What the member sees |
| --- | --- | --- |
| `rights` | The account may not open the title | Only that there is an entry |
| `edition` | The account has another cut only | The title and the name of the edition |
| `streams` | The account's limit of streams is reached | The title |
| `unavailable` | The file cannot be read now | The title, if it still has a file |

An entry fixes the edition of its title. A member plays any file with the same label whose length differs by at most three seconds. A copy of the title in another library counts too.

## People

Everybody in a room may control what plays, change the queue and invite others. Only the host may remove people, make a link and end the room. After two minutes without the host, the member who joined first may do so.

A room does not exist for an account that is not in it, administrators included. Messages are deleted with the room.

## Routes

All routes start with `/v1`. The state of a room also arrives as [events](events.md#websocket-events).

| Request | Purpose |
| --- | --- |
| `GET /time` | The clock of the server |
| `POST /rooms`, `GET /rooms/current`, `DELETE /rooms/{id}` | Start, read or end a room |
| `POST /rooms/join`, `/rooms/{id}/join`, `/rooms/{id}/decline`, `/rooms/{id}/leave` | Join with a link, answer an invitation, or leave |
| `POST /rooms/{id}/play`, `/pause`, `/seek`, `/select`, `/continue` | Control what plays |
| `GET`, `POST /rooms/{id}/items` and `PUT`, `DELETE /rooms/{id}/items/{entry}` | Read and change the queue |
| `GET /rooms/{id}/people`, `POST /rooms/{id}/members`, `DELETE /rooms/{id}/members/{account}` | Find, invite and remove people |
| `POST /rooms/{id}/link` | Make a link |
| `GET`, `POST /rooms/{id}/messages` | Read and write messages |
| `PUT /rooms/{id}/output` | Report what this device can play |
| `GET`, `PUT /account/rooms` | Whether others may invite this account |

## Song requests from guests

The host can show a QR code that opens a guest page. Guests can use their phones to find songs and add them to the host's queue without an account.

The host's music library grants and age limit apply throughout the guest page. Guests can browse new albums, explore artists and their releases, and see the current song and up to five songs that wait. They can hear a preview of up to 30 seconds on their own phone. A preview leaves the queue, position, history and scrobbles alone.

Guest songs go after earlier guest requests that still wait in the queue. If there are none, the song goes after the current entry. The host's devices receive the usual `queue` event.

| Request | Effect |
| --- | --- |
| `PUT /v1/account/guests` | Opens the link or changes its settings. Send `songs_each` from 1 to 20, and a `name`. Both fields are optional. |
| `GET /v1/account/guests` | Reads the host's link and settings, or returns `{"open":false}`. |
| `DELETE /v1/account/guests` | Closes the link at once. Returns HTTP 204. |
| `GET /guest/{secret}` | Opens the guest page in English or Danish. |
| `GET /v1/guest/{secret}` | Reads `name`, `songs_left`, `songs_each`, `now`, and `next`. The response sets a cookie for the guest. |
| `GET /v1/guest/{secret}/start` | Lists up to 12 recently added albums and six random artists. |
| `GET /v1/guest/{secret}/search?q=` | Uses the library search to find up to six artists, 12 albums, and 25 songs with a file the server can reach. |
| `GET /v1/guest/{secret}/artists/{id}` | Lists releases and appearances, newest first, and up to ten songs from the public chart when available. Pass `next` as `offset` for more releases. |
| `GET /v1/guest/{secret}/albums/{id}` | Reads the album and its songs in disc and track order. |
| `POST /v1/guest/{secret}/songs` | Adds `item_id`, with an optional first name in `by`. Send JSON and the guest cookie from the same origin. Returns HTTP 204. |
| `GET /v1/guest/{secret}/artwork/{id}` | Reads a small cover or artist picture. Use `large=true` for a page heading. |
| `GET /v1/guest/{secret}/preview/{id}` | Reads a short MP3 clip and accepts a byte range. When encoders are busy it returns HTTP 503 with `Retry-After`. |

The `/v1/account/guests` routes require a sign-in. An open link has `open`, `path`, `ends_at`, `songs_each`, and `added`. Each addition has `item_id`, `by`, and `at`. At most 50 appear, newest first.

A new link uses five songs per guest and the name `Heya party`. Omitted fields keep their current values while open. The link ends 12 hours after the last host read or change, and at most 24 hours after opening.

A song stops counting against the guest's limit when it becomes current or the host removes it. An already queued song returns HTTP 409. A guest at their limit gets HTTP 429. A wrong, closed, or expired link returns HTTP 404. Too many requests from one address return HTTP 429 with `Retry-After`. Covers can stay in a private browser cache for 24 hours.

## Source

Room code is in `src/http/rooms/`. The [guest routes](../src/http/guests.rs) serve the [guest page](../src/http/guests/page.html).

| File | Holds |
| --- | --- |
| `state.rs` | The clock of a room, without a database |
| `change.rs` | The lock around each change, and saving it |
| `view.rs` | What one member sees |
| `clock.rs` | What the server does by itself |
| `live.rs` | Presence, readiness and paces, in memory |
| `entries.rs`, `members.rs`, `chat.rs` | The routes |

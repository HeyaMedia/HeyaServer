# Assistant

Heya can answer questions about the library of an account with an AI provider. An administrator turns it on, see [AI provider](admin.md#ai-provider).
`GET /v1/account/ai` says whether the account can use it: `state` is `ready`, and `tasks` lists what the server can be asked for.

What the provider gets is the question, and what the tools below return for it. Statistics, and what the account watched or played, are sent only with `may_use_history`.

## Ask a question

| Request | Behavior |
| --- | --- |
| `POST /v1/assistant/answers` | Takes `question`, at most 2,000 characters, and an optional `conversation_id`. Returns HTTP 202 with `answer_id` and `conversation_id` |
| `GET /v1/assistant/answers/{id}` | Returns the parts so far |
| `DELETE /v1/assistant/answers/{id}` | Stops the answer. Returns HTTP 204. No further request is made, and the one under way still costs money |

The answer comes over the [event socket](subtitles-and-events.md#websocket-events) of the session that asked, in messages of the type `assistant`:

```json
{"type":"assistant","answer_id":"…","conversation_id":"…","number":2,"part":{"kind":"text","text":"Here are"}}
```

`number` begins at 1. A client that misses one reads the answer again.

| `kind` | Meaning |
| --- | --- |
| `text` | `text` to add to what came before. Plain text without Markdown |
| `looking` | It uses the tool `tool` now, such as `find_songs`. The tools are those of [AI apps](ai-apps.md) |
| `found` | `items` with `kind` and `id`, the best first. `kind` is `song`, `album`, `artist`, `playlist`, `film`, `show`, `season` or `episode` |
| `proposal` | A playlist that is not saved: `name`, `song_ids` in order, and `why` or null. The client saves it when the person wants it |
| `finished`, `stopped` | The last part |
| `failed` | The last part, with `code` |

Heya checks every item against what a tool returned, so the model cannot show a title that it made up. Its text can still be wrong.

The server keeps conversations in memory only, for one hour after the last part. Nothing of them is stored in the database. A restart forgets them.
An account has one answer at a time.

| Error | Meaning |
| --- | --- |
| `not_allowed` | An administrator has not allowed AI for the account |
| `off_for_account` | The account turned AI off |
| `off` | AI or this feature is off |
| `no_key`, `key_refused`, `model_unknown` | The administrator has to look at the settings |
| `limit_reached` | The money of the month is used |
| `no_credit` | The provider wants to be paid first |
| `waiting` | The provider asked to wait |
| `unreachable`, `failed` | The provider did not answer, or not in a way that Heya understands |
| `declined` | The provider does not want to make this. Only covers and the radio host have it |
| `too_long` | The conversation is too long. Begin a new one |
| `assistant_busy` | The answer before is not finished |
| `conversation_gone` | The server has forgotten the conversation, or the account may now open or send something else than when it began. Begin a new one |

## Find a film or show from a description

`POST /v1/assistant/titles` takes `description`, such as "the one where a man lives the same day again and again". It can take some seconds. Ending the request stops it.

`titles` has at most eight entries with `kind` (`film` or `show`), `id`, `title`, `year` and `why`.
Those that the account can open come first. A title without `id` is not in the libraries of the account.
The list is empty when nothing fits. The errors are those above.

Only the description is sent, and no list of the library. An account with an [age limit](admin.md#age-limit) gets only what the limit lets through.

## Choose what to watch tonight

`POST /v1/assistant/tonight` suggests up to five titles that are in the library.

| Field | Meaning |
| --- | --- |
| `of` | `films`, `shows` or `both` |
| `minutes` | The time available, 10 to 600, or null. A show counts with an episode of the usual length |
| `mood` | A wish in own words, at most 300 characters, or null |
| `with` | Another account, or null |

`titles` has `kind`, `id`, `begun` and `why`, the best first. `begun` tells whether the account that asked has begun the show.

Heya chooses up to 120 titles that both accounts can open and that fit the time. The provider gets their names, years, lengths, ratings and genres, and picks from them. Each request looks at other titles.
What the account that asked has seen to the end is left out. That of the other account is left out only when it has `may_use_history` on.

`GET /v1/assistant/people` lists the accounts for `with`: those that accept room invitations and use AI themselves. Any other one gives HTTP 404 with `person_not_available`.

## What happened so far in a show

`POST /v1/assistant/recaps` takes `show`, the ID of a show, and `language`, such as `da`. A client can offer it when a show was left for some weeks.

`text` tells the story up to the last watched episode, and `until` names that episode with `season` and `episode`.
The provider gets the summaries of the last 30 watched episodes, and nothing about later ones. It must not use what it knows from elsewhere.
`text` is null when Heya does not know enough about these episodes. The client then says so.

The account needs `may_use_history`, because watched episodes are sent. Without it the answer is HTTP 403 with `history_off`.

## Paint a cover for a playlist

`POST /v1/playlists/{id}/cover/suggestion` paints a picture for a playlist of the account. It takes `wish`, at most 300 characters, or nothing. It can take some minutes.

The answer is the picture itself, and nothing is stored. A client shows it, and sends it to `POST /v1/playlists/{id}/cover` when the person wants to keep it.

The provider gets the name of the playlist, up to four genres, the decade of most of its songs, and the wish. It gets no songs or artists.
With the first model of the list, a picture costs a little more than one cent.

## The radio host

The host speaks a few sentences between two songs. It is off until the person turns it on.

`GET /v1/account/radio-host` reads the choice of the account, and `PUT` changes it. `PUT` needs a real sign-in.

| Field | Default | Meaning |
| --- | --- | --- |
| `on` | `false` | The host speaks |
| `songs_from`, `songs_to` | 5, 8 | After how many songs, 1 to 50. The client picks a new number in this range after each break |
| `voice` | `marin` | One of `voices` |
| `language` | null | A code such as `da`. Null is the language of the app |

`POST /v1/assistant/breaks` makes a break. It takes `after`, the song before it or null, `before`, the next song, and `language`, the language of the app.
The answer has `id`, `text`, `url`, `duration_ms` and `ai_voice`. `url` loads the sound as MP3. It holds a ticket, needs no other sign-in, works for an hour and takes `Range`.

- A break takes about five seconds. Ask while the song before still plays. When the break is not there in time, play on without it.
- The same two songs give the same break again for an hour. It is kept in memory only.
- The client has to show that the voice is made by AI. The host says so itself in its first break, and again after two hours without one.
- An account gets one break at a time, and at most 20 an hour. The codes are `host_busy` and `host_resting`. `host_off` means that the person has not turned the host on.

`POST /v1/assistant/voices` lets a voice speak between two invented songs, so that a person can choose one before the host is on. It takes `voice` and `language`, answers like a break, and needs a real sign-in.

- The server keeps each sample by voice, language and model, so that it is paid for once. A new one takes about five seconds. A kept one also plays when the limit of the month is reached.
- An account can ask for 30 new samples an hour. After that the code is `host_resting`. They do not count as breaks.

The provider gets the names of both songs, their artists, albums and years, and the beginning of the description of the next artist. It must not use anything else.
How often and when the person played the next song is sent only with `may_use_history`.

## Source

`src/http/ai/`, and the tools in `src/http/tools/`.

# Assistant and radio host

Heya can use an AI provider to answer questions about your library, suggest titles, tell what happened in a show, paint covers and present a radio show. An administrator chooses who can use these features. Finding a film from its story works locally. The other features need an [AI provider](admin.md#ai-provider), which can cost money.

This page explains each feature, what the provider gets, and the routes for client developers.

## Contents

- [Ask a question](#ask-a-question)
- [Find a film or show from a description](#find-a-film-or-show-from-a-description)
- [Choose what to watch tonight](#choose-what-to-watch-tonight)
- [What happened so far in a show](#what-happened-so-far-in-a-show)
- [Paint a cover for a playlist](#paint-a-cover-for-a-playlist)
- [The radio host](#the-radio-host)

## Before you start

Check `GET /v1/account/ai`. When `state` is `ready`, the account can use the features in `tasks`.
If `state` is `off` or `no_key`, the account can still search locally when `on` is true and `tasks` includes `titles`.

What the provider gets is the question, and what the tools below return for it. Statistics, and what the account watched or played, are sent only with `may_use_history`.

## Ask a question

| Request | Behavior |
| --- | --- |
| `POST /v1/assistant/answers` | Takes `question`, at most 2,000 characters, and an optional `conversation_id`. Returns HTTP 202 with `answer_id` and `conversation_id` |
| `GET /v1/assistant/answers/{id}` | Returns the parts so far |
| `DELETE /v1/assistant/answers/{id}` | Stops the answer. Returns HTTP 204. No further request is made, and the one under way still costs money |

The answer comes over the [event socket](events.md#websocket-events) of the session that asked, in messages of the type `assistant`:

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
Only titles the account can open appear. The server searches names and stories locally. It checks library access and age limits and groups copies as in normal search.

With no language model configured, the results come directly from search and `why` is empty. With a provider, only your description is sent. The provider orders and phrases the clues. Heya checks them against the local matches. It never sends a list of library titles for this question.

## Choose what to watch tonight

`POST /v1/assistant/tonight` suggests up to five titles that are in the library.

| Field | Meaning |
| --- | --- |
| `of` | `films`, `shows` or `both` |
| `minutes` | The time available, 10 to 600, or null. A show counts with an episode of the usual length |
| `mood` | A wish in own words, at most 300 characters, or null |
| `with` | Another account, or null |

`titles` has `kind`, `id`, `begun` and `why`, the best first. `begun` tells whether the account that asked has begun the show.

Heya prefers titles and stories that fit the wish, then considers genres and themes. It chooses up to 120 titles that both accounts can open and that fit the time. The provider gets their names, years, lengths, ratings and genres, and picks from them. Each request looks at other titles.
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
| `voice` | The one that fits | The voice that speaks. `PUT` takes any name that the provider knows, up to 100 characters. Null, or left out, is the one that fits the character |
| `language` | null | A code such as `da`. Null is the language of the app |
| `character` | `easy_going` | One of `characters`: also `cheeky`, `late_night`, `big_energy` and `just_the_facts`. It shapes the words and the voice |
| `place` | null | The town whose weather the host can mention, with `id`, `name`, `region` and `country` |

`GET` says more about the voice:

- `voice_list` holds the voices that Heya knows for the present model, with `name`, `title` and `language`. A key with voices of its own has them first. `voices` holds the names alone.
- `voice_suggested` speaks when the person chooses none. It is what an administrator chose for the character, or else what Heya suggests. `voice_fits` is true while the person has chosen none.
- `voice_chosen` is what the person chose. When it cannot speak, `voice` is another one, and `voice_problem` says why with `reason`, `refused` or `not_in_model`, and the words of the provider in `message`. The choice stays, and speaks again when it can.

`PUT` takes the `id` of a town as `place`, and null removes it. `character` and `place` stay as they are when they are left out.
`GET /v1/assistant/places?q=&language=` finds towns. An `id` from there can be chosen for an hour. When the weather service does not answer, the code is `places_unreachable`.

`POST /v1/assistant/breaks` makes a break. It takes `after`, the song before it or null, `before`, the next song, and `language`, the language of the app.
The answer has `id`, `text`, `url`, `duration_ms` and `ai_voice`. `url` loads the sound as MP3. It holds a ticket, needs no other sign-in, works for an hour and takes `Range`.

- A break takes 20 to 30 seconds to make, because the voice speaks it live. Ask in the last 75 seconds of the song before, and not with less than 50 seconds left. When the break is not there in time, play on without it.
- Ask only when the break will most likely be heard. Ending the request, such as after a skip, stops the voice, and only the time until then is paid.
- When a voice is refused, the next one speaks in the same request: the choice of the administrator, then the suggestion.
- It lasts up to 20 seconds, for the beginning of the next song. It is shorter for a short song. A song under 19 seconds gets none, with the code `song_short`.
- The same two songs give the same break again for an hour. It is kept in memory only.
- The client has to show that the voice is made by AI. The host says so itself in the first break of a session.
- The host remembers its last ten breaks of a session for two hours, so that it does not repeat itself. It forgets them when the account turns AI or its history off, or can open other libraries.
- An account gets one break at a time, and at most 20 an hour. The codes are `host_busy` and `host_resting`. `host_off` means that the person has not turned the host on.

Two models work together. The task `host_words` writes the text, and then how an actor would play it. The task `host` performs that. Both must be on. A break costs about 2 cents with the suggested models.
Heya compares what the voice said with the text. A break with another name or number, or with other words, is not played, and the code is `failed`. Heya does not let a text be spoken that holds an address or a number to call.

`POST /v1/assistant/voices` lets a voice speak between two invented songs, so that a person can choose one before the host is on. It takes `voice`, `language` and `character`, answers like a break, and needs a real sign-in.

- Any name can be tried. A voice that the provider refuses gives `voice_refused`, with the words of the provider in `value`. No other voice takes its place here.
- A new sample takes 20 to 30 seconds and comes in one piece.
- The server keeps each sample by voice, language, character and model, so that it is paid for once. A kept one also plays when the limit of the month is reached.
- An account can ask for 30 new samples an hour. After that the code is `host_resting`. They do not count as breaks.

### What the host knows

Heya picks up to six facts for each break, and the model tells one or two of them:

- About both artists: where they are from, a birthday, members and groups, the beginning of the description, and releases that are new or coming.
- About the songs: who wrote and produced them, what they have in common, and a round birthday of the album.
- The day, the time of day, and the weather: not in the first two breaks of a session, and then at most once an hour.
- Only with `may_use_history`: how often and when the person played the next song.

The AI provider gets these facts, the names of both songs, their artists, albums and years, and the last ten breaks. It must not use anything else.

The weather comes from [Open-Meteo](https://open-meteo.com/), under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). A client has to name it with a link. It is free for private use. It gets the place rounded to a tenth of a degree and nothing about the account. Heya keeps the answer for an hour. The AI provider gets the name of the town, never its position.

## Source

- [AI features](../src/http/ai/)
- [Tools of the assistant](../crates/browse/src/http/tools/)


## Questions over a playing video

`GET /v1/assistant/watch/{id}` lists the questions the server can answer about the playback with that ID. The playback must belong to the same signed-in session. Send the playback ID and position in `watch` when posting to `/v1/assistant/answers`. The usual assistant event stream carries the result.

The server reads the playing title and tracks from the playback session. It answers cast and adaptation questions from library credits and title facts. It does not show a plot description before the viewer confirms that they want the ending. It never uses a synopsis of a later episode. An unrecognized scene falls back to the billed cast and says when face recognition is still running.

The viewer can share up to five minutes of completed cues from the selected subtitle track. With permission, the provider can highlight dialogue for a recap. For a typed question that needs dialogue, it receives the question and those cues and can answer in plain text. If the cues cannot support the answer, Heya says so. The provider has no tools and receives no dialogue past the position, film images, cast photos, title records, account data, or conversation history.

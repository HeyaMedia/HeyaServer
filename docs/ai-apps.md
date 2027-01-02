# AI apps

AI apps that know the Model Context Protocol (MCP) can find, read, make and play things in Heya.
An administrator turns this on. It is off after installation.

Heya sends nothing to an AI company by itself. The AI app asks Heya, and the answers go to that app.

## Connect an app

1. As an administrator, open **Settings** → **AI** under **Your media**. Turn on **AI apps**.
2. Open **Settings** → **AI** under your account. Turn on **Let AI apps use my account**.
3. Press **Connect** and enter a name. Choose **Read only** if the app must not change anything.
4. Press **Create token** and copy what Heya shows. It shows the token once.
5. In the AI app, add an MCP server with the address of your Heya server and `/mcp`, such as `https://media.example/mcp`.
6. Give the app the token as a bearer token.

For Claude Code, the last two steps are one command:

```sh
claude mcp add --transport http heya https://media.example/mcp --header "Authorization: Bearer TOKEN"
```

An app that lists its servers in a file often takes this form:

```json
{
  "mcpServers": {
    "heya": {
      "type": "http",
      "url": "https://media.example/mcp",
      "headers": { "Authorization": "Bearer TOKEN" }
    }
  }
}
```

An app that takes only OAuth sign-ins cannot connect. Heya does not offer OAuth.
An AI service that calls from its own computers must reach your server over the internet.

## What an app can do

Each token belongs to one account. The app sees only the libraries of that account, within its age limit.

| Tool | Needs changes | What it does |
| --- | --- | --- |
| `search` | No | Finds songs, albums, artists, films, shows and episodes by name, and films and shows by story |
| `find_songs` | No | Finds songs by genre, year, mood, tempo, energy, length or sound. Gives the energy, tempo and key of each |
| `similar_music` | No | Finds what sounds like a song, an album or an artist |
| `list_genres` | No | Lists the genres of songs, films or shows |
| `find_films_and_shows` | No | Finds films and shows by genre, year, rating, length, theme and watched state |
| `next_episodes` | No | Lists the next episode of each started show |
| `get_title` | No | Reads one title and what it holds |
| `list_playlists`, `get_playlist` | No | Read your own playlists |
| `my_statistics` | No | Reads what you played |
| `create_playlist` | Yes | Saves a new playlist. Songs of about the same energy change places so that a player can mix them, unless `keep_order` is true |
| `change_playlist` | Yes | Renames or describes a playlist, adds songs or takes them out |
| `order_playlist` | Yes | Puts the songs of a playlist in a new order |
| `set_loved` | Yes | Loves a song, an album or an artist, or stops |
| `list_players`, `play_songs` | Yes | Play songs in one of your running Heya apps |

No tool deletes a playlist or media, changes a file or a setting, or reads what another account did.
An answer never holds a path or an account name. `list_players` gives the names of your devices.

`energy` goes from 0, very calm, to 100. Heya calculates it from the mood scores of the [music analysis](sonic.md).
A song without this analysis has no energy.

## Turn it off

- To end one app, remove its token.
- To end all AI apps for your account, turn MCP off in your settings. Your tokens stay.
- An administrator can turn MCP off for an account or for the server.

A read only token cannot change anything at any address of the server. Heya answers `403 read_only`.

## Protocol

`/mcp` takes one JSON-RPC message with each `POST` and answers with JSON. It keeps no session and opens no stream.
It speaks version `2026-07-28`, and the versions back to `2024-11-05` that begin with `initialize`.

| Status | Code | Meaning |
| --- | --- | --- |
| `404` | `mcp_off` | MCP is off for the server |
| `403` | `mcp_not_allowed` | An administrator does not allow it for this account |
| `403` | `mcp_off_for_account` | The account turned it off for itself |
| `403` | `origin_not_allowed` | A web page of another server sent the request |
| `401` | `token_required` | The request came with a sign-in and not with a token |
| `429` | | The token sent too many requests. `Retry-After` says how long to wait |

A token can send 60 requests at once, and then two each second.
A tool that refuses a call answers with `isError` and a sentence that the model can act on.

| Request | Purpose |
| --- | --- |
| `GET /v1/account/mcp` | Shows `enabled` for the server, `allowed` by the administrator, `on` for the account, and `path` |
| `PUT /v1/account/mcp` | Takes `on`. Needs a password sign-in |
| `GET`, `PUT /v1/admin/apps/mcp` | Reads or sets `enabled` for the server |

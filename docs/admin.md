# Administer Heya Server

This guide is for the person who runs a Heya server. It explains accounts, access from outside, background work and support.

Most tasks have a page in the **Settings** of the client, under **Every day**, **Your media** and **The server**. Only administrators see these groups. The names in `code` belong to the [administration API](admin-api.md).

## Contents

- [Administrators](#administrators)
- [Accounts](#accounts): libraries, permissions, age limits, streaming limits
- [Network](#network): home networks, proxies, addresses, HTTPS, router
- [Background work](#background-work): schedules, time windows, queues
- [Libraries](#libraries): metadata language, skip markers
- [Last.fm API key](#lastfm-api-key)
- [AI provider](#ai-provider)
- [Restart, log level and support](#restart-log-level-and-support)

Related pages: [libraries and scans](library.md), [corrections and matching](matching.md), [backups and updates](operations.md).

## Administrators

The [installation guide](install.md) creates the first administrator. For another one, use the client or the command line:

```sh
heya user add NAME --admin
heya user promote NAME
```

The first command asks for the password. The second one makes an existing account an administrator and ends its sign-ins.

- An administrator still needs access to a library to open its titles.
- An administrator cannot delete, disable or demote their own account in the client.
- The activity list keeps the actions of administrators for 30 days. An action on the command line appears as `command line`.

## Accounts

A new account opens no library until you grant one. Changing a role or a password, or disabling an account, ends its sign-ins and [API tokens](profile.md#api-tokens).

### Two-step sign-in recovery

An account can turn on [two-step sign-in](profile.md#two-step-sign-in) for itself.
If someone loses both their authenticator and recovery codes, sign in as an administrator and turn off two-step sign-in for that account.
From the server, run `heya user disable-two-step NAME`.
The account can then sign in with its password and set up two-step sign-in again.

### Access to libraries

Choose single libraries, or all of them. `all_libraries` also covers those that you add later.

### Permissions

An administrator has every permission.

| Field | Default | What it allows |
| --- | --- | --- |
| `may_download` | On | Download files and keep songs on a device. Reading a book is not a download. |
| `may_edit_metadata` | Off | Correct details and pictures of titles in the libraries of the account |
| `may_see_activity` | Off | See what plays now from those libraries, and find titles that nobody has started |
| `may_translate` | On | Have lyrics [translated](lyrics.md#translated-lyrics) |
| `may_fetch_subtitles` | On | Download [subtitles](subtitles.md#subtitle-lookup) |
| `may_share_playing` | On without an age limit | Show others outside this server what it plays, such as in Discord. The server has no connection to Discord. The client follows this setting. |
| `may_use_ai` | Off | Use the features that ask an [AI provider](#ai-provider), which cost money |
| `may_use_mcp` | On | Let [AI apps](ai-apps.md) use the server as this account |
| `may_request` | Off | [Request](requests.md) films, series and albums that the libraries lack |

Matching, review lists and commands to other players stay with administrators.

### Age limit

An age limit hides films, series, seasons and episodes above an age from 0 to 21. Books have no rating.

Below 18, it also hides explicit songs, and albums that have no other songs: in lists, search, radios and mixes, and in Subsonic and Jellyfin apps. Heya knows an explicit song from Deezer and Apple, or from the word in its name. Songs that nobody calls explicit stay visible.
A hidden title is absent from every list and count. A request for it gets the same answer as for a title that does not exist.

- **Unrated titles** stay hidden unless you turn on `show_unrated`.
- **The age of a title** comes from a correction by hand. Next comes the rating of the country that you choose for the server, and then the strictest known rating of any country.
- **Copies:** The highest rating of all copies counts, also of those in a library that the account cannot open.
- **Extra files** such as trailers follow the titles in their folder.
- **Titles that no library has** can appear by name in related titles, credits and collections. Heya knows no rating for them, so they count as unrated.

An administrator cannot have an age limit. An account with an age limit cannot have `may_edit_metadata`, because the editor shows every title.
A stricter limit ends the running streams of the account.

### Streaming limits

Each limit is empty at first, which means no limit.

| Field | Limit |
| --- | --- |
| `max_video_height` | Picture height, 144 to 8640 |
| `max_video_kbps` | Video bitrate, 500 to 200000 |
| `max_music_kbps` | Music bitrate, 128 to 10000 |
| `may_convert_video` | Whether the server may convert video for the account |
| `max_streams` | Sign-ins that can play at the same time, 1 to 100 |

The server picks a permitted copy or converts the file. If neither is possible, it refuses to play.

- A stricter limit ends the running streams of the account. A raised limit does not.
- A sign-in never counts against itself. A stream that reads nothing for 60 seconds stops counting.
- Books have no limits, and administrators have none.
- To promote an account with limits, clear them first or run `heya user promote NAME --clear-limits`.

### What a device can play

Some apps claim that their device plays everything. Films then stutter, stay black or have no sound on it.
Under **Settings** → **Users** → **Signed-in devices**, press **Can play** at the device and choose what it can and cannot play.
Heya converts the rest for it from the next start of a film.
This wins over what the app says, and the device keeps it when it signs in again.

### Limits outside the home networks

These limits of the server apply to players outside the [home networks](#home-networks-and-trusted-proxies). They hold the number of players of one account and the best quality.

- The limits of an account hold everywhere. Outside, the stricter one counts.
- An account can have its own values for outside.
- A player at home does not count against the players outside.
- A stricter limit ends what plays outside, unless the account has its own value.
- A player that leaves home keeps its quality until its next title.
- `pause_minutes` ends a film or an episode that was paused for that long, from 5 to 1440 minutes. Music never ends this way.

### Failed sign-ins

Heya counts failed sign-ins for each account and each address. After 10 for an account or 20 for an address, it refuses with `too_many_attempts`.
One failure stops counting every 30 seconds for an account and every 15 seconds for an address.
A complete sign-in clears the account's sign-in count.
Wrong authenticator or recovery codes count as failed sign-ins.
The server also limits each account to 300 failed code checks in 24 hours across all addresses.
This limit survives a restart. A wrong password cannot spend it.

## Network

By default the server speaks HTTP at the address and port of `HEYA_LISTEN`. Before you open it to the internet, set up [HTTPS](#https).

### Home networks and trusted proxies

Heya treats a request from home differently from one outside. Limits and the HTTPS rule depend on it.

- **Home:** Without a list of your own, home means the private address ranges, `100.64.0.0/10` as Tailscale uses it, and the IPv6 networks of the server.
- **Proxies:** If a reverse proxy stands before Heya, enter its address. Otherwise everybody behind it has one address and one count of failed sign-ins.
- **Check:** The page shows how the server sees your own request. Look at it after each change.

Trust only an address that no client can use. Whoever sends from it can claim any address.
A request with forwarding headers from an unknown address does not count as home. `ignored_proxy` names the last such sender.

Do not keep full addresses in the access log of the proxy. Jellyfin and Subsonic apps send their sign-in in some of them.

### Addresses of the server

Clients get a list of addresses after sign-in and use the best one for their place. They move only when the server at the new address proves to be the same one.

- The server finds its own addresses, except in a container. There, add the address that you type in the client.
- Mark an address as `home` when only the home networks reach it, and as `outside` otherwise.
- **Check from outside** asks heya.media whether a port of your public address leads to this server. That service learns the address and the port, and stores neither.
- The identity of the server is a key in `keys` in the [data directory](operations.md#data-directory). Back it up. With a new key, clients see another server.

The server can also [announce itself](operations.md#let-devices-find-the-server) on the local network.

### Address for Chromecasts

A Chromecast fetches music and films from the server itself. The server has to reach the device at its port, usually 8009.

Heya uses the address of the app when that is an IP address at home, or else an address of the server at home.
Set another one with `PUT /v1/admin/network/casting` and `{"address":"http://192.168.1.2:3070"}`. `null` lets the server choose again.

Use an IP address. A Chromecast asks a public DNS server, so it does not find a name that only your network knows.

### Chromecasts

`GET /v1/admin/devices` lists the Chromecasts that apps found.

- **Add one by hand** with `POST /v1/admin/devices` and `{"address":"192.168.1.9"}`, when no app finds it. `port` is 8009 without a value. The server has to reach the device, or it answers `device_unreachable`. All apps at home then show it.
- **Choose who may use it** with `PUT /v1/admin/devices/{id}` and `{"everyone":false,"accounts":["ID"]}`. Administrators always may. What another account plays there stops.
- **Remove it** with `DELETE /v1/admin/devices/{id}`. A device that an app still finds comes back, open to everyone. To keep it from others, limit it instead.

The limit holds in Heya. Somebody in your network can still play on the device with another app.

### HTTPS

The server answers HTTPS and HTTP at the same port. There are three ways to get a certificate.

| Way | What you need | Renewal |
| --- | --- | --- |
| Your own certificate | The whole chain and the key as PEM text, your own certificate first | By you, before it ends |
| Let's Encrypt | A domain name whose port 443 leads to this server | By Heya |
| Cloudflare | A domain at Cloudflare and a token with **Zone Read** and **DNS Edit** for that zone only | By Heya. No open port is necessary for the certificate. |

- A new certificate counts from the next connection on, without a restart.
- Your own certificate wins while it is valid. From 14 days before the end, the dashboard shows a warning.
- After a failed order, Heya tries again after 15 minutes, one hour, six hours and then once a day.
- The keys are encrypted in the database. The key for that is in the data directory.

With Cloudflare, the domain also follows your public address. Heya checks it every five minutes and changes only its own records.
`home_address` makes `home.` before your domain lead to the server inside your home. Some routers drop such answers.
Leave `proxied` off for films and series. The terms of Cloudflare do not allow video through its free proxy.

A reverse proxy that you run yourself can provide HTTPS too. Then enter it as a trusted proxy.

#### Require HTTPS

This rule applies outside the home networks. At home, HTTP always works.

| Value | Effect |
| --- | --- |
| `off` | HTTP works from everywhere. This is the default. |
| `preferred` | A browser moves to the `https` address of the same name, when you added one. |
| `required` | A browser moves in the same way. The server refuses every other request over HTTP. |

`required` needs a certificate or a trusted proxy, and your own request must pass the new rule.

### Port at the router

Heya can ask your router to forward a port, with PCP, NAT-PMP or UPnP. Open **Settings** → **Network** → **From outside** and press **Open port 443**.

It needs a certificate, `required` as the HTTPS rule and administrator passwords that are neither `admin` nor the user name.
The router forwards for one hour at a time and Heya renews it. A server that is gone leaves no open port. Heya also closes the port when a condition is no longer met.

A router often does not hear a server in a container. Then forward the port in the settings of the router.

## Background work

Scans, analyses, previews and pictures run in the background, at a lower priority than playback.

Heya limits how many such programs run at once. The limit starts at the number of processor cores.

- While somebody plays, two programs run.
- For 15 seconds after somebody opens a page, two programs run.
- On Linux, the limit falls while the disks or the processor are busy, and rises again afterwards.

A program that already runs continues.

### Schedules

Times are in Coordinated Universal Time (UTC). Change them under **Settings** → **Overview** → **Activity** or with `heya cron`.

| Schedule | Default | At first | What it does |
| --- | --- | --- | --- |
| `library_scan` | Minute 37 of each hour | Off | Scans the libraries with scheduled scans |
| `metadata_refresh` | Minute 23 of each hour | Off | Asks again for metadata that is older than the interval of its library. The first library with an interval turns it on. |
| `sonic_analysis` | Minute 43 of each hour | Off | Queues new songs for [music analysis](sonic.md) in the libraries that have it |
| `song_edges` | Minute 23 of each hour | On | Looks for songs whose beginning, end or beats are still to be [measured](sonic.md#what-was-done-to-each-song). When it is off, none are measured |
| `cleanup` | Minute 17 of each hour | On | Removes expired sign-ins and records older than 30 days |
| `clean_up` | 03:30 each day | On | Runs the nightly [clean-up](operations.md#clean-up) |

```sh
heya cron list
heya cron resume library_scan
heya cron set clean_up "0 4 * * *"
heya cron run library_scan
```

### Work windows

A work window limits one kind of background work to a time of day, in the local time of the server. No kind has a window at first.

| Kind | Work that waits outside the window |
| --- | --- |
| `library_scans` | Scheduled scans, and scans after a folder change |
| `maintenance` | Scheduled tasks |
| `music_analysis` | Scheduled music analysis |
| `skip_markers` | Automatic detection of intros and credits |
| `audio_preparation` | Loudness and fingerprints |
| `video_preparation` | Seek indexes and seek-bar pictures |
| `artwork` | Prepared pictures |
| `saving` | Pictures and NFO files beside the media |

A window can cross midnight. A job that runs when the window closes finishes. Work that a person asks for never waits, such as a file that somebody plays or a scan that you start.
Metadata lookups have no window.

### Queues

A paused queue takes no new jobs, also not inside its window. Running jobs finish.
You can change the number of workers of each queue and the time that one task may take.

A failed job keeps its error until its history ends. Retry it, or run its schedule again.

## Libraries

[Libraries and scans](library.md) explains folders, scans and names. Two settings are useful to know here.

### Metadata language

Each library has a language for titles, descriptions and artwork. The default is `en-US`.

```sh
heya library configure "Movies" --metadata-language de-DE
```

After a change, the server reads matched titles again, about three each second. Corrections by hand stay.
Use `default` to return to the default language.

### Automatic skip markers

Turn on `detect_markers` for a TV or anime library to [find intros and credits](playback.md#skip-markers) in new episodes. It is off at first.
A season needs two episodes. Heya compares their sound, and reads each file once.

## Last.fm API key

Last.fm needs an API key and a secret for each server.

1. Create an API account at Last.fm.
2. Enter the key and the secret in the client.

Each person can then [connect a profile](listening-services.md#lastfm). Without the key, their plays wait.

## AI provider

Some [features](assistant.md) ask OpenAI, or another provider with the same Responses interface. They cost money and are off until you turn them on.

1. Enter the address and the key of the provider.
2. Set a limit for each month. All accounts share it.
3. Choose a model for each task, and turn off the tasks that you do not want.
4. Test a model. The test says what it cost.
5. Give `may_use_ai` to the accounts that may use it.

Each person also has a switch, and must allow the use of their history. Without that, Heya sends nothing about what the person played.

- **Key:** It is encrypted and never shown again. It belongs to its address. Another address forgets it.
- **Address:** It needs HTTPS. A computer in the home network can use HTTP and needs no key.
- **Limit:** It starts at 5 US dollars (`cents_per_month` of 500). A month begins on the first day in UTC. 0 allows nothing.
- **Counting:** Heya reserves the most that a request can cost, and corrects the sum afterwards. A request that breaks off counts in full.
- **Prices:** A model that Heya does not know needs its price. Without one, the server refuses it.
- **Models:** The list shows which models fit a task, and when the provider shuts one down.

## Restart, log level and support

- **Restart:** The server stops its work, gives open requests up to 10 seconds and starts again. A container or service manager sees no exit.
- **Log level:** Choose `error`, `warn`, `info`, `debug` or `trace` while the server runs. A restart returns to the configured level.
- **Report:** `heya doctor` prints the health of the server and its tools. It contains no account names, paths, titles or tokens.
- **Support bundle:** This zip file holds the report, settings, counts and the last 2,000 log lines.

The bundle removes tokens, passwords, email addresses and values that look like keys. The log in it can still contain file paths, titles, host names and account names. Read it before you share it.

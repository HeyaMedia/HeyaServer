# Contribute to Heya Server

This guide is for everybody who wants to help with the server. It explains how to run a checkout, test a change and send it.

You can help without code: [report a bug](https://github.com/HeyaMedia/HeyaServer/issues), try an app and tell us [whether it works](docs/jellyfin-apps.md#apps-that-were-tried), or make a [guide](docs/README.md) clearer.

## How the parts fit together

![Heya Client talks to Heya Server over HTTP and WebSocket, and other apps do so over HTTP. The server keeps its data in PostgreSQL and a data directory, reads your media and asks Heya Metadata, which asks sources such as TMDB and MusicBrainz. The client and the server are built with the crates of HeyaShared.](docs/images/parts.svg)

The server is one Rust program. It answers requests, runs background jobs and keeps the time for schedules. Its code is split into crates:

| You want to change | Look in |
| --- | --- |
| Pages, search and collections | `crates/browse` |
| Playing, converting, rooms and casting | `crates/play`, and `src/http/playback` |
| Scans, file names and skip markers | `crates/library` |
| Which title a file is | `crates/matching` |
| History, mixes and podcasts | `crates/personal` |
| Jellyfin and Subsonic apps | `crates/compat` |
| Accounts and server settings | `crates/admin`, and `crates/media` for rights |
| These guides and the documentation site | `docs/` and `site/` |

[Source layout](docs/develop.md#source-layout) lists every crate and what it may use.

## Set up

You need Rust, CMake, FFmpeg, `bsdtar` and Docker. [Develop](docs/develop.md#prerequisites) has the details.

1. Fork and clone the repository.
2. Write a password into a file outside the repository, such as `~/heya-db-password`, that only you can read.
3. Start the database, prepare it and create an administrator:

   ```sh
   export HEYA_DB_PASSWORD_FILE=~/heya-db-password
   export HEYA_DATABASE_URL="postgres://heya:$(cat ~/heya-db-password)@127.0.0.1:15470/heya"
   make db
   make cli ARGS=migrate
   make setup
   ```

4. Run `make backend`.
5. Open `http://127.0.0.1:3070/docs`. It shows every request of the API.
6. Run `make hooks`. Git then looks for secrets and private files before each commit.

The first build takes several minutes. To see the server with its client, [connect the desktop app](https://github.com/HeyaMedia/HeyaClient#download) to `http://127.0.0.1:3070`.

## Test

| What you changed | Command |
| --- | --- |
| Anything | `make fmt`, then `scripts/test-changed` |
| Code of one crate | `cargo test --locked -p heya-compat --lib`, with the name of the crate |
| A route | `cargo test --locked -p heya --test service -- --ignored rooms::`, with the name of the area |
| A guide | `python3 site/build.py`. It finds links that lead nowhere. |

`scripts/test-changed --list` shows what it would run. Service tests need Docker, and start a database of their own.

Read the [rules for contributors](AGENTS.md) before your first change. They are short, and they hold for people and for AI agents.

## Before you write code

- **A small correction** needs no question. Open a pull request.
- **A new feature, or a change that people see,** needs an [issue](https://github.com/HeyaMedia/HeyaServer/issues) first. Say what you want to do and wait for an answer. That protects you from work that nobody can take.
- **A first task:** Look for an issue that says so, or ask for one in an issue.

## What a good change looks like

- It does one thing, and its description says what is different for a person.
- It has a test that fails without it, when it changes behavior.
- It uses a function or component that exists, before it adds another one.
- It changes the guide that describes the behavior, in the same pull request.
- It holds only invented names, titles, hosts and media. Never add a file from your own library.

Tools that use AI are welcome. You answer for the result: read every line, run it, and be able to explain it.

## Send it

1. Fork the repository and make a branch.
2. Make the change, and run the checks above.
3. Open a pull request against `main`. Name the checks that you ran, and what you did not check.

Pull requests start no workflow on GitHub, so nobody sees a green or red mark. A maintainer runs the tests before the merge.
Your change then has the [MIT license](LICENSE), as all the code here.

## Report a security problem

Open an issue that says only that you found one, without details. A maintainer answers how to send them.

## Be kind

People of every experience write here. Talk about the change, not about the person.

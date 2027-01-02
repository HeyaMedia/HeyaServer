# Develop Heya Server

Build, run, test and release a checkout of this repository. No other Heya repository is necessary.

## Contents

- [Prerequisites](#prerequisites)
- [Run a checkout](#run-a-checkout)
- [Commands](#commands)
- [Source layout](#source-layout)
- [Migrations](#migrations)
- [Tests](#tests)
- [Git hooks](#git-hooks)
- [Documentation site](#documentation-site)
- [Test data](#test-data)
- [Shared crates](#shared-crates)
- [Vendored code](#vendored-code)
- [Release](#release)

## Prerequisites

- A stable Rust toolchain with `rustfmt` and Clippy. GitHub Actions uses Rust 1.100.1.
- A C and C++ compiler, CMake and Make
- FFmpeg with `ffprobe`
- `bsdtar`, which reads archives such as books. macOS has it. On Debian, install `libarchive-tools`.
- Docker with Compose, for PostgreSQL and the service tests

The first build downloads ONNX Runtime.

## Run a checkout

1. Create an owner-only file outside the repository with a password for the database.
2. Set `HEYA_DB_PASSWORD_FILE` to its path.
3. Run `make db`. It uses `compose.dev.yaml`. PostgreSQL then listens on `127.0.0.1:15470`, with the user and the database `heya`.
4. Set `HEYA_DATABASE_URL` to `postgres://heya:PASSWORD@127.0.0.1:15470/heya`.
5. Run `make cli ARGS=migrate`.
6. Run `make setup` and enter a name and a password for the administrator.
7. Run `make backend`.
8. Open `http://127.0.0.1:3070/docs` for the interactive API reference.

To get titles, texts and pictures, set `HEYA_METADATA_URL` to `https://heya.media` before step 7. No sign-up is necessary. See [Metadata and matching](enrichment.md).

Heya keeps its own files in `.data` below the working directory. `HEYA_DATA_DIR` selects another directory.

The repository holds no browser client. To serve one, set `HEYA_WEB_DIR` to a build of [Heya Client](https://github.com/HeyaMedia/HeyaClient).

## Commands

| Command | Effect |
| --- | --- |
| `make backend` | Run the server, the worker and the scheduler in one process. |
| `make cli ARGS='…'` | Run one `heya` command, such as `make cli ARGS='library list'`. |
| `make setup` | Create the first administrator in the terminal. |
| `make ready` | Check that the database, the worker and the scheduler are ready. |
| `make db` | Start the development database in Docker. |
| `make fmt` | Format the Rust code. |
| `make acceptance` | Run a selection of the service tests. |
| `make database-test` | Run one unit test that needs a database. |
| `make image` | Build a local Linux AMD64 image, `heya-server:local`, without a browser client. |
| `make hooks` | Enable the [Git hooks](#git-hooks). |

`heya --help` lists every command of the program. `--log-json` writes the log as JSON, and `RUST_LOG` filters it.

## Source layout

One process can serve HTTP requests, run workers and schedule jobs. These roles share PostgreSQL and the data directory.

Put code that changes often near the top, where few crates depend on it. Keep shared code small and lower down. Cargo rebuilds a changed crate and its users.

The table lists the directories under `crates/` and their direct dependencies in this workspace. The last row is the server binary.

| Crate | Owns | Can use |
| --- | --- | --- |
| `base` | Database pools, migrations, settings, logging and outbound clients | None |
| `media` | Accounts, permissions, sessions, file access, probes and hardware | base |
| `analysis` | Faces, music analysis and video search models | base, media |
| `imports` | Listening history and imports from other services | base, media |
| `engine` | Shared handlers, storage, queues, schedules and the server lifecycle | base, media, analysis, imports |
| `library` | Scans, file watchers, books, skip markers and deferred work | engine, media |
| `matching` | Metadata matching and updates from the metadata service | engine, media |
| `browse` | Library pages, search, collections and assistant tools | engine, base |
| `admin` | Server administration and metadata review | engine |
| `play` | Playback, players, rooms and casting | engine |
| `personal` | Profiles, listening, mixes and connected accounts | engine, browse |
| `assistant` | Assistant routes and the Model Context Protocol (MCP) | engine, browse |
| `compat` | Jellyfin and Subsonic routes | engine |
| `heya` | Command dispatch in `src/main.rs` and route and worker registration in `src/areas.rs` | All workspace libraries |

The engine starts at `src/engine.rs`. Its modules live under `src/`. If two areas need the same rule, put it in the lowest crate that owns its data.

`migrations/` holds the [database schema](database.md). Service tests in `tests/service/` start the binary against a disposable database.

The API contract comes from the Rust types. `heya openapi` prints it without a database. A running server answers `/openapi.json`.

Jobs run in [River](https://riverqueue.com), a queue inside PostgreSQL. River owns its tables.

## Migrations

A migration is one SQL file in `migrations/`. `heya migrate` applies the new files and the tables of River.
The other commands never migrate. They refuse a database that lacks a migration.

- Give a new file the next free number, such as `0201_short_name.sql`.
- Never change a file that was released. The database keeps a checksum of each.
- Leave the version before the migration working. During an [update](operations.md#update-without-a-gap), both versions use one database.
- Add tables and columns first. Remove or rename what the old version uses one version later.

`scripts/check-migrations` compares the files with the last release. It needs the GitHub command line, `gh`.

## Tests

| Tests | Command |
| --- | --- |
| Unit tests for shared handlers | `cargo test --locked -p heya-engine --lib` |
| Unit tests for one area | `cargo test --locked -p heya-compat --lib` |
| One service test | `cargo test --locked -p heya --test service -- --ignored --exact rooms::NAME` |
| Service tests of one area | `cargo test --locked -p heya --test service -- --ignored rooms::` |
| Clippy | `cargo clippy --locked --workspace --all-targets -- -D warnings` |

Service tests start the compiled server. They share one disposable PostgreSQL container per test program. Docker must run.
`HEYA_TEST_POSTGRES` selects another PostgreSQL image. The default is `postgres:19-alpine`.

For a local run with [cargo-nextest](https://nexte.st/), share one container across the test processes.

```sh
scripts/test-postgres cargo nextest run --locked --test service --run-ignored all --test-threads 6 -E 'test(/^music_people::/)'
```

The first process migrates the template. Each test copies it to a separate database. Tests with special storage requirements still start their own container.
Set `HEYA_TEST_TIMINGS=1` to print the time each test server takes to stop.

Use invented names for people, films, albums and hosts in tests and examples.

`scripts/test-part` names the few tests that need files or hardware that a normal checkout lacks. GitHub Actions leaves them out.

GitHub Actions runs the checks and all other tests after each push to `main`. A pull request starts no workflow, so run the tests of your change before you open one.

## Git hooks

The hooks keep secrets and private files out of the repository.

1. Install [Gitleaks 8](https://github.com/gitleaks/gitleaks), and `timeout` from GNU coreutils if your system lacks it.
2. Run `make hooks`.
3. If the script names an existing hook, call `.githooks/pre-commit` and `.githooks/pre-push` from it.

| Hook | What it checks |
| --- | --- |
| `pre-commit` | Staged files: whitespace, private files, links that leave the repository, secrets and Rust format. It stops after 13 seconds. |
| `pre-push` | Outgoing commits: secrets, private files and links. |

`.gitleaks.toml` adds patterns for Heya tokens, session tokens, database addresses and password hashes. The hooks never print a secret that they find.

`git hook run pre-commit` checks the staged files again. `git config --local --unset core.hooksPath` turns the hooks off.

## Documentation site

`site/build.py` turns the pages of `docs/` into a website with a search. It needs Python 3.10 or later and nothing else. The site loads nothing from other servers and counts no visitors.

| Command | Effect |
| --- | --- |
| `python3 site/build.py` | Write the site to `target/site`. |
| `python3 site/build.py --serve` | Write it, show it at `http://127.0.0.1:8070` and build again after each change. |

- The tables of [docs/README.md](README.md) are the menu. A page that they do not list stops the build.
- The build also stops at a link or an anchor that leads nowhere, and at HTML inside a page. Its message names the page.
- With a checkout of Heya Client in `../frontend` or `../HeyaClient`, its user guide is part of the site. `--client` names another folder.
- All links are relative, so the folder works at any address, also below a path.

## Test data

`testdata/` holds small invented files and pictures. Large files stay out of Git.

- `testdata/media/generate.sh` makes the audio, video and books that tests play. It needs FFmpeg.
- `testdata/library/` holds a sample library with file names, NFO files and subtitles. Its media files are links into `testdata/media/`.
- Artwork and MP3 files of the sample library are not in the repository. Tests that need them are among those in `scripts/test-part`.

## Shared crates

[HeyaShared](https://github.com/HeyaMedia/HeyaShared) holds the code that the server shares with other parts of Heya. Change it there first, then run `scripts/pin-shared COMMIT` from the server with the full commit hash. Cargo requires a revision for each package. This command updates all shared crates together. Refresh the lockfile and its checksum before committing.

| Crate | Purpose |
| --- | --- |
| `heya-airplay` | Sends sound to AirPlay speakers |
| `heya-audio` | Finds the beats of a song and mixes songs |
| `heya-files` | Reads and moves files in local folders and SMB shares |
| `heya-keys` | Seals saved passwords and tokens |
| `heya-media` | Reads media files, tags, NFO files and the files beside them |
| `heya-names` | Reads file names, titles and credits through `heya_names::library` |
| `heya-watch` | Tells which files changed below some folders |

## Vendored code

| Folder | Contents |
| --- | --- |
| `vendor/metadata/` | The client and API types of [Heya Metadata](https://github.com/HeyaMedia/HeyaMetadata) |

The folder has a `SHA256SUMS` file. The checks of the repository and the image build compare every file with it.

To update the metadata client, export it with `scripts/freeze-inputs.py --output DIRECTORY`. This step needs a checkout of Heya Metadata beside this one.
Then replace the folder as a whole, and set the version of `heya-metadata-client` in `Cargo.toml`.

## Release

A tag such as `0.1.0` builds the [container images](install.md) and a GitHub release. The tag must equal the version in `Cargo.toml`, lie on `main` and have a section in [the changelog](../CHANGELOG.md).

1. Set the client revision in `web-client.ref`.
2. Build the server.
3. Run `scripts/check-client-types` to compare the client with the API. It needs a checkout of Heya Client.
4. Move the Unreleased entries in `CHANGELOG.md` under the new version.
5. Set the version in `Cargo.toml` and update `Cargo.lock`.
6. Commit and push to `main`.
7. Push the tag.

After a change to the images or to the workflow, run **Server images** by hand before step 7. It builds and checks without publishing.

The images build while the tests of the same commit run. No image is published before **Server tests** and **Server checks** pass for that commit.
If one of them fails, the job **Checks of the same commit** names the test. To try again, repeat the failed test jobs and then this job.

# Contribute to Heya Server

These rules are for everyone who changes this repository, people and coding agents alike.
If several people share one checkout and your change would break their build, work in a worktree: `scripts/worktree new NAME`.
The [guide for contributors](CONTRIBUTING.md) is the place to begin. [Develop](docs/develop.md) says how to build, run and test a checkout, and where the code is.

## Code

- Put new handlers and jobs in their [area crate](docs/develop.md#source-layout). Follow the dependencies in the table.
- Keep shared rules in the smallest crate that owns their data. Reuse its functions.
- Leave zero compiler and Clippy warnings.
- Format with `make fmt`.
- Read every media file through `crates/media/src/library/volume.rs`. It handles local folders and network shares alike.
- Make every client for another machine in `crates/base/src/outbound.rs`, so that `HEYA_OFFLINE` holds.
- Ask `crates/media/src/rights.rs` what an account may do.
- Never change or delete a media file, unless a person asked for that action in Heya.
- Leave the credentials of metadata providers in Heya Metadata.

## API

- Define routes and types in Rust. The OpenAPI document comes from them.
- Return a stable error code, such as `scan_active`. Clients translate codes, not sentences.
- Keep existing fields. Clients are updated separately from the server.
- Add a new route to the page in `docs/` that covers its area.

## Database

- Add a numbered file to `migrations/` for each schema change.
- Never change a migration that was released.
- Leave the version before a migration working. See [Migrations](docs/develop.md#migrations).

## Tests

- Run `scripts/test-changed` for changes since `origin/main`. It checks migrations, song keys and client API types.
- Use `scripts/test-changed --list` to see the selection. With no recent coverage, it uses the changed modules.
- Above 30 service matches, local checks run the changed modules, relevant units and guards. Use `--all` to include the remaining matches.
- GitHub records coverage daily. Use `scripts/test-changed --fetch` to share it across local copies. Maps expire after 36 hours.

- Test the behavior that you change. Run only the tests of that area while you work.
- Use invented names for people, titles, albums and hosts, in tests, examples and commit messages.
- Never point a test at a database or a library that somebody uses.

## Documentation

- Follow the [documentation style](docs/STYLE.md) for guides, help texts and this file.
- Check commands against `src/cli.rs` and fields against the OpenAPI document.
- Update the [index](docs/README.md) when you add or remove a page.
- Add what a person notices to the Unreleased section of `CHANGELOG.md`.

## Commits

- Keep each commit to one change. Say what is different for the reader.
- Leave the uncommitted work of other people alone.
- Never commit tokens, passwords, private addresses or private file names.

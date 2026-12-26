# Repository setup and Git safeguards

Configure local Git hooks and review fixture and standalone-clone boundaries for Heya Server (`HeyaMedia/HeyaServer`).

## Prerequisites

- Git 2.30 or later
- [Gitleaks v8](https://github.com/gitleaks/gitleaks) on `PATH` (for example, `brew install gitleaks`)
- Rust 2024 with `rustfmt`
- `timeout` or `gtimeout` from GNU coreutils if your system lacks `timeout`

## Procedure

1. Open the Heya Server repository root.
2. Run `make hooks`.
3. If the script reports an existing `core.hooksPath` or custom hook in `.git/hooks`, chain `.githooks/pre-commit` and `.githooks/pre-push` instead of overwriting it.

## Verification

1. Run `git config --get core.hooksPath` to see the active setting. Run `git rev-parse --git-path hooks/pre-commit` and `git rev-parse --git-path hooks/pre-push` to confirm that Git resolves both executable files in `.githooks`.
2. Run `gitleaks version` and confirm version 8 is installed.
3. Run the first full repository Gitleaks scan at the publication gate before the first push.

## Recovery

1. To revert the local hook path, run `git config --local --unset core.hooksPath`.
2. To regenerate ignored synthetic media fixtures, run `testdata/media/generate.sh`.

## Hook contract

The repository configures [`.gitleaks.toml`](../.gitleaks.toml) with Gitleaks default rules plus Heya Server patterns for installation tokens, `HEYA_*` secrets, signed file tickets, 64-hex session bearer tokens, database credentials, SMB credentials, and Argon2 password hashes.

| Hook | Scope | Behavior |
| --- | --- | --- |
| `.githooks/pre-commit` | Staged additions and edits | Checks whitespace, rejects private files and out-of-repository symlinks, and scans staged content with redacted Gitleaks output. Handles initial commits and partial staging. |
| `.githooks/pre-push` | Outgoing commits and tip snapshot | Scans outgoing commit ranges, including initial commits and branches without upstream history, with redacted Gitleaks output and tree checks. |

The commit hook checks staged Rust files with `rustfmt`. It leaves the index and working files unchanged.
The hook stops the commit after 13 seconds. It allows one more second for tools to exit.

Run `make fmt` to format the workspace. Review the diff and stage the changes you want.
Run `git hook run pre-commit` with Git 2.36 or later to check the staged files again.

## Fixture boundaries

`.gitignore` protects reproducible build inputs while excluding generated, large, or external assets.

| Path | Policy | Reason |
| --- | --- | --- |
| `testdata/media/{audio,video,books}/` | Ignored (93 MiB) | Regenerated locally by `testdata/media/generate.sh`. |
| `testdata/media/README.md`, `testdata/media/generate.sh` | Tracked | Safe fixture description and reproducible generator. |
| `testdata/art/*.png`, `testdata/metadata/v1.json` | Tracked | Small synthetic test artwork and metadata fixture data. |
| `testdata/library/musicidv3/**/*.mp3` | Ignored (11 MiB) | Large encoded MP3 blobs. |
| `testdata/library/**/*.{jpg,jpeg,png,webp}` | Ignored (15 MiB) | External movie, TV, and anime artwork. |
| `testdata/library/` text, stubs, and relative links | Tracked | Safe NFO, SRT, LRC, stub files, and 379 intra-repository links into `testdata/media/`. |
| `REFACTOR-CLEANUP.md` | Excluded in `.git/info/exclude` | Local symlink pointing outside the repository (`../REFACTOR-CLEANUP.md`). |

## Standalone checkout

Use `cargo build --locked` in the standalone server repository. The combined checkout keeps its parent Cargo workspace, target directory and lockfile.
Both layouts use the same local metadata client. Update each lockfile in its own build context when dependencies change.
The combined workspace can include optional dependencies that the standalone server omits. Keep the standalone lockfile with the server snapshot.
Follow [operations](operations.md) for the standalone database and launch commands. Keep `docs/STYLE.md` local and the optional cleanup link untracked.

The snapshot contains only API and client sources from HeyaMetadata 0.1.9, the client guide and independent crate manifests.
The working copy included unpublished book and subtitle changes on top of `9be5dbd8072e41d0f01dc35d0a93892baa2d3728`.
The upstream commit alone cannot reproduce those changes. `vendor/metadata/SHA256SUMS` records the exact inputs, including `Cargo.lock`.
Keep the metadata service, credentials, database and release workflow separate.

`vendor/smb2` is a patched copy of the SMB library. Its [notes](../vendor/smb2/HEYA.md) say what was changed and why. `vendor/smb2/SHA256SUMS` records it.

### Refresh the snapshot

1. Confirm that the standalone server lockfile resolves the reviewed metadata client and API versions.
2. Set `CANDIDATE` to a new directory under a private parent directory.
3. From the combined server directory, run `python3 scripts/freeze-inputs.py --output "$CANDIDATE"` with Python 3.11 or later.
4. Review the candidate manifests, source changes, licenses, checksum list and lockfile together.
5. Update the exact client version in `Cargo.toml` if needed. Replace the reviewed snapshot as a unit.
6. Confirm the lock and source list agree with `sha256sum --check vendor/metadata/SHA256SUMS`.

The exporter refuses to overwrite different inputs. Normal builds require no sibling checkout or export step.
Python acceptance scripts that import `metadata/tests/acceptance` and cross-repository native suites remain combined-workspace tools.
Exact fixture counts require the separate private fixture set. Do not copy external artwork or audio into a release.

## Releases

A push to `main` runs the checks and all tests. Pull requests run nothing.
A numeric tag, such as `0.1.0`, builds and publishes the [container images](install.md) and a GitHub release.
The tag must equal the version in `Cargo.toml`, lie on `main` and have a section in [CHANGELOG.md](../CHANGELOG.md).

1. Set the client revision in `web-client.ref`. After a build, `scripts/check-client-types` says in seconds whether that client knows the API of this server.
2. Move the Unreleased entries in `CHANGELOG.md` under the new version.
3. Set the version in `Cargo.toml` and update both lockfiles.
4. Commit and push to `main`.
5. After a change to the images or the workflow, run **Server images** by hand. It builds and checks without publishing.
6. Push the tag. There is no need to wait for the tests.

The images are built while the tests of the same commit run. No image gets a name before **Server tests** and **Server checks** passed for that commit.
If one of them failed, nothing is published, and the job **Checks of the same commit** names the test. To try again, repeat the failed test jobs and then this job.
Each kind of image starts once against a throwaway database and gets its name as soon as it is ready, so `-openvino` can appear before the others.
The GitHub release appears after all of them.

`make image` builds a local Linux AMD64 image without the browser client.
Mount data outside the image. Keep models and private libraries outside the build context.
The images still require a [readiness review](readiness.md).

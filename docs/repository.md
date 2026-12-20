# Repository setup and Git safeguards

Configure local Git hooks and review fixture and standalone-clone boundaries for Heya Server (`HeyaMedia/HeyaServer`).

## Prerequisites

- Git 2.30 or later
- [Gitleaks v8](https://github.com/gitleaks/gitleaks) on `PATH` (for example, `brew install gitleaks`)
- Optional for future formatting checks: `rustfmt` from `rustup`

## Procedure

1. Open the Heya Server repository root.
2. Run `./scripts/setup-hooks`.
3. If the script reports an existing `core.hooksPath` or custom hook in `.git/hooks`, chain `.githooks/pre-commit` and `.githooks/pre-push` instead of overwriting it.

## Verification

1. Run `git config --local --get core.hooksPath` and confirm it prints `.githooks`.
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

Formatting checks are configured in `scripts/check-tree` for staged `.rs` files using `rustfmt --edition 2024 --check`.
They stay disabled by default (`HEYA_HOOK_FORMAT=0`) until production readiness.
Set `HEYA_HOOK_FORMAT=1` to opt in locally.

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
| `REFACTOR-CLEANUP.md` | Excluded in `.git/info/exclude` | Local symlink pointing outside the repository (`../../REFACTOR-CLEANUP.md`). |

## Standalone checkout

Use `cargo build --locked` in the standalone server repository. The combined checkout keeps its parent Cargo workspace, target directory and lockfile.
The server manifest declares its own dependencies. Both layouts use the same local metadata client. Keep both locks aligned when changing dependencies.
Follow [operations](operations.md) for the standalone database and launch commands. Keep `docs/STYLE.md` local and the optional cleanup link untracked.

The snapshot contains only API and client sources from HeyaMetadata 0.1.9, the client guide and independent crate manifests.
The working copy included unpublished book and subtitle changes on top of `9be5dbd8072e41d0f01dc35d0a93892baa2d3728`.
The upstream commit alone cannot reproduce those changes. `vendor/metadata/SHA256SUMS` records the exact inputs, including `Cargo.lock`.
Keep the metadata service, credentials, database and release workflow separate.

### Refresh the snapshot

1. Coordinate a reviewed metadata revision and compatible workspace lock with the integration owner.
2. Set `CANDIDATE` to a new directory under a private parent directory.
3. From the combined server directory, run `python3 scripts/freeze-inputs.py --output "$CANDIDATE"` with Python 3.11 or later.
4. Review the candidate manifests, source changes, licenses, checksum list and lockfile together.
5. Update the exact client version in `Cargo.toml` if needed. Replace the reviewed snapshot as a unit.
6. Confirm the lock and source list agree with `sha256sum --check vendor/metadata/SHA256SUMS`.

The exporter refuses to overwrite different inputs. Normal builds require no sibling checkout or export step.
Python acceptance scripts that import `metadata/tests/acceptance` and cross-repository native suites remain combined-workspace tools.
Exact fixture counts require the separate private fixture set. Do not copy external artwork or audio into a release.

## Release candidates

The main workflow checks the exported tree, source checksums and locked dependency resolution. It caches the Cargo registry index and downloads only.
The numeric tag workflow requires a matching manifest version and a commit on `main`. It retains an AMD64 OCI archive and checksum for seven days.
Neither workflow needs publication credentials. Complete the private full-history and tree scans before the first push. Review all exceptions and signing requirements separately.

`make image` uses an allowlisted context, pinned Rust and Debian image digests, a dated package snapshot and `cargo build --locked`.
The runtime includes media tools. Mount data outside the image. Keep models, optional device SDKs, pending SQL and private libraries outside the build context.
The image and tag workflow still require an isolated build and [readiness review](readiness.md).

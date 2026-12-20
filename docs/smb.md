# Register a read-only SMB library

Register media on a Server Message Block (SMB) share with the same scanner and file delivery used for local libraries.
Mount the share before registration and keep it available to the server and worker.

## Prerequisites

- Use macOS with `mount_smbfs` or Linux with `cifs-utils`.
- Use an SMB account with read access to the share.
- Run Heya on the host that mounts the share.
- Apply the database migrations with `heya migrate`.

## Procedure

1. Create a dedicated, empty mount directory outside your local libraries.
2. Set `HEYA_SMB_SHARE` to the URL of the whole share.
3. Set `HEYA_SMB_MOUNT` to the absolute, canonical mount directory.

```sh
export HEYA_SMB_SHARE='smb://192.168.10.10/storage'
export HEYA_SMB_MOUNT="$HOME/.local/share/heya/mounts/storage"
mkdir -p "$HEYA_SMB_MOUNT"
```

Use the same variable values for the command line, HTTP server, and worker.
Use the same host spelling in the share URL and the mount command.
Quote paths with spaces. In an SMB URL, use spaces or `%20`.
Use a DNS name or IPv4 address as the host.
Supply credentials only through the operating system.

In the combined development checkout, `make backend` and `make cli` can read `~/.config/heya/smb-local.json`.
Use an absolute mount path and omit credentials.

```json
{"share":"smb://media.local/storage","mount":"/Users/reader/.local/share/heya/mounts/storage"}
```

If you set either SMB environment variable, Heya ignores this file. The operating system must still mount the share.

### Mount on macOS

Run the mount command as the account that starts Heya.
Supply the password at the operating system prompt if requested.

```sh
/sbin/mount_smbfs -o ro,nosuid,nodev '//reader@192.168.10.10/storage' "$HEYA_SMB_MOUNT"
```

### Mount on Linux

Create a root-owned credential file with mode `0600` in a private directory.
Set its `username` and `password` fields with a secure editor.
Run the mount command from the Heya service account when it has `sudo` access.
If an administrator mounts the share, substitute the Heya account's user and group IDs.

```sh
sudo mount -t cifs '//192.168.10.10/storage' "$HEYA_SMB_MOUNT" \
  -o "ro,credentials=/etc/heya/smb.credentials,vers=3.1.1,nosuid,nodev,noexec,nodfs,uid=$(id -u),gid=$(id -g),file_mode=0440,dir_mode=0550"
```

See [mount_smbfs](https://keith.github.io/xcode-man-pages/mount_smbfs.8.html) and [mount.cifs](https://man7.org/linux/man-pages/man8/mount.cifs.8.html) for operating system options.

### Register and scan

1. Check the URL with `heya library smb-check`.
2. Register the URL with `heya library add`.
3. Queue the initial inventory and processing with `--queue`.

```sh
heya library smb-check 'smb://192.168.10.10/storage/TV/Foreign Series'
heya library add Foreign tv 'smb://192.168.10.10/storage/TV/Foreign Series'
heya library scan Foreign --queue
```

The scanner accepts directories within the configured share.
For remote registration, add the approved mounted subdirectory to `HEYA_LIBRARY_ROOTS`.
The administration API accepts the mounted path or the corresponding SMB URL in `root_path`.
It verifies the read-only mount and checks the resolved directory against the approved roots.
An offline mount cannot fall back to the empty local directory.
Where the share supplies a creation time and file number, Heya checks both along with the mount, size and modification time.
A permissions update alone can change the file status timestamp. Heya uses that timestamp only when creation time or file number is unavailable.
After upgrading an older inventory, run a scan with `--probe-limit 0` to refresh its file identities.
On macOS, Heya can read regular file attributes in batches. It checks the device and file number against the directory listing and falls back to individual checks for missing attributes.
It skips SMB symbolic links and checks the mount before publishing.
It skips names that still appear in a fresh directory listing but return a file-not-found error.
It skips all spellings when sibling names differ only by letter case.
The `skipped_names` count includes all such names. The `ambiguous_names` count includes only names with a case collision.
An affected subtree keeps its last successful inventory.
During traversal, the progress count shows confirmed top-level entries.
During verification, the count shows files checked against the staged inventory.
An unreachable root stops the scan. A missing file requires a verified listing of its parent.
Use `--probe-limit N` to select up to `N` pending media paths.
An ordinary scan schedules all pending media for inspection.
Run the command without `--queue` to wait for this library's processing and catalog.
`--reprobe` and `--verify` use the full scan and cannot be combined with `--probe-limit`.
The `pending_probes` count shows how many visible media files still need inspection.
Direct file delivery can serve pending audio and video. Books require inspection before delivery.

Use [scheduled scans](library.md#automation) to process later changes.
SMB libraries use scheduled or manual scans.

### Resume an inventory

Manual, queued and scheduled SMB scans save checkpoints.
The default window contains 64 top-level entries. Use `--batch-size` for a different local window.
Each group reads up to four branches. The scanner updates progress after each group.
Heya verifies and saves each top-level file or directory as a named checkpoint.
A directory checkpoint includes its subtree.
The scanner publishes the complete inventory in one transaction.
The worker reads media and sidecar contents after that transaction.

```sh
heya library scan Foreign --batch-size 128 --probe-limit 0
```

This command saves checkpoints and builds the catalog from file names and sidecars.
It defers media probes until a batch or playback requests them. Omit `--probe-limit 0` for full inspection.
Run the same command after an interruption.
Heya stages unobserved names first so another interruption can extend the checkpoint.
It observes each saved subtree again and reuses a matching checkpoint.
A legacy checkpoint without a root identity must match the root manifest.
For an existing inventory, the scanner compares the staged records with another complete walk before it marks files missing.
It checks the root generation again before commit. A failed check rolls back the inventory changes.
After migration `0006`, the worker checks the saved root identity before processing and publication.
A changed mount leaves file work pending for a fresh scan.

Heya checks the mounted root identity and top-level listing.
It also checks the directory generations within each observed subtree.
An added or renamed subtree enters the next pass.
A removed name leaves the final inventory when a complete, verified root listing confirms its absence.
Changes within a subtree requeue that subtree.
The scanner saves other verified subtrees and attempts at most four reconciliation passes.
It checks the mount, root listing, and subtree directory generations again before publication.
If the tree keeps changing, rerun the command to continue from those checkpoints.

The scanner retains a saved subtree when a previously observed path is temporarily inaccessible or has a case collision.
Resolve the inaccessible name before publication can continue.
For temporary SMB outages, the scanner retries a read with backoff and waits up to one hour per interrupted branch.
Cancel the command to keep the checkpoints already saved.

Confirm the mounted root before restarting after a root replacement or a changed mount identity.
If the share does not provide both creation times and stable file numbers, a changed root generation requires the same confirmation.
Rename invalid UTF-8 paths before retrying.
Use the restart option to discard the saved checkpoints for that library.

```sh
heya library scan Foreign --batch-size 128 --restart-bootstrap
```

The batched command completes the requested inspection and local catalog after inventory publication.
To watch progress, inspect the scan attempt and the library's processing counts separately.
The [resume test](../tests/smb_resume.py) uses a synthetic tree and disposable PostgreSQL.

### Inspect pending media

Use `heya library probe` to inspect pending primary audio and video files from the saved inventory.
Each request processes up to 250 pending files by default.
Set `--limit` to a value from 1 to 1000 to change the batch size.
Use `--queue` to run a batch on a River worker that can access the mount.
Administrators can also send `POST /v1/admin/libraries/{id}/probes` with an optional `limit`.

```sh
heya library probe Music --limit 250
heya library probe Music --limit 250 --queue
```

Each saved result remains available after interruption.
Run another batch while the report shows `more_pending`.
The batch stops if the mount goes offline.
A changed file stays pending for the next library scan and appears in the `rescan_required` count.

The batch saves stream metadata and tags in the file probe.
This makes cataloged music with audio streams eligible for Sonic analysis.
Run `heya sonic queue Music` to request Sonic analysis.
The processing batch applies the tags to the local catalog.

## Verification

Check the file count and `pending_probes` in the scan report.
Check the saved URL with `heya library list`.
Play a file with an account that has access to the library.

On macOS, compare batched and individual file attributes in a mounted sample directory.
Choose a directory with at least one regular file. Run the test from `v3/`.
It lists the directory, compares both sets of observations and prints the timings.
The test leaves the database and share untouched.

```sh
HEYA_TEST_SMB_DIRECTORY="$HEYA_SMB_MOUNT/Music/Artist/Album" \
  cargo test --locked -p heya compare_mounted_sample -- --ignored --nocapture
```

## Recovery

If Heya reports that the root is offline, restore the read-only mount at its registered path.
Start the server and worker with the same mapping used for registration.
Check the mount with `heya library smb-check`.
Compare the registered share, directory and mount with the last known configuration.
If the root changed, stop and confirm its identity before discarding checkpoints.
Use `--restart-bootstrap` only after that confirmation. It discards staging data and keeps the published inventory.
Run a new scan to refresh file stamps after a remount.
An offline mount leaves the last successful inventory in place and blocks delivery from the underlying directory.

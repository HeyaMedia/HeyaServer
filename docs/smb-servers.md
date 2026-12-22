# SMB servers

This reference describes saved Server Message Block (SMB) shares and how Heya connects to them.
Heya reads these shares through an in-process client. It does not use operating system mounts.

## Model

Each `smb_server` row stores one share and the credentials for it.

| Field | Meaning |
| --- | --- |
| `name` | A unique label. |
| `host`, `port`, `share` | The share. One row for each host, port and share. Share names compare without case. |
| `username` | `NULL` for a guest login. `DOMAIN\user` selects a domain account. |
| `password_ciphertext`, `password_nonce` | The encrypted password, or `NULL` when there is no password. |

Write the share as `smb://HOST[:PORT]/SHARE`.
The default port is 445.
A URL never contains credentials.
Heya rejects a URL with a user name, query, fragment or `..` segment.

Heya keeps file names exactly as the server lists them.
It does not change their Unicode normalization.

## Libraries

An SMB library names a directory in a saved share, such as `smb://nas/storage/TV`.
Heya finds the server by host, port and share name, and stores the canonical URL.
The library refers to the server through `smb_server_id`.
See [Add an SMB library](library.md#add-an-smb-library).

## Credentials

Heya encrypts each password with AES-256-GCM.
The ciphertext is bound to its server ID, so it cannot move to another row.

The key is `keys/smb.key` under the data directory (`HEYA_DATA_DIR`).
Heya creates it when an administrator first saves a password.
The `keys` directory gets mode 0700 and the key file gets mode 0600.
Heya refuses a key file that other users can read.

Back up the key with the data directory.
The same key seals [ListenBrainz tokens](profile.md#listenbrainz). The server and the worker need the same data directory.
Without the key, Heya cannot decrypt any stored password.
To recover from a lost key, save each password again in the administration API or with `heya smb change`.

Passwords are write-only.
No API response, log message or `Debug` output contains a password.
Heya wipes its copy from memory when it no longer needs it.

## Connections

Heya opens two connections for each share.
Scans use one, and playback uses the other, so a scan cannot slow down streaming.

- Heya connects on first use.
- A connection closes after five minutes without operations or open files.
- A server that does not answer fails a request after 15 seconds.
- After a lost session, one task reconnects and attaches the share again. Other waiting tasks use the result.
- Read operations retry once after a reconnect.
- An open file opens again after a reconnect. If the file changed, the read fails and the caller must open it again.
- Changing or deleting a server closes its pooled connections. Open files keep theirs until they close.

## Administration API

All operations require an administrator session.

| Operation | Path | Result |
| --- | --- | --- |
| `adminSmbServers` | `GET /v1/admin/smb-servers` | Saved shares. `password_set` shows if a password is stored. |
| `adminCreateSmbServer` | `POST /v1/admin/smb-servers` | `201` with the new ID. |
| `adminChangeSmbServer` | `PUT /v1/admin/smb-servers/{id}` | `204`. Omit `password` to keep the stored one. A guest login removes it. |
| `adminDeleteSmbServer` | `DELETE /v1/admin/smb-servers/{id}` | `204`. `409` with `in_use` while a library uses the share. |
| `adminTestSmbServer` | `POST /v1/admin/smb-servers/{id}/test` | The dialect, signing, encryption and the number of names in the share root. |

The test opens a new connection, lists only the share root and disconnects.
It stops after 10 seconds.

A changed URL moves the libraries of the share to the new address.
Their directories in the share stay the same.
Scan them again after you change the host or share. Their root identity changes.
Remove each library of a share before you delete the share.

## Command line

The `heya smb` commands use the same validation and audit records as the administration API.
They select a share by name and print JSON.
A password comes from standard input, never from an argument. A terminal does not echo it.

| Command | Result |
| --- | --- |
| `heya smb list` | Saved shares with `password_set`. No passwords. |
| `heya smb add NAS smb://nas/storage` | Saves a share with a guest login and prints its ID. |
| `heya smb add NAS smb://nas/storage --username reader --password-stdin` | Saves a share with an account and reads its password. |
| `heya smb change NAS --url smb://nas.local/storage` | Moves the share and its libraries to a new address. Other settings stay. |
| `heya smb change NAS --password-stdin` | Replaces the stored password. `--clear-password` deletes it. |
| `heya smb change NAS --guest` | Uses a guest login and deletes the stored password. |
| `heya smb remove NAS` | Deletes the share and its credentials. It names the libraries that still use the share. |
| `heya smb test NAS` | Prints the same result as `adminTestSmbServer`, or the problem code and the SMB error. |

To read a password from a file, run `heya smb change NAS --password-stdin < password.txt`.

## Failure modes

| Problem code | Status | Cause |
| --- | --- | --- |
| `already_exists` | 409 | The name or the share is already saved. |
| `in_use` | 409 | A library uses the share. Remove the library first. |
| `smb_unreachable` | 502 | The server is offline, did not answer in time, or is busy. |
| `smb_denied` | 502 | The server refused the credentials or the share. |
| `smb_not_found` | 502 | The share or the library directory does not exist. |
| `smb_failed` | 502 | Another SMB error. The server log has the details. |
| `service_unavailable` | 503 | The key is missing, damaged or readable by other users. The server log names the cause. |

Guest sessions are not signed or encrypted.
Use them only on a trusted network.

## Source

- `src/smb/`: client, URL parsing and credentials.
- `src/smb/saved.rs`: validation and changes that the API and the CLI share.
- `src/smb/cli.rs`: the `heya smb` commands.
- `src/http/admin/smb.rs`: administration API.
- `src/library/volume/share.rs`: library storage in a share.
- [Migration 0004](../migrations/0004_smb_servers.sql) defines the shared server table.
- [Migration 0005](../migrations/0005_library_storage.sql) links libraries to servers.

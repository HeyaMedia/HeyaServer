# Network shares

Heya can read a library from a network share by itself, without a mount in the operating system. The share must use the Server Message Block protocol (SMB), as Windows, Samba and most storage devices do.

A share that you mount yourself, for example with NFS, is a local folder for Heya. Add it like any other folder.

## Prerequisites

- An account on the file server that can read the folder, or a guest login
- An administrator account on Heya

Guest connections are neither signed nor encrypted. Use them only on a network that you trust.

## Procedure

### Add a share in the client

1. Open **Settings** → **Libraries** → **Settings**.
2. Add a library, or open one and add a folder.
3. Choose the network share.
4. Enter the host, the share, the folder and the account.
5. Turn on scheduled scans. A share does not report its changes.

Heya opens the folder before it saves it.

### Add a share on the command line

Write the address as `smb://HOST[:PORT]/SHARE[/FOLDER]`. The default port is 445. An address never contains a password.

```sh
heya library add "Series" tv smb://files.example/media/Series --smb-credentials-stdin
heya library configure "Series" --scheduled true
```

The first command asks for the user name and the password. A script passes them on two lines of standard input.
Write a domain account as `DOMAIN\user`. Use `--guest` in place of `--smb-credentials-stdin` for a guest login.

### Change a password

1. Run `heya library paths "Series"` to find the ID of the folder.
2. Run `heya library replace-path "Series" ID smb://files.example/media/Series --smb-credentials-stdin`.

You can change the login of a folder at any time. Only a folder without indexed files can move to another address.

### Give a share a local path

Sometimes the computer that runs Heya also has the files of the share on its own disk or in a mount. Enter that folder as the local path of the share. Heya then reads the files there, which is faster.

The local path also makes these functions possible:

- Watch the folder for changes.
- Save pictures and NFO files beside the media.
- Move files to the [trash](library.md#trash).

Heya reads the local path only while it proves to be the same folder. It compares saved files by place, file number, size and time.
It repeats this check at the start and the end of a scan, and every five minutes. When the check fails, Heya reads the share and the settings of the folder say why.

Empty the field to read the share again.

## Verification

1. Scan the library.
2. Open one of its titles and play it.

## Recovery

| Code | Cause |
| --- | --- |
| `smb_unreachable` | The server is offline, busy or did not answer in 15 seconds. |
| `smb_denied` | The server refused the login or the share. |
| `smb_not_found` | The share or the folder does not exist. |
| `smb_failed` | Another SMB error. The log of the server has the details. |
| `service_unavailable` | The server did not answer, or the key for the saved password is missing, damaged or readable by others. The log names the cause. |

During an outage a scan waits, tries again and continues. It does not mark files as missing.

## How it works

- **Connections:** Scans and playback use separate connections, so a scan does not slow down a film. An unused connection closes after five minutes.
- **Reconnects:** Heya connects again by itself. If a file changed in the meantime, the read fails and the player must open the file again.
- **Passwords:** Heya encrypts them with `keys/smb.key` in its [data directory](operations.md#data-directory). No answer, log or error contains one. Back up the key. Without it, enter each password again.
- **FFmpeg:** It reads shared files through a private server on `127.0.0.1`. Each address there is random, names one file and stops working with the job.
- **Names:** A scan skips symbolic links and names that differ only in upper and lower case.
- **Comics:** RAR, 7z and TAR archives need a local path.

The API for folders is in the [administration API](admin-api.md#folders-of-a-library). The client is the crate [`heya-files`](https://github.com/HeyaMedia/HeyaShared/tree/main/crates/heya-files).

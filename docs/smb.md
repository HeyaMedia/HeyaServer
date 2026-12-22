# SMB libraries

This page explains the current support for Server Message Block (SMB) shares.
Heya reads SMB shares only through its own client, not through an operating system mount.

## Contract

- Save a share as an [SMB server](smb-servers.md), then [add an SMB library](library.md#add-an-smb-library) by URL.
- Heya does not map `smb://` URLs to mounted directories. It ignores `HEYA_SMB_SHARE` and `HEYA_SMB_MOUNT`.
- The `heya library smb-check` command no longer exists.
- A share that you mount yourself is a local folder. Register the mounted directory as a local library. Heya does not check the mount.
- [Library storage](library.md#storage) describes local and network storage, checkpoints and the loopback input.

## Failure modes

A library registered through the removed mount support stays unavailable.
The administration API reports it with `storage` set to `mount`.
Scans, processing and file delivery refuse it before they open its root.
They leave its inventory, items and progress unchanged.
Remove the library and add the share again as an SMB library.

## Source

- [Library storage](../src/library/volume.rs)
- [SMB storage](../src/library/volume/share.rs)

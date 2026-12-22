# Release readiness

Use this record to decide when a candidate can serve real libraries. All device, recovery and sustained-use results below remain open.

## Contract

Require an owner, an approved time limit, an isolated database and a defined stop condition before running a validation session.
Use licensed files or synthetic media outside Git. Keep private paths, device identifiers, tokens and raw logs out of the evidence.
Record the exact revision, hardware class, driver versions, input formats, observed result and remaining limitation.

| Area | Required equipment and files | Evidence needed before release |
| --- | --- | --- |
| Mixed graphics processors | AMD64 Linux host with integrated Intel graphics and a second NVIDIA or AMD adapter. Include a CPU-only configuration. | Device selection, decode and encode choices, contention, cancellation and fallback when an adapter disappears. |
| High dynamic range (HDR) | An HDR display, a standard display, an Apple silicon client and a second desktop. Include 10-bit HEVC HDR10, a matching SDR reference and a long keyframe interval. | Direct and converted playback, tone mapping, color, seek and sustained frame delivery on both displays. |
| Subtitles | Embedded and sidecar SRT, WebVTT, styled ASS, bitmap PGS, forced and multilingual tracks. Include a multipart title. | Track choice, synchronization after seeks, font fallback and clear failure for unsupported conversion. Online lookup requires authorized OpenSubtitles access. |
| Lossless audio | A rate-switching digital audio converter and local FLAC, ALAC and WAV files. Include 16/44.1, 24/96, mono, gapless pairs and a damaged tail. | Source and output format, channel order, gapless transitions, gain behavior, seek recovery and sample comparison with processing disabled. |
| Recovery | A protected archive, matching old binary, candidate, spare PostgreSQL cluster and disposable data volume. | Restore identity, migration checksums, accounts, grants, lists, progress, rollback and isolation from old queued work. |
| Offline network storage | Disposable read-only SMB share, stable file IDs, nested directories and a second root with different identity. | Disconnect during inventory, reconnect, permission loss and changed-root handling preserve the last published inventory. Never infer mass deletion from an outage. |
| Multiple workers | One scheduler, two workers, separate HTTP process and disposable queue. | Stop a worker during a job. Observe lease recovery, duplicate prevention, bounded retries and graceful shutdown. |
| Permission changes | Two accounts and devices, active playback tickets and cached catalog pages. | Revoke grants and sessions during use. Confirm access denial, cache refresh, preserved unrelated grants and correct reauthorization. |
| Sustained use | An approved continuous window covering scheduled cleanup, overlapping streams, scans, metadata outages and a volume with a controlled quota. | Record queue age, failure counts, memory, descriptors, disk, stream latency and database growth. Confirm cleanup, disk shutdown, restart and stable recovery. |
| Database maintenance | Representative synthetic history and PostgreSQL monitoring access. | Record autovacuum progress, blocking locks, connection headroom, log growth, backup duration and restore duration under controlled load. |

## Defaults

Rehearse `heya migrate` on a disposable database before release. The service and the development harness use the same files from `migrations/`.
Do not use the development scan, production services or personal music libraries for these checks.
The current music queue limit is 500 entries. Account for the 100-track generation budget when reviewing long sessions.

## Failure modes

- Stop on data loss, unexpected access, repeated crashes, uncontrolled retries or exhausted resources. Isolate the candidate and preserve the original database.
- If a network root fails, suspend affected scans. Restore the original share and confirm identity before resuming. Require deliberate relocation for a changed root.
- Without provider access, retain available local metadata. Keep subtitle downloads unavailable until authorized. Never replace a confirmed match to recover a lookup.
- Without an accelerator, prefer supported direct playback or available software conversion. Report insufficient throughput. Do not assume HDR conversion meets real time.
- Without a decoder, subtitle converter or analysis model, keep library browsing available and report the unavailable feature. Do not claim lossless output after conversion.
- Without a worker, HTTP readiness alone can still pass. Alert on stale role heartbeats and increasing queue age. Restore worker capacity before resuming scheduled work.

## Source

Follow [operations and recovery](operations.md) and [repository safeguards](repository.md). Record the first full secret scan, packaging results and hardware evidence separately.

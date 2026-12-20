# Library scanning and backend checklist

The scanner records files on local disks and SMB shares before it reads media or sidecar contents.
River processes the saved changes and publishes the local catalog.
Each library can opt into shared metadata lookups, filesystem notifications, and scheduled scans.

## Contract

Run these commands from the Heya project root or `v3/`.
The development commands use the local `heya` database.
Paths in `make cli` resolve from `v3/`.
Use absolute paths for other libraries.

| Command | Result |
| --- | --- |
| `make backend-test` | Runs the server and scanner tests in isolation |
| `make backend-fixtures` | Applies local migrations and scans all eight fixture directories |
| `make cli ARGS='library add Foreign movies /media/Foreign'` | Registers an existing directory under a unique name |
| `make cli ARGS='library scan movies'` | Publishes the inventory and finishes processing this library before returning |
| `make cli ARGS='library scan movies --queue'` | Returns the River inventory job ID |
| `make cli ARGS='library scan movies --verify'` | Checks a short sample from each distinct audio or video source with FFmpeg |
| `make cli ARGS='library items movies'` | Shows the local item hierarchy and stable IDs |
| `make cli ARGS='library list'` | Shows registered paths and the last successful report |
| `make cli ARGS='library files movies --review'` | Lists unresolved names, unreadable media, and sidecars that need review |
| `make cli ARGS='library files movies --missing'` | Includes missing files in the inventory |

Use the [status endpoint](http://127.0.0.1:3070/stats) to verify totals without exposing local paths.

## Defaults

Each library has one root and one kind.
Several libraries can share a kind.
Directory links never participate in traversal.
File links must resolve inside the library or its explicit `--link-root` directory.
The [fixture library](../testdata/library) uses relative links to [shared media](../testdata/media).

On Unix, the scanner tracks each file by its device, inode, and birth time when available.
It recognizes an unambiguous move with matching size and modification time.
Ambiguous hard links retain their path identities.
An atomic replacement at an occupied path receives a new file ID.
On other platforms, file identity follows the path.
The scanner checks size, modification time and, on Unix, the target device, inode and change time.
It reuses probe results for unchanged targets, including failed media probes.
Use `--reprobe` to refresh these results.
Inventory collects filenames, relative paths, types, file identities, sizes, and timestamps.
Queued scans can save verified additions and changes before the full walk ends.
SMB scans verify a subtree at a time. Local scans verify batches against the first walk.
The scanner queues each batch for processing. Unchanged files keep their saved observations and inspection results.
Moves, replacements, restorations, and missing files use the complete verified inventory.

The `library_processing` queue uses one active River job per library.
PostgreSQL stores the file work, its inventory generation, and its retry state.
A worker reads at most 64 work records per batch and runs one inspector at a time for that library.
The service can process two libraries in parallel.
The worker checks the source before and after each read.
It applies results only to the same committed file identity and generation.

A completed scan reports inventory success.
The library administration response shows current `processing_pending` and `processing_failed` counts.
The scan report records those counts at publication and includes `inventory_ms`.
The synchronous command includes `processing_ms` and the number of completed probes.
The catalog publishes processed entries while the scan and remaining file work continue.
Entries with identity hints can wait until the worker has those hints.
The client refreshes affected pages through [live events](subtitles-and-events.md#live-events).
Synchronous and explicitly limited scans keep the complete inventory before processing.

### Recover a scan

1. Open **Libraries** and select the library.
2. Compare **Scan history** with the last successful inventory.
3. If the root is unreachable, restore the registered folder or [SMB mount](smb.md#recovery).
4. If files changed during the scan, wait for the transfer to finish.
5. If the attempt stopped, scan again after you confirm the root.
6. Check the pending, retrying and failed file counts separately.
7. Open **Issues** to filter relative paths across all pages.

A stopped worker leaves generation-specific work in PostgreSQL. The dispatcher restores missing deliveries.
An unavailable root stops processing before the worker records file failures.
Correct the source of a failed inspection before scanning again. The scanner retries failed work even when its stamp has not changed.
A missing path with a different file identity receives a new file ID when it returns.

### Review matches

Migration `0006_library_review.sql` depends on `0002_metadata_recovery.sql`. Both remain pending until integration.
The original lookup list remains available without the review schema.

1. Open **Metadata** and select one library, or select **Issues** in the library details.
2. Choose a review filter.
3. Select **Review** to compare local evidence, proposed identity, sidecar fields and the last operation.
4. For an ambiguous lookup, compare candidates before selecting a match.
5. For an expired suggestion, request a fresh search with the original evidence.
6. To change a known match, supply its Heya Metadata catalog UUID.
7. To correct a display title, save a local title or reset that field.

The queue counts all pending, matched, rejected, retryable and blocked records in the library.
A dismissal applies to the current evidence. Reopen it from **Rejected**. A dismissal does not cancel a running lookup.
A possible duplicate is a comparison between separate local IDs. No review operation merges records or transfers user progress.
For new standalone movies without provider IDs, matching title and year alone cannot combine two files.
Numbered parts and existing source groups keep their associations.
The server preserves the original lookup, previous edits and prior entity with each decision.
A stale decision returns a conflict. Close the dialog and compare the refreshed evidence before trying again.

For a numbered season, choose season order or absolute order. Each episode needs a distinct positive absolute position for absolute order.
The worker uses published placements for unmatched episodes. Existing matches, file numbers and progress stay in place.
The metadata service does not provide an arbitrary alternate order or a complete missing-file inventory.

### Schedule metadata checks

Use **Settings** in the library details. The four choices default to off and save independently of general library settings.
Each choice requires metadata lookups and a run of the existing `metadata_refresh` task.
The task advances one library by up to 256 available items per run. It stores the cursor with the queued work.
Artwork becomes eligible after seven days, cast after 14 days and ratings after one day.
The metadata service returns a complete edition. All three choices share its conditional read and last check time.
They cannot force a new provider fetch for one section.
Missing episode checks reopen eligible season scopes for local unmatched episodes. They never add media files.

### Export a movie sidecar

Sidecar export defaults to off. It requires the review schema and a private Unix export directory outside all library and link roots.
Set `HEYA_SIDECAR_EXPORT_DIR` only for an operator command. Use a canonical local directory with mode `0700` owned by the operator.
Only root or the operator may own its ancestors. Group and other users must have no write permission on those ancestors.
Keep this directory outside watched folders, mount aliases and shared storage.

`heya library export-sidecar NAME ITEM_UUID` validates a matched local movie and its title and year.
Only `--write` creates an NFO file named after the item UUID.
The exporter checks the XML with the importer, synchronizes a temporary file and publishes it without replacing an existing destination.
It rejects SMB libraries, conflicting files and pending replacements. It never writes beside media or schedules an import.
If the destination exists, keep the file and inspect it before choosing another private export directory.

### Adjacent files

The inventory includes lyrics, images, NFO documents, Plex match files, subtitles, and video indexes.
Subtitle associations retain language and forced labels and include both files of a VobSub pair.
Matching BIF files and supported files inside a `.trickplay` directory appear as index assets.
The file report lists the associated paths in `companions`.
Adding, changing, or removing an associated file invalidates its dependents.
An unchanged media source can reuse its inspection when its sidecar changes.

The worker uses a bounded read for NFO and Plex match documents.
A title or provider ID needs corroboration from the filename, folder, and relevant identity fields.
An original title can corroborate a localized display title.
An episode NFO needs matching episode numbers and cannot assign a series provider identity.
An album NFO is checked against the album and artist evidence.
Conflicts and weak evidence produce `sidecar_conflict` or `sidecar_unverified` in the file report.

The `library_entry` table holds local observations for each identified primary file.
One file can have several episode numbers.
Numbered film parts and audiobook chapters retain their own paths.
Files retain their original numbering even when an external catalog uses a different episode order.

The `media_item` table holds the hierarchy.
The `media_source` table maps items to files and preserves part order.
A split film or audiobook can have several sources.
Multiple episodes can point to the same file.
Each library owns its item IDs, even if another library has the same titles.

### Media inspection

Use `--probe-limit N` to schedule probes for up to `N` pending paths.
With `--probe-limit 0`, the synchronous command finishes name and sidecar processing and leaves media probes pending.
Use `library probe NAME` or a later full scan to resume those probes.

FFprobe reads the container, streams, language tags, audio layout, color information, frame rates, and chapters.
The container can differ from the filename extension.
The optional FFmpeg check decodes up to 250 milliseconds from the first audio and video streams.
A successful sample cannot rule out damage later in the file.
Use `--reprobe --verify` to repeat both checks.

For existing music libraries, use `library scan NAME --reprobe` to read additional tags from unchanged files.
The scanner combines FFprobe fields with ID3, Vorbis, MP4, APE, RIFF and AIFF tags when available.
It keeps repeated credits, sort names, work and movement fields, dates, label and release identifiers, ReplayGain and R128 values.
The scanner limits tag reads to 32 MiB per file. It skips cover decoding during this step.
It accepts up to 512 values, 4 KiB per value and 64 KiB of combined keys and values.
It excludes private account data, comments, arbitrary custom tags, binary frames and audio fingerprints from the tag map.
It reads artwork and lyrics separately. See the [item response](client.md) for field names.

| Document | Inspection |
| --- | --- |
| PDF | Page count, first page dimensions in points, document properties, and encryption status |
| EPUB | Package title, author, language, identifiers, layout, direction, and number of spine entries |
| CBZ | Image count, formats, sampled pixel dimensions, and ComicInfo metadata |
| CBR, CB7, CBT | Image count from the archive directory |
| FB2 | Title, author, language, and section count |
| MOBI, AZW3 | Header title, version, text size, and encryption flag |
| Plain text | UTF-8 character and line counts |

Use the document's `probe.reader` to choose a native reader.
A null reader indicates that the current client needs another format.
EPUB sections do not imply a fixed page count. For each readable section, `probe.spine`
stores its archive path in `href` and an estimate of its text length in `chars`.
The estimate counts Unicode characters and a space per word, as the native reader does.
The scanner reads at most 4 MiB per section and 32 MiB for all sections together.
A section with no usable estimate has a null weight.
The scanner limits PDF input to 256 MiB and text or FB2 input to 16 MiB.
It reads at most 4 MiB per archive metadata document.

### Automation

The worker checks watch settings every five seconds.
It waits for two quiet seconds after filesystem events before queuing a scan.
A scheduled scan covers missed notifications on network shares.
Only libraries with `scheduled` enabled participate in the `library_scan` schedule.
The default schedule runs at minute 37 of each hour in UTC after you resume it.

```sh
make cli ARGS='library configure movies --watch true --scheduled true'
make cli ARGS='cron resume library_scan'
```

### Metadata

Enable `--enrich true` only for libraries whose title and provider evidence you want to send to Heya Metadata.
Set `HEYA_METADATA_TOKEN` on the worker to process queued requests.
The worker uses the existing completion and catalog feeds.
Known IDs can cause provider lookups.
Set `--upstream true` to permit provider searches by title as well.
Books and audiobooks use the shared service's reviewed edition catalog. They never start a provider search.
The scanner sends only bibliographic fields and supported edition identifiers. It keeps reading positions, chapter IDs, paths and artwork local.
The scanner compares all files for one book before it queues a lookup. Conflicting tags require review even when an identifier matches.
An ISBN, Open Library edition key or ASIN can identify an edition. A work key alone cannot identify one.
An audiobook cannot bind to a printed or electronic book. Confirm ambiguous results with the existing selection action.
The item keeps local properties when no match exists. `details.document_format` identifies the file format.
The native reader supports EPUB, PDF and CBZ. Check `details.reader_unavailable` for unsupported, encrypted, oversized or invalid documents.
For a series with only an AniDB ID, title search can resolve a missing series match when upstream searches are enabled.
Album lookups use a MusicBrainz release group when one is known. An Apple Music album ID alone identifies a release.
The scanner skips episode and season lookups without a supported order identifier.

```sh
make cli ARGS='library configure movies --enrich true'
make cli ARGS='library scan movies'
make cli ARGS='library items movies'
```

Use `heya metadata cached ITEM_ID` to see an item's status and candidate list.
Use `heya metadata select ITEM_ID CHOICE_ID` to confirm a candidate.
Use `heya metadata edit ITEM_ID '{"title":"Local title"}'` to replace local overrides.
When you supply a corrected identity with `metadata enqueue`, the server keeps the original scanner evidence for comparison.
Rescans preserve selections for unchanged evidence and keep local edits when upstream data changes.

The catalog feed remains the main update mechanism.
Use `make cli ARGS='metadata refresh movies'` to check existing matches now.
The worker uses saved entity IDs, languages, and conditional requests.
This preserves provider selections and local edits.
The queue combines repeated checks of the same record and language.

For periodic checks, enable `--refresh-metadata true` on an enriched library.
Run `make cli ARGS='cron resume metadata_refresh'` to enable the schedule.
At minute 23 each hour, the scheduler requests up to 500 records with no successful check in seven days.
The task skips pending reads, unavailable items, disabled libraries, and parked errors.
A manual check can retry a parked error.
The worker uses the normal retry delay for temporary failures.

### Fixture checks

| Directory | Indexed files | Identified primary files | Names for review |
| --- | ---: | ---: | ---: |
| movies | 110 | 26 | 4 |
| tv | 214 | 75 | 4 |
| anime | 196 | 104 | 3 |
| anime-absolute | 64 | 58 | 0 |
| music | 190 | 94 | 6 |
| musicidv3 | 4 | 4 | 0 |
| books | 6 | 6 | 0 |
| audiobooks | 9 | 9 | 0 |
| Total | 793 | 376 | 17 |

The original tree has 799 files.
The scanner skips six system, text, theme, or hidden files.
The 26 film files represent 25 films because one film has two parts.
The 75 television files contain 79 episode numbers.
The fixture includes 269 eight-byte video placeholders and six malformed sidecars.
These counts can overlap with recognized names.

## Failure modes

A failed or interrupted walk keeps the previous catalog and any verified additions already published.
A partial walk cannot mark absent paths as missing.
If files change during the walk, retry after the transfer finishes.
Processing failures preserve the committed inventory.
A worker backs off between transient failures and records a file issue after the fourth attempt.
A source that changed after inventory needs a fresh observation.
The scheduler and filesystem watch can supply that observation.
A synchronous inspector failure returns an error after inventory publication and leaves the work queued.
A worker restart resumes saved processing through River.
If no primary media remains, check the mount before using `--allow-empty`.
A successful scan marks absent files as missing.
A file that returns at the same path recovers its ID.
A move across filesystems or an ambiguous rename can appear as a missing file and a new file.

## Measure inventory and processing

Run `make backend-inventory` from `v3/` to create 8,000 empty movie files in a temporary directory.
The [benchmark](../tests/inventory_scale.py) runs against disposable PostgreSQL.
It pauses processing and measures initial inventory, an unchanged scan, then an edit, move, removal and addition.
All three scans share one pending processing job. The benchmark then resumes the worker and measures publication.
It also checks an unchanged scan and one addition after the queue drains.

Use `make backend-inventory SCAN_FILES=400000` for a large inventory.
Above 20,000 files the test stops before processing. These measurements cover local paths and database work.
Real file inspection and network storage have separate costs.

## Library and direct playback checklist

The [backend roadmap](roadmap.md) tracks the remaining server work.

- [x] Copy the legacy library and verify every file link against the V3 test data.
- [x] Classify primary media, extras, artwork, subtitles, lyrics, NFO files, and Plex match files.
- [x] Parse film parts, episode ranges, absolute anime numbers, music tags, books, and audiobook chapters.
- [x] Run scans directly or through River with one active scan per library.
- [x] Test repeated scans, partial failures, concurrency, missing files, and recovery in disposable PostgreSQL.
- [x] Preserve identity across confirmed moves and distinguish replacements from renames.
- [x] Group files into films, series, episodes, artists, albums, tracks, and books with stable item IDs.
- [x] Connect supported items to metadata requests, selection, and update feeds. Preserve local edits.
- [x] Add users, sessions, and library permissions before exposing file details to clients.
- [x] Provide [authenticated browsing, search, progress, and direct playback](client.md) for the native client.
- [x] Test incremental scans, filesystem notifications, scheduled scans, and recovery on a 5,000-file NFS share.

## Source

- [Scanner commands and worker](../src/library/mod.rs)
- [Inventory and catalog schema](../migrations/0001_heya.sql)
- [River processing and retries](../src/library/deferred.rs)
- [Fixture and recovery tests](../tests/library.py)
- [Scanner pipeline tests](../tests/scanner.py)
- [Client tests](../tests/client.py)
- [Metadata integration test](../tests/enrichment.py) · `make backend-enrichment` from `v3/`
- [Network share test](../tests/share.py) · `make backend-share` from `v3/` on macOS with OrbStack

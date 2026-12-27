# Metadata enrichment and lookup recovery

Heya links library items to the shared catalog. Administrators can inspect missing evidence, recover failed lookups, and select candidates without losing local edits.

## Contract

### Evidence and lookup identity

The scanner prefers embedded music tags and uses path evidence when tags are insufficient.
It accepts a track artist identifier for the album artist only when the credits agree.
It checks sidecar (NFO) claims against independent names, years, and provider identifiers.
Conflicting claims stay out of the lookup.

Movies, series, and artists can use a title search when no identifier is available.
A film or series can also match by an alias. The search must offer one record only, from the same year.
The year and artist help rank results. They do not prove identity.
For music, the scanner distinguishes MusicBrainz recording identifiers from release-track identifiers.
A release group identifies the album. A release identifies a specific edition.
When MusicBrainz IDs are absent, Heya can use an unambiguous Apple Music or Deezer track ID from the file.
The returned ID must match and the durations must agree within 2.5 seconds.
When both sides have recording codes, the file must have a single matching ISRC. This also allows translated titles.
Otherwise the title must match the catalog title or an alias.
Apple Music album matches allow the store's ` - Single` and ` - EP` suffixes.
Albums and tracks without identifiers wait for parent links.
The server skips kinds outside the metadata client's supported list.

The original scanner matched artists with release overlap, confidence thresholds, and optional fingerprints.
It compared book titles and authors. This worker requires catalog support for each kind and explicit evidence for child bindings.
It sends neither library paths nor local overrides.

The local item keeps its scanner evidence, current request, and local edits separately.
Unchanged evidence does not restart a request. Selecting a candidate replaces the current request and keeps the original evidence.
An active request accepts a reply only for its intent or pending receipt.
The worker rejects conflicting identifiers, incorrect record kinds, and older revisions in the same language.
An explicit catalog reset permits a replacement revision after a restore.

### Request completion and catalog publication

The private completion feed settles lookups. A ready lookup can precede publication of optional fields.
The public catalog feed schedules independent record reads as fields arrive.
Each feed saves page effects and its cursor together.
After a cursor reset, the worker captures the new head before reconciling local state.
The worker checks up to 16 due lookup requests per pass. These requests have a separate retry budget from the provider receipts returned by catalog reads.

The worker keeps the saved edition during refresh. A failed refresh leaves the previous edition readable.
A replacement with a different identifier or language waits for its first usable edition before switching the visible binding.
A newer local intent cancels that replacement.

### Bulk reads

`POST /v1/catalog/bulk` accepts 1–32 catalog IDs and a language. Depth zero returns the requested editions with their links. Depth one adds direct children. A depth of two reaches episodes through seasons, and three reaches tracks through release groups and releases.

Each response examines up to 96 IDs and limits its editions and links to 4 MiB. Continue with `deferred` IDs in smaller groups. Use the detail endpoint for `unavailable` IDs, redirects and single editions that exceed the budget.

The worker sets `queue_missing` on due reads to request verified missing roots. The service returns a private receipt in `pending` or asks the worker to back off with `busy`. Following links never queues missing descendants. Local matching still checks each available child and its library settings before saving an edition.

The worker reserves space for up to 64 outstanding catalog receipts before starting more initial reads. It counts receipts even while they wait for their next check. A full queue delays admission without spending the item's failure budget. Existing receipts and updates to saved records keep moving.

After a bulk submission the worker waits at least 20 seconds, then checks up to 32 due receipts together with `POST /v1/requests/batch`. Queued and running receipts wait at least another 30 seconds. Only ready records enter the next bulk read. Older services can still answer individual status requests.

### Season lists

The calendar and the missing episodes need every episode of a series. The metadata consumer saves the list of each season in the series document, including seasons without a local file. Each entry has a number, air date, title and catalog ID.

The consumer reads at most four series with one bulk request each, at least 10 seconds apart. A long series needs more requests. It reads saved editions. For at most two of the newest seasons that the service has not saved, it asks the service to fetch them.

It reads a running series again after a day and an ended series after 30 days. It also reads a series again after a refresh replaces its document, and after a restart. It skips anime and series with another episode order.

A first pass over 900 series takes about 40 minutes while the metadata service answers.

### Child bindings

The metadata worker processes parent scopes in libraries with enrichment enabled. A scope contains the children of one local item.
The worker uses the parent's catalog ID and its saved relationship lists. File paths and local edits stay in the local database.

| Local child | Required evidence |
| --- | --- |
| TV or anime season | A season link with the same season number. Season zero contains specials. |
| Numbered episode | The same episode number in the matched season. A supplied title must agree. Compare absolute numbers when both sides supply one. |
| Absolute-order episode | A published absolute placement in the matched series. An explicit local order takes precedence. |
| Album | Exact title or catalog alias, compatible year, and a link from the matched artist. An available artist credit must agree. |
| Recording | Artist credit, disc and track position in a linked edition. Titles must agree unless a shared ISRC and durations within 1.5 seconds confirm a translated title. Conflicting ISRCs block the match. |

Two different catalog IDs for the same evidence leave the child unresolved. Case and whitespace differences are allowed.
A tagged MusicBrainz release can identify the edition within a matched release group.
Otherwise the worker compares the saved track lists of its linked editions.
Each published list under consideration must agree on the recording at the same disc and position.
The worker rejects a conflicting artist or recording identifier, even when titles agree.
For large release groups, use published track lists from the artist's discography. The worker checks that each edition belongs to the matched group.
When the catalog has no published lists for the group, the worker narrows the linked editions by album title and date.
It accepts either the local title or the matched group's title when comparing editions.
A single artist credit in another language can match when both names appear in the saved artist record and the credit has the same MusicBrainz artist ID.
A conflicting artist ID prevents the match even if the spelling agrees.
Explicit album and recording IDs can also enter the regular lookup queue during a scan.
The worker preserves existing matches, pending lookups, selections, and local edits.

### Joint singles

A file may name just one artist on a collaboration. Heya checks that artist’s MusicBrainz ID against both the release group and the recording. The local single must have one track and the catalog must identify one pressing with one track. The release year, titles, disc and track position must agree, and the durations must be within 1.5 seconds. A remix or extended mix keeps its qualifier. A conflicting or ambiguous edition stays unresolved.

The worker checks up to eight such candidates per artist refresh. It leaves tracks with recording IDs or valid ISRCs to the usual matching rules. The original tags remain available even when a tagger puts a video ID in an ISRC field or pads a store number to resemble a MusicBrainz ID.

### Series episode order

A matched series can publish season ranges and TheXEM placements. Heya uses those boundaries to group available episodes while retaining each local episode ID, file link and playback history. Specials keep their own season. Conflicting placements and explicit local choices stay put.

The metadata service also publishes TVDB absolute positions for some anime series. All these conditions must hold:

- TheXEM does not split the series.
- The positions run from 1 without a gap or a repeat, and include every regular TVDB episode.
- TVDB and TMDB have the same season numbers and episode total.
- Each season starts on the same date in both, within one day.

Heya uses these positions only for files whose names give an absolute number and no season.

After applying season boundaries, Heya can match a translated episode by TVDB ID. The episode ID, season and number in the adjacent NFO must agree with one TVDB placement on the matched series. The same check applies when refreshing a season built from TVDB placements. An anime sidecar can omit the episode number. The number in the filename must then point to the same TVDB ID. It can also give a shorter or different show title. The TVDB ID decides when it belongs to this series and the filename slot. This also holds for a file marked `sidecar_conflict`, for instance where `tvshow.nfo` gives another year than the folder.

A file that states no episode ID is matched by its title when that is the title of one episode of the series and not of another. Numbers and generic titles such as `Pilot` or `Episode 4` do not count. The file keeps its place when a neighbour has the same title with another part number, when the episode's holder stays, or when a person has edited it. Files that change places move together. A file that states an ID is moved or released the same way when its ID and its title both contradict the record it sits on. A release also needs another file that names that record by ID or title.

For anime, a season number never outranks the sidecar's TVDB episode ID. Heya does not bind an episode whose sidecar names another TVDB episode. A series or season refresh releases an automatic match that the ID contradicts, then matches it again. A person's choice stays. A file with several episodes can cover the slots that follow the named one. Heya skips shared files, conflicting sidecars and IDs already in use in that library. An explicit title override wins. A generic provider label such as `Episode 4` leaves a descriptive local title visible.

For example, the continuous episode 12 of *86 EIGHTY-SIX* becomes Season 2, Episode 1. Its scanner key still refers to the original file numbering. A rescan reuses that key.

An episode ID that a file's own sidecar states beats a place counted by number, also where the number matched first. The file moves to the named episode, and a file that held it by number and states another ID gives it up. A match made by hand stays.

A file that holds several episodes can carry only the first TVDB ID. Heya counts on from that ID only when the first number in the filename is its TVDB number and each following file number is the next episode of the same TVDB season.

A season record follows the episodes bound under it. Heya releases an automatic season match when its episodes belong to other TVDB seasons and the record lists none of them. An unmatched season takes a record only when that record alone lists all its bound episodes and no other season holds it.

To update one matched series without walking the library, run `heya metadata backfill --series <local-series-uuid>`. The command revalidates the series, checks the seasons and episodes in its bulk response, then checks up to 16 outstanding TheXEM bindings. The remaining records follow the normal queue. Ordinary metadata refreshes and newly scanned episodes also check the published order.

### Titles in search

A match adds the original title and up to 100 catalog aliases to the local search terms. The original title comes first.
An item gets new terms when a metadata refresh next applies its record.

A song or album also gets its names in another script than its title, such as the English and romaji names of a Japanese song.
Heya asks `POST /v1/catalog/names` once for each matched item whose title is not in Latin letters, 500 at a time, and again after its record changes. `entity_names` holds the names with their source.
An unmatched song or album takes the names of a matched one with the same title and artist.
A title in kana or Hangul alone is also spelled out in Latin letters by fixed rules. This is for search only and is never shown.

### Series identity

AniDB can identify part of a series. Heya keeps that ID in the inventory.
When the scanner has a TMDB, TVDB or TVmaze series ID, it uses series identifiers for the parent lookup.

A provider can publish a title before its other identifiers arrive.
Heya retries temporary failures with increasing delays. It stops after six retries.
An expired provider request can receive one automatic retry after five to ten minutes if the item has no match or manual selection.
Each retry uses a new request ID. A routine scan with unchanged evidence keeps the retry count.

If a lookup returns one published series, Heya can verify it against the local TMDB and TVDB IDs.
Both must match. Only a missing TVmaze ID may be absent from the published identifiers.
Heya saves the verified revision and preserves the original evidence.
A conflicting ID or multiple candidates require review.

### Automatic fingerprint matching

The worker can use a fingerprint for an available track that did not match. A wrong match is worse than no match.
The track can have the state `no_match` or `needs_review`, or no lookup row.
The worker waits until the artist and album matching finish. The library must have metadata lookups on.
It does not change matched or failed tracks. It does not change an item that an administrator chose or dismissed.

The server fingerprints these tracks before other tracks. It keeps at most 16 such jobs open.
It adds at most four jobs in one pass, also for remote libraries. It does not analyze a whole remote library.
A paused `audio_preparation` queue receives no new jobs.

The worker starts at most two lookups in one pass and keeps at most four new lookups pending.
Ordinary lookups that are due go first. One file version gets one automatic lookup.
A changed file gets a new lookup. A manual **Identify with AcoustID** request also counts for that file version.

A candidate must pass all these checks:

| Check | Rule |
| --- | --- |
| Score | At least 0.9. |
| Length | At most 3 seconds from the local track. |
| Title | Equal after normalization, without guest credits. With no title, or with a file name as title, the artist must agree. |
| Artist | Equal to one credit or to all credits, when both sides name an artist. |
| Version | Both sides name the same version. |
| Identifiers | The file's recording MBID and ISRC do not disagree. |
| Album | A bound album appears in the release groups of the recording, by ID or title. A recording without release groups passes this check. |

The version words are `remix`, `remixed`, `rmx`, `mix`, `live`, `instrumental`, `acoustic`, `edit`, `extended`,
`sped`, `slowed`, `nightcore`, `karaoke`, `cover`, `version`, `demo`, `acapella`, `cappella`, `unplugged`,
`dub`, `vip`, `reprise`, `orchestral`, `remaster`, `remastered` and `reverb`. A four-digit year also names a version.
A bracketed part or a part after a dash names a version. The other words in that part, such as a remixer, must agree too.
A version word in the title itself counts on both sides. `Live and Let Die` thus agrees with itself.
A version in the file name counts when it is in brackets, or when the name ends with `remix`, `mix` or `edit`.

Candidates with the same title, artists and version are one song.
The worker picks the recording on the bound album, then on an album with the local title.
It then uses the closest length and the lowest MBID.
Two different songs that pass need review.
So does a candidate with a good score and length that fails another check.
Without a candidate of good score and length, the track keeps its state.

The automatic match keeps the file's identifiers in force and sets no administrator choice.
The ordinary binding checks apply. A refused binding goes to review.

A review candidate token lasts 15 minutes. The server asks again when an administrator opens an older automatic review.

| Answer | Worker action |
| --- | --- |
| No AcoustID result | Record `no_match` for this file version. |
| `provider_disabled`, `credentials_rejected`, `provider_paused` | Keep the track state. Pause all automatic lookups for one hour. Use a new key. |
| Candidates without recording details | The metadata server is older. Pause for one day. |
| Rate limit | Pause for five minutes. |
| Other failure | Retry this file with a longer delay. |

`GET /v1/admin/metadata/{id}` returns `fingerprint` for an automatic match and `fingerprint_candidates` for review candidates.
`GET /v1/admin/metadata/{id}/match` also returns `fingerprint`.
`GET /v1/admin/overview` returns `metadata.fingerprints` with the service status and the track counts.

## Defaults

The worker handles up to 16 due lookups per pass and keeps up to 48 requests in flight.
Pending receipts take priority over new submissions. A rate limit pauses new submissions while the worker still processes completions.
It follows changes to linked releases even when the release group keeps its revision.
It processes up to 16 changed scopes per pass and reconciles up to 100 local snapshots per catalog reset pass.

### Retry budget

The worker admits up to 16 lookups per pass and limits pending bindings to 48.
Equivalent requests can share one receipt. Their evidence, language, sections, and selection must agree.
Each local item retains an independent retry count.

| Condition | Worker action |
| --- | --- |
| Uncertain submission or failed status read | Keep the intent or receipt. Delay retries by 15, 60, then 300 seconds. |
| Expired receipt or temporary provider outcome | Create a fresh intent with the current payload. Delay retries by 60, 300, then 900 seconds. |
| Rate limit | Wait at least 300 seconds. Pause new submissions during the delay. |
| HTTP 202 | Save the receipt. Wait at least the supplied `Retry-After` delay before polling it. |
| Invalid response or ambiguous candidates | Stop automatic retries. Inspect the error or choose a candidate. |

These retry paths share a budget of three retries per lookup.
Submitting a request, polling a receipt, restarting the worker, and repeating an unchanged scan do not refill it.
The worker records `retry_exhausted_<cause>` when it runs out.
Operator retry, a new selection, or changed scanner evidence starts a new budget.
The series identity checks use the separate limits above.

The client exposes `Retry-After` on HTTP 202 only. It discards error response headers.
Terminal lookup results contain no provider retry delay.
The shared catalog can keep a failed provider generation parked across new lookups.
Only the catalog operator can release that generation.

### Parent backfill

The backfill command queues eligible parents without a recorded job.

```sh
heya metadata backfill --library Music --limit 100
```

Set `HEYA_DATABASE_URL` to the backend database before running the command. Omit `--library` to include all libraries with enrichment enabled.
The limit applies to parent scopes and accepts values from 1 to 1000. The command returns a JSON object with the number of scopes queued.
Repeat the command until `queued` is zero. Each call skips scopes recorded by an earlier call or the worker.
The command only writes local job rows. It needs no metadata URL or token.

The metadata worker processes one scope and up to 32 siblings per sync pass.
It pauses new scopes when 100 accessible snapshots are due or waiting for providers, or when the metadata service reports a full queue.
The worker reads up to three snapshots concurrently. It applies the results in queue order.
During a capacity delay, the worker continues to process receipts and saved display links.
It reuses the saved list when the scope needs another pass and shares metadata snapshots across local items.

When a record read returns HTTP 202, the worker stores the request ID with the snapshot.
It waits for the server's retry delay and checks the receipt after a restart.
While a provider is busy, the interval between status checks doubles up to five minutes.
A longer `Retry-After` on the record request takes precedence.
When the receipt is ready, the worker reads the record again.
After integration, snapshot reads allow three temporary retries and up to 12 delayed status checks per receipt cycle.
An expired receipt schedules a delayed record read within that budget.
A missing or invalid record stops automatic polling until a catalog change or manual refresh.

After a parent match or a new parent snapshot, the worker queues the next layer with unresolved children.
A scan can also queue a scope when it adds or changes a child.

`heya metadata sync` processes a pass when the metadata URL and token are configured.
Its `hierarchy.scopes` and `hierarchy.bound` fields show the scopes processed and the new child bindings.
Use `heya metadata cached ITEM_ID` to inspect a completed child binding and its snapshot.

## Age ratings

Films and series keep one age rating per country. A film with several releases in a country uses the cinema rating first, then TV and digital, then premieres and discs.
`PUT /v1/admin/age-ratings` chooses the country that viewers see. The default is `US`.
A title without a rating of that country shows its US rating. A rating set by hand wins over both.
`content_rating_country` names the country of the shown rating.
Titles downloaded before this existed get their ratings once from the saved metadata documents, without a request to the metadata service.
The server has no age limits for accounts.

## Failure modes

### Administrator recovery interface

In **Match review**, search the current list by title, series, artist or local item ID. The `q` parameter on `GET /v1/admin/libraries/{id}/review` filters the list before pagination. Use **Conflicting evidence** to find disagreements, including embedded titles in files with several episodes.

The server accepts some albums by itself. `accepted=automatic` on the same route lists those that were not taken back, newest first, with `accepted_at`, the accepted record and `batch`. Send `batch` to `POST /v1/admin/libraries/{id}/review/undo` to take rows back.

Open **Review** to compare titles, provider IDs and local evidence. `GET /v1/admin/metadata/{id}/match` returns confidence, reasons and the item that needs review. A conflict can mean that the sidecar is wrong. Verify the file before replacing a match.

Use **Search catalog** to find saved records of the same kind. `GET /v1/admin/metadata/{id}/matches?q=...` restricts episode and season results to the same series. Check the episode number and any warning that another item already uses the record. Select a result or enter a catalog ID. Choose **Request new match** to submit the decision.

`GET /v1/admin/metadata/{id}/review` reads the saved edition without contacting providers. Its version must match the review row. Save one decision at a time with `POST` to the same route. Local title, year, description and image choices survive catalog refreshes. Reset a field to follow the catalog again.

For unmatched tracks, **Identify with AcoustID** uses the stored Chromaprint analysis. Only the compressed fingerprint and duration leave the server. Heya Metadata scopes cached results to the installation. The worker keeps hits for 90 days and empty results for seven days. Review the recording candidates before choosing one. Private selection tokens last 15 minutes. The worker also starts its own [fingerprint lookups](#automatic-fingerprint-matching).

All routes require an administrator session. Use the local item identifier for `{id}`.

| Request | Result |
| --- | --- |
| `GET /v1/admin/metadata?state=blocked` | Available items without a lookup row. `state=no_match` also includes these items. |
| `GET /v1/admin/metadata?state=failed` | Failed requests, including exhausted budgets. Use `pending`, `queued`, or `needs_selection` for other states. |
| `GET /v1/admin/metadata/{id}` | Current binding, candidates, attempts, due time, and separate refresh status. |
| `POST /v1/admin/metadata/{id}/retry` | Send no body. Retry a failed, deleted, or unmatched request, renew choices, or reopen an eligible idle parent scope. |
| `POST /v1/admin/metadata/{id}/select` | Send `{"choice":"<UUID>"}`. Use the candidate token when present. Otherwise use the catalog identifier. |
| `POST /v1/admin/metadata/{id}/refresh` | Send no body. Revalidate the matched snapshot. The response gives the number of newly queued records. |

List requests also accept `library_id`, `limit`, `offset`, and `include_total=true`.
The total appears in `X-Total-Count`.
Successful actions return HTTP 202. Read the item again to see the result.
HTTP 409 indicates disabled enrichment, an invalid choice, a missing match, or an ineligible retry.
Retry keeps the current selection unless the catalog reports `candidate_not_found`.
In that case, retry uses the original evidence to obtain new choices.

| Diagnostic | Action |
| --- | --- |
| `unsupported_kind` | Keep the local item. Wait for typed catalog support. |
| `missing_artist_credit`, `missing_track_position`, `missing_lookup_evidence` | Correct the local evidence before indexing again. |
| `lookup_not_queued` | Check library enrichment and the last index publication. |
| `parent_unmatched`, `parent_failed`, `parent_selection_required` | Resolve the parent before retrying the child. |
| `parent_refresh_failed` | Inspect the parent's `refresh_error` and refresh the matched record. |
| `parent_reconciliation_required`, `no_consistent_match` | Check the edition, credits, and positions. Retry the child after correcting the evidence. |
| `sync_deferred`, `receipt_unchecked` | Check worker connectivity and the due time. Leave the existing receipt in place. |
| `request_expired` | The private receipt disappeared. Wait for bounded recovery. |
| `expired`, `rate_limited`, `upstream_unavailable` | The provider job failed. Check the catalog if the same failure exhausts the budget. |
| `invalid_response`, `binding_conflict`, `identity_conflict` | Inspect the response and local identifiers before choosing a replacement or retrying. |

### Parent dependencies

A parent without a saved catalog record becomes eligible after the worker saves its snapshot.
An unresolved child keeps its local title and file association.
A completed scope stays idle until its local evidence or matched parent snapshot changes.
The worker retries temporary errors with a delay and parks the scope after six failed attempts.
Each attempt can read up to 53 catalog pages and compare up to eight editions.
If too many tied editions remain, the worker parks the scope with `list_limit`.
After resolving a catalog error, add `--retry-errors` to the backfill command to queue parked scopes within the same limit.

## Source

- [Local metadata state and jobs](../src/metadata/hierarchy.rs)
- [Scanner evidence](../src/library/catalog.rs)
- [Request recovery](../src/metadata/recovery.rs)
- [Feed cursors](../src/metadata/sync.rs)
- [Record refresh](../src/metadata/snapshots.rs)
- [Administrator actions](../src/http/admin/metadata.rs)
- [Relationship list reads](../src/metadata/hierarchy/read.rs)
- [Matching rules](../src/metadata/hierarchy/resolve.rs)
- [Command definitions](../src/metadata.rs)

### Pacing against the metadata service

The service publishes how many lookups may wait on providers and how many requests may be in progress. The media server's client follows both and leaves room for what a person asks for. With the queue full, a background lookup is answered only from what the service holds or already asks for. One that needs a new provider request waits five minutes, without counting an attempt. A refusal holds background lookups for the time the service names.

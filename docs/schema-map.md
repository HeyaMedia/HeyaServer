# Media server schema map

This reference maps the media server PostgreSQL schema as it exists on 2026-12-20.
It lists every table, view and jsonb column, with its writers, readers and integrity gaps.
Use it to design the target schema. It does not propose a target schema.

The facts come from the local development database (`heya` on `127.0.0.1:5470`) and from `backend/src`.
Section 8 lists the sources, the method and what remains uncertain.

## Contents

1. [Overview](#1-overview)
2. [Tables by domain](#2-tables-by-domain)
3. [JSONB inventory](#3-jsonb-inventory)
4. [Integrity findings](#4-integrity-findings)
5. [Redundancy and denormalization](#5-redundancy-and-denormalization)
6. [Naming and consistency notes](#6-naming-and-consistency-notes)
7. [Open questions for the designer](#7-open-questions-for-the-designer)
8. [Source](#8-source)

## Headline findings

1. **JSON holds queried, fixed-shape data.** 33 jsonb columns exist (plus River's `errors jsonb[]`). At least ten hold fixed keys that SQL filters, joins or extracts. `library_file.probe` alone has about 75 SQL query sites.
2. **Probe status lives in JSON.** `pending`, `rescan_required`, `inspector`, `_scan_generation`, `sample_decoded`, `error` and `encrypted` are workflow flags inside `library_file.probe`. Three partial indexes and the `sonic_indexable` function depend on them.
3. **Metadata bindings use a text key.** `metadata_item.local_id` is `text` that holds `media_item.id::text`. No FK exists, every join casts, and library removal deletes bindings by hand in `library/remove.rs`.
4. **Library deletion relies on code, not cascades.** Cascades reach 25 tables. Metadata bindings and snapshots, Sonic data, profile entries, undo receipts and queued jobs need manual deletes. Completed River jobs and audit rows keep dead library ids.
5. **Polymorphic references have no FK.** `admin_event.subject` points at eight tables. `progress_undo.target` points at an item or a podcast. `profile_entry.item_id` points at an item or a podcast episode. Plain FKs cannot express these.
6. **Media references are buried in profile JSON.** Queues, playlists, lists and bookmarks store item ids inside `profile_entry.value`. The view `profile_playable_reference` unnests them for three triggers.
7. **River job ids are untyped links.** `scan_run`, `task_run`, `marker_run` and `sonic_profile` store `river_job.id` without an FK. River prunes finished jobs, so these links dangle by design.
8. **Content stamps are join keys without a parent table.** `sonic_profile`, `sonic_search`, `episode_signature`, `skip_marker` and `file_ticket` match `library_file.stamp` by value. Identical files may share a stamp, so it is not a key of `library_file`. In the dev database every stamp is unique.
9. **`browse_item` duplicates 30 columns from five sources.** Thirteen triggers on six tables keep it in sync. Its `library_id` and `parent_id` copies have no FK. The dev database shows no drift today.
10. **Unindexed FKs and dead storage.** Five FK columns have no supporting index. `library_bootstrap_chunk` has no production writer but holds 57 MB. `scan_history` and `scan_latest` are identical indexes.

## 1. Overview

### Counts

| Object | Count | Notes |
| --- | --- | --- |
| Tables | 61 | 55 Heya, 5 River (`river_*`), 1 SQLx (`_sqlx_migrations`). Two are unlogged: `process_sample`, `river_leader`. |
| Views | 10 | No materialized views. |
| jsonb columns | 33 | Plus `river_job.errors jsonb[]`. |
| Foreign keys | 52 | 48 `ON DELETE CASCADE`, 1 `SET NULL`, 1 `RESTRICT`, 2 `NO ACTION`. |
| Indexes | 182 | Includes primary keys and unique constraints. 53 had no scans in the dev database (statistics never reset). |
| Triggers | 26 | All on Heya tables. 14 maintain `browse_item` or `browse_credit`. |
| Functions | 32 | Not counting extension functions. |
| Extensions | 3 | `plpgsql`, `pg_trgm`, `unaccent`. |
| Custom types | 2 | `river_job_state` enum (River), `sonic_library_stamp` composite. |

SQLx applied migrations 0001–0005. Their checksums match the files in `backend/migrations`.
River applied its own migrations (`river_migration`: line `main`, version 8).

### Domains

| Domain | Tables | Views |
| --- | --- | --- |
| [Accounts and sessions](#21-accounts-and-sessions) | `account`, `login_session`, `library_access` | |
| [Libraries and inventory](#22-libraries-and-inventory) | `library`, `library_file`, `library_file_work`, `library_entry`, `scan_run`, `library_bootstrap`, `library_bootstrap_chunk`, `library_bootstrap_branch`, `library_bootstrap_branch_chunk`, `library_maintenance` | |
| [SMB servers](#23-smb-servers) | `smb_server`, `library_smb_proof` | |
| [Catalog items and hierarchy](#24-catalog-items-and-hierarchy) | `media_item`, `media_source` | |
| [Metadata bindings and snapshots](#25-metadata-bindings-and-snapshots) | `metadata_item`, `metadata_replacement`, `metadata_snapshot`, `metadata_display_link`, `metadata_hierarchy_job`, `metadata_hierarchy_source`, `metadata_changed_scope`, `metadata_recovery`, `metadata_sync` | `metadata_target`, `metadata_display_binding`, `metadata_hierarchy_parent`, `metadata_hierarchy_child` |
| [Browse read models](#26-browse-read-models) | `browse_item`, `browse_credit` | `browse_source`, `visible_credit` |
| [Profile and sync](#27-profile-and-sync) | `profile_revision`, `profile_entry`, `profile_cursor`, `profile_operation`, `profile_receipt_pruning`, `media_progress`, `progress_undo` | `profile_playable_reference` |
| [Listen](#28-listen-podcasts-and-radio) | `listen_podcast`, `listen_episode`, `listen_radio`, `listen_outbound` | |
| [Playback and markers](#29-playback-and-markers) | `file_ticket`, `playback`, `skip_marker`, `episode_signature`, `marker_run` | |
| [Music and Sonic](#210-music-and-sonic) | `sonic_profile`, `sonic_projection`, `sonic_search` | `sonic_source` |
| [Jobs and scheduling](#211-jobs-and-scheduling) | `task_schedule`, `task_run`, `river_job`, `river_queue`, `river_leader`, `river_migration`, `river_notification` | |
| [Audit and review](#212-audit-and-review) | `admin_event`, `library_review_event`, `library_review_decision` | `library_review_queue`, `library_review_duplicates` |
| [Service runtime](#213-service-runtime) | `service_identity`, `service_instance`, `process_sample`, `_sqlx_migrations` | |

### Relationship diagrams

Solid lines are foreign keys. Dotted lines are references that the code relies on but no FK enforces.
Labels name the child column and the delete rule.

#### Accounts and sessions

```mermaid
erDiagram
    account ||--o{ login_session : "account_id CASCADE"
    account ||--o{ library_access : "account_id CASCADE"
    library ||--o{ library_access : "library_id CASCADE"
    login_session ||--o{ file_ticket : "session_digest CASCADE"
    account |o--o{ admin_event : "actor_id SET NULL"
    account ||--o{ profile_revision : "account_id CASCADE"
    account ||--o{ media_progress : "account_id CASCADE"
    account ||--o{ listen_podcast : "account_id CASCADE"
```

#### Libraries and inventory

```mermaid
erDiagram
    smb_server ||--o{ library : "smb_server_id RESTRICT"
    library ||--o{ library_file : "library_id CASCADE"
    library ||--o{ library_file_work : "library_id CASCADE"
    library_file ||--o| library_file_work : "file_id CASCADE"
    library_file ||--o| library_entry : "file_id CASCADE"
    library ||--o{ scan_run : "library_id CASCADE"
    river_job ||..o{ scan_run : "job_id, no FK"
    library ||--o| library_bootstrap : "library_id CASCADE"
    library_bootstrap ||--o{ library_bootstrap_chunk : "library_id CASCADE"
    library_bootstrap ||--o{ library_bootstrap_branch : "library_id CASCADE"
    library_bootstrap_branch ||--o{ library_bootstrap_branch_chunk : "library_id+name CASCADE"
    library ||--o| library_maintenance : "library_id CASCADE"
    library ||--o| library_smb_proof : "library_id CASCADE"
    library_file ||..o{ library_file : "companions[].path, no FK"
```

#### Catalog items and hierarchy

```mermaid
erDiagram
    library ||--o{ media_item : "library_id CASCADE"
    media_item |o--o{ media_item : "parent_id NO ACTION, deferred"
    media_item ||--o{ media_source : "item_id CASCADE"
    library_file ||--o{ media_source : "file_id CASCADE"
    media_item ||--o| browse_item : "id CASCADE"
    media_item ||--o{ media_progress : "item_id CASCADE"
    media_item ||--o{ skip_marker : "season_id CASCADE"
    media_item ||--o{ library_review_event : "item_id CASCADE"
    media_item ||--o| library_review_decision : "item_id CASCADE"
    media_item ||--o| metadata_hierarchy_job : "scope_id CASCADE"
    media_item ||..o| metadata_item : "local_id text, no FK"
    media_item ||..o{ profile_entry : "item_id, key, value refs, no FK"
    media_item ||..o{ progress_undo : "target, no FK"
```

#### Metadata bindings and snapshots

```mermaid
erDiagram
    media_item ||..o| metadata_item : "local_id text, no FK"
    metadata_item ||--o| metadata_replacement : "local_id CASCADE"
    metadata_snapshot ||..o{ metadata_item : "entity_id+language, no FK"
    metadata_snapshot ||..o{ metadata_replacement : "entity_id+language, no FK"
    metadata_snapshot ||--o| metadata_display_link : "entity_id+language CASCADE"
    metadata_display_link ||--o{ browse_credit : "entity_id+language CASCADE"
    media_item ||--o| metadata_hierarchy_job : "scope_id CASCADE"
    metadata_hierarchy_job ||--o{ metadata_hierarchy_source : "scope_id CASCADE"
    metadata_hierarchy_job ||--o| metadata_changed_scope : "scope_id CASCADE"
    metadata_snapshot ||..o{ metadata_hierarchy_source : "entity_id, no FK"
    metadata_sync {
        boolean singleton PK
    }
    metadata_recovery {
        boolean singleton PK
    }
```

#### Browse read models

```mermaid
erDiagram
    media_item ||--o| browse_item : "id CASCADE"
    library ||..o{ browse_item : "library_id copy, no FK"
    browse_item |o..o{ browse_item : "parent_id copy, no FK"
    metadata_display_link ||..o{ browse_item : "credit_entity+credit_language, no FK"
    metadata_display_link ||--o{ browse_credit : "entity_id+language CASCADE"
```

#### Profile and sync

```mermaid
erDiagram
    account ||--o{ profile_revision : "account_id CASCADE"
    profile_revision ||--o{ profile_entry : "account_id+section CASCADE"
    account ||--o{ profile_cursor : "account_id CASCADE"
    account ||--o{ profile_operation : "account_id CASCADE"
    account ||--o{ media_progress : "account_id CASCADE"
    media_item ||--o{ media_progress : "item_id CASCADE"
    account ||--o{ progress_undo : "account_id CASCADE"
    media_item ||..o{ profile_entry : "item_id, key, value refs, no FK"
    listen_episode ||..o{ profile_entry : "item_id of feed bookmarks, no FK"
    media_item ||..o{ progress_undo : "target when scope=catalog, no FK"
    listen_podcast ||..o{ progress_undo : "target when scope=podcast, no FK"
    profile_receipt_pruning {
        boolean singleton PK
    }
```

#### Listen: podcasts and radio

```mermaid
erDiagram
    account ||--o{ listen_podcast : "account_id CASCADE"
    listen_podcast ||--o{ listen_episode : "podcast_id CASCADE"
    account ||--o{ listen_radio : "account_id CASCADE"
    account ||--o| listen_outbound : "account_id CASCADE"
```

#### Playback and markers

```mermaid
erDiagram
    login_session ||--o{ file_ticket : "session_digest CASCADE"
    library_file ||--o{ file_ticket : "file_id CASCADE"
    file_ticket ||--o| playback : "ticket CASCADE"
    library_file ||--o{ skip_marker : "file_id CASCADE"
    library_file ||--o{ skip_marker : "reference_id CASCADE"
    media_item ||--o{ skip_marker : "season_id CASCADE"
    library_file ||--o| episode_signature : "file_id CASCADE"
    library ||--o{ marker_run : "library_id CASCADE"
    river_job ||..o| marker_run : "job_id, no FK"
    media_item ||..o{ playback : "plan._intent.item_id, no FK"
```

#### Music and Sonic

```mermaid
erDiagram
    sonic_profile ||--o| sonic_projection : "stamp+version CASCADE"
    sonic_projection ||--o{ sonic_search : "stamp+version CASCADE"
    library_file }o..o{ sonic_profile : "stamp value, no FK"
    library ||..o{ sonic_search : "library_id, no FK"
    river_job ||..o| sonic_profile : "job_id, no FK"
```

#### Jobs and scheduling

```mermaid
erDiagram
    task_schedule ||--o{ task_run : "name NO ACTION"
    river_job ||..o| task_run : "job_id, no FK"
    river_job ||..o{ scan_run : "job_id, no FK"
    river_job ||..o| marker_run : "job_id, no FK"
    river_job ||..o| sonic_profile : "job_id, no FK"
    river_queue ||..o{ river_job : "queue name, no FK"
    library ||..o{ river_job : "args.id or args.library_id, JSON"
```

#### Audit and review

```mermaid
erDiagram
    account |o--o{ admin_event : "actor_id SET NULL"
    library ||..o{ admin_event : "subject when action library.* or sonic.*"
    media_item ||..o{ admin_event : "subject when action metadata.*"
    scan_run ||..o{ admin_event : "subject when action scan.*"
    river_job ||..o{ admin_event : "subject when action task.* job.* scan.requested"
    media_item ||--o{ library_review_event : "item_id CASCADE"
    media_item ||--o| library_review_decision : "item_id CASCADE"
```

#### SMB servers and service runtime

```mermaid
erDiagram
    smb_server ||--o{ library : "smb_server_id RESTRICT"
    library ||--o| library_smb_proof : "library_id CASCADE"
    service_instance ||--o{ process_sample : "instance_id CASCADE"
    service_identity {
        boolean singleton PK
    }
```

## 2. Tables by domain

Each entry gives the kind, exact row count and total size (heap, indexes and TOAST) from the dev database on 2026-12-20.
Module paths are relative to `backend/src`. "Writers" and "Readers" name the main modules, not every call site.
Section 3 covers jsonb columns in detail.

### 2.1 Accounts and sessions

Accounts own sessions, grants and all per-user data. Deleting an account cascades to every user-owned table.

#### `account`

**Kind:** Table · **Rows:** 1 · **Size:** 48 kB · **Defined:** `migrations/0001_heya.sql:181`

One row per user login. Holds the password hash and the admin flag.

- **Writers:** `http/admin/accounts.rs` (`create`, `change`, `remove`), `account.rs` (CLI `command`), `operations.rs` (`setup`).
- **Readers:** `account.rs` (`login`), `http/client.rs` (`Session` extractor), `http/admin/accounts.rs`, and an `enabled` check in most authorized queries.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null | `gen_random_uuid()` |  |
| `username` | text | not null |  |  |
| `password_hash` | text | not null |  |  |
| `enabled` | boolean | not null | `true` |  |
| `is_admin` | boolean | not null | `false` |  |

- **Primary key:** `(id)`
- **Unique:** `(username)` (account_username_key)
- **Check:** `(((length(username) >= 1) AND (length(username) <= 100)))`
- **Referenced by:** `admin_event.actor_id` (SET NULL), `library_access.account_id` (CASCADE), `listen_outbound.account_id` (CASCADE), `listen_podcast.account_id` (CASCADE), `listen_radio.account_id` (CASCADE), `login_session.account_id` (CASCADE), `media_progress.account_id` (CASCADE), `profile_cursor.account_id` (CASCADE), `profile_operation.account_id` (CASCADE), `profile_revision.account_id` (CASCADE), `progress_undo.account_id` (CASCADE)

#### `login_session`

**Kind:** Table · **Rows:** 1 · **Size:** 96 kB · **Defined:** `migrations/0001_heya.sql:195`

One row per signed-in client. `digest` is the hashed bearer token.

- **Writers:** `account.rs` (`login`), `http/client.rs` (`logout`), `http/admin/accounts.rs` (`revoke`, `change`), `http/profile/sessions.rs` (`revoke`), `operations.rs` (`sessions`), `scheduler/tasks.rs` (expiry cleanup).
- **Readers:** `http/client.rs` (`Session` extractor), `http/files.rs`, `http/events.rs`, `http/playback/*`, `http/client/progress/*`, admin pages.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `digest` | bytea | not null |  | SHA-256 of the session token |
| `account_id` | uuid | not null |  | → account.id (FK) |
| `expires_at` | timestamp with time zone | not null | `(now() + '30 days')` |  |
| `id` | uuid | not null | `gen_random_uuid()` | public id; unique, not the key |
| `created_at` | timestamp with time zone | not null | `now()` |  |
| `client_name` | text | null |  |  |

- **Primary key:** `(digest)`
- **Unique:** `(id)` (login_session_id_key)
- **Check:** `(((length(client_name) >= 1) AND (length(client_name) <= 80)))`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE
- **Referenced by:** `file_ticket.session_digest` (CASCADE)
- **Index** `account_session`: `(account_id)`

#### `library_access`

**Kind:** Table · **Rows:** 6 · **Size:** 24 kB · **Defined:** `migrations/0001_heya.sql:189`

Grants one account access to one library. It is the authorization filter for nearly every client query.

- **Writers:** `http/admin/accounts.rs` (`change`), `account.rs` (CLI grant/revoke), `http/profile/forget.rs` (`forget_library` deletes grants on library removal).
- **Readers:** `http/client*.rs`, `http/files.rs`, `http/playback/*`, `http/sonic/*`, `http/profile/media.rs`, `http/bulk.rs`, `music_counts.sql`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `account_id` | uuid | not null |  | → account.id (FK) |
| `library_id` | uuid | not null |  | → library.id (FK); no index on this column alone |

- **Primary key:** `(account_id, library_id)`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE
- **Foreign key:** `library_id` → `library(id)` ON DELETE CASCADE

### 2.2 Libraries and inventory

A library owns its file inventory, scan state and processing queue. All rows here cascade from `library`.

#### `library`

**Kind:** Table · **Rows:** 6 · **Size:** 120 kB · **Defined:** `migrations/0001_heya.sql:91`, later altered by `migrations/0004_smb_servers.sql` and `0005_library_storage.sql`

A media root of one kind (movies, tv, anime, music, books, audiobooks) with its storage settings, feature flags and scan state.

- **Writers:** `http/admin/libraries.rs` (`create`, `configure`), `library/mod.rs` (CLI), `library/scan.rs` (`scan_catalog_dirty`, `scanned_at`, `last_report`), `library/deferred.rs` (`scan_catalog_*`, `sonic_pending`, merges `last_report`), `library/catalog.rs` (`indexed`), `sonic/queue.rs` (`sonic`, `sonic_pending`), `smb/saved.rs` and `http/admin/smb.rs` (`root_path`), `library/remove.rs` (delete). Triggers bump `visibility_revision`.
- **Readers:** Almost every module. `stats.rs` and `http/admin/libraries.rs` read `last_report`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null | `gen_random_uuid()` |  |
| `name` | text | not null |  |  |
| `kind` | text | not null |  |  |
| `root_path` | text | not null |  |  |
| `link_root` | text | null |  |  |
| `scanned_at` | timestamp with time zone | null |  |  |
| `last_report` | jsonb | null |  | jsonb: copy of the latest `scan_run.report`, then merged by `library/deferred.rs` `finish` |
| `watch` | boolean | not null | `false` |  |
| `scheduled` | boolean | not null | `false` |  |
| `enrich` | boolean | not null | `false` |  |
| `upstream` | boolean | not null | `false` |  |
| `indexed` | boolean | not null | `false` |  |
| `sonic` | boolean | not null | `false` |  |
| `sonic_pending` | boolean | not null | `false` |  |
| `refresh_metadata` | boolean | not null | `false` |  |
| `smb_url` | text | null |  | legacy mount storage only (`storage='mount'`) |
| `scan_catalog_dirty` | boolean | not null | `false` | workflow flag: catalog needs publishing |
| `scan_catalog_changes` | bigint | not null | `0` |  |
| `scan_catalog_window` | bigint | not null | `4096` |  |
| `visibility_revision` | bigint | not null | `0` | bumped by triggers so profile feeds re-resolve references |
| `storage` | text | not null | `'local'` |  |
| `smb_server_id` | uuid | null |  | → smb_server.id (FK, RESTRICT) |

- **Primary key:** `(id)`
- **Unique:** `(name)` (library_name_key)
- **Unique:** `(root_path)` (library_root_path_key)
- **Check:** `((kind = ANY (ARRAY['movies', 'tv', 'anime', 'music', 'books', 'audiobooks'])))`
- **Check:** `(((length(TRIM(BOTH FROM name)) >= 1) AND (length(TRIM(BOTH FROM name)) <= 160)))`
- **Check:** `((((storage = 'smb') = (smb_server_id IS NOT NULL)) AND ((storage = 'mount') = (smb_url IS NOT NULL)) AND ((smb_url IS NULL) OR (smb_url ~~ 'smb://%')) AND ((storage <> 'smb') OR (root_path ~~ 'smb://%')) AND ((storage = 'local') OR ((link_root IS NULL) AND (NOT watch)))))`
- **Check:** `((storage = ANY (ARRAY['local', 'mount', 'smb'])))`
- **Foreign key:** `smb_server_id` → `smb_server(id)` ON DELETE RESTRICT
- **Referenced by:** `library_access.library_id` (CASCADE), `library_bootstrap.library_id` (CASCADE), `library_file.library_id` (CASCADE), `library_file_work.library_id` (CASCADE), `library_maintenance.library_id` (CASCADE), `library_smb_proof.library_id` (CASCADE), `marker_run.library_id` (CASCADE), `media_item.library_id` (CASCADE), `scan_run.library_id` (CASCADE)
- **Index** `library_smb_server`: `(smb_server_id) WHERE (smb_server_id IS NOT NULL)`
- **Index** `library_smb_url`: `unique (smb_url) WHERE (smb_url IS NOT NULL)`

#### `library_file`

**Kind:** Table · **Rows:** 80,699 · **Size:** 116 MB · **Defined:** `migrations/0001_heya.sql:118`

One row per file path in a library, of every class (primary media, extras, NFO, artwork, subtitles, lyrics, index). Retired rows keep history for moved paths.

- **Writers:** `library/scan.rs` (`write_changes` upsert, `inventory` retire and missing), `library/deferred.rs` (`apply` sets `probe`, `sidecar`, `issue`), `http/playback/mod.rs` (`inspect_pending` sets `probe`), `http/admin/libraries.rs` (`configure` marks all missing).
- **Readers:** `http/files.rs`, `http/playback/*`, `http/client/*` (availability, quality, chapters), `library/*`, `sonic/*`, `library/markers/*`, admin issue pages, and the browse and sonic triggers.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null |  |  |
| `library_id` | uuid | not null |  | → library.id (FK) |
| `path` | text | not null |  |  |
| `class` | text | not null |  |  |
| `asset` | text | null |  | asset role for artwork/extras |
| `size_bytes` | bigint | not null |  |  |
| `modified_ns` | bigint | not null |  |  |
| `stamp` | text | not null |  | content identity; joined by value from sonic_profile, episode_signature, skip_marker, file_ticket (no FK) |
| `revision` | bytea | not null |  | opaque bytes from the volume layer |
| `probe` | jsonb | null |  | jsonb: ffprobe or book document plus workflow flags (see section 3) |
| `sidecar` | jsonb | null |  | jsonb: parsed NFO/plexmatch hints (see section 3) |
| `issue` | text | null |  | text code, for example `invalid_sidecar`, `sidecar_conflict`, `source_changed` |
| `missing_since` | timestamp with time zone | null |  |  |
| `retired` | boolean | not null | `false` |  |
| `object_key` | text | null |  |  |
| `companions` | jsonb | not null | `'[]'` | jsonb array of `{path, language?, forced?}`; paths of sibling files (no FK) |

- **Primary key:** `(id)`
- **Check:** `((class = ANY (ARRAY['primary', 'extra', 'nfo', 'plexmatch', 'artwork', 'subtitle', 'lyrics', 'index'])))`
- **Check:** `(((path <> '') AND ("left"(path, 1) <> '/')))`
- **Check:** `((size_bytes >= 0))`
- **Foreign key:** `library_id` → `library(id)` ON DELETE CASCADE
- **Referenced by:** `episode_signature.file_id` (CASCADE), `file_ticket.file_id` (CASCADE), `library_entry.file_id` (CASCADE), `library_file_work.file_id` (CASCADE), `media_source.file_id` (CASCADE), `skip_marker.reference_id` (CASCADE), `skip_marker.file_id` (CASCADE)
- **Index** `admin_issue_page`: `(library_id, path) WHERE ((NOT retired) AND ((issue IS NOT NULL) OR (probe ? 'error') OR (missing_since IS NOT NULL)))`
- **Index** `browse_art_folder`: `(library_id, regexp_replace(path, '(^|/)[^/]*$', '')) WHERE ((class = 'artwork') AND (NOT retired) AND (missing_since IS NULL))`
- **Index** `current_library_path`: `unique (library_id, path) WHERE (NOT retired)`
- **Index** `library_file_active`: `(library_id, class) WHERE (missing_since IS NULL)`
- **Index** `library_lyrics`: `(library_id, lower(path)) WHERE ((class = 'lyrics') AND (missing_since IS NULL) AND (NOT retired))`
- **Index** `library_pending_probe`: `(library_id, path) WHERE ((class = 'primary') AND (NOT retired) AND (missing_since IS NULL) AND (probe @> '{"pending": true}') AND (NOT (probe @> '{"rescan_required": true}')))`
- **Index** `library_scan_path_fold`: `(library_id, lower(path)) WHERE ((NOT retired) AND (missing_since IS NULL) AND (class = ANY (ARRAY['nfo', 'plexmatch'])))`
- **Index** `sonic_search_file`: `(library_id, stamp, id) WHERE sonic_indexable(class, missing_since, retired, probe)`
- **Index** `sonic_stamp`: `(stamp) WHERE (NOT retired)`
- **Trigger** `browse_file_update`: `AFTER UPDATE REFERENCING OLD TABLE AS old_files NEW TABLE AS new_files FOR EACH STATEMENT EXECUTE FUNCTION browse_file_changed()`
- **Trigger** `sonic_index_changed_files`: `AFTER UPDATE REFERENCING OLD TABLE AS previous_files NEW TABLE AS active_files FOR EACH STATEMENT EXECUTE FUNCTION sonic_search_files()`
- **Trigger** `sonic_index_deleted_files`: `AFTER DELETE REFERENCING OLD TABLE AS previous_files FOR EACH STATEMENT EXECUTE FUNCTION sonic_search_files()`
- **Trigger** `sonic_index_new_files`: `AFTER INSERT REFERENCING NEW TABLE AS active_files FOR EACH STATEMENT EXECUTE FUNCTION sonic_search_files()`

#### `library_file_work`

**Kind:** Table · **Rows:** 5,492 · **Size:** 5360 kB · **Defined:** `migrations/0001_heya.sql:569`

Pending processing work per file: sidecar parse, entry parse, probe and verify. A queue table, not history.

- **Writers:** `library/scan.rs` (`write_changes` insert, `inventory` delete), `library/deferred.rs` (`release_probes`, `apply`, `run`), `http/admin/libraries.rs` (`configure` clears it).
- **Readers:** `library/deferred.rs` (`candidates`, `step`, `finish`, `next_delay`), `library/scan.rs` (report), `http/admin/libraries.rs` (counts).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `file_id` | uuid | not null |  | → library_file.id (FK) |
| `library_id` | uuid | not null |  | → library.id (FK); duplicates library_file.library_id |
| `generation` | bigint | not null |  | scan generation; matched by `probe._scan_generation` |
| `path` | text | not null |  | copy of library_file.path (C collation) |
| `sidecar` | boolean | not null |  |  |
| `parse_entry` | boolean | not null |  |  |
| `probe_required` | boolean | not null |  |  |
| `probe` | boolean | not null |  |  |
| `force_probe` | boolean | not null |  |  |
| `verify` | boolean | not null |  |  |
| `due` | timestamp with time zone | null |  |  |
| `attempts` | smallint | not null | `0` |  |
| `error_code` | text | null |  |  |

- **Primary key:** `(file_id)`
- **Foreign key:** `file_id` → `library_file(id)` ON DELETE CASCADE
- **Foreign key:** `library_id` → `library(id)` ON DELETE CASCADE
- **Index** `library_scan_work_parked`: `(library_id, path) WHERE (probe_required AND (NOT probe) AND (error_code IS NULL))`
- **Index** `library_scan_work_ready`: `(library_id, sidecar DESC, due, path) WHERE (due IS NOT NULL)`

#### `library_entry`

**Kind:** Table · **Rows:** 8,291 · **Size:** 2448 kB · **Defined:** `migrations/0001_heya.sql:140`

Parsed identity of one primary file: title, year, season, episodes, track numbers and external ids.

- **Writers:** `library/deferred.rs` (`apply` deletes and re-inserts), `library/scan.rs` (`write_changes` deletes entries of files that lost primary class).
- **Readers:** `library/catalog.rs` (`publish` builds `media_item` from it), `library/mod.rs` (CLI), `library/scan.rs` and `library/deferred.rs` (report counts).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `file_id` | uuid | not null |  | → library_file.id (FK) |
| `title` | text | not null |  |  |
| `year` | integer | null |  |  |
| `creator` | text | null |  |  |
| `album` | text | null |  |  |
| `artist` | text | null |  |  |
| `disc` | integer | null |  |  |
| `track` | integer | null |  |  |
| `part` | integer | null |  |  |
| `season` | integer | null |  |  |
| `episodes` | integer[] | not null |  | int[] of episode numbers |
| `absolute` | integer | null |  |  |
| `episode_title` | text | null |  |  |
| `ids` | jsonb | not null |  | jsonb map of external ids (see section 3) |

- **Primary key:** `(file_id)`
- **Check:** `((title <> ''))`
- **Foreign key:** `file_id` → `library_file(id)` ON DELETE CASCADE
- **Index** `library_entry_album`: `(creator, album, disc, track) WHERE (album IS NOT NULL)`
- **Index** `library_entry_title`: `(lower(title), year)`

#### `scan_run`

**Kind:** Table · **Rows:** 52 · **Size:** 192 kB · **Defined:** `migrations/0001_heya.sql:239`

History and live progress of each library scan.

- **Writers:** `library/scan.rs` (`run`, `inventory`, `save_report`), `library/bootstrap.rs` (`report_progress`), `scheduler/tasks.rs` (30-day cleanup). Trigger `scan_event` writes `admin_event`.
- **Readers:** `http/admin/libraries.rs`, `http/admin/dashboard.rs`, `http/events.rs`, `diagnostics.rs`, `http/admin/operations.rs` (`find_jobs`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | bigint | not null | `identity` |  |
| `library_id` | uuid | not null |  | → library.id (FK) |
| `job_id` | bigint | null |  | → river_job.id (no FK) |
| `backend_pid` | integer | not null | `pg_backend_pid()` | Postgres backend that runs the scan; used to detect dead scans |
| `started_at` | timestamp with time zone | not null | `now()` |  |
| `finished_at` | timestamp with time zone | null |  |  |
| `stage` | text | not null | `'walking'` | text state; no CHECK |
| `total` | bigint | null |  |  |
| `processed` | bigint | not null | `0` |  |
| `report` | jsonb | null |  | jsonb scan counters (see section 3) |
| `error_code` | text | null |  |  |

- **Primary key:** `(id)`
- **Foreign key:** `library_id` → `library(id)` ON DELETE CASCADE
- **Index** `scan_history`: `(library_id, id DESC)`
- **Index** `scan_job`: `(job_id) WHERE (job_id IS NOT NULL)`
- **Index** `scan_latest`: `(library_id, id DESC)`
- **Index** `scan_pending`: `(library_id) WHERE (finished_at IS NULL)`
- **Trigger** `scan_event`: `AFTER INSERT OR UPDATE OF finished_at FOR EACH ROW EXECUTE FUNCTION record_run_event()`

`scan_history` and `scan_latest` are identical indexes.

#### `library_bootstrap`

**Kind:** Table · **Rows:** 3 · **Size:** 64 kB · **Defined:** `migrations/0001_heya.sql:459`

Checkpoint of an interrupted first walk of a library root.

- **Writers:** `library/bootstrap.rs` (`stage_branches`), `library/scan.rs` (`inventory` deletes it), `http/admin/libraries.rs` (`configure` deletes it).
- **Readers:** `library/bootstrap.rs`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `library_id` | uuid | not null |  |  |
| `root_stamp` | text | not null |  |  |
| `next_entry` | bigint | not null | `0` |  |
| `root_identity` | text | null |  |  |

- **Primary key:** `(library_id)`
- **Check:** `((next_entry >= 0))`
- **Foreign key:** `library_id` → `library(id)` ON DELETE CASCADE
- **Referenced by:** `library_bootstrap_branch.library_id` (CASCADE), `library_bootstrap_chunk.library_id` (CASCADE)

#### `library_bootstrap_chunk`

**Kind:** Table · **Rows:** 2,894 · **Size:** 57 MB · **Defined:** `migrations/0001_heya.sql:466`

Saved walk results of a bootstrap batch: file lists and skipped names. Legacy layout; `library/bootstrap.rs` reads it as fallback.

- **Writers:** `library/bootstrap.rs` (only `resume_tests.rs` inserts in tests; no production insert found).
- **Readers:** `library/bootstrap.rs` (`legacy_fingerprints`, `hides_saved_paths`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `library_id` | uuid | not null |  |  |
| `batch_start` | bigint | not null |  |  |
| `chunk_index` | integer | not null |  |  |
| `files` | jsonb | not null |  | jsonb array of walked files |
| `skipped` | jsonb | not null |  | jsonb map path → reason |

- **Primary key:** `(library_id, batch_start, chunk_index)`
- **Foreign key:** `library_id` → `library_bootstrap(library_id)` ON DELETE CASCADE

No production writer was found in `backend/src`. Rows in the dev database come from an earlier code version. Mark as uncertain.

#### `library_bootstrap_branch`

**Kind:** Table · **Rows:** 704 · **Size:** 184 kB · **Defined:** `migrations/0001_heya.sql:475`

One top-level directory of a bootstrap walk with its fingerprint.

- **Writers:** `library/bootstrap.rs` (`save_branch`).
- **Readers:** `library/bootstrap.rs` (`stage_branches`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `library_id` | uuid | not null |  |  |
| `name` | text | not null |  |  |
| `fingerprint` | text | not null |  |  |

- **Primary key:** `(library_id, name)`
- **Check:** `(((name <> '') AND (name <> ALL (ARRAY['.', '..'])) AND (POSITION(('/') IN (name)) = 0)))`
- **Foreign key:** `library_id` → `library_bootstrap(library_id)` ON DELETE CASCADE
- **Referenced by:** `library_bootstrap_branch_chunk.library_id+name` (CASCADE)

#### `library_bootstrap_branch_chunk`

**Kind:** Table · **Rows:** 1,710 · **Size:** 30 MB · **Defined:** `migrations/0001_heya.sql:482`

Saved walk results of one bootstrap branch, in chunks.

- **Writers:** `library/bootstrap.rs` (`save_branch`).
- **Readers:** `library/bootstrap.rs` (`load_snapshot`, `hides_saved_paths`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `library_id` | uuid | not null |  |  |
| `name` | text | not null |  |  |
| `chunk_index` | integer | not null |  |  |
| `files` | jsonb | not null |  | jsonb array of walked files |
| `skipped` | jsonb | not null |  | jsonb map path → reason |

- **Primary key:** `(library_id, name, chunk_index)`
- **Check:** `((chunk_index >= 0))`
- **Foreign key:** `library_id, name` → `library_bootstrap_branch(library_id, name)` ON DELETE CASCADE

#### `library_maintenance`

**Kind:** Table · **Rows:** 0 · **Size:** 16 kB · **Defined:** `migrations/0003_library_review.sql:8`

Per-library maintenance switches (artwork, cast, ratings, missing episodes) and the paging cursor of the batch job.

- **Writers:** `http/admin/libraries.rs` (`set_maintenance`), `scheduler/tasks.rs` (`library_maintenance` advances the cursor).
- **Readers:** Same modules.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `library_id` | uuid | not null |  |  |
| `version` | uuid | not null | `gen_random_uuid()` | optimistic concurrency token |
| `artwork` | boolean | not null | `false` |  |
| `cast_members` | boolean | not null | `false` |  |
| `ratings` | boolean | not null | `false` |  |
| `missing_episodes` | boolean | not null | `false` |  |
| `after_id` | uuid | null |  | paging cursor over media_item.id (not a reference) |
| `next_batch` | timestamp with time zone | not null | `now()` |  |

- **Primary key:** `(library_id)`
- **Foreign key:** `library_id` → `library(id)` ON DELETE CASCADE
- **Index** `library_maintenance_due`: `(next_batch, library_id) WHERE (artwork OR cast_members OR ratings OR missing_episodes)`

### 2.3 SMB servers

Saved SMB credentials and the identity proof of a library root on a share.

#### `smb_server`

**Kind:** Table · **Rows:** 0 · **Size:** 32 kB · **Defined:** `migrations/0004_smb_servers.sql:4`

Saved SMB share with encrypted password.

- **Writers:** `smb/saved.rs` (`create`, `change`, `remove`) and `http/admin/smb.rs` (`create`, `change`, `remove`). The two modules hold near-identical SQL.
- **Readers:** `smb/server.rs` (`find`, `load`), `smb/saved.rs` (`list`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null | `gen_random_uuid()` |  |
| `name` | text | not null |  |  |
| `host` | text | not null |  |  |
| `port` | integer | not null | `445` |  |
| `share` | text | not null |  |  |
| `username` | text | null |  |  |
| `password_ciphertext` | bytea | null |  |  |
| `password_nonce` | bytea | null |  |  |
| `created_at` | timestamp with time zone | not null | `now()` |  |
| `updated_at` | timestamp with time zone | not null | `now()` |  |

- **Primary key:** `(id)`
- **Unique:** `(name)` (smb_server_name_key)
- **Check:** `(((password_ciphertext IS NULL) = (password_nonce IS NULL)))`
- **Check:** `(((username IS NOT NULL) OR (password_ciphertext IS NULL)))`
- **Check:** `(((length(host) >= 1) AND (length(host) <= 253)))`
- **Check:** `(((length(name) >= 1) AND (length(name) <= 100)))`
- **Check:** `((length(password_nonce) = 12))`
- **Check:** `(((port >= 1) AND (port <= 65535)))`
- **Check:** `(((length(share) >= 1) AND (length(share) <= 255)))`
- **Check:** `(((length(username) >= 1) AND (length(username) <= 256)))`
- **Referenced by:** `library.smb_server_id` (RESTRICT)
- **Index** `smb_server_share`: `unique (host, port, lower(share))`

#### `library_smb_proof`

**Kind:** Table · **Rows:** 0 · **Size:** 16 kB · **Defined:** `migrations/0003_library_review.sql:3`

Hash of the share identity seen when the library root was first walked. It detects a changed share behind the same URL.

- **Writers:** `library/bootstrap.rs` (`save_identity`, `stage_branches`), `http/admin/libraries.rs` (`configure` deletes it).
- **Readers:** `library/bootstrap.rs`, `library/deferred.rs` (`check_processing_root`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `library_id` | uuid | not null |  |  |
| `identity_hash` | bytea | not null |  |  |

- **Primary key:** `(library_id)`
- **Foreign key:** `library_id` → `library(id)` ON DELETE CASCADE

### 2.4 Catalog items and hierarchy

The published catalog. `media_item` is the tree of titles. `media_source` maps items to files.

#### `media_item`

**Kind:** Table · **Rows:** 9,276 · **Size:** 8224 kB · **Defined:** `migrations/0001_heya.sql:157`

The published catalog tree: movie, tv, anime, season, episode, artist, album, track, book, audiobook. Unpublished rows stay with `available=false`.

- **Writers:** `library/catalog.rs` (`publish` upserts and marks missing rows unavailable), `http/admin/libraries.rs` (`configure` marks all unavailable).
- **Readers:** Almost every read path: `http/client*.rs`, `http/playback/*`, `http/profile/media.rs`, `metadata/*`, `sonic_source`, review views, browse triggers.
- **Kept in sync by:** Triggers `browse_insert`, `browse_update` and `profile_catalog_delete` refresh `browse_item` and bump `library.visibility_revision`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null |  |  |
| `library_id` | uuid | not null |  | → library.id (FK) |
| `key` | text | not null |  | stable natural key inside the library |
| `kind` | text | not null |  |  |
| `parent_id` | uuid | null |  | → media_item.id (FK, deferred) |
| `title` | text | not null |  |  |
| `creator` | text | null |  |  |
| `year` | integer | null |  |  |
| `disc` | integer | null |  |  |
| `number` | integer | null |  |  |
| `ids` | jsonb | not null |  | jsonb map of external ids (see section 3) |
| `available` | boolean | not null | `true` | soft-delete flag |
| `absolute` | integer | null |  | absolute episode number (anime) |

- **Primary key:** `(id)`
- **Unique:** `(library_id, key)` (media_item_library_id_key_key)
- **Foreign key:** `library_id` → `library(id)` ON DELETE CASCADE
- **Foreign key:** `parent_id` → `media_item(id)` ON DELETE NO ACTION DEFERRABLE INITIALLY DEFERRED
- **Referenced by:** `browse_item.id` (CASCADE), `library_review_decision.item_id` (CASCADE), `library_review_event.item_id` (CASCADE), `media_item.parent_id` (NO ACTION), `media_progress.item_id` (CASCADE), `media_source.item_id` (CASCADE), `metadata_hierarchy_job.scope_id` (CASCADE), `skip_marker.season_id` (CASCADE)
- **Index** `library_maintenance_page`: `(library_id, id) WHERE available`
- **Index** `library_review_titles`: `(library_id, kind, lower(title), year, id) WHERE available`
- **Index** `media_binding`: `(((id)))`
- **Index** `media_parent`: `(parent_id) WHERE available`
- **Index** `media_siblings`: `(library_id, parent_id, number, title) WHERE available`
- **Index** `metadata_hierarchy_children`: `(parent_id, id) WHERE (available AND (kind = ANY (ARRAY['season', 'episode', 'album', 'track'])))`
- **Trigger** `browse_insert`: `AFTER INSERT REFERENCING NEW TABLE AS published FOR EACH STATEMENT EXECUTE FUNCTION browse_publish()`
- **Trigger** `browse_update`: `AFTER UPDATE REFERENCING OLD TABLE AS previous NEW TABLE AS published FOR EACH STATEMENT EXECUTE FUNCTION browse_catalog_changed()`
- **Trigger** `profile_catalog_delete`: `AFTER DELETE REFERENCING OLD TABLE AS removed FOR EACH STATEMENT EXECUTE FUNCTION profile_catalog_deleted()`

#### `media_source`

**Kind:** Table · **Rows:** 23,904 · **Size:** 3856 kB · **Defined:** `migrations/0001_heya.sql:174`

Maps a catalog item to its files. `position` orders multi-part sources.

- **Writers:** `library/catalog.rs` (`publish` rebuilds all rows of a library through a temporary `current_source` table).
- **Readers:** `http/client/*`, `http/playback/*`, `sonic_source`, `library_review_queue`, browse triggers.
- **Kept in sync by:** Statement triggers `browse_source_insert`, `browse_source_update` and `browse_source_delete` refresh browse quality facts and bump `library.visibility_revision` for audiobooks.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `item_id` | uuid | not null |  | → media_item.id (FK) |
| `file_id` | uuid | not null |  | → library_file.id (FK) |
| `position` | integer | not null |  |  |

- **Primary key:** `(item_id, file_id)`
- **Foreign key:** `file_id` → `library_file(id)` ON DELETE CASCADE
- **Foreign key:** `item_id` → `media_item(id)` ON DELETE CASCADE
- **Index** `media_source_file`: `(file_id)`
- **Trigger** `browse_source_delete`: `AFTER DELETE REFERENCING OLD TABLE AS old_sources FOR EACH STATEMENT EXECUTE FUNCTION browse_source_changed()`
- **Trigger** `browse_source_insert`: `AFTER INSERT REFERENCING NEW TABLE AS new_sources FOR EACH STATEMENT EXECUTE FUNCTION browse_source_changed()`
- **Trigger** `browse_source_update`: `AFTER UPDATE REFERENCING OLD TABLE AS old_sources NEW TABLE AS new_sources FOR EACH STATEMENT EXECUTE FUNCTION browse_source_changed()`

### 2.5 Metadata bindings and snapshots

Lookups against Heya Metadata, the cached entity documents and the derived display and hierarchy data. Binding rows use text `local_id` and external entity ids, so none of them cascade from `library`.

#### `metadata_item`

**Kind:** Table · **Rows:** 7,803 · **Size:** 7024 kB · **Defined:** `migrations/0001_heya.sql:22`

One lookup binding per local item: the evidence sent to Heya Metadata, the match state and the bound entity. Also holds local title edits.

- **Writers:** `metadata/items.rs` (`enqueue_library`, `enqueue`, `select_in`, `apply`, `check_series`, `submit`), `metadata/recovery.rs`, `metadata/snapshots.rs` (`activate`, `retire`), `metadata/hierarchy.rs` (`save` child bindings), `http/admin/metadata.rs` (`decide`, `retry`), `metadata.rs` (CLI `local_edits`), `library/remove.rs` (delete).
- **Readers:** `http/client.rs` (`visible!` title edits), `http/client/display.rs`, `http/client/artwork/*`, `http/playback/tracks/discovery.rs`, `http/admin/metadata.rs`, `library/sidecar.rs`, metadata workers, five views.
- **Kept in sync by:** Triggers `browse_bound`, `browse_match`, `browse_match_state`, `browse_unbound` refresh `browse_item`. `library_review_archive` and `metadata_replaced` fire on `intent` change.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `local_id` | text | not null |  | media_item.id as text for library items; any text for CLI lookups (no FK) |
| `intent` | uuid | not null |  | lookup generation key; copied into `payload.key` |
| `original` | jsonb | not null |  | jsonb lookup evidence as built locally |
| `payload` | jsonb | not null |  | jsonb: `original` plus `key` |
| `state` | text | not null |  | lookup state machine |
| `request_id` | uuid | null |  | Heya Metadata request id (external) |
| `outcome` | jsonb | null |  | jsonb last response from Heya Metadata |
| `error_code` | text | null |  |  |
| `attempts` | integer | not null | `0` |  |
| `due` | timestamp with time zone | not null | `now()` |  |
| `entity_id` | uuid | null |  | → metadata_snapshot(entity_id, language) (no FK) |
| `language` | text | null |  | with entity_id → metadata_snapshot (no FK) |
| `local_edits` | jsonb | not null | `'{}'` | jsonb user overrides |
| `identity_rechecks` | smallint | not null | `0` |  |

- **Primary key:** `(local_id)`
- **Unique:** `(intent)` (metadata_item_intent_key)
- **Check:** `(((entity_id IS NULL) = (language IS NULL)))`
- **Check:** `(((identity_rechecks >= 0) AND (identity_rechecks <= 2)))`
- **Check:** `(((length(local_id) >= 1) AND (length(local_id) <= 512)))`
- **Check:** `((state = ANY (ARRAY['queued', 'pending', 'ready', 'needs_selection', 'no_match', 'failed', 'deleted'])))`
- **Referenced by:** `metadata_replacement.local_id` (CASCADE)
- **Index** `metadata_binding`: `(entity_id, language) WHERE (entity_id IS NOT NULL)`
- **Index** `metadata_conflict_due`: `(due) WHERE ((state = 'failed') AND (error_code = 'identity_conflict') AND (identity_rechecks < 2))`
- **Index** `metadata_item_pending`: `(request_id) WHERE (state = 'pending')`
- **Index** `metadata_item_queue`: `(due) WHERE (state = 'queued')`
- **Index** `metadata_item_request`: `(request_id) WHERE (request_id IS NOT NULL)`
- **Index** `metadata_pending_due`: `(due) WHERE (state = 'pending')`
- **Index** `metadata_recovery_due`: `(due, intent) WHERE (state = 'failed')`
- **Trigger** `browse_bound`: `AFTER INSERT FOR EACH ROW WHEN (((new.entity_id IS NOT NULL) OR (new.local_edits <> '{}') OR (new.state = ANY (ARRAY['no_match', 'needs_selection'])))) EXECUTE FUNCTION browse_binding()`
- **Trigger** `browse_match`: `AFTER UPDATE OF entity_id, language, local_edits FOR EACH ROW WHEN ((((old.entity_id IS DISTINCT FROM new.entity_id) OR (old.language IS DISTINCT FROM new.language)) OR (old.local_edits IS DISTINCT FROM new.local_edits))) EXECUTE FUNCTION browse_binding()`
- **Trigger** `browse_match_state`: `AFTER UPDATE OF state FOR EACH ROW WHEN (((old.state IS DISTINCT FROM new.state) AND (NOT (((old.entity_id IS DISTINCT FROM new.entity_id) OR (old.language IS DISTINCT FROM new.language)) OR (old.local_edits IS DISTINCT FROM new.local_edits))))) EXECUTE FUNCTION browse_binding()`
- **Trigger** `browse_unbound`: `AFTER DELETE FOR EACH ROW WHEN (((old.entity_id IS NOT NULL) OR (old.local_edits <> '{}') OR (old.state = ANY (ARRAY['no_match', 'needs_selection'])))) EXECUTE FUNCTION browse_binding()`
- **Trigger** `library_review_archive`: `BEFORE UPDATE OF intent FOR EACH ROW WHEN (((old.intent <> new.intent) AND (old.outcome ? 'candidates'))) EXECUTE FUNCTION library_review_archive()`
- **Trigger** `metadata_replaced`: `AFTER UPDATE OF intent FOR EACH ROW WHEN ((new.intent <> old.intent)) EXECUTE FUNCTION metadata_detach_replacement()`

#### `metadata_replacement`

**Kind:** Table · **Rows:** 0 · **Size:** 24 kB · **Defined:** `migrations/0002_metadata_recovery.sql:52`

A staged rebind: the entity that replaces the current one once its snapshot is ready.

- **Writers:** `metadata/snapshots.rs` (`stage`, `activate`, `retire`). Trigger `metadata_replaced` deletes it when `metadata_item.intent` changes.
- **Readers:** `metadata/snapshots.rs`, `metadata/sync.rs`, `library/sidecar.rs`, view `metadata_target`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `local_id` | text | not null |  | → metadata_item.local_id (FK) |
| `intent` | uuid | not null |  |  |
| `entity_id` | uuid | not null |  | → metadata_snapshot (no FK) |
| `language` | text | not null |  |  |

- **Primary key:** `(local_id)`
- **Foreign key:** `local_id` → `metadata_item(local_id)` ON DELETE CASCADE
- **Index** `metadata_replacement_target`: `(entity_id, language)`

#### `metadata_snapshot`

**Kind:** Table · **Rows:** 7,648 · **Size:** 35 MB · **Defined:** `migrations/0001_heya.sql:42`

Cached entity document from Heya Metadata per (entity, language), with refresh scheduling.

- **Writers:** `metadata/snapshots.rs` (`schedule`, `refresh`, `failed`, `retire`, `recheck`, `reconcile`), `metadata/hierarchy.rs` (`save`, `tick`), `metadata/display_links.rs` (`tick`), `scheduler/tasks.rs` (`library_maintenance`), `library/remove.rs`.
- **Readers:** `http/client.rs` (`detail`), `http/client/display.rs`, `http/client/artwork/*`, `http/playback/tracks/discovery.rs`, `http/admin/metadata.rs`, `library/sidecar.rs`, `metadata/*`, views `browse_source`, `metadata_display_binding`, `metadata_hierarchy_parent`, `library_review_queue`.
- **Kept in sync by:** Trigger `browse_snapshot_refresh` refreshes `browse_item`. `metadata_end_receipt` resets `receipt_polls`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `entity_id` | uuid | not null |  | Heya Metadata entity id (external) |
| `language` | text | not null |  |  |
| `actual_language` | text | null |  |  |
| `revision` | bigint | null |  |  |
| `edition` | jsonb | null |  | jsonb entity document (see section 3) |
| `etag` | text | null |  |  |
| `wanted` | boolean | not null | `true` | refresh requested |
| `reset_revision` | boolean | not null | `false` | upstream asked for a full reset |
| `due` | timestamp with time zone | not null | `now()` |  |
| `attempts` | integer | not null | `0` |  |
| `error_code` | text | null |  |  |
| `checked_at` | timestamp with time zone | null |  |  |
| `pending_request` | uuid | null |  | Heya Metadata request id (external) |
| `receipt_polls` | integer | not null | `0` |  |

- **Primary key:** `(entity_id, language)`
- **Referenced by:** `metadata_display_link.entity_id+language` (CASCADE)
- **Index** `metadata_refresh`: `(due) WHERE wanted`
- **Index** `snapshot_age`: `(checked_at NULLS FIRST, entity_id, language) WHERE ((NOT wanted) AND (error_code IS NULL))`
- **Trigger** `browse_snapshot_refresh`: `AFTER INSERT OR DELETE OR UPDATE OF edition, actual_language, revision, reset_revision FOR EACH ROW EXECUTE FUNCTION browse_snapshot()`
- **Trigger** `metadata_end_receipt`: `BEFORE UPDATE OF pending_request FOR EACH ROW EXECUTE FUNCTION metadata_reset_polls()`

#### `metadata_display_link`

**Kind:** Table · **Rows:** 885 · **Size:** 10 MB · **Defined:** `migrations/0001_heya.sql:432`

Formatted cast, crew, studios, collection, related titles and sites for one bound snapshot revision.

- **Writers:** `metadata/display_links.rs` (`queue`, `published`, `tick`).
- **Readers:** `metadata/display_links.rs` (`display_links` for detail pages), views `browse_source` and `visible_credit`.
- **Kept in sync by:** Triggers `refresh_credits` rebuild `browse_credit`. `browse_details_ready` and `browse_details_changed` refresh `browse_item`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `entity_id` | uuid | not null |  |  |
| `language` | text | not null |  |  |
| `actual_language` | text | not null |  |  |
| `revision` | bigint | not null |  |  |
| `generation` | uuid | not null | `gen_random_uuid()` | work token |
| `details` | jsonb | null |  | jsonb display links (see section 3) |
| `due` | timestamp with time zone | null | `now()` | next attempt; NULL when done |
| `attempts` | integer | not null | `0` |  |
| `error_code` | text | null |  |  |

- **Primary key:** `(entity_id, language)`
- **Check:** `(((jsonb_typeof(details) = 'object') AND (octet_length((details)) <= 262144)))`
- **Check:** `((revision > 0))`
- **Foreign key:** `entity_id, language` → `metadata_snapshot(entity_id, language)` ON DELETE CASCADE
- **Referenced by:** `browse_credit.entity_id+language` (CASCADE)
- **Index** `metadata_display_link_due`: `(due, entity_id, language) WHERE (due IS NOT NULL)`
- **Trigger** `browse_details_changed`: `AFTER UPDATE OF details, revision, actual_language FOR EACH ROW WHEN ((((new.details IS DISTINCT FROM old.details) OR (new.revision IS DISTINCT FROM old.revision)) OR (new.actual_language IS DISTINCT FROM old.actual_language))) EXECUTE FUNCTION browse_details_changed()`
- **Trigger** `browse_details_ready`: `AFTER INSERT OR DELETE FOR EACH ROW EXECUTE FUNCTION browse_details_changed()`
- **Trigger** `refresh_credits`: `AFTER INSERT OR UPDATE OF details FOR EACH ROW EXECUTE FUNCTION refresh_browse_credits()`

#### `metadata_hierarchy_job`

**Kind:** Table · **Rows:** 713 · **Size:** 552 kB · **Defined:** `migrations/0001_heya.sql:375`

Work item that maps a parent's child entities (seasons, episodes, albums, tracks) onto local children.

- **Writers:** `metadata/hierarchy.rs` (`backfill`, `queue`, `tick`), `http/admin/metadata.rs` (`decide`, `retry`), `scheduler/tasks.rs` (`library_maintenance`).
- **Readers:** `metadata/hierarchy.rs`, `http/admin/metadata.rs` (`read`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `scope_id` | uuid | not null |  | → media_item.id (FK) |
| `generation` | uuid | not null | `gen_random_uuid()` |  |
| `after_id` | uuid | null |  | paging cursor over child media_item.id (not a reference) |
| `links` | jsonb | null |  | jsonb page of child links from Heya Metadata (transient; see section 3) |
| `due` | timestamp with time zone | null | `now()` |  |
| `attempts` | integer | not null | `0` |  |
| `error_code` | text | null |  |  |

- **Primary key:** `(scope_id)`
- **Foreign key:** `scope_id` → `media_item(id)` ON DELETE CASCADE
- **Referenced by:** `metadata_changed_scope.scope_id` (CASCADE), `metadata_hierarchy_source.scope_id` (CASCADE)
- **Index** `metadata_hierarchy_due`: `(due, scope_id) WHERE (due IS NOT NULL)`

#### `metadata_hierarchy_source`

**Kind:** Table · **Rows:** 1 · **Size:** 40 kB · **Defined:** `migrations/0002_metadata_recovery.sql:39`

Which upstream entities a hierarchy job read. A change to one of them requeues the scope.

- **Writers:** `metadata/hierarchy.rs` (`tick`).
- **Readers:** `metadata/hierarchy.rs` (`changed_sources`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `scope_id` | uuid | not null |  | → metadata_hierarchy_job (FK) |
| `entity_id` | uuid | not null |  | Heya Metadata entity id; matches metadata_snapshot.entity_id (no FK) |

- **Primary key:** `(scope_id, entity_id)`
- **Foreign key:** `scope_id` → `metadata_hierarchy_job(scope_id)` ON DELETE CASCADE
- **Index** `metadata_hierarchy_source_change`: `(entity_id)`

#### `metadata_changed_scope`

**Kind:** Table · **Rows:** 0 · **Size:** 8192 bytes · **Defined:** `migrations/0002_metadata_recovery.sql:47`

Queue of hierarchy scopes to reconcile after upstream changes.

- **Writers:** `metadata/hierarchy.rs` (`changed_sources`, `reconcile_scopes`).
- **Readers:** `metadata/hierarchy.rs` (`reconcile_scopes`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `scope_id` | uuid | not null |  |  |

- **Primary key:** `(scope_id)`
- **Foreign key:** `scope_id` → `metadata_hierarchy_job(scope_id)` ON DELETE CASCADE

#### `metadata_recovery`

**Kind:** Table · **Rows:** 1 · **Size:** 32 kB · **Defined:** `migrations/0002_metadata_recovery.sql:24`

Singleton cursor for recovering after an upstream stream reset.

- **Writers:** `metadata/sync.rs` (`changes`), `metadata/snapshots.rs` (`reconcile`), `metadata/hierarchy.rs` (`reconcile_scopes`). Seeded by the migration.
- **Readers:** Same modules.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `singleton` | boolean | not null | `true` |  |
| `stream_id` | uuid | null |  | Heya Metadata stream id (external) |
| `head` | bigint | null |  |  |
| `reset_revision` | boolean | not null | `false` |  |
| `after_id` | uuid | null |  | cursor over metadata_snapshot.entity_id |
| `after_language` | text | null |  |  |
| `scope_after` | uuid | null |  | cursor over media_item.id |
| `scopes_initialized` | boolean | not null | `false` |  |

- **Primary key:** `(singleton)`
- **Check:** `(((after_id IS NULL) = (after_language IS NULL)))`
- **Check:** `(((stream_id IS NULL) = (head IS NULL)))`
- **Check:** `(singleton)`

#### `metadata_sync`

**Kind:** Table · **Rows:** 1 · **Size:** 32 kB · **Defined:** `migrations/0001_heya.sql:59`

Singleton state of the Heya Metadata change feeds and the last activity summary.

- **Writers:** `metadata/sync.rs` (`recover_pending`, `completions`, `changes`, `tick`, `consume`), `metadata/snapshots.rs` (`reconcile`). Seeded by the migration.
- **Readers:** `metadata/sync.rs`, `http/admin/dashboard.rs` (`overview`), `http/admin/metadata.rs` (`read`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `singleton` | boolean | not null | `true` |  |
| `origin` | text | null |  |  |
| `private_id` | uuid | null |  | Heya Metadata stream id (external) |
| `private_after` | bigint | not null | `0` |  |
| `catalog_id` | uuid | null |  | Heya Metadata stream id (external) |
| `catalog_after` | bigint | not null | `0` |  |
| `next_poll` | timestamp with time zone | not null | `now()` |  |
| `last_sync_at` | timestamp with time zone | null |  |  |
| `last_error_at` | timestamp with time zone | null |  |  |
| `last_activity_at` | timestamp with time zone | null |  |  |
| `last_activity` | jsonb | null |  | jsonb counters of the last sync pass (see section 3) |

- **Primary key:** `(singleton)`
- **Check:** `(singleton)`

#### `metadata_target`

**Kind:** View · **Defined:** `migrations/0002_metadata_recovery.sql:60`

The entity each binding should show: the staged replacement if present, otherwise the bound entity.

- **Readers:** `http/admin/metadata.rs`, `metadata/hierarchy.rs`, `metadata/snapshots.rs`, `scheduler/tasks.rs`, view `library_review_queue`.
- **Definition:** `metadata_item LEFT JOIN metadata_replacement USING (local_id, intent)`; `coalesce(r.entity_id, m.entity_id)`. No JSON.

**Columns:** `local_id` text, `entity_id` uuid, `language` text, `state` text

#### `metadata_display_binding`

**Kind:** View · **Defined:** `migrations/0001_heya.sql:847`

Available items whose binding is ready and whose snapshot kind matches the item kind.

- **Readers:** `metadata/display_links.rs`, view `visible_credit`.
- **Definition:** `media_item ⋈ library ⋈ metadata_item (local_id = id::text) ⋈ metadata_snapshot`. Reads JSON `edition #>> '{record,detail,kind}'`.

**Columns:** `id` uuid, `library_id` uuid, `enrich` boolean, `entity_id` uuid, `language` text, `actual_language` text, `revision` bigint

#### `metadata_hierarchy_parent`

**Kind:** View · **Defined:** `migrations/0001_heya.sql:696`, replaced in `migrations/0003_library_review.sql:63`

Parents (tv, anime, season, artist, album) that can drive a hierarchy job, with their bound record.

- **Readers:** `metadata/hierarchy.rs`, `http/admin/metadata.rs` (`retry`), `scheduler/tasks.rs`.
- **Definition:** `media_item ⋈ library ⋈ library_review_decision ⋈ metadata_item (local_id = id::text) ⋈ metadata_snapshot`. Reads `edition -> 'record'`.

**Columns:** `scope_id` uuid, `library_id` uuid, `kind` text, `number` integer, `ids` jsonb, `binding_id` text, `entity_id` uuid, `language` text, `record` jsonb

#### `metadata_hierarchy_child`

**Kind:** View · **Defined:** `migrations/0001_heya.sql:711`, replaced in `migrations/0003_library_review.sql:77`

Children (season, episode, track, album) that a hierarchy job may bind, with absolute-order numbering applied.

- **Readers:** `metadata/hierarchy.rs`, `http/admin/metadata.rs` (`retry`), `scheduler/tasks.rs`.
- **Definition:** `media_item ⋈ metadata_item (local_id = id::text) ⋈ library_review_decision`. Compares jsonb `local_edits = '{}'` and `payload - 'key' = original`.

**Columns:** `id` uuid, `parent_id` uuid, `kind` text, `title` text, `creator` text, `year` integer, `disc` integer, `number` integer, `absolute` integer

### 2.6 Browse read models

Denormalized rows for browse, filter, sort and search. Database triggers keep them in sync. No application code writes them.

#### `browse_item`

**Kind:** Table (denormalized read model) · **Rows:** 9,252 · **Size:** 29 MB · **Defined:** `migrations/0001_heya.sql:339`

One row per available `media_item` with resolved title, sort key, ratings, genres, studios, collection and file quality facts.

- **Writers:** Only the database functions `browse_refresh` (from view `browse_source`) and `browse_refresh_sources` (from `library_file.probe` via `browse_probe_facts`).
- **Readers:** `http/client/browse*.rs`, `http/client/progress.rs`, `http/bulk.rs`, `http/events.rs`, `http/client/browse/*.sql`.
- **Kept in sync by:** Triggers on `media_item`, `media_source`, `library_file`, `metadata_item`, `metadata_snapshot` and `metadata_display_link`. See section 5.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null |  | → media_item.id (FK) |
| `library_id` | uuid | not null |  | copy of media_item.library_id (no FK) |
| `kind` | text | not null |  |  |
| `parent_id` | uuid | null |  | copy of media_item.parent_id (no FK) |
| `title` | text | not null |  |  |
| `year` | integer | null |  |  |
| `rating` | real | null |  |  |
| `genres` | text[] | not null |  |  |
| `terms` | text | not null |  | folded search text |
| `added_at` | timestamp with time zone | not null | `now()` |  |
| `changed_at` | timestamp with time zone | not null | `now()` |  |
| `sort_title` | text | not null | `''` |  |
| `release_date` | text | null |  | text date, `YYYY[-MM[-DD]]` |
| `critic_rating` | real | null |  |  |
| `audience_rating` | real | null |  |  |
| `content_rating` | text | null |  |  |
| `countries` | text[] | not null | `'{}'[]` |  |
| `studios` | text[] | not null | `'{}'[]` |  |
| `collection_id` | text | null |  | Heya Metadata collection id as text (external) |
| `collection_name` | text | null |  |  |
| `credit_entity` | uuid | null |  | → metadata_display_link(entity_id, language) (no FK) |
| `credit_language` | text | null |  | see credit_entity |
| `unmatched` | boolean | not null | `false` |  |
| `runtime_ms` | bigint | null |  |  |
| `duration_ms` | bigint | null |  |  |
| `resolution` | bigint | null |  |  |
| `bitrate` | bigint | null |  |  |
| `uhd` | boolean | not null | `false` |  |
| `hdr` | boolean | not null | `false` |  |
| `dolby_vision` | boolean | not null | `false` |  |
| `hdr10_plus` | boolean | not null | `false` |  |
| `atmos` | boolean | not null | `false` |  |
| `duplicates` | boolean | not null | `false` |  |

- **Primary key:** `(id)`
- **Foreign key:** `id` → `media_item(id)` ON DELETE CASCADE
- **Index** `browse_changed`: `(library_id, changed_at DESC)`
- **Index** `browse_child`: `(parent_id, kind, id)`
- **Index** `browse_facet_credit`: `(library_id, kind, credit_entity, credit_language) WHERE (credit_entity IS NOT NULL)`
- **Index** `browse_filter_atmos`: `(library_id, kind, id) WHERE atmos`
- **Index** `browse_filter_collection`: `(library_id, kind, collection_id) WHERE (collection_id IS NOT NULL)`
- **Index** `browse_filter_country`: `gin (countries) WHERE (cardinality(countries) > 0)`
- **Index** `browse_filter_dolby_vision`: `(library_id, kind, id) WHERE dolby_vision`
- **Index** `browse_filter_duplicates`: `(library_id, kind, id) WHERE duplicates`
- **Index** `browse_filter_genre`: `gin (genres)`
- **Index** `browse_filter_hdr`: `(library_id, kind, id) WHERE hdr`
- **Index** `browse_filter_hdr10_plus`: `(library_id, kind, id) WHERE hdr10_plus`
- **Index** `browse_filter_studio`: `gin (studios) WHERE (cardinality(studios) > 0)`
- **Index** `browse_filter_uhd`: `(library_id, kind, id) WHERE uhd`
- **Index** `browse_filter_unmatched`: `(library_id, kind, id) WHERE unmatched`
- **Index** `browse_group`: `(library_id, kind, id)`
- **Index** `browse_name`: `(kind, lower(title), id)`
- **Index** `browse_recent`: `(kind, added_at DESC, year DESC NULLS LAST, id)`
- **Index** `browse_score`: `(rating DESC NULLS LAST, id) WHERE (rating IS NOT NULL)`
- **Index** `browse_sort_added`: `(library_id, kind, added_at DESC, id DESC)`
- **Index** `browse_sort_audience`: `(library_id, kind, audience_rating DESC NULLS LAST, id DESC) WHERE (audience_rating IS NOT NULL)`
- **Index** `browse_sort_bitrate`: `(library_id, kind, bitrate DESC NULLS LAST, id DESC) WHERE (bitrate IS NOT NULL)`
- **Index** `browse_sort_cert`: `(library_id, kind, content_rating, id) WHERE (content_rating IS NOT NULL)`
- **Index** `browse_sort_critic`: `(library_id, kind, critic_rating DESC NULLS LAST, id DESC) WHERE (critic_rating IS NOT NULL)`
- **Index** `browse_sort_decade`: `(library_id, kind, (((year / 10) * 10)))`
- **Index** `browse_sort_duration`: `(library_id, kind, COALESCE(duration_ms, runtime_ms) DESC NULLS LAST, id DESC) WHERE ((duration_ms IS NOT NULL) OR (runtime_ms IS NOT NULL))`
- **Index** `browse_sort_name`: `(library_id, kind, sort_title, id)`
- **Index** `browse_sort_rating`: `(library_id, kind, rating DESC NULLS LAST, id DESC) WHERE (rating IS NOT NULL)`
- **Index** `browse_sort_release`: `(library_id, kind, release_date DESC NULLS LAST, id DESC) WHERE (release_date IS NOT NULL)`
- **Index** `browse_sort_resolution`: `(library_id, kind, resolution DESC NULLS LAST, id DESC) WHERE (resolution IS NOT NULL)`
- **Index** `browse_sort_year`: `(library_id, kind, year DESC NULLS LAST, id DESC)`
- **Index** `browse_terms`: `gin (terms gin_trgm_ops)`
- **Index** `browse_year`: `(kind, year DESC NULLS LAST, id)`

#### `browse_credit`

**Kind:** Table (denormalized read model) · **Rows:** 60,241 · **Size:** 34 MB · **Defined:** `migrations/0001_heya.sql:448`

One row per cast or crew credit of a display link, for people search and credit filters.

- **Writers:** Only trigger function `refresh_browse_credits` (via `browse_credits(details)`).
- **Readers:** `http/client/browse.rs` (facets and filters), `http/client/browse/search.rs` (`people`), `http/client/browse/detail.rs`, view `visible_credit`.
- **Kept in sync by:** Trigger `refresh_credits` on `metadata_display_link` INSERT or UPDATE OF `details`. Rows cascade when the link is deleted.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `entity_id` | uuid | not null |  |  |
| `language` | text | not null |  |  |
| `person` | text | not null |  | Heya Metadata person id as text (external; no people table) |
| `name` | text | not null |  |  |
| `terms` | text | not null |  |  |
| `credit` | jsonb | not null |  | jsonb copy of the cast or crew element |
| `department` | text | not null |  | `cast` or `crew` |

- **Foreign key:** `entity_id, language` → `metadata_display_link(entity_id, language)` ON DELETE CASCADE
- **Index** `browse_credit_id`: `(person)`
- **Index** `browse_credit_name`: `gin (terms gin_trgm_ops)`
- **Index** `browse_credit_parent`: `(entity_id, language)`
- **Index** `browse_filter_credit`: `(person, browse_role(department, credit), entity_id, language)`

There is no primary key. A `DELETE` then `INSERT` replaces all credits of a link on each change.

#### `browse_source`

**Kind:** View (source of a trigger-maintained table) · **Defined:** `migrations/0001_heya.sql:907`

Computes the metadata-derived columns of `browse_item` for available items.

- **Readers:** Only `browse_refresh`.
- **Definition:** `media_item ⋈ metadata_item (local_id = id::text) ⋈ metadata_snapshot ⋈ metadata_display_link`. Reads `local_edits ->> title|sort_title|content_rating`, `local_edits -> genres`, `edition -> record` (`title`, `date`, `original_title`, `aliases`, `sort_title`, `genres`, `ratings[]`), `edition #> {record,detail,data}` (`countries`, `runtime`, `runtimes[0]`, `releases[]`, `certifications`) and `details` (`studios`, `collection.id`, `collection.label`).

**Columns:** `id` uuid, `library_id` uuid, `kind` text, `parent_id` uuid, `title` text, `year` integer, `rating` real, `genres` text[], `terms` text, `sort_title` text, `release_date` text, `critic_rating` real, `audience_rating` real, `content_rating` text, `countries` text[], `studios` text[], `collection_id` text, `collection_name` text, `credit_entity` uuid, `credit_language` text, `unmatched` boolean, `runtime_ms` bigint

#### `visible_credit`

**Kind:** View · **Defined:** `migrations/0001_heya.sql:873`

Credits of items whose current display link is ready.

- **Readers:** `http/client/browse.rs` (`browse`, `Page.person`).
- **Definition:** `metadata_display_binding ⋈ metadata_display_link ⋈ browse_credit`. Returns the jsonb `credit`.

**Columns:** `library_id` uuid, `item_id` uuid, `person` text, `name` text, `terms` text, `credit` jsonb, `department` text

### 2.7 Profile and sync

Per-account state that clients synchronize: profile sections, progress and undo receipts.

#### `profile_revision`

**Kind:** Table · **Rows:** 3 · **Size:** 64 kB · **Defined:** `migrations/0001_heya.sql:385`

Revision counter per account and profile section. It is the parent row of `profile_entry`.

- **Writers:** `http/profile.rs` (`lock_revision`, `bump_revision`).
- **Readers:** `http/profile.rs`, `http/profile/changes.rs`, `http/profile/forget.rs`, `http/events.rs`, `http/client/browse.rs` (`fingerprint`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `account_id` | uuid | not null |  |  |
| `section` | text | not null |  |  |
| `revision` | bigint | not null | `0` |  |

- **Primary key:** `(account_id, section)`
- **Check:** `((revision >= 0))`
- **Check:** `((section = ANY (ARRAY['preferences', 'saved', 'loved', 'reactions', 'playlists', 'lists', 'book_bookmarks', 'audio_bookmarks', 'subscriptions', 'queue'])))`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE
- **Referenced by:** `profile_entry.account_id+section` (CASCADE)

#### `profile_entry`

**Kind:** Table · **Rows:** 9 · **Size:** 128 kB · **Defined:** `migrations/0001_heya.sql:396`

Generic key-value store for ten profile sections (preferences, saved, loved, reactions, playlists, lists, bookmarks, subscriptions, queue).

- **Writers:** `http/profile.rs` (`change`), `http/profile/ops.rs` (`Store.save`, `Store.collection`, `Store.loved`), `http/profile/forget.rs` (`forget_library`).
- **Readers:** `http/profile*.rs`, `http/client/browse*.rs` (saved, lists, home rows), `http/playback/*` (preferences, queue, autoplay), `http/sonic/mixes.rs`, `http/sonic/search.rs`, `http/events.rs`, view `profile_playable_reference`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `account_id` | uuid | not null |  |  |
| `section` | text | not null |  |  |
| `key` | text | not null |  | a media reference, a reference with `@position`, a preference name or `active` (no FK) |
| `value` | jsonb | not null |  | jsonb; shape depends on section (see section 3) |
| `item_id` | uuid | null |  | → media_item.id, or listen_episode.id for feed bookmarks (no FK) |
| `row_id` | uuid | not null | `gen_random_uuid()` | stable row identity for paging |
| `updated_at` | timestamp with time zone | not null | `now()` |  |
| `loved_ordinal` | smallint | not null | `0` | ordering of loved songs |

- **Primary key:** `(account_id, section, key)`
- **Unique:** `(account_id, section, row_id)` (profile_entry_account_id_section_row_id_key)
- **Check:** `(((length(key) >= 1) AND (length(key) <= 160)))`
- **Check:** `(((loved_ordinal >= 0) AND (loved_ordinal <= 499)))`
- **Foreign key:** `account_id, section` → `profile_revision(account_id, section)` ON DELETE CASCADE
- **Index** `profile_media`: `(account_id, section, item_id) WHERE (item_id IS NOT NULL)`
- **Index** `sonic_search_recent_feedback`: `(account_id, section, updated_at DESC, key) WHERE ((item_id IS NOT NULL) AND (section = ANY (ARRAY['loved', 'reactions'])))`

#### `profile_cursor`

**Kind:** Table · **Rows:** 9 · **Size:** 80 kB · **Defined:** `migrations/0001_heya.sql:559`

Saved sync cursor: the section revisions a client last saw.

- **Writers:** `http/profile/changes.rs` (`store_cursor`, `touch_cursor`).
- **Readers:** `http/profile/changes.rs` (`read_feed`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `account_id` | uuid | not null |  |  |
| `cursor` | uuid | not null | `gen_random_uuid()` |  |
| `version` | smallint | not null |  |  |
| `scope` | text | not null |  | text `<scope>/<session id>` |
| `revisions` | jsonb | not null |  | jsonb map section → revision (see section 3) |
| `expires_at` | timestamp with time zone | not null | `(now() + '7 days')` |  |

- **Primary key:** `(account_id, cursor)`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE
- **Index** `profile_cursor_account_expiry`: `(account_id, expires_at, cursor)`
- **Index** `profile_cursor_expiry`: `(expires_at, account_id, cursor)`
- **Index** `profile_cursor_snapshot`: `unique (account_id, version, scope, revisions)`

The unique index `profile_cursor_snapshot` includes the jsonb column `revisions`.

#### `profile_operation`

**Kind:** Table · **Rows:** 5 · **Size:** 48 kB · **Defined:** `migrations/0001_heya.sql:543`

Idempotency receipts of profile operations.

- **Writers:** `http/profile/ops.rs` (`record`, `prune_receipts`).
- **Readers:** `http/profile/ops.rs` (`record`, `load_song_page`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `account_id` | uuid | not null |  |  |
| `op_id` | uuid | not null |  |  |
| `request_hash` | bytea | not null |  |  |
| `collection_id` | text | null |  | key of the playlist or list that the operation created (uncertain) (no FK) |
| `applied_revision` | bigint | not null |  |  |
| `unchanged` | boolean | not null |  |  |
| `created_at` | timestamp with time zone | not null | `now()` |  |

- **Primary key:** `(account_id, op_id)`
- **Check:** `((applied_revision >= 0))`
- **Check:** `((octet_length(request_hash) = 32))`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE
- **Index** `profile_operation_expiry`: `(created_at, account_id, op_id)`

#### `profile_receipt_pruning`

**Kind:** Table · **Rows:** 1 · **Size:** 24 kB · **Defined:** `migrations/0001_heya.sql:554`

Singleton watermark for receipt pruning. Seeded by the migration.

- **Writers:** `http/profile/ops.rs` (`prune_receipts`).
- **Readers:** `http/profile/ops.rs` (`record`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `singleton` | boolean | not null | `true` |  |
| `issued_before` | timestamp with time zone | not null | `'-infinity'` |  |

- **Primary key:** `(singleton)`
- **Check:** `(singleton)`

#### `media_progress`

**Kind:** Table · **Rows:** 16 · **Size:** 112 kB · **Defined:** `migrations/0001_heya.sql:212`

Playback or reading position per account and catalog item, with play counts and shelf state.

- **Writers:** `http/client/progress/music.rs`, `http/client/progress/video.rs` (`persist`), `http/client/reading.rs` (`Update.persist`), `http/bulk.rs` (mark watched, undo), `http/client/browse.rs` (`set_continue`).
- **Readers:** `http/client.rs` (`visible!`), `http/client/progress.rs`, `http/client/browse*.rs`, `http/profile/history.rs`, `http/sonic/mixes.rs`, `http/client/*.sql`, `http/playback/intent/versions.rs`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `account_id` | uuid | not null |  |  |
| `item_id` | uuid | not null |  | → media_item.id (FK); no index on item_id alone |
| `position` | bigint | not null |  |  |
| `unit` | text | not null |  | `ms`, `page`, `chapter` or `character` |
| `finished` | boolean | not null |  |  |
| `updated_at` | timestamp with time zone | not null | `now()` |  |
| `continue_hidden` | boolean | not null | `false` |  |
| `shelf_changed_at` | timestamp with time zone | not null | `now()` |  |
| `reading_state` | jsonb | not null | `'{}'` | jsonb per-medium state (see section 3) |

- **Primary key:** `(account_id, item_id)`
- **Check:** `(("position" >= 0))`
- **Check:** `((jsonb_typeof(reading_state) = 'object'))`
- **Check:** `((unit = ANY (ARRAY['ms', 'page', 'chapter', 'character'])))`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE
- **Foreign key:** `item_id` → `media_item(id)` ON DELETE CASCADE
- **Index** `listening_progress`: `(account_id, updated_at DESC, item_id DESC) WHERE ((unit = 'ms') AND (("position" > 0) OR finished))`
- **Index** `media_shelf_changed`: `(account_id, shelf_changed_at DESC)`
- **Index** `progress_history`: `(account_id, updated_at DESC)`

#### `progress_undo`

**Kind:** Table · **Rows:** 0 · **Size:** 48 kB · **Defined:** `migrations/0001_heya.sql:586`

Ten-minute undo receipt for bulk progress changes (mark watched or unwatched).

- **Writers:** `http/bulk.rs` (`receipt!`, `restore`), `http/client/reading.rs` (`watched`, `undo`), `library/remove.rs`, `scheduler/tasks.rs` (cleanup).
- **Readers:** `http/bulk.rs` (`restore`), `http/client/reading.rs` (`undo`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `account_id` | uuid | not null |  |  |
| `scope` | text | not null |  |  |
| `target` | uuid | not null |  | media_item.id when scope=`catalog`, listen_podcast.id when scope=`podcast` (no FK) |
| `token` | uuid | not null | `gen_random_uuid()` |  |
| `applied_at` | timestamp with time zone | not null | `now()` |  |
| `entries` | jsonb | not null |  | jsonb array of prior progress rows (see section 3) |

- **Primary key:** `(account_id, scope, target)`
- **Check:** `((jsonb_typeof(entries) = 'array'))`
- **Check:** `((scope = ANY (ARRAY['catalog', 'podcast'])))`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE
- **Index** `progress_undo_age`: `(applied_at)`

#### `profile_playable_reference`

**Kind:** View · **Defined:** `migrations/0001_heya.sql:665`

Flattens every media reference stored in profile JSON to one text row.

- **Readers:** Trigger functions `browse_catalog_changed`, `browse_file_changed` and `browse_source_changed` only.
- **Definition:** `profile_entry CROSS JOIN jsonb_array_elements_text(...)`: `value -> 'items'` (queue), `value -> 'tracks'` (playlists), `value ->> 'item'` (audio_bookmarks), otherwise `key` (loved, reactions).

**Columns:** `account_id` uuid, `section` text, `ref` text

The view omits the `saved`, `lists`, `book_bookmarks` and `subscriptions` sections, and queue fields other than `items`.

### 2.8 Listen: podcasts and radio

Per-account podcast feeds, their episodes and radio stations. These are separate from library media.

#### `listen_podcast`

**Kind:** Table · **Rows:** 0 · **Size:** 32 kB · **Defined:** `migrations/0001_heya.sql:504`

A podcast feed that one account follows.

- **Writers:** `http/listen/store.rs` (`save_podcast`, `subscription`, `remove_podcast`). Trigger `profile_episode_delete` bumps `visibility_revision`.
- **Readers:** `http/listen/store.rs`, `http/bulk.rs`, `http/events.rs`, `http/profile/media.rs`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null | `gen_random_uuid()` |  |
| `account_id` | uuid | not null |  |  |
| `feed_url` | text | not null |  |  |
| `title` | text | not null |  |  |
| `publisher` | text | not null |  |  |
| `summary` | text | not null |  |  |
| `image_url` | text | null |  |  |
| `language` | text | null |  |  |
| `subscribed` | boolean | not null | `true` |  |
| `fetched_at` | timestamp with time zone | not null | `now()` |  |
| `visibility_revision` | bigint | not null | `0` |  |

- **Primary key:** `(id)`
- **Unique:** `(account_id, feed_url)` (listen_podcast_account_id_feed_url_key)
- **Check:** `(((octet_length(feed_url) >= 1) AND (octet_length(feed_url) <= 2048)))`
- **Check:** `(((length(title) >= 1) AND (length(title) <= 240)))`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE
- **Referenced by:** `listen_episode.podcast_id` (CASCADE)
- **Index** `listen_podcast_list`: `(account_id, subscribed DESC, lower(title), id)`

#### `listen_episode`

**Kind:** Table · **Rows:** 0 · **Size:** 32 kB · **Defined:** `migrations/0001_heya.sql:519`

An episode of a followed feed, with the account's progress inline.

- **Writers:** `http/listen/store.rs` (`save_podcast`, `progress`), `http/bulk.rs` (mark played, undo).
- **Readers:** `http/listen/store.rs`, `http/profile/media.rs` (audio bookmarks), `http/listen/feed.rs` tests.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null | `gen_random_uuid()` |  |
| `podcast_id` | uuid | not null |  |  |
| `source_key` | text | not null |  | feed GUID or equivalent |
| `title` | text | not null |  |  |
| `summary` | text | not null |  |  |
| `published_at` | timestamp with time zone | null |  |  |
| `duration_seconds` | integer | null |  |  |
| `audio_url` | text | not null |  |  |
| `ordinal` | integer | not null |  |  |
| `seen_at` | timestamp with time zone | not null | `now()` |  |
| `position_ms` | bigint | not null | `0` | progress stored on the episode, not in media_progress |
| `finished` | boolean | not null | `false` |  |
| `progress_at` | timestamp with time zone | null |  |  |

- **Primary key:** `(id)`
- **Unique:** `(podcast_id, source_key)` (listen_episode_podcast_id_source_key_key)
- **Check:** `(((octet_length(audio_url) >= 1) AND (octet_length(audio_url) <= 2048)))`
- **Check:** `(((duration_seconds >= 1) AND (duration_seconds <= 604800)))`
- **Check:** `((ordinal >= 0))`
- **Check:** `(((position_ms >= 0) AND (position_ms <= 604800000)))`
- **Check:** `(((length(title) >= 1) AND (length(title) <= 240)))`
- **Foreign key:** `podcast_id` → `listen_podcast(id)` ON DELETE CASCADE
- **Index** `listen_episode_page`: `(podcast_id, published_at DESC NULLS LAST, seen_at DESC, ordinal, id)`
- **Trigger** `profile_episode_delete`: `AFTER DELETE REFERENCING OLD TABLE AS members FOR EACH STATEMENT EXECUTE FUNCTION profile_feed_membership()`

#### `listen_radio`

**Kind:** Table · **Rows:** 0 · **Size:** 32 kB · **Defined:** `migrations/0001_heya.sql:493`

A saved radio stream of one account.

- **Writers:** `http/listen/store.rs` (`save_station`, `favorite`, `remove_station`).
- **Readers:** `http/listen/store.rs`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null | `gen_random_uuid()` |  |
| `account_id` | uuid | not null |  |  |
| `stream_url` | text | not null |  |  |
| `title` | text | not null |  |  |
| `genre` | text | null |  |  |
| `description` | text | null |  |  |
| `favorite` | boolean | not null | `false` |  |

- **Primary key:** `(id)`
- **Unique:** `(account_id, stream_url)` (listen_radio_account_id_stream_url_key)
- **Check:** `(((octet_length(stream_url) >= 1) AND (octet_length(stream_url) <= 2048)))`
- **Check:** `(((length(title) >= 1) AND (length(title) <= 240)))`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE
- **Index** `listen_radio_list`: `(account_id, favorite DESC, lower(title), id)`

#### `listen_outbound`

**Kind:** Table · **Rows:** 0 · **Size:** 8192 bytes · **Defined:** `migrations/0001_heya.sql:538`

Per-account rate limit for outbound feed imports.

- **Writers:** `http/listen/store.rs` (`consume_import_slot`).
- **Readers:** Same.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `account_id` | uuid | not null |  |  |
| `next_at` | timestamp with time zone | not null |  |  |

- **Primary key:** `(account_id)`
- **Foreign key:** `account_id` → `account(id)` ON DELETE CASCADE

### 2.9 Playback and markers

File tickets, live playback sessions and intro or credits markers.

#### `file_ticket`

**Kind:** Table · **Rows:** 0 · **Size:** 80 kB · **Defined:** `migrations/0001_heya.sql:204`

Short-lived download or stream ticket bound to a session and a file version.

- **Writers:** `http/files.rs` (`ticket`), `http/playback/mod.rs` (`issue`, `end`), `http/admin/accounts.rs`, `account.rs`, `http/admin/libraries.rs` (`configure`), `scheduler/tasks.rs` (cleanup).
- **Readers:** `http/files.rs` (`content`), `http/playback/*`, `http/client/progress/*`, `admin_subject` trigger.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `digest` | bytea | not null |  |  |
| `session_digest` | bytea | not null |  |  |
| `file_id` | uuid | not null |  | → library_file.id (FK); no index |
| `stamp` | text | not null |  | copy of library_file.stamp at issue time |
| `expires_at` | timestamp with time zone | not null | `(now() + '04:00:00')` |  |

- **Primary key:** `(digest)`
- **Foreign key:** `file_id` → `library_file(id)` ON DELETE CASCADE
- **Foreign key:** `session_digest` → `login_session(digest)` ON DELETE CASCADE
- **Referenced by:** `playback.ticket` (CASCADE)
- **Index** `file_ticket_session`: `(session_digest)`

#### `playback`

**Kind:** Table · **Rows:** 0 · **Size:** 248 kB · **Defined:** `migrations/0001_heya.sql:264`

A live transcode or direct-play session with its plan and delivery counters.

- **Writers:** `http/playback/mod.rs` (`issue`, `segment`), `http/playback/progressive.rs` (`record`), `http/files.rs` (`content`), `http/client/progress/music.rs` (`plan._audio`), `http/client/progress/video.rs` (`plan._intent`), `http/playback/intent/transition.rs` (`switch_tracks`).
- **Readers:** `http/playback/*`, `http/files.rs`, `http/client/progress/*`, `http/events.rs`, `diagnostics.rs`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null |  |  |
| `ticket` | bytea | not null |  | → file_ticket.digest (FK) |
| `plan` | jsonb | not null |  | jsonb plan plus `_intent` and `_audio` state (see section 3) |
| `boundaries` | bigint[] | not null |  | segment boundaries in ms |
| `created_at` | timestamp with time zone | not null | `now()` |  |
| `last_read_at` | timestamp with time zone | null |  |  |
| `last_segment` | integer | null |  |  |
| `seeks` | integer | not null | `0` |  |
| `delivered_bytes` | bigint | not null | `0` |  |
| `decoder` | text | null |  |  |
| `encoder` | text | null |  |  |
| `error_code` | text | null |  |  |
| `last_segment_kbps` | bigint | null |  |  |

- **Primary key:** `(id)`
- **Unique:** `(ticket)` (playback_ticket_key)
- **Foreign key:** `ticket` → `file_ticket(digest)` ON DELETE CASCADE
- **Index** `recent_playback`: `(created_at DESC)`

Rows disappear with their ticket (cascade). No retention job targets `playback` directly.

#### `skip_marker`

**Kind:** Table · **Rows:** 0 · **Size:** 32 kB · **Defined:** `migrations/0001_heya.sql:317`

Detected intro and credits ranges per episode file, relative to a reference episode.

- **Writers:** `library/markers/mod.rs` (`season`).
- **Readers:** `library/markers/mod.rs` (`for_file`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `file_id` | uuid | not null |  |  |
| `stamp` | text | not null |  | copy of library_file.stamp at detection |
| `reference_id` | uuid | not null |  |  |
| `reference_stamp` | text | not null |  | copy of the reference file stamp |
| `season_id` | uuid | not null |  | → media_item.id (FK) |
| `kind` | text | not null |  |  |
| `start_ms` | bigint | not null |  |  |
| `end_ms` | bigint | not null |  |  |

- **Primary key:** `(file_id, kind)`
- **Check:** `((end_ms > start_ms))`
- **Check:** `(((file_id <> reference_id) AND (stamp <> reference_stamp)))`
- **Check:** `((kind = ANY (ARRAY['intro', 'credits'])))`
- **Check:** `((start_ms >= 0))`
- **Foreign key:** `file_id` → `library_file(id)` ON DELETE CASCADE
- **Foreign key:** `reference_id` → `library_file(id)` ON DELETE CASCADE
- **Foreign key:** `season_id` → `media_item(id)` ON DELETE CASCADE
- **Index** `marker_reference`: `(reference_id)`
- **Index** `marker_season`: `(season_id)`

#### `episode_signature`

**Kind:** Table · **Rows:** 0 · **Size:** 16 kB · **Defined:** `migrations/0001_heya.sql:308`

Cached audio fingerprints of an episode's opening and ending for marker detection.

- **Writers:** `library/markers/audio.rs` (`signature`).
- **Readers:** Same.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `file_id` | uuid | not null |  |  |
| `stamp` | text | not null |  |  |
| `version` | integer | not null |  |  |
| `opening` | integer[] | not null |  |  |
| `ending` | integer[] | not null |  |  |
| `tail_ms` | bigint | not null |  |  |

- **Primary key:** `(file_id)`
- **Foreign key:** `file_id` → `library_file(id)` ON DELETE CASCADE

#### `marker_run`

**Kind:** Table · **Rows:** 0 · **Size:** 8192 bytes · **Defined:** `migrations/0001_heya.sql:330`

Progress counters of one marker detection job.

- **Writers:** `library/markers/mod.rs` (`queue`, `season`, `detect`), `scheduler/tasks.rs` (deletes rows without a River job).
- **Readers:** `http/admin/operations.rs` (`find_jobs`), `http/events.rs`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `job_id` | bigint | not null |  | → river_job.id (no FK) |
| `library_id` | uuid | not null |  |  |
| `processed` | integer | not null | `0` |  |
| `reused` | integer | not null | `0` |  |
| `failed` | integer | not null | `0` |  |
| `detected` | integer | not null | `0` |  |

- **Primary key:** `(job_id)`
- **Foreign key:** `library_id` → `library(id)` ON DELETE CASCADE

### 2.10 Music and Sonic

Audio analysis per file content stamp and the locality-sensitive hash index for similarity search.

#### `sonic_profile`

**Kind:** Table · **Rows:** 233 · **Size:** 4320 kB · **Defined:** `migrations/0001_heya.sql:280`

Audio analysis of one file content stamp and model version: embedding, fingerprint, loudness, tempo, key and style tags.

- **Writers:** `sonic/queue.rs` (`fill`, `request`, `process`, `Analyzer.work`), `library/remove.rs`, `scheduler/tasks.rs` (30-day cleanup of unused stamps).
- **Readers:** `http/sonic.rs`, `http/sonic/discovery.rs`, `http/sonic/mixes.rs`, `http/sonic/search.rs`, `http/playback/loudness.rs`, `sonic/mod.rs` (`status`), `http/admin/operations.rs`, `diagnostics.rs`.
- **Kept in sync by:** Trigger `sonic_project_profile` writes `sonic_projection` and `sonic_search`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `stamp` | text | not null |  | library_file.stamp value (no FK) |
| `version` | text | not null |  |  |
| `job_id` | bigint | not null |  | → river_job.id (no FK) |
| `created_at` | timestamp with time zone | not null | `now()` |  |
| `finished_at` | timestamp with time zone | null |  |  |
| `elapsed_ms` | bigint | null |  |  |
| `error_code` | text | null |  |  |
| `details` | jsonb | null |  | jsonb analysis document (see section 3) |
| `fingerprint` | bytea | null |  |  |
| `embedding` | real[] | null |  | real[1280] |

- **Primary key:** `(stamp, version)`
- **Unique:** `(job_id)` (sonic_profile_job_id_key)
- **Check:** `((cardinality(embedding) = 1280))`
- **Referenced by:** `sonic_projection.stamp+version` (CASCADE)
- **Trigger** `sonic_project_profile`: `AFTER INSERT OR UPDATE OF embedding FOR EACH ROW EXECUTE FUNCTION sonic_publish_projection()`

#### `sonic_projection`

**Kind:** Table (derived) · **Rows:** 233 · **Size:** 280 kB · **Defined:** `migrations/0001_heya.sql:413`

Sixteen LSH band hashes of one embedding.

- **Writers:** Only trigger function `sonic_publish_projection`.
- **Readers:** `http/sonic/mixes.rs` (`options`), `sonic_refresh_search`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `stamp` | text | not null |  |  |
| `version` | text | not null |  |  |
| `bands` | smallint[] | not null |  |  |

- **Primary key:** `(stamp, version)`
- **Check:** `((cardinality(bands) = 16))`
- **Foreign key:** `stamp, version` → `sonic_profile(stamp, version)` ON DELETE CASCADE
- **Referenced by:** `sonic_search.version+stamp` (CASCADE)

#### `sonic_search`

**Kind:** Table (derived index) · **Rows:** 1,760 · **Size:** 768 kB · **Defined:** `migrations/0001_heya.sql:421`

Inverted LSH index: (library, version, band, bucket) → stamp, for music libraries.

- **Writers:** Trigger functions `sonic_publish_projection` and `sonic_refresh_search` (from `sonic_search_files` on `library_file`), `library/remove.rs` (delete by library).
- **Readers:** `http/sonic/search.rs` (`neighbors`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `library_id` | uuid | not null |  | → library.id (no FK) |
| `version` | text | not null |  |  |
| `band` | smallint | not null |  |  |
| `bucket` | smallint | not null |  |  |
| `stamp` | text | not null |  | library_file.stamp value |

- **Primary key:** `(library_id, version, band, bucket, stamp)`
- **Foreign key:** `stamp, version` → `sonic_projection(stamp, version)` ON DELETE CASCADE
- **Index** `sonic_search_profile`: `(stamp, version)`

The removal audit reports a deadlock risk for an FK on `library_id`. See section 4.1.

#### `sonic_source`

**Kind:** View · **Defined:** `migrations/0001_heya.sql:612`

Indexable music files with their track, album and artist ids.

- **Readers:** `sonic/queue.rs`, `sonic/mod.rs`, `http/sonic*.rs`, `http/profile/ops.rs` (`continue_queue`), `scheduler/tasks.rs`.
- **Definition:** `library_file ⋈ library (kind='music') ⋈ media_source ⋈ media_item track ⋈ media_item album`. Reads `probe -> 'streams' @> [{codec_type: audio}]` and `probe ? 'error'`.

**Columns:** `library_id` uuid, `file_id` uuid, `stamp` text, `track` uuid, `album` uuid, `artist` uuid

### 2.11 Jobs and scheduling

Heya schedules and run history, plus River's job queue. The `riverqueue` crate owns the `river_*` tables and migrates them itself (line `main`, version 8). Treat them as library-owned; Heya only reads and prunes them.

#### `task_schedule`

**Kind:** Table · **Rows:** 4 · **Size:** 32 kB · **Defined:** `migrations/0001_heya.sql:74`

Cron schedules of the four maintenance tasks. Seeded by the migration.

- **Writers:** `scheduler/mod.rs` (`enable`, `command`, `tick_in`), `http/admin/operations.rs` (`set_schedule`).
- **Readers:** `scheduler/mod.rs`, `http/admin/operations.rs`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `name` | text | not null |  |  |
| `expression` | text | not null |  |  |
| `next_run` | timestamp with time zone | null |  |  |

- **Primary key:** `(name)`
- **Referenced by:** `task_run.name` (NO ACTION)

#### `task_run`

**Kind:** Table · **Rows:** 21 · **Size:** 64 kB · **Defined:** `migrations/0001_heya.sql:81`

History of scheduled task runs.

- **Writers:** `scheduler/mod.rs` (`tick_in`), `scheduler/tasks.rs` (`work`, cleanup), `http/admin/operations.rs` (`job` cancel). Trigger `task_event` writes `admin_event`.
- **Readers:** `scheduler/mod.rs`, `http/admin/operations.rs`, `http/events.rs`, `admin_subject` trigger.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `job_id` | bigint | not null |  | → river_job.id (no FK) |
| `name` | text | not null |  |  |
| `queued_at` | timestamp with time zone | not null | `now()` |  |
| `started_at` | timestamp with time zone | null |  |  |
| `finished_at` | timestamp with time zone | null |  |  |
| `outcome` | text | null |  |  |
| `affected` | bigint | null |  |  |

- **Primary key:** `(job_id)`
- **Check:** `((outcome = ANY (ARRAY['completed', 'failed', 'cancelled', 'interrupted'])))`
- **Foreign key:** `name` → `task_schedule(name)` ON DELETE NO ACTION
- **Index** `task_active`: `unique (name) WHERE (finished_at IS NULL)`
- **Index** `task_history`: `(name, job_id DESC)`
- **Trigger** `task_event`: `AFTER INSERT OR UPDATE OF finished_at FOR EACH ROW EXECUTE FUNCTION record_run_event()`

#### `river_job`

**Kind:** Table (owned by River) · **Rows:** 499 · **Size:** 496 kB

River job queue. Heya job kinds: `library_scan`, `library_process`, `library_probe`, `probe`, `detect_markers`, `sonic_analysis`, `maintenance`.

- **Writers:** The `riverqueue` client. Heya deletes queued jobs in `library/remove.rs`.
- **Readers:** `http/admin/operations.rs`, `http/events.rs`, `stats.rs`, `library/deferred.rs` (`recover`), `library/watch.rs`, `sonic/queue.rs`, `sonic/mod.rs`, `scheduler/*`, `admin_subject` trigger.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | bigint | not null | `nextval('river_job_id_seq')` |  |
| `state` | river_job_state | not null | `'available'::river_job_state` |  |
| `attempt` | smallint | not null | `0` |  |
| `max_attempts` | smallint | not null | `25` |  |
| `attempted_at` | timestamp with time zone | null |  |  |
| `created_at` | timestamp with time zone | not null | `now()` |  |
| `finalized_at` | timestamp with time zone | null |  |  |
| `scheduled_at` | timestamp with time zone | not null | `now()` |  |
| `priority` | smallint | not null | `1` |  |
| `args` | jsonb | not null |  | jsonb job arguments; embeds library ids (see section 3) |
| `attempted_by` | text[] | null |  |  |
| `errors` | jsonb[] | null |  | jsonb[] River error history |
| `kind` | text | not null |  |  |
| `metadata` | jsonb | not null | `'{}'` | jsonb River metadata; Heya workers store `output` counters |
| `queue` | text | not null | `'default'` |  |
| `tags` | character varying(255)[] | not null | `'{}'` |  |
| `unique_key` | bytea | null |  |  |
| `unique_states` | bit(8) | null |  |  |

- **Primary key:** `(id)`
- **Check:** `((((finalized_at IS NULL) AND (state <> ALL (ARRAY['cancelled'::river_job_state, 'completed'::river_job_state, 'discarded'::river_job_state]))) OR ((finalized_at IS NOT NULL) AND (state = ANY (ARRAY['cancelled'::river_job_state, 'completed'::river_job_state, 'discarded'::river_job_state])))))`
- **Check:** `(((char_length(kind) > 0) AND (char_length(kind) < 128)))`
- **Check:** `((max_attempts > 0))`
- **Check:** `(((priority >= 1) AND (priority <= 4)))`
- **Check:** `(((char_length(queue) > 0) AND (char_length(queue) < 128)))`
- **Index** `river_job_args_index`: `gin (args)`
- **Index** `river_job_kind`: `(kind)`
- **Index** `river_job_metadata_index`: `gin (metadata)`
- **Index** `river_job_prioritized_fetching_index`: `(state, queue, priority, scheduled_at, id)`
- **Index** `river_job_state_and_finalized_at_index`: `(state, finalized_at) WHERE (finalized_at IS NOT NULL)`
- **Index** `river_job_unique_idx`: `unique (unique_key) WHERE ((unique_key IS NOT NULL) AND (unique_states IS NOT NULL) AND river_job_state_in_bitmask(unique_states, state))`

#### `river_queue`

**Kind:** Table (owned by River) · **Rows:** 6 · **Size:** 64 kB

River queue registry. Heya pauses queues from `http/admin/operations.rs` (`pause`).

- **Readers:** `http/admin/operations.rs` (`queues`, `pause`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `name` | text | not null |  |  |
| `created_at` | timestamp with time zone | not null | `now()` |  |
| `metadata` | jsonb | not null | `'{}'` | jsonb; always `{}` in the dev database |
| `paused_at` | timestamp with time zone | null |  |  |
| `updated_at` | timestamp with time zone | not null | `CURRENT_TIMESTAMP` |  |

- **Primary key:** `(name)`

#### `river_leader`

**Kind:** Unlogged table (owned by River) · **Rows:** 1 · **Size:** 80 kB

River leader election.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `elected_at` | timestamp with time zone | not null |  |  |
| `expires_at` | timestamp with time zone | not null |  |  |
| `leader_id` | text | not null |  |  |
| `name` | text | not null | `'default'` |  |

- **Primary key:** `(name)`
- **Check:** `(((char_length(leader_id) > 0) AND (char_length(leader_id) < 128)))`
- **Check:** `((name = 'default'))`

#### `river_migration`

**Kind:** Table (owned by River) · **Rows:** 8 · **Size:** 32 kB

River's own migration history (`main` line, version 8).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `line` | text | not null |  |  |
| `version` | bigint | not null |  |  |
| `created_at` | timestamp with time zone | not null | `now()` |  |

- **Primary key:** `(line, version)`
- **Check:** `(((char_length(line) > 0) AND (char_length(line) < 128)))`
- **Check:** `((version >= 1))`

#### `river_notification`

**Kind:** Table (owned by River) · **Rows:** 0 · **Size:** 32 kB

River notification outbox. Empty in the dev database.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | bigint | not null | `nextval('river_notification_id_seq')` |  |
| `created_at` | timestamp with time zone | not null | `now()` |  |
| `payload` | text | not null |  |  |
| `topic` | text | not null |  |  |

- **Primary key:** `(id)`
- **Check:** `(((length(topic) > 0) AND (length(topic) < 128)))`
- **Index** `river_notification_created_at_idx`: `(created_at)`
- **Index** `river_notification_topic_id_idx`: `(topic, id)`

### 2.12 Audit and review

The admin audit log and the library review workflow.

#### `admin_event`

**Kind:** Table · **Rows:** 181 · **Size:** 96 kB · **Defined:** `migrations/0001_heya.sql:254`

Audit log of admin actions, scans and tasks.

- **Writers:** `db.rs` (`audit`, called from admin handlers and `library/remove.rs`), trigger function `record_run_event` (scan_run, task_run), `scheduler/tasks.rs` (30-day cleanup). Trigger `label_admin_event` fills `subject_name`.
- **Readers:** `http/admin/dashboard.rs` (`recent`, `activity`), `http/admin/metadata.rs` (`review_page`), `http/events.rs`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | bigint | not null | `identity` |  |
| `occurred_at` | timestamp with time zone | not null | `clock_timestamp()` |  |
| `actor_id` | uuid | null |  | → account.id (FK, SET NULL); no index |
| `action` | text | not null |  |  |
| `subject` | text | not null |  | polymorphic id as text; its table depends on the `action` prefix (no FK) |
| `subject_name` | text | null |  | label captured at insert by trigger |

- **Primary key:** `(id)`
- **Foreign key:** `actor_id` → `account(id)` ON DELETE SET NULL
- **Index** `admin_event_retention`: `(occurred_at)`
- **Index** `library_review_activity`: `(subject, occurred_at DESC)`
- **Trigger** `label_admin_event`: `BEFORE INSERT FOR EACH ROW EXECUTE FUNCTION admin_subject()`

#### `library_review_event`

**Kind:** Table · **Rows:** 0 · **Size:** 24 kB · **Defined:** `migrations/0003_library_review.sql:23`

History of review decisions on one catalog item, with the evidence and choices at that time.

- **Writers:** `http/admin/metadata.rs` (`decide`), trigger function `library_review_archive` (on `metadata_item.intent` change).
- **Readers:** `http/admin/metadata.rs` (`review_page`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `seq` | bigint | not null | `identity` |  |
| `item_id` | uuid | not null |  | → media_item.id (FK) |
| `operation` | text | not null |  |  |
| `occurred_at` | timestamp with time zone | not null | `now()` |  |
| `evidence` | jsonb | not null |  | jsonb item facts |
| `original` | jsonb | null |  | jsonb copy of metadata_item.original |
| `choices` | jsonb | null |  | jsonb proposals |
| `previous_edits` | jsonb | null |  | jsonb copy of metadata_item.local_edits |
| `previous_entity` | uuid | null |  | Heya Metadata entity id (external) |

- **Primary key:** `(seq)`
- **Foreign key:** `item_id` → `media_item(id)` ON DELETE CASCADE
- **Index** `library_review_latest`: `(item_id, seq DESC)`

#### `library_review_decision`

**Kind:** Table · **Rows:** 0 · **Size:** 16 kB · **Defined:** `migrations/0003_library_review.sql:55`

Current review decision per item: a dismissed fingerprint and the absolute-order switch for seasons.

- **Writers:** `http/admin/metadata.rs` (`decide`).
- **Readers:** Views `library_review_queue`, `metadata_hierarchy_parent`, `metadata_hierarchy_child`.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `item_id` | uuid | not null |  |  |
| `dismissed` | text | null |  | the `library_review_queue.fingerprint` that the admin rejected |
| `absolute_order` | boolean | not null | `false` |  |

- **Primary key:** `(item_id)`
- **Foreign key:** `item_id` → `media_item(id)` ON DELETE CASCADE

#### `library_review_queue`

**Kind:** View · **Defined:** `migrations/0003_library_review.sql:91`

Review status per available item: pending, blocked, retryable, rejected or matched.

- **Readers:** `http/admin/metadata.rs` (`review_page`, `decide`).
- **Definition:** `media_item ⋈ library ⋈ metadata_item ⋈ metadata_target ⋈ metadata_snapshot ⋈ (media_source ⋈ library_file)` plus `library_review_decision`. Builds `fingerprint` as `md5(jsonb_build_array(key, ids, intent, state, …)::text)`; `version_key` uses `xmin`.

**Columns:** `id` uuid, `library_id` uuid, `kind` text, `title` text, `year` integer, `number` integer, `enabled` boolean, `state` text, `error_code` text, `entity_id` uuid, `has_lookup` boolean, `refresh_error` text, `replacing` boolean, `issue` text, `fingerprint` text, `version_key` text, `absolute_order` boolean, `status` text, `version` text

#### `library_review_duplicates`

**Kind:** View · **Defined:** `migrations/0003_library_review.sql:123`

Pairs of available items in one library with the same kind, title (case-folded), year and parent.

- **Readers:** `http/admin/metadata.rs` (`review_page`).
- **Definition:** Self-join of `media_item`. No JSON.

**Columns:** `id` uuid, `other_id` uuid, `title` text, `year` integer

### 2.13 Service runtime

Process registration, resource samples and migration bookkeeping.

#### `service_identity`

**Kind:** Table · **Rows:** 1 · **Size:** 32 kB · **Defined:** `migrations/0001_heya.sql:14`

Singleton marker that this database belongs to the media server (`heya`). Seeded by the migration.

- **Readers:** `db.rs` (`ready`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `singleton` | boolean | not null | `true` |  |
| `service` | text | not null |  |  |
| `created_at` | timestamp with time zone | not null | `now()` |  |

- **Primary key:** `(singleton)`
- **Check:** `(singleton)`

#### `service_instance`

**Kind:** Table · **Rows:** 1 · **Size:** 64 kB · **Defined:** `migrations/0001_heya.sql:227`

Heartbeat of each running server process and its roles.

- **Writers:** `runtime.rs` (`heartbeat`), `scheduler/tasks.rs` (cleanup).
- **Readers:** `http/admin/dashboard.rs`, `diagnostics.rs`, `operations.rs` (`support`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `id` | uuid | not null |  |  |
| `version` | text | not null |  |  |
| `http` | boolean | not null |  |  |
| `worker` | boolean | not null |  |  |
| `cron` | boolean | not null |  |  |
| `metadata_configured` | boolean | not null |  |  |
| `started_at` | timestamp with time zone | not null | `now()` |  |
| `seen_at` | timestamp with time zone | not null | `now()` |  |

- **Primary key:** `(id)`
- **Referenced by:** `process_sample.instance_id` (CASCADE)

#### `process_sample`

**Kind:** Unlogged table · **Rows:** 32 · **Size:** 64 kB · **Defined:** `migrations/0001_heya.sql:295`

Ring buffer of 120 resource samples per process.

- **Writers:** `runtime.rs` (`sample`).
- **Readers:** `diagnostics.rs` (`resources`, `report`).

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `instance_id` | uuid | not null |  |  |
| `slot` | smallint | not null |  |  |
| `sampled_at` | timestamp with time zone | not null | `now()` |  |
| `cpu_percent` | real | null |  |  |
| `resident_bytes` | bigint | not null |  |  |
| `total_bytes` | bigint | not null |  |  |
| `available_bytes` | bigint | not null |  |  |
| `video_jobs` | integer | not null |  |  |

- **Primary key:** `(instance_id, slot)`
- **Check:** `(((slot >= 0) AND (slot <= 119)))`
- **Foreign key:** `instance_id` → `service_instance(id)` ON DELETE CASCADE

#### `_sqlx_migrations`

**Kind:** Table (owned by SQLx) · **Rows:** 5 · **Size:** 64 kB

Applied SQLx migrations. Versions 1–5 match the repository checksums.

| Column | Type | Null | Default | Reference or note |
| --- | --- | --- | --- | --- |
| `version` | bigint | not null |  |  |
| `description` | text | not null |  |  |
| `installed_on` | timestamp with time zone | not null | `now()` |  |
| `success` | boolean | not null |  |  |
| `checksum` | bytea | not null |  |  |
| `execution_time` | bigint | not null |  |  |

- **Primary key:** `(version)`


## 3. JSONB inventory

This section covers all 33 jsonb columns and River's `errors jsonb[]`.
Shapes come from up to 1,500 random rows per column in the dev database, plus the Rust types that write them.
Percentages give the share of sampled documents that contain a key.
Shapes show types, not values: `str`, `int`, `num`, `bool`, `uuid` (a string that holds a UUID), `[]` (array), `{}` (object).

Query sites are `file:line` in `backend/src` unless they name a migration.
A site that loads the whole document into Rust is listed as "whole".
`jsonb_to_recordset($n)` and `jsonb_build_object` used only to pass bulk parameters are not reads of a column, so they are omitted.

### Classification key

| Class | Meaning |
| --- | --- |
| (a) | Raw external document kept as received. |
| (b) | Fixed-shape data that SQL queries, filters or joins. A column or table candidate. |
| (c) | Configuration or preferences. |
| (d) | Transient workflow state. |

### Summary

| Column | Class | Rows with value | Listed query sites | Embeds ids of other rows |
| --- | --- | --- | --- | --- |
| [`library_file.probe`](#library_fileprobe) | (a) + (b) + (d) | 18,849 | about 75 | no |
| [`library_file.sidecar`](#library_filesidecar) | (b) | 14,309 | 3 | no (external ids) |
| [`library_file.companions`](#library_filecompanions) | (b) | 7,666 non-empty | 4 | yes, by path |
| [`library_entry.ids`](#library_entryids-and-media_itemids) | (b) | 8,291 | 0 | no (external ids) |
| [`media_item.ids`](#library_entryids-and-media_itemids) | (b) | 9,276 | 14 | no (external ids) |
| [`metadata_item.original`](#metadata_itemoriginal-and-payload) | (b) + (d) | 7,803 | 14 | entity id |
| [`metadata_item.payload`](#metadata_itemoriginal-and-payload) | (b) + (d) | 7,803 | 9 | entity id, intent |
| [`metadata_item.outcome`](#metadata_itemoutcome) | (a) + (d) | 983 | 7 | entity and request ids |
| [`metadata_item.local_edits`](#metadata_itemlocal_edits) | (b) + (c) | 0 non-empty | 17 | no |
| [`metadata_snapshot.edition`](#metadata_snapshotedition) | (a) | 7,648 | 16 | entity and external ids |
| [`metadata_display_link.details`](#metadata_display_linkdetails) | (a) + (b) | 885 | 4 | entity and person ids |
| [`browse_credit.credit`](#browse_creditcredit) | (b) | 60,241 | 5 | person id |
| [`metadata_hierarchy_job.links`](#metadata_hierarchy_joblinks) | (d) | 1 | 0 | entity ids |
| [`metadata_sync.last_activity`](#metadata_synclast_activity) | (d) | 1 | 0 | no |
| [`library.last_report`](#librarylast_report-and-scan_runreport) | (b) + (d) | 4 | 2 | library name |
| [`scan_run.report`](#librarylast_report-and-scan_runreport) | (b) + (d) | 17 | 0 | library name |
| [`library_bootstrap_chunk.files`, `.skipped`](#bootstrap-chunk-files-and-skipped) | (d) | 2,894 | 3 | no (paths) |
| [`library_bootstrap_branch_chunk.files`, `.skipped`](#bootstrap-chunk-files-and-skipped) | (d) | 1,710 | 3 | no (paths) |
| [`library_review_event.*`](#library_review_event-evidence-original-choices-previous_edits) | (a) audit snapshot | 0 | 0 | entity ids |
| [`media_progress.reading_state`](#media_progressreading_state) | (b) | 16 | 25 | file ids |
| [`playback.plan`](#playbackplan) | (b) + (d) | 0 | 19 | item and file ids |
| [`profile_entry.value`](#profile_entryvalue) | (b) + (c) | 9 | 18 | item, file and episode ids |
| [`profile_cursor.revisions`](#profile_cursorrevisions) | (d) | 9 | 3 | no |
| [`progress_undo.entries`](#progress_undoentries) | (d) | 0 | 4 | item or episode ids |
| [`sonic_profile.details`](#sonic_profiledetails) | (b) | 233 | 14 | no |
| [`river_job.args`](#river_jobargs) | (b) | 499 | 8 | library id |
| [`river_job.metadata`, `.errors`, `river_queue.metadata`](#river-owned-columns) | River | 499 / 0 / 6 | 0 | no |

Query site counts are approximate. They count the listed sites: SQL text, views, functions, indexes and whole-document reads.

### `library_file.probe`

**Class:** (a) raw ffprobe or book inspection output, (b) facts that SQL extracts, (d) workflow flags.
Only `primary` and `extra` files have a probe. In the dev database 15,973 of 18,849 probes are the placeholder `{"pending": true}`.

```text
{                                   # video, audio and audiobook files (ffprobe)
  pending: bool                     # 85% — placeholder until processed
  rescan_required: bool             # 27% — source changed after probe
  inspector: int                    # 15% — always 2 after processing
  _scan_generation: int             # only after a forced reprobe; matches library_file_work.generation
  sample_decoded: bool              # 1% — verify pass result
  error: str                        # absent in dev data; set by probe failure or "sample_decode_failed"
  encrypted: bool                   # absent in dev data for media; set by book inspection
  reader_unavailable: str           # books only
  format: { duration: str, bit_rate: str, format_name: str, format_long_name: str, start_time: str, tags: {str: str} }
  streams: [ { index: int, codec_type: str, codec_name: str, profile: str, width: int, height: int,
               channels: int, channel_layout: str, sample_rate: str, bit_rate: str, bits_per_sample: int,
               bits_per_raw_sample: str, color_transfer: str, color_space: str, pix_fmt: str,
               disposition: {str: int}, side_data_list: [ {side_data_type: str, dv_profile: int, …} ],
               tags: {str: str}, … } ]
  chapters: [ { id: int, start_time: str, end_time: str, tags: { title: str } } ]
  music: { formats: [str], has_lyrics: bool, truncated: bool,
           tags: { album: [str], albumartist: [str], artist: [str], date: [str], genre: [str], isrc: [str],
                   musicbrainz_albumid: [str], musicbrainz_artistid: [str], musicbrainz_trackid: [str],
                   discnumber: [str], tracknumber: [str], … } }
  book: { … }                       # audiobooks; read by library/catalog.rs
}
{ format: str, reader: str|null, encrypted: bool, version: str, pages: int, … }   # books (library/books.rs)
```

**Writers:**

- `library/scan.rs:816` `write_changes` inserts `{"pending":true}` for new primary and extra files. `:823` keeps the old probe when the stamp is unchanged.
- `library/deferred.rs:582` `apply` stores the result of `process_file` (`:316–434`), which adds `inspector`, `sample_decoded`, `error` and `_scan_generation`.
- `library/deferred.rs:574` sets `probe || '{"rescan_required":true}'`.
- `http/playback/mod.rs:259` `inspect_pending` probes a pending file on demand and sets `inspector: 2` (`:247`).

**Query sites — playability filter** (`NOT (probe ? 'error')` and or `probe ->> 'encrypted' IS DISTINCT FROM 'true'`):
`http/client.rs:354`, `:360`, `:544` ·
`http/client/artwork/sources.rs:171` ·
`http/client/browse.rs:336`, `:1390–1391`, `:1534`, `:1601` ·
`http/client/browse/media.rs:59–60`, `:71` ·
`http/client/display.rs:468`, `:591` ·
`http/client/progress.rs:103–104` ·
`http/client/progress/music.rs:57–58` ·
`http/client/progress/video.rs:31–32`, `:151`, `:193` ·
`http/client/reading.rs:131` ·
`http/client/reading/references.rs:52` ·
`http/files.rs:43–44`, `:203–204` ·
`http/playback/audio.rs:180–181`, `:326` ·
`http/playback/intent/sequence.rs:120` ·
`http/playback/mod.rs:205` ·
`http/profile/ops.rs:777` ·
`http/sonic/mixes.rs:102` ·
`http/sonic/search.rs:193` ·
`library/markers/mod.rs:148` ·
view `sonic_source` (`0001_heya.sql:612`, `?` and `@>`) ·
function `sonic_indexable` (`0001_heya.sql:763`, `@>`, `?`, `->>`) ·
function `browse_refresh_sources` (`0001_heya.sql:1017`, `?|`, `?`, `->>`).

**Query sites — issues and reports:**
`http/admin/libraries.rs:470`, `:473`, `:476` (`? 'error'`), `:509` (`->> 'error'`) ·
`library/mod.rs:367` (`? 'error'`) ·
`library/deferred.rs:675` (`? 'error'`), `:677` (`@> pending`) ·
`library/scan.rs:879` (`? 'error'`), `:881` (`@> pending`) ·
index `admin_issue_page` (`0001_heya.sql:1234`, `? 'error'`).

**Query sites — workflow flags:**
`library/scan.rs:588–589` (`-> 'sample_decoded' IS NULL`, `? 'error'`, `@> rescan_required`), `:824` (`? 'rescan_required'`), `:833–834` (`-> 'sample_decoded'`, `? 'error'`, `@> {"inspector":2}`) ·
`library/deferred.rs:282` (`@> {"inspector":2}`), `:373–374` (`@> {"inspector":2}`, `@> jsonb_build_object('_scan_generation', $3)`), `:573` (`@> pending`), `:800`, `:818–819` (`@> pending`, `@> rescan_required`) ·
`http/playback/audio.rs:320` (`@> pending`) ·
`http/playback/mod.rs:260` (`->> 'pending' = 'true'`) ·
`library/mod.rs:364` (`probe - '_scan_generation'`) ·
index `library_pending_probe` (`0001_heya.sql:1296`, `@>`) ·
index `sonic_search_file` (`0001_heya.sql:1281`, via `sonic_indexable`).

**Query sites — extracted facts:**
`http/client.rs:350–351` (`#>> '{format,duration}'`) ·
`http/client/display.rs:460–466` (`jsonb_path_query_first(probe, '$.streams[*] ? (@.codec_type == "audio")')`, then `->>` codec, bits, sample rate, bit rate), `:593` (`-> 'format'`), `:594–596` (`->> 'reader_unavailable'`, `->> 'encrypted'`, `? 'error'`) ·
`http/client/reading.rs:123–125` (`-> 'format'`, `-> 'chapters'`, `-> 'book'`, `#> '{music,tags,albumartist,0}'`, `#> '{music,tags,date,0}'`) ·
`http/client/reading/references.rs:42–43` (`-> 'chapters'`, `#> '{format,duration}'`) ·
`http/client/lyrics.rs:24` (`#>> '{music,has_lyrics}'`) ·
`http/files.rs:198`, `http/playback/mod.rs:202`, `:556`, `http/playback/tracks/discovery.rs:151` (`#>> '{format,format_name}'`) ·
`http/sonic/discovery.rs:215` (`#> '{music,tags}'`), `:227` (`jsonb_array_elements_text` over tag arrays) ·
`library/catalog.rs:374–379` (`jsonb_typeof`, `-> 'book'`, `#> '{music,tags,album,0}'`, `albumartist`, `date`) ·
`library/markers/mod.rs:144`, `:149–150` (`#> '{format,duration}'`, `-> 'streams' @> [audio, video]`) ·
`sonic/queue.rs:143` (`#>> '{format,duration}'`) ·
function `browse_probe_facts` (`0001_heya.sql:990`: duration, bit rate, width, height, color transfer, side data, audio profile) ·
trigger function `browse_file_changed` (`0001_heya.sql:1097`: compares `-> 'chapters'`, `#> '{format,duration}'`, `-> 'error'`, `-> 'encrypted'`) ·
trigger function `browse_source_changed` (`0001_heya.sql:1059`, `?| ARRAY['format','streams']`).

**Whole-document reads in Rust:** `http/playback/audio.rs:338`, `http/playback/intent/mod.rs:220`, `http/playback/intent/versions.rs:133`, `:156–157`, `http/playback/plan.rs:592`, `http/playback/tracks.rs:437`, `library/books.rs:378–388`, `http/client/reading.rs:240–241`, `http/client/display.rs:375`, `:642`.

**Embedded ids:** none. `_scan_generation` matches `library_file_work.generation`, which is a counter, not a row id.

### `library_file.sidecar`

**Class:** (b). Parsed local evidence from NFO and plexmatch files. Only `nfo` and `plexmatch` rows have it (14,309 rows).

```text
{ kind: str, title: str, original_title: str|null, show_title: str|null, year: int|null, season: int|null,
  episodes: [int], artist: null, album_artist: null,
  ids: { imdb: str, tmdb: str, tvdb: str, tvmaze: str, anidb: str } }
```

**Writers:** `library/deferred.rs:582` `apply` (from `sidecar::read` in `process_file`).
**Query sites:** `http/admin/metadata.rs:198–199` (`->> 'kind'`, `'title'`, `'year'`, `'season'`, `-> 'ids'`), `:203` (`IS NOT NULL`). Whole: `library/deferred.rs` `hints` (about `:300–313`) loads documents into `parse::Sidecars`.
**Embedded ids:** external ids only.

### `library_file.companions`

**Class:** (b). A list of sibling files that belong to a primary file, such as subtitles and NFO files.

```text
[ { path: str, language: str?, forced: bool? } ]     # 7,666 rows non-empty; 235,364 elements in total
```

**Writers:** `library/scan.rs` `write_changes` (from the walk, `:813–824`).
**Query sites:** `http/admin/metadata.rs:201–202` (`jsonb_array_elements`, join `library_file` on `path = c ->> 'path'`) · `http/playback/tracks.rs:337–338` (`jsonb_array_elements`, join on `c ->> 'path'`), `:350` (`c ->> 'language'`, `c ->> 'forced'`) · `library/deferred.rs:304–306` (`jsonb_array_elements`, `c ->> 'path'`, `lower(...) LIKE '%.nfo'`).
**Embedded ids:** no ids, but each `path` refers to another `library_file` row of the same library by value. Two sites join on it. All 235,364 paths resolve to a current file in the dev database.

### `library_entry.ids` and `media_item.ids`

**Class:** (b). Maps of external identifiers.

```text
library_entry.ids: { imdb: str 97%, tmdb: str 95%, tvdb: str 91%, tvmaze: str 89%, anidb: str 25%,
                     musicbrainz_album: uuid 2%, musicbrainz_artist: uuid 2%,
                     musicbrainz_release_group: uuid 2%, musicbrainz_track: uuid 2% }
media_item.ids:    { tmdb_order: str 84%, imdb: str 7%, tmdb: str 7%, tvdb: str 2%, tvmaze: str 2%,
                     musicbrainz: str|uuid 2%, musicbrainz_release: uuid, anidb: str }
```

The two maps use different key names for MusicBrainz (`musicbrainz_track` versus `musicbrainz`).
`media_item.ids` also carries `tmdb_order`, which is not an identifier of the item.

**Writers:** `library_entry.ids` — `library/deferred.rs:589–592` (`jsonb_to_record(x.entry)`). `media_item.ids` — `library/catalog.rs:462` `publish`.
**Query sites (`library_entry.ids`):** none in SQL. `library/catalog.rs:381` and `library/mod.rs:364` read it whole.
**Query sites (`media_item.ids`):**
`http/playback/tracks/discovery.rs:153`, `:155` (`->> 'tmdb'`, `->> 'imdb'`) ·
`http/sonic/discovery.rs:238`, `:240` (`lower(ids ->> 'musicbrainz')` as a join key, no index) ·
`http/sonic/mixes.rs:77–80` (`->> 'musicbrainz'`, regex check, cast to uuid), `:455` ·
`http/sonic/search.rs:285–287` (`->> 'musicbrainz'`) ·
`http/admin/metadata.rs:197` (`nullif(ids, '{}')::text`), `:291` (copy into review evidence), `:509` (`ids <> '{}'`) ·
`metadata/hierarchy.rs:264` (whole) ·
view `library_review_queue` (`0003_library_review.sql:91`, fingerprint includes `ids`) ·
view `metadata_hierarchy_parent` (returns `ids`) ·
trigger function `library_review_archive` (`0003_library_review.sql:42`, copies `ids`).
**Embedded ids:** external ids only. The MusicBrainz id is used as an artist identity in Sonic mixes.

### `metadata_item.original` and `payload`

**Class:** (b) + (d). `original` is the lookup request that the server built. `payload` is `original` plus `key`, the current `intent`. The code checks `payload - 'key' = original` in seven places.

```text
original: { entity_id: uuid 84%, sections: [str],
            evidence: { kind: str, language: str, query: str|null, year: int|null, upstream: bool,
                        ids: { imdb, tmdb, tvdb, tvmaze, anidb, musicbrainz: str },
                        hints: { artist: str, cast, duration_ms, track_count } | null } }
payload:  original + { key: uuid }                    # key = metadata_item.intent
```

**Writers:** `metadata/items.rs:35–46` (`enqueue_library`), `:86–94` (`enqueue`), `:134` (`select_in`), `:365` (`check_series`), `:427` (`submit`: `original || jsonb_build_object('key', …)`) · `metadata/recovery.rs:37–38` (`jsonb_set(payload, '{key}', …)`) · `metadata/hierarchy.rs:450–451` · `http/admin/metadata.rs:355–358` (`decide`), `:576–578` (`retry`).

**Query sites (`original`):**
`http/admin/metadata.rs:197` (`#>> '{evidence,title}'` — no sampled row has this key), `:357–361` (`#>> '{evidence,kind}'`, `'{evidence,language}'`) ·
`metadata/items.rs:40–43` (`#>> '{evidence,kind}'`, `'{evidence,ids,musicbrainz}'`), `:46`, `:94`, `:230`, `:317`, `:424` (`payload - 'key' = original`), `:318` (`#> '{evidence,ids}' ?& ARRAY['tmdb','tvdb','tvmaze']`), `:425` (`jsonb_object_keys(original #> '{evidence,ids}')`) ·
`metadata/hierarchy.rs:458` (`payload - 'key' = original`) ·
view `metadata_hierarchy_child` (`0003_library_review.sql:77`) ·
trigger function `library_review_archive` and `http/admin/metadata.rs:293` (copy into `library_review_event.original`).

**Query sites (`payload`):**
`metadata/items.rs:36` (`->> 'key'`), `:47`, `:95` (`? 'candidate'`, `? 'entity_id'`), `:461` (`payload - 'key' = $2 - 'key'`) ·
`metadata/recovery.rs:35` (`#>> '{evidence,kind}'`) ·
`metadata/snapshots.rs:462–465` (`#>> '{evidence,kind}'`, `jsonb_each_text(payload #> '{evidence,ids}')`) ·
`metadata/hierarchy.rs:451` (`->> 'key'`) ·
`http/admin/metadata.rs:193` (`->> 'entity_id'`), `:582` (`#>> '{evidence,kind}'`).

**Embedded ids:** `entity_id` (Heya Metadata entity), `key` (= `intent`), `evidence.ids` (external ids). The code also tests for a `candidate` key that no row contains.

### `metadata_item.outcome`

**Class:** (a) the last response from Heya Metadata, (d) used to drive retries and review.

```text
{ request_id: uuid, state: str, entity_id: uuid 96%, error_code: str,
  candidates: [ { id: uuid, kind: str, title: str, date: str|null, musicbrainz: uuid, candidate: null } ] }
```

**Writers:** `metadata/items.rs:242` (`apply`).
**Query sites:** `http/admin/metadata.rs:192` (`#>> '{candidates,0,title}'`), `:531` (`-> 'candidates'`) · `metadata/items.rs:118` (whole), `:319–320` (`jsonb_array_length(outcome -> 'candidates')`, `#>> '{candidates,0,id}'`) · trigger `library_review_archive` (`outcome ? 'candidates'`) and function `library_review_proposals` (`0003_library_review.sql:38`, `jsonb_array_elements(outcome -> 'candidates') - 'candidate'`) · `http/admin/metadata.rs:293`.
**Embedded ids:** `request_id` (duplicates the `request_id` column), `entity_id` (duplicates the column when ready), `candidates[].id` (entities), `candidates[].musicbrainz`.

### `metadata_item.local_edits`

**Class:** (b) + (c). User overrides. All 7,803 rows are `{}` in the dev database.

```text
{ title: str, sort_title: str, content_rating: str, genres: [str] | null }
```

**Writers:** `http/admin/metadata.rs:326–327` (`jsonb_set(local_edits, '{title}', …)` or `local_edits - 'title'`) · `metadata.rs:183` (CLI replaces the whole document).
**Query sites:** view `browse_source` (`->> 'title'`, `'sort_title'`, `'content_rating'`, `-> 'genres'`) · `http/client.rs:329`, `:347`, `:348`, `:480` (`->> 'title'`) · `http/client/artwork/library.rs:28` · `library/sidecar.rs:173` · `http/admin/metadata.rs:186`, `:328` (`->> 'title'`) · `http/client/display.rs:575` (whole) · `metadata/items.rs:230`, `metadata/hierarchy.rs:458`, view `metadata_hierarchy_child` (`= '{}'`) · triggers `browse_bound`, `browse_unbound`, `browse_match` (`<> '{}'`, `IS DISTINCT FROM`).
**Embedded ids:** none.

### `metadata_snapshot.edition`

**Class:** (a). The entity document from Heya Metadata, kept as received. Many fields are still extracted by SQL.

```text
{ revision: int, available_languages: [str],
  record: { id: uuid, language: str, title: str, original_title: str|null, overview: str|null, date: str|null,
            aliases: [str], genres: [str], policy: int,
            ids: { tmdb, tmdb_order, imdb, tvdb, tvmaze, wikidata, musicbrainz, spotify, deezer: str },
            ratings: [ { system: str, value: num, scale: num } ],
            artwork: [ { id, path, source, category, language, width, height, likes, thumbnail } ],
            counts: { cast: int, crew: int, episode: int, … },
            detail: { kind: str,              # anime_episode, episode, movie, anime_season, anime, season,
                                              # release_group, recording, artist, tv, release
                      data: { runtime: int, runtimes: [int], countries: [str], certifications: {str: str},
                              releases: [ { region, certification, format, date } ], season: int,
                              episode: int, series_id: str, … } },
            evidence: { <field>: { source: str, rule: str, language: str|null }, … },
            lyrics: {} | null, metrics: {}, watch: { providers, regions, attribution } } }
```

**Writers:** `metadata/snapshots.rs:481` (`refresh`).
**Query sites:**
view `browse_source` (`0001_heya.sql:907`: `-> 'record'`, `#> '{record,detail,data}'`, then `title`, `date`, `original_title`, `aliases`, `sort_title`, `genres`, `ratings`, `countries`, `runtime`, `runtimes`, `releases`, `certifications`) ·
view `metadata_display_binding` (`#>> '{record,detail,kind}'`) ·
view `metadata_hierarchy_parent` (`-> 'record'`) ·
`http/admin/metadata.rs:194` (`#>> '{record,title}'`) ·
`http/client/artwork/library.rs:29–30` (`#>> '{record,title}'`, `'{record,date}'`) ·
`http/client/artwork/sources.rs:85` (`#> '{record,artwork}'`) ·
`http/client/display.rs:575` (`(edition -> 'record') - 'evidence'`) ·
`http/playback/tracks/discovery.rs:152`, `:154` (`#>> '{record,ids,tmdb}'`, `'{record,ids,imdb}'`) ·
`library/sidecar.rs:179` (`#>> '{record,detail,kind}'`) ·
`metadata/items.rs:189–192` (`#>> '{record,detail,kind}'`, `#> '{record,ids}' ? claim.key`, `->> claim.key`) ·
`metadata/display_links.rs:172`, `metadata/hierarchy.rs:249` (`-> 'record'`) ·
`http/client.rs:557`, `metadata/items.rs:151` (whole).
**Embedded ids:** `record.id` (entity, equals `entity_id`), `record.ids` (external ids), `record.artwork[].id`.

### `metadata_display_link.details`

**Class:** (a) formatted from the snapshot, (b) studios, collection and credits are queried. A CHECK limits it to an object of 256 KiB.

```text
{ cast:  [ { person: uuid, name: str, character: str, photo: str } ],
  crew:  [ { person: uuid, name: str, job: str, photo: str } ],
  studios: [str], sites: [ { name: str, url: str } ],
  collection: { id: uuid, label: str },
  related: [ { id: str|uuid, title: str, year: int, poster: str } ],
  similar: [ { id: str|uuid, name: str, photo: str } ],
  clips: [ { id: str, kind: str, title: str, thumb: str } ],
  discography: [ { type: str, total: int, items: [ { id: uuid, title: str, date: str, cover: str } ] } ],
  popular: [str] }
```

**Writers:** `metadata/display_links.rs:199` (`tick`).
**Query sites:** view `browse_source` (`-> 'studios'`, `#>> '{collection,id}'`, `'{collection,label}'`) · function `browse_credits` (`0001_heya.sql:857`: `-> 'cast'`, `-> 'crew'`, `->> 'person'`, `->> 'name'`) · `metadata/display_links.rs:23` (whole) · `http/client/browse.rs:1753–1781` (`resolve_related` walks link arrays and maps their ids through `metadata_item.entity_id` at `:1765`).
**Embedded ids:** `cast[].person`, `crew[].person`, `collection.id`, `related[].id`, `similar[].id`, `discography[].items[].id` — Heya Metadata entity ids. `resolve_related` maps them to local items.

### `browse_credit.credit`

**Class:** (b). A copy of one `cast` or `crew` element. `person` and `name` already exist as columns.

```text
{ person: uuid, name: str, character: str 54%, job: str 45%, photo: str 57% }
```

**Writers:** trigger function `refresh_browse_credits` (`0001_heya.sql:866`).
**Query sites:** function `browse_role(department, credit)` (`credit ->> 'job'`), used by index `browse_filter_credit` and `http/client/browse.rs:787` (`CREDIT_ROLE`) · `http/client/browse/detail.rs:267` (`->> 'job'`) · `http/client/browse/search.rs:335` (`->> 'photo'`) · `http/client/browse.rs:714` (`jsonb_agg(credit)` through `visible_credit`).
**Embedded ids:** `person` (Heya Metadata person id; no local people table).

### `metadata_hierarchy_job.links`

**Class:** (d). One page of child links from Heya Metadata while a hierarchy job runs.

```text
[ { entity_id: uuid, relation: str, position: int, title: str, date: str, duration_ms: int, overview: str,
    image: str, source: str, role: null, character: null, medium: null, track_number: null,
    target: { kind: str, scheme: str, value: str }, external_ids: {}, placements: [], credits: [] } ]
```

**Writers:** `metadata/hierarchy.rs:353` (`tick`). **Query sites:** none in SQL; Rust reads it whole in `metadata/hierarchy.rs`.
**Embedded ids:** `entity_id` per link (Heya Metadata entities).

### `metadata_sync.last_activity`

**Class:** (d). Counters of the last sync pass for the admin dashboard.

```text
{ busy: bool, reads: int, changes: int, submitted: int, completed: int, display_links: int,
  hierarchy: { bound: int, scopes: int } }
```

**Writers:** `metadata/sync.rs:323` (`consume`). **Query sites:** `http/admin/dashboard.rs:131` (whole).

### `library.last_report` and `scan_run.report`

**Class:** (b) + (d). Scan counters. `library.last_report` starts as a copy of the latest `scan_run.report`.

```text
{ library: str,            # the library name, not its id
  files, added, updated, unchanged, moved, missing, restored, replaced, probes, pending_probes,
  decode_checks, identified, needs_review, invalid_media, invalid_sidecars, ambiguous_names,
  skipped_names: int,
  classes: { primary, extra, nfo, plexmatch, artwork, subtitle, lyrics: int } }
```

**Writers:** `library/scan.rs:905` (`scan_run.report`), `:907` (`library.last_report`) · `library/deferred.rs:666` (`last_report || jsonb_build_object(...)` after deferred processing).
**Query sites:** `stats.rs:43–47` (`sum((last_report ->> 'files')::integer)` and four more keys) · `http/admin/libraries.rs:152` (whole).
**Embedded ids:** the library name as text.

### Bootstrap chunk `files` and `skipped`

**Class:** (d). Checkpoints of an interrupted first walk. `library_bootstrap_chunk` (57 MB) has no production writer.

```text
files:   [ { path: str, stamp: str, size_bytes: int, modified_ns: int, object_key: str,
             hints: { title, year, season, episodes: [int], artist, album_artist, ids: {…} }? } ]
skipped: { <relative path>: "CaseCollision" | "MissingName" }
```

**Writers:** `library/bootstrap.rs:548` (`save_branch`, branch chunks). Only `library/bootstrap/resume_tests.rs:83` inserts `library_bootstrap_chunk`.
**Query sites:** `library/bootstrap.rs:455` (whole), `:502–507` (`jsonb_array_elements(c.files)`, `f ->> 'path'`), `:577` (whole).
**Embedded ids:** none; paths only.

### `library_review_event`: `evidence`, `original`, `choices`, `previous_edits`

**Class:** (a) audit snapshots. The table is empty in the dev database.

```text
evidence:       { title: str, year: int, ids: {…}, number: int, … }     # media_item facts at the time
original:       copy of metadata_item.original
choices:        [ candidate without "candidate" key ]                  # library_review_proposals(outcome)
previous_edits: copy of metadata_item.local_edits
```

**Writers:** `http/admin/metadata.rs:290–293` (`decide`), trigger function `library_review_archive` (`0003_library_review.sql:42`).
**Query sites:** none. `http/admin/metadata.rs:216` reads only `operation` and `occurred_at`.
**Embedded ids:** entity ids in `original.entity_id` and `choices[].id`; external ids in `evidence.ids`.

### `media_progress.reading_state`

**Class:** (b). Per-medium state next to the generic `position`. Play counts and timestamps here drive sorting and mixes.

```text
{ music:  { play_count: int, last_played_at: timestamptz, observed_at: timestamptz },
  video:  { files: [uuid], observed_at: timestamptz, unknown_position: bool },
  audio:  { … },            # struct Plays, books and audiobooks (http/client/reading.rs:78)
  reader: { … },            # struct Saved, reader locator
  active: bool,
  fraction: num }
```

**Writers:** `http/client/progress/music.rs:92–114` (`jsonb_set(reading_state, '{music}', … || jsonb_build_object(...))`) · `http/client/progress/video.rs:272–291` (`jsonb_set($6, '{video,observed_at}', …)`, `reading_state -> 'video' || …`) · `http/client/reading.rs:486–491` (whole `ReadingState`).
**Query sites:**
`http/client.rs:335–336` (`#>> '{music,play_count}'`, `'{music,last_played_at}'`), `:341`, `:344`, `:481` (`-> 'active' = 'true'`) ·
`http/client/browse.rs:1006–1007` (`? 'fraction'`, `->> 'fraction'`), `:1013` (`-> 'active'`) ·
`http/client/browse/media.rs:68`, `:72` (`#>> '{music,last_played_at}'`) ·
`http/client/browse/unstarted.sql:11` (`-> 'active'`) ·
`http/client/music_counts.sql:3–4`, `:12` (`#>> '{music,play_count}'`, `'{music,last_played_at}'`, `#>`) ·
`http/client/progress.rs:160`, `:163` (`-> 'active'`) ·
`http/client/progress/music.rs:103–104`, `:112–114` (`-> 'music'`, `#>> '{music,observed_at}'`, `'{music,play_count}'`, `'{music,last_played_at}'`) ·
`http/client/progress/video.rs:33–35` (`#> '{video,files}' ? f.id::text`, `#> '{video,unknown_position}'`, `#>> '{video,observed_at}'`), `:283–291` (same paths) ·
`http/playback/intent/versions.rs:121` (`#> '{video,files}' ? f.id::text`) ·
`http/profile/history.rs:57–58` (`#>> '{music,…}'`) ·
`http/sonic/mixes.rs:82`, `:84`, `:118`, `:453` (`#>> '{music,last_played_at}'`) ·
`http/client/reading.rs:177`, `:326` (whole).
**Embedded ids:** `video.files[]` holds `library_file.id` values (the preferred versions).

### `playback.plan`

**Class:** (b) + (d). The serialized `Plan` (`http/playback/plan.rs:247`) plus two state objects that later requests update. The table is empty in the dev database.

```text
{ action: str, reasons: [str], duration_ms: int, container: str, video_codec: str, audio_codec: str,
  video: int|null, audio: int|null, subtitle: int|null, height: int, width: int, kbps: int, channels: int,
  quality, quality_options: [], source_dynamic_range, stream_start_ms: int, subtitle_vtt: bool,
  subtitle_delivery, external_subtitle?, copy_audio: bool, audio_sample_rate?, passthrough: bool,
  tone_map: bool, client_tone_mapping: bool, deinterlace: bool, workload: str, output?, burn_subtitle: bool,
  adaptive: bool, renditions: [ … ],
  _intent: { item_id: uuid, file_id: uuid, part_index: int, parts: [VideoPart], context, profile,
             audio_track: int|null, subtitle_track: int|null, selected_tracks, consecutive: int,
             following: uuid|null, last_observed_at: timestamptz },     # video sessions
  _audio:  { item_id: uuid, observed_at: timestamptz, listened_ms: int, counted: bool } }   # audio sessions
```

**Writers:** `http/playback/mod.rs:489` (`issue`; `_audio` at `:417`, `_intent` via `http/playback/intent/mod.rs:128`), `:645–647` (`jsonb_set(plan, '{reasons}', …)`) · `http/playback/progressive.rs:71–73` · `http/client/progress/music.rs:80` (`jsonb_set(plan, '{_audio}', …)`) · `http/client/progress/video.rs:338` (`jsonb_set(plan, '{_intent,last_observed_at}', …)`) · `http/playback/intent/transition.rs:416–417`.
**Query sites:**
`http/files.rs:202` (`->> 'action' = 'direct'`) ·
`http/client/progress/music.rs:44` (`->> 'duration_ms'`), `:46–48` (`#>> '{_audio,observed_at}'`, `'{_audio,listened_ms}'`, `'{_audio,counted}'`), `:60` (`#>> '{_audio,item_id}' = i.id::text`) ·
`http/client/progress/video.rs:140` (`-> '_intent'`), `:152`, `:216` (`? '_intent'`), `:212` (`#>> '{_intent,last_observed_at}'`) ·
`http/playback/intent/transition.rs:79` (`-> '_intent'`), `:83` (`#>> '{_intent,item_id}'` as join key), `:86` (`? '_intent'`), `:416–417` (`#> '{_intent,last_observed_at}'`), `:421` (`-> '_intent' = $5`) ·
`http/playback/mod.rs:440` (`(plan -> '_intent') - 'last_observed_at'`), `:456` (`-> '_intent' = $2`), `:469` (`#>> '{_intent,item_id}'`), `:646` (`-> 'reasons' ? 'pipeline_failover'`) ·
`http/playback/progressive.rs:72` (same as `:646`) ·
`http/playback/tracks/discovery.rs:162` (`#>> '{_intent,item_id}'` as join key).
**Embedded ids:** `_intent.item_id` and `_audio.item_id` (`media_item.id`), `_intent.file_id` and `parts[]` (`library_file.id`), `_intent.following` (next item).

### `profile_entry.value`

**Class:** (b) for collections, queue and bookmarks; (c) for preferences. The key and value shape depend on `section`.

| Section | `key` | `value` |
| --- | --- | --- |
| `preferences` | preference name, for example `homeRows`, `subtitles`, `audioLanguage` | bool, string, number, `[ {id: str, shown: bool} ]` (`homeRows`) or `{on: bool, preset: str, gains: [num × 10]}` (equalizer) |
| `saved`, `loved`, `subscriptions` | reference | `true` |
| `reactions` | reference | `-1` or `1` |
| `playlists` | collection key | `{ name: str, tracks: [reference] }` |
| `lists` | collection key | `{ name: str, items: [single id] }` |
| `book_bookmarks` | reference | `[ { at: num, label: str } ]` (max 100) |
| `audio_bookmarks` | `<reference>@<position>` | `{ parent: reference, item: reference, title: str, at: int }` |
| `queue` | `active` | `{ items: [reference], index: int, purpose?: "album_playback", visible_current?: uuid, shuffle?: { seed?: int, original: [uuid], added: [uuid] }, music?: { seed: uuid, remaining: int, approximate: bool }, song_page?: { view, group, library_id: uuid, id: uuid, list, sort, order, limit, offset }, removed?: [uuid] }` |

A reference (`http/profile/media.rs:12`) is text of one to three UUIDs joined by `/`: a single id, `show/episode`, `podcast/episode` or `artist/album/track`.
A single id can also be an audiobook chapter id: a `library_file.id`, or a v8 UUID that keeps the file id's first 6 bytes.
`item_id` stores the resolved id. For a feed-podcast audio bookmark it is a `listen_episode.id`, not a `media_item.id`.

**Writers:** `http/profile.rs:481` (`change`) · `http/profile/ops.rs:566` (`Store.save`), `:636`, `:708` (`Store.loved`) · `http/profile/forget.rs:55` (deletes).
**Query sites:**
view `profile_playable_reference` (`0001_heya.sql:665`: `-> 'items'`, `-> 'tracks'`, `->> 'item'`) and through it trigger functions `browse_catalog_changed`, `browse_file_changed`, `browse_source_changed` (`string_to_array(ref, '/')`, `left(ref, 13)`) ·
`http/client/browse/saved.rs:85`, `:219` (`->> 'name'`, `-> 'items'`), `:231` (`jsonb_array_elements_text(c.items)`) ·
`http/client/browse.rs:1564` (`jsonb_array_elements_text(u.value -> 'tracks')`), `:1632` (`value::text` of `homeRows`) ·
`http/client/browse/home.rs:171`, `http/events.rs:125` (`homeRows` whole) ·
`http/profile/ops.rs:583` (`->> 'name'`), `:1115–1116` (`-> 'song_page'`, `jsonb_array_length(value -> 'items')`, `? 'song_page'`) ·
`http/playback/tracks.rs:470–471` (`jsonb_typeof(value) = 'string'`) ·
`http/playback/tracks/discovery.rs:157` (`value #>> '{}'`) ·
`http/playback/intent/mod.rs:135` (`value = 'true'::jsonb`) ·
`http/profile.rs:258`, `:322`, `:446`, `http/profile/ops.rs:554` (whole).
**Embedded ids:**

- `queue.items[]`: references. `queue.visible_current`: a canonical id, possibly a chapter. `queue.shuffle.original[]`, `.added[]`, `queue.removed[]`: canonical ids. `queue.music.seed`: a track id. `queue.song_page.library_id`, `.id`: a library and an item.
- `playlists.tracks[]`: track references, including composites.
- `lists.items[]`: single ids.
- `audio_bookmarks`: `parent` and `item` references; the key repeats `item`.
- Keys of `saved`, `loved`, `reactions`, `subscriptions` and `book_bookmarks` are references. `item_id` anchors them.

### `profile_cursor.revisions`

**Class:** (d). The section revisions that a client has seen.

```text
{ preferences, saved, loved, reactions, playlists, lists, book_bookmarks, audio_bookmarks,
  subscriptions, queue: int }
```

**Writers:** `http/profile/changes.rs:191` (`store_cursor`).
**Query sites:** `http/profile/changes.rs:77` (whole), `:174` (`revisions = $4`) · unique index `profile_cursor_snapshot` (`0001_heya.sql:1368`) includes the whole document.

### `progress_undo.entries`

**Class:** (d). Prior progress rows for a ten-minute undo.

```text
scope catalog: [ { id: uuid, ms: int, done: bool, hidden: bool, stamp: timestamptz|null } ]
scope podcast: [ { id: uuid, ms: int, done: bool, stamp: timestamptz|null } ]
```

**Writers:** `http/bulk.rs:110` (`receipt!` with `jsonb_agg` of `jsonb_build_object` rows) · `http/client/reading.rs:656` (`watched`).
**Query sites:** `http/bulk.rs:165`, `:180` (`jsonb_to_recordset` in `restore`), `:194` (whole) · `http/client/reading.rs:683` (whole).
**Embedded ids:** `id` is a `media_item.id` (catalog) or a `listen_episode.id` (podcast).

### `sonic_profile.details`

**Class:** (b). Analysis output. Tempo, key, tags and loudness are filtered in SQL.

```text
{ model: str, analyzed_ms: int, active_start_ms: int, active_end_ms: int, bpm: num|null, key: str|null,
  mono_lufs: num, mono_true_peak: num, waveform: [num], recovered_audio: bool 1%,
  mix: { integrated_lufs: num, true_peak_dbtp: num } | null,
  inference: { provider: str, styles: [ { name: str, score: num } ],
               tags: { danceability, mood_acoustic, mood_aggressive, mood_electronic, mood_happy,
                       mood_party, mood_relaxed, mood_sad, voice: num },
               timings: { <backend>: { us: int, cosine: num, verified: bool } } } }
```

**Writers:** `sonic/queue.rs:196` (`process`), `:183` (`jsonb_set(details, '{mix}', $2)`), `:80` (`jsonb_set(…, '{mix}', 'null')`), `:32` (`details - 'mix'`).
**Query sites:**
`http/sonic/discovery.rs:157`, `:177` (`#>> '{inference,tags,voice}'`), `:161–164` (`jsonb_array_elements(details #> '{inference,styles}')`, `->> 'score'`, `->> 'name'`), `:167–168` (`-> 'inference' -> 'tags' ->> tag`), `:173–176` (`->> 'bpm'`, `->> 'key'`) ·
`http/playback/loudness.rs:44–45` (`-> 'mix'`, `jsonb_typeof`) ·
`sonic/mod.rs:205–206` (`#>> '{inference,provider}'`, `#> '{inference,timings}'`) ·
`sonic/queue.rs:33`, `:146` (`-> 'mix' = 'null'`), `:62`, `:81` (`? 'mix'`), `:143` (`->> 'recovered_audio'`) ·
`http/sonic.rs:192` (whole) · `diagnostics.rs:85` (`IS NOT NULL`).
**Embedded ids:** none.

### `river_job.args`

**Class:** (b). River job arguments. Heya joins and deletes jobs by the library id inside them.

| Kind | `args` |
| --- | --- |
| `library_scan` | `{ id: uuid (library), allow_empty: bool, reprobe: bool, verify: bool }` |
| `library_process` | `{ id: uuid (library) }` |
| `library_probe` | `{ library_id: uuid, limit: int }` |
| `detect_markers` | `{ id: uuid }` (library, per `library/remove.rs`) |
| `sonic_analysis` | `{ id: uuid (library) }` |
| `maintenance` | `{ name: str (task_schedule.name) }` |
| `probe` | `{}` |

**Writers:** the `riverqueue` client from `library/mod.rs`, `library/deferred.rs`, `library/markers/mod.rs`, `sonic/queue.rs` and `scheduler/mod.rs`.
**Query sites:** `http/admin/operations.rs:238` and `http/events.rs:139`, `:144` (`coalesce(args ->> 'library_id', args ->> 'id')`) · `library/deferred.rs:250` (`args ->> 'id'`) · `library/remove.rs:117–118` · `library/watch.rs:108` · trigger function `admin_subject` (`args ->> 'id'`) · River's GIN index `river_job_args_index`.
**Embedded ids:** the library id (`id` or `library_id`), the task name.

### River-owned columns

`river_job.metadata` (River bookkeeping; Heya workers record `output` counters such as `inspected`, `reused`, `failed`), `river_job.errors jsonb[]` and `river_queue.metadata` (always `{}` here) belong to River.
Heya SQL does not read them.

## 4. Integrity findings

### 4.1 References without a foreign key

"Always a real row?" states whether the code guarantees that the target exists. "Dev orphans" counts rows whose target is missing now.

| Column | Holds | Points at | Always a real row? | Dev orphans |
| --- | --- | --- | --- | --- |
| `metadata_item.local_id` | text | `media_item.id::text`; free text for CLI lookups (`metadata.rs:134`) | No. `library/remove.rs` deletes library bindings by hand. | 0 of 7,803 (all are item UUIDs) |
| `metadata_item.(entity_id, language)` | uuid, text | `metadata_snapshot` | Intended. Code deletes a snapshot only when no binding uses it (`metadata/snapshots.rs:61`, `:156`). | 0 of 7,659 |
| `metadata_replacement.(entity_id, language)` | uuid, text | `metadata_snapshot` | Intended | 0 of 0 |
| `metadata_hierarchy_source.entity_id` | uuid | `metadata_snapshot.entity_id` (not unique without `language`) | No | 1 of 1 |
| `browse_item.library_id`, `parent_id` | uuid | `library.id`, `media_item.id` | Copies kept by triggers | 0 of 9,252 / 0 of 8,416 |
| `browse_item.(credit_entity, credit_language)` | uuid, text | `metadata_display_link` | Copies kept by triggers | 0 of 886 |
| `profile_entry.item_id` | uuid | `media_item.id` or `listen_episode.id` | At write time only. `forget_library` deletes on library removal. | 0 of 1 |
| `profile_entry.key` and references in `value` | text, jsonb | `media_item`, chapter ids from `library_file`, `listen_podcast`, `listen_episode` | At write time only. Reads filter hidden references (`Entry.visible`). | 0 of 50 (via `profile_playable_reference`) |
| `progress_undo.target` | uuid | `media_item.id` (scope `catalog`) or `listen_podcast.id` (scope `podcast`) | No. Rows live ten minutes. | 0 of 0 |
| `scan_run.job_id` | bigint | `river_job.id` | No. River prunes finished jobs. | 0 of 8 |
| `task_run.job_id` (primary key) | bigint | `river_job.id` | No | 0 of 21 |
| `marker_run.job_id` (primary key) | bigint | `river_job.id` | No. Cleanup deletes rows without a job (`scheduler/tasks.rs:141`). | 0 of 0 |
| `sonic_profile.job_id` (unique) | bigint | `river_job.id` | No | 0 of 233 |
| `sonic_profile.stamp` | text | `library_file.stamp` | No. A 30-day cleanup removes stamps that `sonic_source` no longer lists. | **13 of 233** |
| `sonic_search.library_id` | uuid | `library.id` | `library/remove.rs:131` deletes by hand | 0 of 1,760 |
| `sonic_search.(library_id, stamp)` | uuid, text | `library_file` | Kept by triggers | 0 of 1,760 |
| `river_job.args.id` / `args.library_id` | jsonb | `library.id` | No. Removal deletes queued jobs only. | **2 of 17** library jobs, **13 of 459** `sonic_analysis` (all completed) |
| `admin_event.subject` | text | eight tables chosen by `action` prefix | No. Audit outlives rows; `subject_name` keeps a label. | **9 of 10** `library.*`/`sonic.*`, **2 of 7** `user.*`/`session.*`/`metadata.*`/`playback.*`, 0 of 126 `scan.*`, 0 of 38 `task.*`/`job.*` |
| `media_progress.reading_state.video.files[]` | jsonb | `library_file.id` | No | 0 of 2 |
| `playback.plan._intent.item_id`, `.file_id`, `_audio.item_id` | jsonb | `media_item.id`, `library_file.id` | Row dies with its ticket, which cascades from `library_file` | table empty |
| `library_file.companions[].path` | jsonb | `library_file (library_id, path)` | Rewritten by each scan | 0 of 235,364 |
| `profile_operation.collection_id` | text | `profile_entry.key` of a playlist or list (uncertain) | No | not measured |
| `skip_marker.stamp`, `reference_stamp`, `episode_signature.stamp`, `file_ticket.stamp` | text | `library_file.stamp` at write time | Version pins. A mismatch means stale data, by design. | not applicable |
| `river_job.queue` | text | `river_queue.name` | River-owned | not measured |

These columns hold external ids and have no local parent table: `metadata_snapshot.entity_id`, `metadata_snapshot.pending_request`, `metadata_item.request_id`, `metadata_sync.private_id`, `metadata_sync.catalog_id`, `metadata_recovery.stream_id`, `library_review_event.previous_entity`, `browse_credit.person`, `browse_item.collection_id`.

These columns are paging cursors, not references: `library_maintenance.after_id`, `metadata_hierarchy_job.after_id`, `metadata_recovery.after_id`, `after_language`, `scope_after`.

The removal audit reports a deadlock risk for an FK on `sonic_search.library_id`. A finishing analysis would hold the search lock and wait on the library row lock. No test confirms this.

### 4.2 Foreign keys without a supporting index

A cascade or a parent update scans the whole child table when no index starts with the FK columns.

| Child column | Parent | Rule | Existing index on the table | Effect |
| --- | --- | --- | --- | --- |
| `media_progress.item_id` | `media_item` | CASCADE | PK `(account_id, item_id)` | Each deleted item scans `media_progress`. |
| `file_ticket.file_id` | `library_file` | CASCADE | `file_ticket_session (session_digest)` | Each deleted file scans `file_ticket`. |
| `library_access.library_id` | `library` | CASCADE | PK `(account_id, library_id)` | Library deletion scans grants (small table). |
| `marker_run.library_id` | `library` | CASCADE | PK `(job_id)` | Library deletion scans `marker_run`. |
| `admin_event.actor_id` | `account` | SET NULL | `admin_event_retention`, `library_review_activity` | Account deletion scans the audit log. |

### 4.3 Other orphans and leftovers in the dev database

| Finding | Count |
| --- | --- |
| `metadata_snapshot` rows that no binding, replacement or hierarchy source uses | 1 of 7,648 |
| `metadata_display_link` rows whose (entity, language) no binding uses | 1 of 885 |
| `media_item` rows with `available = false` (never deleted by code) | 24 of 9,276 |
| `metadata_item` rows whose item is unavailable | 24 |
| `library_bootstrap_chunk` rows without a production writer | 2,894 (57 MB) |
| `library.last_report` that differs from the latest `scan_run.report` | 0 of 6 (deferred processing can merge new counters later) |

No code deletes single `media_item` or `library_file` rows. Unpublished items stay with `available = false`. Retired and missing files stay. Only library deletion removes them, through cascades.

### 4.4 What a library deletion removes

`library/remove.rs` runs one transaction. It deletes what cascades cannot reach, then deletes the `library` row.

**Reached by `ON DELETE CASCADE` from `library` (25 tables):**

| Depth | Tables |
| --- | --- |
| 1 | `library_access`, `library_bootstrap`, `library_file`, `library_file_work`, `library_maintenance`, `library_smb_proof`, `marker_run`, `media_item`, `scan_run` |
| 2 | `browse_item`, `episode_signature`, `file_ticket`, `library_bootstrap_branch`, `library_bootstrap_chunk`, `library_entry`, `library_review_decision`, `library_review_event`, `media_progress`, `media_source`, `metadata_hierarchy_job`, `skip_marker` |
| 3 | `library_bootstrap_branch_chunk`, `metadata_changed_scope`, `metadata_hierarchy_source`, `playback` |

**Deleted by hand in `library/remove.rs` before the library row:**

| Step | Table | Rule in code | Then cascades to |
| --- | --- | --- | --- |
| `http/profile/forget.rs` `forget_library` | `profile_entry`, `library_access` | entries whose `item_id` is in the library; bumps `profile_revision` | — |
| `:84` | `progress_undo` | scope `catalog` and `target` in the library | — |
| `:92` | `metadata_snapshot` | snapshots that this library's bindings use and no other binding uses | `metadata_display_link`, `browse_credit` |
| `:98` | `metadata_item` | `local_id` joins an item of the library | `metadata_replacement` |
| `:105` | `sonic_profile` | stamps used by this library and no other library | `sonic_projection`, `sonic_search` |
| `:115` | `river_job` | queued states only, matched on `args ->> 'id'` or `args ->> 'library_id'` | — |
| `:131` (after the library row) | `sonic_search` | `library_id` | — |

**Left behind:**

- `river_job` rows that are running or finished keep the library id in `args`.
- `admin_event` rows keep the library id in `subject` and the name in `subject_name`.
- `metadata_snapshot` and `sonic_profile` rows that another library or a CLI binding still uses (by design).
- Media ids inside playlists, named lists and the queue (`profile_entry.value`). `forget_library` deletes only entries whose `item_id` is in the library (`http/profile/forget.rs:55`). Its doc comment states that reads hide members that no longer resolve.
- Files on disk in artwork folders are removed after commit (`forget_artwork`), outside the transaction.

## 5. Redundancy and denormalization

| Data | Duplicates | Kept in sync by | Drift risk |
| --- | --- | --- | --- |
| `browse_item` (30 derived columns) | `media_item` (kind, parent, library, title, year), `metadata_item.local_edits`, `metadata_snapshot.edition`, `metadata_display_link.details`, `library_file.probe` facts | 13 triggers on `media_item`, `media_source`, `library_file`, `metadata_item`, `metadata_snapshot`, `metadata_display_link` that call `browse_refresh`, `browse_refresh_sources`, `browse_refresh_members` | Writes that bypass triggers (`session_replication_role`, bulk loads). Rules exist twice: in `browse_source` and in client SQL (see below). The dev database shows no drift. |
| `browse_credit` | `metadata_display_link.details.cast[]` and `crew[]`; its `credit` jsonb repeats `person` and `name` | Trigger `refresh_credits` (delete and re-insert per link) | Low. No primary key, so duplicates are possible if the function changes. |
| `sonic_projection`, `sonic_search` | Hashes of `sonic_profile.embedding`, filtered by `library_file` state | Triggers `sonic_project_profile`, `sonic_index_*_files` and function `sonic_refresh_search` under an advisory lock | Library deletion and stamp changes depend on the triggers and on `library/remove.rs`. |
| `library.last_report` | Latest `scan_run.report` | `library/scan.rs:905–907`, then merged by `library/deferred.rs:666` | The two diverge after deferred processing by design. |
| `library_file_work.library_id`, `.path` | `library_file.library_id`, `.path` | `library/scan.rs` writes both | A path change between scan and processing. |
| `metadata_item.payload` | `original` plus `key`, which equals the `intent` column | `metadata/*` writers | Seven code sites test `payload - 'key' = original`. |
| `metadata_item.outcome.request_id`, `.entity_id` | Columns `request_id`, `entity_id` | `metadata/items.rs` `apply` | Low. |
| `media_item.ids` | `library_entry.ids` with renamed keys | `library/catalog.rs` `publish` | Key names differ between the two maps. |
| `media_item.title` and other titles | Three title rules: `browse_source` uses local edit, then snapshot title, then item title. `http/client.rs:329` uses local edit, then item title. `http/client/artwork/library.rs:28–29` uses local edit, snapshot title, item title. | Separate SQL in each module | The same item can show different titles. Whether Rust display code reconciles them was not verified. |
| `profile_entry.item_id` | The resolved id of `key` or `value` | `http/profile*.rs` at write time | Stale when the catalog changes; reads re-resolve. |
| `listen_episode.position_ms`, `finished` | The catalog keeps progress in `media_progress` | Separate code paths (`http/listen/store.rs`, `http/bulk.rs`) | Two progress models. |
| `library.visibility_revision`, `listen_podcast.visibility_revision` | Counters derived from catalog changes | Triggers `browse_catalog_changed`, `browse_file_changed`, `browse_source_changed`, `profile_catalog_deleted`, `profile_feed_membership` | Triggers search `profile_playable_reference` with string matching on references. |
| `task_run.outcome`, `scan_run.stage` | `river_job.state` | Heya workers; admin pages use `coalesce(r.outcome, j.state, 'interrupted')` | The job row can disappear first. |
| `admin_event.subject_name` | Name of the subject row at insert time | Trigger `label_admin_event` | Intended snapshot. |
| `file_ticket.stamp`, `skip_marker.stamp`, `episode_signature.stamp` | `library_file.stamp` | Written once | Intended version pins. |
| `smb_server` writes | Same SQL in `smb/saved.rs` and `http/admin/smb.rs` | Code duplication, not schema | The two copies can diverge. |
| `library_bootstrap_chunk` | Replaced by `library_bootstrap_branch_chunk` | No production writer | Dead data (57 MB in dev). |
| Indexes `scan_history`, `scan_latest` | Identical `(library_id, id DESC)` | — | Extra write cost. |

## 6. Naming and consistency notes

**Identifier types**

- Most keys are `uuid`. `admin_event.id`, `scan_run.id` and `library_review_event.seq` use `bigint GENERATED ALWAYS AS IDENTITY`. River uses `bigint` sequences.
- Ids stored as `text`: `metadata_item.local_id`, `metadata_replacement.local_id`, `admin_event.subject`, `browse_credit.person`, `browse_item.collection_id`, `profile_entry.key`, `profile_operation.collection_id`.
- `bytea` keys: `login_session.digest` is the primary key while `login_session.id` is a unique public id. `file_ticket.session_digest` and `playback.ticket` reference digests, not ids.
- Composite natural keys recur: `(entity_id, language)` in six metadata tables, `(stamp, version)` in three Sonic tables.

**Column names for references**

- The same target appears under many names: `item_id`, `scope_id` (hierarchy), `season_id`, `target`, `local_id`, `subject`, `after_id`, `credit_entity`.
- `skip_marker` uses `file_id` and `reference_id` for two files. `browse_item` uses `credit_entity` and `credit_language` where other tables use `entity_id` and `language`.

**Overloaded names**

| Name | Meanings |
| --- | --- |
| `key` | `media_item.key` (natural key in a library), `profile_entry.key` (reference or preference name), `payload.key` (lookup intent) |
| `details` | `metadata_display_link.details` (display links), `sonic_profile.details` (analysis) |
| `revision` | `library_file.revision` (volume bytes), `metadata_snapshot.revision` (upstream revision), `profile_revision.revision` (counter), `metadata_display_link.revision` |
| `version` | `sonic_profile.version` (model, text), `episode_signature.version` (int), `profile_cursor.version` (smallint), `library_maintenance.version` (uuid concurrency token) |
| `generation` | `library_file_work.generation` (bigint), `metadata_display_link.generation`, `metadata_hierarchy_job.generation` (uuid tokens) |
| `position` | `media_progress.position` (unit varies), `media_source.position` (part order), `listen_episode.position_ms` |
| `stamp` | file content identity (text), not a timestamp |

**Units and time**

- All timestamps are `timestamptz`. Names mostly end in `_at`. Exceptions: `due`, `next_run`, `next_poll`, `next_batch`, `missing_since`.
- Durations mix units: `duration_ms`, `runtime_ms`, `tail_ms`, `listen_episode.duration_seconds`, `library_file.modified_ns`, ffprobe strings in seconds inside `probe`.
- `media_progress.position` has a `unit` column (`ms`, `page`, `chapter`, `character`).

**State and enumerations**

- CHECK constraints exist for `library.kind`, `library_file.class`, `metadata_item.state`, `task_run.outcome`, `profile_revision.section`, `media_progress.unit`.
- No CHECK exists for `media_item.kind`, `browse_item.kind`, `scan_run.stage`, `library_file.issue` or any `error_code` column. `playback.plan.action` lives in JSON.
- `library` has ten boolean columns. Four are workflow flags (`indexed`, `sonic_pending`, `scan_catalog_dirty`, `refresh_metadata`), the rest are settings.
- Soft deletion differs by table: `media_item.available`, `library_file.retired` plus `missing_since`, `listen_podcast.subscribed`, `metadata_snapshot.wanted`.
- Four singleton tables use `singleton boolean PRIMARY KEY CHECK (singleton)`: `metadata_sync`, `metadata_recovery`, `profile_receipt_pruning`, `service_identity`.

**Other**

- `profile_entry.loved_ordinal` serves one section of a generic table.
- Three columns use `COLLATE "C"`: `browse_item.sort_title`, `browse_item.release_date`, `library_file_work.path`. `library_file.path` uses the default collation.
- `browse_item.release_date` is `text` (`YYYY[-MM[-DD]]`), not `date`.
- Prefixes group most domains: `library_*`, `metadata_*`, `profile_*`, `listen_*`, `browse_*`, `sonic_*`. These tables follow no prefix: `media_item`, `media_source`, `media_progress`, `playback`, `file_ticket`, `skip_marker`, `episode_signature`, `marker_run`, `scan_run`, `task_run`.

## 7. Open questions for the designer

Each question lists the options seen in the current code. None is a recommendation.

1. **Queue.** Keep one JSON document per account (`profile_entry` section `queue`), or store queue entries as rows (account, position, target)? Rows allow FKs and partial updates. JSON keeps atomic replacement and shuffle state together.
2. **Media references.** Keep the `a/b/c` reference string, or store a canonical target plus context columns (series, album, artist)? Should chapter ids become rows that reference `library_file`?
3. **Profile store.** Keep the generic `section/key/value` table, or give each section its own table (saved, loved, reactions, playlists with tracks, lists with items, bookmarks, preferences)?
4. **External ids.** Keep `ids` maps in JSON, add typed columns per provider, or add one table `(owner, scheme, value)` shared by `library_entry`, `media_item` and snapshots? Which providers need indexed lookup (MusicBrainz, TMDB, IMDb)?
5. **People and credits.** Should credits reference a local `person` table keyed by the Heya Metadata person id? Or stay a derived copy per display link?
6. **Probe status.** Should `pending`, `rescan_required`, inspector version, `sample_decoded`, `error` and `encrypted` become columns on `library_file` or on a probe table? Should duration, container and stream summaries become columns or a stream table, with raw ffprobe output kept separately or dropped?
7. **Metadata binding key.** Should bindings reference `media_item.id` as a uuid FK with cascade? Where do CLI lookups for non-library items go?
8. **Snapshot lifetime.** Should bindings reference snapshots by FK with a garbage-collection job, or should code keep deleting unreferenced snapshots?
9. **Job links.** Should Heya own a run table that references its rows by FK and treat River job ids as external? Should `scan_run`, `task_run` and `marker_run` merge into one run history?
10. **Content stamps.** Should a content table keyed by stamp own `sonic_profile`, `episode_signature` and `skip_marker`? Or should they reference `library_file.id`?
11. **Browse read model.** Keep the trigger-maintained `browse_item`, maintain it from application code, or replace it with a materialized view? Which columns must stay sortable and filterable?
12. **Audit subjects.** Keep `subject text` plus a captured name, or use typed nullable FK columns per target with `ON DELETE SET NULL`?
13. **Playback state.** Should `_intent` and `_audio` become columns or a session-state table? Is playback history needed after the ticket expires?
14. **Play counts.** Should music play count and last played time become columns, or a play history table? Should preferred video versions become a join table?
15. **Sonic analysis.** Which fields need columns: tempo, key, mood tags, style scores, mix loudness?
16. **Podcast progress.** Should feed episodes share one progress model with catalog items? Should feed podcasts become catalog items?
17. **Removed media.** Should unavailable items and retired or missing files be kept, archived or purged? For how long?
18. **Polymorphic targets.** Should `progress_undo.target` and `profile_entry.item_id` split into one column per target type?
19. **Enumerations.** Use CHECK constraints, Postgres enums or lookup tables for kinds, states, stages, issues and error codes?
20. **Legacy storage.** Drop `library_bootstrap_chunk`, the `mount` storage mode (`smb_url`, used by 4 of 6 dev libraries) and duplicate indexes, or keep them for migration?

## 8. Source

### Method

1. Ran `pg_dump --schema-only` and catalog queries against `heya` on `127.0.0.1:5470` with `default_transaction_read_only=on`.
2. Counted rows exactly with `count(*)` and measured `pg_total_relation_size` on 2026-12-20.
3. Sampled up to 1,500 random rows per jsonb column and summarized keys and types. Ran exact key counts for `probe`, `ids`, `edition` kinds and `local_edits`.
4. Ran orphan and drift queries for every reference without an FK.
5. Searched `backend/src`, its `.sql` files and `backend/migrations` with Gortex text search for SQL writes, reads and jsonb operators.
6. Compared migration checksums in `_sqlx_migrations` with the files in `backend/migrations`. All five match.
7. Verified the embedded-id list from the library-removal audit against `http/profile/media.rs`, `http/profile/entry.rs` and `http/client/browse.rs`.

No query wrote to the database. No code or schema changed.

### Uncertain or not determined

- `library_bootstrap_chunk` has no production writer in the current code. Its 2,894 rows probably come from an earlier version.
- The meaning of `profile_operation.collection_id` comes from its name and `http/profile/ops.rs:484`; the code was not read in full.
- The inner shapes of `reading_state.audio`, `reading_state.reader` and `probe.book` come from type names only.
- `playback`, `progress_undo` and `library_review_event` are empty in the dev database. Their shapes come from code.
- The `probe` keys `error`, `encrypted` and `reader_unavailable` do not occur in the dev data. Their writers come from code.
- Writer and reader lists name the main modules. Tests and Python harnesses are not listed.
- Index usage counts come from statistics that were never reset. Treat "53 unused indexes" as a weak signal.
- The deadlock risk of an FK on `sonic_search.library_id` comes from the removal audit and is not tested.
- The code handles a `media_item` kind `podcast` (`http/profile/media.rs` `podcast_child`), but `library.kind` has no podcast kind. Where such rows come from was not determined.
- Orphan counts describe the dev database only, not production.

### Files

- Schema: `backend/migrations/0001_heya.sql` to `0005_library_storage.sql`.
- Code: `backend/src`, including `http/client/browse/unstarted.sql`, `http/client/music_counts.sql` and `http/client/episode_progress.sql`.
- River schema: owned by the `riverqueue` crate (`db.rs:24` runs `PostgresMigrator::migrate_up`).

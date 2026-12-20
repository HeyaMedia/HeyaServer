-- Heya media server. River manages its own queue schema.

-- Extensions

-- Narrow, indexed projection. Scans, corrections and metadata refreshes update it
-- in their own transaction. No provider JSON or file probes in the search index.
CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE EXTENSION IF NOT EXISTS unaccent;

-- Tables

-- Each service has its own database, including its own River queue.
CREATE TABLE service_identity (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    service text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- One upstream catalogue per Heya installation. Local item IDs and edits
-- never leave this database. Scanning only has to commit an intent.
CREATE TABLE metadata_item (
    local_id text PRIMARY KEY CHECK (length(local_id) BETWEEN 1 AND 512),
    intent uuid NOT NULL UNIQUE,
    original jsonb NOT NULL,
    payload jsonb NOT NULL,
    state text NOT NULL CHECK(state IN ('queued','pending','ready','needs_selection','no_match','failed','deleted')),
    request_id uuid,
    outcome jsonb,
    error_code text,
    attempts integer NOT NULL DEFAULT 0,
    due timestamptz NOT NULL DEFAULT now(),
    entity_id uuid,
    language text,
    local_edits jsonb NOT NULL DEFAULT '{}',
    CHECK ((entity_id IS NULL) = (language IS NULL)),
    identity_rechecks smallint NOT NULL DEFAULT 0 CHECK (identity_rechecks BETWEEN 0 AND 2)
);

-- This row doubles as a durable, coalescing refresh intent. A feed page can
-- commit before an HTTP read without losing work if the process crashes.
CREATE TABLE metadata_snapshot (
    entity_id uuid NOT NULL,
    language text NOT NULL,
    actual_language text,
    revision bigint,
    edition jsonb,
    etag text,
    wanted boolean NOT NULL DEFAULT true,
    reset_revision boolean NOT NULL DEFAULT false,
    due timestamptz NOT NULL DEFAULT now(),
    attempts integer NOT NULL DEFAULT 0,
    error_code text,
    checked_at timestamptz,
    pending_request uuid,
    PRIMARY KEY (entity_id,language)
);

CREATE TABLE metadata_sync (
    singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),
    origin text,
    private_id uuid,
    private_after bigint NOT NULL DEFAULT 0,
    catalog_id uuid,
    catalog_after bigint NOT NULL DEFAULT 0,
    next_poll timestamptz NOT NULL DEFAULT now(),
    last_sync_at timestamptz,
    last_error_at timestamptz,
    last_activity_at timestamptz,
    last_activity jsonb
);

-- A null next_run pauses automatic dispatch. Manual runs leave it alone.
CREATE TABLE task_schedule (
    name text PRIMARY KEY,
    expression text NOT NULL,
    next_run timestamptz
);

-- Keep history even after River retires the corresponding jobs.
CREATE TABLE task_run (
    job_id bigint PRIMARY KEY,
    name text NOT NULL REFERENCES task_schedule,
    queued_at timestamptz NOT NULL DEFAULT now(),
    started_at timestamptz,
    finished_at timestamptz,
    outcome text CHECK (outcome IN ('completed','failed','cancelled','interrupted')),
    affected bigint
);

CREATE TABLE library (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    name text NOT NULL UNIQUE CHECK (length(trim(name)) BETWEEN 1 AND 160),
    kind text NOT NULL CHECK (kind IN ('movies','tv','anime','music','books','audiobooks')),
    root_path text NOT NULL UNIQUE,
    link_root text,
    scanned_at timestamptz,
    last_report jsonb,
    watch boolean NOT NULL DEFAULT false,
    scheduled boolean NOT NULL DEFAULT false,
    enrich boolean NOT NULL DEFAULT false,
    upstream boolean NOT NULL DEFAULT false,
    indexed boolean NOT NULL DEFAULT false,
    sonic boolean NOT NULL DEFAULT false,
    sonic_pending boolean NOT NULL DEFAULT false,
    refresh_metadata boolean NOT NULL DEFAULT false,
    smb_url text,
    scan_catalog_dirty boolean NOT NULL DEFAULT false,
    scan_catalog_changes bigint NOT NULL DEFAULT 0,
    scan_catalog_window bigint NOT NULL DEFAULT 4096,
    visibility_revision bigint NOT NULL DEFAULT 0,
    CONSTRAINT library_smb_settings CHECK (
        smb_url IS NULL OR (smb_url LIKE 'smb://%' AND link_root IS NULL AND NOT watch)
    )
);

-- Each visible path has its own identity, even when two links use the same bytes.
CREATE TABLE library_file (
    id uuid PRIMARY KEY,
    library_id uuid NOT NULL REFERENCES library ON DELETE CASCADE,
    path text NOT NULL CHECK (path <> '' AND left(path, 1) <> '/'),
    class text NOT NULL,
    asset text,
    size_bytes bigint NOT NULL CHECK (size_bytes >= 0),
    modified_ns bigint NOT NULL,
    stamp text NOT NULL,
    revision bytea NOT NULL,
    probe jsonb,
    sidecar jsonb,
    issue text,
    missing_since timestamptz,
    retired boolean NOT NULL DEFAULT false,
    object_key text,
    companions jsonb NOT NULL DEFAULT '[]',
    CONSTRAINT library_file_class_check CHECK (class IN ('primary','extra','nfo','plexmatch','artwork','subtitle','lyrics','index'))
);

-- Local observations stay separate from shared catalogue identities and user edits.
-- One file can contain multiple episodes. Film parts and chapters have separate files.
CREATE TABLE library_entry (
    file_id uuid PRIMARY KEY REFERENCES library_file ON DELETE CASCADE,
    title text NOT NULL CHECK (title <> ''),
    year integer,
    creator text,
    album text,
    artist text,
    disc integer,
    track integer,
    part integer,
    season integer,
    episodes integer[] NOT NULL,
    absolute integer,
    episode_title text,
    ids jsonb NOT NULL
);

CREATE TABLE media_item (
    id uuid PRIMARY KEY,
    library_id uuid NOT NULL REFERENCES library ON DELETE CASCADE,
    key text NOT NULL,
    kind text NOT NULL,
    parent_id uuid REFERENCES media_item DEFERRABLE INITIALLY DEFERRED,
    title text NOT NULL,
    creator text,
    year integer,
    disc integer,
    number integer,
    ids jsonb NOT NULL,
    available boolean NOT NULL DEFAULT true,
    absolute integer,
    UNIQUE (library_id,key)
);

CREATE TABLE media_source (
    item_id uuid NOT NULL REFERENCES media_item ON DELETE CASCADE,
    file_id uuid NOT NULL REFERENCES library_file ON DELETE CASCADE,
    position integer NOT NULL,
    PRIMARY KEY (item_id,file_id)
);

CREATE TABLE account (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    username text UNIQUE NOT NULL CHECK (length(username) BETWEEN 1 AND 100),
    password_hash text NOT NULL,
    enabled boolean NOT NULL DEFAULT true,
    is_admin boolean NOT NULL DEFAULT false
);

CREATE TABLE library_access (
    account_id uuid NOT NULL REFERENCES account ON DELETE CASCADE,
    library_id uuid NOT NULL REFERENCES library ON DELETE CASCADE,
    PRIMARY KEY (account_id,library_id)
);

CREATE TABLE login_session (
    digest bytea PRIMARY KEY,
    account_id uuid NOT NULL REFERENCES account ON DELETE CASCADE,
    expires_at timestamptz NOT NULL DEFAULT now() + interval '30 days',
    id uuid UNIQUE NOT NULL DEFAULT gen_random_uuid(),
    created_at timestamptz NOT NULL DEFAULT now(),
    client_name text CHECK (length(client_name) BETWEEN 1 AND 80)
);

CREATE TABLE file_ticket (
    digest bytea PRIMARY KEY,
    session_digest bytea NOT NULL REFERENCES login_session ON DELETE CASCADE,
    file_id uuid NOT NULL REFERENCES library_file ON DELETE CASCADE,
    stamp text NOT NULL,
    expires_at timestamptz NOT NULL DEFAULT now() + interval '4 hours'
);

CREATE TABLE media_progress (
    account_id uuid NOT NULL REFERENCES account ON DELETE CASCADE,
    item_id uuid NOT NULL REFERENCES media_item ON DELETE CASCADE,
    position bigint NOT NULL CHECK (position >= 0),
    unit text NOT NULL CHECK (unit IN ('ms','page','chapter','character')),
    finished boolean NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    continue_hidden boolean NOT NULL DEFAULT false,
    shelf_changed_at timestamptz NOT NULL DEFAULT now(),
    -- Older clients keep using position and unit without a locator.
    reading_state jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(reading_state) = 'object'),
    PRIMARY KEY (account_id,item_id)
);

-- A process can own several roles. Expire heartbeats after an unclean exit.
CREATE TABLE service_instance (
    id uuid PRIMARY KEY,
    version text NOT NULL,
    http boolean NOT NULL,
    worker boolean NOT NULL,
    cron boolean NOT NULL,
    metadata_configured boolean NOT NULL,
    started_at timestamptz NOT NULL DEFAULT now(),
    seen_at timestamptz NOT NULL DEFAULT now()
);

-- Keep failures and interrupted attempts independent of the last good inventory.
CREATE TABLE scan_run (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    library_id uuid NOT NULL REFERENCES library ON DELETE CASCADE,
    job_id bigint,
    backend_pid integer NOT NULL DEFAULT pg_backend_pid(),
    started_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    stage text NOT NULL DEFAULT 'walking',
    total bigint,
    processed bigint NOT NULL DEFAULT 0,
    report jsonb,
    error_code text
);

-- Only stable identifiers and controlled event names belong in this log.
CREATE TABLE admin_event (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    occurred_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    actor_id uuid REFERENCES account ON DELETE SET NULL,
    action text NOT NULL,
    subject text NOT NULL,
    subject_name text
);

-- Dropping a ticket also ends playback, including session and access revocation.
CREATE TABLE playback (
    id uuid PRIMARY KEY,
    ticket bytea UNIQUE NOT NULL REFERENCES file_ticket(digest) ON DELETE CASCADE,
    plan jsonb NOT NULL,
    boundaries bigint[] NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    last_read_at timestamptz,
    last_segment integer,
    seeks integer NOT NULL DEFAULT 0,
    delivered_bytes bigint NOT NULL DEFAULT 0,
    decoder text,
    encoder text,
    error_code text,
    last_segment_kbps bigint
);

CREATE TABLE sonic_profile (
    stamp text NOT NULL,
    version text NOT NULL,
    job_id bigint NOT NULL UNIQUE,
    created_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    elapsed_ms bigint,
    error_code text,
    details jsonb,
    fingerprint bytea,
    embedding real[] CHECK (cardinality(embedding)=1280),
    PRIMARY KEY (stamp,version)
);

-- Disposable ring of recent samples. A clean process exit removes its history.
CREATE UNLOGGED TABLE process_sample (
    instance_id uuid NOT NULL REFERENCES service_instance ON DELETE CASCADE,
    slot smallint NOT NULL CHECK (slot BETWEEN 0 AND 119),
    sampled_at timestamptz NOT NULL DEFAULT now(),
    cpu_percent real,
    resident_bytes bigint NOT NULL,
    total_bytes bigint NOT NULL,
    available_bytes bigint NOT NULL,
    video_jobs integer NOT NULL,
    PRIMARY KEY(instance_id,slot)
);

-- Local audio fingerprints can be reused across runs until a file changes.
CREATE TABLE episode_signature (
    file_id uuid PRIMARY KEY REFERENCES library_file ON DELETE CASCADE,
    stamp text NOT NULL,
    version integer NOT NULL,
    opening integer[] NOT NULL,
    ending integer[] NOT NULL,
    tail_ms bigint NOT NULL
);

CREATE TABLE skip_marker (
    file_id uuid NOT NULL REFERENCES library_file ON DELETE CASCADE,
    stamp text NOT NULL,
    reference_id uuid NOT NULL REFERENCES library_file ON DELETE CASCADE,
    reference_stamp text NOT NULL,
    season_id uuid NOT NULL REFERENCES media_item ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('intro','credits')),
    start_ms bigint NOT NULL CHECK(start_ms>=0),
    end_ms bigint NOT NULL CHECK(end_ms>start_ms),
    CHECK(file_id<>reference_id AND stamp<>reference_stamp),
    PRIMARY KEY (file_id,kind)
);

CREATE TABLE marker_run (
    job_id bigint PRIMARY KEY,
    library_id uuid NOT NULL REFERENCES library ON DELETE CASCADE,
    processed integer NOT NULL DEFAULT 0,
    reused integer NOT NULL DEFAULT 0,
    failed integer NOT NULL DEFAULT 0,
    detected integer NOT NULL DEFAULT 0
);

CREATE TABLE browse_item (
    id uuid PRIMARY KEY REFERENCES media_item ON DELETE CASCADE,
    library_id uuid NOT NULL,
    kind text NOT NULL,
    parent_id uuid,
    title text NOT NULL,
    year int,
    rating real,
    genres text[] NOT NULL,
    terms text NOT NULL,
    added_at timestamptz NOT NULL DEFAULT now(),
    changed_at timestamptz NOT NULL DEFAULT now(),
    sort_title text COLLATE "C" NOT NULL DEFAULT '',
    release_date text COLLATE "C",
    critic_rating real,
    audience_rating real,
    content_rating text,
    countries text[] NOT NULL DEFAULT '{}',
    studios text[] NOT NULL DEFAULT '{}',
    collection_id text,
    collection_name text,
    credit_entity uuid,
    credit_language text,
    unmatched boolean NOT NULL DEFAULT false,
    runtime_ms bigint,
    duration_ms bigint,
    resolution bigint,
    bitrate bigint,
    uhd boolean NOT NULL DEFAULT false,
    hdr boolean NOT NULL DEFAULT false,
    dolby_vision boolean NOT NULL DEFAULT false,
    hdr10_plus boolean NOT NULL DEFAULT false,
    atmos boolean NOT NULL DEFAULT false,
    duplicates boolean NOT NULL DEFAULT false
);

CREATE TABLE metadata_hierarchy_job (
    scope_id uuid PRIMARY KEY REFERENCES media_item ON DELETE CASCADE,
    generation uuid NOT NULL DEFAULT gen_random_uuid(),
    after_id uuid,
    links jsonb,
    due timestamptz DEFAULT now(),
    attempts integer NOT NULL DEFAULT 0,
    error_code text
);

CREATE TABLE profile_revision (
    account_id uuid NOT NULL REFERENCES account ON DELETE CASCADE,
    section text NOT NULL,
    revision bigint NOT NULL DEFAULT 0 CHECK (revision >= 0),
    PRIMARY KEY (account_id, section),
    CONSTRAINT profile_revision_section_check CHECK (section IN (
        'preferences', 'saved', 'loved', 'reactions', 'playlists', 'lists',
        'book_bookmarks', 'audio_bookmarks', 'subscriptions', 'queue'
    ))
);

CREATE TABLE profile_entry (
    account_id uuid NOT NULL,
    section text NOT NULL,
    key text NOT NULL CHECK (length(key) BETWEEN 1 AND 160),
    value jsonb NOT NULL,
    -- The validated catalog anchor for entries that refer to one media item.
    -- Keep private state through catalog changes and check availability on reads.
    item_id uuid,
    row_id uuid NOT NULL DEFAULT gen_random_uuid(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, section, key),
    loved_ordinal smallint NOT NULL DEFAULT 0 CHECK (loved_ordinal BETWEEN 0 AND 499),
    UNIQUE (account_id, section, row_id),
    FOREIGN KEY (account_id, section)
        REFERENCES profile_revision ON DELETE CASCADE
);

CREATE TABLE sonic_projection (
    stamp text NOT NULL,
    version text NOT NULL,
    bands smallint[] NOT NULL CHECK (cardinality(bands) = 16),
    PRIMARY KEY (stamp, version),
    FOREIGN KEY (stamp, version) REFERENCES sonic_profile ON DELETE CASCADE
);

CREATE TABLE sonic_search (
    library_id uuid NOT NULL,
    version text NOT NULL,
    band smallint NOT NULL,
    bucket smallint NOT NULL,
    stamp text NOT NULL,
    PRIMARY KEY (library_id, version, band, bucket, stamp),
    FOREIGN KEY (stamp, version) REFERENCES sonic_projection ON DELETE CASCADE
);

-- One reusable, revision-bound display bundle per local metadata snapshot.
CREATE TABLE metadata_display_link (
    entity_id uuid NOT NULL,
    language text NOT NULL,
    actual_language text NOT NULL,
    revision bigint NOT NULL CHECK (revision > 0),
    generation uuid NOT NULL DEFAULT gen_random_uuid(),
    details jsonb CHECK (jsonb_typeof(details) = 'object' AND octet_length(details::text) <= 262144),
    due timestamptz DEFAULT now(),
    attempts integer NOT NULL DEFAULT 0,
    error_code text,
    PRIMARY KEY (entity_id, language),
    FOREIGN KEY (entity_id, language) REFERENCES metadata_snapshot ON DELETE CASCADE
);

-- Index cast and crew once per catalog revision. Visibility always comes
-- from the local library and its account grants at read time.
CREATE TABLE browse_credit (
    entity_id uuid NOT NULL,
    language text NOT NULL,
    person text NOT NULL,
    name text NOT NULL,
    terms text NOT NULL,
    credit jsonb NOT NULL,
    department text NOT NULL,
    FOREIGN KEY(entity_id,language) REFERENCES metadata_display_link ON DELETE CASCADE
);

CREATE TABLE library_bootstrap (
    library_id uuid PRIMARY KEY REFERENCES library(id) ON DELETE CASCADE,
    root_stamp text NOT NULL,
    next_entry bigint NOT NULL DEFAULT 0 CHECK (next_entry >= 0),
    root_identity text
);

CREATE TABLE library_bootstrap_chunk (
    library_id uuid NOT NULL REFERENCES library_bootstrap(library_id) ON DELETE CASCADE,
    batch_start bigint NOT NULL,
    chunk_index integer NOT NULL,
    files jsonb NOT NULL,
    skipped jsonb NOT NULL,
    PRIMARY KEY (library_id, batch_start, chunk_index)
);

CREATE TABLE library_bootstrap_branch (
    library_id uuid NOT NULL REFERENCES library_bootstrap(library_id) ON DELETE CASCADE,
    name text NOT NULL CHECK (name <> '' AND name NOT IN ('.','..') AND position('/' IN name)=0),
    fingerprint text NOT NULL,
    PRIMARY KEY (library_id, name)
);

CREATE TABLE library_bootstrap_branch_chunk (
    library_id uuid NOT NULL,
    name text NOT NULL,
    chunk_index integer NOT NULL CHECK (chunk_index >= 0),
    files jsonb NOT NULL,
    skipped jsonb NOT NULL,
    PRIMARY KEY (library_id, name, chunk_index),
    FOREIGN KEY (library_id, name)
        REFERENCES library_bootstrap_branch(library_id, name) ON DELETE CASCADE
);

CREATE TABLE listen_radio (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id uuid NOT NULL REFERENCES account ON DELETE CASCADE,
    stream_url text NOT NULL CHECK (octet_length(stream_url) BETWEEN 1 AND 2048),
    title text NOT NULL CHECK (length(title) BETWEEN 1 AND 240),
    genre text,
    description text,
    favorite boolean NOT NULL DEFAULT false,
    UNIQUE (account_id, stream_url)
);

CREATE TABLE listen_podcast (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id uuid NOT NULL REFERENCES account ON DELETE CASCADE,
    feed_url text NOT NULL CHECK (octet_length(feed_url) BETWEEN 1 AND 2048),
    title text NOT NULL CHECK (length(title) BETWEEN 1 AND 240),
    publisher text NOT NULL,
    summary text NOT NULL,
    image_url text,
    language text,
    subscribed boolean NOT NULL DEFAULT true,
    fetched_at timestamptz NOT NULL DEFAULT now(),
    visibility_revision bigint NOT NULL DEFAULT 0,
    UNIQUE (account_id, feed_url)
);

CREATE TABLE listen_episode (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    podcast_id uuid NOT NULL REFERENCES listen_podcast ON DELETE CASCADE,
    source_key text NOT NULL,
    title text NOT NULL CHECK (length(title) BETWEEN 1 AND 240),
    summary text NOT NULL,
    published_at timestamptz,
    duration_seconds integer CHECK (duration_seconds BETWEEN 1 AND 604800),
    audio_url text NOT NULL CHECK (octet_length(audio_url) BETWEEN 1 AND 2048),
    ordinal integer NOT NULL CHECK (ordinal >= 0),
    seen_at timestamptz NOT NULL DEFAULT now(),
    position_ms bigint NOT NULL DEFAULT 0 CHECK (position_ms BETWEEN 0 AND 604800000),
    finished boolean NOT NULL DEFAULT false,
    progress_at timestamptz,
    UNIQUE (podcast_id, source_key)
);

-- Share outbound pacing across backend instances without holding a transaction
-- while a feed is fetched.
CREATE TABLE listen_outbound (
    account_id uuid PRIMARY KEY REFERENCES account ON DELETE CASCADE,
    next_at timestamptz NOT NULL
);

CREATE TABLE profile_operation (
    account_id uuid NOT NULL REFERENCES account ON DELETE CASCADE,
    op_id uuid NOT NULL,
    request_hash bytea NOT NULL CHECK (octet_length(request_hash) = 32),
    collection_id text,
    applied_revision bigint NOT NULL CHECK (applied_revision >= 0),
    unchanged boolean NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, op_id)
);

CREATE TABLE profile_receipt_pruning (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    issued_before timestamptz NOT NULL DEFAULT '-infinity'
);

CREATE TABLE profile_cursor (
    account_id uuid NOT NULL REFERENCES account ON DELETE CASCADE,
    cursor uuid NOT NULL DEFAULT gen_random_uuid(),
    version smallint NOT NULL,
    scope text NOT NULL,
    revisions jsonb NOT NULL,
    expires_at timestamptz NOT NULL DEFAULT (now() + interval '7 days'),
    PRIMARY KEY (account_id, cursor)
);

CREATE TABLE library_file_work (
    file_id uuid PRIMARY KEY REFERENCES library_file(id) ON DELETE CASCADE,
    library_id uuid NOT NULL REFERENCES library(id) ON DELETE CASCADE,
    generation bigint NOT NULL,
    path text COLLATE "C" NOT NULL,
    sidecar boolean NOT NULL,
    parse_entry boolean NOT NULL,
    probe_required boolean NOT NULL,
    probe boolean NOT NULL,
    force_probe boolean NOT NULL,
    verify boolean NOT NULL,
    due timestamptz,
    attempts smallint NOT NULL DEFAULT 0,
    error_code text
);

-- Keep only the latest reversible change for each account and target.
CREATE TABLE progress_undo (
    account_id uuid NOT NULL REFERENCES account ON DELETE CASCADE,
    scope text NOT NULL CHECK (scope IN ('catalog','podcast')),
    target uuid NOT NULL,
    token uuid NOT NULL DEFAULT gen_random_uuid(),
    applied_at timestamptz NOT NULL DEFAULT now(),
    entries jsonb NOT NULL CHECK (jsonb_typeof(entries)='array'),
    PRIMARY KEY (account_id,scope,target)
);

-- Functions and views

CREATE FUNCTION record_run_event() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_TABLE_NAME = 'scan_run' THEN
        INSERT INTO admin_event(action,subject)
        VALUES ('scan.' || CASE WHEN TG_OP='INSERT' THEN 'started' ELSE NEW.stage END, NEW.id::text);
    ELSE
        INSERT INTO admin_event(action,subject)
        VALUES ('task.' || coalesce(NEW.outcome,'queued'), NEW.job_id::text);
    END IF;
    RETURN NEW;
END $$;

-- Only current music files can supply a profile. Several library paths may
-- refer to the same physical file. Its stamp changes on replacement or edit.
CREATE VIEW sonic_source AS
SELECT f.library_id, f.id AS file_id, f.stamp, i.id AS track, i.parent_id AS album,
       a.parent_id AS artist
FROM library_file f
JOIN library l ON l.id=f.library_id AND l.kind='music'
JOIN media_source s ON s.file_id=f.id
JOIN media_item i ON i.id=s.item_id AND i.kind='track' AND i.available
JOIN media_item a ON a.id=i.parent_id AND a.available
WHERE f.class='primary' AND f.missing_since IS NULL AND NOT f.retired
    AND f.probe->'streams' @> '[{"codec_type":"audio"}]'::jsonb AND NOT f.probe ? 'error';

-- Capture names at action time. A later rename or deletion must not label a
-- different record. Only copy display fields, never paths or credentials.
CREATE FUNCTION admin_subject() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    CASE split_part(NEW.action,'.',1)
        WHEN 'library','sonic' THEN
            SELECT name INTO NEW.subject_name FROM library WHERE id=NEW.subject::uuid;
        WHEN 'user' THEN
            SELECT username INTO NEW.subject_name FROM account WHERE id=NEW.subject::uuid;
        WHEN 'metadata' THEN
            SELECT title INTO NEW.subject_name FROM media_item WHERE id=NEW.subject::uuid;
        WHEN 'scan' THEN
            IF NEW.action='scan.requested' THEN
                SELECT l.name INTO NEW.subject_name FROM river_job j
                    JOIN library l ON l.id=(j.args->>'id')::uuid WHERE j.id=NEW.subject::bigint;
            ELSE
                SELECT l.name INTO NEW.subject_name FROM scan_run r JOIN library l
                    ON l.id=r.library_id WHERE r.id=NEW.subject::bigint;
            END IF;
        WHEN 'task' THEN
            SELECT name INTO NEW.subject_name FROM task_run WHERE job_id=NEW.subject::bigint;
        WHEN 'job' THEN
            SELECT kind INTO NEW.subject_name FROM river_job WHERE id=NEW.subject::bigint;
        WHEN 'session' THEN
            SELECT a.username INTO NEW.subject_name FROM login_session s
                JOIN account a ON a.id=s.account_id WHERE s.id=NEW.subject::uuid;
        WHEN 'playback' THEN
            SELECT a.username INTO NEW.subject_name FROM playback p JOIN file_ticket t ON t.digest=p.ticket
                JOIN login_session s ON s.digest=t.session_digest JOIN account a ON a.id=s.account_id
                WHERE p.id=NEW.subject::uuid;
        ELSE NEW.subject_name:=NEW.subject;
    END CASE;
    RETURN NEW;
END $$;

CREATE FUNCTION browse_fold(value text) RETURNS text LANGUAGE sql STABLE PARALLEL SAFE AS $$
    SELECT trim(regexp_replace(lower(unaccent(value)), '[^[:alnum:]]+', ' ', 'g'))
$$;

-- The server validates profile references before saving them. New catalog
-- and feed IDs cannot already be in a profile. A previously hidden chapter
-- or a composite reference can become visible again after a rescan.
CREATE VIEW profile_playable_reference AS
SELECT account_id, section, ref
FROM profile_entry e
CROSS JOIN LATERAL jsonb_array_elements_text(
    CASE section WHEN 'queue' THEN value->'items' WHEN 'playlists' THEN value->'tracks'
        WHEN 'audio_bookmarks' THEN jsonb_build_array(value->>'item')
        ELSE jsonb_build_array(key) END
) AS refs(ref)
WHERE section IN ('queue','audio_bookmarks','playlists','loved','reactions');

CREATE FUNCTION browse_publish() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM browse_refresh(array_agg(id)) FROM published;
    RETURN NULL;
END $$;

CREATE FUNCTION browse_binding() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM browse_refresh(array_agg(id)) FROM media_item WHERE id::text=coalesce(NEW.local_id,OLD.local_id);
    RETURN NULL;
END $$;

CREATE FUNCTION browse_snapshot() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM browse_refresh(array_agg(i.id)) FROM media_item i JOIN metadata_item m ON m.local_id=i.id::text
    WHERE m.entity_id=coalesce(NEW.entity_id,OLD.entity_id) AND m.language=coalesce(NEW.language,OLD.language);
    RETURN NULL;
END $$;

-- A scope is one ordered list of siblings. An absolute-order season is a
-- local container for episodes whose actual season is not known.
CREATE VIEW metadata_hierarchy_parent AS
SELECT s.id AS scope_id, s.library_id, s.kind, s.number, s.ids,
       b.local_id AS binding_id, b.entity_id, b.language,
       p.edition->'record' AS record
FROM media_item s JOIN library l ON l.id=s.library_id
JOIN metadata_item b ON b.local_id=(
    CASE WHEN s.kind='season' AND s.number IS NULL THEN s.parent_id ELSE s.id END)::text
JOIN metadata_snapshot p USING(entity_id,language)
WHERE s.kind IN ('tv','anime','season','artist','album') AND s.available AND l.enrich
    AND b.state='ready' AND p.edition IS NOT NULL
    AND EXISTS (
        SELECT FROM media_item owner
        WHERE owner.id::text=b.local_id AND owner.available AND owner.library_id=s.library_id
    );

CREATE VIEW metadata_hierarchy_child AS
SELECT i.id, i.parent_id, i.kind, i.title, i.creator, i.year, i.disc, i.number, i.absolute
FROM media_item i LEFT JOIN metadata_item b ON b.local_id=i.id::text
WHERE i.available AND i.parent_id IS NOT NULL
    AND i.kind IN ('season','episode','track','album')
    AND (i.kind='album' OR i.number IS NOT NULL)
    AND (b.local_id IS NULL OR (b.state='no_match' AND b.error_code='parent_required'
        AND b.entity_id IS NULL AND b.local_edits='{}' AND b.payload-'key'=b.original));

-- Eight 10-bit locality-sensitive bands and one alternate bucket per band.
-- Sparse signed sums give a deterministic projection without a custom
-- PostgreSQL extension. Only exact cosine scores leave the search service.
CREATE FUNCTION sonic_bands(v real[]) RETURNS smallint[]
LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE AS $$
DECLARE
    hashes smallint[] := ARRAY[]::smallint[];
    alternatives smallint[] := ARRAY[]::smallint[];
    band integer;
    bit integer;
    base integer;
    i integer;
    value real;
    closest real;
    flip integer;
    bucket integer;
BEGIN
    FOR band IN 0..7 LOOP
        closest := 'Infinity'::real;
        flip := 1;
        bucket := 0;
        FOR bit IN 0..9 LOOP
            base := (band * 10 + bit) * 16;
            value := 0;
            FOR i IN 0..7 LOOP
                -- 137 is coprime to 1280. Each dimension appears once.
                value := value + v[1 + ((base + i * 2) * 137 + 239) % 1280]
                               - v[1 + ((base + i * 2 + 1) * 137 + 239) % 1280];
            END LOOP;
            IF value >= 0 THEN
                bucket := bucket | (1 << bit);
            END IF;
            IF abs(value) < closest THEN
                closest := abs(value);
                flip := 1 << bit;
            END IF;
        END LOOP;
        hashes := array_append(hashes, bucket::smallint);
        alternatives := array_append(alternatives, (bucket # flip)::smallint);
    END LOOP;
    RETURN hashes || alternatives;
END $$;

CREATE FUNCTION sonic_indexable(class text, missing_since timestamptz, retired boolean, probe jsonb)
RETURNS boolean LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT class = 'primary' AND missing_since IS NULL AND NOT retired
        AND probe->'streams' @> '[{"codec_type":"audio"}]'::jsonb
        AND NOT probe ? 'error' AND probe->>'encrypted' IS DISTINCT FROM 'true'
$$;

CREATE FUNCTION sonic_publish_projection() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF NEW.embedding IS NOT DISTINCT FROM OLD.embedding THEN RETURN NULL; END IF;
    ELSIF NEW.embedding IS NULL THEN
        RETURN NULL;
    END IF;
    -- Serialize projection publication with batches that change file stamps.
    -- The API never acquires this lock.
    PERFORM pg_advisory_xact_lock(hashtext('heya.sonic.search'));
    DELETE FROM sonic_projection WHERE stamp = NEW.stamp AND version = NEW.version;
    IF NEW.embedding IS NOT NULL THEN
        INSERT INTO sonic_projection VALUES (NEW.stamp, NEW.version, sonic_bands(NEW.embedding));
        INSERT INTO sonic_search
        SELECT DISTINCT f.library_id, p.version, b, p.bands[b], p.stamp
        FROM sonic_projection p JOIN library_file f USING (stamp)
        JOIN library l ON l.id = f.library_id AND l.kind = 'music'
        CROSS JOIN generate_series(1, 8) b
        WHERE p.stamp = NEW.stamp AND p.version = NEW.version
            AND sonic_indexable(f.class, f.missing_since, f.retired, f.probe);
    END IF;
    RETURN NULL;
END $$;

CREATE TYPE sonic_library_stamp AS (library_id uuid, stamp text);

CREATE FUNCTION sonic_refresh_search(affected sonic_library_stamp[]) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF affected IS NULL THEN RETURN; END IF;
    PERFORM pg_advisory_xact_lock(hashtext('heya.sonic.search'));

    DELETE FROM sonic_search s USING unnest(affected) a
    WHERE s.library_id = a.library_id AND s.stamp = a.stamp
        AND NOT EXISTS (SELECT FROM library_file f WHERE f.library_id = a.library_id AND f.stamp = a.stamp
            AND sonic_indexable(f.class, f.missing_since, f.retired, f.probe));

    INSERT INTO sonic_search
    SELECT a.library_id, p.version, b, p.bands[b], p.stamp
    FROM unnest(affected) a JOIN sonic_projection p USING (stamp)
    CROSS JOIN generate_series(1, 8) b
    WHERE EXISTS (SELECT FROM library_file f JOIN library l ON l.id = f.library_id AND l.kind = 'music'
        WHERE f.library_id = a.library_id AND f.stamp = a.stamp
        AND sonic_indexable(f.class, f.missing_since, f.retired, f.probe))
    ON CONFLICT DO NOTHING;
END $$;

CREATE FUNCTION sonic_search_files() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM sonic_refresh_search(array_agg(DISTINCT (f.library_id, f.stamp)::sonic_library_stamp))
        FROM active_files f JOIN library l ON l.id = f.library_id AND l.kind = 'music'
        WHERE sonic_indexable(f.class, f.missing_since, f.retired, f.probe);
    ELSIF TG_OP = 'DELETE' THEN
        PERFORM sonic_refresh_search(array_agg(DISTINCT (f.library_id, f.stamp)::sonic_library_stamp))
        FROM previous_files f
        WHERE sonic_indexable(f.class, f.missing_since, f.retired, f.probe);
    ELSE
        PERFORM sonic_refresh_search((
            WITH changed AS (
                SELECT old_file.library_id old_library, old_file.stamp old_stamp,
                    new_file.library_id new_library, new_file.stamp new_stamp,
                    sonic_indexable(old_file.class, old_file.missing_since, old_file.retired, old_file.probe) AS old_active,
                    sonic_indexable(new_file.class, new_file.missing_since, new_file.retired, new_file.probe) AS new_active
                FROM previous_files old_file JOIN active_files new_file USING (id)
                JOIN library l ON l.id = new_file.library_id AND l.kind = 'music'
            )
            SELECT array_agg(DISTINCT (library_id, stamp)::sonic_library_stamp)
            FROM changed c
            CROSS JOIN LATERAL (VALUES (old_library, old_stamp, old_active),
                (new_library, new_stamp, new_active)) f(library_id, stamp, active)
            WHERE f.active AND (c.old_library, c.old_stamp, c.old_active)
                IS DISTINCT FROM (c.new_library, c.new_stamp, c.new_active)
        ));
    END IF;
    RETURN NULL;
END $$;

CREATE VIEW metadata_display_binding AS
SELECT i.id, i.library_id, l.enrich, s.entity_id, s.language, s.actual_language, s.revision
FROM media_item i JOIN library l ON l.id=i.library_id
JOIN metadata_item m ON m.local_id=i.id::text
JOIN metadata_snapshot s USING (entity_id, language)
WHERE i.available AND m.state='ready' AND s.edition IS NOT NULL
    AND s.actual_language IS NOT NULL AND s.revision>0 AND NOT s.reset_revision
    AND (i.kind=s.edition#>>'{record,detail,kind}' AND i.kind IN ('movie','tv','anime','artist')
        OR i.kind='album' AND s.edition#>>'{record,detail,kind}' IN ('release_group','release'));

CREATE FUNCTION browse_credits(doc jsonb) RETURNS TABLE(person text,name text,terms text,credit jsonb,department text)
LANGUAGE sql STABLE AS $$
    SELECT DISTINCT c->>'person', c->>'name', browse_fold(c->>'name'), c, field
    FROM unnest(ARRAY['cast','crew']) field
    CROSS JOIN LATERAL jsonb_array_elements(CASE WHEN jsonb_typeof(doc->field)='array'
        THEN doc->field ELSE '[]' END) c
    WHERE length(c->>'person') BETWEEN 1 AND 256 AND length(c->>'name') BETWEEN 1 AND 512
$$;

CREATE FUNCTION refresh_browse_credits() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM browse_credit WHERE entity_id=NEW.entity_id AND language=NEW.language;
    INSERT INTO browse_credit SELECT NEW.entity_id,NEW.language,c.* FROM browse_credits(NEW.details) c;
    RETURN NULL;
END $$;

CREATE VIEW visible_credit AS
SELECT b.library_id,b.id AS item_id,c.person,c.name,c.terms,c.credit,c.department
FROM metadata_display_binding b
JOIN metadata_display_link m USING(entity_id,language,actual_language,revision)
JOIN browse_credit c USING(entity_id,language);

CREATE FUNCTION browse_sort_title(preferred text, title text) RETURNS text
LANGUAGE sql STABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN key ~ '^[[:alpha:]]' THEN key ELSE ' '||key END
    FROM (SELECT coalesce(nullif(lower(unaccent(trim(preferred))), ''),
        regexp_replace(lower(unaccent(trim(title))), '^(the|an|a)[[:space:]]+', '')) AS key) t
$$;

CREATE FUNCTION browse_array(value jsonb) RETURNS jsonb
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN jsonb_typeof(value)='array' THEN value ELSE '[]'::jsonb END
$$;

CREATE FUNCTION browse_strings(value jsonb) RETURNS text[]
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT ARRAY(SELECT DISTINCT trim(x) FROM jsonb_array_elements_text(browse_array(value)) x
                 WHERE octet_length(trim(x)) BETWEEN 1 AND 256 ORDER BY trim(x))
$$;

CREATE FUNCTION browse_role(department text, credit jsonb) RETURNS text
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE
        WHEN department='cast' THEN 'actor'
        WHEN lower(credit->>'job') IN ('director','co-director') THEN 'director'
        WHEN lower(credit->>'job') IN ('writer','screenplay','story','teleplay','author','series composition') THEN 'writer'
        WHEN lower(credit->>'job') IN ('producer','co-producer','executive producer','associate producer') THEN 'producer'
    END
$$;

CREATE VIEW browse_source AS
SELECT i.id, i.library_id, i.kind, i.parent_id, local_data.title,
       CASE WHEN r->>'date' ~ '^[0-9]{4}' THEN left(r->>'date',4)::int ELSE i.year END AS year,
       rating, genres,
       browse_fold(concat_ws(' ',m.local_edits->>'title',r->>'title',i.title,i.creator,r->>'original_title',
           CASE WHEN i.kind IN ('artist','album','movie','tv','anime') THEN r->>'aliases' END, g::text)) terms,
       browse_sort_title(coalesce(nullif(m.local_edits->>'sort_title',''),r->>'sort_title'),local_data.title) AS sort_title,
       CASE WHEN r->>'date' ~ '^[0-9]{4}(-[0-9]{2}){0,2}$' THEN r->>'date' END AS release_date,
       critic_rating, audience_rating,
       coalesce(nullif(trim(m.local_edits->>'content_rating'),''), cert.label) AS content_rating,
       browse_strings(d->'countries') AS countries,
       browse_strings(link.details->'studios') AS studios,
       nullif(link.details#>>'{collection,id}','') AS collection_id,
       nullif(link.details#>>'{collection,label}','') AS collection_name,
       link.entity_id AS credit_entity, link.language AS credit_language,
       i.kind IN ('movie','tv','anime','artist','album','book','audiobook','episode','track')
           AND m.state IN ('no_match','needs_selection') AND m.entity_id IS NULL AS unmatched,
       CASE WHEN runtime ~ '^[1-9][0-9]{0,5}$' THEN runtime::bigint*60000 END AS runtime_ms
FROM media_item i
LEFT JOIN metadata_item m ON m.local_id=i.id::text
LEFT JOIN metadata_snapshot s USING(entity_id,language)
LEFT JOIN metadata_display_link link ON link.entity_id=s.entity_id AND link.language=s.language
    AND link.actual_language=s.actual_language AND link.revision=s.revision
    AND m.state='ready' AND NOT s.reset_revision
CROSS JOIN LATERAL (SELECT s.edition->'record' r, s.edition#>'{record,detail,data}' d) record_data
CROSS JOIN LATERAL (SELECT coalesce(nullif(m.local_edits->>'title',''),nullif(r->>'title',''),i.title) title,
    coalesce(d->>'runtime',d#>>'{runtimes,0}') runtime,
    coalesce(nullif(m.local_edits->'genres','null'),r->'genres') g) local_data
CROSS JOIN LATERAL (SELECT browse_strings(CASE WHEN jsonb_typeof(g)='array' THEN g ELSE r->'genres' END) genres) genre_data
CROSS JOIN LATERAL (
    SELECT (array_agg(score ORDER BY system NOT IN ('imdb','internet movie database'), n))[1] rating,
           (array_agg(score ORDER BY n) FILTER (WHERE system IN ('metacritic','rotten tomatoes')))[1] critic_rating,
           (array_agg(score ORDER BY system NOT IN ('imdb','internet movie database'), n)
               FILTER (WHERE system IN ('imdb','internet movie database','tmdb','rotten tomatoes audience')))[1] audience_rating
    FROM (
        SELECT (value/nullif(scale,0)*10)::real score, lower(system) system, n
        FROM ROWS FROM (jsonb_to_recordset(browse_array(r->'ratings')) AS (value float,scale float,system text))
             WITH ORDINALITY AS a(value,scale,system,n)
        WHERE value BETWEEN 0.000001 AND scale AND scale>0
    ) scores
) ratings
LEFT JOIN LATERAL (
    SELECT trim(label) label FROM (
        SELECT x->>'region' region,x->>'certification' label,x->>'format' format,x->>'date' date
        FROM jsonb_array_elements(browse_array(d->'releases')) x
        UNION ALL
        SELECT key,value,NULL,NULL FROM jsonb_each_text(
            CASE WHEN jsonb_typeof(d->'certifications')='object' THEN d->'certifications' ELSE '{}' END)
    ) labels
    WHERE length(trim(label)) BETWEEN 1 AND 120
    ORDER BY (upper(region)=upper(split_part(s.actual_language,'-',2))) DESC NULLS LAST,
             (region='US') DESC NULLS LAST, region, (format='3') DESC NULLS LAST, date, label
    LIMIT 1
) cert ON true
WHERE i.available;

CREATE FUNCTION browse_refresh(affected_ids uuid[]) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF coalesce(cardinality(affected_ids),0)=0 THEN RETURN; END IF;
    DELETE FROM browse_item b USING media_item i WHERE i.id=ANY(affected_ids) AND b.id=i.id AND NOT i.available;
    INSERT INTO browse_item (id,library_id,kind,parent_id,title,year,rating,genres,terms,sort_title,release_date,
        critic_rating,audience_rating,content_rating,countries,studios,collection_id,collection_name,
        credit_entity,credit_language,unmatched,runtime_ms)
    SELECT id,library_id,kind,parent_id,title,year,rating,genres,terms,sort_title,release_date,
        critic_rating,audience_rating,content_rating,countries,studios,collection_id,collection_name,
        credit_entity,credit_language,coalesce(unmatched,false),runtime_ms
    FROM browse_source WHERE id=ANY(affected_ids) ORDER BY id
    ON CONFLICT(id) DO UPDATE SET parent_id=excluded.parent_id,kind=excluded.kind,library_id=excluded.library_id,
        title=excluded.title,year=excluded.year,rating=excluded.rating,genres=excluded.genres,terms=excluded.terms,
        sort_title=excluded.sort_title,release_date=excluded.release_date,critic_rating=excluded.critic_rating,
        audience_rating=excluded.audience_rating,content_rating=excluded.content_rating,countries=excluded.countries,
        studios=excluded.studios,collection_id=excluded.collection_id,collection_name=excluded.collection_name,
        credit_entity=excluded.credit_entity,credit_language=excluded.credit_language,unmatched=excluded.unmatched,
        runtime_ms=excluded.runtime_ms,changed_at=clock_timestamp();
END $$;

CREATE FUNCTION browse_details_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM browse_refresh(array_agg(i.id)) FROM media_item i JOIN metadata_item m ON m.local_id=i.id::text
    WHERE m.entity_id=coalesce(NEW.entity_id,OLD.entity_id) AND m.language=coalesce(NEW.language,OLD.language);
    RETURN NULL;
END $$;

CREATE FUNCTION browse_probe_facts(probe jsonb)
RETURNS TABLE(duration_ms bigint,bitrate bigint,resolution bigint,uhd boolean,hdr boolean,
              dolby_vision boolean,hdr10_plus boolean,atmos boolean)
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN duration ~ '^[0-9]{1,9}(\.[0-9]{1,12})?$' THEN nullif(round(duration::numeric*1000),0)::bigint END,
           CASE WHEN rate ~ '^[1-9][0-9]{0,14}$' THEN rate::bigint END,
           max(CASE WHEN width>=3800 THEN greatest(height,2160) ELSE height END),
           bool_or(width>=3800 OR height>=2160),
           bool_or(pq OR dv OR plus),
           bool_or(dv), bool_or(plus), bool_or(atmos)
    FROM (SELECT probe#>>'{format,duration}' duration, probe#>>'{format,bit_rate}' rate) format
    LEFT JOIN LATERAL (
        SELECT CASE WHEN video AND stream->>'width' ~ '^[1-9][0-9]{0,4}$' THEN (stream->>'width')::bigint END width,
               CASE WHEN video AND stream->>'height' ~ '^[1-9][0-9]{0,4}$' THEN (stream->>'height')::bigint END height,
               video AND stream->>'color_transfer' IN ('smpte2084','arib-std-b67') pq,
               video AND EXISTS (SELECT FROM jsonb_array_elements(browse_array(stream->'side_data_list')) side
                   WHERE side ? 'dv_profile' OR lower(side->>'side_data_type') LIKE '%dovi%') dv,
               video AND EXISTS (SELECT FROM jsonb_array_elements(browse_array(stream->'side_data_list')) side
                   WHERE lower(side->>'side_data_type') ~ 'hdr10[+]|2094[ -]40') plus,
               stream->>'codec_type'='audio' AND lower(stream->>'profile') LIKE '%atmos%' atmos
        FROM jsonb_array_elements(browse_array(probe->'streams')) stream
        CROSS JOIN LATERAL (SELECT stream->>'codec_type'='video'
            AND stream#>>'{disposition,attached_pic}' IS DISTINCT FROM '1' video) type
    ) streams ON true
    GROUP BY duration,rate
$$;

CREATE FUNCTION browse_refresh_sources(affected_ids uuid[]) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF coalesce(cardinality(affected_ids),0)=0 THEN RETURN; END IF;
    -- Lock before reading files so concurrent source updates cannot publish older facts.
    PERFORM id FROM browse_item WHERE id=ANY(affected_ids) ORDER BY id FOR NO KEY UPDATE;
    WITH facts AS (
        SELECT b.id, max(t.duration_ms) FILTER (WHERE b.kind NOT IN ('tv','anime')) duration_ms,
               max(t.bitrate) bitrate, max(t.resolution) resolution, coalesce(bool_or(t.uhd),false) uhd,
               coalesce(bool_or(t.hdr),false) hdr, coalesce(bool_or(t.dolby_vision),false) dolby_vision,
               coalesce(bool_or(t.hdr10_plus),false) hdr10_plus, coalesce(bool_or(t.atmos),false) atmos,
               count(f.id)>count(DISTINCT (s.item_id,s.position)) FILTER (WHERE f.id IS NOT NULL) duplicates
        FROM browse_item b
        LEFT JOIN LATERAL (
            SELECT b.id
            UNION ALL
            SELECT e.id FROM browse_item season JOIN browse_item e ON e.parent_id=season.id AND e.kind='episode'
            WHERE b.kind IN ('tv','anime') AND season.parent_id=b.id AND season.kind='season'
        ) member ON true
        LEFT JOIN media_source s ON s.item_id=member.id
        LEFT JOIN library_file f ON f.id=s.file_id AND NOT f.retired AND f.missing_since IS NULL
        LEFT JOIN LATERAL browse_probe_facts(f.probe) t ON f.probe ?| ARRAY['format','streams']
            AND NOT (f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
        WHERE b.id=ANY(affected_ids)
        GROUP BY b.id
    )
    UPDATE browse_item b SET duration_ms=t.duration_ms,bitrate=t.bitrate,resolution=t.resolution,uhd=t.uhd,
        hdr=t.hdr,dolby_vision=t.dolby_vision,hdr10_plus=t.hdr10_plus,atmos=t.atmos,duplicates=t.duplicates,
        changed_at=clock_timestamp()
    FROM facts t WHERE b.id=t.id AND
        (b.duration_ms,b.bitrate,b.resolution,b.uhd,b.hdr,b.dolby_vision,b.hdr10_plus,b.atmos,b.duplicates)
        IS DISTINCT FROM (t.duration_ms,t.bitrate,t.resolution,t.uhd,t.hdr,t.dolby_vision,t.hdr10_plus,t.atmos,t.duplicates);
END $$;

CREATE FUNCTION browse_refresh_members(changed_ids uuid[]) RETURNS void LANGUAGE sql AS $$
    SELECT browse_refresh_sources(array_agg(DISTINCT id)) FROM (
        SELECT unnest(changed_ids) id
        UNION ALL
        SELECT season.parent_id FROM media_item e JOIN media_item season ON season.id=e.parent_id
        WHERE e.id=ANY(changed_ids) AND e.kind='episode' AND season.kind='season' AND season.parent_id IS NOT NULL
    ) affected
$$;

CREATE FUNCTION browse_source_changed() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE ids uuid[];
BEGIN
    IF TG_OP='DELETE' THEN
        SELECT array_agg(DISTINCT item_id) INTO ids FROM old_sources;
    ELSIF TG_OP='UPDATE' THEN
        SELECT array_agg(DISTINCT item_id) INTO ids FROM (
            SELECT item_id FROM old_sources UNION ALL SELECT item_id FROM new_sources
        ) changed;
    ELSE
        -- Pending audio files have no facts. A repeated position can still be a duplicate.
        SELECT array_agg(DISTINCT n.item_id) INTO ids FROM new_sources n
        JOIN browse_item b ON b.id=n.item_id JOIN library_file f ON f.id=n.file_id
        WHERE b.kind IN ('movie','episode') OR f.probe ?| ARRAY['format','streams']
           OR EXISTS (SELECT FROM media_source other WHERE other.item_id=n.item_id AND other.file_id<>n.file_id);
    END IF;
    PERFORM browse_refresh_members(ids);
    IF TG_OP='INSERT' THEN
        UPDATE library l SET visibility_revision=visibility_revision+1
        WHERE l.kind='audiobooks' AND EXISTS (
            SELECT FROM new_sources s JOIN media_item i ON i.id=s.item_id
            WHERE i.library_id=l.id AND i.available AND i.kind='audiobook'
              AND left(s.file_id::text,13) IN (
                  SELECT left(r.ref,13) FROM profile_playable_reference r
                  JOIN library_access a USING(account_id)
                  WHERE a.library_id=l.id AND r.section IN ('queue','audio_bookmarks')
              )
        );
    ELSIF TG_OP='DELETE' THEN
        UPDATE library l SET visibility_revision=visibility_revision+1
        WHERE l.kind='audiobooks' AND EXISTS (
            SELECT FROM old_sources s JOIN media_item i ON i.id=s.item_id
            WHERE i.library_id=l.id AND i.available AND i.kind='audiobook'
        );
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION browse_file_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM browse_refresh_members(array_agg(DISTINCT s.item_id))
    FROM new_files n JOIN old_files o USING(id) JOIN media_source s ON s.file_id=n.id
    WHERE (n.probe,n.retired,n.missing_since) IS DISTINCT FROM (o.probe,o.retired,o.missing_since);
    -- A file can disappear or lose an embedded chapter before its parent
    -- is republished. Keep profile queues and bookmarks in sync with both.
    UPDATE library l SET visibility_revision=visibility_revision+1
    WHERE l.kind='audiobooks' AND EXISTS (
        SELECT FROM new_files n JOIN old_files o USING(id)
        WHERE n.library_id=l.id AND (n.class='primary' OR o.class='primary')
          AND ((n.retired OR n.missing_since IS NOT NULL) <> (o.retired OR o.missing_since IS NOT NULL)
               OR (n.probe IS DISTINCT FROM o.probe AND
                   (n.probe->'chapters',n.probe#>'{format,duration}',n.probe->'error',n.probe->'encrypted')
                   IS DISTINCT FROM (o.probe->'chapters',o.probe#>'{format,duration}',o.probe->'error',o.probe->'encrypted')))
          -- Match both standalone IDs and the 48-bit source prefix of embedded IDs.
          AND left(n.id::text,13) IN (
              SELECT left(r.ref,13) FROM profile_playable_reference r
              JOIN library_access a USING(account_id)
              WHERE a.library_id=l.id AND r.section IN ('queue','audio_bookmarks')
          )
    );
    RETURN NULL;
END $$;

CREATE FUNCTION browse_catalog_changed() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE ids uuid[];
BEGIN
    PERFORM browse_refresh(array_agg(id)) FROM published;
    -- Changes in availability and membership affect the old and new series.
    WITH changed AS (
        SELECT n.id,n.kind,n.available,n.parent_id,o.kind old_kind,o.parent_id old_parent
        FROM published n JOIN previous o USING(id)
        WHERE (n.available,n.kind,n.parent_id) IS DISTINCT FROM (o.available,o.kind,o.parent_id)
    ), affected AS (
        SELECT id FROM changed WHERE available
        UNION ALL
        SELECT parent_id FROM changed WHERE kind='season'
        UNION ALL
        SELECT old_parent FROM changed WHERE old_kind='season'
        UNION ALL
        SELECT season.parent_id FROM changed c JOIN media_item season ON season.id=c.parent_id
        WHERE c.kind='episode' AND season.kind='season'
        UNION ALL
        SELECT season.parent_id FROM changed c JOIN media_item season ON season.id=c.old_parent
        WHERE c.old_kind='episode' AND season.kind='season'
    )
    SELECT array_agg(DISTINCT id) INTO ids FROM affected WHERE id IS NOT NULL;
    PERFORM browse_refresh_sources(ids);
    -- A scan may finish long before publication. Advance the profile feed in
    -- this transaction, only when references can resolve differently.
    UPDATE library SET visibility_revision=visibility_revision+1
    WHERE id IN (
        SELECT affected.library_id
        FROM published n JOIN previous o USING(id)
        CROSS JOIN LATERAL (VALUES (n.library_id), (o.library_id)) affected(library_id)
        WHERE (n.available OR o.available) AND (
            (n.available,n.library_id,n.kind) IS DISTINCT FROM (o.available,o.library_id,o.kind)
            OR (n.parent_id IS DISTINCT FROM o.parent_id AND EXISTS (
                SELECT FROM profile_playable_reference r JOIN library_access a USING(account_id)
                WHERE a.library_id=affected.library_id AND (
                    (r.section='audio_bookmarks' AND r.ref=n.id::text)
                    OR (strpos(r.ref,'/')>0 AND (
                        n.id::text=ANY(string_to_array(r.ref,'/'))
                        OR (n.kind='season' AND split_part(r.ref,'/',1) IN (n.parent_id::text,o.parent_id::text))
                    ))
                )
            ))
        )
    );
    RETURN NULL;
END $$;

CREATE FUNCTION profile_catalog_deleted() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE library SET visibility_revision=visibility_revision+1
    WHERE id IN (SELECT library_id FROM removed WHERE available);
    RETURN NULL;
END $$;

CREATE FUNCTION profile_feed_membership() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE listen_podcast SET visibility_revision=visibility_revision+1
    WHERE id IN (SELECT podcast_id FROM members);
    RETURN NULL;
END $$;

-- Indexes

CREATE INDEX metadata_item_queue ON metadata_item(due) WHERE state='queued';

CREATE UNIQUE INDEX metadata_item_request ON metadata_item(request_id) WHERE request_id IS NOT NULL;

CREATE INDEX metadata_item_pending ON metadata_item(request_id) WHERE state='pending';

CREATE INDEX metadata_binding ON metadata_item(entity_id,language) WHERE entity_id IS NOT NULL;

CREATE INDEX metadata_refresh ON metadata_snapshot(due) WHERE wanted;

CREATE INDEX task_history ON task_run (name, job_id DESC);

CREATE UNIQUE INDEX task_active ON task_run (name) WHERE finished_at IS NULL;

CREATE INDEX library_file_active ON library_file(library_id, class) WHERE missing_since IS NULL;

CREATE INDEX library_entry_title ON library_entry (lower(title), year);

CREATE INDEX library_entry_album ON library_entry (creator, album, disc, track) WHERE album IS NOT NULL;

CREATE UNIQUE INDEX current_library_path ON library_file(library_id,path) WHERE NOT retired;

CREATE INDEX media_siblings ON media_item(library_id,parent_id,number,title) WHERE available;

CREATE INDEX media_parent ON media_item(parent_id) WHERE available;

CREATE INDEX media_binding ON media_item((id::text));

CREATE INDEX media_source_file ON media_source(file_id);

CREATE INDEX account_session ON login_session(account_id);

CREATE INDEX file_ticket_session ON file_ticket(session_digest);

CREATE INDEX scan_history ON scan_run(library_id,id DESC);

CREATE INDEX scan_pending ON scan_run(library_id) WHERE finished_at IS NULL;

CREATE INDEX scan_job ON scan_run(job_id) WHERE job_id IS NOT NULL;

CREATE INDEX admin_event_retention ON admin_event(occurred_at);

CREATE INDEX recent_playback ON playback(created_at DESC);

CREATE INDEX sonic_stamp ON library_file(stamp) WHERE NOT retired;

CREATE INDEX scan_latest ON scan_run(library_id,id DESC);

CREATE INDEX admin_issue_page ON library_file(library_id,path)
    WHERE NOT retired AND (issue IS NOT NULL OR probe ? 'error' OR missing_since IS NOT NULL);

CREATE INDEX snapshot_age ON metadata_snapshot(checked_at NULLS FIRST,entity_id,language)
    WHERE NOT wanted AND error_code IS NULL;

CREATE INDEX marker_reference ON skip_marker(reference_id);

CREATE INDEX marker_season ON skip_marker(season_id);

CREATE INDEX browse_name ON browse_item(kind,lower(title),id);

CREATE INDEX browse_recent ON browse_item(kind,added_at DESC,year DESC NULLS LAST,id);

CREATE INDEX browse_year ON browse_item(kind,year DESC NULLS LAST,id);

CREATE INDEX browse_score ON browse_item(rating DESC NULLS LAST,id) WHERE rating IS NOT NULL;

CREATE INDEX browse_group ON browse_item(library_id,kind,id);

CREATE INDEX browse_child ON browse_item(parent_id,kind,id);

CREATE INDEX browse_terms ON browse_item USING gin(terms gin_trgm_ops);

CREATE INDEX browse_changed ON browse_item(library_id,changed_at DESC);

CREATE INDEX browse_art_folder ON library_file(library_id,regexp_replace(path,'(^|/)[^/]*$',''))
  WHERE class='artwork' AND NOT retired AND missing_since IS NULL;

CREATE INDEX progress_history ON media_progress(account_id,updated_at DESC);

CREATE INDEX metadata_hierarchy_due ON metadata_hierarchy_job(due, scope_id)
    WHERE due IS NOT NULL;

CREATE INDEX metadata_hierarchy_children ON media_item(parent_id, id)
    WHERE available AND kind IN ('season', 'episode', 'album', 'track');

CREATE INDEX profile_media ON profile_entry(account_id, section, item_id)
    WHERE item_id IS NOT NULL;

CREATE INDEX listening_progress ON media_progress(account_id, updated_at DESC, item_id DESC)
    WHERE unit = 'ms' AND (position > 0 OR finished);

CREATE UNIQUE INDEX library_smb_url ON library (smb_url) WHERE smb_url IS NOT NULL;

CREATE INDEX sonic_search_profile ON sonic_search (stamp, version);

CREATE INDEX sonic_search_file ON library_file (library_id, stamp, id)
    WHERE sonic_indexable(class, missing_since, retired, probe);

CREATE INDEX sonic_search_recent_feedback ON profile_entry (account_id, section, updated_at DESC, key)
    WHERE item_id IS NOT NULL AND section IN ('loved', 'reactions');

CREATE INDEX metadata_display_link_due ON metadata_display_link(due, entity_id, language)
    WHERE due IS NOT NULL;

CREATE INDEX browse_credit_parent ON browse_credit(entity_id, language);

CREATE INDEX browse_credit_id ON browse_credit(person);

CREATE INDEX browse_credit_name ON browse_credit USING gin(terms gin_trgm_ops);

CREATE INDEX library_pending_probe ON library_file(library_id, path)
WHERE class='primary' AND NOT retired AND missing_since IS NULL
  AND probe @> '{"pending":true}' AND NOT probe @> '{"rescan_required":true}';

-- Match a scanned lyrics sidecar without walking the share while a track plays.
CREATE INDEX library_lyrics ON library_file(library_id,lower(path))
    WHERE class='lyrics' AND missing_since IS NULL AND NOT retired;

CREATE INDEX metadata_conflict_due ON metadata_item(due)
    WHERE state='failed' AND error_code='identity_conflict' AND identity_rechecks<2;

CREATE INDEX media_shelf_changed ON media_progress (account_id,shelf_changed_at DESC);

CREATE INDEX listen_radio_list ON listen_radio(account_id, favorite DESC, lower(title), id);

CREATE INDEX listen_podcast_list ON listen_podcast(account_id, subscribed DESC, lower(title), id);

CREATE INDEX listen_episode_page ON listen_episode(podcast_id, published_at DESC NULLS LAST, seen_at DESC, ordinal, id);

CREATE INDEX browse_sort_name ON browse_item(library_id,kind,sort_title,id);

CREATE INDEX browse_sort_year ON browse_item(library_id,kind,year DESC NULLS LAST,id DESC);

CREATE INDEX browse_sort_decade ON browse_item(library_id,kind,(year/10*10));

CREATE INDEX browse_sort_release ON browse_item(library_id,kind,release_date DESC NULLS LAST,id DESC) WHERE release_date IS NOT NULL;

CREATE INDEX browse_sort_rating ON browse_item(library_id,kind,rating DESC NULLS LAST,id DESC) WHERE rating IS NOT NULL;

CREATE INDEX browse_sort_critic ON browse_item(library_id,kind,critic_rating DESC NULLS LAST,id DESC) WHERE critic_rating IS NOT NULL;

CREATE INDEX browse_sort_audience ON browse_item(library_id,kind,audience_rating DESC NULLS LAST,id DESC) WHERE audience_rating IS NOT NULL;

CREATE INDEX browse_sort_cert ON browse_item(library_id,kind,content_rating,id) WHERE content_rating IS NOT NULL;

CREATE INDEX browse_sort_duration ON browse_item(library_id,kind,coalesce(duration_ms,runtime_ms) DESC NULLS LAST,id DESC)
    WHERE duration_ms IS NOT NULL OR runtime_ms IS NOT NULL;

CREATE INDEX browse_sort_resolution ON browse_item(library_id,kind,resolution DESC NULLS LAST,id DESC) WHERE resolution IS NOT NULL;

CREATE INDEX browse_sort_bitrate ON browse_item(library_id,kind,bitrate DESC NULLS LAST,id DESC) WHERE bitrate IS NOT NULL;

CREATE INDEX browse_sort_added ON browse_item(library_id,kind,added_at DESC,id DESC);

CREATE INDEX browse_filter_collection ON browse_item(library_id,kind,collection_id) WHERE collection_id IS NOT NULL;

CREATE INDEX browse_filter_genre ON browse_item USING gin(genres);

CREATE INDEX browse_filter_country ON browse_item USING gin(countries) WHERE cardinality(countries)>0;

CREATE INDEX browse_filter_studio ON browse_item USING gin(studios) WHERE cardinality(studios)>0;

CREATE INDEX browse_filter_uhd ON browse_item(library_id,kind,id) WHERE uhd;

CREATE INDEX browse_filter_hdr ON browse_item(library_id,kind,id) WHERE hdr;

CREATE INDEX browse_filter_dolby_vision ON browse_item(library_id,kind,id) WHERE dolby_vision;

CREATE INDEX browse_filter_hdr10_plus ON browse_item(library_id,kind,id) WHERE hdr10_plus;

CREATE INDEX browse_filter_atmos ON browse_item(library_id,kind,id) WHERE atmos;

CREATE INDEX browse_filter_unmatched ON browse_item(library_id,kind,id) WHERE unmatched;

CREATE INDEX browse_filter_duplicates ON browse_item(library_id,kind,id) WHERE duplicates;

CREATE INDEX browse_filter_credit ON browse_credit(person,browse_role(department,credit),entity_id,language);

CREATE INDEX browse_facet_credit ON browse_item(library_id,kind,credit_entity,credit_language) WHERE credit_entity IS NOT NULL;

CREATE INDEX profile_operation_expiry ON profile_operation(created_at, account_id, op_id);

CREATE UNIQUE INDEX profile_cursor_snapshot ON profile_cursor(account_id, version, scope, revisions);
CREATE INDEX profile_cursor_expiry ON profile_cursor(expires_at, account_id, cursor);
CREATE INDEX profile_cursor_account_expiry ON profile_cursor(account_id, expires_at, cursor);

CREATE INDEX library_scan_path_fold ON library_file(library_id,lower(path))
    WHERE NOT retired AND missing_since IS NULL AND class IN ('nfo','plexmatch');

CREATE INDEX library_scan_work_ready ON library_file_work(library_id,sidecar DESC,due,path)
    WHERE due IS NOT NULL;

CREATE INDEX library_scan_work_parked ON library_file_work(library_id,path)
    WHERE probe_required AND NOT probe AND error_code IS NULL;

CREATE INDEX progress_undo_age ON progress_undo(applied_at);

-- Triggers

CREATE TRIGGER scan_event AFTER INSERT OR UPDATE OF finished_at ON scan_run
    FOR EACH ROW EXECUTE FUNCTION record_run_event();

CREATE TRIGGER task_event AFTER INSERT OR UPDATE OF finished_at ON task_run
    FOR EACH ROW EXECUTE FUNCTION record_run_event();

CREATE TRIGGER label_admin_event BEFORE INSERT ON admin_event
    FOR EACH ROW EXECUTE FUNCTION admin_subject();

CREATE TRIGGER browse_insert AFTER INSERT ON media_item REFERENCING NEW TABLE AS published
    FOR EACH STATEMENT EXECUTE FUNCTION browse_publish();

CREATE TRIGGER browse_match AFTER UPDATE OF entity_id,language,local_edits ON metadata_item
    FOR EACH ROW WHEN ((OLD.entity_id,OLD.language,OLD.local_edits) IS DISTINCT FROM
        (NEW.entity_id,NEW.language,NEW.local_edits)) EXECUTE FUNCTION browse_binding();

CREATE TRIGGER sonic_project_profile AFTER INSERT OR UPDATE OF embedding ON sonic_profile
    FOR EACH ROW EXECUTE FUNCTION sonic_publish_projection();

CREATE TRIGGER sonic_index_new_files AFTER INSERT ON library_file
    REFERENCING NEW TABLE AS active_files FOR EACH STATEMENT EXECUTE FUNCTION sonic_search_files();

CREATE TRIGGER sonic_index_changed_files AFTER UPDATE ON library_file
    REFERENCING OLD TABLE AS previous_files NEW TABLE AS active_files
    FOR EACH STATEMENT EXECUTE FUNCTION sonic_search_files();

CREATE TRIGGER sonic_index_deleted_files AFTER DELETE ON library_file
    REFERENCING OLD TABLE AS previous_files FOR EACH STATEMENT EXECUTE FUNCTION sonic_search_files();

CREATE TRIGGER refresh_credits AFTER INSERT OR UPDATE OF details ON metadata_display_link
    FOR EACH ROW EXECUTE FUNCTION refresh_browse_credits();

CREATE TRIGGER browse_details_ready AFTER INSERT OR DELETE ON metadata_display_link
    FOR EACH ROW EXECUTE FUNCTION browse_details_changed();

CREATE TRIGGER browse_match_state AFTER UPDATE OF state ON metadata_item
    FOR EACH ROW WHEN (OLD.state IS DISTINCT FROM NEW.state AND
        (OLD.entity_id,OLD.language,OLD.local_edits) IS NOT DISTINCT FROM (NEW.entity_id,NEW.language,NEW.local_edits))
    EXECUTE FUNCTION browse_binding();

CREATE TRIGGER browse_bound AFTER INSERT ON metadata_item
    FOR EACH ROW WHEN (NEW.entity_id IS NOT NULL OR NEW.local_edits <> '{}' OR NEW.state IN ('no_match','needs_selection'))
    EXECUTE FUNCTION browse_binding();

CREATE TRIGGER browse_unbound AFTER DELETE ON metadata_item
    FOR EACH ROW WHEN (OLD.entity_id IS NOT NULL OR OLD.local_edits <> '{}' OR OLD.state IN ('no_match','needs_selection'))
    EXECUTE FUNCTION browse_binding();

CREATE TRIGGER browse_snapshot_refresh AFTER INSERT OR UPDATE OF edition,actual_language,revision,reset_revision
    OR DELETE ON metadata_snapshot FOR EACH ROW EXECUTE FUNCTION browse_snapshot();

CREATE TRIGGER browse_details_changed AFTER UPDATE OF details,revision,actual_language ON metadata_display_link
    FOR EACH ROW WHEN ((NEW.details,NEW.revision,NEW.actual_language) IS DISTINCT FROM
        (OLD.details,OLD.revision,OLD.actual_language))
    EXECUTE FUNCTION browse_details_changed();

CREATE TRIGGER browse_source_insert AFTER INSERT ON media_source REFERENCING NEW TABLE AS new_sources
    FOR EACH STATEMENT EXECUTE FUNCTION browse_source_changed();

CREATE TRIGGER browse_source_update AFTER UPDATE ON media_source REFERENCING OLD TABLE AS old_sources NEW TABLE AS new_sources
    FOR EACH STATEMENT EXECUTE FUNCTION browse_source_changed();

CREATE TRIGGER browse_source_delete AFTER DELETE ON media_source REFERENCING OLD TABLE AS old_sources
    FOR EACH STATEMENT EXECUTE FUNCTION browse_source_changed();

CREATE TRIGGER browse_file_update AFTER UPDATE ON library_file REFERENCING OLD TABLE AS old_files NEW TABLE AS new_files
    FOR EACH STATEMENT EXECUTE FUNCTION browse_file_changed();

CREATE TRIGGER browse_update AFTER UPDATE ON media_item REFERENCING OLD TABLE AS previous NEW TABLE AS published
    FOR EACH STATEMENT EXECUTE FUNCTION browse_catalog_changed();

CREATE TRIGGER profile_catalog_delete AFTER DELETE ON media_item
    REFERENCING OLD TABLE AS removed FOR EACH STATEMENT EXECUTE FUNCTION profile_catalog_deleted();

CREATE TRIGGER profile_episode_delete AFTER DELETE ON listen_episode
    REFERENCING OLD TABLE AS members FOR EACH STATEMENT EXECUTE FUNCTION profile_feed_membership();

-- Initial state

INSERT INTO service_identity (service) VALUES ('heya');

INSERT INTO metadata_sync DEFAULT VALUES;

INSERT INTO profile_receipt_pruning DEFAULT VALUES;

INSERT INTO task_schedule (name, expression, next_run) VALUES
    ('cleanup', '17 * * * *', now()),
    ('library_scan', '37 * * * *', NULL),
    ('sonic_analysis', '43 * * * *', NULL),
    ('metadata_refresh', '23 * * * *', NULL);

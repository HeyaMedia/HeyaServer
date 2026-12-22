-- Heya media server baseline for PostgreSQL 18. River manages its own schema.

CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- Fold titles at publication and the query once per search. Predicates can then
-- use the trigram index on entities.search_terms without transforming each row.
CREATE FUNCTION heya_search_fold(input_text text) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN regexp_replace(lower(normalize(input_text, NFKD)), U&'[\0300-\036f]', '', 'g');

-- Accounts, access and library roots

CREATE TABLE accounts (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    username text NOT NULL UNIQUE CHECK (length(btrim(username)) BETWEEN 1 AND 100),
    password_hash text NOT NULL CHECK (password_hash <> ''),
    is_admin boolean NOT NULL DEFAULT false,
    disabled boolean NOT NULL DEFAULT false,
    profile_revision bigint NOT NULL DEFAULT 0 CHECK (profile_revision >= 0)
);

CREATE TABLE account_sessions (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    token_hash bytea NOT NULL UNIQUE CHECK (octet_length(token_hash) = 32),
    device_name text CHECK (length(btrim(device_name)) BETWEEN 1 AND 80),
    created_at timestamptz NOT NULL DEFAULT now(),
    last_seen_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL DEFAULT (now() + interval '30 days'),
    revoked_at timestamptz,
    UNIQUE (id, account_id),
    CHECK (last_seen_at >= created_at AND expires_at > created_at AND revoked_at >= created_at)
);

CREATE INDEX account_sessions_account ON account_sessions (account_id, last_seen_at DESC);
CREATE INDEX account_sessions_expiry ON account_sessions (expires_at);

CREATE TABLE config (
    account_id uuid REFERENCES accounts(id) ON DELETE CASCADE,
    key text NOT NULL CHECK (octet_length(key) BETWEEN 1 AND 160),
    value text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (account_id, key)
);

CREATE TABLE libraries (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL UNIQUE CHECK (length(btrim(name)) BETWEEN 1 AND 160),
    kind text NOT NULL CHECK (kind IN ('movies', 'tv', 'anime', 'music', 'books', 'audiobooks')),
    removed_at timestamptz
);

CREATE INDEX libraries_purge ON libraries (removed_at, id) WHERE removed_at IS NOT NULL;

CREATE TABLE library_access (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    PRIMARY KEY (account_id, library_id)
);

CREATE INDEX library_access_library ON library_access (library_id, account_id);

CREATE TABLE library_paths (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    -- An SMB path is relative to the share. A local path is absolute.
    path text NOT NULL,
    UNIQUE (id, library_id)
);

CREATE INDEX library_paths_library ON library_paths (library_id, id);

CREATE TABLE libraries_config (
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    library_path_id uuid,
    key text NOT NULL CHECK (octet_length(key) BETWEEN 1 AND 160),
    value text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (library_id, library_path_id, key),
    FOREIGN KEY (library_path_id, library_id) REFERENCES library_paths (id, library_id) ON DELETE CASCADE,
    CHECK (CASE
        WHEN key IN ('share_type', 'smb_host', 'smb_port', 'smb_share',
                     'smb_credential', 'smb_credential_scheme') THEN library_path_id IS NOT NULL
        WHEN key IN ('scheduled_scans', 'metadata_lookups') THEN library_path_id IS NULL
        ELSE true
    END)
);

CREATE INDEX libraries_config_path ON libraries_config (library_path_id, library_id);

-- Catalog and file inventory

CREATE TABLE library_files (
    -- Use the scanner's existing file UUID so chapter lookups keep working.
    id uuid PRIMARY KEY,
    library_path_id uuid NOT NULL,
    path text COLLATE "C" NOT NULL CHECK (
        octet_length(path) BETWEEN 1 AND 2500 AND left(path, 1) <> '/'
        AND path !~ '(^|/)[.][.]?(/|$)'
    ),
    size_bytes bigint NOT NULL CHECK (size_bytes >= 0),
    modified_at timestamptz NOT NULL,
    class text NOT NULL CHECK (class IN ('primary', 'extra', 'sidecar', 'artwork')),
    status text NOT NULL DEFAULT 'ok' CHECK (status IN ('ok', 'missing', 'error', 'encrypted')),
    probed_at timestamptz,
    container text,
    duration_ms bigint CHECK (duration_ms >= 0),
    content_stamp text NOT NULL CHECK (content_stamp <> ''),
    inspection_pending boolean NOT NULL DEFAULT false,
    rescan_needed boolean NOT NULL DEFAULT false,
    verification_needed boolean NOT NULL DEFAULT false,
    retry_count integer NOT NULL DEFAULT 0 CHECK (retry_count >= 0),
    last_error text,
    primary_file_id uuid,
    library_id uuid NOT NULL,
    primary_scope uuid GENERATED ALWAYS AS (CASE WHEN class = 'primary' THEN library_id END) STORED,
    UNIQUE (id, library_id),
    UNIQUE (id, primary_scope),
    FOREIGN KEY (library_path_id, library_id) REFERENCES library_paths (id, library_id) ON DELETE CASCADE,
    FOREIGN KEY (primary_file_id, library_id) REFERENCES library_files (id, primary_scope)
        ON DELETE SET NULL (primary_file_id),
    CHECK (primary_file_id IS NULL OR (primary_file_id <> id AND class <> 'primary'))
);

CREATE INDEX library_files_library ON library_files (library_id, id);
CREATE INDEX library_files_path ON library_files (library_path_id, library_id, id);
CREATE INDEX library_files_primary ON library_files (primary_file_id, library_id);
CREATE UNIQUE INDEX library_files_current_path ON library_files (library_path_id, path)
    WHERE status <> 'missing';
CREATE INDEX library_files_pending ON library_files (library_path_id, id)
    WHERE status <> 'missing' AND (inspection_pending OR rescan_needed OR verification_needed);

CREATE TABLE library_files_details (
    file_id uuid NOT NULL REFERENCES library_files(id) ON DELETE CASCADE,
    key text NOT NULL CHECK (octet_length(key) BETWEEN 1 AND 160),
    ordinal integer NOT NULL DEFAULT 0 CHECK (ordinal >= 0),
    value text NOT NULL,
    PRIMARY KEY (file_id, key, ordinal)
);

CREATE TABLE file_streams (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    file_id uuid NOT NULL REFERENCES library_files(id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('video', 'audio', 'subtitle')),
    source text NOT NULL DEFAULT 'embedded' CHECK (source IN ('embedded', 'sidecar', 'download')),
    stream_index integer NOT NULL DEFAULT 0 CHECK (stream_index >= 0),
    codec text,
    language text,
    title text,
    channels integer CHECK (channels > 0),
    width integer CHECK (width > 0),
    height integer CHECK (height > 0),
    bitrate_bps bigint CHECK (bitrate_bps >= 0),
    hdr boolean NOT NULL DEFAULT false,
    color_transfer text,
    color_primaries text,
    is_default boolean NOT NULL DEFAULT false,
    is_forced boolean NOT NULL DEFAULT false,
    external_path text CHECK (octet_length(external_path) BETWEEN 1 AND 2500),
    gapless_delay_samples bigint CHECK (gapless_delay_samples >= 0),
    gapless_padding_samples bigint CHECK (gapless_padding_samples >= 0),
    track_gain_db real CHECK (abs(track_gain_db) < 'Infinity'::real),
    album_gain_db real CHECK (abs(album_gain_db) < 'Infinity'::real),
    CHECK (CASE WHEN source = 'embedded' THEN external_path IS NULL
                ELSE kind = 'subtitle' AND external_path IS NOT NULL END),
    UNIQUE NULLS NOT DISTINCT (file_id, source, stream_index, external_path),
    UNIQUE (id, file_id, kind)
);

CREATE TABLE file_segments (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    file_id uuid NOT NULL REFERENCES library_files(id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('chapter', 'audiobook_chapter', 'intro', 'credits')),
    title text,
    start_ms bigint NOT NULL CHECK (start_ms >= 0),
    end_ms bigint NOT NULL CHECK (end_ms > start_ms),
    ordinal integer NOT NULL DEFAULT 0 CHECK (ordinal >= 0),
    detection_signature text,
    chapter_ref uuid GENERATED ALWAYS AS (CASE WHEN kind IN ('chapter', 'audiobook_chapter') THEN id END) STORED,
    CHECK ((kind IN ('intro', 'credits')) = (detection_signature IS NOT NULL)),
    UNIQUE (file_id, kind, ordinal),
    UNIQUE (chapter_ref)
);

CREATE TABLE entities (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    entity_key text NOT NULL CHECK (octet_length(entity_key) BETWEEN 1 AND 2048),
    kind text NOT NULL CHECK (kind IN (
        'movie', 'series', 'season', 'episode', 'artist', 'album', 'track', 'book', 'audiobook'
    )),
    parent_id uuid,
    title text NOT NULL CHECK (btrim(title) <> ''),
    sort_title text COLLATE "C" NOT NULL CHECK (octet_length(sort_title) BETWEEN 1 AND 2500),
    display_title text NOT NULL CHECK (btrim(display_title) <> ''),
    search_terms text NOT NULL DEFAULT '',
    year integer CHECK (year BETWEEN 1 AND 9999),
    release_date date,
    duration_ms bigint CHECK (duration_ms >= 0),
    rating real CHECK (rating BETWEEN 0 AND 100),
    critic_rating real CHECK (critic_rating BETWEEN 0 AND 100),
    audience_rating real CHECK (audience_rating BETWEEN 0 AND 100),
    added_at timestamptz NOT NULL DEFAULT now(),
    changed_at timestamptz NOT NULL DEFAULT now(),
    available boolean NOT NULL DEFAULT true,
    uhd boolean NOT NULL DEFAULT false,
    hdr boolean NOT NULL DEFAULT false,
    lossless boolean NOT NULL DEFAULT false,
    parent_kind text GENERATED ALWAYS AS (CASE kind
        WHEN 'season' THEN 'series'
        WHEN 'episode' THEN 'season'
        WHEN 'album' THEN 'artist'
        WHEN 'track' THEN 'album'
    END) STORED,
    UNIQUE (library_id, entity_key),
    UNIQUE (id, parent_id),
    UNIQUE (id, kind),
    UNIQUE (id, library_id),
    UNIQUE (id, library_id, kind),
    FOREIGN KEY (parent_id, library_id, parent_kind) REFERENCES entities (id, library_id, kind)
        ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED,
    CHECK ((parent_id IS NOT NULL) = (kind IN ('season', 'episode', 'album', 'track'))),
    CHECK (parent_id <> id)
);

CREATE INDEX entities_parent ON entities (parent_id, kind, id);
CREATE INDEX entities_parent_scope ON entities (parent_id, library_id, parent_kind);
CREATE INDEX entities_search ON entities USING gin (search_terms gin_trgm_ops) WHERE available;
CREATE INDEX entities_sort_title ON entities (library_id, kind, sort_title, id) WHERE available;
CREATE INDEX entities_sort_year ON entities (library_id, kind, year DESC NULLS LAST, id)
    WHERE available;
CREATE INDEX entities_sort_release ON entities (library_id, kind, release_date DESC NULLS LAST, id)
    WHERE available AND release_date IS NOT NULL;
CREATE INDEX entities_sort_rating ON entities (library_id, kind, rating DESC NULLS LAST, id)
    WHERE available AND rating IS NOT NULL;
CREATE INDEX entities_sort_critic ON entities (library_id, kind, critic_rating DESC NULLS LAST, id)
    WHERE available AND critic_rating IS NOT NULL;
CREATE INDEX entities_sort_audience ON entities (library_id, kind, audience_rating DESC NULLS LAST, id)
    WHERE available AND audience_rating IS NOT NULL;
CREATE INDEX entities_sort_duration ON entities (library_id, kind, duration_ms DESC NULLS LAST, id)
    WHERE available AND duration_ms IS NOT NULL;
CREATE INDEX entities_added ON entities (library_id, kind, added_at DESC, id) WHERE available;
CREATE INDEX entities_library_recent ON entities (library_id, added_at DESC, id DESC) WHERE available;
CREATE INDEX entities_changed ON entities (library_id, changed_at DESC, id);
CREATE INDEX entities_uhd ON entities (library_id, kind, id) WHERE available AND uhd;
CREATE INDEX entities_hdr ON entities (library_id, kind, id) WHERE available AND hdr;
CREATE INDEX entities_lossless ON entities (library_id, kind, id) WHERE available AND lossless;

CREATE TABLE entity_files (
    entity_id uuid NOT NULL,
    file_id uuid NOT NULL,
    part_number integer NOT NULL DEFAULT 1 CHECK (part_number > 0),
    edition_label text,
    library_id uuid NOT NULL,
    PRIMARY KEY (entity_id, file_id),
    FOREIGN KEY (entity_id, library_id) REFERENCES entities (id, library_id) ON DELETE CASCADE,
    FOREIGN KEY (file_id, library_id) REFERENCES library_files (id, library_id) ON DELETE CASCADE
);

CREATE INDEX entity_files_entity_scope ON entity_files (entity_id, library_id);
CREATE INDEX entity_files_file ON entity_files (file_id, library_id, entity_id);
CREATE INDEX entity_files_library ON entity_files (library_id, entity_id, file_id);

-- Keep the scope column authoritative without requiring callers to supply it.
-- Composite foreign keys also protect the link when a referenced row changes.
CREATE FUNCTION derive_file_library_scope() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_TABLE_NAME = 'library_files' THEN
        SELECT root.library_id INTO NEW.library_id
        FROM library_paths AS root WHERE root.id = NEW.library_path_id;
    ELSE
        SELECT file.library_id INTO NEW.library_id
        FROM library_files AS file WHERE file.id = NEW.file_id;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER library_files_derive_scope
    BEFORE INSERT OR UPDATE OF library_path_id, library_id ON library_files
    FOR EACH ROW EXECUTE FUNCTION derive_file_library_scope();

CREATE TRIGGER entity_files_derive_scope
    BEFORE INSERT OR UPDATE OF file_id, library_id ON entity_files
    FOR EACH ROW EXECUTE FUNCTION derive_file_library_scope();

CREATE TABLE entities_details (
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    key text NOT NULL CHECK (octet_length(key) BETWEEN 1 AND 160),
    ordinal integer NOT NULL DEFAULT 0 CHECK (ordinal >= 0),
    value text NOT NULL,
    PRIMARY KEY (entity_id, key, ordinal)
);

-- Keep large values in the table. The indexed keys have a maximum of five bytes.
CREATE INDEX entities_details_lookup ON entities_details (key, value, entity_id)
    WHERE key IN ('genre', 'tmdb', 'imdb') AND octet_length(value) <= 2500;

CREATE TABLE tv_series (
    id uuid PRIMARY KEY,
    anime boolean NOT NULL DEFAULT false,
    status text,
    episode_order text,
    kind text GENERATED ALWAYS AS ('series'::text) STORED,
    FOREIGN KEY (id, kind) REFERENCES entities (id, kind) ON DELETE CASCADE
);

CREATE TABLE tv_seasons (
    id uuid PRIMARY KEY,
    season_number integer NOT NULL CHECK (season_number >= 0),
    kind text GENERATED ALWAYS AS ('season'::text) STORED,
    FOREIGN KEY (id, kind) REFERENCES entities (id, kind) ON DELETE CASCADE
);

CREATE TABLE tv_episodes (
    id uuid PRIMARY KEY,
    episode_number integer NOT NULL CHECK (episode_number >= 0),
    absolute_number integer CHECK (absolute_number > 0),
    kind text GENERATED ALWAYS AS ('episode'::text) STORED,
    FOREIGN KEY (id, kind) REFERENCES entities (id, kind) ON DELETE CASCADE
);

CREATE TABLE music_artists (
    id uuid PRIMARY KEY,
    artist_type text CHECK (artist_type IN ('person', 'group')),
    kind text GENERATED ALWAYS AS ('artist'::text) STORED,
    FOREIGN KEY (id, kind) REFERENCES entities (id, kind) ON DELETE CASCADE
);

CREATE TABLE music_albums (
    id uuid PRIMARY KEY,
    release_type text,
    primary_artist_id uuid NOT NULL REFERENCES music_artists(id) ON DELETE CASCADE,
    kind text GENERATED ALWAYS AS ('album'::text) STORED,
    FOREIGN KEY (id, kind) REFERENCES entities (id, kind) ON DELETE CASCADE,
    FOREIGN KEY (id, primary_artist_id) REFERENCES entities (id, parent_id) DEFERRABLE INITIALLY DEFERRED
);

CREATE INDEX music_albums_primary_artist ON music_albums (primary_artist_id, id);

CREATE TABLE music_tracks (
    id uuid PRIMARY KEY,
    disc_number integer NOT NULL DEFAULT 1 CHECK (disc_number > 0),
    track_number integer CHECK (track_number > 0),
    kind text GENERATED ALWAYS AS ('track'::text) STORED,
    FOREIGN KEY (id, kind) REFERENCES entities (id, kind) ON DELETE CASCADE
);

CREATE TABLE music_credits (
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    artist_id uuid NOT NULL REFERENCES music_artists(id) ON DELETE CASCADE,
    role text NOT NULL CHECK (octet_length(role) BETWEEN 1 AND 160),
    PRIMARY KEY (entity_id, artist_id, role)
);

CREATE INDEX music_credits_artist ON music_credits (artist_id, entity_id);

CREATE TABLE people (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL CHECK (btrim(name) <> ''),
    photo text,
    external_keys text[] NOT NULL DEFAULT '{}'
);

CREATE TABLE credits (
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    role text NOT NULL CHECK (role IN ('cast', 'crew', 'author', 'narrator')),
    character text CHECK (octet_length(character) <= 512),
    job text CHECK (octet_length(job) <= 512),
    department text CHECK (octet_length(department) <= 512),
    ordinal integer NOT NULL DEFAULT 0 CHECK (ordinal >= 0),
    UNIQUE NULLS NOT DISTINCT (entity_id, person_id, role, character, job, department, ordinal)
);

CREATE INDEX credits_person ON credits (person_id, entity_id);

-- Metadata pointers and local overrides

CREATE TABLE entity_metadata (
    entity_id uuid PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
    provider_entity_key uuid,
    match_state text NOT NULL DEFAULT 'queued' CHECK (
        match_state IN ('queued', 'pending', 'ready', 'needs_review', 'no_match', 'failed')
    ),
    language text,
    refreshed_at timestamptz,
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_retry_at timestamptz,
    last_error text,
    review_choice_key text,
    dismissed_fingerprint text,
    season_order text,
    document_key text,
    lookup_request_key uuid,
    refresh_request_key uuid,
    lookup_retry_key uuid,
    evidence_fingerprint text,
    CHECK (match_state <> 'ready' OR provider_entity_key IS NOT NULL),
    CHECK (document_key IS NULL OR provider_entity_key IS NOT NULL)
);

CREATE INDEX entity_metadata_provider ON entity_metadata (provider_entity_key, language);
CREATE INDEX entity_metadata_retry ON entity_metadata (next_retry_at, entity_id)
    WHERE next_retry_at IS NOT NULL;
CREATE INDEX entity_metadata_lookup_request ON entity_metadata (lookup_request_key)
    WHERE lookup_request_key IS NOT NULL;
CREATE INDEX entity_metadata_refresh_request ON entity_metadata (refresh_request_key)
    WHERE refresh_request_key IS NOT NULL;

CREATE TABLE entity_overrides (
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    key text NOT NULL CHECK (octet_length(key) BETWEEN 1 AND 160),
    value text NOT NULL,
    PRIMARY KEY (entity_id, key)
);

CREATE TABLE metadata_sync (
    feed_key text PRIMARY KEY CHECK (octet_length(feed_key) BETWEEN 1 AND 160),
    cursor bigint NOT NULL DEFAULT 0 CHECK (cursor >= 0),
    last_sync_at timestamptz,
    stream_key uuid
);

-- Scan staging. The empty relative path represents the branch fingerprint.

CREATE TABLE scan_checkpoints (
    library_path_id uuid NOT NULL REFERENCES library_paths(id) ON DELETE CASCADE,
    branch_path text COLLATE "C" NOT NULL,
    relative_path text COLLATE "C" NOT NULL,
    branch_fingerprint text,
    size_bytes bigint CHECK (size_bytes >= 0),
    modified_at timestamptz,
    content_stamp text,
    skip_reason text,
    PRIMARY KEY (library_path_id, branch_path, relative_path),
    CHECK (octet_length(branch_path) + octet_length(relative_path) <= 2500),
    CHECK (left(branch_path, 1) <> '/' AND branch_path !~ '(^|/)[.][.]?(/|$)'),
    CHECK (left(relative_path, 1) <> '/' AND relative_path !~ '(^|/)[.][.]?(/|$)'),
    CHECK (CASE
        WHEN relative_path = '' THEN branch_fingerprint IS NOT NULL AND skip_reason IS NULL
            AND size_bytes IS NULL AND modified_at IS NULL AND content_stamp IS NULL
        WHEN skip_reason IS NOT NULL THEN branch_fingerprint IS NULL
            AND size_bytes IS NULL AND modified_at IS NULL AND content_stamp IS NULL
        ELSE branch_fingerprint IS NULL AND size_bytes IS NOT NULL AND modified_at IS NOT NULL
            AND content_stamp IS NOT NULL
    END)
);

-- Playback and reading progress

CREATE TABLE entity_progress (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    position bigint NOT NULL DEFAULT 0 CHECK (position >= 0),
    position_unit text NOT NULL CHECK (position_unit IN ('ms', 'page', 'percent')),
    finished boolean NOT NULL DEFAULT false,
    play_count integer NOT NULL DEFAULT 0 CHECK (play_count >= 0),
    last_played_at timestamptz,
    preferred_file_id uuid,
    continue_hidden boolean NOT NULL DEFAULT false,
    reading_file_id uuid,
    reading_spine_item text,
    reading_page integer CHECK (reading_page >= 0),
    reading_progression real CHECK (reading_progression BETWEEN 0 AND 1),
    audiobook_chapter_id uuid REFERENCES file_segments(chapter_ref) ON DELETE SET NULL,
    -- An undo without a previous position removes the newly created progress row.
    undo_expires_at timestamptz,
    previous_position bigint CHECK (previous_position >= 0),
    previous_position_unit text CHECK (previous_position_unit IN ('ms', 'page', 'percent')),
    previous_finished boolean,
    previous_play_count integer CHECK (previous_play_count >= 0),
    previous_last_played_at timestamptz,
    previous_preferred_file_id uuid,
    previous_continue_hidden boolean,
    previous_reading_file_id uuid,
    previous_reading_spine_item text,
    previous_reading_page integer CHECK (previous_reading_page >= 0),
    previous_reading_progression real CHECK (previous_reading_progression BETWEEN 0 AND 1),
    previous_audiobook_chapter_id uuid REFERENCES file_segments(chapter_ref) ON DELETE SET NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    last_observed_at timestamptz,
    shelf_changed_at timestamptz NOT NULL DEFAULT now(),
    position_unknown boolean NOT NULL DEFAULT false,
    previous_position_unknown boolean,
    undo_token uuid,
    undo_root_id uuid REFERENCES entities(id) ON DELETE SET NULL,
    undo_total integer CHECK (undo_total > 0),
    PRIMARY KEY (account_id, entity_id),
    FOREIGN KEY (preferred_file_id, entity_id) REFERENCES entity_files(file_id, entity_id)
        ON DELETE SET NULL (preferred_file_id),
    FOREIGN KEY (reading_file_id, entity_id) REFERENCES entity_files(file_id, entity_id)
        ON DELETE SET NULL (reading_file_id),
    FOREIGN KEY (previous_preferred_file_id, entity_id) REFERENCES entity_files(file_id, entity_id)
        ON DELETE SET NULL (previous_preferred_file_id),
    FOREIGN KEY (previous_reading_file_id, entity_id) REFERENCES entity_files(file_id, entity_id)
        ON DELETE SET NULL (previous_reading_file_id),
    CHECK (position_unit <> 'percent' OR position <= 100),
    CHECK (previous_position_unit <> 'percent' OR previous_position <= 100),
    CHECK (CASE WHEN previous_position IS NULL THEN
        previous_position_unit IS NULL AND previous_finished IS NULL AND previous_play_count IS NULL
        AND previous_last_played_at IS NULL AND previous_preferred_file_id IS NULL
        AND previous_continue_hidden IS NULL AND previous_reading_file_id IS NULL
        AND previous_reading_spine_item IS NULL AND previous_reading_page IS NULL
        AND previous_reading_progression IS NULL AND previous_audiobook_chapter_id IS NULL
        AND previous_position_unknown IS NULL
    ELSE undo_expires_at IS NOT NULL AND previous_position_unit IS NOT NULL
        AND previous_finished IS NOT NULL AND previous_play_count IS NOT NULL
        AND previous_continue_hidden IS NOT NULL
    END)
);

CREATE INDEX entity_progress_entity ON entity_progress (entity_id, account_id);
CREATE INDEX entity_progress_recent ON entity_progress (account_id, updated_at DESC, entity_id DESC);
CREATE INDEX entity_progress_shelf ON entity_progress (account_id, shelf_changed_at DESC, entity_id DESC);
CREATE INDEX entity_progress_preferred_file ON entity_progress (preferred_file_id, entity_id);
CREATE INDEX entity_progress_reading_file ON entity_progress (reading_file_id, entity_id);
CREATE INDEX entity_progress_audiobook_chapter ON entity_progress (audiobook_chapter_id);
CREATE INDEX entity_progress_previous_preferred ON entity_progress (previous_preferred_file_id, entity_id);
CREATE INDEX entity_progress_previous_reading ON entity_progress (previous_reading_file_id, entity_id);
CREATE INDEX entity_progress_previous_chapter ON entity_progress (previous_audiobook_chapter_id);
CREATE INDEX entity_progress_undo_root ON entity_progress (undo_root_id);
CREATE INDEX entity_progress_undo_group ON entity_progress (account_id, undo_root_id, undo_token)
    WHERE undo_token IS NOT NULL;
CREATE INDEX entity_progress_undo_expiry ON entity_progress (undo_expires_at)
    WHERE undo_expires_at IS NOT NULL;
CREATE INDEX entity_progress_continue ON entity_progress (account_id, last_played_at DESC, entity_id)
    WHERE NOT continue_hidden AND NOT finished AND last_played_at IS NOT NULL;

CREATE TABLE lists (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid REFERENCES accounts(id) ON DELETE CASCADE,
    type text NOT NULL CHECK (type IN (
        'collection', 'list', 'playlist', 'queue', 'saved', 'loved', 'liked', 'disliked', 'bookmarks'
    )),
    name text,
    current_item_id uuid,
    shuffle boolean NOT NULL DEFAULT false,
    repeat_mode text NOT NULL DEFAULT 'off' CHECK (repeat_mode IN ('off', 'one', 'all')),
    collection_key text CHECK (octet_length(collection_key) BETWEEN 1 AND 2500),
    seed_key text,
    queue_purpose text CHECK (queue_purpose = 'album_playback'),
    queue_shuffle_seed bigint CHECK (queue_shuffle_seed BETWEEN 0 AND 4294967295),
    queue_music_seed_id uuid REFERENCES entities(id) ON DELETE SET NULL,
    queue_music_remaining integer CHECK (queue_music_remaining BETWEEN 0 AND 100),
    queue_music_approximate boolean NOT NULL DEFAULT false,
    queue_page_view text CHECK (queue_page_view IN ('library', 'playlist')),
    queue_page_library_id uuid REFERENCES libraries(id) ON DELETE SET NULL,
    queue_page_entity_id uuid REFERENCES entities(id) ON DELETE SET NULL,
    queue_page_list_id uuid,
    queue_page_sort text,
    queue_page_order text CHECK (queue_page_order IN ('asc', 'desc')),
    queue_page_limit integer CHECK (queue_page_limit BETWEEN 1 AND 100),
    queue_page_offset integer CHECK (queue_page_offset BETWEEN 1 AND 10000000),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (id, account_id),
    FOREIGN KEY (queue_page_list_id, account_id) REFERENCES lists (id, account_id)
        ON DELETE SET NULL (queue_page_list_id),
    CHECK (queue_page_list_id <> id),
    CHECK ((queue_page_view IS NULL) = (queue_page_limit IS NULL)
        AND (queue_page_view IS NULL) = (queue_page_offset IS NULL)),
    CHECK (queue_page_view IS NOT NULL OR (queue_page_library_id IS NULL AND queue_page_entity_id IS NULL
        AND queue_page_list_id IS NULL AND queue_page_sort IS NULL AND queue_page_order IS NULL)),
    CHECK ((type = 'collection') = (account_id IS NULL)),
    CHECK (type = 'collection' OR collection_key IS NULL),
    CHECK (type = 'queue' OR (current_item_id IS NULL AND NOT shuffle AND repeat_mode = 'off'
        AND seed_key IS NULL AND queue_purpose IS NULL AND queue_shuffle_seed IS NULL
        AND queue_music_seed_id IS NULL AND queue_music_remaining IS NULL
        AND NOT queue_music_approximate AND queue_page_view IS NULL))
);

CREATE INDEX lists_account ON lists (account_id, type, id);
CREATE UNIQUE INDEX lists_one_queue ON lists (account_id) WHERE type = 'queue';
CREATE UNIQUE INDEX lists_collection_key ON lists (collection_key) WHERE type = 'collection';
CREATE INDEX lists_current_item ON lists (current_item_id, id);
CREATE INDEX lists_music_seed ON lists (queue_music_seed_id);
CREATE INDEX lists_page_library ON lists (queue_page_library_id);
CREATE INDEX lists_page_entity ON lists (queue_page_entity_id);
CREATE INDEX lists_page_list ON lists (queue_page_list_id, account_id);

CREATE TABLE list_items (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    list_id uuid NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    position integer NOT NULL CHECK (position >= 0),
    original_position integer CHECK (original_position >= 0),
    offset_ms bigint CHECK (offset_ms >= 0),
    note text,
    queue_removed boolean NOT NULL DEFAULT false,
    queue_shuffle_added boolean NOT NULL DEFAULT false,
    bookmark_chapter_id uuid REFERENCES file_segments(chapter_ref) ON DELETE CASCADE,
    bookmark_page double precision CHECK (bookmark_page BETWEEN 0 AND 1e12),
    UNIQUE (list_id, position) DEFERRABLE INITIALLY IMMEDIATE,
    UNIQUE (list_id, original_position) DEFERRABLE INITIALLY IMMEDIATE,
    UNIQUE (id, list_id)
);

CREATE INDEX list_items_entity ON list_items (entity_id, list_id);
CREATE INDEX list_items_chapter ON list_items (bookmark_chapter_id);

ALTER TABLE lists ADD CONSTRAINT lists_current_item_in_list
    FOREIGN KEY (current_item_id, id) REFERENCES list_items (id, list_id)
    ON DELETE SET NULL (current_item_id);

-- Music analysis

CREATE TABLE sonic_analysis (
    file_id uuid PRIMARY KEY REFERENCES library_files(id) ON DELETE CASCADE,
    model_version text NOT NULL CHECK (model_version <> ''),
    fingerprint bytea,
    tempo_bpm real CHECK (tempo_bpm > 0 AND tempo_bpm < 'Infinity'::real),
    musical_key text,
    loudness_lufs real CHECK (abs(loudness_lufs) < 'Infinity'::real),
    waveform_summary real[],
    embedding real[] CHECK (array_ndims(embedding) = 1 AND cardinality(embedding) = 1280),
    tags text[] NOT NULL DEFAULT '{}',
    tag_scores real[] NOT NULL DEFAULT '{}',
    styles text[] NOT NULL DEFAULT '{}',
    style_scores real[] NOT NULL DEFAULT '{}',
    analyzed_at timestamptz NOT NULL DEFAULT now(),
    analyzed_ms bigint CHECK (analyzed_ms >= 0),
    active_start_ms bigint CHECK (active_start_ms >= 0),
    active_end_ms bigint CHECK (active_end_ms >= active_start_ms AND active_end_ms >= 0),
    mono_lufs real CHECK (abs(mono_lufs) < 'Infinity'::real),
    mono_true_peak real NOT NULL DEFAULT 0 CHECK (abs(mono_true_peak) < 'Infinity'::real),
    true_peak_dbtp real CHECK (abs(true_peak_dbtp) < 'Infinity'::real),
    elapsed_ms bigint CHECK (elapsed_ms >= 0),
    provider_name text,
    timing_providers text[],
    timing_verified boolean[],
    timing_us bigint[],
    timing_cosine real[],
    timing_errors text[],
    projection_bands integer[],
    CHECK (coalesce(array_ndims(timing_providers), 1) = 1
        AND coalesce(array_ndims(timing_verified), 1) = 1
        AND coalesce(array_ndims(timing_us), 1) = 1
        AND coalesce(array_ndims(timing_cosine), 1) = 1
        AND coalesce(array_ndims(timing_errors), 1) = 1
        AND cardinality(timing_providers) IS NOT DISTINCT FROM cardinality(timing_verified)
        AND cardinality(timing_providers) IS NOT DISTINCT FROM cardinality(timing_us)
        AND cardinality(timing_providers) IS NOT DISTINCT FROM cardinality(timing_cosine)
        AND cardinality(timing_providers) IS NOT DISTINCT FROM cardinality(timing_errors)),
    CHECK (coalesce(array_ndims(tags), 1) = 1 AND coalesce(array_ndims(tag_scores), 1) = 1
        AND cardinality(tags) = cardinality(tag_scores)),
    CHECK (coalesce(array_ndims(styles), 1) = 1 AND coalesce(array_ndims(style_scores), 1) = 1
        AND cardinality(styles) = cardinality(style_scores))
);

CREATE INDEX sonic_analysis_projection ON sonic_analysis USING gin (projection_bands);

-- Playback plans and expiring file tickets share a row.

CREATE TABLE playback_sessions (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    account_session_id uuid NOT NULL,
    file_id uuid NOT NULL REFERENCES library_files(id) ON DELETE CASCADE,
    ticket_hash bytea NOT NULL UNIQUE CHECK (octet_length(ticket_hash) = 32),
    file_stamp text NOT NULL CHECK (file_stamp <> ''),
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL DEFAULT (now() + interval '4 hours'),
    last_read_at timestamptz,
    mode text NOT NULL CHECK (mode IN ('direct', 'transcode')),
    container text,
    video_codec text,
    audio_codec text,
    subtitle_codec text,
    quality text,
    video_stream_id uuid,
    audio_stream_id uuid,
    subtitle_stream_id uuid,
    next_entity_id uuid REFERENCES entities(id) ON DELETE SET NULL,
    entity_id uuid REFERENCES entities(id) ON DELETE CASCADE,
    counted_at timestamptz,
    last_observed_at timestamptz,
    listened_ms bigint NOT NULL DEFAULT 0 CHECK (listened_ms >= 0),
    part_start_ms bigint CHECK (part_start_ms >= 0),
    part_duration_ms bigint CHECK (part_duration_ms >= 0),
    video_stream_kind text GENERATED ALWAYS AS ('video'::text) STORED,
    audio_stream_kind text GENERATED ALWAYS AS ('audio'::text) STORED,
    subtitle_stream_kind text GENERATED ALWAYS AS ('subtitle'::text) STORED,
    FOREIGN KEY (account_session_id, account_id) REFERENCES account_sessions (id, account_id)
        ON DELETE CASCADE,
    FOREIGN KEY (entity_id, file_id) REFERENCES entity_files (entity_id, file_id) ON DELETE CASCADE,
    FOREIGN KEY (video_stream_id, file_id, video_stream_kind) REFERENCES file_streams (id, file_id, kind)
        ON DELETE CASCADE,
    FOREIGN KEY (audio_stream_id, file_id, audio_stream_kind) REFERENCES file_streams (id, file_id, kind)
        ON DELETE CASCADE,
    FOREIGN KEY (subtitle_stream_id, file_id, subtitle_stream_kind) REFERENCES file_streams (id, file_id, kind)
        ON DELETE CASCADE,
    CHECK (expires_at > created_at AND last_read_at >= created_at)
);

CREATE INDEX playback_sessions_account ON playback_sessions (account_id, created_at DESC, id);
CREATE INDEX playback_sessions_sign_in ON playback_sessions (account_session_id, account_id);
CREATE INDEX playback_sessions_file ON playback_sessions (file_id, id);
CREATE INDEX playback_sessions_entity ON playback_sessions (entity_id, file_id);
CREATE INDEX playback_sessions_video ON playback_sessions (video_stream_id, file_id);
CREATE INDEX playback_sessions_audio ON playback_sessions (audio_stream_id, file_id);
CREATE INDEX playback_sessions_subtitle ON playback_sessions (subtitle_stream_id, file_id);
CREATE INDEX playback_sessions_next ON playback_sessions (next_entity_id);
CREATE INDEX playback_sessions_expiry ON playback_sessions (expires_at);

-- Hide and revoke in the transaction that sets removed_at. The purge worker
-- can then find the tombstone after a restart and remove children in batches.

CREATE FUNCTION require_active_library() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    removed timestamptz;
    current_stamp text;
BEGIN
    -- These locks serialize new grants and tickets with library retirement.
    IF TG_TABLE_NAME = 'playback_sessions' THEN
        SELECT library.removed_at, file.content_stamp INTO removed, current_stamp
        FROM library_files AS file
        JOIN library_paths AS root ON root.id = file.library_path_id
        JOIN libraries AS library ON library.id = root.library_id
        WHERE file.id = NEW.file_id
        FOR SHARE OF library, file;

        IF FOUND AND current_stamp IS DISTINCT FROM NEW.file_stamp THEN
            RAISE EXCEPTION 'ticket does not match the current file stamp' USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        SELECT removed_at INTO removed FROM libraries WHERE id = NEW.library_id FOR SHARE;
    END IF;

    IF removed IS NOT NULL THEN
        RAISE EXCEPTION 'library is being removed' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER library_access_active
    BEFORE INSERT OR UPDATE OF library_id ON library_access
    FOR EACH ROW EXECUTE FUNCTION require_active_library();

CREATE TRIGGER playback_sessions_library_active
    BEFORE INSERT OR UPDATE OF file_id, file_stamp ON playback_sessions
    FOR EACH ROW EXECUTE FUNCTION require_active_library();

CREATE FUNCTION revoke_removed_library_access() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.removed_at IS NULL THEN
        RAISE EXCEPTION 'a library pending purge cannot be restored' USING ERRCODE = 'check_violation';
    END IF;
    IF OLD.removed_at IS NOT NULL THEN
        RETURN NULL;
    END IF;

    DELETE FROM library_access WHERE library_id = NEW.id;
    DELETE FROM playback_sessions AS playback
    USING library_files AS file, library_paths AS root
    WHERE playback.file_id = file.id AND file.library_path_id = root.id AND root.library_id = NEW.id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER libraries_revoke_access
    AFTER UPDATE OF removed_at ON libraries
    FOR EACH ROW WHEN (OLD.removed_at IS DISTINCT FROM NEW.removed_at)
    EXECUTE FUNCTION revoke_removed_library_access();


-- Account state whose references are independent of the catalog

CREATE TABLE podcast_state (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    feed_key text NOT NULL CHECK (octet_length(feed_key) BETWEEN 1 AND 192),
    feed_url text NOT NULL CHECK (octet_length(feed_url) BETWEEN 1 AND 2048),
    episode_key text CHECK (octet_length(episode_key) BETWEEN 1 AND 384),
    subscribed boolean NOT NULL DEFAULT false,
    position_ms bigint NOT NULL DEFAULT 0 CHECK (position_ms >= 0),
    played boolean NOT NULL DEFAULT false,
    updated_at timestamptz NOT NULL DEFAULT now(),
    last_played_at timestamptz,
    undo_token uuid,
    undo_expires_at timestamptz,
    undo_total integer CHECK (undo_total > 0),
    previous_position_ms bigint CHECK (previous_position_ms >= 0),
    previous_played boolean,
    previous_updated_at timestamptz,
    previous_last_played_at timestamptz,
    bookmark_offsets_ms bigint[],
    bookmark_notes text[],
    CHECK (CASE WHEN episode_key IS NULL THEN position_ms = 0 AND NOT played ELSE NOT subscribed END),
    CHECK ((bookmark_offsets_ms IS NULL AND bookmark_notes IS NULL) OR
        (episode_key IS NOT NULL AND bookmark_offsets_ms IS NOT NULL AND bookmark_notes IS NOT NULL
         AND coalesce(array_ndims(bookmark_offsets_ms), 1) = 1 AND coalesce(array_ndims(bookmark_notes), 1) = 1
         AND cardinality(bookmark_offsets_ms) = cardinality(bookmark_notes)
         AND array_position(bookmark_offsets_ms, NULL) IS NULL AND 0 <= ALL(bookmark_offsets_ms))),
    UNIQUE NULLS NOT DISTINCT (account_id, feed_url, episode_key)
);

CREATE INDEX podcast_state_undo_group ON podcast_state (account_id, feed_url, undo_token)
    WHERE undo_token IS NOT NULL;
CREATE INDEX podcast_state_undo_expiry ON podcast_state (undo_expires_at)
    WHERE undo_expires_at IS NOT NULL;

CREATE TABLE radio_stations (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    station_key text CHECK (octet_length(station_key) BETWEEN 1 AND 512),
    name text CHECK (length(btrim(name)) BETWEEN 1 AND 240),
    stream_url text CHECK (octet_length(stream_url) BETWEEN 1 AND 2048),
    favorite boolean NOT NULL DEFAULT false,
    -- Custom stations keep their user-supplied details independently of any directory.
    genre text CHECK (octet_length(genre) BETWEEN 1 AND 120),
    description text CHECK (octet_length(description) BETWEEN 1 AND 4000),
    CHECK (CASE WHEN station_key IS NULL THEN name IS NOT NULL AND stream_url IS NOT NULL
                ELSE name IS NULL AND stream_url IS NULL END),
    UNIQUE (account_id, station_key),
    UNIQUE (account_id, stream_url)
);

-- Server operations

CREATE TABLE task_runs (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    task text NOT NULL CHECK (task <> ''),
    library_id uuid REFERENCES libraries(id) ON DELETE CASCADE,
    started_at timestamptz DEFAULT now(),
    finished_at timestamptz,
    outcome text CHECK (outcome IN ('completed', 'failed', 'cancelled', 'interrupted')),
    added_count bigint NOT NULL DEFAULT 0 CHECK (added_count >= 0),
    changed_count bigint NOT NULL DEFAULT 0 CHECK (changed_count >= 0),
    missing_count bigint NOT NULL DEFAULT 0 CHECK (missing_count >= 0),
    failed_count bigint NOT NULL DEFAULT 0 CHECK (failed_count >= 0),
    summary text,
    job_key bigint UNIQUE,
    queued_at timestamptz NOT NULL DEFAULT now(),
    manual boolean NOT NULL DEFAULT false,
    processed_count bigint NOT NULL DEFAULT 0 CHECK (processed_count >= 0),
    reused_count bigint NOT NULL DEFAULT 0 CHECK (reused_count >= 0),
    detected_count bigint NOT NULL DEFAULT 0 CHECK (detected_count >= 0),
    CHECK ((finished_at IS NULL) = (outcome IS NULL) AND finished_at >= started_at)
);

CREATE INDEX task_runs_library ON task_runs (library_id, started_at DESC, id);
CREATE INDEX task_runs_task ON task_runs (task, started_at DESC, id);
CREATE INDEX task_runs_schedule ON task_runs (task, queued_at DESC) WHERE library_id IS NULL;

CREATE TABLE audit_log (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid REFERENCES accounts(id) ON DELETE SET NULL,
    action text NOT NULL CHECK (action <> ''),
    object_type text NOT NULL CHECK (object_type <> ''),
    object_key text NOT NULL CHECK (object_key <> ''),
    created_at timestamptz NOT NULL DEFAULT now(),
    summary text
);

CREATE INDEX audit_log_account ON audit_log (account_id, created_at DESC, id);
CREATE INDEX audit_log_time ON audit_log (created_at DESC, id);

CREATE TABLE service_status (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    role text NOT NULL CHECK (role <> ''),
    started_at timestamptz NOT NULL DEFAULT now(),
    last_heartbeat_at timestamptz NOT NULL DEFAULT now(),
    cpu_percent real CHECK (cpu_percent >= 0 AND cpu_percent < 'Infinity'::real),
    resident_bytes bigint CHECK (resident_bytes >= 0),
    total_bytes bigint CHECK (total_bytes >= 0),
    available_bytes bigint CHECK (available_bytes >= 0),
    video_jobs integer CHECK (video_jobs >= 0),
    version text NOT NULL DEFAULT 'unknown',
    metadata_configured boolean NOT NULL DEFAULT false,
    CHECK (last_heartbeat_at >= started_at AND available_bytes <= total_bytes)
);

CREATE INDEX service_status_heartbeat ON service_status (last_heartbeat_at);

-- Fresh installations use these schedules when recurring jobs are enabled.
INSERT INTO config (account_id, key, value) VALUES
    (NULL, 'scan_schedule', '37 * * * *'),
    (NULL, 'sonic_schedule', '43 * * * *'),
    (NULL, 'metadata_schedule', '23 * * * *'),
    (NULL, 'cleanup_schedule', '17 * * * *'),
    (NULL, 'scan_enabled', 'false'),
    (NULL, 'sonic_enabled', 'false'),
    (NULL, 'metadata_enabled', 'false'),
    (NULL, 'cleanup_enabled', 'true');

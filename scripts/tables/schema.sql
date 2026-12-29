-- part tables
-- The server embeds this layout and functions.sql as one starting migration.
-- The transfer loads tables before building indexes and checking references.
-- River installs its own objects in the same private search path.
CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;
CREATE SCHEMA IF NOT EXISTS heya_server;
SET LOCAL search_path = heya_server;


CREATE FUNCTION heya_server.heya_audio_codec(codec text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE WHEN (codec ~~ 'pcm%'::text) THEN 'pcm'::text ELSE codec END;

CREATE FUNCTION heya_server.heya_genre_key(value text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN lower(regexp_replace(btrim(translate(value, '-'::text, ' '::text)), '\s+'::text, ' '::text, 'g'::text));


SET default_tablespace = '';

SET default_table_access_method = heap;

CREATE FUNCTION heya_server.heya_search_fold(input_text text) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN regexp_replace(lower(NORMALIZE(input_text, NFKD)), '[̀-ͯ]'::text, ''::text, 'g'::text);

CREATE FUNCTION heya_server.heya_search_loose(input_text text) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(input_text, '-'::text, ''::text), '.'::text, ''::text), ''''::text, ''::text), '’'::text, ''::text), '/'::text, ''::text), '‐'::text, ''::text), ':'::text, ''::text), ','::text, ''::text), '!'::text, ''::text), '?'::text, ''::text), '*'::text, ''::text);

CREATE FUNCTION heya_server.heya_search_squashed(title text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$ SELECT replace(CASE WHEN starts_with(title,'the ') THEN substr(title,5) ELSE title END,' ','') $$;

CREATE FUNCTION heya_server.heya_search_title(input_text text) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN heya_server.heya_search_loose(CASE WHEN (octet_length(input_text) = length(input_text)) THEN lower(input_text) ELSE heya_server.heya_search_fold(input_text) END);

CREATE FUNCTION heya_server.heya_season_repeats(season text, series text) RETURNS boolean
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $_$
    SELECT heya_search_fold(regexp_replace(season, '\s*\(\d{4}\)\s*$', ''))
         = heya_search_fold(regexp_replace(series, '\s*\(\d{4}\)\s*$', ''))
$_$;

CREATE FUNCTION heya_server.play_taste(plays bigint, at timestamp with time zone) RETURNS double precision
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$
    SELECT plays * power(2::float8, (extract(epoch FROM at)::float8 - 1577836800) / 15552000)
$$;

CREATE FUNCTION heya_server.tag_bpm(value text) RETURNS smallint
    LANGUAGE sql IMMUTABLE
    AS $_$
    SELECT CASE WHEN value ~ '^ *[0-9]{1,3}([.][0-9]+)? *$' THEN
        CASE WHEN round(value::numeric) BETWEEN 30 AND 300 THEN round(value::numeric)::smallint END
    END
$_$;

CREATE FUNCTION heya_server.tag_mbid(value text) RETURNS uuid
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
    AS $$
-- Not an SQL function: the planner would try the cast of a value that is no
-- UUID before the check.
BEGIN
    IF pg_input_is_valid(value,'uuid') THEN
        IF value::uuid::text !~
            '^([0-9a-f])\1{7}-([0-9a-f])\2{3}-([0-9a-f])\3{3}-([0-9a-f])\4{3}-' THEN
            RETURN value::uuid;
        END IF;
    END IF;
    RETURN NULL;
END
$$;

-- ACCOUNTS AND ACCESS

-- Rights, limits and edit revisions belong to an account even before its first sign-in.
CREATE TABLE accounts (
    id uuid DEFAULT uuidv7() NOT NULL,
    username text NOT NULL,
    password_hash text NOT NULL,
    is_admin boolean DEFAULT false NOT NULL,
    disabled boolean DEFAULT false NOT NULL,
    profile_revision bigint DEFAULT 0 NOT NULL,
    all_libraries boolean DEFAULT false NOT NULL,
    max_video_height integer,
    max_video_kbps integer,
    max_music_kbps integer,
    may_convert_video boolean DEFAULT true NOT NULL,
    max_streams integer,
    may_download boolean DEFAULT true NOT NULL,
    may_edit_metadata boolean DEFAULT false NOT NULL,
    may_see_activity boolean DEFAULT false NOT NULL,
    max_age smallint,
    show_unrated boolean DEFAULT false NOT NULL,
    may_translate boolean DEFAULT true NOT NULL,
    may_fetch_subtitles boolean DEFAULT true NOT NULL,
    may_share_playing boolean,
    room_invitations boolean DEFAULT true NOT NULL,
    outside_max_streams integer,
    outside_max_video_height integer,
    outside_max_video_kbps integer,
    outside_max_music_kbps integer,
    may_use_mcp boolean DEFAULT true NOT NULL,
    mcp_off boolean DEFAULT false NOT NULL,
    may_use_ai boolean DEFAULT false NOT NULL,
    ai_off boolean DEFAULT false NOT NULL,
    ai_history boolean DEFAULT false NOT NULL,
    may_request boolean DEFAULT false NOT NULL,
    CHECK (((NOT is_admin) OR ((max_video_height IS NULL) AND (max_video_kbps IS NULL) AND (max_music_kbps IS NULL) AND may_convert_video AND (max_streams IS NULL) AND may_download AND (max_age IS NULL)))),
    CHECK (((max_age IS NULL) OR (NOT may_edit_metadata))),
    CHECK ((max_age >= 0)),
    CHECK ((max_music_kbps > 0)),
    CHECK ((max_streams > 0)),
    CHECK ((max_video_height > 0)),
    CHECK ((max_video_kbps > 0)),
    CHECK ((password_hash <> ''::text)),
    CHECK ((profile_revision >= 0)),
    CHECK (((length(btrim(username)) >= 1) AND (length(btrim(username)) <= 100)))
);

-- Token revocation and expiry apply to each sign-in separately.
CREATE TABLE account_sessions (
    id uuid DEFAULT uuidv7() NOT NULL,
    account_id uuid NOT NULL,
    token_hash bytea NOT NULL,
    device_name text,
    created_at timestamptz DEFAULT now() NOT NULL,
    last_seen_at timestamptz DEFAULT now() NOT NULL,
    expires_at timestamptz DEFAULT (now() + '30 days'::interval) NOT NULL,
    revoked_at timestamptz,
    api_token boolean DEFAULT false NOT NULL,
    app text,
    read_only boolean DEFAULT false NOT NULL,
    used_by text,
    CHECK ((app = ANY (ARRAY['jellyfin'::text, 'subsonic'::text]))),
    CHECK (((app IS NULL) OR (NOT api_token))),
    CHECK (((last_seen_at >= created_at) AND (expires_at > created_at) AND (revoked_at >= created_at))),
    CHECK (((length(btrim(device_name)) >= 1) AND (length(btrim(device_name)) <= 80))),
    CHECK ((api_token OR (NOT read_only))),
    CHECK ((octet_length(token_hash) = 32)),
    CHECK (((length(used_by) >= 1) AND (length(used_by) <= 80)))
);

-- A music app needs its sealed password only while the matching sign-in lasts.
CREATE TABLE app_passwords (
    session_id uuid NOT NULL,
    sealed text NOT NULL,
    CHECK ((sealed <> ''::text))
);

-- Other apps own these keys and have their own storage limits.
CREATE TABLE app_settings (
    account_id uuid NOT NULL,
    app text NOT NULL,
    page text NOT NULL,
    key text NOT NULL,
    value text NOT NULL,
    CHECK ((char_length(app) <= 100)),
    CHECK ((char_length(key) <= 200)),
    CHECK ((char_length(page) <= 100)),
    CHECK ((char_length(value) <= 4000))
);

-- A device reports playback limits that cannot be inferred from its account.
CREATE TABLE device_abilities (
    account_id uuid NOT NULL,
    app text NOT NULL,
    device_name text NOT NULL,
    av1 boolean,
    hevc boolean,
    ten_bit boolean,
    hdr boolean,
    dts boolean,
    truehd boolean,
    max_height integer,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((max_height = ANY (ARRAY[480, 720, 1080, 1440, 2160])))
);

-- Explicit grants survive changes to the account defaults.
CREATE TABLE library_access (
    account_id uuid NOT NULL,
    library_id uuid NOT NULL
);

-- Server defaults and personal choices can apply to a recording across several copies.
CREATE TABLE config (
    account_id uuid,
    key text NOT NULL,
    value text NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CHECK (((octet_length(key) >= 1) AND (octet_length(key) <= 160)))
);

-- A path credential must never qualify as a server setting.
CREATE TABLE libraries_config (
    library_id uuid NOT NULL,
    library_path_id uuid,
    key text NOT NULL,
    value text NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CHECK (
CASE
    WHEN (key = ANY (ARRAY['share_type'::text, 'smb_host'::text, 'smb_port'::text, 'smb_share'::text, 'smb_credential'::text, 'smb_credential_scheme'::text])) THEN (library_path_id IS NOT NULL)
    WHEN (key = ANY (ARRAY['scheduled_scans'::text, 'metadata_lookups'::text])) THEN (library_path_id IS NULL)
    ELSE true
END),
    CHECK (((octet_length(key) >= 1) AND (octet_length(key) <= 160)))
);

-- Returning clients need monotonic account, section and administrator counters.
CREATE TABLE revisions (
    scope text NOT NULL CHECK (scope IN ('changes', 'profile')),
    account_id uuid,
    section text,
    revision bigint DEFAULT 1 NOT NULL,
    CHECK (NOT (scope = 'profile') OR (account_id IS NOT NULL AND section IS NOT NULL)),
    CHECK (NOT (scope = 'profile') OR ((section = ANY (ARRAY['preferences'::text, 'saved'::text, 'loved'::text, 'loved_albums'::text, 'loved_artists'::text, 'reactions'::text, 'unlearned'::text, 'playlists'::text, 'lists'::text, 'book_bookmarks'::text, 'audio_bookmarks'::text, 'subscriptions'::text, 'queue'::text, 'progress'::text, 'history'::text, 'podcasts'::text, 'radio'::text]))))
);

-- A transaction publishes each changed section once at commit.
CREATE TABLE profile_pending (
    tx xid8 DEFAULT pg_current_xact_id() NOT NULL,
    account_id uuid NOT NULL,
    section text NOT NULL
);

-- Daily user quotas and monthly provider reservations need atomic updates before a request.
CREATE TABLE usage_buckets (
    unit text NOT NULL CHECK (unit IN ('account_characters', 'ai_micros', 'downloads', 'provider_characters')),
    account_id uuid,
    day date,
    characters bigint,
    downloads integer,
    maker text,
    month date,
    micros bigint,
    CHECK ((unit IN ('account_characters','downloads')) = (account_id IS NOT NULL)),
    CHECK (num_nonnulls(day, month) = 1),
    CHECK (num_nonnulls(characters, downloads, micros) = 1),
    CHECK ((unit = 'provider_characters') = (maker IS NOT NULL)),
    CHECK (NOT (unit = 'account_characters') OR (account_id IS NOT NULL AND day IS NOT NULL AND characters IS NOT NULL)),
    CHECK (NOT (unit = 'account_characters') OR ((characters >= 0))),
    CHECK (NOT (unit = 'downloads') OR (account_id IS NOT NULL AND day IS NOT NULL AND downloads IS NOT NULL)),
    CHECK (NOT (unit = 'downloads') OR ((downloads >= 0))),
    CHECK (NOT (unit = 'provider_characters') OR (maker IS NOT NULL AND month IS NOT NULL AND characters IS NOT NULL)),
    CHECK (NOT (unit = 'provider_characters') OR ((characters >= 0))),
    CHECK (NOT (unit = 'provider_characters') OR ((maker = ANY (ARRAY['deepl'::text, 'google'::text])))),
    CHECK (NOT (unit = 'provider_characters') OR ((EXTRACT(day FROM month) = (1)::numeric))),
    CHECK (NOT (unit = 'ai_micros') OR (month IS NOT NULL AND micros IS NOT NULL)),
    CHECK (NOT (unit = 'ai_micros') OR ((micros >= 0))),
    CHECK (NOT (unit = 'ai_micros') OR ((EXTRACT(day FROM month) = (1)::numeric)))
);

-- The monthly limit cannot explain charges by model and task.
CREATE TABLE ai_use (
    month date NOT NULL,
    task text NOT NULL,
    model text NOT NULL,
    micros bigint DEFAULT 0 NOT NULL,
    requests bigint DEFAULT 0 NOT NULL,
    input_tokens bigint DEFAULT 0 NOT NULL,
    output_tokens bigint DEFAULT 0 NOT NULL,
    CHECK ((micros >= 0)),
    CHECK ((EXTRACT(day FROM month) = (1)::numeric))
);

-- LIBRARIES AND FILES

-- Library identity and access exist even without files.
CREATE TABLE libraries (
    id uuid DEFAULT uuidv7() NOT NULL,
    name text NOT NULL,
    kind text NOT NULL,
    removed_at timestamptz,
    CHECK ((kind = ANY (ARRAY['movies'::text, 'tv'::text, 'anime'::text, 'music'::text, 'books'::text, 'audiobooks'::text]))),
    CHECK (((length(btrim(name)) >= 1) AND (length(btrim(name)) <= 160)))
);

-- Each storage root has its own location and availability.
CREATE TABLE library_paths (
    id uuid DEFAULT uuidv7() NOT NULL,
    library_id uuid NOT NULL,
    path text NOT NULL,
    local_path text,
    answered_at timestamptz,
    CHECK (((octet_length(local_path) >= 1) AND (octet_length(local_path) <= 4096)))
);

-- Inventory preserves identity, stamps and scan status even before a match.
CREATE TABLE library_files (
    id uuid NOT NULL,
    library_path_id uuid NOT NULL,
    path text COLLATE "C" NOT NULL,
    size_bytes bigint NOT NULL,
    modified_at timestamptz NOT NULL,
    class text NOT NULL,
    status text DEFAULT 'ok'::text NOT NULL,
    probed_at timestamptz,
    container text,
    duration_ms bigint,
    content_stamp text NOT NULL,
    inspection_pending boolean DEFAULT false NOT NULL,
    rescan_needed boolean DEFAULT false NOT NULL,
    verification_needed boolean DEFAULT false NOT NULL,
    retry_count integer DEFAULT 0 NOT NULL,
    last_error text,
    primary_file_id uuid,
    library_id uuid NOT NULL,
    primary_scope uuid GENERATED ALWAYS AS (
CASE
    WHEN (class = 'primary'::text) THEN library_id
    ELSE NULL::uuid
END) STORED,
    markers_checked_at timestamptz,
    markers_check_failed boolean DEFAULT false NOT NULL,
    markers_detected_stamp text,
    created_at timestamptz,
    arrived_at timestamptz,
    missing_since timestamptz,
    CHECK (((primary_file_id IS NULL) OR ((primary_file_id <> id) AND (class <> 'primary'::text)))),
    CHECK ((class = ANY (ARRAY['primary'::text, 'extra'::text, 'sidecar'::text, 'artwork'::text]))),
    CHECK ((content_stamp <> ''::text)),
    CHECK ((duration_ms >= 0)),
    CHECK (((octet_length(path) >= 1) AND (octet_length(path) <= 2500) AND ("left"(path, 1) <> '/'::text) AND (path !~ '(^|/)[.][.]?(/|$)'::text))),
    CHECK ((retry_count >= 0)),
    CHECK ((size_bytes >= 0)),
    CHECK ((status = ANY (ARRAY['ok'::text, 'missing'::text, 'error'::text, 'encrypted'::text])))
);

-- Ordered tags, manual assignments and sidecar hints survive changes to the source file.
CREATE TABLE file_details (
    file_id uuid NOT NULL,
    key text NOT NULL,
    ordinal integer DEFAULT 0 NOT NULL,
    value text NOT NULL,
    CHECK (key NOT IN ('companion_path', 'companion_stamp', 'probe_stream_attached_pic', 'probe_stream_avg_frame_rate', 'probe_stream_bits_per_raw_sample', 'probe_stream_bits_per_sample', 'probe_stream_channel_layout', 'probe_stream_codec_tag_string', 'probe_stream_color_range', 'probe_stream_color_space', 'probe_stream_display_aspect_ratio', 'probe_stream_duration', 'probe_stream_dv_level', 'probe_stream_dv_profile', 'probe_stream_field_order', 'probe_stream_level', 'probe_stream_pix_fmt', 'probe_stream_profile', 'probe_stream_r_frame_rate', 'probe_stream_sample_aspect_ratio', 'probe_stream_sample_fmt', 'probe_stream_sample_rate', 'probe_stream_tag_title', 'probe_stream_hdr10plus')),
    CHECK (((octet_length(key) >= 1) AND (octet_length(key) <= 160))),
    CHECK ((ordinal >= 0))
);

-- A companion can disappear before the next comparison of its path and stamp.

CREATE TABLE file_companions (
    file_id uuid NOT NULL,
    ordinal integer NOT NULL CHECK (ordinal >= 0),
    path text NOT NULL,
    stamp text NOT NULL
);

-- The probe also reports streams with no playable track.

CREATE TABLE file_stream_facts (
    file_id uuid NOT NULL,
    ordinal integer NOT NULL CHECK (ordinal >= 0),
    attached_pic text,
    avg_frame_rate text,
    bits_per_raw_sample text,
    bits_per_sample text,
    channel_layout text,
    codec_tag_string text,
    color_range text,
    color_space text,
    display_aspect_ratio text,
    duration text,
    dv_level text,
    dv_profile text,
    field_order text,
    level text,
    pix_fmt text,
    profile text,
    r_frame_rate text,
    sample_aspect_ratio text,
    sample_fmt text,
    sample_rate text,
    tag_title text,
    hdr10plus text,
    CHECK (num_nonnulls(attached_pic, avg_frame_rate, bits_per_raw_sample, bits_per_sample, channel_layout, codec_tag_string, color_range, color_space, display_aspect_ratio, duration, dv_level, dv_profile, field_order, level, pix_fmt, profile, r_frame_rate, sample_aspect_ratio, sample_fmt, sample_rate, tag_title, hdr10plus) > 0)
);

-- Playback and downloads need selectable streams and separate subtitle ownership.
CREATE TABLE file_streams (
    id uuid DEFAULT uuidv7() NOT NULL,
    file_id uuid NOT NULL,
    kind text NOT NULL,
    source text DEFAULT 'embedded'::text NOT NULL,
    stream_index integer DEFAULT 0 NOT NULL,
    codec text,
    language text,
    title text,
    channels integer,
    width integer,
    height integer,
    bitrate_bps bigint,
    hdr boolean DEFAULT false NOT NULL,
    color_transfer text,
    color_primaries text,
    is_default boolean DEFAULT false NOT NULL,
    is_forced boolean DEFAULT false NOT NULL,
    external_path text,
    gapless_delay_samples bigint,
    gapless_padding_samples bigint,
    track_gain_db real,
    album_gain_db real,
    downloaded_by uuid,
    provider text,
    hearing_impaired boolean DEFAULT false NOT NULL,
    provider_file bigint,
    CHECK ((abs(album_gain_db) < 'Infinity'::real)),
    CHECK ((bitrate_bps >= 0)),
    CHECK ((channels > 0)),
    CHECK (
CASE
    WHEN (source = 'embedded'::text) THEN (external_path IS NULL)
    ELSE ((kind = 'subtitle'::text) AND (external_path IS NOT NULL))
END),
    CHECK (((source = 'download'::text) OR ((downloaded_by IS NULL) AND (provider IS NULL)))),
    CHECK (((octet_length(external_path) >= 1) AND (octet_length(external_path) <= 2500))),
    CHECK ((gapless_delay_samples >= 0)),
    CHECK ((gapless_padding_samples >= 0)),
    CHECK ((height > 0)),
    CHECK ((kind = ANY (ARRAY['video'::text, 'audio'::text, 'subtitle'::text]))),
    CHECK ((provider_file > 0)),
    CHECK (((provider_file IS NULL) OR (provider IS NOT NULL))),
    CHECK ((source = ANY (ARRAY['embedded'::text, 'sidecar'::text, 'download'::text]))),
    CHECK ((stream_index >= 0)),
    CHECK ((abs(track_gain_db) < 'Infinity'::real)),
    CHECK ((width > 0))
);

-- Usable tag tempos support fast range filters without reading every raw tag.
CREATE TABLE file_tempo (
    file_id uuid NOT NULL,
    bpm smallint NOT NULL,
    CHECK (((bpm >= 30) AND (bpm <= 300)))
);

-- File chapter references protect bookmarks while podcast chapters use episode time.
CREATE TABLE segments (
    owner text NOT NULL CHECK (owner IN ('file', 'podcast')),
    id uuid,
    file_id uuid,
    kind text,
    title text,
    start_ms bigint,
    end_ms bigint,
    ordinal integer,
    detection_signature text,
    chapter_ref uuid GENERATED ALWAYS AS (
CASE
    WHEN (kind = ANY (ARRAY['chapter'::text, 'audiobook_chapter'::text])) THEN id
    ELSE NULL::uuid
END) STORED,
    source text,
    episode_id uuid,
    episode_start_ms integer,
    CHECK (num_nonnulls(file_id, episode_id) = 1),
    CHECK (NOT (owner = 'file') OR (id IS NOT NULL AND file_id IS NOT NULL AND kind IS NOT NULL AND start_ms IS NOT NULL AND end_ms IS NOT NULL AND ordinal IS NOT NULL AND source IS NOT NULL)),
    CHECK (NOT (owner = 'file') OR ((end_ms > start_ms))),
    CHECK (NOT (owner = 'file') OR ((kind = ANY (ARRAY['chapter'::text, 'audiobook_chapter'::text, 'intro'::text, 'credits'::text, 'recap'::text, 'preview'::text])))),
    CHECK (NOT (owner = 'file') OR (((source = 'local'::text) OR ((kind = ANY (ARRAY['intro'::text, 'credits'::text, 'recap'::text, 'preview'::text])) AND (ordinal = 1))))),
    CHECK (NOT (owner = 'file') OR ((ordinal >= 0))),
    CHECK (NOT (owner = 'file') OR (((kind = ANY (ARRAY['intro'::text, 'credits'::text, 'recap'::text, 'preview'::text])) = (detection_signature IS NOT NULL)))),
    CHECK (NOT (owner = 'file') OR ((source = ANY (ARRAY['local'::text, 'theintrodb'::text, 'skipmedb'::text, 'aniskip'::text])))),
    CHECK (NOT (owner = 'file') OR ((start_ms >= 0))),
    CHECK (NOT (owner = 'podcast') OR (episode_id IS NOT NULL AND episode_start_ms IS NOT NULL AND title IS NOT NULL)),
    CHECK (NOT (owner = 'podcast') OR ((episode_start_ms >= 0)))
);

-- Recovery needs original checksums, removal groups and unfinished writes.
CREATE TABLE file_operations (
    operation text NOT NULL CHECK (operation IN ('save', 'trash')),
    id uuid DEFAULT uuidv7() NOT NULL,
    library_path_id uuid NOT NULL,
    path text COLLATE "C" NOT NULL,
    kind text,
    entity_id uuid,
    source text,
    original_sha256 bytea,
    size_bytes bigint NOT NULL,
    sha256 bytea,
    before_sha256 bytea,
    finished_at timestamptz,
    file_id uuid,
    removal_id uuid,
    modified_us bigint,
    removed_by uuid,
    removed_at timestamptz,
    moved_at timestamptz,
    CHECK (NOT (operation = 'save') OR (kind IS NOT NULL AND sha256 IS NOT NULL)),
    CHECK (NOT (operation = 'save') OR ((kind = ANY (ARRAY['nfo'::text, 'picture'::text, 'trickplay'::text])))),
    CHECK (NOT (operation = 'save') OR ((octet_length(original_sha256) = 32))),
    CHECK (NOT (operation = 'save') OR ((octet_length(sha256) = 32))),
    CHECK (NOT (operation = 'trash') OR (removal_id IS NOT NULL AND modified_us IS NOT NULL AND removed_at IS NOT NULL))
);

-- Editions and multipart items can share the same file.
CREATE TABLE entity_files (
    entity_id uuid NOT NULL,
    file_id uuid NOT NULL,
    part_number integer DEFAULT 1 NOT NULL,
    edition_label text,
    library_id uuid NOT NULL,
    CHECK ((part_number > 0))
);

-- Interrupted walks need the last completed branch and staged work.
CREATE TABLE scan_checkpoints (
    library_path_id uuid NOT NULL,
    branch_path text COLLATE "C" NOT NULL,
    relative_path text COLLATE "C" NOT NULL,
    branch_fingerprint text,
    size_bytes bigint,
    modified_at timestamptz,
    content_stamp text,
    skip_reason text,
    settled_job bigint,
    settled_at timestamptz,
    CHECK ((("left"(branch_path, 1) <> '/'::text) AND (branch_path !~ '(^|/)[.][.]?(/|$)'::text))),
    CHECK (((octet_length(branch_path) + octet_length(relative_path)) <= 2500)),
    CHECK (
CASE
    WHEN (relative_path = ''::text) THEN ((branch_fingerprint IS NOT NULL) AND (skip_reason IS NULL) AND (size_bytes IS NULL) AND (modified_at IS NULL) AND (content_stamp IS NULL))
    WHEN (skip_reason IS NOT NULL) THEN ((branch_fingerprint IS NULL) AND (size_bytes IS NULL) AND (modified_at IS NULL) AND (content_stamp IS NULL))
    ELSE ((branch_fingerprint IS NULL) AND (size_bytes IS NOT NULL) AND (modified_at IS NOT NULL) AND (content_stamp IS NOT NULL))
END),
    CHECK ((("left"(relative_path, 1) <> '/'::text) AND (relative_path !~ '(^|/)[.][.]?(/|$)'::text))),
    CHECK ((size_bytes >= 0))
);

-- A missing file may await review before removal.
CREATE TABLE scan_missing (
    file_id uuid NOT NULL,
    library_path_id uuid NOT NULL,
    job_id bigint NOT NULL,
    reason text NOT NULL,
    found_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((reason = ANY (ARRAY['gone'::text, 'folder_empty'::text, 'over_limit'::text, 'held'::text, 'marked'::text])))
);

-- A file stamp alone cannot identify the output format or a failed plan.
CREATE TABLE preview_names (
    file_id uuid NOT NULL,
    stamp text NOT NULL,
    format text NOT NULL,
    name text
);

-- Seeking needs checked sheet geometry and a record of unusable sheets.
CREATE TABLE trickplay_sets (
    file_id uuid NOT NULL,
    folder text NOT NULL,
    columns smallint NOT NULL,
    rows smallint NOT NULL,
    interval_ms integer NOT NULL,
    pictures integer NOT NULL,
    video_stamp text NOT NULL,
    sheets_stamp text NOT NULL,
    CHECK ((columns > 0)),
    CHECK ((interval_ms > 0)),
    CHECK ((pictures >= 0)),
    CHECK ((rows > 0))
);

-- CATALOG AND MATCHING

-- Browse and access checks need the common item and its library hierarchy.
CREATE TABLE entities (
    id uuid DEFAULT uuidv7() NOT NULL,
    library_id uuid NOT NULL,
    entity_key text NOT NULL,
    kind text NOT NULL,
    parent_id uuid,
    title text NOT NULL,
    sort_title text COLLATE "C" NOT NULL,
    display_title text NOT NULL,
    search_terms text DEFAULT ''::text NOT NULL,
    year integer,
    release_date date,
    duration_ms bigint,
    rating real,
    critic_rating real,
    audience_rating real,
    added_at timestamptz DEFAULT now() NOT NULL,
    changed_at timestamptz DEFAULT now() NOT NULL,
    available boolean DEFAULT true NOT NULL,
    uhd boolean DEFAULT false NOT NULL,
    hdr boolean DEFAULT false NOT NULL,
    lossless boolean DEFAULT false NOT NULL,
    parent_kind text GENERATED ALWAYS AS (
CASE kind
    WHEN 'season'::text THEN 'series'::text
    WHEN 'episode'::text THEN 'season'::text
    WHEN 'album'::text THEN 'artist'::text
    WHEN 'track'::text THEN 'album'::text
    ELSE NULL::text
END) STORED,
    search_title text GENERATED ALWAYS AS (heya_search_title(display_title)) STORED,
    search_loose text GENERATED ALWAYS AS (heya_search_loose(search_terms)) STORED,
    several_files boolean DEFAULT false NOT NULL,
    min_age smallint DEFAULT 0,
    dolby_vision boolean DEFAULT false NOT NULL,
    hdr10_plus boolean DEFAULT false NOT NULL,
    atmos boolean DEFAULT false NOT NULL,
    CHECK (((audience_rating >= (0)::double precision) AND (audience_rating <= (100)::double precision))),
    CHECK (((parent_id IS NOT NULL) = (kind = ANY (ARRAY['season'::text, 'episode'::text, 'album'::text, 'track'::text])))),
    CHECK ((parent_id <> id)),
    CHECK (((critic_rating >= (0)::double precision) AND (critic_rating <= (100)::double precision))),
    CHECK ((btrim(display_title) <> ''::text)),
    CHECK ((duration_ms >= 0)),
    CHECK (((octet_length(entity_key) >= 1) AND (octet_length(entity_key) <= 2048))),
    CHECK ((kind = ANY (ARRAY['movie'::text, 'series'::text, 'season'::text, 'episode'::text, 'artist'::text, 'album'::text, 'track'::text, 'book'::text, 'audiobook'::text]))),
    CHECK (((rating >= (0)::double precision) AND (rating <= (100)::double precision))),
    CHECK (((octet_length(sort_title) >= 1) AND (octet_length(sort_title) <= 2500))),
    CHECK ((btrim(title) <> ''::text)),
    CHECK (((year >= 1) AND (year <= 9999)))
);

-- Each kind has its own numbering, artist or language fields.
CREATE TABLE entity_specs (
    kind text NOT NULL CHECK (kind IN ('album', 'artist', 'episode', 'season', 'series', 'track')),
    id uuid NOT NULL,
    anime boolean,
    status text,
    episode_order text,
    order_choice text,
    season_number integer,
    episode_number integer,
    absolute_number integer,
    tvdb_season integer,
    tvdb_number integer,
    artist_type text,
    release_type text,
    primary_artist_id uuid,
    loudness_lufs real,
    true_peak_dbtp real,
    loudness_key text,
    disc_number integer,
    track_number integer,
    artist_ref uuid GENERATED ALWAYS AS (CASE WHEN kind = 'artist' THEN id END) STORED UNIQUE,
    album_ref uuid GENERATED ALWAYS AS (CASE WHEN kind = 'album' THEN id END) STORED UNIQUE,
    track_ref uuid GENERATED ALWAYS AS (CASE WHEN kind = 'track' THEN id END) STORED UNIQUE,
    CHECK (NOT (kind = 'series') OR (anime IS NOT NULL)),
    CHECK (NOT (kind = 'series') OR ((order_choice = 'files'::text))),
    CHECK (NOT (kind = 'season') OR (season_number IS NOT NULL)),
    CHECK (NOT (kind = 'season') OR ((season_number >= 0))),
    CHECK (NOT (kind = 'episode') OR (episode_number IS NOT NULL)),
    CHECK (NOT (kind = 'episode') OR ((absolute_number > 0))),
    CHECK (NOT (kind = 'episode') OR ((episode_number >= 0))),
    CHECK (NOT (kind = 'episode') OR (((tvdb_season IS NULL) = (tvdb_number IS NULL)))),
    CHECK (NOT (kind = 'episode') OR ((tvdb_number >= 0))),
    CHECK (NOT (kind = 'episode') OR ((tvdb_season >= 0))),
    CHECK (NOT (kind = 'artist') OR ((artist_type = ANY (ARRAY['person'::text, 'group'::text])))),
    CHECK (NOT (kind = 'album') OR (primary_artist_id IS NOT NULL)),
    CHECK (NOT (kind = 'track') OR (disc_number IS NOT NULL)),
    CHECK (NOT (kind = 'track') OR ((disc_number > 0))),
    CHECK (NOT (kind = 'track') OR ((track_number > 0)))
);

-- Ordered facts, search names and manual edits need distinct replacement rules.
CREATE TABLE entity_fields (
    field_type text NOT NULL CHECK (field_type IN ('detail', 'edit', 'name')),
    entity_id uuid NOT NULL,
    key text,
    ordinal integer,
    value text,
    "position" smallint,
    name text,
    search_name text GENERATED ALWAYS AS (heya_search_title(name)) STORED,
    language text,
    source text,
    original text,
    CHECK (NOT (field_type = 'detail') OR (key IS NOT NULL AND ordinal IS NOT NULL AND value IS NOT NULL)),
    CHECK (NOT (field_type = 'detail') OR (((octet_length(key) >= 1) AND (octet_length(key) <= 160)))),
    CHECK (NOT (field_type = 'detail') OR ((ordinal >= 0))),
    CHECK (NOT (field_type = 'name') OR ("position" IS NOT NULL AND name IS NOT NULL AND source IS NOT NULL)),
    CHECK (NOT (field_type = 'name') OR ((btrim(name) <> ''::text))),
    CHECK (NOT (field_type = 'name') OR ((source = ANY (ARRAY['release'::text, 'alias'::text, 'store'::text, 'hint'::text, 'sound'::text])))),
    CHECK (NOT (field_type = 'edit') OR (key IS NOT NULL AND value IS NOT NULL)),
    CHECK (NOT (field_type = 'edit') OR (((octet_length(key) >= 1) AND (octet_length(key) <= 160))))
);

-- Filter values include projected stream formats and the chosen display label.
CREATE TABLE entity_facets (
    facet text NOT NULL CHECK (facet IN ('codec', 'label', 'stream')),
    entity_id uuid NOT NULL,
    field text,
    value text,
    codec text,
    label text,
    name text,
    main boolean,
    CHECK (NOT (facet = 'stream') OR (field IS NOT NULL AND value IS NOT NULL)),
    CHECK (NOT (facet = 'codec') OR (codec IS NOT NULL)),
    CHECK (NOT (facet = 'label') OR (label IS NOT NULL AND name IS NOT NULL AND main IS NOT NULL))
);

-- Duplicate suppression needs ranking and grouping across libraries.
CREATE TABLE entity_copies (
    entity_id uuid NOT NULL,
    group_id uuid NOT NULL,
    library_id uuid NOT NULL,
    kind text NOT NULL,
    available boolean DEFAULT true NOT NULL,
    lossless boolean DEFAULT false NOT NULL,
    documented boolean DEFAULT false NOT NULL
);

-- A match carries provider evidence, retry state and a review decision.
CREATE TABLE entity_metadata (
    entity_id uuid NOT NULL,
    provider_entity_key uuid,
    match_state text DEFAULT 'queued'::text NOT NULL,
    language text,
    refreshed_at timestamptz,
    attempts integer DEFAULT 0 NOT NULL,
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
    acoustid_entity uuid,
    acoustid_receipt uuid,
    acoustid_score real,
    acoustid_delta_ms integer,
    acoustid_agreed text[],
    acoustid_alternatives integer,
    kind text NOT NULL,
    review_group text,
    review_group_key uuid,
    names_for uuid,
    CHECK ((acoustid_alternatives >= 0)),
    CHECK ((acoustid_delta_ms >= 0)),
    CHECK (((acoustid_score >= (0)::double precision) AND (acoustid_score <= (1)::double precision))),
    CHECK ((attempts >= 0)),
    CHECK (((match_state <> 'ready'::text) OR (provider_entity_key IS NOT NULL))),
    CHECK (((document_key IS NULL) OR (provider_entity_key IS NOT NULL))),
    CHECK ((match_state = ANY (ARRAY['queued'::text, 'pending'::text, 'ready'::text, 'needs_review'::text, 'no_match'::text, 'failed'::text]))),
    CHECK ((review_group = ANY (ARRAY['clear'::text, 'one'::text, 'same_name'::text, 'several'::text, 'none'::text])))
);

-- Undo needs the state before each accepted match.
CREATE TABLE metadata_undo (
    batch_id uuid NOT NULL,
    root_id uuid NOT NULL,
    entity_id uuid NOT NULL,
    account_id uuid,
    rule text,
    accepted_at timestamptz DEFAULT now() NOT NULL,
    undone_at timestamptz,
    choice_key text NOT NULL,
    had_row boolean NOT NULL,
    match_state text,
    provider_entity_key uuid,
    language text,
    refreshed_at timestamptz,
    attempts integer,
    next_retry_at timestamptz,
    last_error text,
    review_choice_key text,
    dismissed_fingerprint text,
    document_key text,
    lookup_request_key uuid,
    refresh_request_key uuid,
    evidence_fingerprint text,
    review_group text,
    review_group_key uuid,
    no_year boolean DEFAULT false NOT NULL,
    year integer,
    CHECK ((num_nonnulls(account_id, rule) <= 1))
);

-- Each review run has a requester, status and cancellation point.
CREATE TABLE review_fixes (
    id uuid NOT NULL,
    library_id uuid NOT NULL,
    kind text,
    account_id uuid,
    state text NOT NULL,
    paused boolean DEFAULT false NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    finished_at timestamptz,
    asking boolean DEFAULT false NOT NULL,
    ai_trouble text,
    CHECK ((state = ANY (ARRAY['looking'::text, 'found'::text, 'fixing'::text, 'done'::text, 'cancelled'::text])))
);

-- Each candidate keeps its own decision and result.
CREATE TABLE review_fix_items (
    fix_id uuid NOT NULL,
    entity_id uuid NOT NULL,
    lookup_request_key uuid,
    rule text,
    reason text,
    record_id uuid,
    record_title text,
    record_artist text,
    record_year integer,
    result text,
    asked boolean DEFAULT false NOT NULL,
    why text,
    chosen boolean DEFAULT false NOT NULL,
    CHECK ((num_nonnulls(rule, reason) <= 1))
);

-- Country and media type change the age behind a rating.
CREATE TABLE rating_ages (
    country text NOT NULL,
    kind text NOT NULL,
    rating text NOT NULL,
    age smallint NOT NULL,
    CHECK (((age >= 0) AND (age <= 21))),
    CHECK ((kind = ANY (ARRAY['movie'::text, 'series'::text])))
);

-- Age changes must finish before the transaction commits.
CREATE UNLOGGED TABLE age_due (
    entity_id uuid NOT NULL
);

-- An age alone cannot identify the source of an explicit rating.
CREATE TABLE explicit_songs (
    entity_id uuid NOT NULL,
    source text NOT NULL,
    CHECK ((source = ANY (ARRAY['record'::text, 'name'::text])))
);

-- A stable spelling keeps saved filters working after tags change.
CREATE TABLE genres (
    key text NOT NULL,
    name text NOT NULL
);

CREATE SEQUENCE library_deltas_source_id;

-- Signed changes avoid recounts and contention while a scan runs.
CREATE TABLE library_deltas (
    measure text NOT NULL CHECK (measure IN ('files', 'genre', 'letter', 'titles')),
    id bigint DEFAULT nextval('library_deltas_source_id') NOT NULL,
    library_id uuid NOT NULL,
    kind text,
    items bigint,
    roots bigint,
    files bigint,
    bytes bigint,
    genre text,
    first text COLLATE "C",
    CHECK ((measure = 'genre') = (genre IS NOT NULL)),
    CHECK ((measure = 'letter') = (first IS NOT NULL)),
    CHECK ((measure = 'files') = (kind IS NULL)),
    CHECK (NOT (measure = 'titles') OR (kind IS NOT NULL AND items IS NOT NULL AND roots IS NOT NULL)),
    CHECK (NOT (measure = 'files') OR (files IS NOT NULL AND bytes IS NOT NULL)),
    CHECK (NOT (measure = 'genre') OR (kind IS NOT NULL AND genre IS NOT NULL AND items IS NOT NULL)),
    CHECK (NOT (measure = 'letter') OR (kind IS NOT NULL AND first IS NOT NULL AND items IS NOT NULL))
);

-- Home needs the latest episode and available count without scanning each season.
CREATE TABLE season_counts (
    season_id uuid NOT NULL,
    episodes integer DEFAULT 0 NOT NULL,
    newest_at timestamptz
);

-- Story search needs the model, fingerprint and original vector.
CREATE TABLE video_embeddings (
    entity_id uuid NOT NULL,
    model text NOT NULL,
    fingerprint bytea NOT NULL,
    terms text[] DEFAULT '{}'::text[] NOT NULL,
    embedding real[] NOT NULL,
    CHECK (((array_ndims(embedding) = 1) AND (cardinality(embedding) = 384)))
);

-- Palettes belong to image versions shared by several items.
CREATE TABLE artwork_colors (
    version text NOT NULL,
    colors text[] NOT NULL,
    CHECK ((length(version) = 12))
);

-- PEOPLE AND MUSIC

-- A person can have screen credits without being a music artist.
CREATE TABLE people (
    id uuid DEFAULT uuidv7() NOT NULL,
    name text NOT NULL,
    photo text,
    external_keys text[] DEFAULT '{}'::text[] NOT NULL,
    details jsonb DEFAULT '{}'::jsonb NOT NULL,
    search_name text GENERATED ALWAYS AS (heya_search_title(name)) STORED,
    CHECK ((btrim(name) <> ''::text))
);

-- Ordered roles link a title to people or playable artists.
CREATE TABLE item_credits (
    credit_type text NOT NULL CHECK (credit_type IN ('artist', 'person')),
    entity_id uuid NOT NULL,
    person_id uuid,
    role text NOT NULL,
    "character" text,
    job text,
    department text,
    ordinal integer,
    artist_id uuid,
    record uuid,
    "position" integer,
    CHECK (num_nonnulls(person_id, artist_id) = 1),
    CHECK (NOT (credit_type = 'person') OR (person_id IS NOT NULL AND ordinal IS NOT NULL)),
    CHECK (NOT (credit_type = 'person') OR ((octet_length("character") <= 512))),
    CHECK (NOT (credit_type = 'person') OR ((octet_length(department) <= 512))),
    CHECK (NOT (credit_type = 'person') OR ((octet_length(job) <= 512))),
    CHECK (NOT (credit_type = 'person') OR ((ordinal >= 0))),
    CHECK (NOT (credit_type = 'person') OR ((role = ANY (ARRAY['cast'::text, 'crew'::text, 'author'::text, 'narrator'::text])))),
    CHECK (NOT (credit_type = 'artist') OR (artist_id IS NOT NULL)),
    CHECK (NOT (credit_type = 'artist') OR (((octet_length(role) >= 1) AND (octet_length(role) <= 160))))
);

-- A successful provider read can return no credits.
CREATE TABLE artist_credit_reads (
    record uuid NOT NULL,
    entity_id uuid NOT NULL
);

-- Ordered provider credits preserve evidence for a later match review.
CREATE TABLE artist_credits (
    record uuid NOT NULL,
    "position" integer NOT NULL,
    artist_record uuid,
    name text NOT NULL,
    mbid uuid,
    featured boolean NOT NULL
);

-- Only playable credits contribute to an incremental recount.
CREATE TABLE credit_entries (
    entry_type text NOT NULL CHECK (entry_type IN ('person', 'work')),
    entity_id uuid NOT NULL,
    n integer NOT NULL,
    album_id uuid NOT NULL,
    library_id uuid NOT NULL,
    role text,
    name text,
    folded text,
    mbid uuid,
    artist_id uuid,
    title text,
    movement text,
    number integer,
    CHECK (NOT (entry_type = 'person') OR (role IS NOT NULL AND name IS NOT NULL AND folded IS NOT NULL))
);

-- The Credits page needs counts and composer order across recordings.
CREATE TABLE credit_totals (
    entry_type text NOT NULL CHECK (entry_type IN ('person', 'work')),
    library_id uuid NOT NULL,
    fingerprint uuid NOT NULL,
    role text,
    key text NOT NULL,
    name text,
    spellings text NOT NULL,
    mbid uuid,
    artist_id uuid,
    tracks integer,
    albums integer,
    title text,
    composer_keys text[],
    composers text[],
    recordings integer,
    movements integer,
    CHECK (NOT (entry_type = 'person') OR (role IS NOT NULL AND name IS NOT NULL AND tracks IS NOT NULL AND albums IS NOT NULL)),
    CHECK (NOT (entry_type = 'work') OR (title IS NOT NULL AND composer_keys IS NOT NULL AND composers IS NOT NULL AND recordings IS NOT NULL AND movements IS NOT NULL))
);

-- Unresolved guest names must survive until an artist appears.
CREATE TABLE credit_guests (
    library_id uuid NOT NULL,
    credit text NOT NULL,
    name text NOT NULL,
    seen boolean NOT NULL,
    checked_at timestamptz DEFAULT now() NOT NULL,
    CHECK (((octet_length(credit) + octet_length(name)) <= 2000))
);

-- Printed credits preserve join phrases and instruments without a local artist.
CREATE TABLE music_contributors (
    id uuid DEFAULT uuidv7() NOT NULL,
    entity_id uuid NOT NULL,
    source text NOT NULL,
    ordinal integer NOT NULL,
    role text NOT NULL,
    label text NOT NULL,
    name text NOT NULL,
    join_phrase text,
    instrument text,
    artist_id uuid,
    musicbrainz_key uuid,
    CHECK ((btrim(name) <> ''::text)),
    CHECK ((ordinal >= 0)),
    CHECK ((role = ANY (ARRAY['composer'::text, 'lyricist'::text, 'conductor'::text, 'orchestra'::text, 'ensemble'::text, 'performer'::text, 'producer'::text, 'engineer'::text, 'mixer'::text, 'remixer'::text, 'arranger'::text, 'featured'::text, 'other'::text]))),
    CHECK ((source = ANY (ARRAY['local'::text, 'provider'::text, 'user'::text])))
);

-- Movements belong to recordings and share an external work key.
CREATE TABLE music_works (
    id uuid DEFAULT uuidv7() NOT NULL,
    entity_id uuid NOT NULL,
    source text NOT NULL,
    ordinal integer NOT NULL,
    musicbrainz_key uuid,
    title text,
    movement text,
    movement_number integer,
    movement_total integer,
    CHECK (((musicbrainz_key IS NOT NULL) OR (title IS NOT NULL) OR (movement IS NOT NULL))),
    CHECK ((movement_number > 0)),
    CHECK ((movement_total > 0)),
    CHECK ((ordinal >= 0)),
    CHECK ((source = ANY (ARRAY['local'::text, 'provider'::text, 'user'::text])))
);

-- Identical names can mean different people on different compilations.
CREATE TABLE music_name_people (
    library_id uuid NOT NULL,
    scope_id uuid NOT NULL,
    folded text NOT NULL,
    mbid uuid NOT NULL
);

-- Negative name lookups need a retry date even without a match.
CREATE TABLE music_artist_names (
    name text NOT NULL,
    mbid uuid,
    title text,
    checked_at timestamptz,
    tried_at timestamptz,
    CHECK (((mbid IS NULL) = (title IS NULL))),
    CHECK (((mbid IS NULL) OR (checked_at IS NOT NULL))),
    CHECK ((name <> ''::text))
);

-- A selection remembers which alternative it displaced.
CREATE TABLE music_cover_choices (
    entity_id uuid NOT NULL,
    library_path_id uuid,
    path text,
    url text,
    instead_of text NOT NULL,
    decided_at timestamptz DEFAULT now() NOT NULL,
    CHECK (((url IS NULL) = ((path IS NOT NULL) AND (library_path_id IS NOT NULL))))
);

-- Image scores let the chooser compare several covers without rereading them.
CREATE TABLE music_picture_marks (
    source text NOT NULL,
    width integer NOT NULL,
    height integer NOT NULL,
    mark bytea NOT NULL,
    trimmed bytea NOT NULL,
    colour bytea NOT NULL,
    sharpness real NOT NULL
);

-- A recording role and place cannot be inferred from its artist.
CREATE TABLE music_places (
    entity_id uuid NOT NULL,
    role text NOT NULL,
    place uuid NOT NULL,
    name text NOT NULL,
    area boolean NOT NULL,
    city text,
    CHECK ((btrim(name) <> ''::text)),
    CHECK ((role = ANY (ARRAY['recorded'::text, 'mixed'::text, 'mastered'::text, 'produced'::text, 'engineered'::text])))
);

-- Release keys and catalog numbers differ from labels found in file tags.
CREATE TABLE music_labels (
    album_id uuid NOT NULL,
    label uuid NOT NULL,
    ordinal integer NOT NULL,
    name text NOT NULL,
    catalog_number text,
    CHECK ((btrim(name) <> ''::text)),
    CHECK ((ordinal >= 0))
);

-- A cover links a track to the original work.
CREATE TABLE music_covers (
    track_id uuid NOT NULL,
    work uuid NOT NULL
);

-- Edition choices preserve fit evidence and manual decisions.
CREATE TABLE album_editions (
    album_id uuid NOT NULL,
    record_id uuid,
    record_title text,
    deezer text,
    apple text,
    barcode text,
    songs integer NOT NULL,
    fitting integer NOT NULL,
    record_songs integer,
    tied boolean DEFAULT false NOT NULL,
    state text NOT NULL,
    files_version text NOT NULL,
    checked_at timestamptz DEFAULT now() NOT NULL,
    searched_at timestamptz,
    editions_hash text,
    CHECK ((state = ANY (ARRAY['all'::text, 'most'::text, 'some'::text, 'none_fits'::text, 'unjudged'::text, 'kept'::text])))
);

-- Upcoming releases can exist before a local album does.
CREATE TABLE artist_releases (
    artist_id uuid NOT NULL,
    release_id uuid NOT NULL,
    kind text NOT NULL,
    title text NOT NULL,
    released_on date NOT NULL,
    cover text,
    CHECK ((kind = ANY (ARRAY['Album'::text, 'EP'::text, 'Single'::text])))
);

-- Redirects and undo snapshots must outlive removed identifiers.
CREATE TABLE song_joins (
    gone_id uuid NOT NULL,
    gone_key text NOT NULL,
    library_id uuid NOT NULL,
    into_id uuid NOT NULL,
    album_id uuid NOT NULL,
    kept jsonb NOT NULL,
    joined_at timestamptz DEFAULT now() NOT NULL,
    undone_at timestamptz
);

-- A provider answer includes attribution and can be a known miss.
CREATE TABLE song_lyrics (
    entity_id uuid NOT NULL,
    source text NOT NULL,
    remote_id text DEFAULT ''::text NOT NULL,
    place smallint DEFAULT 0 NOT NULL,
    timing text NOT NULL,
    format text,
    body text,
    etag text,
    matched_title text,
    matched_duration_ms bigint,
    credit_name text,
    credit_url text,
    song_url text,
    asked_for text,
    asked_at timestamptz NOT NULL,
    due_at timestamptz NOT NULL,
    CHECK ((octet_length(asked_for) <= 4096)),
    CHECK ((octet_length(body) <= 1048576)),
    CHECK ((due_at >= asked_at)),
    CHECK (((body IS NULL) = (timing = ANY (ARRAY['instrumental'::text, 'missing'::text])))),
    CHECK (((body IS NULL) = (format IS NULL))),
    CHECK (((timing = 'missing'::text) <= (remote_id = ''::text))),
    CHECK ((octet_length(credit_name) <= 200)),
    CHECK ((octet_length(credit_url) <= 300)),
    CHECK ((octet_length(etag) <= 200)),
    CHECK ((format = ANY (ARRAY['ttml'::text, 'lrc'::text, 'lyricsfile'::text, 'plain'::text]))),
    CHECK ((matched_duration_ms > 0)),
    CHECK ((octet_length(matched_title) <= 1024)),
    CHECK (((place >= 0) AND (place <= 9))),
    CHECK ((octet_length(remote_id) <= 64)),
    CHECK ((octet_length(song_url) <= 300)),
    CHECK ((source = ANY (ARRAY['lrclib'::text, 'unison'::text]))),
    CHECK ((timing = ANY (ARRAY['word'::text, 'line'::text, 'plain'::text, 'instrumental'::text, 'missing'::text])))
);

-- A digest lets different songs reuse translated lines in order.
CREATE TABLE lyrics_translations (
    text_digest bytea NOT NULL,
    language text NOT NULL,
    maker text NOT NULL,
    lines text[] NOT NULL,
    source_language text,
    made_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((language ~ '^[a-z]{2,3}(-[A-Z]{2}|-[A-Z][a-z]{3})?$'::text)),
    CHECK (((cardinality(lines) >= 1) AND (cardinality(lines) <= 4096) AND (array_position(lines, NULL::text) IS NULL))),
    CHECK ((maker = ANY (ARRAY['deepl'::text, 'google'::text]))),
    CHECK ((source_language ~ '^[a-z]{2,3}(-[A-Z]{2}|-[A-Z][a-z]{3})?$'::text)),
    CHECK ((octet_length(text_digest) = 32))
);

-- Analysis can be running or failed before any face appears.
CREATE TABLE on_screen_files (
    file_id uuid NOT NULL,
    stamp text NOT NULL,
    state text NOT NULL,
    at timestamptz DEFAULT now() NOT NULL,
    CHECK ((state = ANY (ARRAY['working'::text, 'ready'::text, 'failed'::text])))
);

-- A cluster can exist before a person is identified.
CREATE TABLE on_screen_groups (
    file_id uuid NOT NULL,
    face_group integer NOT NULL,
    person_id uuid,
    face real[] NOT NULL,
    CHECK ((cardinality(face) = 128))
);

-- Automatic matches and manual rejections follow different retention rules.
CREATE TABLE face_examples (
    example_type text NOT NULL CHECK (example_type IN ('automatic', 'manual')),
    id uuid DEFAULT uuidv7() NOT NULL,
    series_id uuid,
    person_id uuid,
    model text NOT NULL,
    face real[] NOT NULL,
    entity_id uuid,
    named_at timestamptz,
    CHECK (NOT (example_type = 'automatic') OR (series_id IS NOT NULL AND person_id IS NOT NULL)),
    CHECK (NOT (example_type = 'automatic') OR ((cardinality(face) = 128))),
    CHECK (NOT (example_type = 'manual') OR (entity_id IS NOT NULL AND named_at IS NOT NULL)),
    CHECK (NOT (example_type = 'manual') OR ((cardinality(face) = 128)))
);

-- Observations allow corrections while displayed intervals can predate grouping.
CREATE TABLE face_intervals (
    interval_type text NOT NULL CHECK (interval_type IN ('display', 'observation')),
    file_id uuid NOT NULL,
    person_id uuid,
    from_ms integer NOT NULL,
    to_ms integer NOT NULL,
    x smallint NOT NULL,
    face_group integer,
    observed_group integer,
    CHECK (NOT (interval_type = 'display') OR (person_id IS NOT NULL)),
    CHECK (NOT (interval_type = 'display') OR ((to_ms > from_ms))),
    CHECK (NOT (interval_type = 'display') OR ((from_ms >= 0))),
    CHECK (NOT (interval_type = 'display') OR (((x >= 0) AND (x <= 1000)))),
    CHECK (NOT (interval_type = 'observation') OR (observed_group IS NOT NULL)),
    CHECK (NOT (interval_type = 'observation') OR ((to_ms > from_ms))),
    CHECK (NOT (interval_type = 'observation') OR ((from_ms >= 0))),
    CHECK (NOT (interval_type = 'observation') OR (((x >= 0) AND (x <= 1000))))
);

-- STEPS AND MEASUREMENTS

CREATE SEQUENCE work_source_id;

-- Pending jobs need separate generations, deleted targets and live shortlists.
CREATE TABLE work (
    queue text NOT NULL CHECK (queue IN ('barcode', 'collections', 'copies', 'credit_names', 'credits', 'labels', 'names', 'plays', 'previews', 'streams', 'unlisted', 'untitled')),
    ticket bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    queued_at timestamptz NOT NULL DEFAULT now(),
    id bigint DEFAULT nextval('work_source_id'),
    album_id uuid,
    account_id uuid,
    entity_id uuid,
    changed_id uuid,
    artist_id uuid,
    folded text,
    file_id uuid,
    changes integer,
    work boolean,
    mbid uuid,
    CHECK ((queue IN ('barcode','credits','unlisted')) = (entity_id IS NOT NULL)),
    CHECK ((queue IN ('streams','copies')) = (changed_id IS NOT NULL)),
    CHECK ((queue IN ('previews','untitled')) = (file_id IS NOT NULL)),
    CHECK ((queue = 'plays') = (account_id IS NOT NULL)),
    CHECK ((queue IN ('labels','plays')) = (album_id IS NOT NULL)),
    CHECK ((queue = 'collections') = (artist_id IS NOT NULL)),
    CHECK ((queue = 'previews') = (changes IS NOT NULL)),
    CHECK (NOT (queue = 'labels') OR (id IS NOT NULL AND album_id IS NOT NULL)),
    CHECK (NOT (queue = 'plays') OR (id IS NOT NULL AND account_id IS NOT NULL AND album_id IS NOT NULL)),
    CHECK (NOT (queue = 'barcode') OR (entity_id IS NOT NULL)),
    CHECK (NOT (queue = 'copies') OR (changed_id IS NOT NULL)),
    CHECK (NOT (queue = 'collections') OR (id IS NOT NULL AND artist_id IS NOT NULL)),
    CHECK (NOT (queue = 'credits') OR (entity_id IS NOT NULL)),
    CHECK (NOT (queue = 'names') OR (id IS NOT NULL AND folded IS NOT NULL)),
    CHECK (NOT (queue = 'previews') OR (file_id IS NOT NULL AND changes IS NOT NULL)),
    CHECK (NOT (queue = 'streams') OR (id IS NOT NULL AND changed_id IS NOT NULL)),
    CHECK (NOT (queue = 'credit_names') OR (id IS NOT NULL AND work IS NOT NULL)),
    CHECK (NOT (queue = 'unlisted') OR (entity_id IS NOT NULL)),
    CHECK (NOT (queue = 'untitled') OR (file_id IS NOT NULL))
);

-- The music walk checks inputs across all files and needs a narrow row for each result.
CREATE TABLE file_steps (
    file_id uuid NOT NULL,
    step text NOT NULL,
    version text NOT NULL,
    stamp text NOT NULL,
    state text NOT NULL,
    tries integer DEFAULT 0 NOT NULL,
    retry_at timestamptz,
    reason text,
    request_key uuid,
    done_at timestamptz,
    CHECK ((state = ANY (ARRAY['done'::text, 'nothing'::text, 'unfit'::text, 'failed'::text, 'waiting'::text]))),
    CHECK ((step <> ''::text)),
    CHECK ((tries >= 0)),
    CHECK ((version <> ''::text))
);

-- Each result keeps the input, outcome and retry decision for its owner.
CREATE TABLE steps (
    family text NOT NULL CHECK (family IN ('check', 'diagnosis', 'releases', 'sidecar', 'video')),
    step text,
    entity_id uuid,
    input_state text,
    due_at timestamptz,
    waited bigint,
    done_at timestamptz,
    document_key text,
    file_id uuid,
    stamp text,
    outcome text,
    result text,
    parts text[],
    decoded_ms bigint,
    reason text,
    CHECK (num_nonnulls(file_id, entity_id) = 1),
    CHECK ((family IN ('video','diagnosis')) = (file_id IS NOT NULL)),
    CHECK (NOT (family = 'check') OR (step IS NOT NULL AND entity_id IS NOT NULL AND input_state IS NOT NULL AND due_at IS NOT NULL AND waited IS NOT NULL)),
    CHECK (NOT (family = 'sidecar') OR (entity_id IS NOT NULL AND done_at IS NOT NULL)),
    CHECK (NOT (family = 'releases') OR (entity_id IS NOT NULL AND document_key IS NOT NULL)),
    CHECK (NOT (family = 'video') OR (file_id IS NOT NULL AND step IS NOT NULL AND stamp IS NOT NULL AND outcome IS NOT NULL AND done_at IS NOT NULL)),
    CHECK (NOT (family = 'video') OR ((step = ANY (ARRAY['keyframes'::text, 'trickplay'::text])))),
    CHECK (NOT (family = 'video') OR ((outcome = ANY (ARRAY['made'::text, 'failed'::text])))),
    CHECK (NOT (family = 'diagnosis') OR (file_id IS NOT NULL AND stamp IS NOT NULL AND result IS NOT NULL AND parts IS NOT NULL AND decoded_ms IS NOT NULL AND done_at IS NOT NULL)),
    CHECK (NOT (family = 'diagnosis') OR ((decoded_ms >= 0))),
    CHECK (NOT (family = 'diagnosis') OR ((result = ANY (ARRAY['silent'::text, 'short'::text, 'partly'::text, 'unreadable'::text]))))
);

-- Each job and feed has its own restart position.
CREATE TABLE passes (
    pass_type text NOT NULL CHECK (pass_type IN ('feed', 'fill', 'radio', 'round')),
    job text,
    marked_at timestamptz,
    sweep_started_at timestamptz,
    sweep_after uuid,
    changes bigint,
    feed_key text,
    cursor bigint,
    last_sync_at timestamptz,
    stream_key uuid,
    single boolean,
    due_at timestamptz,
    read_at timestamptz,
    "position" integer,
    only_one boolean,
    filled_to uuid,
    done_at timestamptz,
    CHECK (NOT (pass_type = 'round') OR (job IS NOT NULL AND marked_at IS NOT NULL AND sweep_started_at IS NOT NULL AND changes IS NOT NULL)),
    CHECK (NOT (pass_type = 'feed') OR (feed_key IS NOT NULL AND cursor IS NOT NULL)),
    CHECK (NOT (pass_type = 'feed') OR ((cursor >= 0))),
    CHECK (NOT (pass_type = 'feed') OR (((octet_length(feed_key) >= 1) AND (octet_length(feed_key) <= 160)))),
    CHECK (NOT (pass_type = 'radio') OR (single IS NOT NULL AND due_at IS NOT NULL AND "position" IS NOT NULL)),
    CHECK (NOT (pass_type = 'radio') OR (single)),
    CHECK (NOT (pass_type = 'fill') OR (only_one IS NOT NULL AND filled_to IS NOT NULL)),
    CHECK (NOT (pass_type = 'fill') OR (only_one))
);

-- A model can remain active while the next version runs.
CREATE TABLE file_step_versions (
    step text NOT NULL,
    version text NOT NULL,
    since timestamptz DEFAULT now() NOT NULL
);

-- Ranking and playback need the original vectors, waveforms and loudness blocks.
CREATE TABLE sonic_analysis (
    file_id uuid NOT NULL,
    model_version text DEFAULT 'measurements-v1'::text NOT NULL,
    fingerprint bytea,
    tempo_bpm real,
    musical_key text,
    loudness_lufs real,
    waveform_summary real[],
    embedding real[],
    tags text[] DEFAULT '{}'::text[] NOT NULL,
    tag_scores real[] DEFAULT '{}'::real[] NOT NULL,
    styles text[] DEFAULT '{}'::text[] NOT NULL,
    style_scores real[] DEFAULT '{}'::real[] NOT NULL,
    analyzed_at timestamptz DEFAULT now() NOT NULL,
    analyzed_ms bigint,
    active_start_ms bigint,
    active_end_ms bigint,
    mono_lufs real,
    mono_true_peak real DEFAULT 0 NOT NULL,
    true_peak_dbtp real,
    elapsed_ms bigint,
    provider_name text,
    timing_providers text[],
    timing_verified boolean[],
    timing_us bigint[],
    timing_cosine real[],
    timing_errors text[],
    projection_bands integer[],
    clap_embedding real[],
    acoustid_stamp text,
    acoustid_outcome text,
    acoustid_key uuid,
    acoustid_attempts integer DEFAULT 0 NOT NULL,
    acoustid_retry_at timestamptz,
    acoustid_checked_at timestamptz,
    acoustid_error text,
    loudness_blocks integer[],
    clap_version text,
    CHECK ((acoustid_attempts >= 0)),
    CHECK ((acoustid_outcome = ANY (ARRAY['matched'::text, 'review'::text, 'no_match'::text]))),
    CHECK ((active_start_ms >= 0)),
    CHECK ((analyzed_ms >= 0)),
    CHECK (((active_end_ms >= active_start_ms) AND (active_end_ms >= 0))),
    CHECK (((COALESCE(array_ndims(timing_providers), 1) = 1) AND (COALESCE(array_ndims(timing_verified), 1) = 1) AND (COALESCE(array_ndims(timing_us), 1) = 1) AND (COALESCE(array_ndims(timing_cosine), 1) = 1) AND (COALESCE(array_ndims(timing_errors), 1) = 1) AND (NOT (cardinality(timing_providers) IS DISTINCT FROM cardinality(timing_verified))) AND (NOT (cardinality(timing_providers) IS DISTINCT FROM cardinality(timing_us))) AND (NOT (cardinality(timing_providers) IS DISTINCT FROM cardinality(timing_cosine))) AND (NOT (cardinality(timing_providers) IS DISTINCT FROM cardinality(timing_errors))))),
    CHECK (((COALESCE(array_ndims(tags), 1) = 1) AND (COALESCE(array_ndims(tag_scores), 1) = 1) AND (cardinality(tags) = cardinality(tag_scores)))),
    CHECK (((COALESCE(array_ndims(styles), 1) = 1) AND (COALESCE(array_ndims(style_scores), 1) = 1) AND (cardinality(styles) = cardinality(style_scores)))),
    CHECK (((array_ndims(clap_embedding) = 1) AND (cardinality(clap_embedding) = 512))),
    CHECK ((elapsed_ms >= 0)),
    CHECK (((array_ndims(embedding) = 1) AND (cardinality(embedding) = 1280))),
    CHECK ((abs(loudness_lufs) < 'Infinity'::real)),
    CHECK ((model_version <> ''::text)),
    CHECK ((abs(mono_lufs) < 'Infinity'::real)),
    CHECK ((abs(mono_true_peak) < 'Infinity'::real)),
    CHECK (((tempo_bpm > (0)::double precision) AND (tempo_bpm < 'Infinity'::real))),
    CHECK ((abs(true_peak_dbtp) < 'Infinity'::real))
);

-- Transitions use fades and beat measurements from the two ends of a file.
CREATE TABLE file_mix (
    file_id uuid NOT NULL,
    length_ms integer,
    sound_start_ms integer,
    sound_end_ms integer,
    fade_in_end_ms integer,
    fade_out_start_ms integer,
    opening bytea,
    ending bytea,
    ending_start_ms integer,
    -- A completed beat measurement can return no steady beats.
    has_beats boolean NOT NULL,
    tempo_bpm real,
    start_beat_ms double precision,
    start_bar_ms double precision,
    start_from_ms integer,
    start_low bytea,
    start_all bytea,
    end_beat_ms double precision,
    end_bar_ms double precision,
    end_to_ms integer,
    end_low bytea,
    end_all bytea,
    CHECK (length_ms IS NOT NULL OR has_beats),
    CHECK (has_beats OR num_nonnulls(tempo_bpm, start_beat_ms, start_bar_ms, start_from_ms, start_low, start_all, end_beat_ms, end_bar_ms, end_to_ms, end_low, end_all) = 0),
    CHECK (length_ms IS NULL OR (opening IS NOT NULL AND ending IS NOT NULL AND ending_start_ms IS NOT NULL)),
    CHECK (length_ms IS NULL OR ((sound_end_ms <= length_ms))),
    CHECK (length_ms IS NULL OR (((ending_start_ms >= 0) AND (ending_start_ms <= length_ms)))),
    CHECK (length_ms IS NULL OR (((sound_start_ms IS NULL) = (sound_end_ms IS NULL)))),
    CHECK (length_ms IS NULL OR ((sound_start_ms <= sound_end_ms))),
    CHECK (length_ms IS NULL OR (((fade_in_end_ms >= sound_start_ms) AND (fade_in_end_ms <= sound_end_ms)))),
    CHECK (length_ms IS NULL OR (((fade_out_start_ms >= sound_start_ms) AND (fade_out_start_ms <= sound_end_ms)))),
    CHECK (length_ms IS NULL OR ((octet_length(ending) <= 600))),
    CHECK (length_ms IS NULL OR ((length_ms >= 0))),
    CHECK (length_ms IS NULL OR ((octet_length(opening) <= 600))),
    CHECK (length_ms IS NULL OR ((sound_start_ms >= 0))),
    CHECK (NOT has_beats OR ((octet_length(start_all) = octet_length(start_low)))),
    CHECK (NOT has_beats OR ((octet_length(end_all) = octet_length(end_low)))),
    CHECK (NOT has_beats OR ((num_nulls(start_beat_ms, start_bar_ms, start_from_ms, start_low, start_all) = ANY (ARRAY[0, 5])))),
    CHECK (NOT has_beats OR ((num_nulls(end_beat_ms, end_bar_ms, end_to_ms, end_low, end_all) = ANY (ARRAY[0, 5])))),
    CHECK (NOT has_beats OR ((end_beat_ms > (0)::double precision))),
    CHECK (NOT has_beats OR (((octet_length(end_low) >= 1) AND (octet_length(end_low) <= 64)))),
    CHECK (NOT has_beats OR ((start_beat_ms > (0)::double precision))),
    CHECK (NOT has_beats OR (((octet_length(start_low) >= 1) AND (octet_length(start_low) <= 64)))),
    CHECK (NOT has_beats OR ((tempo_bpm > (0)::double precision)))
);

-- Candidates and the receipt outlive the network request.
CREATE TABLE acoustid_answers (
    file_id uuid NOT NULL,
    stamp text NOT NULL,
    receipt uuid NOT NULL,
    candidates jsonb NOT NULL,
    asked_at timestamptz DEFAULT now() NOT NULL
);

-- Approval and sealed access belong to the server.
CREATE TABLE acoustid_connection (
    id boolean DEFAULT true NOT NULL,
    state text NOT NULL,
    sealed_key text,
    link text,
    code text,
    expires_at timestamptz,
    connected_at timestamptz,
    checked_at timestamptz DEFAULT now() NOT NULL,
    CHECK (((state = 'refused'::text) OR (sealed_key IS NOT NULL))),
    CHECK (((state <> 'waiting'::text) OR ((link IS NOT NULL) AND (code IS NOT NULL) AND (expires_at IS NOT NULL)))),
    CHECK (id),
    CHECK ((state = ANY (ARRAY['waiting'::text, 'connected'::text, 'refused'::text])))
);

-- LISTENING AND PLAYBACK

-- Resume, undo and lyric choices must survive gaps in play history.
CREATE TABLE account_items (
    account_id uuid NOT NULL,
    entity_id uuid NOT NULL,
    "position" bigint,
    position_unit text,
    finished boolean,
    play_count integer,
    last_played_at timestamptz,
    preferred_file_id uuid,
    continue_hidden boolean,
    reading_file_id uuid,
    reading_spine_item text,
    reading_page integer,
    reading_progression real,
    audiobook_chapter_id uuid,
    undo_expires_at timestamptz,
    previous_position bigint,
    previous_position_unit text,
    previous_finished boolean,
    previous_play_count integer,
    previous_last_played_at timestamptz,
    previous_preferred_file_id uuid,
    previous_continue_hidden boolean,
    previous_reading_file_id uuid,
    previous_reading_spine_item text,
    previous_reading_page integer,
    previous_reading_progression real,
    previous_audiobook_chapter_id uuid,
    updated_at timestamptz,
    last_observed_at timestamptz,
    shelf_changed_at timestamptz,
    position_unknown boolean,
    previous_position_unknown boolean,
    undo_token uuid,
    undo_root_id uuid,
    undo_total integer,
    of_song boolean,
    season_id uuid,
    chosen text,
    hidden text[],
    shift_ms integer,
    CHECK (num_nonnulls(position_unit, shift_ms) > 0),
    CHECK (NOT (position_unit IS NOT NULL) OR ("position" IS NOT NULL AND position_unit IS NOT NULL AND finished IS NOT NULL AND play_count IS NOT NULL AND continue_hidden IS NOT NULL AND updated_at IS NOT NULL AND shelf_changed_at IS NOT NULL AND position_unknown IS NOT NULL AND of_song IS NOT NULL)),
    CHECK (NOT (position_unit IS NOT NULL) OR (((position_unit <> 'percent'::text) OR ("position" <= 100)))),
    CHECK (NOT (position_unit IS NOT NULL) OR (((previous_position_unit <> 'percent'::text) OR (previous_position <= 100)))),
    CHECK (NOT (position_unit IS NOT NULL) OR (
CASE
    WHEN (previous_position IS NULL) THEN ((previous_position_unit IS NULL) AND (previous_finished IS NULL) AND (previous_play_count IS NULL) AND (previous_last_played_at IS NULL) AND (previous_preferred_file_id IS NULL) AND (previous_continue_hidden IS NULL) AND (previous_reading_file_id IS NULL) AND (previous_reading_spine_item IS NULL) AND (previous_reading_page IS NULL) AND (previous_reading_progression IS NULL) AND (previous_audiobook_chapter_id IS NULL) AND (previous_position_unknown IS NULL))
    ELSE ((undo_expires_at IS NOT NULL) AND (previous_position_unit IS NOT NULL) AND (previous_finished IS NOT NULL) AND (previous_play_count IS NOT NULL) AND (previous_continue_hidden IS NOT NULL))
END)),
    CHECK (NOT (position_unit IS NOT NULL) OR ((play_count >= 0))),
    CHECK (NOT (position_unit IS NOT NULL) OR (("position" >= 0))),
    CHECK (NOT (position_unit IS NOT NULL) OR ((position_unit = ANY (ARRAY['ms'::text, 'page'::text, 'percent'::text])))),
    CHECK (NOT (position_unit IS NOT NULL) OR ((previous_play_count >= 0))),
    CHECK (NOT (position_unit IS NOT NULL) OR ((previous_position >= 0))),
    CHECK (NOT (position_unit IS NOT NULL) OR ((previous_position_unit = ANY (ARRAY['ms'::text, 'page'::text, 'percent'::text])))),
    CHECK (NOT (position_unit IS NOT NULL) OR ((previous_reading_page >= 0))),
    CHECK (NOT (position_unit IS NOT NULL) OR (((previous_reading_progression >= (0)::double precision) AND (previous_reading_progression <= (1)::double precision)))),
    CHECK (NOT (position_unit IS NOT NULL) OR ((reading_page >= 0))),
    CHECK (NOT (position_unit IS NOT NULL) OR (((reading_progression >= (0)::double precision) AND (reading_progression <= (1)::double precision)))),
    CHECK (NOT (position_unit IS NOT NULL) OR ((undo_total > 0))),
    CHECK (NOT (shift_ms IS NOT NULL) OR (hidden IS NOT NULL AND shift_ms IS NOT NULL)),
    CHECK (NOT (shift_ms IS NOT NULL) OR ((octet_length(chosen) <= 80))),
    CHECK (NOT (shift_ms IS NOT NULL) OR ((cardinality(hidden) <= 50))),
    CHECK (NOT (shift_ms IS NOT NULL) OR ((abs(shift_ms) <= 10000)))
);

-- Artist pages rank albums by accumulated plays and taste.
CREATE TABLE account_album_plays (
    account_id uuid NOT NULL,
    album_id uuid NOT NULL,
    plays bigint NOT NULL,
    taste double precision NOT NULL,
    last_played_at timestamptz
);

-- Dated listening history cannot be reconstructed from a resume position.
CREATE TABLE play_events (
    id uuid DEFAULT uuidv7() NOT NULL,
    account_id uuid NOT NULL,
    entity_id uuid NOT NULL,
    playback_id uuid,
    started_at timestamptz DEFAULT clock_timestamp() NOT NULL,
    last_at timestamptz DEFAULT clock_timestamp() NOT NULL,
    last_position_ms bigint DEFAULT 0 NOT NULL,
    played_ms bigint DEFAULT 0 NOT NULL,
    completed boolean DEFAULT false NOT NULL,
    device_name text,
    scrobbled_at timestamptz,
    lastfm_sent_at timestamptz,
    source text DEFAULT 'heya'::text NOT NULL,
    kind text NOT NULL,
    CHECK ((last_at >= started_at)),
    CHECK ((last_position_ms >= 0)),
    CHECK ((played_ms >= 0)),
    CHECK ((source = ANY (ARRAY['heya'::text, 'listenbrainz'::text, 'lastfm'::text, 'plex'::text])))
);

-- An imported listen can arrive before the song.
CREATE TABLE outside_listens (
    id uuid DEFAULT uuidv7() NOT NULL,
    account_id uuid NOT NULL,
    source text NOT NULL,
    artist text NOT NULL,
    album text,
    title text NOT NULL,
    artist_key text NOT NULL,
    title_key text NOT NULL,
    started_at timestamptz NOT NULL,
    played_ms bigint NOT NULL,
    recording uuid,
    CHECK (((octet_length(album) >= 1) AND (octet_length(album) <= 2000))),
    CHECK (((octet_length(artist) >= 1) AND (octet_length(artist) <= 2000))),
    CHECK ((length(artist_key) <= 200)),
    CHECK ((played_ms >= 0)),
    CHECK ((source = ANY (ARRAY['listenbrainz'::text, 'lastfm'::text, 'plex'::text]))),
    CHECK (((octet_length(title) >= 1) AND (octet_length(title) <= 2000))),
    CHECK ((length(title_key) <= 200))
);

-- The next matching pass needs both its cursor and its access limits.
CREATE TABLE outside_seen (
    account_id uuid NOT NULL,
    song uuid NOT NULL,
    open text NOT NULL
);

-- A stopped import needs progress and its source options.
CREATE TABLE account_imports (
    account_id uuid NOT NULL,
    source text NOT NULL,
    id uuid NOT NULL,
    state text DEFAULT 'running'::text NOT NULL,
    error text,
    wanted jsonb DEFAULT '{}'::jsonb NOT NULL,
    place json,
    counts jsonb DEFAULT '{}'::jsonb NOT NULL,
    starts integer DEFAULT 0 NOT NULL,
    started_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((source = ANY (ARRAY['listenbrainz'::text, 'lastfm'::text, 'plex_lists'::text, 'plex_plays'::text]))),
    CHECK ((state = ANY (ARRAY['running'::text, 'done'::text, 'stopped'::text, 'failed'::text])))
);

-- An import can finish with no matched items.
CREATE TABLE play_imports (
    account_id uuid NOT NULL,
    at timestamptz NOT NULL,
    undone_at timestamptz
);

-- Undo compares the original and imported values before replacing later edits.
CREATE TABLE play_import_items (
    account_id uuid NOT NULL,
    entity_id uuid NOT NULL,
    had_row boolean NOT NULL,
    before_position bigint,
    before_unit text,
    before_finished boolean,
    before_count integer,
    before_last timestamptz,
    before_updated timestamptz,
    after_position bigint NOT NULL,
    after_unit text NOT NULL,
    after_finished boolean NOT NULL,
    after_count integer NOT NULL,
    after_last timestamptz
);

-- Original totals include entries that never matched.
CREATE TABLE play_import_kinds (
    account_id uuid NOT NULL,
    kind text NOT NULL,
    found integer NOT NULL,
    unsure integer NOT NULL,
    missing integer NOT NULL,
    left_out integer NOT NULL,
    watched integer NOT NULL,
    resume integer NOT NULL,
    plays_dated integer NOT NULL,
    plays_only_counted integer NOT NULL,
    already_here integer NOT NULL,
    newer_here integer NOT NULL,
    CHECK ((kind = ANY (ARRAY['movie'::text, 'episode'::text, 'track'::text])))
);

-- A ticket and its optional recovery plan share expiry and access checks.
CREATE TABLE playbacks (
    id uuid DEFAULT uuidv7() NOT NULL,
    account_id uuid NOT NULL,
    account_session_id uuid NOT NULL,
    file_id uuid NOT NULL,
    ticket_hash bytea NOT NULL,
    file_stamp text NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    expires_at timestamptz DEFAULT (now() + '04:00:00'::interval) NOT NULL,
    last_read_at timestamptz,
    mode text NOT NULL,
    container text,
    video_codec text,
    audio_codec text,
    subtitle_codec text,
    quality text,
    video_stream_id uuid,
    audio_stream_id uuid,
    subtitle_stream_id uuid,
    next_entity_id uuid,
    entity_id uuid,
    counted_at timestamptz,
    last_observed_at timestamptz,
    listened_ms bigint DEFAULT 0 NOT NULL,
    part_start_ms bigint,
    part_duration_ms bigint,
    video_stream_kind text GENERATED ALWAYS AS ('video'::text) STORED,
    audio_stream_kind text GENERATED ALWAYS AS ('audio'::text) STORED,
    subtitle_stream_kind text GENERATED ALWAYS AS ('subtitle'::text) STORED,
    heard_at timestamptz,
    paused boolean DEFAULT false NOT NULL,
    outside boolean DEFAULT false NOT NULL,
    paused_at timestamptz,
    state jsonb,
    boundaries bigint[],
    song_copy text,
    CHECK (((expires_at > created_at) AND (last_read_at >= created_at))),
    CHECK ((file_stamp <> ''::text)),
    CHECK ((listened_ms >= 0)),
    CHECK ((mode = ANY (ARRAY['direct'::text, 'transcode'::text]))),
    CHECK ((part_duration_ms >= 0)),
    CHECK ((part_start_ms >= 0)),
    CHECK ((octet_length(ticket_hash) = 32)),
    CHECK (NOT (state IS NOT NULL) OR (state IS NOT NULL AND boundaries IS NOT NULL))
);

-- Discovery and sharing rules exist before an account sees the device.
CREATE TABLE cast_devices (
    id uuid DEFAULT uuidv7() NOT NULL,
    device_key text NOT NULL,
    name text NOT NULL,
    model text NOT NULL,
    address inet NOT NULL,
    port integer NOT NULL,
    shows_video boolean NOT NULL,
    by_hand boolean DEFAULT false NOT NULL,
    everyone boolean DEFAULT true NOT NULL,
    seen_at timestamptz DEFAULT now() NOT NULL,
    CHECK (((port >= 1) AND (port <= 65535)))
);

-- An observation has a time and grants no access.
CREATE TABLE cast_device_seen (
    account_id uuid NOT NULL,
    device_id uuid NOT NULL,
    seen_at timestamptz DEFAULT now() NOT NULL
);

-- An explicit device grant can exist without a recent sighting.
CREATE TABLE cast_device_accounts (
    device_id uuid NOT NULL,
    account_id uuid NOT NULL
);

-- Resuming remote control needs the device and the current stream position.
CREATE TABLE cast_playbacks (
    session_id uuid NOT NULL,
    device_key text NOT NULL,
    model text NOT NULL,
    address inet NOT NULL,
    port integer NOT NULL,
    shows_video boolean NOT NULL,
    server_url text NOT NULL,
    app_session text NOT NULL,
    entity_id uuid NOT NULL,
    file_id uuid NOT NULL,
    playback_id uuid NOT NULL,
    is_video boolean NOT NULL,
    start_ms bigint DEFAULT 0 NOT NULL,
    duration_ms bigint,
    play_id uuid NOT NULL,
    started_at timestamptz NOT NULL,
    repeats text DEFAULT 'off'::text NOT NULL,
    audio_track integer,
    subtitle_track integer,
    stream_ms bigint,
    dj_mixing boolean DEFAULT false NOT NULL,
    CHECK (((length(device_key) >= 1) AND (length(device_key) <= 200))),
    CHECK ((duration_ms >= 0)),
    CHECK (((port >= 1) AND (port <= 65535))),
    CHECK ((repeats = ANY (ARRAY['off'::text, 'one'::text, 'all'::text]))),
    CHECK ((start_ms >= 0))
);

-- A party has a host, invitation and shared playback clock.
CREATE TABLE rooms (
    id uuid DEFAULT uuidv7() NOT NULL,
    host_id uuid,
    name text NOT NULL,
    link_hash bytea,
    entry_id uuid,
    entry_position integer DEFAULT 0 NOT NULL,
    playing boolean DEFAULT false NOT NULL,
    place_ms bigint DEFAULT 0 NOT NULL,
    place_at timestamptz DEFAULT now() NOT NULL,
    waits_until timestamptz,
    revision bigint DEFAULT 1 NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    empty_since timestamptz,
    CHECK ((octet_length(link_hash) = 32)),
    CHECK (((btrim(name) <> ''::text) AND (octet_length(name) <= 400))),
    CHECK ((place_ms >= 0)),
    CHECK ((revision > 0))
);

-- A party queues editions in an order independent of personal lists.
CREATE TABLE room_items (
    id uuid DEFAULT uuidv7() NOT NULL,
    room_id uuid NOT NULL,
    "position" integer NOT NULL,
    entity_id uuid NOT NULL,
    edition_label text,
    duration_ms bigint NOT NULL,
    added_by uuid,
    added_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((duration_ms > 0)),
    CHECK (("position" >= 0))
);

-- Invitations and membership determine who can enter a party.
CREATE TABLE room_members (
    room_id uuid NOT NULL,
    account_id uuid NOT NULL,
    state text NOT NULL,
    invited_by uuid,
    joined_at timestamptz,
    last_seen_at timestamptz,
    CHECK ((state = ANY (ARRAY['invited'::text, 'here'::text, 'away'::text, 'apart'::text, 'left'::text, 'removed'::text])))
);

-- Reactions belong to the party and the entry playing at that time.
CREATE TABLE room_messages (
    id bigint GENERATED ALWAYS AS IDENTITY NOT NULL,
    room_id uuid NOT NULL,
    account_id uuid NOT NULL,
    kind text NOT NULL,
    text text NOT NULL,
    entry_id uuid,
    place_ms bigint,
    sent_at timestamptz DEFAULT clock_timestamp() NOT NULL,
    CHECK ((kind = ANY (ARRAY['text'::text, 'reaction'::text, 'action'::text]))),
    CHECK ((place_ms >= 0)),
    CHECK (((char_length(text) >= 1) AND (char_length(text) <= 500)))
);

-- Each member can set a different delay per device.
CREATE TABLE room_outputs (
    room_id uuid NOT NULL,
    account_id uuid NOT NULL,
    device_id text NOT NULL,
    kind text DEFAULT 'app'::text NOT NULL,
    delay_ms integer DEFAULT 0 NOT NULL,
    CHECK (((delay_ms >= 0) AND (delay_ms <= 5000))),
    CHECK (((octet_length(device_id) >= 1) AND (octet_length(device_id) <= 200))),
    CHECK ((kind = ANY (ARRAY['app'::text, 'cast'::text, 'airplay'::text])))
);

-- LISTS AND EXTERNAL SERVICES

-- Ownership, rules, generated mixes and the active round outlive individual entries.
CREATE TABLE lists (
    origin text NOT NULL CHECK (origin IN ('mix', 'saved')),
    id uuid,
    account_id uuid,
    type text,
    name text,
    current_item_id uuid,
    shuffle boolean,
    repeat_mode text,
    collection_key text,
    seed_key text,
    queue_purpose text,
    queue_shuffle_seed bigint,
    queue_music_seed_id uuid,
    queue_music_remaining integer,
    queue_music_approximate boolean,
    queue_page_view text,
    queue_page_library_id uuid,
    queue_page_entity_id uuid,
    queue_page_list_id uuid,
    queue_page_sort text,
    queue_page_order text,
    queue_page_limit integer,
    queue_page_offset integer,
    updated_at timestamptz,
    queue_dj text,
    rules jsonb,
    pin_position integer,
    cover text,
    description text,
    tags text[],
    unlearned boolean,
    mix jsonb,
    round integer,
    round_rules text,
    until timestamptz,
    mix_key text,
    kind text,
    title text,
    mix_description text,
    made_at timestamptz,
    expires_at timestamptz,
    renew_at timestamptz,
    revision integer,
    turn integer,
    libraries uuid[],
    place integer,
    about text[],
    personal boolean,
    round_ref uuid GENERATED ALWAYS AS (CASE WHEN round IS NOT NULL THEN id END) STORED UNIQUE,
    CHECK ((origin = 'mix') = (mix_key IS NOT NULL)),
    CHECK ((origin = 'saved') = (id IS NOT NULL)),
    CHECK (round IS NULL OR origin = 'saved'),
    CHECK (NOT (origin = 'saved') OR (id IS NOT NULL AND type IS NOT NULL AND shuffle IS NOT NULL AND repeat_mode IS NOT NULL AND queue_music_approximate IS NOT NULL AND updated_at IS NOT NULL AND tags IS NOT NULL AND unlearned IS NOT NULL)),
    CHECK (NOT (origin = 'saved') OR ((queue_page_list_id <> id))),
    CHECK (NOT (origin = 'saved') OR ((((queue_page_view IS NULL) = (queue_page_limit IS NULL)) AND ((queue_page_view IS NULL) = (queue_page_offset IS NULL))))),
    CHECK (NOT (origin = 'saved') OR (((queue_page_view IS NOT NULL) OR ((queue_page_library_id IS NULL) AND (queue_page_entity_id IS NULL) AND (queue_page_list_id IS NULL) AND (queue_page_sort IS NULL) AND (queue_page_order IS NULL))))),
    CHECK (NOT (origin = 'saved') OR (((type = 'collection'::text) = (account_id IS NULL)))),
    CHECK (NOT (origin = 'saved') OR (((type = 'collection'::text) OR (collection_key IS NULL)))),
    CHECK (NOT (origin = 'saved') OR (((type = 'queue'::text) OR ((current_item_id IS NULL) AND (NOT shuffle) AND (repeat_mode = 'off'::text) AND (seed_key IS NULL) AND (queue_purpose IS NULL) AND (queue_shuffle_seed IS NULL) AND (queue_music_seed_id IS NULL) AND (queue_music_remaining IS NULL) AND (NOT queue_music_approximate) AND (queue_page_view IS NULL))))),
    CHECK (NOT (origin = 'saved') OR (((type = 'queue'::text) OR (queue_dj IS NULL)))),
    CHECK (NOT (origin = 'saved') OR (((type = 'playlist'::text) OR ((description IS NULL) AND (tags = '{}'::text[]))))),
    CHECK (NOT (origin = 'saved') OR (((octet_length(collection_key) >= 1) AND (octet_length(collection_key) <= 2500)))),
    CHECK (NOT (origin = 'saved') OR ((cover ~~ 'upload:%'::text))),
    CHECK (NOT (origin = 'saved') OR (((type = 'playlist'::text) OR (cover IS NULL)))),
    CHECK (NOT (origin = 'saved') OR (((octet_length(description) >= 1) AND (octet_length(description) <= 8000)))),
    CHECK (NOT (origin = 'saved') OR ((pin_position >= 0))),
    CHECK (NOT (origin = 'saved') OR (((type = ANY (ARRAY['playlist'::text, 'list'::text])) OR (pin_position IS NULL)))),
    CHECK (NOT (origin = 'saved') OR ((queue_dj = ANY (ARRAY['echo'::text, 'flow'::text, 'voyage'::text, 'encore'::text, 'spotlight'::text, 'timewarp'::text])))),
    CHECK (NOT (origin = 'saved') OR (((queue_music_remaining >= 0) AND (queue_music_remaining <= 100)))),
    CHECK (NOT (origin = 'saved') OR (((queue_page_limit >= 1) AND (queue_page_limit <= 100)))),
    CHECK (NOT (origin = 'saved') OR (((queue_page_offset >= 1) AND (queue_page_offset <= 10000000)))),
    CHECK (NOT (origin = 'saved') OR ((queue_page_order = ANY (ARRAY['asc'::text, 'desc'::text])))),
    CHECK (NOT (origin = 'saved') OR ((queue_page_view = ANY (ARRAY['library'::text, 'playlist'::text])))),
    CHECK (NOT (origin = 'saved') OR ((queue_purpose = 'album_playback'::text))),
    CHECK (NOT (origin = 'saved') OR (((queue_shuffle_seed >= 0) AND (queue_shuffle_seed <= '4294967295'::bigint)))),
    CHECK (NOT (origin = 'saved') OR ((repeat_mode = ANY (ARRAY['off'::text, 'one'::text, 'all'::text])))),
    CHECK (NOT (origin = 'saved') OR ((jsonb_typeof(rules) = 'object'::text))),
    CHECK (NOT (origin = 'saved') OR (((type = ANY (ARRAY['playlist'::text, 'list'::text])) OR (rules IS NULL)))),
    CHECK (NOT (origin = 'saved') OR ((cardinality(tags) <= 20))),
    CHECK (NOT (origin = 'saved') OR ((type = ANY (ARRAY['collection'::text, 'list'::text, 'playlist'::text, 'queue'::text, 'saved'::text, 'loved'::text, 'liked'::text, 'disliked'::text, 'bookmarks'::text, 'unlearned'::text])))),
    CHECK (NOT (round IS NOT NULL) OR (id IS NOT NULL AND round IS NOT NULL AND round_rules IS NOT NULL AND until IS NOT NULL)),
    CHECK (NOT (origin = 'mix') OR (account_id IS NOT NULL AND mix_key IS NOT NULL AND kind IS NOT NULL AND title IS NOT NULL AND mix_description IS NOT NULL AND made_at IS NOT NULL AND expires_at IS NOT NULL AND renew_at IS NOT NULL AND revision IS NOT NULL AND turn IS NOT NULL AND libraries IS NOT NULL AND place IS NOT NULL))
);

-- A saved order differs from queue order and the previous round.
CREATE TABLE list_items (
    origin text NOT NULL CHECK (origin IN ('mix', 'round', 'saved')),
    id uuid,
    list_id uuid,
    entity_id uuid NOT NULL,
    "position" integer,
    original_position integer,
    offset_ms bigint,
    note text,
    queue_removed boolean,
    queue_shuffle_added boolean,
    bookmark_chapter_id uuid,
    bookmark_page double precision,
    queue_dj_added boolean,
    bookmark_file_id uuid,
    round_list_id uuid,
    round integer,
    round_position integer,
    account_id uuid,
    mix_key text,
    mix_position integer,
    reason text,
    reason_values text[],
    CHECK ((origin = 'saved') = (list_id IS NOT NULL)),
    CHECK ((origin = 'round') = (round_list_id IS NOT NULL)),
    CHECK ((origin = 'mix') = (mix_key IS NOT NULL)),
    CHECK (NOT (origin = 'saved') OR (id IS NOT NULL AND list_id IS NOT NULL AND "position" IS NOT NULL AND queue_removed IS NOT NULL AND queue_shuffle_added IS NOT NULL AND queue_dj_added IS NOT NULL)),
    CHECK (NOT (origin = 'saved') OR (((bookmark_page >= (0)::double precision) AND (bookmark_page <= ('1000000000000'::numeric)::double precision)))),
    CHECK (NOT (origin = 'saved') OR (((bookmark_chapter_id IS NULL) OR (bookmark_file_id IS NULL)))),
    CHECK (NOT (origin = 'saved') OR ((offset_ms >= 0))),
    CHECK (NOT (origin = 'saved') OR ((original_position >= 0))),
    CHECK (NOT (origin = 'saved') OR (("position" >= 0))),
    CHECK (NOT (origin = 'round') OR (round_list_id IS NOT NULL AND round IS NOT NULL AND round_position IS NOT NULL)),
    CHECK (NOT (origin = 'mix') OR (account_id IS NOT NULL AND mix_key IS NOT NULL AND mix_position IS NOT NULL))
);

-- Shared permissions and pin positions belong to individual members.
CREATE TABLE list_members (
    list_id uuid NOT NULL,
    account_id uuid NOT NULL,
    may_change boolean DEFAULT false NOT NULL,
    pin_position integer,
    added_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((pin_position >= 0))
);

-- Attribution survives rewriting the playlist.
CREATE TABLE list_additions (
    list_id uuid NOT NULL,
    entity_id uuid NOT NULL,
    account_id uuid NOT NULL
);

-- The agreed remote state and pending write allow a sync to resume.
CREATE TABLE list_links (
    id uuid DEFAULT uuidv7() NOT NULL,
    list_id uuid NOT NULL,
    connection_id uuid NOT NULL,
    remote_id text NOT NULL,
    direction text NOT NULL,
    generated boolean DEFAULT false NOT NULL,
    series text,
    remote_name text DEFAULT ''::text NOT NULL,
    agreed_name text DEFAULT ''::text NOT NULL,
    agreed_description text DEFAULT ''::text NOT NULL,
    remote_changed_at timestamptz,
    synced_at timestamptz,
    attempted_at timestamptz,
    error text,
    waiting text,
    waiting_token uuid,
    waiting_added integer,
    waiting_removed integer,
    plan jsonb,
    started_at timestamptz,
    CHECK (((waiting IS NULL) = (waiting_token IS NULL))),
    CHECK (((NOT generated) OR (direction = 'in'::text))),
    CHECK ((direction = ANY (ARRAY['in'::text, 'out'::text, 'both'::text]))),
    CHECK (((octet_length(remote_id) >= 1) AND (octet_length(remote_id) <= 160))),
    CHECK ((waiting = ANY (ARRAY['large_removal'::text, 'empty_answer'::text, 'remote_changed'::text]))),
    CHECK (NOT (plan IS NOT NULL) OR (plan IS NOT NULL AND started_at IS NOT NULL))
);

-- Missing remote entries must retain their positions.
CREATE TABLE list_link_items (
    link_id uuid NOT NULL,
    "position" integer NOT NULL,
    remote_item text,
    remote_entry text,
    entity_id uuid,
    kind text,
    title text DEFAULT ''::text NOT NULL,
    artist text DEFAULT ''::text NOT NULL,
    album text DEFAULT ''::text NOT NULL,
    season_number integer,
    episode_number integer,
    duration_ms bigint,
    path text,
    size_bytes bigint,
    mbid uuid,
    imdb text,
    tmdb text,
    tvdb text,
    state text NOT NULL,
    proof text,
    CHECK ((duration_ms >= 0)),
    CHECK ((kind = ANY (ARRAY['track'::text, 'movie'::text, 'episode'::text]))),
    CHECK (("position" >= 0)),
    CHECK ((proof = ANY (ARRAY['path'::text, 'id'::text, 'text'::text, 'hand'::text]))),
    CHECK ((size_bytes >= 0)),
    CHECK ((state = ANY (ARRAY['found'::text, 'unsure'::text, 'missing'::text, 'removed_here'::text, 'left_out'::text, 'added_here'::text])))
);

-- Viewing orders and album series can exist with no local titles.
CREATE TABLE collection_orders (
    category text NOT NULL CHECK (category IN ('series', 'viewing')),
    id uuid DEFAULT uuidv7() NOT NULL,
    list_id uuid,
    "position" integer,
    name text,
    description text,
    title text,
    artist text,
    artist_key text,
    title_key text,
    musicbrainz_id uuid,
    viewing_ref uuid GENERATED ALWAYS AS (CASE WHEN category = 'viewing' THEN id END) STORED UNIQUE,
    series_ref uuid GENERATED ALWAYS AS (CASE WHEN category = 'series' THEN id END) STORED UNIQUE,
    CHECK ((category = 'viewing') = (list_id IS NOT NULL)),
    CHECK (category = 'series' OR (artist_key IS NULL AND title_key IS NULL AND musicbrainz_id IS NULL)),
    CHECK (NOT (category = 'viewing') OR ("position" IS NOT NULL AND name IS NOT NULL)),
    CHECK (NOT (category = 'viewing') OR (("position" >= 0))),
    CHECK (NOT (category = 'series') OR (title IS NOT NULL)),
    CHECK (NOT (category = 'series') OR (((artist_key IS NULL) = (title_key IS NULL))))
);

-- A missing volume or episode range keeps its place.
CREATE TABLE collection_slots (
    category text NOT NULL CHECK (category IN ('series', 'viewing')),
    view_order_id uuid,
    "position" integer,
    record uuid,
    kind text,
    title text,
    year integer,
    first_episode integer,
    last_episode integer,
    collection_id uuid,
    place integer,
    special boolean,
    volume_number integer,
    label text,
    musicbrainz_id uuid,
    CHECK (num_nonnulls(view_order_id, collection_id) = 1),
    CHECK (NOT (category = 'viewing') OR (view_order_id IS NOT NULL AND "position" IS NOT NULL AND record IS NOT NULL AND kind IS NOT NULL AND title IS NOT NULL)),
    CHECK (NOT (category = 'viewing') OR ((last_episode >= first_episode))),
    CHECK (NOT (category = 'viewing') OR ((first_episode > 0))),
    CHECK (NOT (category = 'viewing') OR ((kind = ANY (ARRAY['movie'::text, 'show'::text, 'season'::text])))),
    CHECK (NOT (category = 'viewing') OR (("position" >= 0))),
    CHECK (NOT (category = 'series') OR (collection_id IS NOT NULL AND place IS NOT NULL AND special IS NOT NULL))
);

-- Several editions can occupy one slot.
CREATE TABLE music_collection_albums (
    collection_id uuid NOT NULL,
    place integer NOT NULL,
    album_id uuid NOT NULL
);

-- Shared mixes require consent from both accounts.
CREATE TABLE music_blends (
    id uuid DEFAULT uuidv7() NOT NULL,
    asked_by uuid NOT NULL,
    asked uuid NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    agreed_at timestamptz,
    CHECK ((asked_by <> asked))
);

-- A remote server has an identity independent of its users.
CREATE TABLE service_servers (
    id uuid DEFAULT uuidv7() NOT NULL,
    service text NOT NULL,
    url text NOT NULL,
    machine_id text NOT NULL,
    name text NOT NULL,
    CHECK (((octet_length(machine_id) >= 1) AND (octet_length(machine_id) <= 160))),
    CHECK (((length(btrim(name)) >= 1) AND (length(btrim(name)) <= 160))),
    CHECK ((service = 'plex'::text)),
    CHECK (((octet_length(url) >= 1) AND (octet_length(url) <= 2048)))
);

-- Remote paths need an explicit mapping to local storage.
CREATE TABLE service_roots (
    server_id uuid NOT NULL,
    remote_root text NOT NULL,
    library_path_id uuid NOT NULL,
    agreed integer DEFAULT 0 NOT NULL,
    by_hand boolean DEFAULT false NOT NULL,
    example_remote text,
    example_local text,
    CHECK ((agreed >= 0)),
    CHECK (((octet_length(remote_root) >= 1) AND (octet_length(remote_root) <= 2500)))
);

-- Each account controls its own credentials and permissions.
CREATE TABLE service_connections (
    id uuid DEFAULT uuidv7() NOT NULL,
    account_id uuid NOT NULL,
    service text NOT NULL,
    server_id uuid,
    remote_user text,
    remote_name text,
    secret text,
    secret_scheme text,
    connected_at timestamptz DEFAULT now() NOT NULL,
    checked_at timestamptz,
    error text,
    CHECK (((secret IS NULL) = (secret_scheme IS NULL))),
    CHECK (((server_id IS NOT NULL) = (service = 'plex'::text))),
    CHECK ((service = ANY (ARRAY['plex'::text, 'listenbrainz'::text, 'file'::text])))
);

-- Recovery must still work after unlinking.
CREATE TABLE service_originals (
    account_id uuid NOT NULL,
    server_id uuid NOT NULL,
    remote_id text NOT NULL,
    name text NOT NULL,
    items text[] NOT NULL,
    titles text[] NOT NULL,
    artists text[] NOT NULL,
    albums text[] NOT NULL,
    taken_at timestamptz DEFAULT now() NOT NULL,
    CHECK (((octet_length(remote_id) >= 1) AND (octet_length(remote_id) <= 160)))
);

-- RADIO AND PODCASTS

-- Search and filters need directory fields for stations nobody has saved.
CREATE TABLE radio_catalog (
    id uuid NOT NULL,
    name text NOT NULL,
    search text NOT NULL,
    listed_url text NOT NULL,
    stream_url text NOT NULL,
    homepage text,
    image_url text,
    country text,
    country_name text,
    place text,
    languages text[] DEFAULT '{}'::text[] NOT NULL,
    genres text[] DEFAULT '{}'::text[] NOT NULL,
    codec text,
    bitrate_kbps integer,
    votes integer DEFAULT 0 NOT NULL,
    clicks integer DEFAULT 0 NOT NULL,
    working boolean NOT NULL,
    same_as uuid,
    missed smallint DEFAULT 0 NOT NULL,
    https_wanted boolean DEFAULT false NOT NULL,
    https_asked_at timestamptz,
    CHECK ((country ~ '^[A-Z]{2}$'::text))
);

-- Several stations share one icon lookup and retry date.
CREATE TABLE radio_icons (
    homepage text NOT NULL,
    image_url text,
    due_at timestamptz NOT NULL
);

-- Local search terms survive replacement of directory entries.
CREATE TABLE radio_names (
    station_id uuid NOT NULL,
    name text NOT NULL
);

-- Recent plays can outlive a saved station.
CREATE TABLE radio_plays (
    account_id uuid NOT NULL,
    station_id uuid,
    station_uuid uuid,
    name text NOT NULL,
    stream_url text NOT NULL,
    image_url text,
    played_at timestamptz DEFAULT now() NOT NULL,
    CHECK (((octet_length(image_url) >= 1) AND (octet_length(image_url) <= 2048))),
    CHECK (((length(btrim(name)) >= 1) AND (length(btrim(name)) <= 240))),
    CHECK (((octet_length(stream_url) >= 1) AND (octet_length(stream_url) <= 2048)))
);

-- Accounts can save custom stations outside the directory.
CREATE TABLE radio_stations (
    id uuid DEFAULT uuidv7() NOT NULL,
    account_id uuid NOT NULL,
    station_key text,
    name text,
    stream_url text,
    favorite boolean DEFAULT false NOT NULL,
    genre text,
    description text,
    image_url text,
    country text,
    CHECK (
CASE
    WHEN (station_key IS NULL) THEN ((name IS NOT NULL) AND (stream_url IS NOT NULL))
    ELSE ((name IS NULL) AND (stream_url IS NULL))
END),
    CHECK (((octet_length(country) >= 1) AND (octet_length(country) <= 120))),
    CHECK (((octet_length(description) >= 1) AND (octet_length(description) <= 4000))),
    CHECK (((octet_length(genre) >= 1) AND (octet_length(genre) <= 120))),
    CHECK (((octet_length(image_url) >= 1) AND (octet_length(image_url) <= 2048))),
    CHECK (((length(btrim(name)) >= 1) AND (length(btrim(name)) <= 240))),
    CHECK (((octet_length(station_key) >= 1) AND (octet_length(station_key) <= 512))),
    CHECK (((octet_length(stream_url) >= 1) AND (octet_length(stream_url) <= 2048)))
);

-- Refresh timing belongs to the feed shared across accounts.
CREATE TABLE podcast_feeds (
    feed_key text NOT NULL,
    feed_url text NOT NULL,
    title text NOT NULL,
    publisher text DEFAULT ''::text NOT NULL,
    summary text DEFAULT ''::text NOT NULL,
    website text,
    image_url text,
    language text,
    categories text[] DEFAULT '{}'::text[] NOT NULL,
    explicit boolean,
    checked_at timestamptz,
    whole_at timestamptz,
    due_at timestamptz DEFAULT now() NOT NULL,
    failures smallint DEFAULT 0 NOT NULL
);

-- Episode dates and chapters change independently of the feed.
CREATE TABLE podcast_episodes (
    id uuid NOT NULL,
    feed_key text NOT NULL,
    episode_key text NOT NULL,
    title text NOT NULL,
    summary text DEFAULT ''::text NOT NULL,
    published_at timestamptz,
    duration_seconds integer,
    audio_url text NOT NULL,
    explicit boolean,
    found_at timestamptz,
    chapters_url text,
    chapters_at timestamptz
);

-- Subscription and resume state must outlive cached feeds.
CREATE TABLE podcast_state (
    account_id uuid NOT NULL,
    feed_key text NOT NULL,
    feed_url text NOT NULL,
    episode_key text,
    subscribed boolean DEFAULT false NOT NULL,
    position_ms bigint DEFAULT 0 NOT NULL,
    played boolean DEFAULT false NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    last_played_at timestamptz,
    undo_token uuid,
    undo_expires_at timestamptz,
    undo_total integer,
    previous_position_ms bigint,
    previous_played boolean,
    previous_updated_at timestamptz,
    previous_last_played_at timestamptz,
    bookmark_offsets_ms bigint[],
    bookmark_notes text[],
    followed_at timestamptz,
    CHECK (
CASE
    WHEN (episode_key IS NULL) THEN ((position_ms = 0) AND (NOT played))
    ELSE (NOT subscribed)
END),
    CHECK ((((bookmark_offsets_ms IS NULL) AND (bookmark_notes IS NULL)) OR ((episode_key IS NOT NULL) AND (bookmark_offsets_ms IS NOT NULL) AND (bookmark_notes IS NOT NULL) AND (COALESCE(array_ndims(bookmark_offsets_ms), 1) = 1) AND (COALESCE(array_ndims(bookmark_notes), 1) = 1) AND (cardinality(bookmark_offsets_ms) = cardinality(bookmark_notes)) AND (array_position(bookmark_offsets_ms, NULL::bigint) IS NULL) AND (0 <= ALL (bookmark_offsets_ms))))),
    CHECK (((octet_length(episode_key) >= 1) AND (octet_length(episode_key) <= 384))),
    CHECK (((octet_length(feed_key) >= 1) AND (octet_length(feed_key) <= 192))),
    CHECK (((octet_length(feed_url) >= 1) AND (octet_length(feed_url) <= 2048))),
    CHECK ((position_ms >= 0)),
    CHECK ((previous_position_ms >= 0)),
    CHECK ((undo_total > 0))
);

-- SERVER

-- Results and backup receipts survive queue pruning.
CREATE TABLE task_runs (
    record_type text NOT NULL CHECK (record_type IN ('backup', 'task')),
    id uuid,
    task text,
    library_id uuid,
    started_at timestamptz,
    finished_at timestamptz,
    outcome text,
    added_count bigint,
    changed_count bigint,
    missing_count bigint,
    failed_count bigint,
    summary text,
    job_key bigint,
    queued_at timestamptz,
    manual boolean,
    processed_count bigint,
    reused_count bigint,
    detected_count bigint,
    online_count bigint,
    titles bigint,
    files bigint,
    bytes_freed bigint,
    size_before bigint,
    size_after bigint,
    CHECK (NOT (record_type = 'task') OR (id IS NOT NULL AND task IS NOT NULL AND added_count IS NOT NULL AND changed_count IS NOT NULL AND missing_count IS NOT NULL AND failed_count IS NOT NULL AND queued_at IS NOT NULL AND manual IS NOT NULL AND processed_count IS NOT NULL AND reused_count IS NOT NULL AND detected_count IS NOT NULL AND online_count IS NOT NULL)),
    CHECK (NOT (record_type = 'task') OR ((added_count >= 0))),
    CHECK (NOT (record_type = 'task') OR ((bytes_freed >= 0))),
    CHECK (NOT (record_type = 'task') OR ((changed_count >= 0))),
    CHECK (NOT (record_type = 'task') OR ((((finished_at IS NULL) = (outcome IS NULL)) AND (finished_at >= started_at)))),
    CHECK (NOT (record_type = 'task') OR ((detected_count >= 0))),
    CHECK (NOT (record_type = 'task') OR ((failed_count >= 0))),
    CHECK (NOT (record_type = 'task') OR ((files >= 0))),
    CHECK (NOT (record_type = 'task') OR ((missing_count >= 0))),
    CHECK (NOT (record_type = 'task') OR ((online_count >= 0))),
    CHECK (NOT (record_type = 'task') OR ((outcome = ANY (ARRAY['completed'::text, 'failed'::text, 'cancelled'::text, 'interrupted'::text])))),
    CHECK (NOT (record_type = 'task') OR ((processed_count >= 0))),
    CHECK (NOT (record_type = 'task') OR ((reused_count >= 0))),
    CHECK (NOT (record_type = 'task') OR ((size_after >= 0))),
    CHECK (NOT (record_type = 'task') OR ((size_before >= 0))),
    CHECK (NOT (record_type = 'task') OR ((task <> ''::text))),
    CHECK (NOT (record_type = 'task') OR ((titles >= 0))),
    CHECK (NOT (record_type = 'backup') OR (finished_at IS NOT NULL))
);

-- The database cannot count unused files outside it.
CREATE TABLE unused_data (
    kind text NOT NULL,
    files bigint NOT NULL,
    bytes bigint NOT NULL,
    counted_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((bytes >= 0)),
    CHECK ((files >= 0)),
    CHECK ((kind <> ''::text))
);

-- Administrators need the history of earlier changes.
CREATE TABLE audit_log (
    id uuid DEFAULT uuidv7() NOT NULL,
    account_id uuid,
    action text NOT NULL,
    object_type text NOT NULL,
    object_key text NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    summary text,
    CHECK ((action <> ''::text)),
    CHECK ((object_key <> ''::text)),
    CHECK ((object_type <> ''::text))
);

-- Each process has its own heartbeat.
CREATE TABLE service_status (
    id uuid DEFAULT uuidv7() NOT NULL,
    role text NOT NULL,
    started_at timestamptz DEFAULT now() NOT NULL,
    last_heartbeat_at timestamptz DEFAULT now() NOT NULL,
    cpu_percent real,
    resident_bytes bigint,
    total_bytes bigint,
    available_bytes bigint,
    video_jobs integer,
    version text DEFAULT 'unknown'::text NOT NULL,
    metadata_configured boolean DEFAULT false NOT NULL,
    CHECK ((available_bytes >= 0)),
    CHECK (((last_heartbeat_at >= started_at) AND (available_bytes <= total_bytes))),
    CHECK (((cpu_percent >= (0)::double precision) AND (cpu_percent < 'Infinity'::real))),
    CHECK ((resident_bytes >= 0)),
    CHECK ((role <> ''::text)),
    CHECK ((total_bytes >= 0)),
    CHECK ((video_jobs >= 0))
);

-- Charts need samples from earlier intervals.
CREATE TABLE server_history (
    step_minutes smallint NOT NULL,
    at timestamptz NOT NULL,
    cpu_percent real NOT NULL,
    memory_used_bytes bigint NOT NULL,
    memory_total_bytes bigint NOT NULL,
    network_in_rate bigint NOT NULL,
    network_out_rate bigint NOT NULL,
    disk_read_rate bigint NOT NULL,
    disk_write_rate bigint NOT NULL,
    streams smallint NOT NULL,
    conversions smallint NOT NULL,
    requests bigint NOT NULL,
    answer_steps integer[] NOT NULL,
    CHECK ((cardinality(answer_steps) = 36)),
    CHECK ((step_minutes = ANY (ARRAY[1, 15, 60])))
);

-- Hourly totals survive removal of finished jobs.
CREATE TABLE server_job_hours (
    hour timestamptz NOT NULL,
    queue text NOT NULL,
    done integer NOT NULL,
    failed integer NOT NULL
);

-- Paid voice samples can be reused by digest.
CREATE TABLE host_samples (
    voice text NOT NULL,
    language text NOT NULL,
    model text NOT NULL,
    request bytea NOT NULL,
    said text NOT NULL,
    duration_ms bigint,
    sound bytea NOT NULL,
    made_at timestamptz DEFAULT now() NOT NULL,
    "character" text NOT NULL,
    CHECK ((octet_length(request) = 32))
);

-- Playback applies several typed outside limits together.
CREATE TABLE stream_limits (
    only_one boolean DEFAULT true NOT NULL,
    max_streams integer,
    max_video_height integer,
    max_video_kbps integer,
    max_music_kbps integer,
    pause_minutes integer,
    CHECK (((max_music_kbps >= 128) AND (max_music_kbps <= 10000))),
    CHECK (((max_streams >= 1) AND (max_streams <= 100))),
    CHECK (((max_video_height >= 144) AND (max_video_height <= 8640))),
    CHECK (((max_video_kbps >= 500) AND (max_video_kbps <= 200000))),
    CHECK (only_one),
    CHECK (((pause_minutes >= 5) AND (pause_minutes <= 1440)))
);

-- Access decisions use network containment and trusted proxy ranges.
CREATE TABLE network_ranges (
    kind text NOT NULL,
    range cidr NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((kind = ANY (ARRAY['home'::text, 'proxy'::text])))
);

-- Published addresses have distinct scopes and uniqueness rules.
CREATE TABLE server_addresses (
    url text NOT NULL,
    place text NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((place = ANY (ARRAY['home'::text, 'outside'::text]))),
    CHECK (((url ~ '^https?://[^/?#@[:space:]]+$'::text) AND (length(url) <= 300)))
);

-- The requested port can differ from the active lease.
CREATE TABLE router_port (
    only_one boolean DEFAULT true NOT NULL,
    enabled boolean DEFAULT false NOT NULL,
    outside_port integer NOT NULL,
    inside_address inet,
    inside_port integer,
    nonce bytea NOT NULL,
    problem text,
    tried_at timestamptz,
    made_way text,
    made_inside_address inet,
    made_inside_port integer,
    made_asked_port integer,
    made_outside_port integer,
    made_address inet,
    made_until timestamptz,
    CHECK ((num_nulls(made_way, made_inside_address, made_inside_port, made_asked_port, made_outside_port, made_until) = ANY (ARRAY[0, 6]))),
    CHECK (((inside_port >= 1) AND (inside_port <= 65535))),
    CHECK ((made_way = ANY (ARRAY['pcp'::text, 'nat_pmp'::text, 'upnp'::text]))),
    CHECK ((octet_length(nonce) = 12)),
    CHECK (only_one),
    CHECK (((outside_port >= 1) AND (outside_port <= 65535)))
);

-- Renewal depends on the certificate source and sealed key.
CREATE TABLE server_certificates (
    source text NOT NULL,
    chain text NOT NULL,
    sealed_key text NOT NULL,
    changed_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((length(chain) <= 200000)),
    CHECK ((source = ANY (ARRAY['own'::text, 'acme'::text])))
);

-- A pending domain claim needs proof and retry state.
CREATE TABLE server_domain (
    only_one boolean DEFAULT true NOT NULL,
    name text NOT NULL,
    directory text,
    sealed_account text,
    proof bytea,
    next_at timestamptz DEFAULT now() NOT NULL,
    busy_until timestamptz,
    failures integer DEFAULT 0 NOT NULL,
    problem text,
    detail text,
    changed_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((length(detail) <= 1000)),
    CHECK (((length(name) >= 3) AND (length(name) <= 253))),
    CHECK (only_one),
    CHECK ((length(proof) = 32))
);

-- Zone credentials and update state belong to one provider.
CREATE TABLE server_cloudflare (
    only_one boolean DEFAULT true NOT NULL,
    zone_id text NOT NULL,
    zone_name text NOT NULL,
    sealed_token text NOT NULL,
    home_address inet,
    proxied boolean DEFAULT false NOT NULL,
    proxy_ranges cidr[] DEFAULT '{}'::cidr[] NOT NULL,
    take_over boolean DEFAULT false NOT NULL,
    address inet,
    next_at timestamptz DEFAULT now() NOT NULL,
    busy_until timestamptz,
    problem text,
    detail text,
    changed_at timestamptz DEFAULT now() NOT NULL,
    CHECK ((length(detail) <= 1000)),
    CHECK (only_one)
);

-- Cleanup needs the exact records the server controls.
CREATE TABLE server_dns_records (
    name text NOT NULL,
    kind text NOT NULL,
    zone_id text NOT NULL,
    record_id text NOT NULL,
    content text NOT NULL,
    CHECK ((kind = ANY (ARRAY['A'::text, 'TXT'::text])))
);

-- Existing installations must keep their applied checksums.
CREATE TABLE IF NOT EXISTS _sqlx_migrations (
    version bigint PRIMARY KEY,
    description text NOT NULL,
    installed_on timestamptz DEFAULT now() NOT NULL,
    success boolean NOT NULL,
    checksum bytea NOT NULL,
    execution_time bigint NOT NULL
);
-- part seeds
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'scan_schedule', '37 * * * *', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'sonic_schedule', '43 * * * *', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'metadata_schedule', '23 * * * *', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'cleanup_schedule', '17 * * * *', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'scan_enabled', 'false', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'sonic_enabled', 'false', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'metadata_enabled', 'false', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'cleanup_enabled', 'true', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'clean_up_schedule', '30 3 * * *', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'clean_up_enabled', 'true', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'missing_days', '30', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'edges_schedule', '23 * * * *', now());
INSERT INTO heya_server.config (account_id, key, value, updated_at) VALUES (NULL, 'edges_enabled', 'true', now());
INSERT INTO heya_server.passes (pass_type, only_one, filled_to, done_at) VALUES ('fill', true, '00000000-0000-0000-0000-000000000000', now());
INSERT INTO heya_server.genres (key, name) VALUES ('pop/rock', 'pop/rock');
INSERT INTO heya_server.genres (key, name) VALUES ('contemporary pop/rock', 'contemporary pop/rock');
INSERT INTO heya_server.genres (key, name) VALUES ('alternative pop/rock', 'alternative pop/rock');
INSERT INTO heya_server.genres (key, name) VALUES ('alternative/indie rock', 'alternative/indie rock');
INSERT INTO heya_server.genres (key, name) VALUES ('rap/hip hop', 'Rap/Hip Hop');
INSERT INTO heya_server.genres (key, name) VALUES ('hip hop/rap', 'Hip-Hop/Rap');
INSERT INTO heya_server.genres (key, name) VALUES ('r&b/hip hop', 'R&B/Hip-Hop');
INSERT INTO heya_server.genres (key, name) VALUES ('r&b/soul', 'R&B/Soul');
INSERT INTO heya_server.genres (key, name) VALUES ('funk / soul', 'funk / soul');
INSERT INTO heya_server.genres (key, name) VALUES ('techno/house', 'Techno/House');
INSERT INTO heya_server.genres (key, name) VALUES ('singer/songwriter', 'singer/songwriter');
INSERT INTO heya_server.genres (key, name) VALUES ('rock/pop', 'rock/pop');
INSERT INTO heya_server.genres (key, name) VALUES ('folk/world/country', 'folk/world/country');
INSERT INTO heya_server.passes (pass_type, single, due_at, read_at, "position") VALUES ('radio', true, now(), NULL, 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'movie', 'PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'series', 'PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'movie', 'PG-13', 13);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'series', 'PG-13', 13);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'movie', 'R', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'series', 'R', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'movie', 'NC-17', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'series', 'NC-17', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'movie', 'TV-Y', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'series', 'TV-Y', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'movie', 'TV-G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'series', 'TV-G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'movie', 'TV-PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'series', 'TV-PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'movie', 'TV-MA', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('US', 'series', 'TV-MA', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'movie', 'PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'series', 'PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'movie', 'R', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'series', 'R', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'movie', 'TV-Y', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'series', 'TV-Y', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'movie', 'TV-G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'series', 'TV-G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'movie', 'TV-PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'series', 'TV-PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'movie', 'TV-MA', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PR', 'series', 'TV-MA', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'movie', 'PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'series', 'PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'movie', 'R', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'series', 'R', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'movie', 'TV-Y', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'series', 'TV-Y', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'movie', 'TV-G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'series', 'TV-G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'movie', 'TV-PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'series', 'TV-PG', 10);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'movie', 'TV-MA', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VI', 'series', 'TV-MA', 17);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('GB', 'movie', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('GB', 'series', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('GB', 'movie', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('GB', 'series', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IE', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IE', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IE', 'movie', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IE', 'series', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AU', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AU', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AU', 'movie', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AU', 'series', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AU', 'movie', 'M', 15);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AU', 'series', 'M', 15);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NZ', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NZ', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NZ', 'movie', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NZ', 'series', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NZ', 'movie', 'M', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NZ', 'series', 'M', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NZ', 'movie', 'R', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NZ', 'series', 'R', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CA', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CA', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CA', 'movie', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CA', 'series', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CA', 'movie', 'R', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CA', 'series', 'R', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CA', 'movie', 'A', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CA', 'series', 'A', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('FR', 'movie', 'TP', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('FR', 'series', 'TP', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('FR', 'movie', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('FR', 'series', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ES', 'movie', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ES', 'series', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ES', 'movie', 'Ai', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ES', 'series', 'Ai', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ES', 'movie', 'APTA', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ES', 'series', 'APTA', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ES', 'movie', 'TP', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ES', 'series', 'TP', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BR', 'movie', 'L', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BR', 'series', 'L', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NL', 'movie', 'AL', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NL', 'series', 'AL', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BE', 'movie', 'AL', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BE', 'series', 'AL', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BE', 'movie', 'EA', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BE', 'series', 'EA', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BE', 'movie', 'KT', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BE', 'series', 'KT', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IT', 'movie', 'T', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IT', 'series', 'T', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PL', 'movie', 'AL', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PL', 'series', 'AL', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HU', 'movie', 'KN', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HU', 'series', 'KN', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('DK', 'movie', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('DK', 'series', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NO', 'movie', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('NO', 'series', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('SE', 'movie', 'Btl', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('SE', 'series', 'Btl', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('FI', 'movie', 'S', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('FI', 'series', 'S', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CZ', 'movie', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CZ', 'series', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('SK', 'movie', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('SK', 'series', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PT', 'movie', 'T', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PT', 'series', 'T', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('GR', 'movie', 'K', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('GR', 'series', 'K', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('GR', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('GR', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CH', 'movie', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CH', 'series', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('JP', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('JP', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('KR', 'movie', 'All', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('KR', 'series', 'All', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('KR', 'movie', 'ALL', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('KR', 'series', 'ALL', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TW', 'movie', '普遍級', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TW', 'series', '普遍級', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TW', 'movie', '保護級', 6);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TW', 'series', '保護級', 6);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TW', 'movie', '限制級', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TW', 'series', '限制級', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HK', 'movie', 'I', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HK', 'series', 'I', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HK', 'movie', 'IIA', 12);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HK', 'series', 'IIA', 12);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HK', 'movie', 'IIB', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HK', 'series', 'IIB', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HK', 'movie', 'III', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('HK', 'series', 'III', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IN', 'movie', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IN', 'series', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IN', 'movie', 'UA', 13);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IN', 'series', 'UA', 13);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IN', 'movie', 'A', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IN', 'series', 'A', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('SG', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('SG', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('SG', 'movie', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('SG', 'series', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MY', 'movie', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MY', 'series', 'U', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PH', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PH', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PH', 'movie', 'PG', 13);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PH', 'series', 'PG', 13);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PH', 'movie', 'SPG', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PH', 'series', 'SPG', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PH', 'movie', 'X', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PH', 'series', 'X', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'movie', 'SU', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'series', 'SU', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'movie', 'Semua Umur', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'series', 'Semua Umur', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'movie', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'series', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'movie', 'Remaja', 13);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'series', 'Remaja', 13);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'movie', 'D', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ID', 'series', 'D', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'movie', 'AA', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'series', 'AA', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'movie', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'series', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'movie', 'B', 12);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'series', 'B', 12);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'movie', 'C', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'series', 'C', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'movie', 'D', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('MX', 'series', 'D', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AR', 'movie', 'ATP', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AR', 'series', 'ATP', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AR', 'movie', 'Atp', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('AR', 'series', 'Atp', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CL', 'movie', 'TE', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('CL', 'series', 'TE', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PE', 'movie', 'APT', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PE', 'series', 'APT', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PE', 'movie', 'Apt', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('PE', 'series', 'Apt', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VN', 'movie', 'P', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('VN', 'series', 'P', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ZA', 'movie', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ZA', 'series', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ZA', 'movie', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('ZA', 'series', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TH', 'movie', 'ส', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TH', 'series', 'ส', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TH', 'movie', 'ท', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TH', 'series', 'ท', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TH', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TH', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TR', 'movie', 'Genel İzleyici', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TR', 'series', 'Genel İzleyici', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TR', 'movie', 'Genel İzleyici Kitlesi', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('TR', 'series', 'Genel İzleyici Kitlesi', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'movie', 'All', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'series', 'All', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'movie', 'E', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'series', 'E', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'movie', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'series', 'G', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'movie', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'series', 'PG', 8);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'movie', 'הותר לכל', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IL', 'series', 'הותר לכל', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('LT', 'movie', 'V', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('LT', 'series', 'V', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('LT', 'movie', 'S', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('LT', 'series', 'S', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'movie', 'B', 12);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'series', 'B', 12);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'movie', 'C', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'series', 'C', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'movie', 'c', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'series', 'c', 16);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'movie', 'D', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'series', 'D', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'movie', 'X', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('BG', 'series', 'X', 18);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IS', 'movie', 'L', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('IS', 'series', 'L', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('LU', 'movie', 'Tous', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('LU', 'series', 'Tous', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('LU', 'movie', 'A', 0);
INSERT INTO heya_server.rating_ages (country, kind, rating, age) VALUES ('LU', 'series', 'A', 0);
INSERT INTO heya_server.stream_limits (only_one, max_streams, max_video_height, max_video_kbps, max_music_kbps, pause_minutes) VALUES (true, NULL, NULL, NULL, NULL, NULL);
-- part keys
ALTER TABLE accounts ADD PRIMARY KEY (id);
ALTER TABLE accounts ADD UNIQUE (username);
CREATE INDEX account_sessions_expiry ON account_sessions (expires_at);
CREATE INDEX account_sessions_account ON account_sessions (account_id, last_seen_at DESC);
ALTER TABLE account_sessions ADD UNIQUE (id, account_id);
ALTER TABLE account_sessions ADD PRIMARY KEY (id);
ALTER TABLE account_sessions ADD UNIQUE (token_hash);
ALTER TABLE app_passwords ADD PRIMARY KEY (session_id);
ALTER TABLE app_settings ADD PRIMARY KEY (account_id, app, page, key);
ALTER TABLE device_abilities ADD PRIMARY KEY (account_id, app, device_name);
CREATE INDEX library_access_library ON library_access (library_id, account_id);
ALTER TABLE library_access ADD PRIMARY KEY (account_id, library_id);
ALTER TABLE config ADD UNIQUE NULLS NOT DISTINCT (account_id, key);
CREATE INDEX libraries_config_path ON libraries_config (library_path_id, library_id);
ALTER TABLE libraries_config ADD UNIQUE NULLS NOT DISTINCT (library_id, library_path_id, key);
CREATE UNIQUE INDEX profile_marks_pkey ON revisions (account_id, section) WHERE scope = 'profile';
CREATE UNIQUE INDEX change_marks_account_id_key ON revisions (account_id) NULLS NOT DISTINCT WHERE scope = 'changes';
CREATE INDEX profile_pending_tx ON profile_pending (tx);
CREATE UNIQUE INDEX translation_shares_pkey ON usage_buckets (account_id, day) WHERE unit = 'account_characters';
CREATE UNIQUE INDEX subtitle_downloads_pkey ON usage_buckets (account_id, day) WHERE unit = 'downloads';
CREATE UNIQUE INDEX translation_use_pkey ON usage_buckets (maker, month) WHERE unit = 'provider_characters';
CREATE UNIQUE INDEX ai_months_pkey ON usage_buckets (month) WHERE unit = 'ai_micros';
ALTER TABLE ai_use ADD PRIMARY KEY (month, task, model);
CREATE INDEX libraries_purge ON libraries (removed_at, id) WHERE (removed_at IS NOT NULL);
ALTER TABLE libraries ADD UNIQUE (name);
ALTER TABLE libraries ADD PRIMARY KEY (id);
CREATE INDEX library_paths_library ON library_paths (library_id, id);
ALTER TABLE library_paths ADD UNIQUE (id, library_id);
ALTER TABLE library_paths ADD PRIMARY KEY (id);
CREATE INDEX library_files_primary ON library_files (primary_file_id, library_id);
CREATE INDEX library_files_inspection_order ON library_files (library_path_id, ((class = 'sidecar'::text)) DESC, retry_count, path) WHERE ((status <> 'missing'::text) AND (NOT rescan_needed) AND (inspection_pending OR verification_needed));
CREATE INDEX library_files_identify ON library_files (library_path_id, id) WHERE ((class = 'primary'::text) AND (status = 'ok'::text) AND inspection_pending AND (NOT rescan_needed) AND (probed_at IS NULL) AND (last_error IS NULL));
CREATE INDEX library_files_primaries ON library_files (id) INCLUDE (library_id, inspection_pending) WHERE ((class = 'primary'::text) AND (status <> 'missing'::text));
CREATE INDEX library_files_problems ON library_files (library_path_id) WHERE ((status <> 'ok'::text) OR (last_error IS NOT NULL));
CREATE UNIQUE INDEX library_files_current_path ON library_files (library_path_id, path) WHERE (status <> 'missing'::text);
CREATE INDEX library_files_sizes ON library_files (library_id) INCLUDE (id, size_bytes, class, status, inspection_pending) WHERE (status <> 'missing'::text);
CREATE INDEX library_files_artwork ON library_files (library_path_id, path) WHERE ((class = 'artwork'::text) AND (status = 'ok'::text));
CREATE INDEX library_files_rescan ON library_files (last_error) WHERE rescan_needed;
CREATE INDEX library_files_ready ON library_files (library_path_id, id) INCLUDE (library_id, content_stamp) WHERE ((class = 'primary'::text) AND (status = 'ok'::text) AND (NOT inspection_pending) AND (NOT rescan_needed) AND (NOT verification_needed));
CREATE INDEX library_files_folder ON library_files (library_path_id, regexp_replace(path, '/[^/]*$'::text, ''::text)) WHERE ((class = 'primary'::text) AND (status = 'ok'::text));
CREATE INDEX library_files_path ON library_files (library_path_id, library_id, id);
CREATE INDEX library_files_library ON library_files (library_id, id);
CREATE INDEX library_files_markers_pending ON library_files (library_id) WHERE ((class = 'primary'::text) AND (status = 'ok'::text) AND (markers_detected_stamp IS DISTINCT FROM content_stamp));
CREATE INDEX library_files_pending ON library_files (library_path_id, id) WHERE ((status <> 'missing'::text) AND (inspection_pending OR rescan_needed OR verification_needed));
CREATE INDEX library_files_counted ON library_files (library_id) WHERE ((status <> 'missing'::text) AND (class = ANY (ARRAY['primary'::text, 'extra'::text])));
CREATE INDEX library_files_probed ON library_files (probed_at) WHERE ((class = 'primary'::text) AND (probed_at IS NOT NULL));
-- Estimate the number of preview sheets even before the next scan.
CREATE STATISTICS preview_paths ON (path LIKE '%.trickplay/%/0.jpg') FROM library_files;
CREATE INDEX library_files_sheets ON library_files (primary_file_id) WHERE ((class = 'sidecar'::text) AND (status = 'ok'::text) AND (path ~~ '%.trickplay/%/0.jpg'::text) AND (primary_file_id IS NOT NULL));
CREATE INDEX library_files_sidecar_issues ON library_files (library_id) INCLUDE (id) WHERE ((status <> 'missing'::text) AND (last_error = ANY (ARRAY['sidecar_conflict'::text, 'sidecar_unverified'::text, 'invalid_sidecar'::text])));
CREATE INDEX library_files_path_all ON library_files (library_path_id, path);
ALTER TABLE library_files ADD UNIQUE (id, library_id);
ALTER TABLE library_files ADD UNIQUE (id, primary_scope);
ALTER TABLE library_files ADD PRIMARY KEY (id);
CREATE INDEX library_files_object_keys ON file_details (file_id) INCLUDE (value) WHERE ((key = 'object_key'::text) AND (ordinal = 0));
CREATE INDEX library_files_labels ON file_details (file_id) INCLUDE (key, value) WHERE ((key = ANY (ARRAY['probe_music_tag_label'::text, 'probe_music_tag_publisher'::text])) AND (ordinal = 0) AND (octet_length(value) <= 1000));
CREATE INDEX library_files_details_album_artists ON file_details (lower(btrim(value)), file_id) WHERE ((key = 'probe_music_tag_albumartist'::text) AND (ordinal = 0));
CREATE INDEX library_files_details_album_artist_ids ON file_details (file_id) INCLUDE (value) WHERE (key = 'probe_music_tag_musicbrainz_albumartistid'::text);
CREATE INDEX library_files_details_endings ON file_details (file_id) WHERE (key = ANY (ARRAY['ending'::text, 'ending_failed'::text]));
CREATE INDEX library_files_details_label ON file_details (lower(btrim(value)), file_id) WHERE ((key = ANY (ARRAY['probe_music_tag_label'::text, 'probe_music_tag_publisher'::text])) AND (ordinal = 0) AND (octet_length(value) <= 1000));
CREATE INDEX library_files_details_assigned ON file_details (file_id) WHERE (key = 'assigned'::text);
ALTER TABLE file_details ADD PRIMARY KEY (file_id, key, ordinal);
ALTER TABLE file_companions ADD PRIMARY KEY (file_id, ordinal);
ALTER TABLE file_stream_facts ADD PRIMARY KEY (file_id, ordinal);
CREATE INDEX stream_media_marks ON file_stream_facts (file_id, ordinal)
    WHERE dv_profile IS NOT NULL OR codec_tag_string IN ('dvh1','dvhe','dva1','dvav')
       OR hdr10plus = 'true' OR profile ILIKE '%atmos%' OR tag_title ILIKE '%atmos%';
CREATE INDEX file_streams_atmos ON file_streams (file_id, stream_index) WHERE ((source = 'embedded'::text) AND (kind = 'audio'::text) AND (title ~~* '%atmos%'::text));
CREATE INDEX file_streams_audio ON file_streams (file_id) WHERE (kind = 'audio'::text);
CREATE INDEX file_streams_downloads ON file_streams (external_path) WHERE (source = 'download'::text);
CREATE INDEX file_streams_downloaded_by ON file_streams (downloaded_by) WHERE (downloaded_by IS NOT NULL);
ALTER TABLE file_streams ADD UNIQUE NULLS NOT DISTINCT (file_id, source, stream_index, external_path);
ALTER TABLE file_streams ADD UNIQUE (id, file_id, kind);
ALTER TABLE file_streams ADD PRIMARY KEY (id);
ALTER TABLE file_tempo ADD PRIMARY KEY (file_id);
CREATE UNIQUE INDEX podcast_chapters_pkey ON segments (episode_id, episode_start_ms) WHERE owner = 'podcast';
ALTER TABLE segments ADD UNIQUE (chapter_ref);
ALTER TABLE segments ADD UNIQUE (file_id, kind, ordinal);
ALTER TABLE segments ADD UNIQUE (id);
CREATE UNIQUE INDEX saved_files_library_path_id_path_key ON file_operations (library_path_id, path) WHERE operation = 'save';
CREATE UNIQUE INDEX saved_files_pkey ON file_operations (id) WHERE operation = 'save';
CREATE INDEX saved_files_entity ON file_operations (entity_id) WHERE operation = 'save';
CREATE INDEX saved_files_file ON file_operations (file_id) WHERE ((file_id IS NOT NULL)) AND operation = 'save';
CREATE UNIQUE INDEX trashed_files_pkey ON file_operations (id) WHERE operation = 'trash';
CREATE UNIQUE INDEX trashed_files_removal_id_library_path_id_path_key ON file_operations (removal_id, library_path_id, path) WHERE operation = 'trash';
CREATE INDEX trashed_files_file ON file_operations (file_id) WHERE operation = 'trash';
CREATE INDEX trashed_files_by ON file_operations (removed_by) WHERE operation = 'trash';
CREATE INDEX trashed_files_path ON file_operations (library_path_id) WHERE operation = 'trash';
CREATE INDEX entity_files_library ON entity_files (library_id, entity_id, file_id);
CREATE INDEX entity_files_entity_scope ON entity_files (entity_id, library_id) INCLUDE (part_number);
CREATE INDEX entity_files_file ON entity_files (file_id, library_id, entity_id);
ALTER TABLE entity_files ADD PRIMARY KEY (entity_id, file_id);
ALTER TABLE scan_checkpoints ADD PRIMARY KEY (library_path_id, branch_path, relative_path);
CREATE INDEX scan_missing_path ON scan_missing (library_path_id);
ALTER TABLE scan_missing ADD PRIMARY KEY (file_id);
ALTER TABLE preview_names ADD PRIMARY KEY (file_id);
ALTER TABLE trickplay_sets ADD PRIMARY KEY (file_id);
CREATE INDEX entities_album_year ON entities (library_id, COALESCE((EXTRACT(year FROM release_date))::integer, year) DESC NULLS LAST, id) WHERE (available AND (kind = 'album'::text));
CREATE INDEX entities_search_title ON entities USING gin (search_title public.gin_trgm_ops) WHERE available;
CREATE INDEX entities_sort_year ON entities (library_id, kind, year DESC NULLS LAST, id) WHERE available;
CREATE INDEX entities_sort_critic ON entities (library_id, kind, critic_rating DESC NULLS LAST, id) WHERE (available AND (critic_rating IS NOT NULL));
CREATE INDEX entities_renamed ON entities (library_id, kind, parent_id, id) WHERE (lower(title) <> lower(display_title));
CREATE INDEX entities_same_title ON entities (library_id, kind, lower(title)) WHERE (available AND (kind = ANY (ARRAY['movie'::text, 'series'::text, 'artist'::text, 'album'::text, 'book'::text, 'audiobook'::text])));
CREATE INDEX entities_sort_audience ON entities (library_id, kind, audience_rating DESC NULLS LAST, id) WHERE (available AND (audience_rating IS NOT NULL));
CREATE INDEX entities_library_recent ON entities (library_id, added_at DESC, id DESC) WHERE available;
CREATE INDEX entities_newest ON entities (kind, added_at DESC, id DESC) WHERE available;
CREATE INDEX entities_hdr ON entities (library_id, kind, id) WHERE (available AND hdr);
CREATE INDEX entities_parent_scope ON entities (parent_id, library_id, parent_kind);
CREATE INDEX entities_changed ON entities (library_id, changed_at DESC, id);
CREATE INDEX entities_parent ON entities (parent_id, kind, id);
CREATE INDEX entities_atmos ON entities (library_id, kind, id) WHERE (available AND atmos);
CREATE INDEX entities_by_id ON entities (library_id, kind, id) WHERE available;
CREATE INDEX entities_by_duration ON entities (library_id, kind, duration_ms DESC NULLS LAST, id DESC) WHERE available;
CREATE INDEX entities_dolby_vision ON entities (library_id, kind, id) WHERE (available AND dolby_vision);
CREATE INDEX entities_artist_names ON entities (library_id, id) INCLUDE (display_title, min_age) WHERE ((kind = 'artist'::text) AND available);
CREATE INDEX entities_album_arrival ON entities (library_id, kind, parent_id, added_at) INCLUDE (id) WHERE (available AND (kind = 'album'::text));
CREATE INDEX entities_search_start_short ON entities (kind, heya_search_squashed(replace(lower(display_title), '.'::text, ''::text)) text_pattern_ops) WHERE available;
CREATE INDEX entities_seasons ON entities (library_id) INCLUDE (id, parent_id) WHERE ((kind = 'season'::text) AND available);
CREATE INDEX entities_added ON entities (library_id, kind, added_at DESC, id) WHERE available;
CREATE INDEX entities_by_release ON entities (library_id, kind, release_date DESC NULLS LAST, id DESC) WHERE available;
CREATE INDEX entities_sort_rating ON entities (library_id, kind, rating DESC NULLS LAST, id) WHERE (available AND (rating IS NOT NULL));
CREATE INDEX entities_playable_rating ON entities (rating DESC NULLS LAST, year DESC NULLS LAST, id) WHERE (available AND (kind = ANY (ARRAY['movie'::text, 'episode'::text])));
CREATE INDEX entities_episode_arrival ON entities (parent_id, id) INCLUDE (added_at) WHERE ((kind = 'episode'::text) AND available);
CREATE INDEX entities_foreign_titles ON entities (id) WHERE ((kind = ANY (ARRAY['track'::text, 'album'::text])) AND available AND (display_title ~ '[^\u0001-\u024f\u2000-\u206f]'::text));
CREATE INDEX entities_search_start ON entities (kind, heya_search_squashed(search_title) text_pattern_ops) WHERE available;
CREATE INDEX entities_music_words ON entities USING gin (((' '::text || replace(lower(display_title), '.'::text, ''::text))) public.gin_trgm_ops) WHERE (available AND (kind = ANY (ARRAY['artist'::text, 'album'::text])));
CREATE INDEX entities_sort_title ON entities (library_id, kind, sort_title, id) WHERE available;
CREATE INDEX entities_root_titles ON entities (library_id, sort_title, id) INCLUDE (min_age) WHERE available AND parent_id IS NULL;
CREATE INDEX entities_several_files ON entities (library_id, kind, id) WHERE (available AND several_files);
CREATE INDEX entities_search ON entities USING gin (search_terms public.gin_trgm_ops) WHERE available;
CREATE INDEX entities_uhd ON entities (library_id, kind, id) WHERE (available AND uhd);
CREATE INDEX entities_artist_name_key ON entities (library_id, regexp_replace(lower(NORMALIZE(title, NFKC)), '[^[:alnum:]]'::text, ''::text, 'g'::text)) WHERE ((kind = 'artist'::text) AND available AND (octet_length(title) <= 2000));
CREATE INDEX entities_newest_releases ON entities (release_date DESC NULLS LAST, year DESC NULLS LAST, id) WHERE ((kind = 'album'::text) AND available);
CREATE INDEX entities_hdr10_plus ON entities (library_id, kind, id) WHERE (available AND hdr10_plus);
CREATE INDEX entities_search_loose ON entities USING gin (search_loose public.gin_trgm_ops) WHERE available;
CREATE INDEX entities_artist_name ON entities (lower(btrim(title)), library_id) WHERE (kind = 'artist'::text);
CREATE INDEX entities_unavailable ON entities (kind, id) WHERE (NOT available);
ALTER TABLE entities ADD UNIQUE (id, kind);
ALTER TABLE entities ADD UNIQUE (id, library_id);
ALTER TABLE entities ADD UNIQUE (id, library_id, kind);
ALTER TABLE entities ADD UNIQUE (id, parent_id);
ALTER TABLE entities ADD UNIQUE (library_id, entity_key);
ALTER TABLE entities ADD PRIMARY KEY (id);
CREATE INDEX music_albums_primary_artist ON entity_specs (primary_artist_id, id) WHERE kind = 'album';
ALTER TABLE entity_specs ADD PRIMARY KEY (id);
CREATE INDEX series_anime ON entity_specs (id) INCLUDE (anime) WHERE kind = 'series';
CREATE UNIQUE INDEX entities_details_pkey ON entity_fields (entity_id, key, ordinal) WHERE field_type = 'detail';
CREATE INDEX entities_details_key ON entity_fields (key, entity_id) WHERE field_type = 'detail';
CREATE INDEX entities_details_lookup ON entity_fields (key, value, entity_id) WHERE (((key = ANY (ARRAY['genre'::text, 'tmdb'::text, 'imdb'::text])) AND (octet_length(value) <= 2500))) AND field_type = 'detail';
CREATE INDEX entities_details_musicbrainz ON entity_fields (lower(value), entity_id) WHERE ((key = 'musicbrainz'::text)) AND field_type = 'detail';
CREATE INDEX entities_details_other_ids ON entity_fields (value, key, entity_id) WHERE (((key = ANY (ARRAY['tvdb'::text, 'tvmaze'::text, 'anidb'::text, 'anilist'::text, 'mal'::text])) AND (octet_length(value) <= 2500))) AND field_type = 'detail';
CREATE INDEX entities_details_genre ON entity_fields (entity_id) INCLUDE (value) WHERE (((key = 'genre'::text) AND (octet_length(value) <= 2500))) AND field_type = 'detail';
CREATE UNIQUE INDEX entity_names_pkey ON entity_fields (entity_id, "position") WHERE field_type = 'name';
CREATE INDEX entity_names_start ON entity_fields (heya_search_squashed(search_name) text_pattern_ops) WHERE field_type = 'name';
CREATE UNIQUE INDEX entity_overrides_pkey ON entity_fields (entity_id, key) WHERE field_type = 'edit';
CREATE UNIQUE INDEX title_streams_pkey ON entity_facets (entity_id, field, value) WHERE facet = 'stream';
CREATE UNIQUE INDEX item_audio_codecs_pkey ON entity_facets (entity_id, codec) WHERE facet = 'codec';
CREATE INDEX item_audio_codecs_items ON entity_facets (codec, entity_id) WHERE facet = 'codec';
CREATE UNIQUE INDEX album_labels_pkey ON entity_facets (entity_id, label) WHERE facet = 'label';
CREATE INDEX album_labels_label ON entity_facets (label) WHERE facet = 'label';
CREATE INDEX entity_copies_group ON entity_copies (group_id);
CREATE INDEX entity_copies_grouped ON entity_copies (kind, group_id) INCLUDE (library_id, entity_id, lossless, documented) WHERE available;
ALTER TABLE entity_copies ADD PRIMARY KEY (entity_id);
CREATE INDEX entity_metadata_refresh_due ON entity_metadata (next_retry_at, entity_id) WHERE (refresh_request_key IS NOT NULL);
CREATE INDEX entity_metadata_matched ON entity_metadata (provider_entity_key, entity_id) INCLUDE (kind) WHERE ((match_state = 'ready'::text) AND (provider_entity_key IS NOT NULL));
CREATE INDEX entity_metadata_pending ON entity_metadata (entity_id) WHERE (match_state = 'pending'::text);
CREATE INDEX entity_metadata_provider ON entity_metadata (provider_entity_key, language);
CREATE INDEX entity_metadata_fingerprint ON entity_metadata (entity_id) WHERE (acoustid_entity IS NOT NULL);
CREATE INDEX entity_metadata_open ON entity_metadata (entity_id) WHERE (NOT ((match_state = 'ready'::text) AND (last_error IS NULL) AND (dismissed_fingerprint IS NULL)));
CREATE INDEX entity_metadata_document_due ON entity_metadata (next_retry_at, entity_id) WHERE (document_key IS NOT NULL);
CREATE INDEX entity_metadata_retry ON entity_metadata (next_retry_at, entity_id) WHERE (next_retry_at IS NOT NULL);
CREATE INDEX entity_metadata_queue ON entity_metadata (match_state, kind, next_retry_at, entity_id);
CREATE INDEX entity_metadata_lookup_request ON entity_metadata (lookup_request_key) WHERE (lookup_request_key IS NOT NULL);
CREATE INDEX entity_metadata_refreshed ON entity_metadata (refreshed_at) WHERE (refreshed_at IS NOT NULL);
CREATE INDEX entity_metadata_refresh_request ON entity_metadata (refresh_request_key) WHERE (refresh_request_key IS NOT NULL);
ALTER TABLE entity_metadata ADD PRIMARY KEY (entity_id);
CREATE INDEX metadata_undo_root ON metadata_undo (root_id);
CREATE INDEX metadata_undo_entity ON metadata_undo (entity_id);
CREATE INDEX metadata_undo_account ON metadata_undo (account_id) WHERE (account_id IS NOT NULL);
CREATE INDEX metadata_undo_accepted ON metadata_undo (accepted_at);
ALTER TABLE metadata_undo ADD PRIMARY KEY (batch_id, root_id, entity_id);
CREATE INDEX review_fixes_library ON review_fixes (library_id, created_at DESC);
CREATE UNIQUE INDEX review_fixes_open ON review_fixes (library_id) WHERE (state = ANY (ARRAY['looking'::text, 'fixing'::text]));
ALTER TABLE review_fixes ADD PRIMARY KEY (id);
CREATE INDEX review_fix_items_entity ON review_fix_items (entity_id);
CREATE INDEX review_fix_items_todo ON review_fix_items (fix_id, entity_id) WHERE ((result IS NULL) AND (reason IS NULL));
ALTER TABLE review_fix_items ADD PRIMARY KEY (fix_id, entity_id);
ALTER TABLE rating_ages ADD PRIMARY KEY (country, kind, rating);
ALTER TABLE age_due ADD PRIMARY KEY (entity_id);
ALTER TABLE explicit_songs ADD PRIMARY KEY (entity_id, source);
ALTER TABLE genres ADD PRIMARY KEY (key);
CREATE INDEX letter_counts_list ON library_deltas (library_id, kind) WHERE measure = 'letter';
CREATE INDEX delta_titles ON library_deltas (library_id, kind, items, roots) WHERE measure = 'titles';
CREATE INDEX delta_files ON library_deltas (library_id, files, bytes) WHERE measure = 'files';
CREATE INDEX delta_genre ON library_deltas (library_id, kind, genre, items) WHERE measure = 'genre';
ALTER TABLE library_deltas ADD PRIMARY KEY (measure, id);
ALTER TABLE season_counts ADD PRIMARY KEY (season_id);
ALTER TABLE video_embeddings ADD PRIMARY KEY (entity_id);
ALTER TABLE artwork_colors ADD PRIMARY KEY (version);
CREATE INDEX people_search_name ON people USING gin (search_name public.gin_trgm_ops);
CREATE INDEX people_external_keys ON people USING gin (external_keys) WITH (fastupdate=off);
ALTER TABLE people ADD PRIMARY KEY (id);
CREATE UNIQUE INDEX credits_entity_id_person_id_role_character_job_department_o_key ON item_credits (entity_id, person_id, role, "character", job, department, ordinal) NULLS NOT DISTINCT WHERE credit_type = 'person';
CREATE INDEX credits_person_roles ON item_credits (person_id, entity_id) INCLUDE (role) WHERE credit_type = 'person';
CREATE UNIQUE INDEX music_credits_pkey ON item_credits (entity_id, artist_id, role) WHERE credit_type = 'artist';
CREATE INDEX music_credits_artist ON item_credits (artist_id, entity_id) WHERE credit_type = 'artist';
CREATE INDEX artist_credit_reads_entity ON artist_credit_reads (entity_id);
ALTER TABLE artist_credit_reads ADD PRIMARY KEY (record);
CREATE INDEX artist_credits_record_of ON artist_credits (artist_record) WHERE (artist_record IS NOT NULL);
ALTER TABLE artist_credits ADD PRIMARY KEY (record, "position");
CREATE UNIQUE INDEX music_person_credits_pkey ON credit_entries (entity_id, n) WHERE entry_type = 'person';
CREATE INDEX music_person_credits_name ON credit_entries (folded) WHERE entry_type = 'person';
CREATE INDEX music_person_credits_artist ON credit_entries (artist_id) WHERE ((artist_id IS NOT NULL)) AND entry_type = 'person';
CREATE INDEX music_person_credits_mbid ON credit_entries (mbid) WHERE ((mbid IS NOT NULL)) AND entry_type = 'person';
CREATE INDEX music_person_credits_album ON credit_entries (album_id) WHERE entry_type = 'person';
CREATE UNIQUE INDEX music_work_credits_pkey ON credit_entries (entity_id, n) WHERE entry_type = 'work';
CREATE INDEX music_work_credits_mbid ON credit_entries (mbid) WHERE ((mbid IS NOT NULL)) AND entry_type = 'work';
CREATE INDEX music_work_credits_album ON credit_entries (album_id) WHERE entry_type = 'work';
CREATE INDEX music_work_credits_title ON credit_entries (folded) WHERE entry_type = 'work';
CREATE UNIQUE INDEX music_role_people_pkey ON credit_totals (library_id, fingerprint) WHERE entry_type = 'person';
CREATE INDEX music_role_people_role ON credit_totals (role) WHERE entry_type = 'person';
CREATE INDEX music_role_people_key ON credit_totals (key) WHERE entry_type = 'person';
CREATE UNIQUE INDEX music_work_titles_pkey ON credit_totals (library_id, fingerprint) WHERE entry_type = 'work';
CREATE INDEX music_work_titles_title ON credit_totals (lower(title)) WHERE ((mbid IS NULL)) AND entry_type = 'work';
CREATE INDEX music_work_titles_mbid ON credit_totals (mbid) WHERE ((mbid IS NOT NULL)) AND entry_type = 'work';
CREATE INDEX credit_guests_name ON credit_guests (library_id, name) WHERE (NOT seen);
CREATE INDEX credit_guests_checked ON credit_guests (checked_at);
ALTER TABLE credit_guests ADD PRIMARY KEY (library_id, credit, name);
CREATE INDEX music_contributors_artist ON music_contributors (artist_id, role, entity_id) WHERE (artist_id IS NOT NULL);
CREATE INDEX music_contributors_name ON music_contributors (role, lower(btrim(name)), entity_id);
CREATE INDEX music_contributors_first_word ON music_contributors (split_part(lower(btrim(name)), ' '::text, 1)) WHERE (((musicbrainz_key IS NOT NULL) OR (artist_id IS NOT NULL)) AND (strpos(lower(btrim(name)), ' '::text) > 0) AND (octet_length(name) <= 2000));
CREATE INDEX music_contributors_mbid ON music_contributors (role, musicbrainz_key, entity_id) WHERE (musicbrainz_key IS NOT NULL);
ALTER TABLE music_contributors ADD UNIQUE (entity_id, source, ordinal);
ALTER TABLE music_contributors ADD PRIMARY KEY (id);
CREATE INDEX music_works_mbid ON music_works (musicbrainz_key, entity_id) WHERE (musicbrainz_key IS NOT NULL);
ALTER TABLE music_works ADD UNIQUE (entity_id, source, ordinal);
ALTER TABLE music_works ADD PRIMARY KEY (id);
CREATE INDEX music_name_people_scope ON music_name_people (scope_id);
ALTER TABLE music_name_people ADD PRIMARY KEY (library_id, scope_id, folded);
CREATE INDEX music_artist_names_due ON music_artist_names (checked_at NULLS FIRST) WHERE (mbid IS NULL);
CREATE INDEX music_artist_names_mbid ON music_artist_names (mbid) WHERE (mbid IS NOT NULL);
ALTER TABLE music_artist_names ADD PRIMARY KEY (name);
ALTER TABLE music_cover_choices ADD PRIMARY KEY (entity_id);
ALTER TABLE music_picture_marks ADD PRIMARY KEY (source);
CREATE INDEX music_places_place ON music_places (place, entity_id);
ALTER TABLE music_places ADD PRIMARY KEY (entity_id, role, place);
CREATE INDEX music_labels_label ON music_labels (label, album_id);
ALTER TABLE music_labels ADD PRIMARY KEY (album_id, label);
CREATE INDEX music_covers_work ON music_covers (work, track_id);
ALTER TABLE music_covers ADD PRIMARY KEY (track_id, work);
CREATE INDEX album_editions_unfit ON album_editions (album_id) WHERE (state = 'none_fits'::text);
ALTER TABLE album_editions ADD PRIMARY KEY (album_id);
ALTER TABLE artist_releases ADD PRIMARY KEY (artist_id, release_id);
CREATE INDEX idx_song_joins_into ON song_joins (into_id);
CREATE INDEX idx_song_joins_key ON song_joins (library_id, gone_key);
ALTER TABLE song_joins ADD PRIMARY KEY (gone_id);
ALTER TABLE song_lyrics ADD PRIMARY KEY (entity_id, source, remote_id);
ALTER TABLE lyrics_translations ADD PRIMARY KEY (text_digest, language, maker);
ALTER TABLE on_screen_files ADD PRIMARY KEY (file_id);
CREATE INDEX on_screen_groups_person ON on_screen_groups (person_id);
ALTER TABLE on_screen_groups ADD PRIMARY KEY (file_id, face_group);
CREATE UNIQUE INDEX known_faces_pkey ON face_examples (id) WHERE example_type = 'automatic';
CREATE INDEX known_faces_series ON face_examples (series_id, person_id) WHERE example_type = 'automatic';
CREATE INDEX known_faces_person ON face_examples (person_id) WHERE example_type = 'automatic';
CREATE UNIQUE INDEX named_faces_pkey ON face_examples (id) WHERE example_type = 'manual';
CREATE INDEX named_faces_entity ON face_examples (entity_id) WHERE example_type = 'manual';
CREATE INDEX named_faces_person ON face_examples (person_id) WHERE example_type = 'manual';
CREATE UNIQUE INDEX on_screen_times_pkey ON face_intervals (file_id, person_id, from_ms) WHERE interval_type = 'display';
CREATE INDEX on_screen_times_person ON face_intervals (person_id) WHERE interval_type = 'display';
CREATE UNIQUE INDEX on_screen_faces_pkey ON face_intervals (file_id, observed_group, from_ms) WHERE interval_type = 'observation';
CREATE INDEX work_next ON work (queue, ticket);
CREATE INDEX album_plays_due_account ON work (account_id) WHERE queue = 'plays';
CREATE UNIQUE INDEX barcode_due_pkey ON work (entity_id) WHERE queue = 'barcode';
CREATE UNIQUE INDEX entity_copies_due_pkey ON work (changed_id) WHERE queue = 'copies';
CREATE UNIQUE INDEX music_credits_due_pkey ON work (entity_id) WHERE queue = 'credits';
CREATE UNIQUE INDEX preview_names_due_pkey ON work (file_id) WHERE queue = 'previews';
CREATE UNIQUE INDEX entities_unlisted_pkey ON work (entity_id) WHERE queue = 'unlisted';
CREATE UNIQUE INDEX library_files_untitled_pkey ON work (file_id) WHERE queue = 'untitled';
CREATE UNIQUE INDEX work_targets ON work (queue, id);
CREATE INDEX file_steps_asked ON file_steps (done_at DESC) WHERE ((step = 'acoustid'::text) AND (done_at IS NOT NULL));
CREATE INDEX file_steps_done ON file_steps USING brin (done_at) WITH (autosummarize='on');
CREATE INDEX file_steps_retry ON file_steps (step, retry_at) WHERE (retry_at IS NOT NULL);
ALTER TABLE file_steps ADD PRIMARY KEY (file_id, step);
CREATE UNIQUE INDEX background_checks_pkey ON steps (step, entity_id) WHERE family = 'check';
CREATE INDEX background_checks_due ON steps (step, due_at) WHERE family = 'check';
CREATE INDEX background_checks_entity ON steps (entity_id) WHERE family = 'check';
CREATE UNIQUE INDEX saved_titles_pkey ON steps (entity_id) WHERE family = 'sidecar';
CREATE INDEX saved_titles_looked ON steps (done_at) WHERE family = 'sidecar';
CREATE UNIQUE INDEX artist_releases_read_pkey ON steps (entity_id) WHERE family = 'releases';
CREATE UNIQUE INDEX video_made_pkey ON steps (file_id, step) WHERE family = 'video';
CREATE UNIQUE INDEX unmeasured_songs_pkey ON steps (file_id) WHERE family = 'diagnosis';
CREATE UNIQUE INDEX background_rounds_pkey ON passes (job) WHERE pass_type = 'round';
CREATE UNIQUE INDEX metadata_sync_pkey ON passes (feed_key) WHERE pass_type = 'feed';
CREATE UNIQUE INDEX radio_directory_pkey ON passes (single) WHERE pass_type = 'radio';
CREATE UNIQUE INDEX file_steps_fill_pkey ON passes (only_one) WHERE pass_type = 'fill';
ALTER TABLE file_step_versions ADD PRIMARY KEY (step);
CREATE INDEX sonic_analysis_acoustid_checked ON sonic_analysis (acoustid_checked_at DESC) WHERE (acoustid_checked_at IS NOT NULL);
CREATE INDEX sonic_analysis_acoustid_retry ON sonic_analysis (acoustid_retry_at) WHERE (acoustid_retry_at IS NOT NULL);
CREATE INDEX sonic_analysis_projection ON sonic_analysis USING gin (projection_bands);
CREATE INDEX sonic_analysis_answered ON sonic_analysis (file_id) WHERE (acoustid_outcome IS NOT NULL);
ALTER TABLE sonic_analysis ADD PRIMARY KEY (file_id);
CREATE INDEX song_beats_steady ON file_mix (file_id) INCLUDE (tempo_bpm) WHERE (((start_beat_ms IS NOT NULL) OR (end_beat_ms IS NOT NULL))) AND has_beats;
ALTER TABLE file_mix ADD PRIMARY KEY (file_id);
ALTER TABLE acoustid_answers ADD PRIMARY KEY (file_id);
ALTER TABLE acoustid_answers ADD UNIQUE (receipt);
ALTER TABLE acoustid_connection ADD PRIMARY KEY (id);
CREATE INDEX entity_progress_previous_reading ON account_items (previous_reading_file_id, entity_id) WHERE position_unit IS NOT NULL;
CREATE INDEX entity_progress_undo_group ON account_items (account_id, undo_root_id, undo_token) WHERE ((undo_token IS NOT NULL)) AND position_unit IS NOT NULL;
CREATE INDEX entity_progress_undo_expiry ON account_items (undo_expires_at) WHERE ((undo_expires_at IS NOT NULL)) AND position_unit IS NOT NULL;
CREATE INDEX entity_progress_previous_preferred ON account_items (previous_preferred_file_id, entity_id) WHERE position_unit IS NOT NULL;
CREATE INDEX entity_progress_undo_root ON account_items (undo_root_id) WHERE position_unit IS NOT NULL;
CREATE INDEX entity_progress_day ON account_items (account_id, EXTRACT(day FROM (last_played_at AT TIME ZONE 'UTC'::text)), EXTRACT(month FROM (last_played_at AT TIME ZONE 'UTC'::text)), last_played_at, entity_id) WHERE (((position_unit = 'ms'::text) AND (last_played_at IS NOT NULL))) AND position_unit IS NOT NULL;
CREATE INDEX entity_progress_recent ON account_items (account_id, updated_at DESC, entity_id DESC) WHERE position_unit IS NOT NULL;
CREATE INDEX entity_progress_listened ON account_items (account_id, last_played_at DESC, entity_id DESC) WHERE (((position_unit = 'ms'::text) AND (last_played_at IS NOT NULL))) AND position_unit IS NOT NULL;
CREATE INDEX entity_progress_watched ON account_items (account_id) WHERE (((NOT of_song) AND (finished OR ("position" > 0) OR (reading_progression > (0)::double precision)))) AND position_unit IS NOT NULL;
CREATE INDEX entity_progress_reading_file ON account_items (reading_file_id, entity_id) WHERE position_unit IS NOT NULL;
CREATE INDEX entity_progress_audiobook_chapter ON account_items (audiobook_chapter_id) WHERE position_unit IS NOT NULL;
CREATE INDEX entity_progress_previous_chapter ON account_items (previous_audiobook_chapter_id) WHERE position_unit IS NOT NULL;
CREATE INDEX entity_progress_shelf ON account_items (account_id, shelf_changed_at DESC, entity_id DESC) WHERE position_unit IS NOT NULL;
CREATE INDEX entity_progress_preferred_file ON account_items (preferred_file_id, entity_id) WHERE position_unit IS NOT NULL;
CREATE INDEX entity_progress_continue ON account_items (account_id, last_played_at DESC, entity_id) WHERE (((NOT continue_hidden) AND (NOT finished) AND (last_played_at IS NOT NULL))) AND position_unit IS NOT NULL;
CREATE INDEX entity_progress_entity ON account_items (entity_id, account_id) WHERE position_unit IS NOT NULL;
CREATE INDEX song_lyrics_choices_entity ON account_items (entity_id) WHERE shift_ms IS NOT NULL;
ALTER TABLE account_items ADD PRIMARY KEY (account_id, entity_id);
CREATE INDEX account_album_plays_album ON account_album_plays (album_id);
ALTER TABLE account_album_plays ADD PRIMARY KEY (account_id, album_id);
CREATE INDEX play_events_entity ON play_events (entity_id, account_id, started_at DESC);
CREATE INDEX play_events_account ON play_events (account_id, started_at DESC);
CREATE INDEX play_events_scrobble ON play_events (account_id, started_at) WHERE (completed AND (scrobbled_at IS NULL));
CREATE INDEX play_events_day ON play_events (account_id, EXTRACT(day FROM (started_at AT TIME ZONE 'UTC'::text)), EXTRACT(month FROM (started_at AT TIME ZONE 'UTC'::text)), started_at, entity_id);
CREATE INDEX play_events_lastfm ON play_events (account_id, started_at) WHERE (completed AND (lastfm_sent_at IS NULL));
ALTER TABLE play_events ADD PRIMARY KEY (id);
CREATE INDEX outside_listens_names ON outside_listens (account_id, title_key);
CREATE UNIQUE INDEX outside_listens_once ON outside_listens (account_id, started_at, artist_key, title_key);
CREATE INDEX outside_listens_recording ON outside_listens (account_id, recording) WHERE (recording IS NOT NULL);
CREATE INDEX outside_listens_account ON outside_listens (account_id, started_at DESC, id DESC);
ALTER TABLE outside_listens ADD PRIMARY KEY (id);
ALTER TABLE outside_seen ADD PRIMARY KEY (account_id);
ALTER TABLE account_imports ADD UNIQUE (id);
ALTER TABLE account_imports ADD PRIMARY KEY (account_id, source);
ALTER TABLE play_imports ADD PRIMARY KEY (account_id);
CREATE INDEX play_import_items_entity ON play_import_items (entity_id);
ALTER TABLE play_import_items ADD PRIMARY KEY (account_id, entity_id);
ALTER TABLE play_import_kinds ADD PRIMARY KEY (account_id, kind);
CREATE INDEX playback_sessions_entity ON playbacks (entity_id, file_id);
CREATE INDEX playback_sessions_video ON playbacks (video_stream_id, file_id);
CREATE INDEX playback_sessions_next ON playbacks (next_entity_id);
CREATE INDEX playback_sessions_expiry ON playbacks (expires_at);
CREATE INDEX playback_sessions_file ON playbacks (file_id, id);
CREATE INDEX playback_sessions_account ON playbacks (account_id, created_at DESC, id);
CREATE INDEX playback_sessions_audio ON playbacks (audio_stream_id, file_id);
CREATE INDEX playback_sessions_sign_in ON playbacks (account_session_id, account_id);
CREATE INDEX playback_sessions_subtitle ON playbacks (subtitle_stream_id, file_id);
ALTER TABLE playbacks ADD PRIMARY KEY (id);
ALTER TABLE playbacks ADD UNIQUE (ticket_hash);
CREATE INDEX cast_devices_address_idx ON cast_devices (address, port);
ALTER TABLE cast_devices ADD UNIQUE (device_key);
ALTER TABLE cast_devices ADD PRIMARY KEY (id);
CREATE INDEX cast_device_seen_device_idx ON cast_device_seen (device_id);
ALTER TABLE cast_device_seen ADD PRIMARY KEY (account_id, device_id);
CREATE INDEX cast_device_accounts_account_idx ON cast_device_accounts (account_id);
ALTER TABLE cast_device_accounts ADD PRIMARY KEY (device_id, account_id);
CREATE INDEX cast_playbacks_entity ON cast_playbacks (entity_id);
CREATE INDEX cast_playbacks_file ON cast_playbacks (file_id);
ALTER TABLE cast_playbacks ADD PRIMARY KEY (session_id);
CREATE INDEX rooms_host ON rooms (host_id);
CREATE INDEX rooms_entry ON rooms (entry_id);
ALTER TABLE rooms ADD UNIQUE (link_hash);
ALTER TABLE rooms ADD PRIMARY KEY (id);
CREATE INDEX room_items_entity ON room_items (entity_id);
ALTER TABLE room_items ADD PRIMARY KEY (id);
ALTER TABLE room_items ADD UNIQUE (room_id, id);
ALTER TABLE room_items ADD UNIQUE (room_id, "position") DEFERRABLE INITIALLY DEFERRED;
CREATE INDEX room_members_account ON room_members (account_id);
CREATE UNIQUE INDEX room_members_one_room ON room_members (account_id) WHERE (state = ANY (ARRAY['here'::text, 'away'::text, 'apart'::text]));
CREATE INDEX room_members_inviter ON room_members (invited_by);
ALTER TABLE room_members ADD PRIMARY KEY (room_id, account_id);
CREATE INDEX room_messages_room ON room_messages (room_id, id);
CREATE INDEX room_messages_account ON room_messages (account_id);
ALTER TABLE room_messages ADD PRIMARY KEY (id);
ALTER TABLE room_outputs ADD PRIMARY KEY (room_id, account_id, device_id);
CREATE UNIQUE INDEX lists_one_queue ON lists (account_id) WHERE ((type = 'queue'::text)) AND origin = 'saved';
CREATE INDEX lists_page_entity ON lists (queue_page_entity_id) WHERE origin = 'saved';
CREATE INDEX lists_page_library ON lists (queue_page_library_id) WHERE origin = 'saved';
CREATE INDEX lists_page_list ON lists (queue_page_list_id, account_id) WHERE origin = 'saved';
CREATE INDEX lists_current_item ON lists (current_item_id, id) WHERE origin = 'saved';
CREATE INDEX lists_music_seed ON lists (queue_music_seed_id) WHERE origin = 'saved';
CREATE UNIQUE INDEX lists_collection_key ON lists (collection_key) WHERE ((type = 'collection'::text)) AND origin = 'saved';
CREATE INDEX lists_account ON lists (account_id, type, id) WHERE origin = 'saved';
ALTER TABLE lists ADD UNIQUE (id, account_id);
ALTER TABLE lists ADD UNIQUE (id);
ALTER TABLE lists ADD UNIQUE (account_id, mix_key);
CREATE INDEX list_items_entity ON list_items (entity_id, list_id) WHERE origin = 'saved';
CREATE INDEX list_items_chapter ON list_items (bookmark_chapter_id) WHERE origin = 'saved';
CREATE INDEX list_items_bookmark_file ON list_items (bookmark_file_id) WHERE origin = 'saved';
CREATE INDEX smart_round_songs_song ON list_items (entity_id) WHERE origin = 'round';
CREATE INDEX music_mix_songs_song ON list_items (entity_id) WHERE origin = 'mix';
ALTER TABLE list_items ADD UNIQUE (id, list_id);
ALTER TABLE list_items ADD UNIQUE (list_id, original_position) DEFERRABLE;
ALTER TABLE list_items ADD UNIQUE (list_id, "position") DEFERRABLE;
ALTER TABLE list_items ADD UNIQUE (id);
ALTER TABLE list_items ADD UNIQUE (round_list_id, round, "round_position");
ALTER TABLE list_items ADD UNIQUE (account_id, mix_key, "mix_position");
CREATE INDEX list_members_account ON list_members (account_id);
ALTER TABLE list_members ADD PRIMARY KEY (list_id, account_id);
CREATE INDEX list_additions_entity ON list_additions (entity_id);
CREATE INDEX list_additions_account ON list_additions (account_id);
ALTER TABLE list_additions ADD PRIMARY KEY (list_id, entity_id);
ALTER TABLE list_links ADD UNIQUE (connection_id, remote_id);
ALTER TABLE list_links ADD UNIQUE (list_id);
ALTER TABLE list_links ADD PRIMARY KEY (id);
CREATE INDEX list_link_items_entity ON list_link_items (entity_id);
ALTER TABLE list_link_items ADD PRIMARY KEY (link_id, "position");
ALTER TABLE collection_orders ADD PRIMARY KEY (id);
ALTER TABLE collection_orders ADD UNIQUE (list_id, name);
ALTER TABLE collection_orders ADD UNIQUE (artist_key, title_key);
ALTER TABLE collection_orders ADD UNIQUE (musicbrainz_id);
CREATE INDEX list_order_items_record ON collection_slots (record) WHERE category = 'viewing';
ALTER TABLE collection_slots ADD UNIQUE (view_order_id, "position");
ALTER TABLE collection_slots ADD UNIQUE (collection_id, place);
CREATE INDEX music_collection_albums_album ON music_collection_albums (album_id);
CREATE INDEX music_collection_albums_place ON music_collection_albums (collection_id, place);
ALTER TABLE music_collection_albums ADD PRIMARY KEY (collection_id, album_id);
CREATE INDEX music_blends_asked_by ON music_blends (asked_by);
CREATE INDEX music_blends_asked ON music_blends (asked);
CREATE UNIQUE INDEX music_blends_pair ON music_blends (LEAST(asked_by, asked), GREATEST(asked_by, asked));
ALTER TABLE music_blends ADD PRIMARY KEY (id);
ALTER TABLE service_servers ADD PRIMARY KEY (id);
ALTER TABLE service_servers ADD UNIQUE (service, machine_id);
CREATE INDEX service_roots_path ON service_roots (library_path_id);
ALTER TABLE service_roots ADD PRIMARY KEY (server_id, remote_root, library_path_id);
CREATE INDEX service_connections_server ON service_connections (server_id);
ALTER TABLE service_connections ADD UNIQUE (account_id, service);
ALTER TABLE service_connections ADD PRIMARY KEY (id);
CREATE INDEX service_originals_server ON service_originals (server_id);
ALTER TABLE service_originals ADD PRIMARY KEY (account_id, server_id, remote_id);
CREATE INDEX radio_catalog_popular ON radio_catalog (clicks DESC, votes DESC, id) WHERE (working AND (same_as IS NULL));
CREATE INDEX radio_catalog_wanted ON radio_catalog (clicks DESC, id) WHERE https_wanted;
CREATE INDEX radio_catalog_asked ON radio_catalog (https_asked_at) WHERE (https_asked_at IS NOT NULL);
CREATE INDEX radio_catalog_same ON radio_catalog (same_as) WHERE (same_as IS NOT NULL);
CREATE INDEX radio_catalog_country ON radio_catalog (country, clicks DESC, votes DESC, id) WHERE (working AND (same_as IS NULL));
CREATE INDEX radio_catalog_search ON radio_catalog USING gin (search public.gin_trgm_ops) WHERE (working AND (same_as IS NULL));
ALTER TABLE radio_catalog ADD PRIMARY KEY (id);
ALTER TABLE radio_icons ADD PRIMARY KEY (homepage);
ALTER TABLE radio_names ADD PRIMARY KEY (station_id, name);
CREATE INDEX radio_plays_station ON radio_plays (station_id) WHERE (station_id IS NOT NULL);
CREATE INDEX radio_plays_recent ON radio_plays (account_id, played_at DESC);
ALTER TABLE radio_plays ADD PRIMARY KEY (account_id, stream_url);
ALTER TABLE radio_stations ADD UNIQUE (account_id, station_key);
ALTER TABLE radio_stations ADD UNIQUE (account_id, stream_url);
ALTER TABLE radio_stations ADD PRIMARY KEY (id);
CREATE INDEX podcast_feeds_due ON podcast_feeds (due_at);
ALTER TABLE podcast_feeds ADD PRIMARY KEY (feed_key);
CREATE INDEX podcast_episodes_words ON podcast_episodes USING gin ((((title || ' '::text) || summary)) public.gin_trgm_ops);
CREATE INDEX podcast_episodes_found ON podcast_episodes (feed_key, found_at) WHERE (found_at IS NOT NULL);
CREATE INDEX podcast_episodes_newest ON podcast_episodes (feed_key, published_at DESC NULLS LAST, id);
ALTER TABLE podcast_episodes ADD UNIQUE (feed_key, episode_key);
ALTER TABLE podcast_episodes ADD PRIMARY KEY (id);
CREATE INDEX podcast_state_listened ON podcast_state (account_id, last_played_at DESC) WHERE ((episode_key IS NOT NULL) AND (last_played_at IS NOT NULL));
CREATE INDEX podcast_state_undo_expiry ON podcast_state (undo_expires_at) WHERE (undo_expires_at IS NOT NULL);
CREATE INDEX podcast_state_undo_group ON podcast_state (account_id, feed_url, undo_token) WHERE (undo_token IS NOT NULL);
ALTER TABLE podcast_state ADD UNIQUE NULLS NOT DISTINCT (account_id, feed_url, episode_key);
CREATE INDEX task_runs_library ON task_runs (library_id, started_at DESC, id) WHERE record_type = 'task';
CREATE INDEX task_runs_task ON task_runs (task, started_at DESC, id) WHERE record_type = 'task';
CREATE INDEX task_runs_schedule ON task_runs (task, queued_at DESC) WHERE ((library_id IS NULL)) AND record_type = 'task';
CREATE UNIQUE INDEX backups_pkey ON task_runs (finished_at) WHERE record_type = 'backup';
ALTER TABLE task_runs ADD UNIQUE (job_key);
ALTER TABLE task_runs ADD UNIQUE (id);
ALTER TABLE unused_data ADD PRIMARY KEY (kind);
CREATE INDEX audit_log_time ON audit_log (created_at DESC, id);
CREATE INDEX audit_log_account ON audit_log (account_id, created_at DESC, id);
ALTER TABLE audit_log ADD PRIMARY KEY (id);
CREATE INDEX service_status_heartbeat ON service_status (last_heartbeat_at);
ALTER TABLE service_status ADD PRIMARY KEY (id);
ALTER TABLE server_history ADD PRIMARY KEY (step_minutes, at);
ALTER TABLE server_job_hours ADD PRIMARY KEY (hour, queue);
ALTER TABLE host_samples ADD PRIMARY KEY (voice, language, "character", model);
ALTER TABLE stream_limits ADD PRIMARY KEY (only_one);
ALTER TABLE network_ranges ADD PRIMARY KEY (kind, range);
ALTER TABLE server_addresses ADD PRIMARY KEY (url);
ALTER TABLE router_port ADD PRIMARY KEY (only_one);
ALTER TABLE server_certificates ADD PRIMARY KEY (source);
ALTER TABLE server_domain ADD PRIMARY KEY (only_one);
ALTER TABLE server_cloudflare ADD PRIMARY KEY (only_one);
ALTER TABLE server_dns_records ADD PRIMARY KEY (name, kind);
CREATE INDEX saved_list_entries ON list_items (list_id) INCLUDE (entity_id) WHERE origin = 'saved';
CREATE INDEX roles_sorted ON credit_totals (role, key, library_id) WHERE entry_type = 'person';
CREATE INDEX work_totals_read ON credit_totals (library_id, key) WHERE entry_type = 'work';
CREATE INDEX tempo_range ON file_mix ((round(tempo_bpm)::int), file_id) INCLUDE (tempo_bpm) WHERE has_beats AND (start_beat_ms IS NOT NULL OR end_beat_ms IS NOT NULL);
-- part references
ALTER TABLE account_sessions ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE app_passwords ADD FOREIGN KEY (session_id) REFERENCES account_sessions(id) ON DELETE CASCADE;
ALTER TABLE app_settings ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE device_abilities ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE library_access ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE library_access ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE config ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE libraries_config ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE libraries_config ADD FOREIGN KEY (library_path_id, library_id) REFERENCES library_paths(id, library_id) ON DELETE CASCADE;
ALTER TABLE revisions ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE usage_buckets ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE library_paths ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE library_files ADD FOREIGN KEY (library_path_id, library_id) REFERENCES library_paths(id, library_id) ON DELETE CASCADE;
ALTER TABLE library_files ADD FOREIGN KEY (primary_file_id, library_id) REFERENCES library_files(id, primary_scope) ON DELETE SET NULL (primary_file_id);
ALTER TABLE file_details ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE file_companions ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE file_stream_facts ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE file_streams ADD FOREIGN KEY (downloaded_by) REFERENCES accounts(id) ON DELETE SET NULL;
ALTER TABLE file_streams ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE file_tempo ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE segments ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE segments ADD FOREIGN KEY (episode_id) REFERENCES podcast_episodes(id) ON DELETE CASCADE;
ALTER TABLE file_operations ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE SET NULL;
ALTER TABLE file_operations ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE SET NULL;
ALTER TABLE file_operations ADD FOREIGN KEY (library_path_id) REFERENCES library_paths(id) ON DELETE CASCADE;
ALTER TABLE file_operations ADD FOREIGN KEY (removed_by) REFERENCES accounts(id) ON DELETE SET NULL;
ALTER TABLE entity_files ADD FOREIGN KEY (entity_id, library_id) REFERENCES entities(id, library_id) ON DELETE CASCADE;
ALTER TABLE entity_files ADD FOREIGN KEY (file_id, library_id) REFERENCES library_files(id, library_id) ON DELETE CASCADE;
ALTER TABLE scan_checkpoints ADD FOREIGN KEY (library_path_id) REFERENCES library_paths(id) ON DELETE CASCADE;
ALTER TABLE scan_missing ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE scan_missing ADD FOREIGN KEY (library_path_id) REFERENCES library_paths(id) ON DELETE CASCADE;
ALTER TABLE preview_names ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE trickplay_sets ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE entities ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE entities ADD FOREIGN KEY (parent_id, library_id, parent_kind) REFERENCES entities(id, library_id, kind) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED;
ALTER TABLE entity_specs ADD FOREIGN KEY (id, kind) REFERENCES entities(id, kind) ON DELETE CASCADE;
ALTER TABLE entity_specs ADD FOREIGN KEY (id, primary_artist_id) REFERENCES entities(id, parent_id) DEFERRABLE INITIALLY DEFERRED;
ALTER TABLE entity_specs ADD FOREIGN KEY (primary_artist_id) REFERENCES entity_specs(artist_ref) ON DELETE CASCADE;
ALTER TABLE entity_fields ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE entity_facets ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE entity_copies ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE entity_metadata ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE metadata_undo ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE SET NULL;
ALTER TABLE metadata_undo ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE metadata_undo ADD FOREIGN KEY (root_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE review_fixes ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE SET NULL;
ALTER TABLE review_fixes ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE review_fix_items ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE review_fix_items ADD FOREIGN KEY (fix_id) REFERENCES review_fixes(id) ON DELETE CASCADE;
ALTER TABLE explicit_songs ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE library_deltas ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE season_counts ADD FOREIGN KEY (season_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE video_embeddings ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE item_credits ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE item_credits ADD FOREIGN KEY (person_id) REFERENCES people(id) ON DELETE CASCADE;
ALTER TABLE item_credits ADD FOREIGN KEY (artist_id) REFERENCES entity_specs(artist_ref) ON DELETE CASCADE;
ALTER TABLE artist_credit_reads ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE artist_credits ADD FOREIGN KEY (record) REFERENCES artist_credit_reads(record) ON DELETE CASCADE;
ALTER TABLE credit_entries ADD FOREIGN KEY (album_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE credit_entries ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE credit_entries ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE credit_totals ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE credit_guests ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE music_contributors ADD FOREIGN KEY (artist_id) REFERENCES entity_specs(artist_ref) ON DELETE SET NULL;
ALTER TABLE music_contributors ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE music_works ADD FOREIGN KEY (entity_id) REFERENCES entity_specs(track_ref) ON DELETE CASCADE;
ALTER TABLE music_name_people ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE music_name_people ADD FOREIGN KEY (scope_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE music_cover_choices ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE music_places ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE music_labels ADD FOREIGN KEY (album_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE music_covers ADD FOREIGN KEY (track_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE album_editions ADD FOREIGN KEY (album_id) REFERENCES entity_specs(album_ref) ON DELETE CASCADE;
ALTER TABLE artist_releases ADD FOREIGN KEY (artist_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE song_joins ADD FOREIGN KEY (into_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE song_joins ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE song_lyrics ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE on_screen_files ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE on_screen_groups ADD FOREIGN KEY (file_id) REFERENCES on_screen_files(file_id) ON DELETE CASCADE;
ALTER TABLE on_screen_groups ADD FOREIGN KEY (person_id) REFERENCES people(id) ON DELETE SET NULL;
ALTER TABLE face_examples ADD FOREIGN KEY (person_id) REFERENCES people(id) ON DELETE CASCADE;
ALTER TABLE face_examples ADD FOREIGN KEY (series_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE face_examples ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE face_intervals ADD FOREIGN KEY (file_id) REFERENCES on_screen_files(file_id) ON DELETE CASCADE;
ALTER TABLE face_intervals ADD FOREIGN KEY (person_id) REFERENCES people(id) ON DELETE CASCADE;
ALTER TABLE face_intervals ADD FOREIGN KEY (file_id, observed_group) REFERENCES on_screen_groups(file_id, face_group) ON DELETE CASCADE;
ALTER TABLE work ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE work ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE work ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE file_steps ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE steps ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE steps ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE sonic_analysis ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE file_mix ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE acoustid_answers ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE account_items ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE account_items ADD FOREIGN KEY (audiobook_chapter_id) REFERENCES segments(chapter_ref) ON DELETE SET NULL;
ALTER TABLE account_items ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE account_items ADD FOREIGN KEY (preferred_file_id, entity_id) REFERENCES entity_files(file_id, entity_id) ON DELETE SET NULL (preferred_file_id);
ALTER TABLE account_items ADD FOREIGN KEY (previous_audiobook_chapter_id) REFERENCES segments(chapter_ref) ON DELETE SET NULL;
ALTER TABLE account_items ADD FOREIGN KEY (previous_preferred_file_id, entity_id) REFERENCES entity_files(file_id, entity_id) ON DELETE SET NULL (previous_preferred_file_id);
ALTER TABLE account_items ADD FOREIGN KEY (previous_reading_file_id, entity_id) REFERENCES entity_files(file_id, entity_id) ON DELETE SET NULL (previous_reading_file_id);
ALTER TABLE account_items ADD FOREIGN KEY (reading_file_id, entity_id) REFERENCES entity_files(file_id, entity_id) ON DELETE SET NULL (reading_file_id);
ALTER TABLE account_items ADD FOREIGN KEY (undo_root_id) REFERENCES entities(id) ON DELETE SET NULL;
ALTER TABLE account_album_plays ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE account_album_plays ADD FOREIGN KEY (album_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE play_events ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE play_events ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE outside_listens ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE outside_seen ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE account_imports ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE play_imports ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE play_import_items ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE play_import_items ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE play_import_kinds ADD FOREIGN KEY (account_id) REFERENCES play_imports(account_id) ON DELETE CASCADE;
ALTER TABLE playbacks ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE playbacks ADD FOREIGN KEY (account_session_id, account_id) REFERENCES account_sessions(id, account_id) ON DELETE CASCADE;
ALTER TABLE playbacks ADD FOREIGN KEY (audio_stream_id, file_id, audio_stream_kind) REFERENCES file_streams(id, file_id, kind) ON DELETE CASCADE;
ALTER TABLE playbacks ADD FOREIGN KEY (entity_id, file_id) REFERENCES entity_files(entity_id, file_id) ON DELETE CASCADE;
ALTER TABLE playbacks ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE playbacks ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE playbacks ADD FOREIGN KEY (next_entity_id) REFERENCES entities(id) ON DELETE SET NULL;
ALTER TABLE playbacks ADD FOREIGN KEY (subtitle_stream_id, file_id, subtitle_stream_kind) REFERENCES file_streams(id, file_id, kind) ON DELETE CASCADE;
ALTER TABLE playbacks ADD FOREIGN KEY (video_stream_id, file_id, video_stream_kind) REFERENCES file_streams(id, file_id, kind) ON DELETE CASCADE;
ALTER TABLE cast_device_seen ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE cast_device_seen ADD FOREIGN KEY (device_id) REFERENCES cast_devices(id) ON DELETE CASCADE;
ALTER TABLE cast_device_accounts ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE cast_device_accounts ADD FOREIGN KEY (device_id) REFERENCES cast_devices(id) ON DELETE CASCADE;
ALTER TABLE cast_playbacks ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE cast_playbacks ADD FOREIGN KEY (file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE cast_playbacks ADD FOREIGN KEY (session_id) REFERENCES account_sessions(id) ON DELETE CASCADE;
ALTER TABLE rooms ADD FOREIGN KEY (host_id) REFERENCES accounts(id) ON DELETE SET NULL;
ALTER TABLE rooms ADD FOREIGN KEY (id, entry_id) REFERENCES room_items(room_id, id) ON DELETE SET NULL (entry_id);
ALTER TABLE room_items ADD FOREIGN KEY (added_by) REFERENCES accounts(id) ON DELETE SET NULL;
ALTER TABLE room_items ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE room_items ADD FOREIGN KEY (room_id) REFERENCES rooms(id) ON DELETE CASCADE;
ALTER TABLE room_members ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE room_members ADD FOREIGN KEY (invited_by) REFERENCES accounts(id) ON DELETE SET NULL;
ALTER TABLE room_members ADD FOREIGN KEY (room_id) REFERENCES rooms(id) ON DELETE CASCADE;
ALTER TABLE room_messages ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE room_messages ADD FOREIGN KEY (room_id) REFERENCES rooms(id) ON DELETE CASCADE;
ALTER TABLE room_outputs ADD FOREIGN KEY (room_id, account_id) REFERENCES room_members(room_id, account_id) ON DELETE CASCADE;
ALTER TABLE lists ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE lists ADD FOREIGN KEY (current_item_id, id) REFERENCES list_items(id, list_id) ON DELETE SET NULL (current_item_id);
ALTER TABLE lists ADD FOREIGN KEY (queue_music_seed_id) REFERENCES entities(id) ON DELETE SET NULL;
ALTER TABLE lists ADD FOREIGN KEY (queue_page_entity_id) REFERENCES entities(id) ON DELETE SET NULL;
ALTER TABLE lists ADD FOREIGN KEY (queue_page_library_id) REFERENCES libraries(id) ON DELETE SET NULL;
ALTER TABLE lists ADD FOREIGN KEY (queue_page_list_id, account_id) REFERENCES lists(id, account_id) ON DELETE SET NULL (queue_page_list_id);
ALTER TABLE list_items ADD FOREIGN KEY (bookmark_chapter_id) REFERENCES segments(chapter_ref) ON DELETE CASCADE;
ALTER TABLE list_items ADD FOREIGN KEY (bookmark_file_id) REFERENCES library_files(id) ON DELETE CASCADE;
ALTER TABLE list_items ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE list_items ADD FOREIGN KEY (list_id) REFERENCES lists(id) ON DELETE CASCADE;
ALTER TABLE list_items ADD FOREIGN KEY (round_list_id) REFERENCES lists(round_ref) ON DELETE CASCADE;
ALTER TABLE list_items ADD FOREIGN KEY (account_id, mix_key) REFERENCES lists(account_id, mix_key) ON DELETE CASCADE;
ALTER TABLE list_members ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE list_members ADD FOREIGN KEY (list_id) REFERENCES lists(id) ON DELETE CASCADE;
ALTER TABLE list_additions ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE list_additions ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE list_additions ADD FOREIGN KEY (list_id) REFERENCES lists(id) ON DELETE CASCADE;
ALTER TABLE list_links ADD FOREIGN KEY (connection_id) REFERENCES service_connections(id) ON DELETE CASCADE;
ALTER TABLE list_links ADD FOREIGN KEY (list_id) REFERENCES lists(id) ON DELETE CASCADE;
ALTER TABLE list_link_items ADD FOREIGN KEY (entity_id) REFERENCES entities(id) ON DELETE SET NULL;
ALTER TABLE list_link_items ADD FOREIGN KEY (link_id) REFERENCES list_links(id) ON DELETE CASCADE;
ALTER TABLE collection_orders ADD FOREIGN KEY (list_id) REFERENCES lists(id) ON DELETE CASCADE;
ALTER TABLE collection_slots ADD FOREIGN KEY (view_order_id) REFERENCES collection_orders(viewing_ref) ON DELETE CASCADE;
ALTER TABLE collection_slots ADD FOREIGN KEY (collection_id) REFERENCES collection_orders(series_ref) ON DELETE CASCADE;
ALTER TABLE music_collection_albums ADD FOREIGN KEY (album_id) REFERENCES entities(id) ON DELETE CASCADE;
ALTER TABLE music_collection_albums ADD FOREIGN KEY (collection_id, place) REFERENCES collection_slots(collection_id, place) ON DELETE CASCADE;
ALTER TABLE music_blends ADD FOREIGN KEY (asked_by) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE music_blends ADD FOREIGN KEY (asked) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE service_roots ADD FOREIGN KEY (library_path_id) REFERENCES library_paths(id) ON DELETE CASCADE;
ALTER TABLE service_roots ADD FOREIGN KEY (server_id) REFERENCES service_servers(id) ON DELETE CASCADE;
ALTER TABLE service_connections ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE service_connections ADD FOREIGN KEY (server_id) REFERENCES service_servers(id) ON DELETE CASCADE;
ALTER TABLE service_originals ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE service_originals ADD FOREIGN KEY (server_id) REFERENCES service_servers(id) ON DELETE CASCADE;
ALTER TABLE radio_catalog ADD FOREIGN KEY (same_as) REFERENCES radio_catalog(id) ON DELETE SET NULL;
ALTER TABLE radio_plays ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE radio_plays ADD FOREIGN KEY (station_id) REFERENCES radio_stations(id) ON DELETE SET NULL;
ALTER TABLE radio_stations ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE podcast_episodes ADD FOREIGN KEY (feed_key) REFERENCES podcast_feeds(feed_key) ON DELETE CASCADE;
ALTER TABLE podcast_state ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE;
ALTER TABLE task_runs ADD FOREIGN KEY (library_id) REFERENCES libraries(id) ON DELETE CASCADE;
ALTER TABLE audit_log ADD FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE SET NULL;
-- part readers
CREATE VIEW heya_server.unlearned_songs AS
 SELECT DISTINCT l.account_id,
    i.entity_id
   FROM (heya_server.lists l
     JOIN heya_server.list_items i ON i.list_id = l.id AND i.origin = 'saved')
  WHERE l.origin = 'saved' AND (l.type = 'unlearned' OR (l.type = 'playlist' AND l.unlearned));
CREATE VIEW heya_server.tvdb_episodes AS
 SELECT t.id,
    COALESCE(t.tvdb_season, s.season_number) AS season,
    COALESCE(t.tvdb_number, t.episode_number) AS number
   FROM ((heya_server.entity_specs t
     JOIN heya_server.entities e ON ((e.id = t.id)))
     JOIN heya_server.entity_specs s ON ((s.id = e.parent_id))) WHERE t.kind = 'episode' AND s.kind = 'season';
CREATE VIEW heya_server.album_label_tags AS
 SELECT t.parent_id AS album_id,
    lower(btrim(d.value)) AS label,
    btrim(d.value) AS name,
    d.key,
    t.id AS track_id
   FROM ((heya_server.entities t
     JOIN heya_server.entity_files s ON ((s.entity_id = t.id)))
     JOIN heya_server.file_details d ON (((d.file_id = s.file_id) AND (d.ordinal = 0) AND (d.key = ANY (ARRAY['probe_music_tag_label'::text, 'probe_music_tag_publisher'::text])) AND (octet_length(d.value) <= 1000))))
  WHERE ((t.kind = 'track'::text) AND t.available AND (t.parent_id IS NOT NULL));
CREATE FUNCTION heya_server.age_allows_file(account uuid, file uuid) RETURNS boolean
    LANGUAGE plpgsql STABLE
    AS $_$
DECLARE
    ceiling smallint := age_ceiling(account);
    unrated smallint := age_unrated(account);
    root uuid;
    folder text;
    main uuid;
    found boolean;
    open boolean;
BEGIN
    IF ceiling = 32767 THEN
        RETURN true;
    END IF;
    SELECT library_path_id, path, coalesce(primary_file_id, id) INTO root, folder, main
    FROM library_files WHERE id = file;
    SELECT count(*) > 0, coalesce(bool_and(coalesce(e.min_age, unrated) <= ceiling), true)
    INTO found, open
    FROM entity_files l JOIN heya_server.entities e ON e.id = l.entity_id
    WHERE l.file_id IN (file, main);
    IF found THEN
        RETURN open;
    END IF;
    WHILE folder LIKE '%/%' LOOP
        folder := regexp_replace(folder, '/[^/]*$', '');
        SELECT count(*) > 0, coalesce(bool_and(coalesce(e.min_age, unrated) <= ceiling), true)
        INTO found, open
        FROM library_files f
        JOIN entity_files l ON l.file_id = f.id
        JOIN heya_server.entities e ON e.id = l.entity_id
        WHERE f.library_path_id = root AND f.class = 'primary'
          AND f.path >= folder || '/' AND f.path < folder || '0';
        IF found THEN
            RETURN open;
        END IF;
    END LOOP;
    -- Nothing says what it belongs to.
    RETURN unrated = 0;
END $_$;
CREATE FUNCTION heya_server.age_ceiling(account uuid) RETURNS smallint
    LANGUAGE sql STABLE
    AS $$
    -- No such account sees nothing.
    SELECT coalesce((SELECT coalesce(max_age, 32767) FROM accounts WHERE id = account), -1)::smallint
$$;
CREATE FUNCTION heya_server.age_unrated(account uuid) RETURNS smallint
    LANGUAGE sql STABLE
    AS $$
    SELECT (CASE WHEN (SELECT max_age IS NULL OR show_unrated FROM accounts WHERE id = account)
                 THEN 0 ELSE 32767 END)::smallint
$$;
CREATE FUNCTION heya_server.heya_genre(value text) RETURNS text
    LANGUAGE sql STABLE PARALLEL SAFE
    RETURN COALESCE((SELECT g.name FROM heya_server.genres g WHERE (g.key = heya_server.heya_genre_key(heya_genre.value))), value);
CREATE FUNCTION heya_server.heya_genre_parts(value text) RETURNS text[]
    LANGUAGE sql STABLE PARALLEL SAFE
    RETURN (WITH piece AS (SELECT btrim(x.p, E' \t\r\n"“”„«»'::text) AS name, x.n FROM regexp_split_to_table(heya_genre_parts.value, '[;#|]'::text) WITH ORDINALITY x(p, n)), under AS (SELECT btrim(y.s, E' \t\r\n"“”„«»'::text) AS name, piece.n, y.m FROM (piece CROSS JOIN LATERAL unnest(CASE WHEN ((strpos(piece.name, '_'::text) > 0) AND (SELECT ((count(g.key) > 0) AND ((count(*) - count(g.key)) <= 1)) FROM ((SELECT DISTINCT heya_server.heya_genre_key(u.u) AS key FROM unnest(string_to_array(piece.name, '_'::text)) u(u)) asked LEFT JOIN heya_server.genres g ON ((g.key = asked.key))) WHERE (asked.key <> ''::text))) THEN string_to_array(piece.name, '_'::text) ELSE ARRAY[piece.name] END) WITH ORDINALITY y(s, m))), part AS (SELECT btrim(y.s, E' \t\r\n"“”„«»'::text) AS name, under.n, under.m, y.o FROM (under CROSS JOIN LATERAL unnest(CASE WHEN ((under.name ~* '(https?:|www\.)'::text) OR (under.name ~ '\d\d:\d\d'::text) OR (EXISTS (SELECT FROM heya_server.genres g WHERE (g.key = heya_server.heya_genre_key(under.name))))) THEN ARRAY[under.name] ELSE string_to_array(under.name, '/'::text) END) WITH ORDINALITY y(s, o))), kept AS (SELECT DISTINCT ON ((heya_server.heya_genre_key(part.name))) part.name, part.n, part.m, part.o FROM part WHERE ((heya_server.heya_genre_key(part.name) <> ''::text) AND (part.name !~ '^\d+$'::text) AND (part.name !~ '\d\d:\d\d'::text) AND (part.name !~* '(https?:|www\.|\.(com|net|org|info|de|ru)\M)'::text) AND ((length(part.name) <= 40) OR (EXISTS (SELECT FROM heya_server.genres g WHERE (g.key = heya_server.heya_genre_key(g.name)))))) ORDER BY (heya_server.heya_genre_key(part.name)), part.n, part.m, part.o) SELECT COALESCE((SELECT array_agg(first.name ORDER BY first.n, first.m, first.o) AS array_agg FROM (SELECT kept.name, kept.n, kept.m, kept.o FROM kept ORDER BY kept.n, kept.m, kept.o LIMIT 20) first), '{}'::text[]) AS "coalesce");
CREATE FUNCTION heya_server.podcast_ceiling(account uuid) RETURNS integer
    LANGUAGE sql STABLE PARALLEL SAFE
    AS $$
    SELECT CASE WHEN a.max_age IS NULL THEN 2 WHEN a.show_unrated THEN 1 ELSE 0 END
    FROM accounts a WHERE a.id = account
$$;
CREATE FUNCTION heya_server.profile_list_sections(type text) RETURNS text[]
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT CASE type
        WHEN 'saved' THEN ARRAY['saved']
        WHEN 'loved' THEN ARRAY['loved', 'loved_albums', 'loved_artists']
        WHEN 'liked' THEN ARRAY['reactions']
        WHEN 'disliked' THEN ARRAY['reactions']
        WHEN 'unlearned' THEN ARRAY['unlearned']
        WHEN 'playlist' THEN ARRAY['playlists']
        WHEN 'list' THEN ARRAY['lists']
        WHEN 'bookmarks' THEN ARRAY['book_bookmarks', 'audio_bookmarks']
        WHEN 'queue' THEN ARRAY['queue']
        ELSE ARRAY[]::text[]
    END
$$;
CREATE FUNCTION heya_server.rating_age(of_country text, of_kind text, of_rating text) RETURNS smallint
    LANGUAGE sql STABLE
    AS $$
    SELECT coalesce(
        (SELECT age FROM rating_ages
         WHERE country = of_country AND kind = of_kind AND rating = of_rating),
        (SELECT CASE WHEN count(*) = 1 AND max(n[1]::int) <= 21 THEN max(n[1]::int)::smallint END
         FROM regexp_matches(of_rating, '[0-9]+', 'g') n))
$$;
CREATE FUNCTION heya_server.title_age(title uuid, title_kind text) RETURNS smallint
    LANGUAGE sql STABLE
    AS $$
    WITH chosen AS (
        SELECT coalesce((SELECT value FROM config
                         WHERE account_id IS NULL AND key = 'rating_country'), 'US') AS country
    ), manual AS (
        SELECT value FROM entity_fields WHERE field_type = 'edit' AND entity_id = title AND key = 'content_rating'
    ), known AS (
        SELECT r.country, rating_age(r.country, title_kind, r.rating) AS age
        FROM (SELECT 'US' AS country, value AS rating FROM entity_fields
              WHERE field_type = 'detail' AND entity_id = title AND key = 'content_rating'
              UNION ALL
              SELECT split_part(value, ':', 1), substr(value, 4) FROM entity_fields
              WHERE field_type = 'detail' AND entity_id = title AND key = 'certification') r
    )
    SELECT CASE WHEN EXISTS (SELECT FROM manual) THEN
        -- A hand edit names no country: the chosen one, then the US.
        (SELECT coalesce(rating_age((SELECT country FROM chosen), title_kind, value),
                         rating_age('US', title_kind, value)) FROM manual)
    ELSE coalesce(
        (SELECT max(age) FROM known WHERE country = (SELECT country FROM chosen)),
        (SELECT max(age) FROM known))
    END
$$;
CREATE FUNCTION heya_server.unlearned_albums(account uuid) RETURNS SETOF uuid
    LANGUAGE sql STABLE
    AS $$
    SELECT DISTINCT t.parent_id FROM unlearned_songs u JOIN entities t ON t.id = u.entity_id
    WHERE u.account_id = account AND t.parent_id IS NOT NULL AND NOT EXISTS (
        SELECT FROM entities o
        JOIN account_items p ON p.position_unit IS NOT NULL AND p.entity_id = o.id AND p.account_id = account AND p.play_count > 0
        WHERE o.parent_id = t.parent_id AND o.kind = 'track' AND o.id NOT IN (
            SELECT entity_id FROM unlearned_songs WHERE account_id = account))
$$;
-- part vectors
DO $$ BEGIN IF EXISTS (SELECT FROM pg_extension WHERE extname = 'vector') THEN
CREATE INDEX sonic_analysis_neighbors ON sonic_analysis USING hnsw (((embedding)::public.halfvec(1280)) public.halfvec_cosine_ops) WHERE ((embedding IS NOT NULL) AND (cardinality(embedding) = 1280));
CREATE INDEX sonic_analysis_sound ON sonic_analysis USING hnsw (((clap_embedding)::public.halfvec(512)) public.halfvec_cosine_ops) WHERE (clap_embedding IS NOT NULL);
END IF; END $$;

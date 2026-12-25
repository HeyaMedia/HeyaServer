-- Connections of accounts to outside services, and the links of lists to lists
-- there. The ListenBrainz links are copied here with their songs and names.
-- `playlist_links` stays until a later migration, so that an older server can
-- still run beside this one and going back stays possible.

-- A server at home that an administrator allowed.
CREATE TABLE service_servers (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    service text NOT NULL CHECK (service IN ('plex')),
    url text NOT NULL CHECK (octet_length(url) BETWEEN 1 AND 2048),
    machine_id text NOT NULL CHECK (octet_length(machine_id) BETWEEN 1 AND 160),
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 160),
    UNIQUE (service, machine_id)
);

-- How such a server names a folder of a library here.
CREATE TABLE service_roots (
    server_id uuid NOT NULL REFERENCES service_servers(id) ON DELETE CASCADE,
    remote_root text NOT NULL CHECK (octet_length(remote_root) BETWEEN 1 AND 2500),
    library_path_id uuid NOT NULL REFERENCES library_paths(id) ON DELETE CASCADE,
    -- Entries that agreed. 0 for a folder that an administrator entered.
    agreed integer NOT NULL DEFAULT 0 CHECK (agreed >= 0),
    by_hand boolean NOT NULL DEFAULT false,
    example_remote text,
    example_local text,
    PRIMARY KEY (server_id, remote_root, library_path_id)
);
CREATE INDEX service_roots_path ON service_roots (library_path_id);

CREATE TABLE service_connections (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    service text NOT NULL CHECK (service IN ('plex', 'listenbrainz')),
    server_id uuid REFERENCES service_servers(id) ON DELETE CASCADE,
    remote_user text,
    remote_name text,
    -- Sealed, bound to this row. ListenBrainz keeps its token in config.
    secret text,
    secret_scheme text,
    connected_at timestamptz NOT NULL DEFAULT now(),
    checked_at timestamptz,
    error text,
    UNIQUE (account_id, service),
    CHECK ((secret IS NULL) = (secret_scheme IS NULL)),
    CHECK ((server_id IS NOT NULL) = (service = 'plex'))
);
CREATE INDEX service_connections_server ON service_connections (server_id);

CREATE TABLE list_links (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    list_id uuid NOT NULL UNIQUE REFERENCES lists(id) ON DELETE CASCADE,
    connection_id uuid NOT NULL REFERENCES service_connections(id) ON DELETE CASCADE,
    remote_id text NOT NULL CHECK (octet_length(remote_id) BETWEEN 1 AND 160),
    direction text NOT NULL CHECK (direction IN ('in', 'out', 'both')),
    -- Made by the service or by rules there. It only comes in.
    generated boolean NOT NULL DEFAULT false,
    -- The kind of a generated ListenBrainz playlist, so that a new edition
    -- replaces the old.
    series text,
    remote_name text NOT NULL DEFAULT '',
    -- Name and description as of the last successful run.
    agreed_name text NOT NULL DEFAULT '',
    agreed_description text NOT NULL DEFAULT '',
    remote_changed_at timestamptz,
    synced_at timestamptz,
    attempted_at timestamptz,
    error text,
    -- A run that waits for a person, and what that person was shown.
    waiting text CHECK (waiting IN ('large_removal', 'empty_answer')),
    waiting_token uuid,
    waiting_added integer,
    waiting_removed integer,
    CHECK ((waiting IS NULL) = (waiting_token IS NULL)),
    UNIQUE (connection_id, remote_id),
    CHECK (NOT generated OR direction = 'in')
);

-- The last agreed state of a link, entries that are missing here included.
CREATE TABLE list_link_items (
    link_id uuid NOT NULL REFERENCES list_links(id) ON DELETE CASCADE,
    position integer NOT NULL CHECK (position >= 0),
    -- The title there, and the entry in the list there. Null for a song that
    -- only exists here.
    remote_item text,
    remote_entry text,
    -- The title here. Not the list entry: a run writes those anew. A found
    -- row whose title was deleted has none and counts as missing, never as
    -- removed by the person.
    entity_id uuid REFERENCES entities(id) ON DELETE SET NULL,
    kind text CHECK (kind IN ('track', 'movie', 'episode')),
    title text NOT NULL DEFAULT '',
    artist text NOT NULL DEFAULT '',
    album text NOT NULL DEFAULT '',
    season_number integer,
    episode_number integer,
    duration_ms bigint CHECK (duration_ms >= 0),
    path text,
    size_bytes bigint CHECK (size_bytes >= 0),
    mbid uuid,
    imdb text,
    tmdb text,
    tvdb text,
    state text NOT NULL CHECK (state IN
        ('found', 'unsure', 'missing', 'removed_here', 'left_out', 'added_here')),
    proof text CHECK (proof IN ('path', 'id', 'text', 'hand')),
    PRIMARY KEY (link_id, position)
);
CREATE INDEX list_link_items_entity ON list_link_items (entity_id);

-- Move the ListenBrainz links. Two lists of one account that point at one
-- remote playlist keep only the link that synced last.
INSERT INTO service_connections (account_id, service, remote_user, remote_name)
SELECT DISTINCT l.account_id, 'listenbrainz', c.value, c.value
FROM playlist_links k
JOIN lists l ON l.id = k.list_id
LEFT JOIN config c ON c.account_id = l.account_id AND c.key = 'listenbrainz_user';

INSERT INTO list_links (list_id, connection_id, remote_id, direction, generated, series,
    remote_name, agreed_name, agreed_description, synced_at, attempted_at, error)
SELECT DISTINCT ON (s.id, k.remote_id) k.list_id, s.id, k.remote_id::text,
    CASE WHEN k.follow THEN 'in' ELSE 'both' END,
    k.follow AND k.series IS NOT NULL, k.series,
    coalesce(k.state->>'name', ''), coalesce(k.state->>'name', ''),
    coalesce(k.state->>'description', ''), k.synced_at, k.attempted_at, k.error
FROM playlist_links k
JOIN lists l ON l.id = k.list_id
JOIN service_connections s ON s.account_id = l.account_id AND s.service = 'listenbrainz'
ORDER BY s.id, k.remote_id, k.synced_at DESC NULLS LAST, k.list_id;

INSERT INTO list_link_items (link_id, position, remote_item, entity_id, kind, title, artist,
    mbid, state, proof)
SELECT n.id, (t.ordinality - 1)::int, r.remote, e.id, 'track',
    coalesce(m.value->>'title', ''), coalesce(m.value->>'artist', ''), r.remote::uuid,
    CASE WHEN e.id IS NULL THEN 'missing'
         WHEN (t.slot->>'added')::boolean THEN 'added_here'
         ELSE 'found' END,
    CASE WHEN e.id IS NOT NULL AND r.remote IS NOT NULL THEN 'id' END
FROM playlist_links k
JOIN list_links n ON n.list_id = k.list_id
CROSS JOIN LATERAL jsonb_array_elements(
    CASE WHEN jsonb_typeof(k.state->'slots') = 'array' THEN k.state->'slots' ELSE '[]' END)
    WITH ORDINALITY AS t(slot, ordinality)
CROSS JOIN LATERAL (SELECT CASE WHEN t.slot->>'key' NOT LIKE 'local:%'
    THEN t.slot->>'key' END AS remote) r
LEFT JOIN entities e ON e.id = (t.slot->>'id')::uuid
LEFT JOIN LATERAL (SELECT x.value FROM jsonb_array_elements(
    CASE WHEN jsonb_typeof(k.state->'missing') = 'array' THEN k.state->'missing' ELSE '[]' END) x
    WHERE x.value->>'recording_mbid' = r.remote LIMIT 1) m ON true
WHERE r.remote IS NOT NULL OR e.id IS NOT NULL;

-- A change of a link moves the "playlists" mark of its account, as it did for
-- `playlist_links`. After the move above, so that the move itself counts for
-- nothing. Connections are in no part of the profile.
DO $$
DECLARE
    mapping text := 'SELECT l.account_id, s.section FROM moved m JOIN lists l ON l.id = m.list_id
        CROSS JOIN LATERAL unnest(profile_list_sections(l.type)) s(section)';
    -- What a run stamps without a change for the client.
    ignored text := '{synced_at,attempted_at,remote_changed_at}';
BEGIN
    EXECUTE format(
        'CREATE TRIGGER profile_added AFTER INSERT ON list_links REFERENCING NEW TABLE AS after_rows
         FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(%L, %L)', mapping, ignored);
    EXECUTE format(
        'CREATE TRIGGER profile_updated AFTER UPDATE ON list_links
         REFERENCING OLD TABLE AS before_rows NEW TABLE AS after_rows
         FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(%L, %L)', mapping, ignored);
    EXECUTE format(
        'CREATE TRIGGER profile_removed AFTER DELETE ON list_links
         REFERENCING OLD TABLE AS before_rows
         FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(%L, %L)', mapping, ignored);
END $$;

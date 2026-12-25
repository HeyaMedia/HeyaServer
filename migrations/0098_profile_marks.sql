-- One counter for each part of an account's profile, so that other devices
-- hear what to read again. The database counts, so that no writer can forget:
-- the client API, the Jellyfin and Subsonic APIs, scrobbles and the server.
CREATE TABLE profile_marks (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    section text NOT NULL CHECK (section IN (
        'preferences', 'saved', 'loved', 'loved_albums', 'loved_artists', 'reactions',
        'playlists', 'lists', 'book_bookmarks', 'audio_bookmarks', 'subscriptions',
        'queue', 'progress', 'history', 'podcasts', 'radio'
    )),
    -- Only grows. Nothing deletes a row but the end of its account.
    revision bigint NOT NULL DEFAULT 1,
    PRIMARY KEY (account_id, section)
);

-- What a transaction has changed, until it commits. Insert only, so that a
-- long import holds no counter that a playback report waits for.
CREATE TABLE profile_pending (
    tx xid8 NOT NULL DEFAULT pg_current_xact_id(),
    account_id uuid NOT NULL,
    section text NOT NULL
);
CREATE INDEX profile_pending_tx ON profile_pending (tx);

-- Count everything that this transaction changed, once, as it commits. All
-- rows are taken in one order, so that two commits cannot deadlock.
CREATE FUNCTION profile_count() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    WITH done AS (
        DELETE FROM profile_pending WHERE tx = pg_current_xact_id() RETURNING account_id, section
    )
    INSERT INTO profile_marks (account_id, section)
    SELECT DISTINCT d.account_id, d.section FROM done d JOIN accounts a ON a.id = d.account_id
    ORDER BY 1, 2
    ON CONFLICT (account_id, section) DO UPDATE SET revision = profile_marks.revision + 1;
    RETURN NULL;
END $$;

-- The first row of a transaction does the work; the others find nothing left.
CREATE CONSTRAINT TRIGGER profile_counted AFTER INSERT ON profile_pending
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION profile_count();

-- After a statement: the first argument selects (account_id, section) from
-- `moved`, the rows that the statement wrote. An update counts only rows that
-- differ in more than the columns of the second argument.
CREATE FUNCTION profile_changed() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    moved text;
BEGIN
    moved := CASE TG_OP
        WHEN 'INSERT' THEN 'SELECT * FROM after_rows'
        WHEN 'DELETE' THEN 'SELECT * FROM before_rows'
        ELSE format(
            'SELECT (jsonb_populate_record(NULL::%1$s, row)).* FROM (
                 SELECT to_jsonb(a) - $1 AS row FROM after_rows a
                 EXCEPT SELECT to_jsonb(b) - $1 FROM before_rows b) x', TG_RELID::regclass)
    END;
    EXECUTE format(
        'INSERT INTO profile_pending (account_id, section)
         WITH moved AS (%s)
         SELECT DISTINCT account_id, section FROM (%s) m WHERE account_id IS NOT NULL',
        moved, TG_ARGV[0])
    USING TG_ARGV[1]::text[];
    RETURN NULL;
END $$;

CREATE FUNCTION profile_list_sections(type text) RETURNS text[] LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE type
        WHEN 'saved' THEN ARRAY['saved']
        WHEN 'loved' THEN ARRAY['loved', 'loved_albums', 'loved_artists']
        WHEN 'liked' THEN ARRAY['reactions']
        WHEN 'disliked' THEN ARRAY['reactions']
        WHEN 'playlist' THEN ARRAY['playlists']
        WHEN 'list' THEN ARRAY['lists']
        WHEN 'bookmarks' THEN ARRAY['book_bookmarks', 'audio_bookmarks']
        WHEN 'queue' THEN ARRAY['queue']
        ELSE ARRAY[]::text[]
    END
$$;

DO $migration$
DECLARE
    watched record;
BEGIN
    FOR watched IN SELECT * FROM (VALUES
        ('lists',
         'SELECT m.account_id, s.section FROM moved m
          CROSS JOIN LATERAL unnest(profile_list_sections(m.type)) s(section)',
         -- The stamp alone counts: choosing a song again moves the queue's place.
         '{}'),
        -- A loved item counts for its own kind; an item that is gone for all.
        ('list_items',
         'SELECT l.account_id, s.section FROM moved m JOIN lists l ON l.id = m.list_id
          CROSS JOIN LATERAL unnest(coalesce(
              (SELECT ARRAY[CASE e.kind WHEN ''album'' THEN ''loved_albums''
                       WHEN ''artist'' THEN ''loved_artists'' ELSE ''loved'' END]
               FROM entities e WHERE e.id = m.entity_id AND l.type = ''loved''),
              profile_list_sections(l.type))) s(section)',
         '{}'),
        ('list_orders',
         'SELECT l.account_id, s.section FROM moved m JOIN lists l ON l.id = m.list_id
          CROSS JOIN LATERAL unnest(profile_list_sections(l.type)) s(section)',
         '{}'),
        ('playlist_links',
         'SELECT l.account_id, s.section FROM moved m JOIN lists l ON l.id = m.list_id
          CROSS JOIN LATERAL unnest(profile_list_sections(l.type)) s(section)',
         '{synced_at,attempted_at}'),
        -- Rows without an account are settings of the server.
        ('config', 'SELECT account_id, ''preferences'' AS section FROM moved', '{updated_at}'),
        ('podcast_state',
         'SELECT account_id, CASE WHEN episode_key IS NULL THEN ''subscriptions''
              ELSE ''podcasts'' END AS section FROM moved',
         '{updated_at,undo_token,undo_expires_at,undo_total,previous_position_ms,previous_played,previous_updated_at,previous_last_played_at}'),
        ('radio_stations', 'SELECT account_id, ''radio'' AS section FROM moved', '{}'),
        ('entity_progress', 'SELECT account_id, ''progress'' AS section FROM moved', '{updated_at}'),
        ('play_events', 'SELECT account_id, ''history'' AS section FROM moved', '{playback_id}')
    ) AS w(relation, mapping, ignored)
    LOOP
        EXECUTE format(
            'CREATE TRIGGER profile_added AFTER INSERT ON %I REFERENCING NEW TABLE AS after_rows
             FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(%L, %L)',
            watched.relation, watched.mapping, watched.ignored);
        EXECUTE format(
            'CREATE TRIGGER profile_updated AFTER UPDATE ON %I
             REFERENCING OLD TABLE AS before_rows NEW TABLE AS after_rows
             FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(%L, %L)',
            watched.relation, watched.mapping, watched.ignored);
        EXECUTE format(
            'CREATE TRIGGER profile_removed AFTER DELETE ON %I REFERENCING OLD TABLE AS before_rows
             FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(%L, %L)',
            watched.relation, watched.mapping, watched.ignored);
    END LOOP;
END $migration$;

-- A title whose age changes can open or close it for an account with a limit:
-- every part with titles counts for those accounts, and for no other. The
-- change stamp of the title stays, so that nothing else reads it again.
CREATE OR REPLACE FUNCTION set_title_ages(titles uuid[]) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    moved bigint;
    total bigint := 0;
BEGIN
    UPDATE entities e SET min_age = t.age
    FROM (SELECT id, title_age(id, kind) AS age FROM entities
          WHERE id = ANY(titles) AND kind IN ('movie','series')) t
    WHERE e.id = t.id AND e.min_age IS DISTINCT FROM t.age;
    GET DIAGNOSTICS moved = ROW_COUNT;
    total := total + moved;
    UPDATE entities s SET min_age = t.min_age FROM entities t
    WHERE s.parent_id = ANY(titles) AND t.id = s.parent_id AND t.kind = 'series'
      AND s.kind IN ('season','episode') AND s.min_age IS DISTINCT FROM t.min_age;
    GET DIAGNOSTICS moved = ROW_COUNT;
    total := total + moved;
    UPDATE entities x SET min_age = s.min_age FROM entities s
    WHERE s.parent_id = ANY(titles) AND s.kind = 'season' AND x.parent_id = s.id
      AND x.kind = 'episode' AND x.min_age IS DISTINCT FROM s.min_age;
    GET DIAGNOSTICS moved = ROW_COUNT;
    total := total + moved;
    IF total > 0 THEN
        INSERT INTO profile_pending (account_id, section)
        SELECT a.id, part FROM accounts a
        CROSS JOIN unnest(ARRAY['saved', 'loved', 'loved_albums', 'loved_artists', 'reactions',
            'playlists', 'lists', 'book_bookmarks', 'audio_bookmarks', 'queue', 'progress',
            'history']) part
        WHERE a.max_age IS NOT NULL;
    END IF;
END $$;

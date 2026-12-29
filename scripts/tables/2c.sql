-- 2C. Deferred profile revisions, progress and album plays.

-- After a statement: the first argument selects (account_id, section) from
-- `moved`, the rows that the statement wrote. An update counts only rows that
-- differ in more than the columns of the second argument. Keep both sides of
-- a change so that clearing progress while retaining lyrics counts too.
-- Each projection keeps the row key.
CREATE FUNCTION heya_server.profile_changed() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
DECLARE
    moved text;
BEGIN
    moved := CASE TG_OP
        WHEN 'INSERT' THEN 'SELECT * FROM after_rows'
        WHEN 'DELETE' THEN 'SELECT * FROM before_rows'
        ELSE format(
            'SELECT (jsonb_populate_record(NULL::%1$s, row)).* FROM (
                 SELECT row FROM (
                     SELECT to_jsonb(a) - $1 AS row FROM after_rows a
                     UNION ALL SELECT to_jsonb(b) - $1 FROM before_rows b
                 ) versions GROUP BY row HAVING count(*) = 1) x', TG_RELID::regclass)
    END;
    EXECUTE format(
        'INSERT INTO profile_pending (account_id, section)
         WITH moved AS (%s)
         SELECT DISTINCT account_id, section FROM (%s) m WHERE account_id IS NOT NULL',
        moved, TG_ARGV[0])
    USING TG_ARGV[1]::text[];
    RETURN NULL;
END $$;

DO $migration$
DECLARE
    watched record;
BEGIN
    FOR watched IN SELECT * FROM (VALUES
        ('lists',
         'SELECT m.account_id, s.section FROM moved m
          CROSS JOIN LATERAL unnest(profile_list_sections(m.type)) s(section) WHERE m.origin = ''saved''',
         -- The stamp alone counts: choosing a song again moves the queue's place.
         '{round,round_rules,until,round_ref}'),
        -- A loved item counts for its own kind; an item that is gone for all.
        ('list_items',
         'SELECT l.account_id, s.section FROM moved m JOIN lists l ON l.id = m.list_id AND l.origin = ''saved''
          CROSS JOIN LATERAL unnest(coalesce(
              (SELECT ARRAY[CASE e.kind WHEN ''album'' THEN ''loved_albums''
                       WHEN ''artist'' THEN ''loved_artists'' ELSE ''loved'' END]
               FROM entities e WHERE e.id = m.entity_id AND l.type = ''loved''),
              profile_list_sections(l.type))) s(section) WHERE m.origin = ''saved''',
         '{}'),
        ('collection_orders',
         'SELECT l.account_id, s.section FROM moved m JOIN lists l ON l.id = m.list_id AND l.origin = ''saved''
          CROSS JOIN LATERAL unnest(profile_list_sections(l.type)) s(section) WHERE m.category = ''viewing''',
         '{}'),
        ('list_links',
         'SELECT l.account_id, s.section FROM moved m JOIN lists l ON l.id = m.list_id AND l.origin = ''saved''
          CROSS JOIN LATERAL unnest(profile_list_sections(l.type)) s(section)',
         '{synced_at,attempted_at,remote_changed_at,plan,started_at}'),
        -- Rows without an account are settings of the server.
        ('config', 'SELECT account_id, ''preferences'' AS section FROM moved', '{updated_at}'),
        ('podcast_state',
         'SELECT account_id, CASE WHEN episode_key IS NULL THEN ''subscriptions''
              ELSE ''podcasts'' END AS section FROM moved',
         '{updated_at,undo_token,undo_expires_at,undo_total,previous_position_ms,previous_played,previous_updated_at,previous_last_played_at}'),
        ('radio_stations', 'SELECT account_id, ''radio'' AS section FROM moved', '{}'),
        ('account_items', 'SELECT account_id, ''progress'' AS section FROM moved
          WHERE position_unit IS NOT NULL', '{updated_at,chosen,hidden,shift_ms}'),
        ('outside_listens', 'SELECT account_id, ''history'' AS section FROM moved', '{}'),
        ('play_events', 'SELECT account_id, ''history'' AS section FROM moved', '{playback_id}')
    ) AS w(relation, mapping, ignored)
    LOOP
        EXECUTE format(
            'CREATE TRIGGER profile_added AFTER INSERT ON heya_server.%I REFERENCING NEW TABLE AS after_rows
             FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(%L, %L)',
            watched.relation, watched.mapping, watched.ignored);
        EXECUTE format(
            'CREATE TRIGGER profile_updated AFTER UPDATE ON heya_server.%I
             REFERENCING OLD TABLE AS before_rows NEW TABLE AS after_rows
             FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(%L, %L)',
            watched.relation, watched.mapping, watched.ignored);
        EXECUTE format(
            'CREATE TRIGGER profile_removed AFTER DELETE ON heya_server.%I REFERENCING OLD TABLE AS before_rows
             FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(%L, %L)',
            watched.relation, watched.mapping, watched.ignored);
    END LOOP;
END $migration$;

CREATE FUNCTION heya_server.progress_of_song() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    -- A choice can exist before the first play or outlive the last one.
    IF NEW.position_unit IS NULL THEN
        NEW := jsonb_populate_record(NULL::account_items, jsonb_build_object(
            'account_id', NEW.account_id, 'entity_id', NEW.entity_id,
            'chosen', NEW.chosen, 'hidden', NEW.hidden, 'shift_ms', NEW.shift_ms));
        RETURN NEW;
    END IF;
    IF TG_OP = 'INSERT' OR OLD.position_unit IS NULL THEN
        NEW.position := coalesce(NEW.position, 0);
        NEW.finished := coalesce(NEW.finished, false);
        NEW.play_count := coalesce(NEW.play_count, 0);
        NEW.continue_hidden := coalesce(NEW.continue_hidden, false);
        NEW.updated_at := coalesce(NEW.updated_at, now());
        NEW.shelf_changed_at := coalesce(NEW.shelf_changed_at, now());
        NEW.position_unknown := coalesce(NEW.position_unknown, false);
    ELSIF OLD.entity_id = NEW.entity_id AND OLD.of_song IS NOT DISTINCT FROM NEW.of_song THEN
        RETURN NEW;
    END IF;
    SELECT e.kind = 'track', CASE WHEN e.kind = 'episode' THEN e.parent_id END
        INTO NEW.of_song, NEW.season_id FROM entities e WHERE e.id = NEW.entity_id;
    NEW.of_song := coalesce(NEW.of_song, false);
    RETURN NEW;
END $$;

CREATE TRIGGER account_items_of_song BEFORE INSERT OR UPDATE OF entity_id, position_unit, of_song
    ON heya_server.account_items FOR EACH ROW EXECUTE FUNCTION progress_of_song();

-- An episode can move to another season.
CREATE FUNCTION heya_server.progress_season_moved() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    UPDATE account_items SET season_id = CASE WHEN NEW.kind = 'episode' THEN NEW.parent_id END
        WHERE entity_id = NEW.id AND position_unit IS NOT NULL;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_progress_season AFTER UPDATE OF parent_id, kind ON heya_server.entities
    FOR EACH ROW WHEN ((OLD.kind = 'episode' OR NEW.kind = 'episode')
        AND (OLD.parent_id IS DISTINCT FROM NEW.parent_id OR OLD.kind IS DISTINCT FROM NEW.kind))
    EXECUTE FUNCTION progress_season_moved();

CREATE FUNCTION heya_server.album_plays_note() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    IF TG_OP <> 'INSERT' AND OLD.position_unit IS NOT NULL THEN
        INSERT INTO work(queue, account_id, album_id)
            SELECT 'plays', OLD.account_id, parent_id FROM entities
            WHERE id = OLD.entity_id AND kind = 'track' AND parent_id IS NOT NULL
              -- The account itself can be on its way out.
              AND EXISTS (SELECT FROM accounts WHERE id = OLD.account_id);
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.position_unit IS NOT NULL AND
       (TG_OP = 'INSERT' OR OLD.position_unit IS NULL OR
        (NEW.account_id, NEW.entity_id) <> (OLD.account_id, OLD.entity_id)) THEN
        INSERT INTO work(queue, account_id, album_id)
            SELECT 'plays', NEW.account_id, parent_id FROM entities
            WHERE id = NEW.entity_id AND kind = 'track' AND parent_id IS NOT NULL;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER album_plays_added AFTER INSERT OR DELETE ON heya_server.account_items
    FOR EACH ROW EXECUTE FUNCTION album_plays_note();
CREATE TRIGGER album_plays_changed AFTER UPDATE OF account_id, entity_id, position_unit, play_count, last_played_at
    ON heya_server.account_items FOR EACH ROW
    WHEN ((OLD.account_id, OLD.entity_id, OLD.position_unit IS NULL, OLD.play_count, OLD.last_played_at)
        IS DISTINCT FROM (NEW.account_id, NEW.entity_id, NEW.position_unit IS NULL, NEW.play_count, NEW.last_played_at))
    EXECUTE FUNCTION album_plays_note();

-- A song moves, hides, returns or goes: its album before and after.
CREATE FUNCTION heya_server.album_plays_song() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, account_id, album_id)
        SELECT 'plays', p.account_id, a.id FROM account_items p
        CROSS JOIN (SELECT OLD.parent_id AS id
            UNION SELECT CASE WHEN TG_OP = 'UPDATE' THEN NEW.parent_id END) a
        WHERE p.position_unit IS NOT NULL AND p.entity_id = OLD.id AND a.id IS NOT NULL;
    RETURN CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END;
END $$;
CREATE TRIGGER album_plays_song_gone BEFORE DELETE ON heya_server.entities
    FOR EACH ROW WHEN (OLD.kind = 'track') EXECUTE FUNCTION album_plays_song();
CREATE TRIGGER album_plays_song_moved AFTER UPDATE OF available, parent_id, kind ON heya_server.entities
    FOR EACH ROW WHEN ((OLD.kind = 'track' OR NEW.kind = 'track')
        AND (OLD.available, OLD.parent_id, OLD.kind)
            IS DISTINCT FROM (NEW.available, NEW.parent_id, NEW.kind))
    EXECUTE FUNCTION album_plays_song();

-- Sums what an account's marks name. A reader calls it before it reads.
CREATE FUNCTION heya_server.album_plays_fold(account uuid) RETURNS void LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
DECLARE
    albums uuid[];
BEGIN
    IF NOT EXISTS (SELECT FROM work WHERE queue = 'plays' AND account_id = account) THEN
        RETURN;
    END IF;
    -- Only folds of one account wait for each other.
    PERFORM pg_advisory_xact_lock(hashtextextended('album_plays ' || account, 0));
    -- Taking the marks and summing are two statements: the second sees every
    -- change whose mark the first took.
    WITH taken AS (
        DELETE FROM work WHERE queue = 'plays' AND account_id = account RETURNING album_id
    ) SELECT array_agg(DISTINCT album_id) INTO albums FROM taken;
    -- An album that is being deleted is waited for and then left out, so that
    -- the reader gets no error. Locked before any row that goes with it.
    PERFORM FROM entities WHERE id = ANY(albums) ORDER BY id FOR KEY SHARE;
    DELETE FROM account_album_plays WHERE account_id = account AND album_id = ANY(albums);
    INSERT INTO account_album_plays(account_id, album_id, plays, taste, last_played_at)
        SELECT account, t.parent_id, sum(p.play_count),
            sum(play_taste(p.play_count, coalesce(p.last_played_at, p.updated_at))),
            max(p.last_played_at)
        FROM unnest(albums) AS due(id)
        JOIN entities t ON t.parent_id = due.id AND t.kind = 'track' AND t.available
        JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id = account AND p.entity_id = t.id
        GROUP BY t.parent_id
        HAVING sum(p.play_count) > 0 OR max(p.last_played_at) IS NOT NULL;
END $$;
